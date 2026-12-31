use super::*;
use crate::input::MouseMoveRate;
use gpui_kit::component::{
    searchable_list::SearchableListItem,
    select::{Select, SelectEvent, SelectState},
    IndexPath, Theme, ThemeMode,
};

impl SearchableListItem for MouseMoveRate {
    type Value = Self;

    fn title(&self) -> SharedString {
        format!("{} Hz", self.hz()).into()
    }

    fn value(&self) -> &Self {
        self
    }
}

pub(super) struct SettingsState {
    port: Entity<InputState>,
    mouse_rate: Entity<SelectState<Vec<MouseMoveRate>>>,
    _mouse_rate_subscription: Subscription,
    shortcuts: [Entity<InputState>; 5],
    startup: Result<bool, String>,
    performance: Option<Performance>,
    input_rate: Option<f64>,
    mouse_sample: crate::mouse_metrics::Sample,
    sample_ms: Option<u64>,
}

impl SettingsState {
    pub(super) fn new(
        app: &AppHandle,
        layout: &LayoutState,
        window: &mut Window,
        cx: &mut Context<MainView>,
    ) -> Self {
        let input = |value: &str, window: &mut Window, cx: &mut Context<MainView>| {
            cx.new(|cx| {
                let mut input = InputState::new(window, cx);
                input.set_value(value.to_string(), window, cx);
                input
            })
        };
        let rates = MouseMoveRate::OPTIONS.to_vec();
        let selected = rates
            .iter()
            .position(|rate| *rate == layout.mouse_move_rate_hz)
            .map(IndexPath::new);
        let mouse_rate = cx.new(|cx| SelectState::new(rates, selected, window, cx));
        let subscription = cx.subscribe(&mouse_rate, |view, _, event, cx| {
            if let SelectEvent::Confirm(Some(rate)) = event {
                let rate = *rate;
                if view.snapshot.layout.mouse_move_rate_hz != rate {
                    view.edit_layout(move |layout| layout.mouse_move_rate_hz = rate, cx);
                }
            }
        });
        Self {
            mouse_rate,
            _mouse_rate_subscription: subscription,
            port: input(&layout.transport_port.to_string(), window, cx),
            shortcuts: shortcut_values(layout).map(|value| input(value, window, cx)),
            startup: if app.is_preview() {
                Ok(false)
            } else {
                crate::startup::enabled()
            },
            performance: None,
            input_rate: None,
            mouse_sample: Default::default(),
            sample_ms: None,
        }
    }

    pub(super) fn sync_mouse_rate(&self, rate: MouseMoveRate, window: &mut Window, cx: &mut App) {
        if self.mouse_rate.read(cx).selected_value() != Some(&rate) {
            self.mouse_rate.update(cx, |state, cx| {
                state.set_selected_value(&rate, window, cx);
            });
        }
    }

    pub(super) fn mouse_rate_row(&self, locale: Locale, busy: bool) -> Div {
        let label = locale.label("鼠标发送频率上限", "Mouse send rate limit");
        setting_row(
            label,
            div().w(rems(9.)).child(
                Select::new(&self.mouse_rate)
                    .id("mouse-move-rate")
                    .accessibility_label(label)
                    .small()
                    .disabled(busy),
            ),
        )
    }

    pub(super) fn record_performance(&mut self, sample: Option<Performance>) {
        self.mouse_sample = crate::mouse_metrics::sample(sample.is_some());
        let previous = self.performance.as_ref().zip(sample.as_ref());
        self.sample_ms = previous
            .and_then(|(old, new)| new.timestamp_ms.checked_sub(old.timestamp_ms))
            .filter(|ms| *ms > 0);
        self.input_rate = previous.and_then(|(old, new)| {
            Some(
                new.input_events.checked_sub(old.input_events)? as f64 * 1000.
                    / self.sample_ms? as f64,
            )
        });
        self.performance = sample;
    }
}

