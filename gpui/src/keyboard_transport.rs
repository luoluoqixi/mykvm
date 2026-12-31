// Persistent, framed keyboard stream. Mouse datagrams and clipboard streams
// retain their upstream paths. Only this module can produce local envelopes.
pub(crate) const KEYBOARD_LOCAL_PREFIX: &[u8] = b"\0mykvm-key-local-v1\0";
const KEYBOARD_MAGIC: &[u8; 16] = b"mykvm-key-v1\0\0\0\0";
const KEYBOARD_QUEUE: usize = 512;
const KEYBOARD_DEADLINE: Duration = Duration::from_secs(3);
const KEYBOARD_PULSE: Duration = Duration::from_millis(250);
const KEYBOARD_MAX_FRAME: usize = 16 * 1024;
type KeyboardSenders = Arc<Mutex<HashMap<(String, String), KeyboardQueue>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyboardLink {
    Idle,
    Connecting,
    Acknowledged,
    Delayed,
    Legacy,
    Disconnected,
}

type LinkState = Arc<Mutex<(KeyboardLink, Instant)>>;

fn report_link(link: &LinkState, status: KeyboardLink) {
    if let Ok(mut state) = link.lock() {
        *state = (status, Instant::now());
    }
}

struct KeyboardQueue {
    link: LinkState,
    connection: quinn::Connection,
    sender: tokio_mpsc::Sender<QueuedKey>,
}
struct QueuedKey {
    payload: Vec<u8>,
    queued_at: Instant,
}

impl TransportHandle {
    pub(crate) fn keyboard_link(&self, addr: &str, public_key: &str) -> Option<KeyboardLink> {
        let queues = self.keyboards.try_lock().ok()?;
        let Some((_, queue)) = queues
            .iter()
            .find(|((a, k), _)| a == addr && k == public_key)
        else {
            return Some(KeyboardLink::Idle);
        };
        if queue.sender.is_closed() {
            return Some(KeyboardLink::Disconnected);
        }
        let (state, updated) = *queue.link.try_lock().ok()?;
        if matches!(state, KeyboardLink::Acknowledged | KeyboardLink::Connecting)
            && updated.elapsed() > KEYBOARD_PULSE * 3
        {
            return Some(KeyboardLink::Delayed);
        }
        Some(state)
    }

    /// The native hook only queues. DNS, handshakes, writes and acknowledgments
    /// run on the transport runtime, preserving the caller's event order.
    pub fn send_keyboard(&self, peer: PeerEndpoint, payload: Vec<u8>) -> Result<bool, String> {
        if payload.len() > KEYBOARD_MAX_FRAME {
            return Err("keyboard frame too large".into());
        }
        let connection = self
            .connections
            .lock()
            .map_err(|_| "connection map poisoned")?
            .iter()
            .find_map(|(key, slot)| {
                if key.requested_addr != peer.addr || key.public_key != peer.public_key {
                    return None;
                }
                match slot {
                    ConnectionSlot::Ready(c) if c.close_reason().is_none() => Some(c.clone()),
                    _ => None,
                }
            });
        let Some(connection) = connection else {
            self.send_datagram(peer, Vec::new())?;
            return Ok(false);
        };
        let mut queues = self
            .keyboards
            .lock()
            .map_err(|_| "keyboard queue map poisoned")?;
        queues.retain(|_, q| !q.sender.is_closed() && q.connection.close_reason().is_none());
        let key = (peer.addr.clone(), peer.public_key.clone());
        let entry = queues.entry(key).or_insert_with(|| {
            let (sender, queue) = tokio_mpsc::channel(KEYBOARD_QUEUE);
            let link = Arc::new(Mutex::new((KeyboardLink::Connecting, Instant::now())));
            let _ = self.commands.send(TransportCommand::StartKeyboard {
                link: Arc::clone(&link),
                connection: connection.clone(),
                peer,
                queue,
            });
            KeyboardQueue {
                link,
                connection: connection.clone(),
                sender,
            }
        });
        // Clipboard can replace the cached connection while this stream is
        // healthy. Keep its queue on the original connection until it ends.
        if entry
            .sender
            .try_send(QueuedKey {
                payload,
                queued_at: Instant::now(),
            })
            .is_err()
        {
            entry
                .connection
                .close(1_u32.into(), b"keyboard queue overflow");
            return Err("keyboard queue is full or stopped".into());
        }
        Ok(true)
    }
}

