#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HookStatus {
    Inactive,
    Waiting,
    Verified(u32),
    Recovering,
    WinKeyUnverified,
    MonitorUnavailable,
    Suspended,
}

pub(crate) fn remote_keyboard_link() -> Option<quic_transport::KeyboardLink> {
    #[cfg(target_os = "windows")]
    if let Some(context) = windows_capture_context() {
        let active = context.active.try_lock().ok()?;
        let target = &active.as_ref()?.target;
        return context
            .quic_transport
            .keyboard_link(&target.target_addr, &target.transport_public_key);
    }
    None
}

#[cfg(target_os = "windows")]
pub(crate) fn request_keyboard_retry() {
    if let Some(context) = windows_capture_context() {
        if context.keyboard_recovering.load(Ordering::Relaxed)
            && !context.capture_stop.load(Ordering::Relaxed)
        {
            context.keyboard_retry_requested.store(true, Ordering::Relaxed);
        }
    }
}

pub(crate) fn hook_status() -> HookStatus {
    #[cfg(target_os = "windows")]
    if let Some(context) = windows_capture_context() {
        if context.capture_stop.load(Ordering::Relaxed) {
            return HookStatus::Inactive;
        }
        if context.local_capture_hold.load(Ordering::Relaxed)
            || crate::input_guard::screenshot_is_active(&context.input_guard)
            || crate::input_guard::suspend_for_session(
                &context.input_guard,
                context.remote_active.load(Ordering::Relaxed),
            )
            || !cached_windows_input_desktop_is_default()
        {
            return HookStatus::Suspended;
        }
        if context.keyboard_recovering.load(Ordering::Relaxed) {
            return HookStatus::Recovering;
        }
        if !context.keyboard_monitor_ready.load(Ordering::Relaxed) {
            return HookStatus::MonitorUnavailable;
        }
        if context.win_key_missing.load(Ordering::Relaxed) {
            return HookStatus::WinKeyUnverified;
        }
        return if context.keyboard_down_tick.load(Ordering::Relaxed) == 0 {
            HookStatus::Waiting
        } else {
            HookStatus::Verified(context.keyboard_recoveries.load(Ordering::Relaxed))
        };
    }
    HookStatus::Inactive
}

#[cfg(target_os = "windows")]
pub(crate) fn helper_status() -> (crate::windows_keyboard_helper::Status, bool) {
    use crate::windows_keyboard_helper::Status;
    windows_capture_context()
        .filter(|context| !context.capture_stop.load(Ordering::Relaxed))
        .map(|context| (
            context.keyboard_helper.status(),
            context.keyboard_blocked.load(Ordering::Relaxed),
        ))
        .unwrap_or((Status::Off, false))
}

#[cfg(target_os = "macos")]
pub(crate) fn client_input_status() -> (bool, bool) {
    let mouse = macos_accessibility_trusted(false);
    (mouse, mouse && !macos_secure_input_enabled())
}

// Keyboard held state belongs to its reliable stream. Mouse snapshots must
// never release a modifier whose key-up is still being retransmitted.
#[derive(Default)]
struct ReliableKeyState {
    sessions: HashMap<(SocketAddr, u64), ReliableKeySession>,
}
struct ReliableKeySession {
    keys: Vec<u16>,
    last_frame: Instant,
    authorization: InputPacket,
}
static RELIABLE_KEYS: std::sync::LazyLock<Mutex<ReliableKeyState>> =
    std::sync::LazyLock::new(|| Mutex::new(ReliableKeyState::default()));
const RELIABLE_KEY_SILENCE: Duration = Duration::from_secs(4);

impl ReliableKeyState {
    fn release(&mut self, key: &(SocketAddr, u64), sink: &dyn Fn(InputCommand) -> bool) {
        if let Some(session) = self.sessions.remove(key) {
            for key_code in session.keys {
                sink(InputCommand::Key {
                    key_code,
                    down: false,
                });
            }
        }
    }
    fn expire(&mut self, now: Instant, sink: &dyn Fn(InputCommand) -> bool) {
        let stale: Vec<_> = self
            .sessions
            .iter()
            .filter_map(|(key, state)| {
                (now.saturating_duration_since(state.last_frame) >= RELIABLE_KEY_SILENCE)
                    .then_some(*key)
            })
            .collect();
        for key in stale {
            self.release(&key, sink);
        }
    }
}

fn expire_reliable_keys(now: Instant, sink: &dyn Fn(InputCommand) -> bool) {
    if let Ok(mut state) = RELIABLE_KEYS.lock() {
        state.expire(now, sink);
    }
}
fn clear_reliable_keys(sink: &dyn Fn(InputCommand) -> bool) {
    if let Ok(mut state) = RELIABLE_KEYS.lock() {
        let sessions: Vec<_> = state.sessions.keys().copied().collect();
        for key in sessions {
            state.release(&key, sink);
        }
    }
}

