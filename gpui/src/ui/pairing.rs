use super::{add_peer, Locale, MainView, Page};
use crate::{PairingChallenge, PairingStatus};
use gpui_kit::component::{
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputState},
    v_flex, ActiveTheme, Disableable, StyledExt, WindowExt,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use std::sync::Mutex;

#[derive(Clone, PartialEq, Eq)]
struct IncomingRequest {
    code: String,
    expires_at_ms: u64,
}

impl IncomingRequest {
    fn current(status: &PairingStatus, now: u64) -> Option<Self> {
        (status.state == "requested" && status.expires_at_ms > now).then(|| Self {
            code: status.code.clone(),
            expires_at_ms: status.expires_at_ms,
        })
    }

    fn decline(&self, pending: &Mutex<Option<PairingChallenge>>) -> Result<(), String> {
        let mut challenge = pending
            .lock()
            .map_err(|_| "pairing challenge lock poisoned".to_string())?;
        // The displayed code can expire while the decline is queued.
        if challenge.as_ref().is_some_and(|pending| {
            pending.expires_at_ms == self.expires_at_ms && pending.code == self.code
        }) {
            *challenge = None;
        }
        Ok(())
    }
}

enum PairingDialog {
    Outgoing(String),
    Incoming(IncomingRequest),
}

pub(super) struct PairingState {
    code: Entity<InputState>,
    dialog: Option<PairingDialog>,
    last_shown: Option<IncomingRequest>,
    error: Option<String>,
}

impl PairingState {
    pub(super) fn new(locale: Locale, window: &mut Window, cx: &mut Context<MainView>) -> Self {
        Self {
            code: cx.new(|cx| {
                InputState::new(window, cx).placeholder(locale.label("配对码", "Pairing code"))
            }),
            dialog: None,
            last_shown: None,
            error: None,
        }
    }
}

