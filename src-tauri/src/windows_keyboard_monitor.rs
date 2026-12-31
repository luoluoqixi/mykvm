use std::time::{Duration, Instant};

/// Rate-limit unhook/install gaps even when a single good callback interrupts
/// a burst of failures. Only new, unmatched input may trigger another attempt.
#[derive(Default)]
pub(crate) struct KeyboardCaptureRecovery {
    last_attempt: Option<Instant>,
    burst: u8,
    unconfirmed: u8,
}

impl KeyboardCaptureRecovery {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn callbacks_resumed(&mut self) {
        self.unconfirmed = 0;
    }

    pub(crate) fn rebuild_due(&mut self, now: Instant) -> bool {
        if let Some(last) = self.last_attempt {
            let age = now.saturating_duration_since(last);
            let delay = match self.burst {
                1 => 750,
                2 => 2000,
                _ => 5000,
            };
            if age < Duration::from_millis(delay) {
                return false;
            }
            if age >= Duration::from_secs(10) {
                self.burst = 0;
            }
        }
        self.last_attempt = Some(now);
        self.burst = self.burst.saturating_add(1);
        self.unconfirmed = self.unconfirmed.saturating_add(1);
        true
    }

    pub(crate) fn use_owner_thread(&self) -> bool {
        // A fallback that also failed should not permanently put keyboard work
        // on the high-frequency mouse queue.
        self.unconfirmed == 2
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) enum RecoveryAction {
    Wait,
    Verified,
    ManualRepair,
    AutomaticRepair,
}

impl KeyboardCaptureRecovery {
    /// A manual repair never authorizes a crossing without callback proof.
    /// A callback arriving during the local return always wins over a retry.
    pub(crate) fn action(
        &mut self,
        now: Instant,
        verified: bool,
        manual: bool,
        sustained: bool,
    ) -> RecoveryAction {
        if verified {
            self.callbacks_resumed();
            RecoveryAction::Verified
        } else if manual {
            RecoveryAction::ManualRepair
        } else if sustained && self.rebuild_due(now) {
            RecoveryAction::AutomaticRepair
        } else {
            RecoveryAction::Wait
        }
    }
}

/// Count distinct physical presses across queue drains. Key-up, repeat and
/// polling an unchanged WM_INPUT timestamp are not independent evidence.
#[derive(Default)]
pub(crate) struct KeyboardEvidence {
    last_hook: u32,
    baseline: u32,
    last_count: u32,
    since: Option<Instant>,
}

impl KeyboardEvidence {
    pub(crate) fn reset(&mut self, hook: u32, count: u32) {
        *self = Self {
            last_hook: hook,
            baseline: count,
            last_count: count,
            since: None,
        };
    }

    pub(crate) fn clear_stale_hook(&mut self, tick: u32) {
        if self.last_hook == tick {
            self.last_hook = 0;
        }
    }

    pub(crate) fn observe(&mut self, hook: u32, raw: u32, count: u32, now: Instant) -> bool {
        if raw == 0 || KeyboardHookWatchdog::verified(hook, raw) {
            self.reset(hook, count);
            return false;
        }
        if hook != self.last_hook {
            // A callback arrived in this batch, possibly followed by a miss.
            // Do not attribute earlier presses to the new gap.
            self.reset(hook, count);
            return false;
        }
        if self.last_count != count {
            self.last_count = count;
            self.since.get_or_insert(now);
        }
        count.wrapping_sub(self.baseline) >= 2
            && self
                .since
                .is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_millis(350))
    }
}

/// Both callbacks observe the same timestamp, including when the main hook
/// suppresses WM_INPUT. A release must not count as evidence of a new press.
pub(crate) fn paired_down(main: u32, helper: u32, raw_down: u32) -> bool {
    main != 0 && main == helper && KeyboardHookWatchdog::verified(main, raw_down)
}

#[derive(Default)]
pub(crate) struct PairWatchdog {
    since: Option<Instant>,
}
impl PairWatchdog {
    pub(crate) fn missing(&mut self, main: u32, helper: u32, now: Instant) -> bool {
        if main == helper {
            self.since = None;
            return false;
        }
        now.saturating_duration_since(*self.since.get_or_insert(now)) >= Duration::from_millis(100)
    }
}

fn valid_raw_key(vk: u16, make_code: u16) -> bool {
    (1..0xff).contains(&vk) && make_code != 0xff
}

