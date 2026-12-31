//! Windows controller only. The second process must install its observer
//! *after* the routing hook. It never handles a key or waits for MyKVM in a callback.
use std::{
    env, io,
    mem::size_of,
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    process::{Child, Command, Stdio},
    ptr,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering::SeqCst},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        GetLastError, ERROR_ALREADY_EXISTS, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    System::{
        Memory::{
            CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_WRITE,
            MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
        },
        Threading::{OpenProcess, WaitForSingleObject, CREATE_NO_WINDOW, PROCESS_SYNCHRONIZE},
    },
    UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW,
        SetWindowsHookExW, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, PM_REMOVE,
        QS_ALLINPUT, WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
    },
};

const ARG: &str = "--keyboard-helper";
const CHANNEL: &str = "MYKVM_KEYBOARD_CHANNEL";

// A fresh, zero-filled page for each capture session. No key codes, text,
// cursor data, or network credentials cross this boundary.
#[repr(C)]
struct Signals {
    parent: AtomicU32,
    requested: AtomicU32,
    installed: AtomicU32,
    down: AtomicU32,
    stop: AtomicU32,
    pulse: AtomicU32,
}

struct Mapping {
    _handle: OwnedHandle,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}
// The view remains mapped until the last owner drops it. All fields are
// aligned process-shared 32-bit atomics, never accessed non-atomically.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}
impl Mapping {
    fn open(name: &str, create: bool) -> io::Result<Self> {
        let name: Vec<_> = format!("Local\\MyKVM-Keyboard-{name}\0")
            .encode_utf16()
            .collect();
        unsafe {
            let raw = if create {
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    ptr::null(),
                    PAGE_READWRITE,
                    0,
                    size_of::<Signals>() as u32,
                    name.as_ptr(),
                )
            } else {
                OpenFileMappingW(FILE_MAP_WRITE, 0, name.as_ptr())
            };
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            let exists = create && GetLastError() == ERROR_ALREADY_EXISTS;
            let handle = OwnedHandle::from_raw_handle(raw);
            if exists {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            let view = MapViewOfFile(raw, FILE_MAP_WRITE, 0, 0, size_of::<Signals>());
            if view.Value.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                _handle: handle,
                view,
            })
        }
    }
    fn signals(&self) -> &Signals {
        unsafe { &*self.view.Value.cast::<Signals>() }
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            UnmapViewOfFile(self.view);
        }
    }
}

thread_local! {
    // Only the auxiliary process sets this, before installing its hook.
    static OBSERVER: std::cell::OnceCell<Mapping> = const { std::cell::OnceCell::new() };
}
unsafe extern "system" fn observe(code: i32, w: usize, l: isize) -> isize {
    if code == 0 && matches!(w as u32, WM_KEYDOWN | WM_SYSKEYDOWN) {
        let event = unsafe { &*(l as *const KBDLLHOOKSTRUCT) };
        if event.flags & LLKHF_INJECTED == 0 {
            OBSERVER.with(|cell| {
                if let Some(map) = cell.get() {
                    map.signals().down.store(event.time.max(1), SeqCst);
                }
            });
        }
    }
    unsafe { CallNextHookEx(ptr::null_mut(), code, w, l) }
}

pub(crate) fn dispatch() -> bool {
    if env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new(ARG)) {
        return false;
    }
    if let Err(error) = run_observer() {
        eprintln!("keyboard observer failed: {error}");
        std::process::exit(1);
    }
    true
}

fn run_observer() -> io::Result<()> {
    let name = env::var(CHANNEL).map_err(|_| io::ErrorKind::InvalidInput)?;
    let mapping = Mapping::open(&name, false)?;
    let pid = mapping.signals().parent.load(SeqCst);
    let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    let parent = unsafe { OwnedHandle::from_raw_handle(raw) };
    OBSERVER.with(|cell| {
        let state = cell.get_or_init(|| mapping).signals();
        let mut msg = MSG::default();
        let mut hook: windows_sys::Win32::UI::WindowsAndMessaging::HHOOK = ptr::null_mut();
        let mut generation = 0;
        let result = loop {
            if state.stop.load(SeqCst) != 0 {
                break Ok(());
            }
            unsafe {
                while PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&msg);
                }
            }
            let requested = state.requested.load(SeqCst);
            if generation != requested {
                let replacement =
                    unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(observe), ptr::null_mut(), 0) };
                if replacement.is_null() {
                    break Err(io::Error::last_os_error());
                }
                if !hook.is_null() {
                    unsafe {
                        UnhookWindowsHookEx(hook);
                    }
                }
                hook = replacement;
                generation = requested;
                state.down.store(0, SeqCst);
                state.installed.store(generation, SeqCst);
            }
            state.pulse.fetch_add(1, SeqCst);
            let wait = unsafe {
                MsgWaitForMultipleObjects(1, &parent.as_raw_handle(), 0, 250, QS_ALLINPUT)
            };
            if wait == WAIT_OBJECT_0 {
                break Ok(());
            }
            if wait != WAIT_TIMEOUT && wait != WAIT_OBJECT_0 + 1 {
                break Err(io::Error::last_os_error());
            }
        };
        state.installed.store(0, SeqCst);
        if !hook.is_null() {
            unsafe {
                UnhookWindowsHookEx(hook);
            }
        }
        result
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Off,
    Starting,
    Waiting,
    Verified,
    Restarting,
    Failed,
}