impl Drop for SettingsState {
    fn drop(&mut self) {
        crate::mouse_metrics::sample(false);
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Performance {
    timestamp_ms: u64,
    app_cpu_percent: f64,
    app_memory_mb: f64,
    transport_packets: u64,
    input_events: u64,
    clipboard_packets: u64,
}

impl Performance {
    pub(super) fn read(state: &'static crate::AppRuntime) -> Option<Self> {
        let sample = crate::read_performance_sample(state);
        serde_json::from_value(serde_json::to_value(sample).ok()?).ok()
    }
}

pub(super) fn apply_theme(mode: &str, window: Option<&mut Window>, cx: &mut App) {
    match mode {
        "dark" => Theme::change(ThemeMode::Dark, window, cx),
        "light" => Theme::change(ThemeMode::Light, window, cx),
        _ => Theme::sync_system_appearance(window, cx),
    }
    cx.refresh_windows();
}

fn shortcut_values(layout: &LayoutState) -> [&str; 5] {
    let directions = &layout.screen_switch_hotkeys;
    [
        &layout.edge_switch_hotkey,
        &directions.left,
        &directions.right,
        &directions.up,
        &directions.down,
    ]
}

fn section(label: &'static str, content: impl IntoElement) -> Div {
    v_flex().gap_2().child(section_title(label)).child(content)
}

fn choice<const N: usize>(
    id: &'static str,
    options: [(&'static str, &'static str); N],
    current: &str,
    disabled: bool,
    on_change: impl Fn(&mut MainView, &'static str, &mut Context<MainView>) + 'static,
    cx: &mut Context<MainView>,
) -> ButtonGroup {
    let group = options.iter().fold(
        ButtonGroup::new(id).small().outline().disabled(disabled),
        |group, (value, label)| {
            group.child(
                Button::new(*value)
                    .label(*label)
                    .selected(*value == current),
            )
        },
    );
    let current = options.iter().position(|(value, _)| *value == current);
    group.on_click(cx.listener(move |this, selections: &Vec<usize>, _, cx| {
        if let Some(&index) = selections.first() {
            if Some(index) != current {
                on_change(this, options[index].0, cx);
            }
        }
    }))
}

fn info_row(label: &'static str, value: impl Into<SharedString>, cx: &App) -> Div {
    setting_row(label, muted(value, cx).min_w_0().max_w_full())
}

impl MainView {
    pub(super) fn render_network_settings(&self, cx: &mut Context<Self>) -> Div {
        let locale = self.locale();
        let layout = &self.snapshot.layout;
        let busy = self.is_busy();
        let mode = choice(
            "port-mode",
            [
                ("auto", locale.label("自动", "Automatic")),
                ("fixed", locale.label("固定", "Fixed")),
            ],
            &layout.transport_port_mode,
            busy,
            |this, mode, cx| {
                this.edit_layout(move |layout| layout.transport_port_mode = mode.into(), cx);
            },
            cx,
        );
        let fixed = layout.transport_port_mode == "fixed";
        section(
            locale.label("网络", "Network"),
            surface(cx)
                .child(setting_row(locale.label("端口模式", "Port mode"), mode))
                .child(setting_separator(cx))
                .child(if fixed {
                    setting_row(
                        locale.label("发现端口", "Discovery port"),
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .w_20()
                                    .child(Input::new(&self.settings.port).small().disabled(busy)),
                            )
                            .child(
                                Button::new("save-port")
                                    .small()
                                    .outline()
                                    .label(locale.label("应用", "Apply"))
                                    .disabled(busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let value = this.settings.port.read(cx).value();
                                        let Ok(port) = value.trim().parse::<u16>() else {
                                            this.notice(
                                                locale
                                                    .label(
                                                        "端口必须是 1024 到 65535 之间的整数。",
                                                        "Enter a port from 1024 to 65535.",
                                                    )
                                                    .into(),
                                                cx,
                                            );
                                            return;
                                        };
                                        if port < crate::TRANSPORT_PORT_MIN {
                                            this.notice(
                                                locale
                                                    .label(
                                                        "端口必须是 1024 到 65535 之间的整数。",
                                                        "Enter a port from 1024 to 65535.",
                                                    )
                                                    .into(),
                                                cx,
                                            );
                                        } else if port != this.snapshot.layout.transport_port {
                                            this.edit_layout(
                                                move |layout| layout.transport_port = port,
                                                cx,
                                            );
                                        }
                                    })),
                            ),
                    )
                } else {
                    info_row(
                        locale.label("发现端口", "Discovery port"),
                        self.snapshot.runtime.discovery.port.to_string(),
                        cx,
                    )
                }),
        )
    }

