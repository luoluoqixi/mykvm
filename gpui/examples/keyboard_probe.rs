//! Interactive, time-limited Windows diagnostic. Callback entry counts are
//! gated by the UI's last sample of the two test windows. A separate live
//! check measures foreground mismatches. No key values, raw payloads or
//! individual input events are recorded. Always pass input on unmodified.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() {
    if let Err(e) = probe::run() {
        eprintln!("probe error: {e}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod probe {
    use std::{
        io::{self, Write},
        mem::size_of,
        ptr::{null, null_mut},
        sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
        time::{Duration, Instant},
    };
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HWND, WAIT_OBJECT_0},
        System::{
            LibraryLoader::GetModuleHandleW,
            Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
        },
        UI::{Input::*, WindowsAndMessaging::*},
    };

    #[derive(Default)]
    struct Counts {
        entries: AtomicU32,
        mismatch: AtomicU32,
        non_action: AtomicU32,
        raw: AtomicU32,
        downs: AtomicU32,
        ups: AtomicU32,
        other: AtomicU32,
        injected: AtomicU32,
        downstream_blocked: AtomicU32,
        window_messages: AtomicU32,
        slow_chain_ms: AtomicU32,
    }

    static CONTROL: Counts = Counts::new();
    static APP: Counts = Counts::new();
    static RETURN: Counts = Counts::new();
    static EXITED: Counts = Counts::new();
    static ACTIVE: AtomicU32 = AtomicU32::new(0);
    static APP_EXITED: AtomicBool = AtomicBool::new(false);
    static SOLO: AtomicBool = AtomicBool::new(false);

    struct Process(windows_sys::Win32::Foundation::HANDLE);
    impl Drop for Process {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    fn bucket(id: u32) -> Option<&'static Counts> {
        match id {
            1 => Some(&CONTROL),
            2 => Some(&APP),
            3 => Some(&RETURN),
            4 => Some(&EXITED),
            _ => None,
        }
    }
    static PHASE: AtomicU32 = AtomicU32::new(0);
    static STOP: AtomicBool = AtomicBool::new(false);
    static PUMP: AtomicU32 = AtomicU32::new(0);
    static LOOPS: AtomicU32 = AtomicU32::new(0);
    static TEST_HWND: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static APP_HWND: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static APP_PID: AtomicU32 = AtomicU32::new(0);

    impl Counts {
        const fn new() -> Self {
            Self {
                entries: AtomicU32::new(0),
                mismatch: AtomicU32::new(0),
                non_action: AtomicU32::new(0),
                raw: AtomicU32::new(0),
                downs: AtomicU32::new(0),
                ups: AtomicU32::new(0),
                other: AtomicU32::new(0),
                injected: AtomicU32::new(0),
                downstream_blocked: AtomicU32::new(0),
                window_messages: AtomicU32::new(0),
                slow_chain_ms: AtomicU32::new(0),
            }
        }

        fn summary(&self) -> String {
            format!(
                "entry={} mismatch={} non_action={} raw={} down={} up={} other={} injected={} downstream_blocked={} window={} max_chain_ms={}",
                self.entries.load(Relaxed), self.mismatch.load(Relaxed), self.non_action.load(Relaxed),
                self.raw.load(Relaxed),
                self.downs.load(Relaxed), self.ups.load(Relaxed), self.other.load(Relaxed),
                self.injected.load(Relaxed),
                self.downstream_blocked.load(Relaxed),
                self.window_messages.load(Relaxed),
                self.slow_chain_ms.load(Relaxed)
            )
        }
    }

    fn control() -> &'static Counts {
        if APP_EXITED.load(Relaxed) {
            &EXITED
        } else if PHASE.load(Relaxed) >= 2 {
            &RETURN
        } else {
            &CONTROL
        }
    }

    // Resolve the application's foreground HWND off the callback thread.
    fn sample() -> u32 {
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.is_null() {
            return 0;
        }
        if hwnd as usize == TEST_HWND.load(Relaxed) {
            if APP_EXITED.load(Relaxed) {
                return 4;
            }
            if PHASE.load(Relaxed) >= 2 {
                PHASE.store(3, Relaxed);
                return 3;
            }
            PHASE.store(1, Relaxed);
            return 1;
        }
        if APP_EXITED.load(Relaxed) {
            return 0;
        }
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        if pid != 0 && pid == APP_PID.load(Relaxed) {
            APP_HWND.store(hwnd as usize, Relaxed);
            if CONTROL.raw.load(Relaxed) >= 4 {
                PHASE.fetch_max(2, Relaxed);
            }
            return 2;
        }
        0
    }

    fn foreground() -> Option<&'static Counts> {
        let hwnd = unsafe { GetForegroundWindow() } as usize;
        if hwnd == 0 {
            return None;
        }
        if hwnd == TEST_HWND.load(Relaxed) && SOLO.load(Relaxed) {
            bucket(ACTIVE.load(Relaxed))
        } else if hwnd == TEST_HWND.load(Relaxed) {
            Some(control())
        } else if !APP_EXITED.load(Relaxed) && hwnd == APP_HWND.load(Relaxed) {
            Some(&APP)
        } else {
            None
        }
    }

    fn observe(ready: std::sync::mpsc::Sender<io::Result<()>>, deadline: Instant) {
        unsafe {
            let mut msg = MSG::default();
            PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);
            let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(count_hook), null_mut(), 0);
            if hook.is_null() {
                let _ = ready.send(Err(io::Error::last_os_error()));
                return;
            }
            let _ = ready.send(Ok(()));
            let mut prev = Instant::now();
            while !STOP.load(Relaxed) && Instant::now() < deadline {
                PUMP.fetch_max(prev.elapsed().as_millis() as u32, Relaxed);
                prev = Instant::now();
                LOOPS.fetch_add(1, Relaxed);
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&msg);
                }
                MsgWaitForMultipleObjects(0, null(), 0, 15, QS_ALLINPUT);
            }
            UnhookWindowsHookEx(hook);
        }
    }

    unsafe extern "system" fn count_hook(code: i32, w: usize, l: isize) -> isize {
        // Count *before* checking the live HWND or flags. Gate only by
        // the independent UI sample, which also scopes the Raw Input count.
        let dest = bucket(ACTIVE.load(Relaxed));
        if let Some(d) = dest {
            d.entries.fetch_add(1, Relaxed);
            if code != HC_ACTION as i32 {
                d.non_action.fetch_add(1, Relaxed);
                return CallNextHookEx(null_mut(), code, w, l);
            }
            if !foreground().is_some_and(|live| std::ptr::eq(d, live)) {
                d.mismatch.fetch_add(1, Relaxed);
                return CallNextHookEx(null_mut(), code, w, l);
            }
        }
        if let Some(dest) = dest {
            let flags = (*(l as *const KBDLLHOOKSTRUCT)).flags;
            if flags & LLKHF_INJECTED == 0 {
                let counter = match w as u32 {
                    WM_KEYDOWN | WM_SYSKEYDOWN => &dest.downs,
                    WM_KEYUP | WM_SYSKEYUP => &dest.ups,
                    _ => &dest.other,
                };
                counter.fetch_add(1, Relaxed);
            } else {
                dest.injected.fetch_add(1, Relaxed);
            }
        }
        let start = Instant::now();
        let result = CallNextHookEx(null_mut(), code, w, l);
        if let Some(dest) = dest {
            dest.slow_chain_ms
                .fetch_max(start.elapsed().as_millis() as u32, Relaxed);
            if result != 0 {
                dest.downstream_blocked.fetch_add(1, Relaxed);
            }
        }
        result
    }

    unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
        match msg {
            WM_INPUT => {
                if let Some(dest) = bucket(ACTIVE.load(Relaxed)) {
                    let mut header = RAWINPUTHEADER::default();
                    let mut len = size_of::<RAWINPUTHEADER>() as u32;
                    let read = GetRawInputData(
                        l as _,
                        RID_HEADER,
                        (&mut header as *mut RAWINPUTHEADER).cast(),
                        &mut len,
                        size_of::<RAWINPUTHEADER>() as u32,
                    );
                    if read == size_of::<RAWINPUTHEADER>() as u32
                        && header.dwType == RIM_TYPEKEYBOARD
                        && !header.hDevice.is_null()
                    {
                        dest.raw.fetch_add(1, Relaxed);
                    }
                }
            }
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
                if !SOLO.load(Relaxed) {
                    control().window_messages.fetch_add(1, Relaxed);
                }
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, w, l)
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    pub(super) fn run() -> io::Result<()> {
        let mut args = std::env::args().skip(1);
        let mode = args.next().unwrap_or_default();
        let solo = mode == "--solo";
        SOLO.store(solo, Relaxed);
        let pid = mode.parse::<u32>().unwrap_or(0);
        let seconds = args
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(120)
            .clamp(2, 180);
        APP_PID.store(pid, Relaxed);
        unsafe {
            // Only wait for exit. No process memory access or termination.
            let app = if solo {
                None
            } else {
                let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
                if handle.is_null() {
                    return Err(io::Error::last_os_error());
                }
                Some(Process(handle))
            };
            let instance = GetModuleHandleW(null());
            let class = windows_sys::w!("MyKVMKeyboardComparison");
            let wc = WNDCLASSW {
                hInstance: instance,
                lpszClassName: class,
                lpfnWndProc: Some(window_proc),
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hbrBackground: 6 as _,
                ..Default::default()
            };
            if RegisterClassW(&wc) == 0 {
                return Err(io::Error::last_os_error());
            }
            let hwnd = CreateWindowExW(
                0,
                class,
                if solo {
                    windows_sys::w!("键盘对照 · 单窗口测试")
                } else {
                    windows_sys::w!("MyKVM 回调入口对照")
                },
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                590,
                375,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if hwnd.is_null() {
                return Err(io::Error::last_os_error());
            }
            let text = CreateWindowExW(
                0,
                windows_sys::w!("STATIC"),
                null(),
                WS_CHILD | WS_VISIBLE,
                18,
                16,
                548,
                if solo { 205 } else { 300 },
                hwnd,
                null_mut(),
                instance,
                null(),
            );
            if text.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut controls = [null_mut(); 3];
            if solo {
                for (i, slot) in controls.iter_mut().enumerate() {
                    let edit = i == 1;
                    let class = if edit {
                        windows_sys::w!("EDIT")
                    } else {
                        windows_sys::w!("BUTTON")
                    };
                    let caption = [
                        windows_sys::w!("① 按钮"),
                        windows_sys::w!(""),
                        windows_sys::w!("③ 按钮"),
                    ][i];
                    *slot = CreateWindowExW(
                        if edit { WS_EX_CLIENTEDGE } else { 0 },
                        class,
                        caption,
                        WS_VISIBLE | WS_CHILD | WS_TABSTOP,
                        20 + i as i32 * 181,
                        230,
                        165,
                        36,
                        hwnd,
                        null_mut(),
                        instance,
                        null(),
                    );
                    if slot.is_null() {
                        return Err(io::Error::last_os_error());
                    }
                }
            }
            let device = RAWINPUTDEVICE {
                usUsagePage: 1,
                usUsage: 6,
                dwFlags: if solo { 0 } else { RIDEV_INPUTSINK },
                hwndTarget: hwnd,
            };
            if RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32) == 0 {
                return Err(io::Error::last_os_error());
            }
            TEST_HWND.store(hwnd as usize, Relaxed);
            let start = Instant::now();
            let (tx, rx) = std::sync::mpsc::channel();
            let worker =
                std::thread::spawn(move || observe(tx, start + Duration::from_secs(seconds)));
            rx.recv()
                .map_err(|_| io::Error::other("diagnostic worker unavailable"))??;
            ShowWindow(hwnd, SW_SHOWNORMAL);
            if solo {
                println!(
                    "mode=solo first=left_button app=edit return=right_button raw=foreground_only"
                );
            }
            let mut next = 0;
            let mut previous_focus = 0;
            let mut focus_counts = [0u32; 5];
            let mut last = Instant::now();
            let mut stall = Duration::ZERO;
            let mut msg = MSG::default();
            'pump: while start.elapsed().as_secs() < seconds {
                stall = stall.max(last.elapsed());
                last = Instant::now();
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    if msg.message == WM_QUIT {
                        break 'pump;
                    }
                    if solo
                        && controls.contains(&msg.hwnd)
                        && matches!(
                            msg.message,
                            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP
                        )
                    {
                        if let Some(dest) = bucket(ACTIVE.load(Relaxed)) {
                            dest.window_messages.fetch_add(1, Relaxed);
                        }
                    }
                    DispatchMessageW(&msg);
                }
                if !APP_EXITED.load(Relaxed)
                    && app
                        .as_ref()
                        .is_some_and(|app| WaitForSingleObject(app.0, 0) == WAIT_OBJECT_0)
                {
                    APP_EXITED.store(true, Relaxed);
                    println!("t={} original_app_exited", start.elapsed().as_millis());
                }
                let focus = if solo {
                    let child = windows_sys::Win32::UI::Input::KeyboardAndMouse::GetFocus();
                    if GetForegroundWindow() != hwnd {
                        0
                    } else {
                        controls
                            .iter()
                            .position(|&h| h == child)
                            .map_or(0, |n| n as u32 + 1)
                    }
                } else {
                    sample()
                };
                ACTIVE.store(focus, Relaxed);
                focus_counts[focus as usize] += 1;
                let elapsed = start.elapsed().as_secs();
                if elapsed >= next || focus != previous_focus {
                    next = elapsed + 1;
                    previous_focus = focus;
                    let focus_name = [
                        "暂停",
                        "① 诊断窗口",
                        "② MyKVM",
                        "③ 返回诊断窗口",
                        "④ MyKVM 已退出",
                    ][focus as usize];
                    let label = if solo {
                        let current = ["请点下方按钮", "① 左侧按钮", "② 中间输入框", "③ 右侧按钮"]
                            [focus as usize];
                        format!("当前：{current}     剩余 {} 秒\r\n只统计本窗口的事件次数，不读取输入内容。\r\n\r\n依次单击下方 ① 左侧按钮、② 中间空白输入框、③ 右侧按钮。\r\n每次点完等 1 秒，再轻按放左 Shift 三次，间隔约 1 秒。\r\n不用打字。结束后可关闭本窗口。\r\n\r\n原始次数    ① {}    ② {}    ③ {}\r\n回调入口    ① {}    ② {}    ③ {}",
                            seconds.saturating_sub(elapsed), CONTROL.raw.load(Relaxed),APP.raw.load(Relaxed),RETURN.raw.load(Relaxed),
                            CONTROL.entries.load(Relaxed), APP.entries.load(Relaxed), RETURN.entries.load(Relaxed))
                    } else {
                        format!(
                        "前台：{focus_name}    剩余 {} 秒\r\n只统计测试期间两个窗口的次数，不保存按键内容。可随时关闭。\r\n\r\n每次切换等 1 秒，再慢按、松开左 Shift 三次。\r\n① 单击此窗口空白处，按放三次。\r\n② 单击 MyKVM 面板空白处，按放三次。\r\n③ 返回此窗口，按放三次。\r\n④ 可选：托盘退出 MyKVM，回到这里等显示“已退出”再按放三次。\r\n\r\n原始次数    ① {}    ② {}    ③ {}    ④ {}\r\n回调入口    ① {}    ② {}    ③ {}    ④ {}\r\n完成后可关闭本窗口。",
                        seconds.saturating_sub(elapsed), CONTROL.raw.load(Relaxed),
                        APP.raw.load(Relaxed), RETURN.raw.load(Relaxed), EXITED.raw.load(Relaxed),
                        CONTROL.entries.load(Relaxed), APP.entries.load(Relaxed), RETURN.entries.load(Relaxed), EXITED.entries.load(Relaxed))
                    };
                    SetWindowTextW(text, wide(&label).as_ptr());
                    if elapsed % 5 == 0 || focus_counts[1..].iter().sum::<u32>() > 0 {
                        println!(
                            "t={} focus={focus} samples={focus_counts:?} first [{}] app [{}] return [{}] exited [{}] worker_max_ms={} loops={} ui_max_ms={}",
                            start.elapsed().as_millis(), CONTROL.summary(), APP.summary(), RETURN.summary(), EXITED.summary(), PUMP.swap(0,Relaxed),LOOPS.swap(0,Relaxed),stall.as_millis()
                        );
                        let _ = io::stdout().flush();
                        stall = Duration::ZERO;
                        focus_counts = [0; 5];
                    }
                }
                MsgWaitForMultipleObjects(0, null(), 0, 20, QS_ALLINPUT);
            }
            ACTIVE.store(0, Relaxed);
            STOP.store(true, Relaxed);
            let _ = worker.join();
            if IsWindow(hwnd) != 0 {
                DestroyWindow(hwnd);
            }
            println!(
                "done first [{}] app [{}] return [{}] exited [{}] worker_max_ms={} ui_max_ms={}",
                CONTROL.summary(),
                APP.summary(),
                RETURN.summary(),
                EXITED.summary(),
                PUMP.load(Relaxed),
                stall.as_millis()
            );
            Ok(())
        }
    }
}
