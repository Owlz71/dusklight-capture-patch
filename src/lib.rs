pub mod audio;
pub mod capture;
pub mod config;
pub mod encoder;
pub mod muxer;
pub mod replay;
pub mod win32;

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs;
use std::path::PathBuf;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::capture::{capture_client_to_png, find_main_window_for_pid};
use crate::config::{get_module_dir, load_config, log_line};
use crate::replay::ReplayRecorder;
use crate::win32::*;

const NINTENDO_VID: u32 = 0x057E;
const SWITCH_PRO_PID: u32 = 0x2009;
const DEBOUNCE_MS: u64 = 250;
const TIMER_ID_HOLD: usize = 1;
const TIMER_POLL_MS: u32 = 50;

static DLL_HMODULE: AtomicIsize = AtomicIsize::new(0);
static BASE_DIR: OnceLock<PathBuf> = OnceLock::new();
static REPLAY_RECORDER: OnceLock<Arc<ReplayRecorder>> = OnceLock::new();
static CAPTURING: AtomicBool = AtomicBool::new(false);
static SAVING_REPLAY: AtomicBool = AtomicBool::new(false);

struct InputState {
    device_cache: HashMap<HANDLE, bool>,
    prev_capture_pressed: bool,
    press_start: Option<Instant>,
    long_press_triggered: bool,
    last_trigger: Option<Instant>,
    hold_ms: u64,
    raw_buf: Vec<u8>,
}

impl InputState {
    fn new() -> Self {
        Self {
            device_cache: HashMap::new(),
            prev_capture_pressed: false,
            press_start: None,
            long_press_triggered: false,
            last_trigger: None,
            hold_ms: 1000,
            raw_buf: Vec::with_capacity(256),
        }
    }

    fn set_hold_ms(&mut self, hold_ms: u64) {
        self.hold_ms = hold_ms;
    }

    fn is_switch_pro(&mut self, hdevice: HANDLE) -> bool {
        if let Some(&cached) = self.device_cache.get(&hdevice) {
            return cached;
        }
        let mut info = RID_DEVICE_INFO::default();
        let mut cb_size = std::mem::size_of::<RID_DEVICE_INFO>() as u32;
        let res = unsafe {
            GetRawInputDeviceInfoW(
                hdevice,
                RIDI_DEVICEINFO,
                &mut info as *mut RID_DEVICE_INFO as *mut c_void,
                &mut cb_size,
            )
        };
        let is_pro = if res != u32::MAX && info.dwType == RIM_TYPEHID {
            let hid = unsafe { info.u.hid };
            hid.dwVendorId == NINTENDO_VID && hid.dwProductId == SWITCH_PRO_PID
        } else {
            false
        };
        self.device_cache.insert(hdevice, is_pro);
        if is_pro {
            if let Some(dir) = BASE_DIR.get() {
                log_line(
                    dir,
                    &format!(
                        "Detected Switch Pro Controller (VID=0x{:04X}, PID=0x{:04X}, hDevice=0x{:X})",
                        NINTENDO_VID, SWITCH_PRO_PID, hdevice
                    ),
                );
            }
        }
        is_pro
    }

    fn check_hold_threshold(&mut self, hwnd: HWND) {
        if !self.prev_capture_pressed || self.long_press_triggered {
            return;
        }
        if let Some(start) = self.press_start {
            if start.elapsed() >= Duration::from_millis(self.hold_ms) {
                self.long_press_triggered = true;
                unsafe {
                    KillTimer(hwnd, TIMER_ID_HOLD);
                }
                trigger_replay_save_async();
            }
        }
    }

