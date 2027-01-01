use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use version::capture;
use version::replay::ReplayRecorder;
use version::win32::*;

type GetFileVersionInfoSizeWFn = unsafe extern "system" fn(*const u16, *mut u32) -> u32;

const VERSION_EXPORTS: &[&[u8]] = &[
    b"GetFileVersionInfoA\0",
    b"GetFileVersionInfoByHandle\0",
    b"GetFileVersionInfoExA\0",
    b"GetFileVersionInfoExW\0",
    b"GetFileVersionInfoSizeA\0",
    b"GetFileVersionInfoSizeExA\0",
    b"GetFileVersionInfoSizeExW\0",
    b"GetFileVersionInfoSizeW\0",
    b"GetFileVersionInfoW\0",
    b"VerFindFileA\0",
    b"VerFindFileW\0",
    b"VerInstallFileA\0",
    b"VerInstallFileW\0",
    b"VerLanguageNameA\0",
    b"VerLanguageNameW\0",
    b"VerQueryValueA\0",
    b"VerQueryValueW\0",
];

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn main() {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage:");
        eprintln!("  verify_tool test-dll <path_to_version.dll>");
        eprintln!("  verify_tool capture <pid> <output.png>");
        eprintln!("  verify_tool test-replay <pid> <output.mp4> [seconds=5] [fps=30] [bitrate_kbps=8000]");
        std::process::exit(2);
    }

    match args[1].as_str() {
        "test-dll" => {
            let dll_path = &args[2];
            let wide_dll = to_wide_null(dll_path);
            let hmod = unsafe { LoadLibraryW(wide_dll.as_ptr()) };
            if hmod == 0 {
                eprintln!(
                    "FAIL: LoadLibraryW({}) failed, err={}",
                    dll_path,
                    unsafe { GetLastError() }
                );
                std::process::exit(1);
            }
            println!(
                "OK: LoadLibraryW({}) succeeded (hmod=0x{:X})",
                dll_path, hmod
            );

            // Verify all 17 forwarded exports
            let mut resolved = 0usize;
            for sym in VERSION_EXPORTS {
                let p = unsafe { GetProcAddress(hmod, sym.as_ptr()) };
                if p.is_null() {
                    let name = String::from_utf8_lossy(&sym[..sym.len() - 1]);
                    eprintln!("FAIL: GetProcAddress({}) returned NULL", name);
                    std::process::exit(1);
                }
                resolved += 1;
            }
            println!(
                "OK: All {}/{} version.dll exports resolved cleanly",
                resolved,
                VERSION_EXPORTS.len()
            );

            let proc = unsafe { GetProcAddress(hmod, b"GetFileVersionInfoSizeW\0".as_ptr()) };
            let func: GetFileVersionInfoSizeWFn = unsafe { std::mem::transmute(proc) };
            let target = to_wide_null(r"C:\Windows\System32\kernel32.dll");
            let mut handle: u32 = 0;
            let size = unsafe { func(target.as_ptr(), &mut handle) };
            if size == 0 {
                eprintln!(
                    "FAIL: GetFileVersionInfoSizeW returned 0, err={}",
                    unsafe { GetLastError() }
                );
                std::process::exit(1);
            }
            println!(
                "OK: GetFileVersionInfoSizeW(kernel32.dll) forwarded successfully, size={} bytes",
                size
            );

            std::thread::sleep(Duration::from_millis(300));
            unsafe { FreeLibrary(hmod) };
        }
        "capture" => {
            let pid: u32 = args[2].parse().expect("invalid pid");
            let out_path = PathBuf::from(&args[3]);
            let hwnd = capture::find_main_window_for_pid(pid)
                .unwrap_or_else(|| panic!("No visible window >100x100 found for PID {}", pid));
            println!("Found HWND=0x{:X} for PID {}", hwnd, pid);
            match capture::capture_client_to_png(hwnd, &out_path) {
                Ok(res) => {
                    let bytes = fs::read(&out_path).expect("failed to read saved png");
                    let valid_png = bytes.len() > 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n";
                    if !valid_png {
                        eprintln!("FAIL: output file is not a valid PNG");
                        std::process::exit(1);
                    }
                    println!(
                        "OK: Captured {}x{} via {} (non_black={:.1}%, size={} bytes, valid_png=true) -> {}",
                        res.width,
                        res.height,
                        res.method,
                        res.non_black_ratio * 100.0,
                        bytes.len(),
                        out_path.display()
                    );
                }
                Err(e) => {
                    eprintln!("FAIL: capture_client_to_png error: {}", e);
                    std::process::exit(1);
                }
            }
        }
        "test-replay" => {
            let pid: u32 = args[2].parse().expect("invalid pid");
            let out_path = PathBuf::from(&args[3]);
            let seconds: u64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(5);
            let fps: u32 = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(30);
            let bitrate_kbps: u32 = args.get(6).and_then(|s| s.parse().ok()).unwrap_or(8000);

            let hwnd = capture::find_main_window_for_pid(pid)
                .unwrap_or_else(|| panic!("No visible window >100x100 found for PID {}", pid));
            println!(
                "Starting ReplayRecorder for PID {} (HWND=0x{:X}) for {}s @ {}fps, {}kbps...",
                pid, hwnd, seconds, fps, bitrate_kbps
            );

            let recorder = ReplayRecorder::start(pid, 30, fps, bitrate_kbps, true, None);
            std::thread::sleep(Duration::from_secs(seconds));

            let audio_status = recorder.audio_status();
            println!("Audio status: {}", audio_status);

            let t0 = Instant::now();
            let res = match recorder.save_replay(&out_path) {
                Ok(r) => r,
                Err(e) => {
                    recorder.stop();
                    eprintln!("FAIL: save_replay failed: {}", e);
                    std::process::exit(1);
                }
            };
            let export_ms = t0.elapsed().as_millis();
            recorder.stop();

            // Verify MP4 file integrity
            let data = fs::read(&out_path).unwrap_or_else(|e| {
                eprintln!("FAIL: cannot read output MP4: {}", e);
                std::process::exit(1);
            });
            let has_ftyp = contains_subslice(&data, b"ftyp");
            let has_moov = contains_subslice(&data, b"moov");
            let has_avc1 = contains_subslice(&data, b"avc1");
            let has_mp4a = contains_subslice(&data, b"mp4a");

            println!(
                "Replay exported in {}ms -> {}",
                export_ms,
                res.path.display()
            );
            println!("  Encoder:      {}", res.encoder_name);
            println!("  Resolution:   {}x{} @ {}fps", res.width, res.height, res.fps);
            println!("  Duration:     {:.2}s ({} video frames)", res.duration_secs, res.video_frames);
            println!("  Audio:        {} ({} PCM chunks muxed, mp4a={})", res.has_audio, res.audio_chunks, has_mp4a);
            println!("  File size:    {} bytes ({:.1} KB)", data.len(), data.len() as f64 / 1024.0);
            println!("  MP4 atoms:    ftyp={}, moov={}, avc1={}, mp4a={}", has_ftyp, has_moov, has_avc1, has_mp4a);

            if data.len() <= 50 * 1024 || !has_ftyp || !has_moov || !has_avc1 {
                eprintln!("FAIL: MP4 verification failed!");
                std::process::exit(1);
            }
            println!("OK: Replay MP4 end-to-end verification PASSED!");
        }
        other => {
            eprintln!("Unknown subcommand: {}", other);
            std::process::exit(2);
        }
    }
}