async fn run_keyboard_sender(
    connection: quinn::Connection,
    peer: PeerEndpoint,
    mut queue: tokio_mpsc::Receiver<QueuedKey>,
    health: HealthMap,
    link: LinkState,
) {
    let result = async {
        // A finished probe also works with old clipboard stream receivers.
        // Only an explicit legacy rejection enables legacy datagrams. A timeout
        // is a failed connection, never a reason to downgrade reliability.
        let supported = tokio::time::timeout(KEYBOARD_DEADLINE, async {
            let (mut send, mut recv) = connection.open_bi().await.map_err(|e| e.to_string())?;
            send.write_all(KEYBOARD_MAGIC).await.map_err(|e| e.to_string())?;
            send.finish().map_err(|e| e.to_string())?;
            let ack = recv.read_to_end(32).await.map_err(|e| e.to_string())?;
            match ack.as_slice() {
                b"keyboard-v1" => Ok(true),
                b"reject" => Ok(false),
                _ => Err("unrecognized keyboard capability response".to_string()),
            }
        }).await.map_err(|_| "keyboard capability timed out".to_string())??;
        if !supported {
            report_link(&link, KeyboardLink::Legacy);
            log::warn!("peer {} uses legacy keyboard datagrams; upgrade both endpoints for reliable keyboard input", peer.addr);
            while let Some(key) = queue.recv().await {
                if key.queued_at.elapsed() > KEYBOARD_DEADLINE { return Err("legacy keyboard queue expired".into()); }
                connection.send_datagram(key.payload.into()).map_err(|e| e.to_string())?;
            }
            return Ok::<(), String>(());
        }
        let (mut send, mut recv) = tokio::time::timeout(KEYBOARD_DEADLINE, connection.open_bi())
            .await.map_err(|_| "keyboard open timed out")?.map_err(|e| e.to_string())?;
        send.write_all(KEYBOARD_MAGIC).await.map_err(|e| e.to_string())?;
        send.write_all(&1_u32.to_be_bytes()).await.map_err(|e| e.to_string())?;
        // Length one is the session start marker, distinct from the FIN probe.
        send.write_all(&[0]).await.map_err(|e| e.to_string())?;
        let mut sent = 0_u64;
        let mut acknowledged = 0_u64;
        let mut pending = std::collections::VecDeque::<(u64, Instant)>::new();
        let mut ack = [0_u8; 8];
        let mut ack_offset = 0;
        let mut pulse = tokio::time::interval(KEYBOARD_PULSE);
        loop {
            let key = tokio::select! {
                next = queue.recv() => match next { Some(key) => Some(key), None => break },
                _ = pulse.tick() => None,
                read = recv.read(&mut ack[ack_offset..]) => {
                    let n = read.map_err(|e| e.to_string())?.ok_or("keyboard acknowledgment stream closed")?;
                    ack_offset += n;
                    if ack_offset == ack.len() {
                        let sequence = u64::from_be_bytes(ack);
                        if sequence != acknowledged + 1 || sequence > sent { return Err("invalid keyboard acknowledgment".into()); }
                        acknowledged = sequence;
                        report_link(&link, KeyboardLink::Acknowledged);
                        pending.pop_front();
                        ack_offset = 0;
                    }
                    continue;
                }
            };
            if pending.front().is_some_and(|(_, when)| when.elapsed() > KEYBOARD_DEADLINE) {
                return Err("keyboard delivery acknowledgment timed out".into());
            }
            if pending.len() >= KEYBOARD_QUEUE { return Err("keyboard acknowledgment queue is full".into()); }
            let (payload, queued_at) = key.map(|k| (k.payload, k.queued_at)).unwrap_or_else(|| (Vec::new(), Instant::now()));
            if queued_at.elapsed() > KEYBOARD_DEADLINE { return Err("keyboard event expired in queue".into()); }
            tokio::time::timeout(KEYBOARD_DEADLINE, async {
                send.write_all(&(payload.len() as u32).to_be_bytes()).await.map_err(|e| e.to_string())?;
                send.write_all(&payload).await.map_err(|e| e.to_string())
            }).await.map_err(|_| "keyboard write timed out")??;
            sent += 1;
            pending.push_back((sent, queued_at));
        }
        let _ = send.finish();
        Ok(())
    }.await;
    if let Err(error) = result {
        report_link(&link, KeyboardLink::Disconnected);
        record_peer_failure(&health, &peer.addr, &error);
        // Reset the entire input session. This wakes the receiver immediately
        // to release held keys and discards this queue without replay.
        connection.close(1_u32.into(), b"keyboard stream failed");
    }
}