    fn handle_raw_input(&mut self, hwnd: HWND, hrawinput: HRAWINPUT) {
        let header_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
        let mut size: u32 = 0;
        let res =
            unsafe { GetRawInputData(hrawinput, RID_INPUT, null_mut(), &mut size, header_size) };
        if res == u32::MAX || size < header_size {
            return;
        }
        if self.raw_buf.len() < size as usize {
            self.raw_buf.resize(size as usize, 0);
        }
        let mut read_size = size;
        let actual = unsafe {
            GetRawInputData(
                hrawinput,
                RID_INPUT,
                self.raw_buf.as_mut_ptr() as *mut c_void,
                &mut read_size,
                header_size,
            )
        };
        if actual == u32::MAX
            || (actual as usize)
                < std::mem::size_of::<RAWINPUTHEADER>() + std::mem::size_of::<RAWHID_PREFIX>()
        {
            return;
        }

        let header = unsafe { *(self.raw_buf.as_ptr() as *const RAWINPUTHEADER) };
        if header.dwType != RIM_TYPEHID {
            return;
        }
        if !self.is_switch_pro(header.hDevice) {
            return;
        }

        let hid_offset = std::mem::size_of::<RAWINPUTHEADER>();
        let hid_prefix =
            unsafe { *(self.raw_buf.as_ptr().add(hid_offset) as *const RAWHID_PREFIX) };
        let data_offset = hid_offset + std::mem::size_of::<RAWHID_PREFIX>();
        let size_hid = hid_prefix.dwSizeHid as usize;
        let count = hid_prefix.dwCount as usize;
        if size_hid == 0 || count == 0 {
            return;
        }
        let actual_len = actual as usize;

        for i in 0..count {
            let start = data_offset.saturating_add(i.saturating_mul(size_hid));
            let end = start.saturating_add(size_hid);
            if end > actual_len {
                break;
            }
            let report = &self.raw_buf[start..end];
            let pressed_opt = match report[0] {
                0x30 if report.len() >= 5 => Some((report[4] & 0x20) != 0),
                0x3F if report.len() >= 3 => Some((report[2] & 0x20) != 0),
                _ => None,
            };

            if let Some(pressed) = pressed_opt {
                if pressed && !self.prev_capture_pressed {
                    // Key down
                    self.prev_capture_pressed = true;
                    self.press_start = Some(Instant::now());
                    self.long_press_triggered = false;
                    unsafe {
                        SetTimer(hwnd, TIMER_ID_HOLD, TIMER_POLL_MS, std::ptr::null());
                    }
                } else if pressed && self.prev_capture_pressed {
                    // Still held
                    self.check_hold_threshold(hwnd);
                } else if !pressed && self.prev_capture_pressed {
                    // Key up
                    unsafe {
                        KillTimer(hwnd, TIMER_ID_HOLD);
                    }
                    let was_long = self.long_press_triggered;
                    self.prev_capture_pressed = false;
                    self.press_start = None;
                    self.long_press_triggered = false;

                    if !was_long {
                        let now = Instant::now();
                        let ok_debounce = self
                            .last_trigger
                            .map(|t| now.duration_since(t) >= Duration::from_millis(DEBOUNCE_MS))
                            .unwrap_or(true);
                        if ok_debounce {
                            self.last_trigger = Some(now);
                            trigger_screenshot_async();
                        }
                    }
                }
            }
        }
    }
}

thread_local! {
    static INPUT_STATE: std::cell::RefCell<InputState> = std::cell::RefCell::new(InputState::new());
}

fn trigger_screenshot_async() {
    if CAPTURING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let _ = std::thread::spawn(|| {
        do_screenshot();
        CAPTURING.store(false, Ordering::Release);
    });
}

fn do_screenshot() {
    let base_dir = match BASE_DIR.get() {
        Some(d) => d.clone(),
        None => return,
    };
    let cfg = load_config(&base_dir);
    let pid = unsafe { GetCurrentProcessId() };
    let hwnd = match find_main_window_for_pid(pid) {
        Some(h) => h,
        None => {
            log_line(&base_dir, "Capture skipped: main window not found.");
            return;
        }
    };

    if let Err(e) = fs::create_dir_all(&cfg.output_dir) {
        log_line(
            &base_dir,
            &format!("Failed to create output_dir {:?}: {}", cfg.output_dir, e),
        );
        return;
    }

    let (_, file_ts) = format_local_timestamp();
    let out_path = cfg.output_dir.join(format!("Dusklight_{}.png", file_ts));

    match capture_client_to_png(hwnd, &out_path) {
        Ok(res) => {
            log_line(
                &base_dir,
                &format!(
                    "Saved screenshot: {} ({}x{}, method={}, non_black={:.1}%)",
                    out_path.display(),
                    res.width,
                    res.height,
                    res.method,
                    res.non_black_ratio * 100.0
                ),
            );
            if cfg.sound {
                unsafe {
                    Beep(1200, 60);
                }
            }
        }
        Err(err) => {
            log_line(&base_dir, &format!("Capture failed: {}", err));
        }
    }
}

fn trigger_replay_save_async() {
    if SAVING_REPLAY
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let _ = std::thread::spawn(|| {
        do_save_replay();
        SAVING_REPLAY.store(false, Ordering::Release);
    });
}