pub(crate) fn handle_input_datagram_with_sink(
    layout_state: &Arc<Mutex<LayoutState>>,
    native_layout: &Arc<Mutex<LayoutState>>,
    payload: &[u8],
    source: SocketAddr,
    input_events: &Arc<AtomicU64>,
    clipboard_target: &Arc<Mutex<Option<ClipboardTarget>>>,
    sink: &dyn Fn(InputCommand) -> bool,
) -> bool {
    let Some(frame) = payload.strip_prefix(quic_transport::KEYBOARD_LOCAL_PREFIX) else {
        return handle_legacy_input_with_sink(
            layout_state,
            native_layout,
            payload,
            source,
            input_events,
            clipboard_target,
            sink,
        );
    };
    if frame.len() < 9 {
        return false;
    }
    let session = u64::from_be_bytes(frame[..8].try_into().unwrap());
    let key = (source, session);
    if frame[8] != 1 {
        let Ok(layout) = layout_state.lock() else {
            return false;
        };
        if let Ok(mut state) = RELIABLE_KEYS.lock() {
            match frame[8] {
                2 => {
                    if let Some(session) = state.sessions.get_mut(&key) {
                        if packet_authorized(&layout, &session.authorization) {
                            session.last_frame = Instant::now();
                        } else {
                            state.release(&key, sink);
                        }
                    }
                }
                3 => state.release(&key, sink),
                _ => return false,
            }
        }
        return true;
    }
    let Some(packet) = decode_input_packet(&frame[9..]) else {
        return false;
    };
    if packet.protocol != INPUT_PROTOCOL || !matches!(packet.event, InputEvent::Key { .. }) {
        return false;
    }
    let command = {
        let Ok(layout) = layout_state.lock() else {
            return false;
        };
        // Every key carries full credentials, independent of datagram loss or
        // the five-second cache. The stream itself grants no injection rights.
        if packet.pair_secret.trim().is_empty() || !packet_authorized(&layout, &packet) {
            if let Ok(mut state) = RELIABLE_KEYS.lock() {
                state.release(&key, sink);
            }
            return true;
        }
        cache_authorized_input_origin(source);
        refresh_clipboard_target(clipboard_target, &layout, &packet, source);
        let Ok(native) = native_layout.lock() else {
            return false;
        };
        input_event_to_command(&layout, &native, packet.event.clone(), false)
    };
    let Some(InputCommand::Key { key_code, down }) = command else {
        return true;
    };
    let Ok(mut state) = RELIABLE_KEYS.lock() else {
        return false;
    };
    // A replacement session releases the old stream's held modifiers first.
    let old: Vec<_> = state
        .sessions
        .keys()
        .filter(|(addr, id)| *addr == source && *id != session)
        .copied()
        .collect();
    for key in old {
        state.release(&key, sink);
    }
    state.expire(Instant::now(), sink);
    if state.sessions.len() >= 64 && !state.sessions.contains_key(&key) {
        return false;
    }
    let session = match state.sessions.entry(key) {
        std::collections::hash_map::Entry::Occupied(entry) => {
            let session = entry.into_mut();
            session.authorization = packet;
            session
        }
        std::collections::hash_map::Entry::Vacant(entry) => entry.insert(ReliableKeySession {
            keys: Vec::new(),
            last_frame: Instant::now(),
            authorization: packet,
        }),
    };
    session.last_frame = Instant::now();
    if sink(InputCommand::Key { key_code, down }) {
        session.keys.retain(|key| *key != key_code);
        if down {
            session.keys.push(key_code);
        }
        input_events.fetch_add(1, Ordering::Relaxed);
    }
    true
}

#[cfg(test)]
mod reliable_keyboard_state_tests {
    use super::*;

    fn packet(event: InputEvent) -> InputPacket {
        InputPacket {
            protocol: INPUT_PROTOCOL.into(),
            target_device_id: String::new(),
            origin_device_id: "keyboard-test-controller".into(),
            origin_port: 4000,
            origin_transport_public_key: "keyboard-test-key".into(),
            origin_protocol_version: 1,
            cluster_id: "keyboard-test-cluster".into(),
            pair_secret: "keyboard-test-secret".into(),
            event,
            held: None,
            cursor: None,
        }
    }