fn keyboard_envelope(session: u64, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(KEYBOARD_LOCAL_PREFIX.len() + 9 + payload.len());
    frame.extend_from_slice(KEYBOARD_LOCAL_PREFIX);
    frame.extend_from_slice(&session.to_be_bytes());
    frame.push(kind);
    frame.extend_from_slice(payload);
    frame
}

fn spawn_stream_reader(
    connection: quinn::Connection,
    remote: SocketAddr,
    on_stream: Option<StreamHandler>,
    on_input: DatagramHandler,
    stream_slots: Arc<tokio::sync::Semaphore>,
) {
    tokio::spawn(async move {
        // A keyboard stream has its own slot, independent of clipboard/files.
        let keyboard_slot = Arc::new(tokio::sync::Semaphore::new(1));
        while let Ok((mut send, mut recv)) = connection.accept_bi().await {
            let on_stream = on_stream.clone();
            let on_input = Arc::clone(&on_input);
            let stream_slots = Arc::clone(&stream_slots);
            let keyboard_slot = Arc::clone(&keyboard_slot);
            let stream_connection = connection.clone();
            tokio::spawn(async move {
                let mut prefix = [0; 16];
                let prefix_read = tokio::time::timeout(KEYBOARD_DEADLINE, async {
                    let mut size = 0;
                    while size < prefix.len() {
                        match recv.read(&mut prefix[size..]).await {
                            Ok(Some(n)) => size += n,
                            Ok(None) => break,
                            Err(_) => return None,
                        }
                    }
                    Some(size)
                })
                .await;
                let Ok(Some(prefix_size)) = prefix_read else {
                    return;
                };
                if prefix_size == prefix.len() && &prefix == KEYBOARD_MAGIC {
                    let mut length = [0; 4];
                    match tokio::time::timeout(KEYBOARD_DEADLINE, recv.read(&mut length[..1])).await
                    {
                        Ok(Ok(None)) => {
                            let _ = send.write_all(b"keyboard-v1").await;
                            let _ = send.finish();
                            return;
                        }
                        Ok(Ok(Some(1))) => {}
                        _ => return,
                    }
                    let Ok(_permit) = keyboard_slot.try_acquire_owned() else {
                        return;
                    };
                    static SESSION: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(1);
                    let session = SESSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let read = async {
                        tokio::time::timeout(KEYBOARD_DEADLINE, recv.read_exact(&mut length[1..]))
                            .await
                            .map_err(|_| "keyboard session start timed out")?
                            .map_err(|e| e.to_string())?;
                        if u32::from_be_bytes(length) != 1 {
                            return Err("bad keyboard session start".to_string());
                        }
                        let mut marker = [0];
                        tokio::time::timeout(KEYBOARD_DEADLINE, recv.read_exact(&mut marker))
                            .await
                            .map_err(|_| "keyboard marker timed out")?
                            .map_err(|e| e.to_string())?;
                        if marker != [0] {
                            return Err("bad keyboard marker".into());
                        }
                        let mut sequence = 0_u64;
                        loop {
                            let payload = tokio::time::timeout(KEYBOARD_DEADLINE, async {
                                recv.read_exact(&mut length)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                let size = u32::from_be_bytes(length) as usize;
                                if size > KEYBOARD_MAX_FRAME {
                                    return Err("keyboard frame too large".to_string());
                                }
                                let mut payload = vec![0; size];
                                recv.read_exact(&mut payload)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                Ok(payload)
                            })
                            .await
                            .map_err(|_| "keyboard receive timed out")??;
                            let kind = if payload.is_empty() { 2 } else { 1 };
                            tokio::task::block_in_place(|| {
                                on_input(keyboard_envelope(session, kind, &payload), remote)
                            });
                            sequence += 1;
                            tokio::time::timeout(
                                KEYBOARD_DEADLINE,
                                send.write_all(&sequence.to_be_bytes()),
                            )
                            .await
                            .map_err(|_| "keyboard ack write timed out")?
                            .map_err(|e| e.to_string())?;
                        }
                    };
                    let outcome: Result<(), String> = read.await;
                    log::debug!("keyboard stream ended from {remote}: {outcome:?}");
                    tokio::task::block_in_place(|| {
                        on_input(keyboard_envelope(session, 3, &[]), remote)
                    });
                    stream_connection.close(1_u32.into(), b"keyboard receiver stopped");
                } else if let Some(on_stream) = on_stream {
                    let Ok(_permit) = stream_slots.try_acquire_owned() else {
                        return;
                    };
                    let payload = tokio::time::timeout(
                        stream_send_timeout(MAX_STREAM_BYTES),
                        recv.read_to_end(MAX_STREAM_BYTES - prefix_size),
                    )
                    .await;
                    if let Ok(Ok(tail)) = payload {
                        let mut payload = prefix[..prefix_size].to_vec();
                        payload.extend_from_slice(&tail);
                        let accepted = tokio::task::block_in_place(|| on_stream(payload, remote));
                        let _ = send
                            .write_all(if accepted { b"ok" } else { b"reject" })
                            .await;
                        let _ = send.finish();
                    }
                }
            });
        }
    });
}