fn do_save_replay() {
    let base_dir = match BASE_DIR.get() {
        Some(d) => d.clone(),
        None => return,
    };
    let cfg = load_config(&base_dir);
    let recorder = match REPLAY_RECORDER.get() {
        Some(r) => Arc::clone(r),
        None => {
            log_line(
                &base_dir,
                "Replay save skipped: replay buffer is not active (replay_enabled=false).",
            );
            return;
        }
    };

    // Instant Switch-style 2-tone confirmation beep on long-press trigger
    if cfg.sound {
        unsafe {
            Beep(1000, 55);
            Sleep(40);
            Beep(1450, 80);
        }
    }

    if let Err(e) = fs::create_dir_all(&cfg.output_dir) {
        log_line(
            &base_dir,
            &format!("Failed to create output_dir {:?}: {}", cfg.output_dir, e),
        );
        return;
    }

    let ts = format_replay_timestamp();
    let out_path = cfg
        .output_dir
        .join(format!("Dusklight_Replay_{}.mp4", ts));

    let t0 = Instant::now();
    match recorder.save_replay(&out_path) {
        Ok(res) => {
            log_line(
                &base_dir,
                &format!(
                    "Saved replay: {} ({}x{} @ {}fps, {:.2}s, {} frames, audio={} [{} chunks], {} KB, export={}ms, encoder={})",
                    res.path.display(),
                    res.width,
                    res.height,
                    res.fps,
                    res.duration_secs,
                    res.video_frames,
                    res.has_audio,
                    res.audio_chunks,
                    res.file_size / 1024,
                    t0.elapsed().as_millis(),
                    res.encoder_name
                ),
            );
        }
        Err(e) => {
            log_line(&base_dir, &format!("Replay save failed: {}", e));
        }
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize {
    match msg {
        WM_INPUT => {
            INPUT_STATE.with(|cell| {
                cell.borrow_mut().handle_raw_input(hwnd, lparam);
            });
            0
        }
        WM_TIMER => {
            if wparam == TIMER_ID_HOLD {
                INPUT_STATE.with(|cell| {
                    cell.borrow_mut().check_hold_threshold(hwnd);
                });
            }
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_ID_HOLD);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn worker_thread(_param: *mut c_void) -> u32 {
    let hmod = DLL_HMODULE.load(Ordering::Acquire);
    let base_dir = get_module_dir(hmod);
    let _ = BASE_DIR.set(base_dir.clone());

    let cfg = load_config(&base_dir);
    let pid = GetCurrentProcessId();

    INPUT_STATE.with(|cell| {
        cell.borrow_mut().set_hold_ms(cfg.hold_ms);
    });

    log_line(
        &base_dir,
        &format!(
            "DusklightScreenshot v0.2 initialized (PID={}, output_dir={}, sound={}, replay_enabled={}, replay={}s@{}fps/{}kbps, audio={}, hold_ms={})",
            pid,
            cfg.output_dir.display(),
            cfg.sound,
            cfg.replay_enabled,
            cfg.replay_seconds,
            cfg.replay_fps,
            cfg.replay_bitrate_kbps,
            cfg.replay_audio,
            cfg.hold_ms
        ),
    );

    if cfg.replay_enabled {
        let recorder = Arc::new(ReplayRecorder::start(
            pid,
            cfg.replay_seconds,
            cfg.replay_fps,
            cfg.replay_bitrate_kbps,
            cfg.replay_audio,
            Some(base_dir.clone()),
        ));
        let _ = REPLAY_RECORDER.set(recorder);
    }

    let class_name = to_wide_null("DusklightScreenshotRawInputClass");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hmod,
        hIcon: 0,
        hCursor: 0,
        hbrBackground: 0,
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: 0,
    };

    if RegisterClassExW(&wc) == 0 {
        log_line(
            &base_dir,
            &format!("RegisterClassExW failed (err={})", GetLastError()),
        );
        return 1;
    }

    let hwnd = CreateWindowExW(
        0,
        class_name.as_ptr(),
        std::ptr::null(),
        0,
        0,
        0,
        0,
        0,
        HWND_MESSAGE,
        0,
        hmod,
        null_mut(),
    );
    if hwnd == 0 {
        log_line(
            &base_dir,
            &format!(
                "CreateWindowExW(HWND_MESSAGE) failed (err={})",
                GetLastError()
            ),
        );
        return 1;
    }

    let devices = [
        RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x05, // Game Pad
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        },
        RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x04, // Joystick
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        },
    ];

    if RegisterRawInputDevices(
        devices.as_ptr(),
        devices.len() as u32,
        std::mem::size_of::<RAWINPUTDEVICE>() as u32,
    ) == 0
    {
        log_line(
            &base_dir,
            &format!("RegisterRawInputDevices failed (err={})", GetLastError()),
        );
        return 1;
    }

    log_line(
        &base_dir,
        &format!(
            "Raw Input listener active (Switch Pro Capture: short-press=PNG, hold {}ms=MP4 replay).",
            cfg.hold_ms
        ),
    );

    let mut msg = MSG::default();
    while GetMessageW(&mut msg, 0, 0, 0) > 0 {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    0
}

#[no_mangle]
pub unsafe extern "system" fn DllMain(
    hinst_dll: HMODULE,
    fdw_reason: u32,
    _lpv_reserved: *mut c_void,
) -> BOOL {
    if fdw_reason == DLL_PROCESS_ATTACH {
        DLL_HMODULE.store(hinst_dll, Ordering::Release);
        DisableThreadLibraryCalls(hinst_dll);
        let hthread = CreateThread(null_mut(), 0, Some(worker_thread), null_mut(), 0, null_mut());
        if hthread != 0 {
            CloseHandle(hthread);
        }
    }
    1
}
