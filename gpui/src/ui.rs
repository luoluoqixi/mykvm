use crate::{
    desktop::{self, AppHandle, Event},
    AppStateSnapshot, Device, LanPeer, LayoutState, Screen,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    component::{
        button::{Button, ButtonCustomVariant, ButtonGroup, ButtonVariants},
        h_flex,
        input::{Input, InputState},
        menu::{DropdownMenu, PopupMenuItem},
        progress::Progress,
        scroll::ScrollableElement,
        switch::Switch,
        tab::{Tab, TabBar},
        tag::Tag,
        v_flex, ActiveTheme, Disableable, Icon, IconName, Selectable, Sizable, StyledExt, TitleBar,
    },
    *,
};
use std::{sync::atomic::Ordering, time::Duration};

#[derive(Clone, Copy)]
struct Locale {
    english: bool,
}

impl Locale {
    fn from_layout(layout: &LayoutState) -> Self {
        Self {
            english: layout.language == "en",
        }
    }

    fn label(self, chinese: &'static str, english: &'static str) -> &'static str {
        if self.english {
            english
        } else {
            chinese
        }
    }
}

macro_rules! localized_format {
    ($locale:expr, $chinese:literal, $english:literal $(, $arg:expr)* $(,)?) => {
        if $locale.english { format!($english $(, $arg)*) } else { format!($chinese $(, $arg)*) }
    };
}

mod settings;

actions!(mykvm, [ZoomIn, ZoomOut, ResetZoom]);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Devices,
    Layout,
    Settings,
}

pub(crate) struct MainView {
    app: AppHandle,
    snapshot: AppStateSnapshot,
    page: Page,
    host: Entity<InputState>,
    code: Entity<InputState>,
    position_x: Entity<InputState>,
    position_y: Entity<InputState>,
    pairing_host: Option<String>,
    selected_screen: Option<String>,
    transfer: Option<crate::FileTransferProgress>,
    notice: Option<String>,
    busy: Option<&'static str>,
    zoom: f32,
    settings: settings::SettingsState,
    _activation: Subscription,
    _appearance: Subscription,
    _refresh: Task<()>,
}

impl MainView {
    fn locale(&self) -> Locale {
        Locale::from_layout(&self.snapshot.layout)
    }

    pub(crate) fn bind_keys(cx: &mut App) {
        let [increase, decrease, reset] = if cfg!(target_os = "macos") {
            ["cmd-=", "cmd--", "cmd-0"]
        } else {
            ["ctrl-=", "ctrl--", "ctrl-0"]
        };
        cx.bind_keys([
            KeyBinding::new(increase, ZoomIn, Some("MyKvm")),
            KeyBinding::new(decrease, ZoomOut, Some("MyKvm")),
            KeyBinding::new(reset, ResetZoom, Some("MyKvm")),
        ]);
    }

