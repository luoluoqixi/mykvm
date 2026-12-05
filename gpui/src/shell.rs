use crate::{
    desktop::{self, AppHandle, Event},
    ui::MainView,
};
use gpui_kit::*;
use std::sync::atomic::Ordering;

struct Shell {
    app: AppHandle,
    main_window: Option<AnyWindowHandle>,
    view: Option<Entity<MainView>>,
    quitting: bool,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    tray: Option<NativeTray>,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    shortcuts: Option<global_hotkey::GlobalHotKeyManager>,
}

impl Global for Shell {}

#[cfg(any(target_os = "windows", target_os = "macos"))]
struct NativeTray {
    icon: tray_icon::TrayIcon,
    toggle: tray_icon::menu::MenuItem,
    hide: tray_icon::menu::MenuItem,
}

pub(crate) fn run(preview_dir: Option<std::path::PathBuf>) -> anyhow::Result<()> {
    let (sender, receiver) = async_channel::unbounded();
    let host = AppHandle::new(sender, preview_dir);
    host.initialize()?;
    let auto_start = !std::env::args_os().any(|arg| arg == "--no-start");
    let application = application()
        .with_assets(assets::Assets)
        .with_quit_mode(QuitMode::Explicit);
    application.on_reopen(show);
    application.run(move |cx| {
        init(cx);
        MainView::bind_keys(cx);
        cx.set_global(Shell {
            app: host.clone(),
            main_window: None,
            view: None,
            quitting: false,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            tray: None,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            shortcuts: None,
        });
        show(cx);
        cx.defer(move |cx| {
            if host.is_preview() {
                return;
            }
            install_native_controls(&host, cx);
            #[cfg(target_os = "macos")]
            watch_displays(&host);
            if auto_start {
                let app = host.clone();
                desktop::run_command(
                    move || {
                        crate::start_runtime(app.clone(), app.state())?;
                        sync_shortcuts(&app)
                    },
                    &host,
                );
            }
        });
        cx.spawn(async move |cx| {
            while let Ok(event) = receiver.recv().await {
                let _ = cx.update(|cx| dispatch(event, cx));
            }
        })
        .detach();
    });
    Ok(())
}

pub(crate) fn sync_shortcuts(app: &AppHandle) -> Result<(), String> {
    crate::sync_runtime_toggle_shortcut(app)?;
    crate::sync_screen_switch_shortcuts(app)?;
    crate::sync_clipboard_paste_shortcut(app)
}

fn show(cx: &mut App) {
    let Some(shell) = cx.try_global::<Shell>() else {
        return;
    };
    if shell.quitting {
        return;
    }
    let app = shell.app.clone();
    if let Some(handle) = shell.main_window {
        if cx
            .update_window(handle, |_, window, _| window.activate_window())
            .is_ok()
        {
            cx.activate(true);
            return;
        }
    }
    let display = cx.primary_display();
    let visible = display.as_ref().map(|display| display.visible_bounds());
    let display_id = display.as_ref().map(|display| display.id());
    let width = visible
        .map(|bounds| (bounds.size.width - px(32.)).min(px(760.)).max(px(240.)))
        .unwrap_or(px(760.));
    let height = visible
        .map(|bounds| (bounds.size.height - px(64.)).min(px(620.)).max(px(200.)))
        .unwrap_or(px(620.));
    let options = WindowOptions {
        display_id,
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            display_id,
            size(width, height),
            cx,
        ))),
        window_min_size: Some(size(width.min(px(340.)), height.min(px(290.)))),
        titlebar: Some(TitlebarOptions {
            title: Some(
                if app.is_preview() {
                    "MyKVM Preview"
                } else {
                    "MyKVM"
                }
                .into(),
            ),
            ..component::TitleBar::title_bar_options()
        }),
        ..component::TitleBar::window_options()
    };
    match open_window(options, cx, |window, cx| {
        let app = app.clone();
        cx.new(|cx| MainView::new(app, window, cx))
    }) {
        Ok((handle, view)) => {
            let shell = cx.global_mut::<Shell>();
            shell.main_window = Some(handle);
            shell.view = Some(view);
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            if let Some(tray) = &shell.tray {
                tray.hide.set_enabled(true);
            }
            app.state()
                .main_window_visible
                .store(true, Ordering::Relaxed);
            let _ = cx.update_window(handle, |_, window, cx| {
                window.on_window_should_close(cx, close_window);
            });
            cx.activate(true);
        }
        Err(error) => {
            log::error!("Could not open MyKVM window: {error:#}");
            quit(cx);
        }
    }
}

fn close_window(_: &mut Window, cx: &mut App) -> bool {
    let shell = cx.global_mut::<Shell>();
    if shell.quitting {
        return false;
    }
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    if let Some(tray) = &shell.tray {
        tray.hide.set_enabled(false);
        shell.main_window = None;
        shell.view = None;
        let state = shell.app.state();
        state.main_window_visible.store(false, Ordering::Relaxed);
        state.main_window_focused.store(false, Ordering::Relaxed);
        return true;
    }
    cx.defer(quit);
    false
}

pub(crate) fn close_from_title_bar(window: &mut Window, cx: &mut App) {
    if close_window(window, cx) {
        window.remove_window();
    }
}

fn quit(cx: &mut App) {
    let shell = cx.global_mut::<Shell>();
    if shell.quitting {
        return;
    }
    shell.quitting = true;
    let app = shell.app.clone();
    cx.spawn(async move |cx| {
        cx.background_executor()
            .spawn(async move {
                let _guard = desktop::OPERATIONS
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !app.is_preview() {
                    app.state().hand_off_network();
                }
            })
            .await;
        let _ = cx.update(|cx| cx.quit());
    })
    .detach();
}

