use crate::{AppRuntime, Screen};
use serde::Serialize;
use std::{
    path::PathBuf,
    sync::{Mutex, OnceLock},
};

const CONFIG_ID: &str = "com.xzhpl.mykvm";
static STATE: OnceLock<AppRuntime> = OnceLock::new();
static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
static PREVIEW: OnceLock<bool> = OnceLock::new();
// Serializes user commands with the global shortcut and shutdown.
pub(crate) static OPERATIONS: Mutex<()> = Mutex::new(());

pub(crate) fn is_preview() -> bool {
    PREVIEW.get().copied().unwrap_or(false)
}

pub(crate) type State<'a, T> = &'a T;

pub(crate) trait RuntimeRef {
    fn inner(&self) -> &Self;
}

impl RuntimeRef for AppRuntime {
    fn inner(&self) -> &Self {
        self
    }
}

pub(crate) enum Event {
    Show,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    Hide,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    RuntimeStateChanged(bool),
    Quit,
    Main(Box<dyn FnOnce() + Send>),
    Shortcut(Shortcut),
    Notice(String),
    Transfer(serde_json::Value),
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    Register(Shortcut, bool),
}

#[derive(Clone)]
pub(crate) struct AppHandle {
    events: async_channel::Sender<Event>,
    preview_dir: Option<PathBuf>,
}

pub(crate) struct AppConfig {
    pub(crate) version: Option<String>,
}

impl AppHandle {
    pub(crate) fn new(events: async_channel::Sender<Event>, preview_dir: Option<PathBuf>) -> Self {
        Self {
            events,
            preview_dir,
        }
    }

    pub(crate) fn is_preview(&self) -> bool {
        self.preview_dir.is_some()
    }

    pub(crate) fn initialize(&self) -> anyhow::Result<()> {
        let _ = PREVIEW.set(self.is_preview());
        let config = self.app_config_dir().map_err(anyhow::Error::msg)?;
        std::fs::create_dir_all(&config)?;
        init_logging(self.app_log_dir().map_err(anyhow::Error::msg)?);
        RUNTIME.set(tokio::runtime::Runtime::new()?).ok();
        let _ = crate::APP_VERSION.set(env!("MYKVM_PROTOCOL_APP_VERSION").into());
        let layout = crate::detect_local_layout(self);
        let state = AppRuntime::new(self.clone(), config.join("layout.json"), layout);
        STATE
            .set(state)
            .map_err(|_| anyhow::anyhow!("runtime already initialized"))?;
        if !self.is_preview() {
            self.attach_native_callbacks();
        }
        Ok(())
    }

    fn attach_native_callbacks(&self) {
        let toggle = self.clone();
        crate::input::set_runtime_toggle_sender(Box::new(move || {
            let app = toggle.clone();
            run_command(
                move || {
                    crate::toggle_runtime_from_app(&app)
                        .and_then(|_| crate::shell::sync_shortcuts(&app))
                },
                &toggle,
            );
        }));
        let clipboard = self.clone();
        crate::input::set_clipboard_paste_sender(Box::new(move |target| {
            let app = clipboard.clone();
            std::thread::spawn(move || {
                if let Err(error) = crate::request_clipboard_paste(app.state(), target, true) {
                    let _ = app.dispatch(Event::Notice(error));
                }
            });
        }));
        crate::spawn_lock_sync_watcher(self.clone());
        crate::setup_single_instance_events(self.clone());
        crate::wire_native_drag(self);
        let pending_files = std::sync::Arc::downgrade(&self.state().file_transfers);
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(30));
            let Some(files) = pending_files.upgrade() else {
                break;
            };
            if let Ok(mut transfers) = files.lock() {
                transfers.retain(|_, transfer| {
                    if crate::now_ms().saturating_sub(transfer.touched_ms) <= 5 * 60 * 1000 {
                        return true;
                    }
                    let _ = std::fs::remove_file(&transfer.temp_path);
                    false
                });
            };
        });
    }

    pub(crate) fn state(&self) -> &'static AppRuntime {
        STATE.get().expect("runtime initialized")
    }

    pub(crate) fn try_state(&self) -> Option<&'static AppRuntime> {
        STATE.get()
    }

    pub(crate) fn handle(&self) -> &Self {
        self
    }

    pub(crate) fn dispatch(&self, event: Event) -> Result<(), String> {
        self.events
            .try_send(event)
            .map_err(|error| error.to_string())
    }

    pub(crate) fn run_on_main_thread(
        &self,
        callback: impl FnOnce() + Send + 'static,
    ) -> Result<(), String> {
        self.dispatch(Event::Main(Box::new(callback)))
    }

    pub(crate) fn emit(&self, event: &str, payload: impl Serialize) -> Result<(), String> {
        match event {
            "clipboard-paste-error" => {
                let error = serde_json::to_value(payload).map_err(|error| error.to_string())?;
                self.dispatch(Event::Notice(
                    error.as_str().unwrap_or("Clipboard error").into(),
                ))
            }
            "file-transfer-progress" => self.dispatch(Event::Transfer(
                serde_json::to_value(payload).map_err(|error| error.to_string())?,
            )),
            _ => Ok(()),
        }
    }

    pub(crate) fn exit(&self, _: i32) {
        let _ = self.dispatch(Event::Quit);
    }

    pub(crate) fn path(&self) -> &Self {
        self
    }

    pub(crate) fn config(&self) -> AppConfig {
        AppConfig {
            version: Some(env!("MYKVM_PROTOCOL_APP_VERSION").into()),
        }
    }

    pub(crate) fn app_config_dir(&self) -> Result<PathBuf, String> {
        if let Some(directory) = &self.preview_dir {
            return Ok(directory.clone());
        }
        dirs::config_dir()
            .map(|path| path.join(CONFIG_ID))
            .ok_or_else(|| "Configuration directory unavailable".into())
    }

    pub(crate) fn app_log_dir(&self) -> Result<PathBuf, String> {
        if let Some(directory) = &self.preview_dir {
            return Ok(directory.join("logs"));
        }
        #[cfg(target_os = "macos")]
        return dirs::home_dir()
            .map(|home| home.join("Library/Logs").join(CONFIG_ID))
            .ok_or_else(|| "Log directory unavailable".into());
        #[cfg(not(target_os = "macos"))]
        Ok(self.app_data_dir()?.join("logs"))
    }

    pub(crate) fn app_data_dir(&self) -> Result<PathBuf, String> {
        dirs::data_local_dir()
            .map(|path| path.join(CONFIG_ID))
            .ok_or_else(|| "Data directory unavailable".into())
    }

    pub(crate) fn desktop_dir(&self) -> Result<PathBuf, String> {
        dirs::desktop_dir().ok_or_else(|| "Desktop directory unavailable".into())
    }

    pub(crate) fn download_dir(&self) -> Result<PathBuf, String> {
        dirs::download_dir().ok_or_else(|| "Downloads directory unavailable".into())
    }

    pub(crate) fn global_shortcut(&self) -> &Self {
        self
    }

    pub(crate) fn register(&self, shortcut: &str) -> Result<(), String> {
        self.change_shortcut(shortcut, true)
    }

    pub(crate) fn unregister(&self, shortcut: &str) -> Result<(), String> {
        self.change_shortcut(shortcut, false)
    }

    fn change_shortcut(&self, shortcut: &str, register: bool) -> Result<(), String> {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        return self.dispatch(Event::Register(
            shortcut
                .parse()
                .map_err(|e: global_hotkey::hotkey::HotKeyParseError| e.to_string())?,
            register,
        ));
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let _ = (shortcut, register);
            Ok(())
        }
    }
}