    pub(crate) fn new(app: AppHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = app.state();
        state
            .main_window_focused
            .store(window.is_window_active(), Ordering::Relaxed);
        let activation = cx.observe_window_activation(window, move |_, window, _| {
            state
                .main_window_focused
                .store(window.is_window_active(), Ordering::Relaxed);
        });
        let zoom = app
            .app_config_dir()
            .ok()
            .and_then(|dir| std::fs::read_to_string(dir.join("gpui-zoom")).ok())
            .and_then(|value| value.parse::<f32>().ok())
            .filter(|zoom| (10. ..=18.).contains(zoom))
            .unwrap_or(14.);
        window.set_rem_size(px(zoom));
        let snapshot = state.snapshot();
        let locale = Locale::from_layout(&snapshot.layout);
        settings::apply_theme(&snapshot.layout.theme_mode, Some(window), cx);
        let appearance = window.observe_window_appearance(move |window, cx| {
            if state.layout_snapshot().theme_mode == "system" {
                settings::apply_theme("system", Some(window), cx);
            }
        });
        let settings = settings::SettingsState::new(&app, &snapshot.layout, window, cx);
        let refresh = cx.spawn(async move |view, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(900))
                .await;
            let sample = view
                .update(cx, |view, _| {
                    view.page == Page::Settings && view.snapshot.layout.performance_monitor
                })
                .unwrap_or(false);
            let (snapshot, performance) = cx
                .background_executor()
                .spawn(async move {
                    (
                        state.snapshot(),
                        sample.then(|| settings::Performance::read(state)).flatten(),
                    )
                })
                .await;
            if view
                .update(cx, |view, cx| {
                    view.snapshot = snapshot;
                    view.settings.record_performance(performance);
                    cx.notify();
                })
                .is_err()
            {
                break;
            }
        });
        Self {
            app,
            snapshot,
            page: Page::Devices,
            host: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(locale.label("IP 地址或主机名", "IP address or hostname"))
            }),
            code: cx.new(|cx| {
                InputState::new(window, cx).placeholder(locale.label("配对码", "Pairing code"))
            }),
            position_x: cx.new(|cx| InputState::new(window, cx).placeholder("X")),
            position_y: cx.new(|cx| InputState::new(window, cx).placeholder("Y")),
            pairing_host: None,
            selected_screen: None,
            transfer: None,
            notice: None,
            busy: None,
            zoom,
            settings,
            _activation: activation,
            _appearance: appearance,
            _refresh: refresh,
        }
    }

    pub(crate) fn notice(&mut self, message: String, cx: &mut Context<Self>) {
        self.notice = Some(message);
        cx.notify();
    }

    pub(crate) fn transfer(&mut self, progress: serde_json::Value, cx: &mut Context<Self>) {
        if let Ok(progress) = serde_json::from_value(progress) {
            self.transfer = Some(progress);
            cx.notify();
        }
    }

    fn run<T: Send + 'static>(
        &mut self,
        label: &'static str,
        work: impl FnOnce(AppHandle) -> Result<T, String> + Send + 'static,
        finish: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.busy.is_some() || self.app.is_preview() {
            return;
        }
        self.busy = Some(label);
        self.notice = None;
        let app = self.app.clone();
        cx.notify();
        cx.spawn(async move |view, cx| {
            let (result, snapshot) = cx
                .background_executor()
                .spawn(async move {
                    let _guard = desktop::OPERATIONS
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let result = work(app.clone());
                    (result, app.state().snapshot())
                })
                .await;
            let _ = view.update(cx, |view, cx| {
                view.busy = None;
                view.snapshot = snapshot;
                match result {
                    Ok(value) => finish(view, value, cx),
                    Err(error) => view.notice(error, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn edit_layout(
        &mut self,
        edit: impl FnOnce(&mut LayoutState) + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let locale = self.locale();
        self.run(
            locale.label("正在保存…", "Saving…"),
            move |app| {
                let mut layout = app.state().layout_snapshot();
                edit(&mut layout);
                crate::save_layout(layout, app.state()).map(|_| ())
            },
            |_, (), _| {},
            cx,
        );
    }

    fn toggle_runtime(&mut self, cx: &mut Context<Self>) {
        let locale = self.locale();
        self.run(
            locale.label("正在切换共享…", "Changing sharing state…"),
            |app| {
                crate::toggle_runtime_from_app(&app)?;
                crate::shell::sync_shortcuts(&app)
            },
            |_, (), _| {},
            cx,
        );
    }

    fn pair(&mut self, host: String, cx: &mut Context<Self>) {
        let locale = self.locale();
        if host.is_empty() {
            self.notice(
                locale
                    .label(
                        "请输入设备的 IP 地址或主机名。",
                        "Enter the device’s IP address or hostname.",
                    )
                    .into(),
                cx,
            );
            return;
        }
        self.run(
            locale.label("正在请求配对…", "Requesting pairing…"),
            move |app| {
                crate::request_lan_pairing(host.clone(), app.state())?;
                Ok(host)
            },
            |this, host, _| this.pairing_host = Some(host),
            cx,
        );
    }

    fn confirm_pair(&mut self, cx: &mut Context<Self>) {
        let locale = self.locale();
        let Some(host) = self.pairing_host.clone() else {
            return;
        };
        let code = self.code.read(cx).value().trim().to_owned();
        if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
            self.notice(
                locale
                    .label(
                        "请输入受控端显示的 6 位数字。",
                        "Enter the 6-digit code shown on the client.",
                    )
                    .into(),
                cx,
            );
            return;
        }
        self.run(
            locale.label("正在确认配对…", "Confirming pairing…"),
            move |app| {
                let peer = crate::confirm_lan_pairing(host, code, app.state())?;
                add_peer(&app, peer)
            },
            |this, (), _| {
                this.pairing_host = None;
                this.page = Page::Layout;
            },
            cx,
        );
    }

    fn show_screen(&mut self, screen: &Screen, window: &mut Window, cx: &mut Context<Self>) {
        self.selected_screen = Some(screen.id.clone());
        self.position_x.update(cx, |input, cx| {
            input.set_value(screen.x.to_string(), window, cx)
        });
        self.position_y.update(cx, |input, cx| {
            input.set_value(screen.y.to_string(), window, cx)
        });
        cx.notify();
    }

    fn save_screen(&mut self, cx: &mut Context<Self>) {
        let locale = self.locale();
        let Some(id) = self.selected_screen.clone() else {
            return;
        };
        let x = self.position_x.read(cx).value().trim().parse::<i32>();
        let y = self.position_y.read(cx).value().trim().parse::<i32>();
        let (Ok(x), Ok(y)) = (x, y) else {
            self.notice(
                locale
                    .label("X 和 Y 必须是整数。", "X and Y must be integers.")
                    .into(),
                cx,
            );
            return;
        };
        if x.unsigned_abs() > 100_000 || y.unsigned_abs() > 100_000 {
            self.notice(
                locale
                    .label(
                        "屏幕坐标必须在 ±100000 范围内。",
                        "Display coordinates must be within ±100000.",
                    )
                    .into(),
                cx,
            );
            return;
        }
        self.edit_layout(
            move |layout| {
                if let Some(screen) = layout
                    .devices
                    .iter_mut()
                    .flat_map(|device| &mut device.screens)
                    .find(|screen| screen.id == id)
                {
                    screen.x = x;
                    screen.y = y;
                }
            },
            cx,
        );
    }

    fn send_files(&mut self, device: &Device, window: &mut Window, cx: &mut Context<Self>) {
        let locale = self.locale();
        let id = device.id.clone();
        let task = rfd::AsyncFileDialog::new()
            .set_title(locale.label("选择要发送的文件", "Choose files to send"))
            .set_parent(window)
            .pick_files();
        cx.spawn(async move |view, cx| {
            let Some(files) = task.await else { return };
            let paths = files
                .iter()
                .map(|file| file.path().to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            let _ = view.update(cx, |view, cx| {
                view.run(
                    locale.label("正在发送文件…", "Sending files…"),
                    move |app| crate::send_files_to_device(id, paths, app.state()),
                    move |view, summary, cx| {
                        view.notice(
                            localized_format!(
                                locale,
                                "已向 {} 发送 {} 个文件。",
                                "Sent to {}: {} file(s).",
                                summary.target_name,
                                summary.file_count
                            ),
                            cx,
                        );
                    },
                    cx,
                );
            });
        })
        .detach();
    }

    fn set_zoom(&mut self, zoom: f32, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom = zoom.clamp(10., 18.);
        window.set_rem_size(px(self.zoom));
        if let Ok(directory) = self.app.app_config_dir() {
            if let Err(error) = std::fs::write(directory.join("gpui-zoom"), self.zoom.to_string()) {
                log::warn!("Could not save interface zoom: {error}");
            }
        }
        cx.notify();
    }

    fn is_busy(&self) -> bool {
        self.busy.is_some() || self.app.is_preview()
    }

    fn render_devices(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = self.locale();
        let runtime = &self.snapshot.runtime;
        let layout = &self.snapshot.layout;
        let is_controller = layout.machine_role == "server";
        let busy = self.is_busy();
        let local = &runtime.discovery.local_peer;
        let local_address = format!("{}:{}", local.ip, runtime.discovery.port);
        let mut body = v_flex()
            .gap_4()
            .child(page_title(locale.label("设备", "Devices")))
            .child(device_row(
                &local.name,
                &device_metadata(&local.platform, &local_address, local.screens.len(), locale),
                DeviceStatus::Local,
                locale,
                cx,
            ));

        if runtime.pairing.state == "requested" {
            body = body.child(
                surface(cx)
                    .gap_2()
                    .p_3()
                    .child(localized_format!(
                        locale,
                        "{} 请求配对",
                        "{} requested pairing",
                        runtime.pairing.requester_name
                    ))
                    .child(
                        div()
                            .text_2xl()
                            .font_semibold()
                            .child(runtime.pairing.code.clone()),
                    )
                    .child(
                        Button::new("dismiss-pairing")
                            .small()
                            .outline()
                            .label(locale.label("拒绝", "Decline"))
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.run(
                                    locale.label("正在拒绝…", "Declining…"),
                                    |app| crate::dismiss_pairing_request(app.state()),
                                    |_, _, _| {},
                                    cx,
                                );
                            })),
                    ),
            );
        }

        if !is_controller {
            let controllers = layout
                .paired_controllers
                .iter()
                .map(|controller| controller.name.as_str())
                .collect::<Vec<_>>()
                .join("、");
            return body
                .child(section_title(locale.label("控制端", "Controller")))
                .child(if controllers.is_empty() {
                    empty_row(
                        IconName::Network,
                        locale.label("等待控制端发起配对", "Waiting for a controller to pair"),
                        cx,
                    )
                } else {
                    empty_row(
                        IconName::Network,
                        &localized_format!(
                            locale,
                            "已配对：{controllers}",
                            "Paired: {controllers}"
                        ),
                        cx,
                    )
                });
        }

        let paired = layout
            .devices
            .iter()
            .filter(|device| device.role != "local");
        body = body.child(section_title(locale.label("已添加设备", "Added devices")));
        if paired.clone().next().is_none() {
            body = body.child(empty_row(
                IconName::Network,
                locale.label("暂无远程设备", "No remote devices"),
                cx,
            ));
        }
        for device in paired {
            let device_id = device.id.clone();
            let send_to = device.clone();
            let view = cx.entity().downgrade();
            let repair_host = device.host.clone();
            let can_send = layout.file_transfer_enabled
                && device.online
                && !device.transport_public_key.is_empty();
            body = body.child(
                device_row(
                    &device.name,
                    &device_metadata(&device.platform, &device.host, device.screens.len(), locale),
                    if !device.online {
                        DeviceStatus::Offline
                    } else if device.input_ready {
                        DeviceStatus::Ready
                    } else {
                        DeviceStatus::Online
                    },
                    locale,
                    cx,
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .gap_1()
                        .child(
                            Button::new(id("send", &device.id))
                                .small()
                                .ghost()
                                .icon(IconName::File)
                                .tooltip(locale.label("发送文件…", "Send files…"))
                                .accessibility_label(localized_format!(
                                    locale,
                                    "向 {} 发送文件",
                                    "Send files to {}",
                                    device.name
                                ))
                                .disabled(busy || !can_send)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.send_files(&send_to, window, cx)
                                })),
                        )
                        .child(
                            Button::new(id("device-actions", &device.id))
                                .small()
                                .ghost()
                                .icon(IconName::Ellipsis)
                                .tooltip(locale.label("设备操作", "Device actions"))
                                .accessibility_label(localized_format!(
                                    locale,
                                    "{} 的设备操作",
                                    "Device actions for {}",
                                    device.name
                                ))
                                .disabled(busy)
                                .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                                    let repair_host = repair_host.clone();
                                    let device_id = device_id.clone();
                                    let view = view.clone();
                                    let repair_view = view.clone();
                                    menu.item(
                                        PopupMenuItem::new(
                                            locale.label("重新配对…", "Pair again…"),
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                let _ = repair_view.update(cx, |this, cx| {
                                                    this.pair(repair_host.clone(), cx)
                                                });
                                            },
                                        ),
                                    )
                                    .item(PopupMenuItem::separator())
                                    .item(
                                        PopupMenuItem::new(
                                            locale.label("移除设备", "Remove device"),
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                let _ = view.update(cx, |this, cx| {
                                                    this.remove_device(device_id.clone(), cx)
                                                });
                                            },
                                        ),
                                    )
                                }),
                        ),
                ),
            );
        }

        let mut add = v_flex()
            .gap_2()
            .child(section_title(locale.label("添加设备", "Add devices")));
        if let Some(host) = &self.pairing_host {
            add = add.child(
                surface(cx)
                    .p_3()
                    .gap_2()
                    .child(localized_format!(
                        locale,
                        "与 {host} 配对",
                        "Pair with {host}"
                    ))
                    .child(Input::new(&self.code).small())
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                Button::new("confirm-pair")
                                    .small()
                                    .info()
                                    .label(locale.label("确认配对", "Confirm pairing"))
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, _, cx| this.confirm_pair(cx))),
                            )
                            .child(
                                Button::new("cancel-pair")
                                    .small()
                                    .ghost()
                                    .label(locale.label("取消", "Cancel"))
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.pairing_host = None;
                                        this.code.update(cx, |input, cx| {
                                            input.set_value("", window, cx)
                                        });
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        } else {
            add = add.child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        div()
                            .flex_1()
                            .min_w_32()
                            .child(Input::new(&self.host).small()),
                    )
                    .child(
                        Button::new("pair-by-host")
                            .small()
                            .info()
                            .label(locale.label("按地址配对…", "Pair by address…"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let host = this.host.read(cx).value().trim().to_owned();
                                this.pair(host, cx);
                            })),
                    )
                    .child(
                        Button::new("scan")
                            .small()
                            .outline()
                            .icon(IconName::RefreshCw)
                            .label(locale.label("扫描局域网", "Scan LAN"))
                            .loading(self.busy == Some(locale.label("正在扫描…", "Scanning…")))
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.run(
                                    locale.label("正在扫描…", "Scanning…"),
                                    |app| desktop::block_on(crate::scan_lan_peers(app.state())),
                                    |_, _, _| {},
                                    cx,
                                );
                            })),
                    ),
            );
        }
        for peer in runtime.discovery.peers.iter().filter(|peer| {
            peer.machine_role == "client"
                && !layout.devices.iter().any(|device| {
                    device.role != "local"
                        && crate::device_matches_peer(device, peer, &layout.cluster_id)
                })
        }) {
            let peer = peer.clone();
            let host = peer_address(&peer);
            add = add.child(
                device_row(
                    &peer.name,
                    &device_metadata(&peer.platform, &host, peer.screens.len(), locale),
                    DeviceStatus::Online,
                    locale,
                    cx,
                )
                .child(
                    Button::new(id("pair", &peer.id))
                        .small()
                        .outline()
                        .label(if peer.pairing_required {
                            locale.label("配对…", "Pair…")
                        } else {
                            locale.label("添加", "Add")
                        })
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if peer.pairing_required {
                                this.pair(host.clone(), cx);
                            } else {
                                let peer = peer.clone();
                                this.run(
                                    locale.label("正在添加设备…", "Adding device…"),
                                    move |app| add_peer(&app, peer),
                                    |this, (), _| this.page = Page::Layout,
                                    cx,
                                );
                            }
                        })),
                ),
            );
        }
        body.child(add)
    }

    fn remove_device(&mut self, id: String, cx: &mut Context<Self>) {
        self.edit_layout(
            move |layout| {
                layout.devices.retain(|device| device.id != id);
                if layout.active_device_id == id {
                    layout.active_device_id = "local-device".into();
                    layout.selected_screen_id = layout
                        .devices
                        .iter()
                        .find(|device| device.role == "local")
                        .and_then(|device| device.screens.first())
                        .map(|screen| screen.id.clone())
                        .unwrap_or_default();
                }
            },
            cx,
        );
    }

    fn render_layout(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = self.locale();
        let layout = &self.snapshot.layout;
        let screens = layout
            .devices
            .iter()
            .flat_map(|device| device.screens.iter().map(move |screen| (device, screen)))
            .collect::<Vec<_>>();
        let mut body = v_flex()
            .gap_4()
            .child(page_title(locale.label("屏幕布局", "Display layout")));
        if screens.is_empty() {
            return body.child(empty_row(
                IconName::LayoutDashboard,
                locale.label("没有可用屏幕", "No available displays"),
                cx,
            ));
        }
        let local_count = screens
            .iter()
            .filter(|(device, _)| device.role == "local")
            .count();
        body = body.child(
            v_flex()
                .gap_2()
                .child(self.render_screen_preview(&screens, window, cx))
                .child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(Tag::info().small().child(localized_format!(
                            locale,
                            "本机 {local_count}",
                            "Local {local_count}"
                        )))
                        .child(Tag::secondary().small().child(localized_format!(
                            locale,
                            "远程 {}",
                            "Remote {}",
                            screens.len() - local_count
                        ))),
                ),
        );

        let selected = screens
            .iter()
            .find(|(_, screen)| self.selected_screen.as_deref() == Some(screen.id.as_str()));
        if let Some((_, screen)) = selected.filter(|_| layout.machine_role == "server") {
            body = body.child(
                surface(cx)
                    .p_3()
                    .gap_2()
                    .child(
                        section_title(localized_format!(
                            locale,
                            "{} · 位置",
                            "{} · Position",
                            screen.name
                        ))
                        .truncate(),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .items_end()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_16()
                                    .gap_1()
                                    .child(muted("X", cx))
                                    .child(Input::new(&self.position_x).small()),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_16()
                                    .gap_1()
                                    .child(muted("Y", cx))
                                    .child(Input::new(&self.position_y).small()),
                            )
                            .child(
                                Button::new("save-screen")
                                    .small()
                                    .info()
                                    .label(locale.label("保存位置", "Save position"))
                                    .disabled(self.is_busy())
                                    .on_click(cx.listener(|this, _, _, cx| this.save_screen(cx))),
                            ),
                    ),
            );
        }
        for device in layout
            .devices
            .iter()
            .filter(|device| !device.screens.is_empty())
        {
            let mut group = v_flex()
                .gap_2()
                .child(section_title(device.name.clone()).truncate());
            for screen in &device.screens {
                let screen = screen.clone();
                let selected = self.selected_screen.as_deref() == Some(screen.id.as_str());
                let label = format!(
                    "{} · {} × {} · ({}, {})",
                    screen.name, screen.width, screen.height, screen.x, screen.y
                );
                group = group.child(
                    Button::new(id("screen", &screen.id))
                        .small()
                        .custom(screen_style(device.role == "local", selected, cx))
                        .w_full()
                        .justify_start()
                        .min_w_0()
                        .overflow_hidden()
                        .accessibility_label(label.clone())
                        .tooltip(label)
                        .child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .gap_2()
                                .child(Icon::new(IconName::PanelBottom).small())
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_left()
                                        .truncate()
                                        .child(screen.name.clone()),
                                )
                                .child(
                                    muted(
                                        format!(
                                            "{} × {}  ·  {}, {}",
                                            screen.width, screen.height, screen.x, screen.y
                                        ),
                                        cx,
                                    )
                                    .truncate(),
                                ),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.show_screen(&screen, window, cx)
                        })),
                );
            }
            body = body.child(group);
        }
        body
    }

    fn render_screen_preview(
        &self,
        screens: &[(&Device, &Screen)],
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let locale = self.locale();
        let (min_x, min_y, max_x, max_y) = screens.iter().fold(
            (
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ),
            |(left, top, right, bottom), (_, screen)| {
                let (x, y) = (f64::from(screen.x), f64::from(screen.y));
                (
                    left.min(x),
                    top.min(y),
                    right.max(x + f64::from(screen.width.max(1))),
                    bottom.max(y + f64::from(screen.height.max(1))),
                )
            },
        );
        let rem = window.rem_size();
        let viewport = window.viewport_size();
        let height = (viewport.height * 0.43).clamp(rem * 11., rem * 21.);
        let width = content_width(window);
        let scale = (f64::from(f32::from((width - rem * 3.).max(px(1.)))) / (max_x - min_x))
            .min(f64::from(f32::from(height - rem * 2.5)) / (max_y - min_y));
        let to_px = |length: f64| px((length * scale) as f32);
        let grid = cx.theme().border.opacity(0.65);
        let step = rem * 1.5;
        let mut map = div()
            .relative()
            .w(to_px(max_x - min_x))
            .h(to_px(max_y - min_y));
        // Paint the selection last so it stays visible when screens overlap.
        for (selected, (device, screen)) in [false, true].into_iter().flat_map(|selected| {
            screens
                .iter()
                .filter(move |(_, screen)| {
                    (self.selected_screen.as_deref() == Some(screen.id.as_str())) == selected
                })
                .map(move |entry| (selected, entry))
        }) {
            let width = to_px(f64::from(screen.width.max(1)));
            let height = to_px(f64::from(screen.height.max(1)));
            let is_local = device.role == "local";
            let name = screen.name.clone();
            let status = if is_local {
                locale.label("本机", "Local")
            } else {
                locale.label("远程", "Remote")
            };
            let label = format!("{name} · {} · {status}", device.name);
            let screen = (*screen).clone();
            map = map.child(
                div()
                    .absolute()
                    .left(to_px(f64::from(screen.x) - min_x))
                    .top(to_px(f64::from(screen.y) - min_y))
                    .w(width)
                    .h(height)
                    .child(
                        Button::new(id("map-screen", &screen.id))
                            .small()
                            .custom(screen_style(is_local, selected, cx))
                            .size_full()
                            .min_w_0()
                            .h_full()
                            .px_0()
                            .overflow_hidden()
                            .border_1()
                            .border_color(if selected {
                                cx.theme().info
                            } else if is_local {
                                cx.theme().background.blend(cx.theme().info.opacity(0.5))
                            } else {
                                cx.theme()
                                    .border
                                    .blend(cx.theme().muted_foreground.opacity(0.3))
                            })
                            .accessibility_label(label.clone())
                            .tooltip(label)
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .max_w_full()
                                    .items_center()
                                    .gap_0p5()
                                    .when(width >= rem * 2.0 && height >= rem * 1.5, |view| {
                                        view.child(
                                            div()
                                                .max_w_full()
                                                .font_semibold()
                                                .text_xs()
                                                .truncate()
                                                .child(name),
                                        )
                                    })
                                    .when(width >= rem * 3.0 && height >= rem * 3.0, |view| {
                                        view.child(muted(status, cx))
                                    }),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.show_screen(&screen, window, cx)
                            })),
                    ),
            );
        }
        div()
            .relative()
            .w_full()
            .h(height)
            .flex()
            .items_center()
            .justify_center()
            .rounded_md()
            .overflow_hidden()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().muted)
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| {
                        let mut x = step;
                        while x < bounds.size.width {
                            window.paint_quad(fill(
                                Bounds::new(
                                    bounds.origin + point(x, px(0.)),
                                    size(px(1.), bounds.size.height),
                                ),
                                grid,
                            ));
                            x += step;
                        }
                        let mut y = step;
                        while y < bounds.size.height {
                            window.paint_quad(fill(
                                Bounds::new(
                                    bounds.origin + point(px(0.), y),
                                    size(bounds.size.width, px(1.)),
                                ),
                                grid,
                            ));
                            y += step;
                        }
                    },
                )
                .absolute()
                .size_full()
                .top_0()
                .left_0(),
            )
            .child(map)
    }

    fn render_settings(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = self.locale();
        let layout = &self.snapshot.layout;
        let busy = self.is_busy();
        let server = layout.machine_role == "server";
        let role = ButtonGroup::new("machine-role")
            .small()
            .outline()
            .disabled(busy)
            .child(
                Button::new("controller")
                    .label(locale.label("控制端", "Controller"))
                    .selected(server),
            )
            .child(
                Button::new("client")
                    .label(locale.label("受控端", "Client"))
                    .selected(!server),
            )
            .on_click(cx.listener(|this, clicks: &Vec<usize>, _, cx| {
                let Some(selection) = clicks.first() else {
                    return;
                };
                let role = if *selection == 0 { "server" } else { "client" };
                if this.snapshot.layout.machine_role != role {
                    this.edit_layout(move |layout| layout.machine_role = role.into(), cx);
                }
            }));
        let mut sharing = surface(cx)
            .child(setting_row(
                locale.label("本机角色", "This machine’s role"),
                role,
            ))
            .child(setting_separator(cx))
            .child(setting_row(
                locale.label("同步剪贴板", "Sync clipboard"),
                Switch::new("clipboard-sync")
                    .small()
                    .accessibility_label(locale.label("同步剪贴板", "Sync clipboard"))
                    .checked(layout.clipboard_sync)
                    .disabled(busy)
                    .on_change(cx.listener(|this, value: &bool, _, cx| {
                        let enabled = *value;
                        this.edit_layout(move |layout| layout.clipboard_sync = enabled, cx);
                    })),
            ))
            .child(setting_separator(cx))
            .child(setting_row(
                locale.label("文件传输", "File transfer"),
                Switch::new("files-enabled")
                    .small()
                    .accessibility_label(locale.label("文件传输", "File transfer"))
                    .checked(layout.file_transfer_enabled)
                    .disabled(busy)
                    .on_change(cx.listener(|this, value: &bool, _, cx| {
                        let enabled = *value;
                        this.edit_layout(move |layout| layout.file_transfer_enabled = enabled, cx);
                    })),
            ))
            .child(setting_separator(cx))
            .child(setting_row(
                locale.label("同步锁屏", "Sync screen lock"),
                Switch::new("lock-sync")
                    .small()
                    .accessibility_label(locale.label("同步锁屏", "Sync screen lock"))
                    .checked(layout.lock_sync)
                    .disabled(busy || !server)
                    .when(!server, |switch| {
                        switch.tooltip(
                            locale.label("仅控制端可更改此选项", "Available in controller mode"),
                        )
                    })
                    .on_change(cx.listener(|this, value: &bool, _, cx| {
                        let enabled = *value;
                        this.edit_layout(move |layout| layout.lock_sync = enabled, cx);
                    })),
            ));
        if !server && !layout.paired_controllers.is_empty() {
            sharing = sharing.child(setting_separator(cx)).child(setting_row(
                locale.label("已配对控制端", "Paired controllers"),
                Button::new("reset-pairing")
                    .small()
                    .outline()
                    .label(locale.label("清除配对…", "Clear pairing…"))
                    .disabled(busy)
                    .on_click(cx.listener(move |_, _, window, cx| {
                        let dialog = rfd::AsyncMessageDialog::new()
                            .set_title(locale.label("清除配对", "Clear pairing"))
                            .set_description(locale.label(
                                "清除所有已配对的控制端？",
                                "Remove all paired controllers?",
                            ))
                            .set_buttons(rfd::MessageButtons::YesNo)
                            .set_parent(window)
                            .show();
                        cx.spawn(async move |view, cx| {
                            let answer = dialog.await;
                            if answer == rfd::MessageDialogResult::Yes {
                                let _ = view.update(cx, |this, cx| {
                                    this.run(
                                        locale.label("正在清除配对…", "Clearing pairing…"),
                                        |app| crate::reset_pairing(app.state()),
                                        |_, _, _| {},
                                        cx,
                                    )
                                });
                            }
                        })
                        .detach();
                    })),
            ));
        }
        let zoom =
            h_flex()
                .gap_1()
                .child(
                    Button::new("zoom-out")
                        .small()
                        .outline()
                        .icon(IconName::Minus)
                        .tooltip(locale.label("缩小界面", "Zoom out"))
                        .accessibility_label(locale.label("缩小界面", "Zoom out"))
                        .disabled(self.zoom <= 10.)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_zoom(this.zoom - 1., window, cx)
                        })),
                )
                .child(
                    Button::new("zoom-reset")
                        .small()
                        .ghost()
                        .min_w_12()
                        .label(format!("{}%", (self.zoom / 14. * 100.).round()))
                        .tooltip(locale.label("重置界面缩放", "Reset zoom"))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.set_zoom(14., window, cx)),
                        ),
                )
                .child(
                    Button::new("zoom-in")
                        .small()
                        .outline()
                        .icon(IconName::Plus)
                        .tooltip(locale.label("放大界面", "Zoom in"))
                        .accessibility_label(locale.label("放大界面", "Zoom in"))
                        .disabled(self.zoom >= 18.)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_zoom(this.zoom + 1., window, cx)
                        })),
                );
        let diagnostic_actions = h_flex()
            .gap_2()
            .flex_wrap()
            .child(
                Button::new("copy-diagnostics")
                    .small()
                    .outline()
                    .icon(IconName::Copy)
                    .label(locale.label("复制诊断", "Copy diagnostics"))
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.run(
                            locale.label("正在生成诊断…", "Preparing diagnostics…"),
                            |app| crate::read_diagnostic_info(app.clone(), app.state()),
                            move |this, info, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(info.report));
                                this.notice(
                                    locale
                                        .label("诊断报告已复制。", "Diagnostics copied.")
                                        .into(),
                                    cx,
                                );
                            },
                            cx,
                        );
                    })),
            )
            .child(
                Button::new("logs")
                    .small()
                    .ghost()
                    .icon(IconName::FolderOpen)
                    .label(locale.label("日志目录", "Log folder"))
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.run(
                            locale.label("正在打开日志目录…", "Opening log folder…"),
                            crate::open_log_directory,
                            |_, (), _| {},
                            cx,
                        );
                    })),
            );

        let preferences = v_flex()
            .min_w_0()
            .flex_1()
            .gap_4()
            .child(
                v_flex()
                    .gap_2()
                    .child(section_title(locale.label("共享", "Sharing")))
                    .child(sharing),
            )
            .child(self.render_network_settings(cx))
            .child(self.render_appearance_settings(zoom, cx))
            .child(self.render_input_settings(cx));
        let diagnostics = v_flex()
            .min_w_0()
            .flex_1()
            .gap_2()
            .child(section_title(locale.label("诊断", "Diagnostics")))
            .child(
                surface(cx)
                    .p_3()
                    .gap_3()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(section_title(locale.label("连接", "Connection")))
                            .child(muted(self.snapshot.runtime.transport.detail.clone(), cx)),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(section_title(if server {
                                locale.label("输入捕获", "Input capture")
                            } else {
                                locale.label("输入接收", "Input reception")
                            }))
                            .child(muted(
                                if server {
                                    self.snapshot.runtime.capture.detail.clone()
                                } else {
                                    self.snapshot.runtime.inject.detail.clone()
                                },
                                cx,
                            )),
                    )
                    .child(diagnostic_actions.child(self.render_remote_logs(cx))),
            );
        let details = v_flex()
            .min_w_0()
            .flex_1()
            .gap_4()
            .child(self.render_machine_info(cx))
            .child(diagnostics)
            .child(self.render_performance_settings(cx));
        let split = content_width(window) >= window.rem_size() * 38.;
        v_flex()
            .gap_4()
            .child(page_title(locale.label("设置", "Settings")))
            .child(
                div()
                    .flex()
                    .gap_4()
                    .when(!split, |view| view.flex_col())
                    .child(preferences)
                    .child(details),
            )
            .child(
                h_flex().justify_end().child(
                    Button::new("quit")
                        .small()
                        .ghost()
                        .label(locale.label("退出 MyKVM", "Quit MyKVM"))
                        .on_click(cx.listener(|this, _, _, _| {
                            let _ = this.app.dispatch(Event::Quit);
                        })),
                ),
            )
    }
}