pub(crate) fn win_slot(key: u16, down: bool) -> Option<usize> {
    match key {
        0x5b => Some(usize::from(!down)),
        0x5c => Some(2 + usize::from(!down)),
        _ => None,
    }
}

// A callback for Shift, the other Windows key, or just the matching key-up
// cannot confirm a missing Windows key-down. Store timing only, never text.
#[derive(Default)]
pub(crate) struct WinKeyHealth {
    edges: [KeyboardHookWatchdog; 4],
    reported_up: [u32; 2],
}

impl WinKeyHealth {
    pub(crate) fn observe(&mut self, hooks: [u32; 4], raw: [u32; 4], now: Instant) -> bool {
        let mut missing = false;
        for (i, edge) in self.edges.iter_mut().enumerate() {
            missing |= edge.observe(hooks[i], raw[i], now);
        }
        missing
    }

    // A later unrelated key can hide a missed release from the global watchdog.
    // Do not release a new press that happened after the unmatched key-up.
    pub(crate) fn take_lost_releases(&mut self, hooks: [u32; 4], now: Instant) -> [bool; 2] {
        std::array::from_fn(|side| {
            let up = &self.edges[side * 2 + 1];
            let tick = up.last_raw_tick;
            if !up.expired(now) || self.reported_up[side] == tick {
                return false;
            }
            self.reported_up[side] = tick;
            let down = hooks[side * 2];
            down != 0 && tick.wrapping_sub(down) as i32 > 0
        })
    }

    pub(crate) fn reset(&mut self, raw: [u32; 4]) {
        self.reported_up = [0; 2];
        for (edge, tick) in self.edges.iter_mut().zip(raw) {
            edge.reset(tick);
        }
    }
}

/// Compare keyboard input with keyboard callbacks only. Mouse activity cannot
/// prove that WH_KEYBOARD_LL is still installed.
#[derive(Default)]
pub(crate) struct KeyboardHookWatchdog {
    last_raw_tick: u32,
    missing_since: Option<Instant>,
}

impl KeyboardHookWatchdog {
    pub(crate) fn reset(&mut self, raw_tick: u32) {
        self.last_raw_tick = raw_tick;
        self.missing_since = None;
    }

    pub(crate) fn verified(hook_tick: u32, raw_tick: u32) -> bool {
        hook_tick != 0 && (raw_tick == 0 || raw_tick.wrapping_sub(hook_tick) as i32 <= 32)
    }

    pub(crate) fn observe(&mut self, hook_tick: u32, raw_tick: u32, now: Instant) -> bool {
        let raw_progress = raw_tick != 0
            && (self.last_raw_tick == 0 || raw_tick.wrapping_sub(self.last_raw_tick) as i32 > 0);
        self.last_raw_tick = raw_tick;
        // Both message timestamps use the system tick clock. Allow a small
        // margin for separate delivery paths and service the queue first.
        if raw_tick == 0 || Self::verified(hook_tick, raw_tick) {
            self.missing_since = None;
            return false;
        }
        if raw_progress {
            self.missing_since.get_or_insert(now);
        }
        // One missed key is enough evidence. Unlike GetLastInputInfo, this is
        // keyboard-specific, so idle after that key must not erase the evidence.
        self.expired(now)
    }

    fn expired(&self, now: Instant) -> bool {
        self.missing_since
            .is_some_and(|since| now.saturating_duration_since(since) >= Duration::from_millis(100))
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::{
        mem::size_of,
        ptr,
        sync::{
            atomic::{AtomicU32, Ordering},
            Arc, Mutex,
        },
    };
    use windows_sys::Win32::{
        Foundation::HWND,
        UI::{
            Input::{
                GetRawInputData, RegisterRawInputDevices, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
                RAWKEYBOARD, RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT, RIM_TYPEKEYBOARD,
            },
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_MESSAGE, MSG, WM_INPUT,
            },
        },
    };