    pub(super) fn render_appearance_settings(
        &self,
        zoom: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> Div {
        let locale = self.locale();
        let layout = &self.snapshot.layout;
        let busy = self.is_busy();
        let theme = choice(
            "theme",
            [
                ("system", locale.label("跟随系统", "System")),
                ("light", locale.label("浅色", "Light")),
                ("dark", locale.label("深色", "Dark")),
            ],
            &layout.theme_mode,
            busy,
            move |this, mode, cx| {
                this.run(
                    locale.label("正在保存…", "Saving…"),
                    move |app| {
                        let mut layout = app.state().layout_snapshot();
                        layout.theme_mode = mode.into();
                        crate::save_layout(layout, app.state()).map(|_| ())
                    },
                    move |_, (), cx| apply_theme(mode, None, cx),
                    cx,
                );
            },
            cx,
        );
        let language = choice(
            "language",
            [("cn", "简体中文"), ("en", "English")],
            &layout.language,
            busy,
            |this, language, cx| {
                this.edit_layout(move |layout| layout.language = language.into(), cx)
            },
            cx,
        );
        let mut rows = surface(cx)
            .child(setting_row(locale.label("语言", "Language"), language))
            .child(setting_separator(cx))
            .child(setting_row(locale.label("主题", "Theme"), theme))
            .child(setting_separator(cx))
            .child(setting_row(locale.label("界面缩放", "UI zoom"), zoom));
        if cfg!(any(target_os = "windows", target_os = "macos")) {
            let startup = Switch::new("startup")
                .small()
                .accessibility_label(locale.label("登录时启动", "Launch at login"))
                .checked(self.settings.startup.as_ref().copied().unwrap_or(false))
                .disabled(busy || self.settings.startup.is_err())
                .on_change(cx.listener(move |this, value: &bool, _, cx| {
                    let enabled = *value;
                    this.run(
                        locale.label("正在更新登录项…", "Updating login item…"),
                        move |_| crate::startup::set_enabled(enabled),
                        |this, enabled, _| this.settings.startup = Ok(enabled),
                        cx,
                    );
                }));
            rows = rows.child(setting_separator(cx)).child(setting_row(
                locale.label("登录时启动", "Launch at login"),
                startup,
            ));
            if let Err(error) = &self.settings.startup {
                rows = rows.child(muted(error.clone(), cx).px_3().pb_2());
            }
        }
        section(locale.label("外观与启动", "Appearance and startup"), rows)
    }

    pub(super) fn render_input_settings(&self, cx: &mut Context<Self>) -> Div {
        let locale = self.locale();
        let layout = &self.snapshot.layout;
        let busy = self.is_busy();
        let mut section_view = v_flex().gap_4();
        if layout.machine_role == "server" && cfg!(any(target_os = "windows", target_os = "macos"))
        {
            let mut rows = surface(cx);
            for (index, label) in [
                locale.label("启停共享", "Toggle sharing"),
                locale.label("向左切屏", "Switch left"),
                locale.label("向右切屏", "Switch right"),
                locale.label("向上切屏", "Switch up"),
                locale.label("向下切屏", "Switch down"),
            ]
            .into_iter()
            .enumerate()
            {
                rows = rows
                    .when(index > 0, |row| row.child(setting_separator(cx)))
                    .child(setting_row(
                        label,
                        div().w(rems(9.)).child(
                            Input::new(&self.settings.shortcuts[index])
                                .small()
                                .disabled(busy),
                        ),
                    ));
            }
            rows = rows.child(
                h_flex()
                    .px_3()
                    .pb_2()
                    .flex_wrap()
                    .gap_2()
                    .justify_between()
                    .child(muted(
                        locale.label(
                            "例如 Alt+Left；disabled 表示禁用",
                            "Use Alt+Left or disabled",
                        ),
                        cx,
                    ))
                    .child(
                        Button::new("save-shortcuts")
                            .small()
                            .outline()
                            .label(locale.label("应用", "Apply"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.save_shortcuts(cx))),
                    ),
            );
            section_view = section_view.child(section(locale.label("快捷键", "Shortcuts"), rows));
        }
        let map = &layout.modifier_map;
        let mut rows = surface(cx).child(setting_row(
            locale.label("跨平台修饰键映射", "Map modifier keys across platforms"),
            Switch::new("modifier-remap")
                .small()
                .accessibility_label(
                    locale.label("跨平台修饰键映射", "Map modifier keys across platforms"),
                )
                .checked(layout.modifier_remap)
                .disabled(busy)
                .on_change(cx.listener(|this, value: &bool, _, cx| {
                    let enabled = *value;
                    this.edit_layout(move |layout| layout.modifier_remap = enabled, cx);
                })),
        ));
        if layout.modifier_remap {
            for (source, label, current) in [
                ("control", "Ctrl", map.control.as_str()),
                ("alt", "Alt / Option", &map.alt),
                ("meta", "Win / Command", &map.meta),
            ] {
                let targets = choice(
                    source,
                    [
                        ("control", "Ctrl"),
                        ("alt", "Alt"),
                        ("meta", "Win / ⌘"),
                        ("same", locale.label("原样", "Unchanged")),
                    ],
                    current,
                    busy,
                    move |this, target, cx| {
                        this.edit_layout(
                            move |layout| {
                                *match source {
                                    "control" => &mut layout.modifier_map.control,
                                    "alt" => &mut layout.modifier_map.alt,
                                    _ => &mut layout.modifier_map.meta,
                                } = target.into();
                            },
                            cx,
                        )
                    },
                    cx,
                );
                rows = rows
                    .child(setting_separator(cx))
                    .child(setting_row(label, targets));
            }
        }
        section_view.child(section(locale.label("修饰键", "Modifier keys"), rows))
    }

    fn save_shortcuts(&mut self, cx: &mut Context<Self>) {
        let locale = self.locale();
        let mut values = Vec::new();
        for input in &self.settings.shortcuts {
            let value = input.read(cx).value();
            if value.trim().is_empty() {
                self.notice(
                    locale
                        .label(
                            "快捷键不能为空。禁用时请输入 disabled。",
                            "Enter a shortcut or type disabled.",
                        )
                        .into(),
                    cx,
                );
                return;
            }
            match crate::canonical_runtime_toggle_shortcut(&value) {
                Ok(value) => values.push(value.unwrap_or_else(|| "disabled".into())),
                Err(error) => {
                    self.notice(error, cx);
                    return;
                }
            }
        }
        let Ok([toggle, left, right, up, down]) =
            <Vec<String> as TryInto<[String; 5]>>::try_into(values)
        else {
            return;
        };
        self.edit_layout(
            move |layout| {
                layout.edge_switch_hotkey = toggle;
                layout.screen_switch_hotkeys = crate::ScreenSwitchHotkeys {
                    left,
                    right,
                    up,
                    down,
                };
            },
            cx,
        );
    }

    pub(super) fn render_machine_info(&self, cx: &mut Context<Self>) -> Div {
        let locale = self.locale();
        let runtime = &self.snapshot.runtime;
        let layout = &self.snapshot.layout;
        let discovery = &runtime.discovery;
        let local = &discovery.local_peer;
        let active = layout
            .devices
            .iter()
            .find(|device| device.id == layout.active_device_id)
            .map_or(locale.label("无", "None"), |device| device.name.as_str());
        let rows = surface(cx)
            .child(info_row(
                locale.label("设备名称", "Device name"),
                local.name.clone(),
                cx,
            ))
            .child(info_row(
                locale.label("IP 地址", "IP address"),
                local.ip.clone(),
                cx,
            ))
            .child(info_row(
                locale.label("发现 / QUIC", "Discovery / QUIC"),
                format!("{} / {}", discovery.port, local.quic_port),
                cx,
            ))
            .child(info_row(
                locale.label("活动设备", "Active device"),
                active.to_string(),
                cx,
            ))
            .child(info_row(
                locale.label("发现的设备", "Discovered devices"),
                discovery.peers.len().to_string(),
                cx,
            ));
        #[cfg(target_os = "windows")]
        let rows = self.render_windows_settings(rows, cx);
        section(locale.label("本机信息", "This machine"), rows)
    }

    #[cfg(target_os = "windows")]
    fn render_windows_settings(&self, rows: Div, cx: &mut Context<Self>) -> Div {
        let locale = self.locale();
        let runtime = &self.snapshot.runtime;
        let busy = self.is_busy();
        let mut rows = rows
            .child(setting_separator(cx))
            .child(info_row(
                locale.label("运行权限", "Privileges"),
                if runtime.privilege.is_elevated {
                    locale.label("管理员", "Administrator")
                } else {
                    locale.label("普通用户", "Standard user")
                },
                cx,
            ))
            .when(runtime.privilege.can_elevate, |rows| {
                rows.child(
                    h_flex().px_3().pb_2().child(
                        Button::new("restart-admin")
                            .small()
                            .outline()
                            .label(locale.label("以管理员身份重启…", "Restart as administrator…"))
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.run(
                                    locale.label("正在重启…", "Restarting…"),
                                    |app| crate::restart_as_admin(app.clone(), app.state()),
                                    |_, (), _| {},
                                    cx,
                                )
                            })),
                    ),
                )
            });
        if self.snapshot.layout.machine_role == "client" {
            let status = &runtime.input_service;
            rows = rows
                .child(setting_separator(cx))
                .child(info_row(
                    locale.label("锁屏输入服务", "Lock-screen input service"),
                    if status.running {
                        locale.label("运行中", "Running")
                    } else if status.installed {
                        locale.label("已停止", "Stopped")
                    } else {
                        locale.label("未安装", "Not installed")
                    },
                    cx,
                ))
                .child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .px_3()
                        .pb_2()
                        .child(
                            Button::new("install-service")
                                .small()
                                .outline()
                                .label(if status.installed {
                                    locale.label("修复…", "Repair…")
                                } else {
                                    locale.label("安装…", "Install…")
                                })
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.confirm_input_service(true, window, cx)
                                })),
                        )
                        .when(status.installed, |row| {
                            row.child(
                                Button::new("remove-service")
                                    .small()
                                    .danger()
                                    .outline()
                                    .label(locale.label("卸载…", "Uninstall…"))
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.confirm_input_service(false, window, cx)
                                    })),
                            )
                        })
                        .child(
                            Button::new("refresh-service")
                                .small()
                                .ghost()
                                .label(locale.label("刷新", "Refresh"))
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.run(
                                        locale.label("正在刷新…", "Refreshing…"),
                                        |app| Ok(crate::read_input_service_status(app.state())),
                                        |_, _, _| {},
                                        cx,
                                    )
                                })),
                        ),
                );
        }
        rows
    }

    #[cfg(target_os = "windows")]
    fn confirm_input_service(
        &mut self,
        install: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = self.locale();
        let title = if install {
            locale.label(
                "安装或修复锁屏输入服务",
                "Install or repair the lock-screen input service",
            )
        } else {
            locale.label(
                "卸载锁屏输入服务",
                "Uninstall the lock-screen input service",
            )
        };
        let dialog = rfd::AsyncMessageDialog::new()
            .set_title(title)
            .set_description(localized_format!(
                locale,
                "{title}？此操作需要管理员权限。",
                "{title}? Administrator privileges are required."
            ))
            .set_buttons(rfd::MessageButtons::YesNo)
            .set_parent(window)
            .show();
        cx.spawn(async move |view, cx| {
            if dialog.await != rfd::MessageDialogResult::Yes {
                return;
            }
            let _ = view.update(cx, |this, cx| {
                this.run(
                    locale.label("正在更新输入服务…", "Updating input service…"),
                    move |app| {
                        if install {
                            desktop::block_on(crate::install_input_service(app))
                        } else {
                            desktop::block_on(crate::uninstall_input_service(app))
                        }
                    },
                    move |this, _, cx| {
                        this.notice(
                            locale
                                .label("输入服务状态已更新。", "Input service status updated.")
                                .into(),
                            cx,
                        )
                    },
                    cx,
                );
            });
        })
        .detach();
    }

    pub(super) fn render_remote_logs(&self, cx: &mut Context<Self>) -> Div {
        let locale = self.locale();
        let layout = &self.snapshot.layout;
        let targets: Vec<_> = if layout.machine_role == "client" {
            layout
                .paired_controllers
                .iter()
                .map(|device| (device.id.clone(), device.name.clone()))
                .collect()
        } else {
            layout
                .devices
                .iter()
                .filter(|device| {
                    device.role != "local"
                        && device.online
                        && device.input_ready
                        && !device.transport_public_key.is_empty()
                })
                .map(|device| (device.id.clone(), device.name.clone()))
                .collect()
        };
        let view = cx.weak_entity();
        h_flex().child(
            Button::new("fetch-logs")
                .small()
                .outline()
                .label(locale.label("拉取远端日志", "Request peer logs"))
                .disabled(self.is_busy() || !layout.file_transfer_enabled || targets.is_empty())
                .dropdown_menu(move |mut menu, _, _| {
                    for (id, name) in &targets {
                        let id = id.clone();
                        let view = view.clone();
                        menu = menu.item(PopupMenuItem::new(name.clone()).on_click(
                            move |_, _, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    this.run(
                                        locale.label("正在请求远端日志…", "Requesting peer logs…"),
                                        {
                                            let id = id.clone();
                                            move |app| crate::fetch_client_log(id, app.state())
                                        },
                                        move |this, _, cx| {
                                            this.notice(
                                                locale
                                                    .label(
                                                        "已请求远端发送日志。",
                                                        "Requested logs from the peer.",
                                                    )
                                                    .into(),
                                                cx,
                                            )
                                        },
                                        cx,
                                    )
                                });
                            },
                        ));
                    }
                    menu
                }),
        )
    }

    pub(super) fn render_performance_settings(&self, cx: &mut Context<Self>) -> Div {
        let locale = self.locale();
        let enabled = self.snapshot.layout.performance_monitor;
        let mut rows = surface(cx).child(setting_row(
            locale.label("实时采样", "Live sampling"),
            Switch::new("performance-monitor")
                .small()
                .accessibility_label(locale.label("实时采样", "Live sampling"))
                .checked(enabled)
                .disabled(self.is_busy())
                .on_change(cx.listener(|this, value: &bool, _, cx| {
                    let enabled = *value;
                    this.edit_layout(move |layout| layout.performance_monitor = enabled, cx);
                })),
        ));
        if enabled {
            rows = rows.child(setting_separator(cx));
            if let Some(sample) = &self.settings.performance {
                rows = rows
                    .child(info_row(
                        "CPU",
                        format!("{:.1}%", sample.app_cpu_percent),
                        cx,
                    ))
                    .child(info_row(
                        locale.label("内存", "Memory"),
                        format!("{:.1} MB", sample.app_memory_mb),
                        cx,
                    ))
                    .child(info_row(
                        locale.label("传输包数", "Transport packets"),
                        sample.transport_packets.to_string(),
                        cx,
                    ))
                    .child(info_row(
                        locale.label("输入事件速率", "Input event rate"),
                        self.settings
                            .input_rate
                            .map_or("—".into(), |rate| format!("{rate:.1}/s")),
                        cx,
                    ))
                    .child(info_row(
                        locale.label("剪贴板包数", "Clipboard packets"),
                        sample.clipboard_packets.to_string(),
                        cx,
                    ));
                if let Some(ms) = self.settings.sample_ms {
                    let mouse = &self.settings.mouse_sample;
                    let rate = |count: u64| format!("{:.1}/s", count as f64 * 1000. / ms as f64);
                    let duration = |us: u64| format!("{:.2} ms", us as f64 / 1000.);
                    if self.snapshot.layout.machine_role == "server" {
                        rows = rows
                            .child(info_row(
                                locale.label("鼠标坐标入队", "Mouse moves queued"),
                                rate(mouse.sent),
                                cx,
                            ))
                            .child(info_row(
                                locale.label(
                                    "最大入队间隔（含停顿）",
                                    "Max queue gap (includes idle)",
                                ),
                                duration(mouse.send_gap_us),
                                cx,
                            ));
                    } else {
                        rows = rows
                            .child(info_row(
                                locale.label("鼠标坐标接收（合并后）", "Mouse moves after merging"),
                                rate(mouse.received),
                                cx,
                            ))
                            .child(info_row(
                                locale.label("合并的移动", "Moves merged"),
                                rate(mouse.merged),
                                cx,
                            ))
                            .child(info_row(
                                locale.label(
                                    "最大接收间隔（含停顿）",
                                    "Max receive gap (includes idle)",
                                ),
                                duration(mouse.receive_gap_us),
                                cx,
                            ))
                            .child(info_row(
                                locale.label("鼠标移动派发", "Moves dispatched"),
                                rate(mouse.dispatched),
                                cx,
                            ))
                            .child(info_row(
                                locale.label("最长派发耗时", "Max dispatch time"),
                                duration(mouse.max_dispatch_us),
                                cx,
                            ));
                    }
                }
            } else {
                rows = rows.child(
                    muted(locale.label("正在等待采样…", "Waiting for a sample…"), cx)
                        .px_3()
                        .py_2(),
                );
            }
        }
        section(locale.label("性能监控", "Performance"), rows)
    }
}