impl MainView {
    fn render_toolbar(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let locale = self.locale();
        let started = self.snapshot.runtime.started;
        let role = if self.snapshot.layout.machine_role == "server" {
            locale.label("控制端", "Controller")
        } else {
            locale.label("受控端", "Client")
        };
        let title = h_flex()
            .flex_shrink_0()
            .text_color(cx.theme().muted_foreground)
            .child(role);
        let toggle = Button::new("toggle-runtime")
            .small()
            .icon(if started {
                IconName::Square
            } else {
                IconName::Play
            })
            .label(if started {
                locale.label("停止共享", "Stop sharing")
            } else {
                locale.label("启动共享", "Start sharing")
            })
            .disabled(self.is_busy())
            .on_click(cx.listener(|this, _, _, cx| this.toggle_runtime(cx)));
        let toggle = if started {
            toggle.danger().outline()
        } else {
            toggle.info()
        };
        let status = h_flex()
            .gap_2()
            .flex_wrap()
            .child(if started {
                Tag::success()
                    .small()
                    .child(locale.label("共享中", "Sharing"))
            } else {
                Tag::secondary()
                    .small()
                    .child(locale.label("已停止", "Stopped"))
            })
            .child(toggle);
        let pages = [Page::Devices, Page::Layout, Page::Settings];
        let nav = TabBar::new("main-tabs")
            .segmented()
            .large()
            .selected_index(
                pages
                    .iter()
                    .position(|page| *page == self.page)
                    .unwrap_or(0),
            )
            .child(Tab::new().label(locale.label("设备", "Devices")))
            .child(Tab::new().label(locale.label("布局", "Layout")))
            .child(Tab::new().label(locale.label("设置", "Settings")))
            .on_click(cx.listener(move |this, index: &usize, _, cx| {
                if let Some(page) = pages.get(*index) {
                    this.page = *page;
                    cx.notify();
                }
            }));
        let wide = content_width(window) >= window.rem_size() * 36.;
        let toolbar = h_flex().gap_2().justify_between().child(title);
        let frame = v_flex().w_full().max_w(rems(64.)).mx_auto().gap_2();
        let frame = if wide {
            frame.child(toolbar.child(nav).child(status))
        } else {
            frame
                .child(toolbar.flex_wrap().child(status))
                .child(h_flex().child(nav))
        };
        v_flex()
            .flex_shrink_0()
            .px_4()
            .py_2()
            .bg(cx.theme().background)
            .border_b_1()
            .border_color(cx.theme().border)
            .child(frame)
    }

