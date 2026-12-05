#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod desktop;
#[cfg(target_os = "windows")]
mod service_image;
mod shell;
mod startup;
mod ui;

use desktop::{AppHandle, RuntimeRef};

mod updates {
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub(crate) enum UpdateChannel {
        Beta,
        #[default]
        #[serde(other)]
        Stable,
    }

    impl UpdateChannel {
        pub(crate) fn releases_url(self) -> String {
            let path = match self {
                Self::Beta => "tag/beta",
                Self::Stable => "latest",
            };
            format!("{}/releases/{path}", crate::REPOSITORY_URL)
        }
    }
}

include!(concat!(env!("OUT_DIR"), "/runtime.rs"));

#[cfg(target_os = "windows")]
extern crate self as mykvm_lib;
#[cfg(target_os = "windows")]
include!(concat!(::std::env!("OUT_DIR"), "/windows_helper.rs"));

fn show_main_window_handle(app: &AppHandle) -> Result<(), String> {
    app.dispatch(desktop::Event::Show)
}

fn update_runtime_tray_state(_app: &AppHandle, _started: bool) {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    let _ = _app.dispatch(desktop::Event::RuntimeStateChanged(_started));
}

fn mark_explicit_quit(_: &AppHandle) {}

fn run_requested_update(_: AppHandle) {
    log::info!("Ignoring Tauri installer request in the GPUI edition");
}

fn detect_local_screens(_: &AppHandle, device_id: &str) -> Vec<Screen> {
    desktop::screens(device_id)
}

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "windows")]
    if matches!(
        std::env::args_os()
            .nth(1)
            .as_deref()
            .and_then(std::ffi::OsStr::to_str),
        Some("--service" | "--worker")
    ) {
        return windows_helper::main().map_err(anyhow::Error::msg);
    }

    if std::env::args_os().any(|arg| arg == "--preview") {
        let directory = tempfile::tempdir()?;
        return shell::run(Some(directory.path().to_path_buf()));
    }
    if handle_process_control_args() {
        return Ok(());
    }
    if !acquire_single_instance() {
        if !launched_from_autostart() {
            activate_existing_instance();
        }
        return Ok(());
    }
    shell::run(None)
}