impl MainView {
    pub(super) fn pair(&mut self, host: String, window: &mut Window, cx: &mut Context<Self>) {
        let locale = self.locale();
        if host.trim().is_empty() {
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
        let window = window.window_handle();
        self.run(
            locale.label("正在请求配对…", "Requesting pairing…"),
            move |app| {
                let peer = crate::request_lan_pairing(host.clone(), app.state())?;
                Ok((host, peer.name))
            },
            move |_, (host, name), cx| {
                with_pairing_window(window, cx, move |view, window, cx| {
                    view.open_outgoing_pairing(host, name, window, cx);
                })
            },
            cx,
        );
    }

    fn open_outgoing_pairing(
        &mut self,
        host: String,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let locale = self.locale();
        let target = if name.trim().is_empty() {
            host.clone()
        } else {
            name
        };
        self.pairing.dialog = Some(PairingDialog::Outgoing(host));
        self.pairing.error = None;
        let code = self.pairing.code.clone();
        code.update(cx, |input, cx| input.set_value("", window, cx));
        let view = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            let (busy, error) = dialog_status(&view, cx);
            let confirm = view.clone();
            let submit = view.clone();
            let cancel = view.clone();
            let may_close = view.clone();
            let closed = view.clone();
            dialog
                .centered()
                .title(locale.label("输入配对码", "Enter pairing code"))
                .close_button(!busy)
                .on_cancel(move |_, _, cx| !dialog_status(&may_close, cx).0)
                .on_close(move |_, _, cx| remember_closed(&closed, cx))
                .on_ok(move |_, window, cx| {
                    let _ = submit.update(cx, |view, cx| view.confirm_pairing(window, cx));
                    false
                })
                .child(
                    v_flex()
                        .gap_2()
                        .child(localized_format!(
                            locale,
                            "请输入 {target} 上显示的 6 位配对码。",
                            "Enter the 6-digit pairing code shown on {target}."
                        ))
                        .child(Input::new(&code).disabled(busy))
                        .when_some(pairing_error(error, cx), |body, error| body.child(error)),
                )
                .footer(
                    h_flex()
                        .justify_end()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            Button::new("cancel-pair")
                                .outline()
                                .label(locale.label("关闭", "Close"))
                                .disabled(busy)
                                .on_click(move |_, window, cx| {
                                    let _ = cancel.update(cx, |view, cx| {
                                        view.close_pairing_dialog(window, cx)
                                    });
                                }),
                        )
                        .child(
                            Button::new("confirm-pair")
                                .primary()
                                .label(locale.label("确认配对", "Confirm pairing"))
                                .loading(busy)
                                .disabled(busy)
                                .on_click(move |_, window, cx| {
                                    let _ = confirm
                                        .update(cx, |view, cx| view.confirm_pairing(window, cx));
                                }),
                        ),
                )
        });
        cx.on_next_frame(window, |view, window, cx| {
            if matches!(view.pairing.dialog, Some(PairingDialog::Outgoing(_))) {
                let focus = view.pairing.code.read(cx).focus_handle(cx);
                window.focus(&focus, cx);
            }
        });
        cx.notify();
    }

    fn confirm_pairing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        let Some(PairingDialog::Outgoing(host)) = &self.pairing.dialog else {
            return;
        };
        let host = host.clone();
        let locale = self.locale();
        let code = self.pairing.code.read(cx).value().trim().to_owned();
        if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
            self.pairing.error = Some(locale.label("请输入 6 位数字。", "Enter 6 digits.").into());
            cx.notify();
            return;
        }
        self.pairing.error = None;
        let window = window.window_handle();
        self.run(
            locale.label("正在确认配对…", "Confirming pairing…"),
            move |app| {
                Ok(crate::confirm_lan_pairing(host, code, app.state())
                    .and_then(|peer| add_peer(&app, peer)))
            },
            move |view, result, cx| match result {
                Ok(()) => {
                    view.page = Page::Layout;
                    with_pairing_window(window, cx, MainView::close_pairing_dialog);
                }
                Err(error) => view.pairing.error = Some(error),
            },
            cx,
        );
    }

    pub(crate) fn refresh_pairing_on_show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.app.state();
        self.snapshot.runtime.pairing = state.pairing_status_for_layout(&state.layout_snapshot());
        self.sync_pairing_dialog(window, cx);
        cx.notify();
    }

    pub(super) fn sync_pairing_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = IncomingRequest::current(&self.snapshot.runtime.pairing, crate::now_ms());
        if let Some(PairingDialog::Incoming(open)) = &self.pairing.dialog {
            if current.as_ref() != Some(open) {
                self.close_pairing_dialog(window, cx);
            }
        }
        if current.is_some() && current != self.pairing.last_shown {
            self.open_incoming_pairing(window, cx);
        }
    }

    pub(super) fn open_incoming_pairing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        let status = &self.snapshot.runtime.pairing;
        let Some(request) = IncomingRequest::current(status, crate::now_ms()) else {
            return;
        };
        let locale = self.locale();
        let requester = if status.requester_name.trim().is_empty() {
            status.requester_ip.clone()
        } else {
            status.requester_name.clone()
        };
        let code = request.code.clone();
        self.pairing.last_shown = Some(request.clone());
        self.pairing.dialog = Some(PairingDialog::Incoming(request));
        self.pairing.error = None;
        let view = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            let (busy, error) = dialog_status(&view, cx);
            let close = view.clone();
            let decline = view.clone();
            dialog
                .centered()
                .title(locale.label("配对请求", "Pairing request"))
                .overlay_closable(false)
                .keyboard(false)
                .close_button(false)
                .child(
                    v_flex()
                        .gap_2()
                        .child(localized_format!(
                            locale,
                            "{requester} 请求配对。",
                            "{requester} requested pairing."
                        ))
                        .child(locale.label(
                            "请在控制端输入此配对码。",
                            "Enter this code on the controller.",
                        ))
                        .child(
                            div()
                                .text_center()
                                .text_3xl()
                                .font_semibold()
                                .child(code.clone()),
                        )
                        .when_some(pairing_error(error, cx), |body, error| body.child(error)),
                )
                .footer(
                    h_flex()
                        .justify_end()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            Button::new("decline-pair")
                                .outline()
                                .label(locale.label("拒绝", "Decline"))
                                .disabled(busy)
                                .on_click(move |_, window, cx| {
                                    let _ = decline
                                        .update(cx, |view, cx| view.decline_pairing(window, cx));
                                }),
                        )
                        .child(
                            Button::new("close-pairing-code")
                                .primary()
                                .label(locale.label("关闭", "Close"))
                                .disabled(busy)
                                .on_click(move |_, window, cx| {
                                    let _ = close.update(cx, |view, cx| {
                                        view.close_pairing_dialog(window, cx)
                                    });
                                }),
                        ),
                )
        });
        cx.notify();
    }

    fn decline_pairing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(PairingDialog::Incoming(request)) = &self.pairing.dialog else {
            return;
        };
        let request = request.clone();
        let locale = self.locale();
        self.pairing.error = None;
        let window = window.window_handle();
        self.run(
            locale.label("正在拒绝…", "Declining…"),
            move |app| Ok(request.decline(&app.state().pairing_challenge)),
            move |view, result, cx| match result {
                Ok(()) => with_pairing_window(window, cx, MainView::sync_pairing_dialog),
                Err(error) => view.pairing.error = Some(error),
            },
            cx,
        );
    }

    fn close_pairing_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pairing.dialog.take().is_some() {
            self.pairing.error = None;
            window.close_dialog(cx);
            cx.notify();
        }
    }
}

