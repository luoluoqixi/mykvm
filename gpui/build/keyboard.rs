//! Keep the reliability patch local while compiling the upstream input engine.
use std::{fs, path::Path};
use syn::{parse_quote, visit_mut::VisitMut, Item};

fn replace(source: &mut String, from: &str, to: &str) {
    assert_eq!(
        source.matches(from).count(),
        1,
        "upstream keyboard adapter changed: {from}"
    );
    *source = source.replacen(from, to, 1);
}

pub fn adapt(upstream: &Path, output: &Path) {
    println!("cargo:rerun-if-changed=build/keyboard.rs");
    for (name, extension) in [
        ("input", "src/keyboard_input.rs"),
        ("quic_transport", "src/keyboard_transport.rs"),
    ] {
        println!("cargo:rerun-if-changed={extension}");
        let mut source = fs::read_to_string(upstream.join(format!("{name}.rs")))
            .unwrap()
            .replace("\r\n", "\n");
        if name == "input" {
            replace(&mut source, "let include_credentials = should_send_full_input_credentials(&peer.addr);", "let include_credentials = matches!(packet_context.event, InputEvent::Key { .. }) || should_send_full_input_credentials(&peer.addr);");
            replace(&mut source, "let result = quic_transport.send_datagram(peer, payload);", "let result = if matches!(packet_context.event, InputEvent::Key { .. }) { quic_transport.send_keyboard(peer, payload) } else { quic_transport.send_datagram(peer, payload) };");
            replace(
                &mut source,
                "pub(crate) fn handle_input_datagram_with_sink(",
                "fn handle_legacy_input_with_sink(",
            );
            replace(&mut source, "let now = Instant::now();\n                let silent", "let now = Instant::now();\n                expire_reliable_keys(now, &sink);\n                let silent");
            replace(&mut source, "pub(crate) fn prepare_input_stop() {", "pub(crate) fn prepare_input_stop() {\n    clear_reliable_keys(&dispatch_input_command);");
        } else {
            replace(
                &mut source,
                "connections: ConnectionMap,\n}",
                "connections: ConnectionMap,\n    keyboards: KeyboardSenders,\n}",
            );
            replace(
                &mut source,
                "connections,\n    })",
                "connections,\n        keyboards: Arc::new(Mutex::new(HashMap::new())),\n    })",
            );
            replace(&mut source, "enum TransportCommand {", "enum TransportCommand {\n    StartKeyboard { connection: quinn::Connection, peer: PeerEndpoint, queue: tokio_mpsc::Receiver<QueuedKey>, link: LinkState },");
            replace(&mut source, "match command {\n            TransportCommand::SendDatagram", "match command {\n            TransportCommand::StartKeyboard { connection, peer, queue, link } => {\n                let health = Arc::clone(&health);\n                tokio::spawn(run_keyboard_sender(connection, peer, queue, health, link));\n            }\n            TransportCommand::SendDatagram");
            replace(&mut source, "spawn_datagram_reader(connection.clone(), remote, on_datagram);\n                        if let Some(on_stream) = on_stream {\n                            spawn_stream_reader(connection, remote, on_stream, stream_slots);\n                        }", "spawn_datagram_reader(connection.clone(), remote, Arc::clone(&on_datagram));\n                        spawn_stream_reader(connection, remote, on_stream, on_datagram, stream_slots);");
            // Filter every datagram, including lookahead from a queued mouse batch.
            replace(&mut source, "on_datagram(payload.to_vec(), remote);", "if !payload.starts_with(KEYBOARD_LOCAL_PREFIX) { on_datagram(payload.to_vec(), remote); }");
        }
        let mut file = syn::parse_file(&source).expect("parse keyboard adaptation");
        if name == "quic_transport" {
            file.items.retain(
                |item| !matches!(item, Item::Fn(f) if f.sig.ident == "spawn_stream_reader"),
            );
        }
        // Preserve upstream's relative platform module paths.
        struct Paths<'a>(&'a Path);
        impl VisitMut for Paths<'_> {
            fn visit_item_mod_mut(&mut self, module: &mut syn::ItemMod) {
                if module.content.is_none() {
                    let path = self.0.join(format!("{}.rs", module.ident));
                    let path = path.to_str().unwrap();
                    module.attrs.push(parse_quote!(#[path = #path]));
                }
                syn::visit_mut::visit_item_mod_mut(self, module);
            }
        }
        Paths(upstream).visit_file_mut(&mut file);
        let extension = Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join(extension);
        let extension = extension.to_str().unwrap();
        file.items.push(parse_quote!(include!(#extension);));
        fs::write(
            output.join(format!("{name}.rs")),
            prettyplease::unparse(&file),
        )
        .unwrap();
    }
}