pub(crate) fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
    RUNTIME
        .get()
        .expect("Tokio runtime initialized")
        .block_on(future)
}

pub(crate) fn run_command(
    operation: impl FnOnce() -> Result<(), String> + Send + 'static,
    app: &AppHandle,
) {
    let app = app.clone();
    std::thread::spawn(move || {
        let _guard = OPERATIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(error) = operation() {
            let _ = app.dispatch(Event::Notice(error));
        }
    });
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
pub(crate) use global_hotkey::hotkey::HotKey as Shortcut;

#[cfg(any(target_os = "windows", target_os = "macos"))]
static SHORTCUTS: Mutex<Vec<Shortcut>> = Mutex::new(Vec::new());

#[cfg(any(target_os = "windows", target_os = "macos"))]
pub(crate) fn track_shortcut(shortcut: Shortcut, register: bool) {
    let mut shortcuts = SHORTCUTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if register {
        shortcuts.push(shortcut);
    } else {
        shortcuts.retain(|registered| registered.id != shortcut.id);
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
pub(crate) fn registered_shortcut(id: u32) -> Option<Shortcut> {
    SHORTCUTS
        .lock()
        .ok()?
        .iter()
        .find(|shortcut| shortcut.id == id)
        .copied()
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
#[derive(PartialEq)]
pub(crate) struct Shortcut;

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
impl std::str::FromStr for Shortcut {
    type Err = String;

    fn from_str(_: &str) -> Result<Self, Self::Err> {
        Err("Global shortcuts are unavailable on this platform".into())
    }
}

pub(crate) fn screens(device_id: &str) -> Vec<Screen> {
    let displays = display_info::DisplayInfo::all().unwrap_or_default();
    if displays.is_empty() {
        return vec![Screen {
            id: "local-display-1".into(),
            device_id: device_id.into(),
            name: "Display unavailable".into(),
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            scale: 1.0,
            is_primary: true,
        }];
    }
    displays
        .into_iter()
        .enumerate()
        .map(|(ix, display)| {
            let scale = f64::from(display.scale_factor).max(1.0);
            // CoreGraphics already reports origins and dimensions in points.
            let divisor = if cfg!(target_os = "macos") {
                1.0
            } else {
                scale
            };
            Screen {
                id: format!("local-display-{}", ix + 1),
                device_id: device_id.into(),
                name: display.friendly_name,
                x: crate::logical_position(display.x, divisor),
                y: crate::logical_position(display.y, divisor),
                width: crate::logical_size(display.width, divisor),
                height: crate::logical_size(display.height, divisor),
                scale: crate::round_scale(scale),
                is_primary: display.is_primary,
            }
        })
        .collect()
}

struct FileLogger(Mutex<std::fs::File>);

impl log::Log for FileLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record<'_>) {
        use std::io::Write;
        if self.enabled(record.metadata()) {
            if let Ok(mut file) = self.0.lock() {
                if file
                    .metadata()
                    .is_ok_and(|metadata| metadata.len() >= crate::LOG_MAX_FILE_SIZE_BYTES as u64)
                {
                    let _ = file.set_len(0);
                }
                let _ = writeln!(
                    file,
                    "{} [{}] {}",
                    crate::now_ms(),
                    record.level(),
                    record.args()
                );
            }
        }
    }

    fn flush(&self) {}
}

fn init_logging(directory: PathBuf) {
    static LOGGER: OnceLock<FileLogger> = OnceLock::new();
    let file = std::fs::create_dir_all(&directory).and_then(|_| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(directory.join("mykvm-gpui.log"))
    });
    if let Ok(file) = file {
        let logger = LOGGER.get_or_init(|| FileLogger(Mutex::new(file)));
        let _ = log::set_logger(logger);
        log::set_max_level(log::LevelFilter::Info);
    }
}