fn with_main_view(cx: &mut App, update: impl FnOnce(&mut MainView, &mut Context<MainView>)) {
    if let Some(view) = cx.global::<Shell>().view.clone() {
        view.update(cx, update);
    }
}

fn dispatch(event: Event, cx: &mut App) {
    match event {
        Event::Show => {
            show(cx);
            if let (Some(window), Some(view)) = {
                let shell = cx.global::<Shell>();
                (shell.main_window, shell.view.clone())
            } {
                let _ = window.update(cx, |_, window, cx| {
                    view.update(cx, |view, cx| view.refresh_pairing_on_show(window, cx));
                });
            }
        }
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        Event::Hide => {
            let shell = cx.global::<Shell>();
            if shell.tray.is_some() {
                if let Some(handle) = shell.main_window {
                    let _ = cx.update_window(handle, |_, window, cx| {
                        close_from_title_bar(window, cx);
                    });
                }
            }
        }
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        Event::RuntimeStateChanged(started) => {
            if let Some(tray) = &cx.global::<Shell>().tray {
                tray.toggle
                    .set_text(crate::runtime_toggle_menu_label(started));
                let _ = tray
                    .icon
                    .set_tooltip(Some(crate::runtime_tray_tooltip(started)));
            }
        }
        Event::Quit => quit(cx),
        Event::Main(callback) => callback(),
        Event::Notice(message) => {
            log::warn!("{message}");
            with_main_view(cx, |view, cx| view.notice(message, cx));
        }
        Event::Transfer(progress) => {
            with_main_view(cx, |view, cx| view.transfer(progress, cx));
        }
        Event::Shortcut(shortcut) => {
            let app = cx.global::<Shell>().app.clone();
            let host = app.clone();
            desktop::run_command(move || crate::route_global_shortcut(&host, &shortcut), &app);
        }
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        Event::Register(shortcut, register) => {
            let Some(manager) = &cx.global::<Shell>().shortcuts else {
                return;
            };
            let result = if register {
                manager.register(shortcut)
            } else {
                manager.unregister(shortcut)
            };
            if let Err(error) = result {
                log::warn!("Global shortcut {shortcut}: {error}");
                with_main_view(cx, |view, cx| {
                    view.notice(format!("快捷键 {shortcut}: {error}"), cx)
                });
            } else {
                desktop::track_shortcut(shortcut, register);
            }
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn install_native_controls(app: &AppHandle, cx: &mut App) {
    use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
    use tray_icon::{
        menu::{Menu, MenuEvent, MenuItem},
        MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
    };

    match GlobalHotKeyManager::new() {
        Ok(manager) => {
            cx.global_mut::<Shell>().shortcuts = Some(manager);
            let host = app.clone();
            GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
                if event.state == HotKeyState::Pressed {
                    if let Some(shortcut) = desktop::registered_shortcut(event.id) {
                        let _ = host.dispatch(Event::Shortcut(shortcut));
                    }
                }
            }));
        }
        Err(error) => log::warn!("Global shortcuts unavailable: {error}"),
    }

    let started = app.state().runtime_status().started;
    let window_open = cx.global::<Shell>().main_window.is_some();
    let create_tray = || -> anyhow::Result<NativeTray> {
        let menu = Menu::new();
        menu.append(&MenuItem::with_id("show", "显示主窗口", true, None))?;
        let toggle = MenuItem::with_id(
            "toggle",
            crate::runtime_toggle_menu_label(started),
            true,
            None,
        );
        let hide = MenuItem::with_id("hide", "隐藏到托盘", window_open, None);
        menu.append(&toggle)?;
        menu.append(&hide)?;
        menu.append(&MenuItem::with_id("quit", "退出 MyKVM", true, None))?;
        let image = image::load_from_memory(include_bytes!("../../src-tauri/icons/32x32.png"))?
            .into_rgba8();
        let (width, height) = image.dimensions();
        let icon = tray_icon::Icon::from_rgba(image.into_raw(), width, height)?;
        let icon = TrayIconBuilder::new()
            .with_id("mykvm-gpui")
            .with_tooltip(crate::runtime_tray_tooltip(started))
            .with_icon(icon)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()?;
        Ok(NativeTray { icon, toggle, hide })
    };

    match create_tray() {
        Ok(tray) => {
            cx.global_mut::<Shell>().tray = Some(tray);
            let host = app.clone();
            MenuEvent::set_event_handler(Some(move |event: MenuEvent| match event.id.0.as_str() {
                "show" => {
                    let _ = host.dispatch(Event::Show);
                }
                "hide" => {
                    let _ = host.dispatch(Event::Hide);
                }
                "quit" => {
                    let _ = host.dispatch(Event::Quit);
                }
                "toggle" => {
                    let app = host.clone();
                    desktop::run_command(
                        move || {
                            crate::toggle_runtime_from_app(&app).and_then(|_| sync_shortcuts(&app))
                        },
                        &host,
                    );
                }
                _ => {}
            }));
            let host = app.clone();
            TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
                if matches!(event, TrayIconEvent::Click { ref id, button: MouseButton::Left,
                    button_state: MouseButtonState::Up, .. } if id.0 == "mykvm-gpui")
                {
                    let _ = host.dispatch(Event::Show);
                }
            }));
        }
        Err(error) => log::warn!("Tray unavailable: {error:#}"),
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn install_native_controls(_: &AppHandle, _: &mut App) {}

#[cfg(target_os = "macos")]
fn watch_displays(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        let mut previous = crate::macos_display_fingerprint();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            let displays = crate::macos_display_fingerprint();
            if displays != previous {
                previous = displays;
                let host = app.clone();
                if app
                    .run_on_main_thread(move || crate::refresh_local_screens(&host))
                    .is_err()
                {
                    break;
                }
            }
        }
    });
}