#[cfg(test)]
mod reliable_keyboard_transport_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn free_port() -> u16 {
        std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }
    fn warm(sender: &TransportHandle, peer: &PeerEndpoint) {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if sender.send_datagram(peer.clone(), Vec::new()).unwrap() {
                return;
            }
            assert!(Instant::now() < until, "connection warmup timed out");
            thread::sleep(Duration::from_millis(10));
        }
    }
    fn collect_keys(rx: &mpsc::Receiver<Vec<u8>>, count: usize) -> Vec<Vec<u8>> {
        let until = Instant::now() + Duration::from_secs(10);
        let mut keys = Vec::new();
        while keys.len() < count {
            let payload = rx
                .recv_timeout(until.saturating_duration_since(Instant::now()))
                .expect("missing reliable keyboard event");
            if let Some(frame) = payload.strip_prefix(KEYBOARD_LOCAL_PREFIX) {
                if frame.len() >= 9 && frame[8] == 1 {
                    keys.push(frame[9..].to_vec());
                }
            } else {
                assert!(
                    payload.is_empty() || payload == b"mouse",
                    "keyboard escaped onto datagram path"
                );
            }
        }
        keys
    }

    #[test]
    fn keyboard_retransmits_in_order_through_packet_loss_and_reordering() {
        let receiver_dir = tempfile::tempdir().unwrap();
        let sender_dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        // The service has no clipboard handler. It must still accept keyboards.
        let receiver = start_datagram_only(
            free_port(),
            receiver_dir.path().into(),
            Arc::new(move |p, _| {
                let _ = tx.send(p);
            }),
        )
        .unwrap();
        let sender =
            start_datagram_only(free_port(), sender_dir.path().into(), Arc::new(|_, _| {}))
                .unwrap();
        let relay = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        relay
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let relay_addr = relay.local_addr().unwrap();
        let target: SocketAddr = format!("127.0.0.1:{}", receiver.port()).parse().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicUsize::new(0));
        let reordered = Arc::new(AtomicUsize::new(0));
        let flags = (
            stop.clone(),
            active.clone(),
            dropped.clone(),
            reordered.clone(),
        );
        let relay_thread = thread::spawn(move || {
            let (stop, active, dropped, reordered) = flags;
            let mut client = None;
            let mut buffer = [0; 65536];
            let mut number = 0;
            let mut held = None::<(Vec<u8>, SocketAddr)>;
            while !stop.load(Ordering::Relaxed) {
                let Ok((n, source)) = relay.recv_from(&mut buffer) else {
                    if let Some((p, to)) = held.take() {
                        let _ = relay.send_to(&p, to);
                    }
                    continue;
                };
                let to = if source == target {
                    let Some(client) = client else {
                        continue;
                    };
                    client
                } else {
                    client = Some(source);
                    target
                };
                number += 1;
                if active.load(Ordering::Relaxed) {
                    if number % 7 == 0 {
                        dropped.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    if number % 11 == 0 && held.is_none() {
                        held = Some((buffer[..n].to_vec(), to));
                        continue;
                    }
                }
                let _ = relay.send_to(&buffer[..n], to);
                if let Some((p, to)) = held.take() {
                    let _ = relay.send_to(&p, to);
                    reordered.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        let peer = sender.peer(
            relay_addr.to_string(),
            receiver.public_key().into(),
            PROTOCOL_VERSION,
        );
        warm(&sender, &peer);
        // A network datagram cannot impersonate the trusted local callback.
        assert!(sender
            .send_datagram(peer.clone(), keyboard_envelope(99, 1, b"forged"))
            .unwrap());
        active.store(true, Ordering::Relaxed);
        let expected: Vec<_> = (0..240_u32).map(|n| n.to_be_bytes().to_vec()).collect();
        let before = Instant::now();
        for payload in &expected {
            assert!(sender.send_keyboard(peer.clone(), payload.clone()).unwrap());
        }
        assert!(
            before.elapsed() < Duration::from_millis(500),
            "hook-side queue must not await acknowledgments"
        );
        let keys = collect_keys(&rx, expected.len());
        sender.stop_and_wait().unwrap();
        receiver.stop_and_wait().unwrap();
        stop.store(true, Ordering::Relaxed);
        relay_thread.join().unwrap();
        assert_eq!(keys, expected);
        assert!(
            dropped.load(Ordering::Relaxed) > 0,
            "test must drop actual UDP packets"
        );
        assert!(
            reordered.load(Ordering::Relaxed) > 0,
            "test must reorder actual UDP packets"
        );
    }

    #[test]
    fn keyboard_and_mouse_continue_while_clipboard_handler_is_blocked() {
        let receiver_dir = tempfile::tempdir().unwrap();
        let sender_dir = tempfile::tempdir().unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        let mouse_received = Arc::new(AtomicBool::new(false));
        let mouse_flag = mouse_received.clone();
        let receiver = start(
            free_port(),
            receiver_dir.path().into(),
            Arc::new(move |p, _| {
                if p == b"mouse" {
                    mouse_flag.store(true, Ordering::Relaxed);
                }
                let _ = tx.send(p);
            }),
            Arc::new(move |_, _| {
                let _ = started_tx.send(());
                thread::sleep(Duration::from_millis(1500));
                true
            }),
        )
        .unwrap();
        let sender =
            start_datagram_only(free_port(), sender_dir.path().into(), Arc::new(|_, _| {}))
                .unwrap();
        let peer = sender.peer(
            format!("127.0.0.1:{}", receiver.port()),
            receiver.public_key().into(),
            PROTOCOL_VERSION,
        );
        warm(&sender, &peer);
        let (clip_sender, clip_peer) = (sender.clone(), peer.clone());
        let clipboard = thread::spawn(move || {
            clip_sender.send_stream_expect_ack(clip_peer, b"clipboard".to_vec())
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let before = Instant::now();
        for payload in [b"down".to_vec(), b"up".to_vec()] {
            assert!(sender.send_keyboard(peer.clone(), payload).unwrap());
        }
        assert!(sender
            .send_datagram(peer.clone(), b"mouse".to_vec())
            .unwrap());
        assert_eq!(collect_keys(&rx, 2), [b"down".to_vec(), b"up".to_vec()]);
        let deadline = Instant::now() + Duration::from_millis(500);
        while sender.keyboard_link(&peer.addr, &peer.public_key) != Some(KeyboardLink::Acknowledged)
        {
            assert!(
                Instant::now() < deadline,
                "keyboard link did not report an acknowledgment"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            sender.keyboard_link(&peer.addr, "a different peer"),
            Some(KeyboardLink::Idle)
        );
        let until = Instant::now() + Duration::from_millis(500);
        while !mouse_received.load(Ordering::Relaxed) && Instant::now() < until {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(mouse_received.load(Ordering::Relaxed));
        assert!(before.elapsed() < Duration::from_secs(1));
        clipboard.join().unwrap().unwrap();
        sender.stop_and_wait().unwrap();
        // A closed session is reported through the same service/GUI input sink.
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            let payload = rx
                .recv_timeout(until.saturating_duration_since(Instant::now()))
                .unwrap();
            if payload
                .strip_prefix(KEYBOARD_LOCAL_PREFIX)
                .is_some_and(|frame| frame.len() == 9 && frame[8] == 3)
            {
                break;
            }
        }
        receiver.stop_and_wait().unwrap();
    }

    #[test]
    fn capability_probe_downgrades_only_on_explicit_legacy_rejection() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .unwrap();
        runtime.block_on(async {
            for reject in [true, false] {
                let receiver_dir = tempfile::tempdir().unwrap();
                let sender_dir = tempfile::tempdir().unwrap();
                let (server, public_key) = bind_endpoint(
                    free_port(),
                    &load_or_create_identity(receiver_dir.path()).unwrap(),
                )
                .unwrap();
                let (client, _) = bind_endpoint(
                    free_port(),
                    &load_or_create_identity(sender_dir.path()).unwrap(),
                )
                .unwrap();
                let peer = PeerEndpoint {
                    addr: format!("127.0.0.1:{}", server.local_addr().unwrap().port()),
                    public_key,
                    protocol_version: PROTOCOL_VERSION,
                };
                let key = peer_key(&peer).unwrap();
                let (outgoing, incoming) =
                    tokio::join!(establish_connection(&client, &peer, &key), async {
                        server.accept().await.unwrap().await.unwrap()
                    },);
                let connection = outgoing.unwrap();
                let (tx, queue) = tokio_mpsc::channel(KEYBOARD_QUEUE);
                tx.send(QueuedKey {
                    payload: b"legacy-key".to_vec(),
                    queued_at: Instant::now(),
                })
                .await
                .unwrap();
                let health = Arc::new(Mutex::new(HashMap::new()));
                let link = Arc::new(Mutex::new((KeyboardLink::Connecting, Instant::now())));
                let worker = tokio::spawn(run_keyboard_sender(
                    connection,
                    peer.clone(),
                    queue,
                    health.clone(),
                    link.clone(),
                ));
                let (mut send, mut recv) = incoming.accept_bi().await.unwrap();
                assert_eq!(recv.read_to_end(32).await.unwrap(), KEYBOARD_MAGIC);
                if reject {
                    send.write_all(b"reject").await.unwrap();
                    send.finish().unwrap();
                    let payload = tokio::time::timeout(KEYBOARD_DEADLINE, incoming.read_datagram())
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(&payload[..], b"legacy-key");
                    drop(tx);
                    worker.await.unwrap();
                    assert!(health.lock().unwrap().is_empty());
                    assert_eq!(link.lock().unwrap().0, KeyboardLink::Legacy);
                } else {
                    // A silent peer must fail the reliable session, without
                    // emitting the queued event as an unreliable datagram.
                    tokio::time::timeout(KEYBOARD_DEADLINE + Duration::from_secs(1), worker)
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(incoming.read_datagram().await.is_err());
                    assert!(health.lock().unwrap().contains_key(&peer.addr));
                    assert_eq!(link.lock().unwrap().0, KeyboardLink::Disconnected);
                }
                client.close(0_u32.into(), b"test complete");
                server.close(0_u32.into(), b"test complete");
            }
        });
    }
}