#[derive(Default)]
pub(crate) struct Helper {
    map: std::sync::OnceLock<Arc<Mapping>>,
    failed: Arc<AtomicBool>,
}
impl Helper {
    pub(crate) fn start(&self) {
        if self.map.get().is_some() {
            return;
        }
        if let Err(error) = self.launch() {
            self.failed.store(true, SeqCst);
            log::error!("keyboard helper initialization failed: {error}");
        }
    }
    fn launch(&self) -> io::Result<()> {
        use ring::rand::{SecureRandom, SystemRandom};
        let mut random = [0u8; 16];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| io::Error::other("channel creation failed"))?;
        let name = format!("{:032x}", u128::from_le_bytes(random));
        let map = Arc::new(Mapping::open(&name, true)?);
        map.signals().parent.store(std::process::id(), SeqCst);
        map.signals().requested.store(1, SeqCst);
        let worker = map.clone();
        let failed = self.failed.clone();
        thread::Builder::new()
            .name("mykvm-keyboard-supervisor".into())
            .spawn(move || {
                supervise(worker.signals(), &name, &failed);
            })?;
        if let Err(extra) = self.map.set(map) {
            extra.signals().stop.store(1, SeqCst);
        }
        Ok(())
    }
    pub(crate) fn ready(&self) -> bool {
        self.map.get().is_some_and(|map| {
            let state = map.signals();
            state.installed.load(SeqCst) == state.requested.load(SeqCst)
                && state.stop.load(SeqCst) == 0
        })
    }
    pub(crate) fn down(&self) -> u32 {
        self.map
            .get()
            .map_or(0, |map| map.signals().down.load(SeqCst))
    }
    pub(crate) fn status(&self) -> Status {
        if self.failed.load(SeqCst) {
            return Status::Failed;
        }
        let Some(map) = self.map.get() else {
            return Status::Off;
        };
        if !self.ready() {
            if map.signals().requested.load(SeqCst) == 1 {
                Status::Starting
            } else {
                Status::Restarting
            }
        } else if self.down() == 0 {
            Status::Waiting
        } else {
            Status::Verified
        }
    }
    pub(crate) fn rearm(&self) {
        if let Some(map) = self.map.get() {
            map.signals().requested.fetch_add(1, SeqCst);
        }
    }
    pub(crate) fn stop(&self) {
        if let Some(map) = self.map.get() {
            map.signals().stop.store(1, SeqCst);
        }
    }
}
impl Drop for Helper {
    fn drop(&mut self) {
        self.stop();
    }
}

fn spawn(name: &str) -> io::Result<Child> {
    Command::new(env::current_exe()?)
        .arg(ARG)
        .env(CHANNEL, name)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

fn supervise(state: &Signals, name: &str, failed: &AtomicBool) {
    let mut delay = 250;
    while state.stop.load(SeqCst) == 0 {
        let started = Instant::now();
        match spawn(name) {
            Ok(mut child) => {
                let mut pulse = state.pulse.load(SeqCst);
                let mut last = started;
                let mut generation = 0;
                loop {
                    let wait = unsafe { WaitForSingleObject(child.as_raw_handle(), 500) };
                    if wait == WAIT_OBJECT_0 {
                        break;
                    }
                    let current = state.pulse.load(SeqCst);
                    if current != pulse {
                        last = Instant::now();
                        pulse = current;
                    }
                    let installed = state.installed.load(SeqCst);
                    if installed != 0 && generation != installed {
                        generation = installed;
                        failed.store(false, SeqCst);
                        log::info!(
                            "keyboard helper ready pid={} generation={generation}",
                            child.id()
                        );
                    }
                    if wait != WAIT_TIMEOUT || last.elapsed() >= Duration::from_secs(5) {
                        log::warn!("keyboard helper unresponsive pid={}", child.id());
                        let _ = child.kill();
                        break;
                    }
                }
                let result = child.wait();
                log::info!(
                    "keyboard helper exited pid={} status={result:?}",
                    child.id()
                );
            }
            Err(error) => log::warn!("keyboard helper start failed: {error}"),
        }
        state.installed.store(0, SeqCst);
        state.down.store(0, SeqCst);
        if state.stop.load(SeqCst) != 0 {
            break;
        }
        failed.store(true, SeqCst);
        state.requested.fetch_add(1, SeqCst);
        if started.elapsed() > Duration::from_secs(10) {
            delay = 250;
        }
        log::warn!("keyboard helper unavailable; restarting in {delay} ms");
        thread::sleep(Duration::from_millis(delay));
        delay = (delay * 2).min(5000);
    }
}