    fn render_status(&self, cx: &mut Context<Self>) -> Div {
        let locale = self.locale();
        let mut footer = v_flex()
            .px_4()
            .py_2()
            .gap_2()
            .flex_shrink_0()
            .bg(cx.theme().background)
            .border_t_1()
            .border_color(cx.theme().border);
        if let Some(progress) = &self.transfer {
            let percent =
                (100. * progress.sent_bytes as f64 / progress.total_bytes.max(1) as f64).min(100.);
            let transfer_id = progress.transfer_id.clone();
            let state = if progress.error.is_some() {
                locale
                    .label("传输未完成", "Transfer incomplete")
                    .to_string()
            } else if progress.done {
                locale.label("已发送", "Sent").to_string()
            } else {
                format!("{percent:.0}%")
            };
            footer = footer.child(
                h_flex()
                    .w_full()
                    .max_w(rems(64.))
                    .mx_auto()
                    .gap_2()
                    .child(icon_tile(IconName::File, false, cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(div().truncate().child(progress.file_name.clone()))
                            .when(!progress.done, |view| {
                                view.child(
                                    Progress::new("transfer-progress")
                                        .small()
                                        .value(percent as f32)
                                        .color(cx.theme().info)
                                        .accessibility_label(
                                            locale.label("文件传输进度", "File transfer progress"),
                                        ),
                                )
                            }),
                    )
                    .child(muted(state, cx).flex_shrink_0())
                    .child(if progress.done {
                        Button::new("dismiss-transfer")
                            .small()
                            .ghost()
                            .icon(IconName::Close)
                            .tooltip(locale.label("关闭传输状态", "Dismiss transfer status"))
                            .accessibility_label(
                                locale.label("关闭传输状态", "Dismiss transfer status"),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.transfer = None;
                                cx.notify();
                            }))
                    } else {
                        Button::new("cancel-transfer")
                            .small()
                            .outline()
                            .label(locale.label("取消传输", "Cancel transfer"))
                            .on_click(move |_, _, _| {
                                crate::cancel_file_transfer(transfer_id.clone());
                            })
                    }),
            );
        } else if let Some(label) = self.busy {
            footer = footer.child(muted(label, cx).w_full().max_w(rems(64.)).mx_auto());
        }
        footer.child(
            muted(concat!("GPUI v", env!("CARGO_PKG_VERSION")), cx)
                .w_full()
                .max_w(rems(64.))
                .mx_auto(),
        )
    }
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = self.locale();
        let content = match self.page {
            Page::Devices => self.render_devices(cx).into_any_element(),
            Page::Layout => self.render_layout(window, cx).into_any_element(),
            Page::Settings => self.render_settings(window, cx).into_any_element(),
        };
        v_flex()
            .size_full()
            .bg(cx.theme().muted.opacity(0.45))
            .text_color(cx.theme().foreground)
            .text_sm()
            .key_context("MyKvm")
            .on_action(
                cx.listener(|this, _: &ZoomIn, window, cx| {
                    this.set_zoom(this.zoom + 1., window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &ZoomOut, window, cx| {
                this.set_zoom(this.zoom - 1., window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ResetZoom, window, cx| this.set_zoom(14., window, cx)),
            )
            .when(
                !cfg!(target_os = "linux")
                    || matches!(window.window_decorations(), Decorations::Client { .. }),
                |view| {
                    view.child(
                        TitleBar::new()
                            .bg(cx.theme().background)
                            .on_close_window(|_, window, cx| {
                                crate::shell::close_from_title_bar(window, cx)
                            })
                            .child(
                                h_flex()
                                    .h_full()
                                    .gap_2()
                                    .font_medium()
                                    .child(Icon::new(IconName::Network).small())
                                    .child(if self.app.is_preview() {
                                        "MyKVM Preview"
                                    } else {
                                        "MyKVM"
                                    }),
                            ),
                    )
                },
            )
            .child(self.render_toolbar(window, cx))
            .child(
                div().flex_1().min_h_0().overflow_y_scrollbar().child(
                    v_flex().w_full().px_4().py_4().child(
                        v_flex()
                            .w_full()
                            .max_w(rems(64.))
                            .mx_auto()
                            .gap_3()
                            .when_some(self.notice.as_ref(), |body, notice| {
                                body.child(
                                    h_flex()
                                        .gap_2()
                                        .px_3()
                                        .py_2()
                                        .rounded_md()
                                        .bg(cx.theme().info.opacity(0.10))
                                        .border_1()
                                        .border_color(cx.theme().border)
                                        .child(Icon::new(IconName::Info).small())
                                        .child(div().flex_1().min_w_0().child(notice.clone()))
                                        .child(
                                            Button::new("dismiss-notice")
                                                .small()
                                                .ghost()
                                                .icon(IconName::Close)
                                                .tooltip(
                                                    locale.label("关闭消息", "Dismiss message"),
                                                )
                                                .accessibility_label(
                                                    locale.label("关闭消息", "Dismiss message"),
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.notice = None;
                                                    cx.notify();
                                                })),
                                        ),
                                )
                            })
                            .child(content),
                    ),
                ),
            )
            .child(self.render_status(cx))
    }
}