    #[test]
    fn stream_end_and_silence_release_only_that_sessions_keys() {
        let commands = Mutex::new(Vec::new());
        let sink = |command| {
            commands.lock().unwrap().push(command);
            true
        };
        let now = Instant::now();
        let source = "127.0.0.1:4000".parse().unwrap();
        let mut state = ReliableKeyState::default();
        state.sessions.insert(
            (source, 1),
            ReliableKeySession {
                keys: vec![16, 65],
                last_frame: now,
                authorization: packet(InputEvent::Key {
                    key_code: 16,
                    down: true,
                }),
            },
        );
        state.sessions.insert(
            (source, 2),
            ReliableKeySession {
                keys: vec![17],
                last_frame: now + Duration::from_secs(1),
                authorization: packet(InputEvent::Key {
                    key_code: 17,
                    down: true,
                }),
            },
        );
        state.expire(now + RELIABLE_KEY_SILENCE, &sink);
        assert_eq!(commands.lock().unwrap().len(), 2);
        assert!(state.sessions.contains_key(&(source, 2)));
        state.release(&(source, 2), &sink);
        state.release(&(source, 2), &sink);
        assert_eq!(commands.lock().unwrap().len(), 3);
    }

    #[test]
    fn authorized_keys_ignore_mouse_snapshots_and_release_on_revocation() {
        let mut layout = crate::detect_fallback_layout();
        layout.cluster_id = "keyboard-test-cluster".into();
        layout.pair_secret = "keyboard-test-secret".into();
        layout.paired_controllers.push(crate::PairedController {
            id: "keyboard-test-controller".into(),
            name: "test".into(),
            host: String::new(),
            ip: String::new(),
            transport_public_key: "keyboard-test-key".into(),
            protocol_version: 1,
            cluster_id: layout.cluster_id.clone(),
            paired_at_ms: 0,
        });
        let layout = Arc::new(Mutex::new(layout));
        let native = Arc::new(Mutex::new(crate::detect_fallback_layout()));
        let events = Arc::new(AtomicU64::new(0));
        let target = Arc::new(Mutex::new(None));
        let commands = Mutex::new(Vec::new());
        let sink = |command| {
            commands.lock().unwrap().push(command);
            true
        };
        let source = "127.0.0.1:49001".parse().unwrap();
        let frame = |kind, payload: &[u8]| {
            let mut bytes = quic_transport::KEYBOARD_LOCAL_PREFIX.to_vec();
            bytes.extend_from_slice(&7001_u64.to_be_bytes());
            bytes.push(kind);
            bytes.extend_from_slice(payload);
            bytes
        };
        let receive = |bytes: &[u8]| {
            handle_input_datagram_with_sink(
                &layout, &native, bytes, source, &events, &target, &sink,
            )
        };
        let mut down = packet(InputEvent::Key {
            key_code: 16,
            down: true,
        });
        down.pair_secret.clear();
        assert!(receive(&frame(1, &rmp_serde::to_vec_named(&down).unwrap())));
        down.pair_secret = "wrong-secret".into();
        assert!(receive(&frame(1, &rmp_serde::to_vec_named(&down).unwrap())));
        assert!(commands.lock().unwrap().is_empty());
        down.pair_secret = "keyboard-test-secret".into();
        assert!(receive(&frame(1, &rmp_serde::to_vec_named(&down).unwrap())));
        assert_eq!(commands.lock().unwrap().len(), 1);
        // A newer mouse snapshot can overtake a retransmitted key-up.
        // It must not release the stream's modifier prematurely.
        let mut mouse = packet(InputEvent::Scroll {
            delta_x: 0,
            delta_y: 1,
        });
        mouse.held = Some(HeldInputs::default());
        assert!(receive(&rmp_serde::to_vec_named(&mouse).unwrap()));
        assert_eq!(
            commands
                .lock()
                .unwrap()
                .iter()
                .filter(|c| matches!(c, InputCommand::Key { .. }))
                .count(),
            1
        );
        let up = packet(InputEvent::Key {
            key_code: 16,
            down: false,
        });
        assert!(receive(&frame(1, &rmp_serde::to_vec_named(&up).unwrap())));
        assert!(matches!(
            commands.lock().unwrap().last(),
            Some(InputCommand::Key {
                key_code: 16,
                down: false
            })
        ));
        assert!(receive(&frame(1, &rmp_serde::to_vec_named(&down).unwrap())));
        layout.lock().unwrap().pair_secret = "revoked".into();
        assert!(receive(&frame(2, &[])));
        assert!(matches!(
            commands.lock().unwrap().last(),
            Some(InputCommand::Key {
                key_code: 16,
                down: false
            })
        ));
        let count = commands.lock().unwrap().len();
        assert!(receive(&frame(3, &[])));
        assert_eq!(commands.lock().unwrap().len(), count);
        assert_eq!(events.load(Ordering::Relaxed), 4);
    }
}