fn dialog_status(view: &WeakEntity<MainView>, cx: &App) -> (bool, Option<String>) {
    view.upgrade().map_or((true, None), |view| {
        let view = view.read(cx);
        (view.is_busy(), view.pairing.error.clone())
    })
}

fn pairing_error(error: Option<String>, cx: &App) -> Option<Div> {
    error.map(|error| div().text_color(cx.theme().danger).child(error))
}

fn remember_closed(view: &WeakEntity<MainView>, cx: &mut App) {
    let _ = view.update(cx, |view, cx| {
        view.pairing.dialog = None;
        view.pairing.error = None;
        cx.notify();
    });
}

fn with_pairing_window(
    window: AnyWindowHandle,
    cx: &mut Context<MainView>,
    update: impl FnOnce(&mut MainView, &mut Window, &mut Context<MainView>) + 'static,
) {
    let view = cx.weak_entity();
    cx.defer(move |cx| {
        let _ = window.update(cx, |_, window, cx| {
            let _ = view.update(cx, |view, cx| update(view, window, cx));
        });
    });
}

#[cfg(test)]
mod tests {
    use super::{IncomingRequest, Mutex, PairingChallenge, PairingStatus};
    use std::time::Instant;

    #[test]
    fn only_live_incoming_requests_can_open_a_dialog() {
        let mut status = PairingStatus {
            state: "requested".into(),
            code: "123456".into(),
            requester_name: String::new(),
            requester_ip: String::new(),
            expires_at_ms: 100,
            detail: String::new(),
        };
        assert!(IncomingRequest::current(&status, 99).is_some());
        assert!(IncomingRequest::current(&status, 100).is_none());
        status.state = "paired".into();
        assert!(IncomingRequest::current(&status, 99).is_none());
    }

    #[test]
    fn declining_an_old_request_does_not_clear_its_replacement() {
        let mut displayed = IncomingRequest {
            code: "123456".into(),
            expires_at_ms: 100,
        };
        let pending = Mutex::new(Some(PairingChallenge {
            code: displayed.code.clone(),
            requester_id: String::new(),
            requester_name: String::new(),
            requester_ip: String::new(),
            requester_host: String::new(),
            requester_public_key: String::new(),
            requester_protocol_version: 0,
            expires_at: Instant::now(),
            expires_at_ms: 200,
            attempts: 0,
        }));
        displayed.decline(&pending).unwrap();
        assert!(pending.lock().unwrap().is_some());
        displayed.expires_at_ms = 200;
        displayed.decline(&pending).unwrap();
        assert!(pending.lock().unwrap().is_none());
    }
}
