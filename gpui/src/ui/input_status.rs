use super::*;
#[cfg(target_os = "windows")]
use crate::windows_keyboard_helper::Status as HelperStatus;
use crate::{input::HookStatus, quic_transport::KeyboardLink};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct LiveInput {
    remote: bool,
    hook: HookStatus,
    #[cfg(target_os = "windows")]
    helper: (HelperStatus, bool),
    link: Option<KeyboardLink>,
    #[cfg(target_os = "macos")]
    client_ready: Option<(bool, bool)>,
}

impl LiveInput {
    pub(super) const INACTIVE: Self = Self {
        remote: false,
        hook: HookStatus::Inactive,
        #[cfg(target_os = "windows")]
        helper: (HelperStatus::Off, false),
        link: None,
        #[cfg(target_os = "macos")]
        client_ready: None,
    };

    fn should_poll(visible: bool, started: bool, role: &str) -> bool {
        visible && started && role == "server"
    }

    pub(super) fn update(
        &mut self,
        state: &crate::AppRuntime,
        snapshot: &AppStateSnapshot,
        visible: bool,
    ) {
        let role = &snapshot.layout.machine_role;
        if !Self::should_poll(visible, snapshot.runtime.started, role) {
            #[cfg(target_os = "macos")]
            if visible && snapshot.runtime.started && role == "client" {
                // Check permissions once on opening the panel or entering receive mode.
                if self.client_ready.is_none() {
                    *self = Self {
                        client_ready: Some(crate::input::client_input_status()),
                        ..Self::INACTIVE
                    };
                }
                return;
            }
            *self = Self::INACTIVE;
            return;
        }
        let remote = state.remote_input_active.load(Ordering::Relaxed);
        *self = Self {
            remote,
            link: if remote {
                crate::input::remote_keyboard_link()
            } else {
                None
            },
            hook: crate::input::hook_status(),
            #[cfg(target_os = "windows")]
            helper: crate::input::helper_status(),
            #[cfg(target_os = "macos")]
            client_ready: None,
        };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Stopped,
    Local,
    Remote,
    Paused,
    Unavailable,
    Receiving,
}

impl Route {
    fn controller(started: bool, stage: &str, status: LiveInput) -> Self {
        if !started {
            Self::Stopped
        } else if matches!(stage, "error" | "stubbed") {
            Self::Unavailable
        } else if (stage == "paused" && !status.remote) || status.hook == HookStatus::Suspended {
            Self::Paused
        } else if status.hook == HookStatus::Recovering || !status.remote {
            Self::Local
        } else {
            Self::Remote
        }
    }

    fn client(started: bool, ready: bool) -> Self {
        match (started, ready) {
            (false, _) => Self::Stopped,
            (true, true) => Self::Receiving,
            (true, false) => Self::Unavailable,
        }
    }