fn content_width(window: &Window) -> Pixels {
    let rem = window.rem_size();
    (window.viewport_size().width - rem * 2.)
        .min(rem * 64.)
        .max(px(1.))
}

fn screen_style(local: bool, selected: bool, cx: &App) -> ButtonCustomVariant {
    let theme = cx.theme();
    let tint = if selected {
        0.29
    } else if local {
        0.15
    } else {
        0.
    };
    let resting = theme.background.blend(theme.info.opacity(tint));
    ButtonCustomVariant::new(cx)
        .color(resting)
        .hover(theme.background.blend(theme.info.opacity(tint + 0.08)))
        .active(theme.background.blend(theme.info.opacity(tint + 0.14)))
}

fn page_title(label: impl Into<SharedString>) -> Div {
    div().text_xl().font_semibold().child(label.into())
}

fn section_title(label: impl Into<SharedString>) -> Div {
    div().font_semibold().child(label.into())
}

fn muted(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

fn surface(cx: &App) -> Div {
    v_flex()
        .w_full()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().background)
}

fn icon_tile(icon: impl Into<Icon>, local: bool, cx: &App) -> Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .size_9()
        .flex_shrink_0()
        .rounded_md()
        .bg(if local {
            cx.theme().info.opacity(0.13)
        } else {
            cx.theme().muted
        })
        .text_color(if local {
            cx.theme().info
        } else {
            cx.theme().muted_foreground
        })
        .child(Icon::new(icon).small())
}

