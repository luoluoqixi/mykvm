use quote::ToTokens;
use std::{
    env, fs,
    path::{Path as FsPath, PathBuf},
};
use syn::{parse_quote, visit_mut::VisitMut, Attribute, Item, ItemFn, Path, Stmt};

#[path = "build/keyboard.rs"]
mod keyboard;

// The native entry points for these functions live in src/desktop.rs. The
// rest of lib.rs, including the protocol and runtime tests, is compiled upstream.
const TAURI_SHELL: &[&str] = &[
    "run",
    "setup_tray",
    "update_runtime_tray_state",
    "sync_window_chrome",
    "minimize_main_window",
    "hide_main_window",
    "toggle_maximize_main_window",
    "start_window_drag",
    "set_autostart",
    "is_autostart_enabled",
    "macos_set_relaunch_on_login",
    "should_allow_app_exit",
    "mark_explicit_quit",
    "should_allow_app_exit_request",
    "macos_miniaturize_window",
    "macos_order_front_window",
    "macos_set_main_webview_cursor_hidden",
    "setup_macos_cursor_hider",
    "setup_macos_window_visibility_watcher",
    "setup_macos_display_watcher",
    "show_main_window_handle",
    "hide_main_window_handle",
    "destroy_main_window_handle",
    "ensure_main_window",
    "set_main_window_visible",
    "set_main_window_focused",
    "apply_custom_chrome",
    "apply_windows_window_chrome",
    "run_requested_update",
    "same_monitor",
    "detect_local_screens",
];

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=assets/windows.rc");
        println!("cargo:rerun-if-changed=../src-tauri/icons/icon.ico");
        embed_resource::compile("assets/windows.rc", embed_resource::NONE)
            .manifest_required()
            .expect("compile native Windows resources");
    }
    let upstream = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../src-tauri");
    let source_dir = upstream.join("src");
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    keyboard::adapt(&source_dir, &output);
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        adapt_windows_helper(&upstream, &output);
    }
    println!("cargo:rerun-if-changed={}", source_dir.display());
    println!(
        "cargo:rerun-if-changed={}",
        upstream.join("tauri.conf.json").display()
    );

    let config: serde_json::Value = serde_json::from_slice(
        &fs::read(upstream.join("tauri.conf.json")).expect("read upstream version"),
    )
    .expect("parse upstream version");
    println!(
        "cargo:rustc-env=MYKVM_PROTOCOL_APP_VERSION={}",
        config["version"].as_str().expect("upstream version")
    );

    let source = fs::read_to_string(source_dir.join("lib.rs")).expect("read upstream runtime");
    let mut file = syn::parse_file(&source).expect("parse upstream runtime");
    let mut wiring = StartupWiring::default();
    for item in &file.items {
        if let Item::Fn(function) = item {
            if function.sig.ident == "run" {
                wiring.visit_item_fn_mut(&mut function.clone());
            }
        }
    }
    for (symbol, statements) in [
        ("set_edge_drag_sender", &wiring.edge_drag),
        ("windows_drop_catcher::init", &wiring.drop_catcher),
    ] {
        assert_eq!(
            statements.len(),
            1,
            "upstream {symbol} wiring changed; update gpui/build.rs"
        );
    }

    file.items.retain(|item| match item {
        Item::Use(item) => !matches!(
            item.tree
                .to_token_stream()
                .to_string()
                .split_whitespace()
                .next(),
            Some("tauri" | "tauri_plugin_global_shortcut")
        ),
        Item::Fn(function) => {
            function.sig.ident != "install_protected_input_helper"
                && !TAURI_SHELL.contains(&function.sig.ident.to_string().as_str())
        }
        Item::Mod(module) => module.ident != "updates",
        Item::Const(constant) => constant.ident != "HELPER_PATH_ARG",
        _ => true,
    });
    for item in &mut file.items {
        if let Item::Mod(module) = item {
            if module.content.is_none() {
                let root = if matches!(
                    module.ident.to_string().as_str(),
                    "input" | "quic_transport"
                ) {
                    &output
                } else {
                    &source_dir
                };
                let absolute = root.join(format!("{}.rs", module.ident));
                let absolute = absolute.to_str().expect("UTF-8 upstream path");
                module.attrs.push(parse_quote!(#[path = #absolute]));
            } else if module.ident == "tests" {
                let (_, items) = module.content.as_mut().unwrap();
                items.retain(|item| match item {
                    Item::Fn(function) => !function
                        .block
                        .to_token_stream()
                        .to_string()
                        .contains("should_allow_app_exit_request"),
                    _ => true,
                });
            }
        }
    }

    let edge_drag = wiring.edge_drag;
    let drop_catcher = wiring.drop_catcher;
    file.items.push(parse_quote! {
        #[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(unused_variables))]
        fn wire_native_drag(app: &AppHandle) {
            #(#edge_drag)*
            #(#drop_catcher)*
        }
    });
    AdaptRuntime.visit_file_mut(&mut file);
    fs::write(output.join("runtime.rs"), prettyplease::unparse(&file))
        .expect("write native runtime");
}

fn adapt_windows_helper(upstream: &FsPath, output: &FsPath) {
    let path = upstream.join("input-helper/src/main.rs");
    println!("cargo:rerun-if-changed={}", path.display());
    let source = fs::read_to_string(path).expect("read upstream input service");
    let mut file = syn::parse_file(&source).expect("parse upstream input service");
    // Use GPUI's executable entry point and compile the helper against this crate.
    file.attrs.clear();
    file.items
        .retain(|item| !matches!(item, Item::Fn(function) if function.sig.ident == "main"));
    fs::write(
        output.join("windows_helper.rs"),
        prettyplease::unparse(&file),
    )
    .expect("write native input service");
}

#[derive(Default)]
struct StartupWiring {
    edge_drag: Vec<Stmt>,
    drop_catcher: Vec<Stmt>,
}

impl VisitMut for StartupWiring {
    fn visit_block_mut(&mut self, block: &mut syn::Block) {
        for statement in &block.stmts {
            if let Stmt::Expr(syn::Expr::Block(expression), _) = statement {
                if !expression
                    .attrs
                    .iter()
                    .any(|attr| attr.path().is_ident("cfg"))
                {
                    continue;
                }
                let body = expression.block.to_token_stream().to_string();
                if body.contains("input :: set_edge_drag_sender") {
                    self.edge_drag.push(statement.clone());
                }
                if body.contains("windows_drop_catcher :: init") {
                    self.drop_catcher.push(statement.clone());
                }
            }
        }
        syn::visit_mut::visit_block_mut(self, block);
    }
}

struct AdaptRuntime;

impl VisitMut for AdaptRuntime {
    fn visit_item_fn_mut(&mut self, function: &mut ItemFn) {
        function.attrs.retain(|attr| !is_tauri_command(attr));
        match function.sig.ident.to_string().as_str() {
            "resolve_input_helper_path" => {
                function.block = Box::new(parse_quote!({ service_image::current_exe() }));
            }
            "install_windows_input_service" => {
                let statements = &mut function.block.stmts;
                let copy: Stmt = parse_quote! {
                    let protected_helper_path = install_protected_input_helper(helper_path)?;
                };
                let index = statements
                    .iter()
                    .position(|statement| *statement == copy)
                    .expect("upstream service image installation changed");
                statements[index] = parse_quote!(let protected_helper_path = helper_path.clone(););
            }
            "install_input_service" | "handle_process_control_args" => {
                let mut adapter = UseCurrentServiceExe::default();
                adapter.visit_item_fn_mut(function);
                assert_eq!(
                    adapter.replacements, 1,
                    "upstream {} changed; update service adaptation",
                    function.sig.ident
                );
            }
            _ => {}
        }
        // Preview may coexist with the running edition and must not probe UDP ports.
        let preview_guard = match function.sig.ident.to_string().as_str() {
            "choose_available_transport_port" => Some(parse_quote! {
                if desktop::is_preview() { return preferred; }
            }),
            "probe_local_ip_address" => Some(parse_quote! {
                if desktop::is_preview() { return Some(String::from("127.0.0.1")); }
            }),
            _ => None,
        };
        if let Some(guard) = preview_guard {
            function.block.stmts.insert(0, guard);
        }
        syn::visit_mut::visit_item_fn_mut(self, function);
    }

    fn visit_item_struct_mut(&mut self, item: &mut syn::ItemStruct) {
        if item.ident == "FileTransferProgress" {
            item.attrs.push(parse_quote!(#[derive(Deserialize)]));
        }
        syn::visit_mut::visit_item_struct_mut(self, item);
    }

    fn visit_fields_named_mut(&mut self, fields: &mut syn::FieldsNamed) {
        fields.named = std::mem::take(&mut fields.named)
            .into_iter()
            .filter(|field| {
                !field.ident.as_ref().is_some_and(|id| {
                    id == "runtime_toggle_menu_item" || id == "allow_explicit_quit"
                })
            })
            .collect();
        syn::visit_mut::visit_fields_named_mut(self, fields);
    }

    fn visit_expr_struct_mut(&mut self, expression: &mut syn::ExprStruct) {
        expression.fields = std::mem::take(&mut expression.fields).into_iter().filter(|field| {
            !matches!(&field.member, syn::Member::Named(id) if id == "runtime_toggle_menu_item" || id == "allow_explicit_quit")
        }).collect();
        syn::visit_mut::visit_expr_struct_mut(self, expression);
    }

    fn visit_path_mut(&mut self, path: &mut Path) {
        let spelling = path.to_token_stream().to_string();
        match spelling.as_str() {
            "tauri :: async_runtime :: spawn_blocking" => {
                *path = parse_quote!(tokio::task::spawn_blocking)
            }
            "tauri_plugin_global_shortcut :: Shortcut" => *path = parse_quote!(desktop::Shortcut),
            _ if path
                .segments
                .first()
                .is_some_and(|segment| segment.ident == "tauri")
                && path
                    .segments
                    .last()
                    .is_some_and(|segment| segment.ident == "State") =>
            {
                path.segments.first_mut().unwrap().ident = parse_quote!(desktop);
            }
            _ => {}
        }
        syn::visit_mut::visit_path_mut(self, path);
    }

    fn visit_expr_method_call_mut(&mut self, expression: &mut syn::ExprMethodCall) {
        if matches!(
            expression.method.to_string().as_str(),
            "state" | "try_state"
        ) && expression
            .turbofish
            .as_ref()
            .is_some_and(|args| args.args.to_token_stream().to_string() == "AppRuntime")
        {
            expression.turbofish = None;
        }
        syn::visit_mut::visit_expr_method_call_mut(self, expression);
    }
}

#[derive(Default)]
struct UseCurrentServiceExe {
    replacements: usize,
}

impl VisitMut for UseCurrentServiceExe {
    fn visit_local_mut(&mut self, local: &mut syn::Local) {
        if let Some(init) = &mut local.init {
            let sidecar = parse_quote!(arg_value(&args, HELPER_PATH_ARG)
                .map(PathBuf::from)
                .or_else(|| resolve_input_helper_path().ok()));
            if *init.expr == sidecar {
                // Resolve the executable again after elevation using the running image.
                init.expr = parse_quote!(resolve_input_helper_path().ok());
                self.replacements += 1;
            }
        }
        syn::visit_mut::visit_local_mut(self, local);
    }

    fn visit_expr_array_mut(&mut self, array: &mut syn::ExprArray) {
        let path_flag: syn::Expr = parse_quote!(HELPER_PATH_ARG.into());
        if let Some(index) = array.elems.iter().position(|expr| *expr == path_flag) {
            let path_value: syn::Expr = parse_quote!(helper_path.to_string_lossy().into_owned());
            assert_eq!(array.elems.iter().nth(index + 1), Some(&path_value));
            array.elems = std::mem::take(&mut array.elems)
                .into_iter()
                .enumerate()
                .filter_map(|(i, expr)| (i != index && i != index + 1).then_some(expr))
                .collect();
            self.replacements += 1;
        }
        syn::visit_mut::visit_expr_array_mut(self, array);
    }
}

fn is_tauri_command(attr: &Attribute) -> bool {
    attr.path()
        .segments
        .first()
        .is_some_and(|segment| segment.ident == "tauri")
}