    // Called on transitions only. Do not record titles, names, or process IDs.
    pub(crate) fn foreground_kind() -> &'static str {
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY},
            System::Threading::{
                GetCurrentProcessId, OpenProcess, OpenProcessToken,
                PROCESS_QUERY_LIMITED_INFORMATION,
            },
            UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
        };
        unsafe {
            let window = GetForegroundWindow();
            if window.is_null() {
                return "none";
            }
            let mut pid = 0;
            GetWindowThreadProcessId(window, &mut pid);
            if pid == GetCurrentProcessId() {
                return "self";
            }
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                return "unknown";
            }
            let mut token = ptr::null_mut();
            let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token);
            CloseHandle(process);
            if opened == 0 {
                return "unknown";
            }
            let mut elevation = TOKEN_ELEVATION::default();
            let mut bytes = 0;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                (&mut elevation as *mut TOKEN_ELEVATION).cast(),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut bytes,
            );
            CloseHandle(token);
            if ok == 0 {
                "unknown"
            } else if elevation.TokenIsElevated != 0 {
                "elevated"
            } else {
                "standard"
            }
        }
    }

    // Capture threads can overlap briefly during restart. An old monitor must
    // not unregister the new thread's keyboard sink when it is dropped.
    static REGISTRATION_OWNER: Mutex<usize> = Mutex::new(0);

    pub(crate) struct KeyboardMonitor {
        window: HWND,
        win_ticks: std::cell::Cell<[u32; 4]>,
        presses: std::cell::Cell<u32>,
        down_tick: std::cell::Cell<u32>,
        raw_tick: Arc<AtomicU32>,
        physical: Mutex<crate::shortcut_keys::ShortcutKeys>,
        shared_keys: Arc<Mutex<crate::shortcut_keys::ShortcutKeys>>,
    }

    impl KeyboardMonitor {
        pub(crate) fn new(
            raw_tick: Arc<AtomicU32>,
            shared_keys: Arc<Mutex<crate::shortcut_keys::ShortcutKeys>>,
        ) -> Option<Self> {
            let physical = Mutex::new(shared_keys.lock().ok()?.clone());
            let mut owner = REGISTRATION_OWNER.lock().ok()?;
            let window = unsafe {
                CreateWindowExW(
                    0,
                    windows_sys::w!("STATIC"),
                    ptr::null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null(),
                )
            };
            if window.is_null() {
                log::warn!(
                    "could not create keyboard health monitor: {}",
                    std::io::Error::last_os_error()
                );
                return None;
            }
            // Only keyboard headers are observed; high-rate mouse input does
            // not acquire another listener. No legacy messages are suppressed.
            let device = RAWINPUTDEVICE {
                usUsagePage: 1,
                usUsage: 6,
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: window,
            };
            if unsafe { RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32) }
                == 0
            {
                log::warn!(
                    "could not register keyboard health monitor: {}",
                    std::io::Error::last_os_error()
                );
                unsafe {
                    DestroyWindow(window);
                }
                return None;
            }
            *owner = window as usize;
            raw_tick.store(0, Ordering::Relaxed);
            Some(Self {
                window,
                win_ticks: std::cell::Cell::default(),
                presses: std::cell::Cell::default(),
                down_tick: std::cell::Cell::default(),
                raw_tick,
                physical,
                shared_keys,
            })
        }

        pub(crate) fn observe_message(&self, message: &MSG) {
            if message.message != WM_INPUT {
                return;
            }
            if message.hwnd == self.window {
                let mut input = RAWINPUT::default();
                let mut bytes = size_of::<RAWINPUT>() as u32;
                let read = unsafe {
                    GetRawInputData(
                        message.lParam as _,
                        RID_INPUT,
                        (&mut input as *mut RAWINPUT).cast(),
                        &mut bytes,
                        size_of::<RAWINPUTHEADER>() as u32,
                    )
                };
                if read >= (size_of::<RAWINPUTHEADER>() + size_of::<RAWKEYBOARD>()) as u32
                    && read != u32::MAX
                    && input.header.dwType == RIM_TYPEKEYBOARD
                {
                    let keyboard = unsafe { input.data.keyboard };
                    if !input.header.hDevice.is_null()
                        && super::valid_raw_key(keyboard.VKey, keyboard.MakeCode)
                    {
                        self.raw_tick.store(message.time, Ordering::Relaxed);
                        if keyboard.Flags & 1 == 0 {
                            self.down_tick.set(message.time);
                        }
                        if let Some(slot) = super::win_slot(keyboard.VKey, keyboard.Flags & 1 == 0)
                        {
                            let mut ticks = self.win_ticks.get();
                            ticks[slot] = message.time;
                            self.win_ticks.set(ticks);
                        }
                        let key = match keyboard.VKey {
                            0x10 => {
                                if keyboard.MakeCode == 0x36 {
                                    0xA1
                                } else {
                                    0xA0
                                }
                            }
                            0x11 => {
                                if keyboard.Flags & 2 != 0 {
                                    0xA3
                                } else {
                                    0xA2
                                }
                            }
                            0x12 => {
                                if keyboard.Flags & 2 != 0 {
                                    0xA5
                                } else {
                                    0xA4
                                }
                            }
                            key => key,
                        };
                        if let Ok(mut physical) = self.physical.lock() {
                            let down = keyboard.Flags & 1 == 0;
                            if down && !physical.is_pressed(key) {
                                self.presses.set(self.presses.get().wrapping_add(1));
                            }
                            physical.observe(key, down);
                        }
                    }
                }
            }
            // Required for WM_INPUT cleanup, including when our app has focus.
            unsafe {
                DefWindowProcW(
                    message.hwnd,
                    message.message,
                    message.wParam,
                    message.lParam,
                );
            }
        }

        pub(crate) fn presses(&self) -> u32 {
            self.presses.get()
        }

        pub(crate) fn down_tick(&self) -> u32 {
            self.down_tick.get()
        }

        pub(crate) fn win_ticks(&self) -> [u32; 4] {
            self.win_ticks.get()
        }

        pub(crate) fn reconcile_physical_keys(&self) {
            if let (Ok(physical), Ok(mut shared)) = (self.physical.lock(), self.shared_keys.lock())
            {
                shared.reconcile_physical(&physical);
            }
        }
    }

    impl Drop for KeyboardMonitor {
        fn drop(&mut self) {
            if let Ok(mut owner) = REGISTRATION_OWNER.lock() {
                if *owner == self.window as usize {
                    let device = RAWINPUTDEVICE {
                        usUsagePage: 1,
                        usUsage: 6,
                        dwFlags: RIDEV_REMOVE,
                        hwndTarget: ptr::null_mut(),
                    };
                    unsafe {
                        RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32);
                    }
                    *owner = 0;
                }
            }
            unsafe {
                DestroyWindow(self.window);
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) use platform::{foreground_kind, KeyboardMonitor};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paired_recovery_requires_a_new_matching_down_even_without_raw_input() {
        assert!(!paired_down(0, 0, 0));
        assert!(!paired_down(0, 123, 123));
        assert!(!paired_down(123, 0, 123));
        assert!(!paired_down(123, 124, 124));
        assert!(!paired_down(123, 123, 456));
        assert!(paired_down(456, 456, 0));
        assert!(paired_down(456, 456, 123));
        assert!(paired_down(200, 200, u32::MAX - 100));
    }

    #[test]
    fn delayed_dispatch_is_not_a_dead_hook_and_idle_cannot_create_a_gap() {
        let now = Instant::now();
        let mut pair = PairWatchdog::default();
        assert!(!pair.missing(0, 0, now));
        assert!(!pair.missing(50, 100, now));
        assert!(!pair.missing(100, 100, now + Duration::from_millis(90)));
        assert!(!pair.missing(100, 100, now + Duration::from_secs(30)));
        assert!(!pair.missing(200, 100, now + Duration::from_secs(31)));
        assert!(pair.missing(300, 100, now + Duration::from_secs(32)));
        assert!(!pair.missing(300, 300, now + Duration::from_secs(33)));
    }

    #[test]
    fn retry_requires_no_key_and_never_fabricates_a_verified_callback() {
        let mut recovery = KeyboardCaptureRecovery::default();
        let now = Instant::now();
        assert_eq!(
            recovery.action(now, false, false, false),
            RecoveryAction::Wait
        );
        assert_eq!(
            recovery.action(now, false, false, true),
            RecoveryAction::AutomaticRepair
        );
        assert_eq!(
            recovery.action(now, false, false, true),
            RecoveryAction::Wait
        );
        assert_eq!(
            recovery.action(now, false, true, true),
            RecoveryAction::ManualRepair
        );
        assert_eq!(
            recovery.action(now, true, true, true),
            RecoveryAction::Verified
        );
    }

    #[test]
    fn one_unmatched_press_can_protect_remote_without_reinstalling() {
        let now = Instant::now();
        let mut gap = KeyboardHookWatchdog::default();
        let mut evidence = KeyboardEvidence::default();
        evidence.reset(100, 10);
        for ms in [0, 100, 350, 1000, 10_000] {
            let at = now + Duration::from_millis(ms);
            let raw = 300 + ms as u32;
            assert_eq!(gap.observe(100, raw, at), ms >= 100);
            assert!(!evidence.observe(100, raw, 11, at));
        }
        assert!(evidence.observe(100, 10_400, 12, now + Duration::from_millis(10_100)));
        evidence.reset(0, 12);
        assert!(!evidence.observe(0, 10_400, 12, now + Duration::from_secs(60)));
    }

    #[test]
    fn clearing_pre_gap_timestamp_preserves_press_evidence() {
        let mut evidence = KeyboardEvidence::default();
        let now = Instant::now();
        evidence.reset(100, 10);
        assert!(!evidence.observe(100, 250, 11, now));
        evidence.clear_stale_hook(100);
        assert!(!evidence.observe(0, 300, 11, now + Duration::from_millis(120)));
        assert!(evidence.observe(0, 650, 12, now + Duration::from_millis(400)));
    }

    #[test]
    fn delayed_callback_cancels_repair_even_after_two_presses() {
        let mut evidence = KeyboardEvidence::default();
        let now = Instant::now();
        assert!(!evidence.observe(0, 100, 1, now));
        assert!(!evidence.observe(0, 200, 2, now + Duration::from_millis(120)));
        assert!(!evidence.observe(201, 200, 2, now + Duration::from_millis(390)));
        assert!(!evidence.observe(201, 500, 3, now + Duration::from_millis(500)));
        assert!(!evidence.observe(201, 500, 3, now + Duration::from_secs(2)));
    }

    #[test]
    fn multiple_presses_in_one_drain_and_wrapping_counters_work() {
        let mut evidence = KeyboardEvidence::default();
        let now = Instant::now();
        evidence.reset(0, u32::MAX);
        assert!(!evidence.observe(0, 222, 1, now));
        assert!(evidence.observe(0, 222, 1, now + Duration::from_millis(350)));
        assert!(!evidence.observe(300, 445, 2, now + Duration::from_millis(400)));
    }

    #[test]
    fn recurring_failures_back_off_even_after_one_good_callback() {
        let now = Instant::now();
        let mut recovery = KeyboardCaptureRecovery::default();
        assert!(recovery.rebuild_due(now));
        assert!(!recovery.use_owner_thread());
        recovery.callbacks_resumed();
        assert!(!recovery.rebuild_due(now + Duration::from_millis(491)));
        assert!(recovery.rebuild_due(now + Duration::from_millis(750)));
        assert!(!recovery.use_owner_thread());
        assert!(!recovery.rebuild_due(now + Duration::from_secs(2)));
        assert!(recovery.rebuild_due(now + Duration::from_secs(3)));
        assert!(recovery.use_owner_thread());
        assert!(!recovery.rebuild_due(now + Duration::from_secs(7)));
        assert!(recovery.rebuild_due(now + Duration::from_secs(8)));
        assert!(!recovery.use_owner_thread());
        recovery.reset();
        assert!(recovery.rebuild_due(now + Duration::from_secs(9)));
    }

    #[test]
    fn shift_and_other_win_edges_cannot_verify_a_missing_left_win_down() {
        let mut win = WinKeyHealth::default();
        let now = Instant::now();
        let raw = [100, 160, 0, 0];
        let hooks = [0, 160, 200, 0];
        assert!(!win.observe(hooks, raw, now));
        assert!(KeyboardHookWatchdog::verified(300, 300));
        assert!(win.observe(hooks, raw, now + Duration::from_millis(200)));
        assert!(win.observe(hooks, raw, now + Duration::from_secs(2)));
        assert!(!win.observe([2500, 160, 200, 0], raw, now + Duration::from_secs(3)));
        assert_eq!(win_slot(0x5b, true), Some(0));
        assert_eq!(win_slot(0x5c, false), Some(3));
        assert_eq!(win_slot(0xa0, true), None);
    }

    #[test]
    fn a_missed_win_release_is_reported_once_and_never_releases_a_new_press() {
        let mut win = WinKeyHealth::default();
        let now = Instant::now();
        let raw = [100, 200, 100, 220];
        let hooks = [100, 0, 300, 0];
        win.observe(hooks, raw, now);
        assert_eq!(win.take_lost_releases(hooks, now), [false, false]);
        let later = now + Duration::from_millis(120);
        assert!(win.observe(hooks, raw, later));
        assert_eq!(win.take_lost_releases(hooks, later), [true, false]);
        assert_eq!(win.take_lost_releases(hooks, later), [false, false]);
        win.reset(raw);
        assert!(!win.observe(hooks, raw, later));
    }

    #[test]
    fn reject_keyboard_overruns_and_non_keys() {
        assert!(!valid_raw_key(0xff, 1));
        assert!(!valid_raw_key(0, 1));
        assert!(!valid_raw_key(0x5b, 0xff));
        assert!(valid_raw_key(0x5b, 0x5b));
        assert!(valid_raw_key(0xa0, 0));
    }

    #[test]
    fn missing_keyboard_is_detected_even_when_the_user_stops_after_one_key() {
        let now = Instant::now();
        let mut watchdog = KeyboardHookWatchdog::default();
        assert!(!watchdog.observe(10_000, 10_000, now));
        assert!(!watchdog.observe(10_000, 90_000, now + Duration::from_secs(80)));
        assert!(!watchdog.observe(10_000, 90_000, now + Duration::from_millis(80_099)));
        assert!(watchdog.observe(10_000, 90_000, now + Duration::from_millis(80_100)));
        // A mouse callback changes neither keyboard timestamp nor the result.
        assert!(watchdog.observe(10_000, 90_000, now + Duration::from_secs(81)));
    }

    #[test]
    fn small_clock_skew_and_idle_do_not_trigger_recovery() {
        let now = Instant::now();
        let mut watchdog = KeyboardHookWatchdog::default();
        assert!(!watchdog.observe(10_000, 10_032, now));
        assert!(!watchdog.observe(10_000, 10_032, now + Duration::from_secs(10)));
        assert!(!watchdog.observe(10_000, 10_033, now + Duration::from_secs(11)));
        assert!(watchdog.observe(10_000, 10_033, now + Duration::from_millis(11_100)));
    }

    #[test]
    fn healthy_keyboard_and_late_queue_servicing_do_not_trigger_repair() {
        let now = Instant::now();
        let mut watchdog = KeyboardHookWatchdog::default();
        assert!(!watchdog.observe(10_000, 10_000, now));
        // A hook services an old queued event after a long idle.
        assert!(!watchdog.observe(90_100, 90_000, now + Duration::from_secs(80)));
        assert!(!watchdog.observe(90_100, 90_000, now + Duration::from_secs(90)));
        // Idle with no keyboard input is also healthy.
        assert!(!KeyboardHookWatchdog::default().observe(0, 0, now));
    }

    #[test]
    fn a_fresh_keyboard_callback_cancels_pending_recovery() {
        let now = Instant::now();
        let mut watchdog = KeyboardHookWatchdog::default();
        assert!(!watchdog.observe(10_000, 20_000, now));
        assert!(!watchdog.observe(20_001, 20_000, now + Duration::from_millis(100)));
        assert!(!watchdog.observe(20_001, 20_000, now + Duration::from_secs(1)));
    }

    #[test]
    fn reset_ignores_evidence_from_before_the_repair() {
        let now = Instant::now();
        let mut watchdog = KeyboardHookWatchdog::default();
        assert!(!watchdog.observe(0, 20_000, now));
        assert!(watchdog.observe(0, 20_000, now + Duration::from_millis(250)));
        watchdog.reset(20_000);
        assert!(!watchdog.observe(0, 20_000, now + Duration::from_secs(1)));
        assert!(!watchdog.observe(0, 21_000, now + Duration::from_secs(2)));
        assert!(watchdog.observe(0, 21_000, now + Duration::from_millis(2_250)));
    }

    #[test]
    fn keyboard_health_handles_tick_wraparound() {
        let now = Instant::now();
        let mut watchdog = KeyboardHookWatchdog::default();
        watchdog.reset(u32::MAX - 100);
        assert!(!watchdog.observe(u32::MAX - 100, 200, now));
        assert!(watchdog.observe(u32::MAX - 100, 200, now + Duration::from_millis(250)));
        assert!(!watchdog.observe(210, 200, now + Duration::from_millis(300)));
    }

    #[test]
    fn first_missed_key_is_detected_after_more_than_twenty_five_days_of_uptime() {
        let now = Instant::now();
        let mut watchdog = KeyboardHookWatchdog::default();
        let tick = i32::MAX as u32 + 10_000;
        assert!(!watchdog.observe(0, tick, now));
        assert!(watchdog.observe(0, tick, now + Duration::from_millis(250)));
    }
}