fn empty_row(icon: IconName, label: &str, cx: &App) -> Div {
    h_flex()
        .w_full()
        .gap_3()
        .p_3()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().muted.opacity(0.55))
        .child(icon_tile(icon, false, cx))
        .child(muted(label.to_owned(), cx))
}

#[derive(Clone, Copy)]
enum DeviceStatus {
    Local,
    Ready,
    Online,
    Offline,
}

impl DeviceStatus {
    fn tag(self, locale: Locale) -> Tag {
        let (tag, label) = match self {
            Self::Local => (Tag::info(), locale.label("本机", "Local")),
            Self::Ready => (Tag::success(), locale.label("可控制", "Ready")),
            Self::Online => (Tag::success(), locale.label("在线", "Online")),
            Self::Offline => (Tag::secondary(), locale.label("离线", "Offline")),
        };
        tag.small().child(label)
    }
}

fn device_metadata(platform: &str, address: &str, screen_count: usize, locale: Locale) -> String {
    let platform = match platform {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        platform => platform,
    };
    let screens = localized_format!(locale, "{screen_count} 块屏幕", "Displays: {screen_count}");
    [platform, address, &screens]
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

fn device_row(name: &str, metadata: &str, status: DeviceStatus, locale: Locale, cx: &App) -> Div {
    h_flex()
        .w_full()
        .gap_2()
        .p_3()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().background)
        .child(icon_tile(
            IconName::PanelBottom,
            matches!(status, DeviceStatus::Local),
            cx,
        ))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(div().font_semibold().truncate().child(name.to_owned()))
                .child(muted(metadata.to_owned(), cx).truncate()),
        )
        .child(div().flex_shrink_0().child(status.tag(locale)))
}