    fn badge(self, device: &str, locale: Locale) -> Tag {
        let (tag, text) = match self {
            Self::Stopped => (Tag::secondary(), locale.label("共享已停止", "Off")),
            Self::Local => (Tag::secondary(), locale.label("本机", "Local")),
            Self::Remote => (Tag::info(), locale.label("远端", "Remote")),
            Self::Paused => (
                Tag::warning(),
                locale.label("本机 · 暂停跨屏", "Local · Paused"),
            ),
            Self::Unavailable => (Tag::danger(), locale.label("不可用", "Unavailable")),
            Self::Receiving => (Tag::success(), locale.label("接收就绪", "Ready to receive")),
        };
        tag.small().child(format!("{device} · {text}"))
    }
}

impl MainView {
    pub(super) fn render_input_status(&self, cx: &mut Context<Self>) -> Div {
        let locale = self.locale();
        let runtime = &self.snapshot.runtime;
        let controller = self.snapshot.layout.machine_role == "server";
        let (mouse, keyboard) = if controller {
            let route =
                Route::controller(runtime.started, &runtime.capture.state, self.input_status);
            (route, route)
        } else {
            #[cfg(target_os = "macos")]
            let (mouse, keyboard) = self.input_status.client_ready.unwrap_or_default();
            #[cfg(not(target_os = "macos"))]
            let (mouse, keyboard) = (
                runtime.inject.state == "ready",
                runtime.inject.state == "ready",
            );
            (
                Route::client(runtime.started, mouse),
                Route::client(runtime.started, keyboard),
            )
        };
        let mut row = h_flex()
            .w_full()
            .max_w(rems(64.))
            .mx_auto()
            .gap_2()
            .flex_wrap()
            .child(mouse.badge(locale.label("鼠标", "Mouse"), locale))
            .child(match (keyboard, self.input_status.link) {
                (Route::Remote, Some(link)) => {
                    let (tag, text) = match link {
                        KeyboardLink::Idle => (
                            Tag::info(),
                            locale.label("键盘 · 远端待发送", "Keyboard · Remote idle"),
                        ),
                        KeyboardLink::Connecting => (
                            Tag::info(),
                            locale.label("键盘 · 等待远端确认", "Keyboard · Awaiting ACK"),
                        ),
                        KeyboardLink::Acknowledged => (
                            Tag::success(),
                            locale.label("键盘 · 远端链路已确认", "Keyboard · Remote link OK"),
                        ),
                        KeyboardLink::Delayed => (
                            Tag::warning(),
                            locale.label("键盘 · 远端确认延迟", "Keyboard · ACK delayed"),
                        ),
                        KeyboardLink::Legacy => (
                            Tag::secondary(),
                            locale.label("键盘 · 远端兼容模式", "Keyboard · Legacy remote"),
                        ),
                        KeyboardLink::Disconnected => (
                            Tag::danger(),
                            locale.label("键盘 · 远端连接中断", "Keyboard · Disconnected"),
                        ),
                    };
                    tag.small().child(text)
                }
                _ => keyboard.badge(locale.label("键盘", "Keyboard"), locale),
            });
        if cfg!(target_os = "windows") && controller && runtime.started {
            let (tag, text) = match self.input_status.hook {
                HookStatus::Inactive => (
                    Tag::secondary(),
                    locale.label("键盘钩子未启动", "Keyboard hook off"),
                ),
                HookStatus::Waiting => (
                    Tag::secondary(),
                    locale.label("主钩子 · 等待按键", "Main hook · Awaiting input"),
                ),
                HookStatus::Verified(_) => (
                    Tag::success(),
                    locale.label("主钩子 · 已验证", "Main hook · Verified"),
                ),
                HookStatus::Recovering => (
                    Tag::warning(),
                    locale.label(
                        "跨屏暂停 · 请在本机轻按 Shift 验证",
                        "Paused · Tap Shift locally to verify",
                    ),
                ),
                HookStatus::WinKeyUnverified => (
                    Tag::warning(),
                    locale.label(
                        "Win 键回调缺失 · 暂勿使用",
                        "Win key callback missing · Avoid Win",
                    ),
                ),
                HookStatus::MonitorUnavailable => (
                    Tag::warning(),
                    locale.label("键盘监测不可用 · 正在重试", "Keyboard monitor · Retrying"),
                ),
                HookStatus::Suspended => (
                    Tag::secondary(),
                    locale.label("键盘监测暂停", "Keyboard monitor paused"),
                ),
            };
            let text = match self.input_status.hook {
                HookStatus::Verified(count) if count > 0 => localized_format!(
                    locale,
                    "{} · 已恢复 {} 次",
                    "{} · Recoveries {}",
                    text,
                    count
                ),
                _ => text.to_string(),
            };
            row = row.child(tag.small().child(text));
            #[cfg(target_os = "windows")]
            {
                let (helper, blocked) = self.input_status.helper;
                let (tag, label) = match helper {
                    HelperStatus::Off => (
                        Tag::secondary(),
                        locale.label("辅助进程未启动", "Helper off"),
                    ),
                    HelperStatus::Starting => (
                        Tag::secondary(),
                        locale.label("辅助进程启动中", "Helper starting"),
                    ),
                    HelperStatus::Failed => (
                        Tag::warning(),
                        locale.label("辅助进程异常 · 自动重试中", "Helper failed · Retrying"),
                    ),
                    HelperStatus::Restarting => (
                        Tag::warning(),
                        locale.label("辅助钩子重装中", "Reinstalling helper hook"),
                    ),
                    HelperStatus::Waiting => (
                        Tag::secondary(),
                        locale.label("辅助钩子 · 等待按键", "Helper hook · Awaiting input"),
                    ),
                    HelperStatus::Verified => (
                        Tag::success(),
                        locale.label("辅助钩子 · 已验证", "Helper hook · Verified"),
                    ),
                };
                row = row.child(tag.small().child(label));
                if keyboard == Route::Remote {
                    row = row.child(if blocked {
                        Tag::success()
                            .small()
                            .child(locale.label("本机已执行拦截", "Local block issued"))
                    } else {
                        Tag::secondary()
                            .small()
                            .child(locale.label("等待拦截按键", "Awaiting first key"))
                    });
                }
            }
            #[cfg(target_os = "windows")]
            if self.input_status.hook == HookStatus::Recovering {
                row = row.child(
                    Button::new("retry-keyboard-capture")
                        .small()
                        .outline()
                        .icon(IconName::RefreshCw)
                        .label(locale.label("重装钩子", "Reinstall hooks"))
                        .on_click(cx.listener(|_, _, _, _| crate::input::request_keyboard_retry())),
                );
            }
        }
        row.child(div().flex_1())
            .child(muted(concat!("GPUI v", env!("CARGO_PKG_VERSION")), cx))
    }
}

#[cfg(test)]
mod tests {
    use super::{HookStatus, LiveInput, Route};

    #[test]
    fn input_polling_requires_a_visible_running_controller() {
        assert!(LiveInput::should_poll(true, true, "server"));
        assert!(!LiveInput::should_poll(false, true, "server"));
        assert!(!LiveInput::should_poll(true, false, "server"));
        assert!(!LiveInput::should_poll(true, true, "client"));
        assert!(!LiveInput::should_poll(true, true, ""));
    }

    #[test]
    fn controller_status_keeps_hook_proof_separate_from_routing() {
        let mut status = LiveInput {
            remote: true,
            hook: HookStatus::Waiting,
            ..LiveInput::INACTIVE
        };
        assert_eq!(Route::controller(true, "ready", status), Route::Remote);
        status.hook = HookStatus::Recovering;
        assert_eq!(Route::controller(true, "ready", status), Route::Local);
        status.hook = HookStatus::WinKeyUnverified;
        assert_eq!(Route::controller(true, "ready", status), Route::Remote);
        status.hook = HookStatus::Verified(1);
        assert_eq!(Route::controller(true, "paused", status), Route::Remote);
        status.remote = false;
        assert_eq!(Route::controller(true, "paused", status), Route::Paused);
        assert_eq!(Route::controller(true, "error", status), Route::Unavailable);
        assert_eq!(Route::controller(false, "ready", status), Route::Stopped);
        status.remote = false;
        assert_eq!(Route::controller(true, "ready", status), Route::Local);
    }

    #[test]
    fn client_reports_each_device_independently() {
        assert_eq!(Route::client(false, true), Route::Stopped);
        assert_eq!(Route::client(true, true), Route::Receiving);
        assert_eq!(Route::client(true, false), Route::Unavailable);
    }
}