fn setting_row(label: &'static str, control: impl IntoElement) -> Div {
    h_flex()
        .px_3()
        .py_2()
        .min_h_10()
        .flex_wrap()
        .gap_2()
        .justify_between()
        .child(div().font_medium().child(label))
        .child(control)
}

fn setting_separator(cx: &App) -> Div {
    div().mx_3().border_b_1().border_color(cx.theme().border)
}

fn id(prefix: &str, value: &str) -> SharedString {
    format!("{prefix}:{value}").into()
}

fn peer_address(peer: &LanPeer) -> String {
    format!(
        "{}:{}",
        if peer.ip.is_empty() {
            &peer.host
        } else {
            &peer.ip
        },
        peer.transport_port
    )
}

fn add_peer(app: &AppHandle, peer: LanPeer) -> Result<(), String> {
    let mut layout = app.state().layout_snapshot();
    if peer.screens.is_empty() {
        return Err(Locale::from_layout(&layout)
            .label(
                "该设备没有可用屏幕。",
                "This device has no available displays.",
            )
            .into());
    }
    let existing = layout.devices.iter().position(|device| {
        device.role != "local"
            && (device.id == peer.id
                || crate::device_matches_peer(device, &peer, &layout.cluster_id))
    });
    let device_id = existing
        .map(|ix| layout.devices[ix].id.clone())
        .unwrap_or_else(|| format!("peer-{}", peer.id));
    let existing_screens = existing
        .map(|ix| layout.devices[ix].screens.as_slice())
        .unwrap_or_default();
    let mut screens = crate::screens_from_peer(&peer, &device_id, existing_screens);
    if existing_screens.is_empty() {
        let right = layout
            .devices
            .iter()
            .flat_map(|device| &device.screens)
            .map(|screen| screen.x.saturating_add(screen.width))
            .max()
            .unwrap_or_default();
        for screen in &mut screens {
            screen.x = screen.x.saturating_add(right);
        }
    }
    let mut device = existing
        .map(|ix| layout.devices[ix].clone())
        .unwrap_or_else(|| Device {
            id: device_id.clone(),
            name: peer.name.clone(),
            platform: peer.platform.clone(),
            host: String::new(),
            transport_port: peer.transport_port,
            quic_port: peer.quic_port,
            transport_public_key: String::new(),
            protocol_version: peer.protocol_version,
            color: "#287d91".into(),
            online: true,
            input_ready: false,
            upgrading: false,
            upgrading_until_ms: 0,
            role: "client".into(),
            source: "detected".into(),
            screens: Vec::new(),
            pointer_speed: 1.,
            scroll_speed: 1.,
            invert_scroll: false,
        });
    if device.source != "manual" || device.host.is_empty() {
        device.host = if peer.ip.is_empty() {
            peer.host
        } else {
            peer.ip
        };
    }
    device.online = true;
    device.input_ready = peer.input_ready;
    device.transport_port = peer.transport_port;
    device.quic_port = peer.quic_port;
    device.transport_public_key = peer.transport_public_key;
    device.protocol_version = peer.protocol_version;
    layout.active_device_id = device_id;
    layout.selected_screen_id = screens
        .first()
        .map(|screen| screen.id.clone())
        .unwrap_or_default();
    layout.input_mode = "control".into();
    device.screens = screens;
    if let Some(ix) = existing {
        layout.devices[ix] = device;
    } else {
        layout.devices.push(device);
    }
    crate::save_layout(layout, app.state()).map(|_| ())
}
