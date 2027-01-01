use std::collections::VecDeque;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_NOSOCKET, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use crate::audio::{AudioChunk, AudioRecorder};
use crate::capture::find_main_window_for_pid;
use crate::config::log_line;
use crate::encoder::{bgra_to_nv12, EncodedPacket, H264Encoder};
use crate::muxer::{write_mp4, MuxResult, ReplaySnapshot};
use crate::win32::*;

struct VideoRing {
    packets: VecDeque<EncodedPacket>,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    encoder_name: String,
    sps_pps: Vec<u8>,
}

impl VideoRing {
    fn new(fps: u32, bitrate_kbps: u32) -> Self {
        Self {
            packets: VecDeque::new(),
            width: 0,
            height: 0,
            fps,
            bitrate_kbps,
            encoder_name: String::new(),
            sps_pps: Vec::new(),
        }
    }

    fn reset(&mut self, width: u32, height: u32, encoder_name: String) {
        self.packets.clear();
        self.width = width;
        self.height = height;
        self.encoder_name = encoder_name;
        self.sps_pps.clear();
    }

    fn push_and_trim(&mut self, pkt: EncodedPacket, sps_pps: &[u8], max_seconds: u32) {
        if !sps_pps.is_empty() && self.sps_pps.is_empty() {
            self.sps_pps = sps_pps.to_vec();
        }
        let newest_pts = pkt.pts_hns;
        self.packets.push_back(pkt);

        // Keep at least `max_seconds` starting from a keyframe.
        // Drop oldest packets only if there is a later keyframe whose age is still >= max_seconds.
        let min_pts = newest_pts - (max_seconds as i64) * 10_000_000;
        let mut drop_until_idx: Option<usize> = None;
        for (i, p) in self.packets.iter().enumerate() {
            if p.is_keyframe && p.pts_hns <= min_pts {
                drop_until_idx = Some(i);
            } else if p.pts_hns > min_pts {
                break;
            }
        }
        if let Some(idx) = drop_until_idx {
            if idx > 0 {
                self.packets.drain(0..idx);
            }
        }
    }
}

struct DibCapture {
    width: i32,
    height: i32,
    screen_dc: HDC,
    mem_dc: HDC,
    hbitmap: HBITMAP,
    old_obj: HGDIOBJ,
    bits_ptr: *const u8,
    use_print_window: Option<bool>,
}

impl DibCapture {
    unsafe fn new(width: i32, height: i32) -> Result<Self, String> {
        let screen_dc = GetDC(0);
        if screen_dc == 0 {
            return Err("GetDC(NULL) failed".to_string());
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc == 0 {
            ReleaseDC(0, screen_dc);
            return Err("CreateCompatibleDC failed".to_string());
        }

        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = width;
        bmi.bmiHeader.biHeight = -height; // top-down
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32; // BGRA
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits_ptr: *mut c_void = null_mut();
        let hbitmap = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, 0, 0);
        if hbitmap == 0 || bits_ptr.is_null() {
            DeleteDC(mem_dc);
            ReleaseDC(0, screen_dc);
            return Err("CreateDIBSection(32bpp) failed".to_string());
        }
        let old_obj = SelectObject(mem_dc, hbitmap);

        Ok(Self {
            width,
            height,
            screen_dc,
            mem_dc,
            hbitmap,
            old_obj,
            bits_ptr: bits_ptr as *const u8,
            use_print_window: None,
        })
    }

    unsafe fn sample_non_black_bgra(&self) -> f32 {
        let w = self.width as usize;
        let h = self.height as usize;
        let step_x = (w / 32).max(1);
        let step_y = (h / 32).max(1);
        let mut total = 0u32;
        let mut non_black = 0u32;
        let mut y = 0usize;
        while y < h {
            let row = self.bits_ptr.add(y * w * 4);
            let mut x = 0usize;
            while x < w {
                let b = *row.add(x * 4);
                let g = *row.add(x * 4 + 1);
                let r = *row.add(x * 4 + 2);
                if r > 2 || g > 2 || b > 2 {
                    non_black += 1;
                }
                total += 1;
                x += step_x;
            }
            y += step_y;
        }
        if total == 0 {
            0.0
        } else {
            non_black as f32 / total as f32
        }
    }

    unsafe fn grab_client_bgra(&mut self, hwnd: HWND) -> Option<&[u8]> {
        let byte_len = (self.width as usize) * (self.height as usize) * 4;
        match self.use_print_window {
            Some(true) => {
                if PrintWindow(hwnd, self.mem_dc, PW_CLIENTONLY | PW_RENDERFULLCONTENT) != 0 {
                    return Some(std::slice::from_raw_parts(self.bits_ptr, byte_len));
                }
                self.use_print_window = Some(false);
            }
            Some(false) => {
                let mut origin = POINT { x: 0, y: 0 };
                if ClientToScreen(hwnd, &mut origin) != 0
                    && BitBlt(
                        self.mem_dc,
                        0,
                        0,
                        self.width,
                        self.height,
                        self.screen_dc,
                        origin.x,
                        origin.y,
                        SRCCOPY,
                    ) != 0
                {
                    return Some(std::slice::from_raw_parts(self.bits_ptr, byte_len));
                }
                return None;
            }
            None => {
                // Auto-detect on first frame: prefer PrintWindow if non-black, else BitBlt(ClientRect)
                let pw_ok =
                    PrintWindow(hwnd, self.mem_dc, PW_CLIENTONLY | PW_RENDERFULLCONTENT) != 0;
                let pw_ratio = if pw_ok {
                    self.sample_non_black_bgra()
                } else {
                    0.0
                };
                if pw_ok && pw_ratio >= 0.005 {
                    self.use_print_window = Some(true);
                    return Some(std::slice::from_raw_parts(self.bits_ptr, byte_len));
                }

                let mut origin = POINT { x: 0, y: 0 };
                if ClientToScreen(hwnd, &mut origin) != 0
                    && BitBlt(
                        self.mem_dc,
                        0,
                        0,
                        self.width,
                        self.height,
                        self.screen_dc,
                        origin.x,
                        origin.y,
                        SRCCOPY,
                    ) != 0
                {
                    let blt_ratio = self.sample_non_black_bgra();
                    if blt_ratio >= 0.005 {
                        self.use_print_window = Some(false);
                    }
                    return Some(std::slice::from_raw_parts(self.bits_ptr, byte_len));
                }
                return None;
            }
        }
        None
    }
}

impl Drop for DibCapture {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.old_obj);
            DeleteObject(self.hbitmap);
            DeleteDC(self.mem_dc);
            ReleaseDC(0, self.screen_dc);
        }
    }
}

pub struct ReplayRecorder {
    video_ring: Arc<Mutex<VideoRing>>,
    audio_ring: Arc<Mutex<VecDeque<AudioChunk>>>,
    stop_flag: Arc<AtomicBool>,
    video_thread: Option<JoinHandle<()>>,
    audio_recorder: Option<AudioRecorder>,
    replay_seconds: u32,
}

impl ReplayRecorder {
    pub fn start(
        target_pid: u32,
        replay_seconds: u32,
        fps: u32,
        bitrate_kbps: u32,
        enable_audio: bool,
        log_dir: Option<PathBuf>,
    ) -> Self {
        let start_instant = Instant::now();
        let video_ring = Arc::new(Mutex::new(VideoRing::new(fps, bitrate_kbps)));
        let audio_ring = Arc::new(Mutex::new(VecDeque::new()));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let audio_recorder = if enable_audio {
            Some(AudioRecorder::start(
                target_pid,
                replay_seconds,
                start_instant,
                Arc::clone(&audio_ring),
                Arc::clone(&stop_flag),
            ))
        } else {
            None
        };

        let vr_cl = Arc::clone(&video_ring);
        let sf_cl = Arc::clone(&stop_flag);
        let video_thread = thread::spawn(move || {
            unsafe {
                let hr_co = CoInitializeEx(None, COINIT_MULTITHREADED);
                let did_co = hr_co.is_ok();
                let did_mf = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_ok();

                if did_mf {
                    run_video_loop(
                        target_pid,
                        replay_seconds,
                        fps,
                        bitrate_kbps,
                        start_instant,
                        vr_cl,
                        sf_cl,
                        log_dir.as_deref(),
                    );
                    let _ = MFShutdown();
                } else if let Some(dir) = log_dir.as_deref() {
                    log_line(dir, "ReplayRecorder: MFStartup failed.");
                }

                if did_co {
                    CoUninitialize();
                }
            }
        });

        Self {
            video_ring,
            audio_ring,
            stop_flag,
            video_thread: Some(video_thread),
            audio_recorder,
            replay_seconds,
        }
    }

    pub fn audio_status(&self) -> String {
        match &self.audio_recorder {
            Some(a) => a
                .status_msg
                .lock()
                .map(|s| s.clone())
                .unwrap_or_else(|_| "unknown".to_string()),
            None => "disabled by config".to_string(),
        }
    }

    /// Snapshots the last `replay_seconds` of H.264 video + aligned PCM audio without blocking capture,
    /// then clears the consumed buffer (Switch-style: subsequent saves within `replay_seconds` will only
    /// contain new footage since the previous save, never duplicating already-saved clips).
    pub fn snapshot(&self) -> Result<ReplaySnapshot, String> {
        let (width, height, fps, bitrate_kbps, encoder_name, sps_pps, video_packets) = {
            let mut guard = self
                .video_ring
                .lock()
                .map_err(|_| "VideoRing mutex poisoned".to_string())?;
            if guard.packets.is_empty() {
                return Err("Replay buffer is empty (no frames encoded yet)".to_string());
            }

            let newest_pts = guard.packets.back().unwrap().pts_hns;
            let target_start = newest_pts - (self.replay_seconds as i64) * 10_000_000;

            // Find best starting keyframe: the latest keyframe <= target_start, or else the first keyframe
            let mut start_idx: Option<usize> = None;
            for (i, p) in guard.packets.iter().enumerate() {
                if p.is_keyframe {
                    if p.pts_hns <= target_start {
                        start_idx = Some(i);
                    } else if start_idx.is_none() {
                        start_idx = Some(i);
                        break;
                    } else {
                        break;
                    }
                }
            }
            let start_idx = start_idx
                .ok_or_else(|| "No keyframe in replay buffer yet".to_string())?;

            let pkts: Vec<EncodedPacket> = guard.packets.drain(start_idx..).collect();
            guard.packets.clear();
            (
                guard.width,
                guard.height,
                guard.fps,
                guard.bitrate_kbps,
                guard.encoder_name.clone(),
                guard.sps_pps.clone(),
                pkts,
            )
        };

        let start_hns = video_packets.first().unwrap().pts_hns;
        let last_video_pts = video_packets.last().unwrap().pts_hns;
        let end_hns = last_video_pts + 5_000_000;

        let audio_chunks = {
            let mut guard = self
                .audio_ring
                .lock()
                .map_err(|_| "AudioRing mutex poisoned".to_string())?;
            let chunks: Vec<AudioChunk> = guard
                .iter()
                .filter(|c| c.pts_hns + c.duration_hns >= start_hns && c.pts_hns <= end_hns)
                .cloned()
                .collect();
            guard.retain(|c| c.pts_hns > last_video_pts);
            chunks
        };

        Ok(ReplaySnapshot {
            width,
            height,
            fps,
            bitrate_kbps,
            encoder_name,
            sps_pps,
            video_packets,
            audio_chunks,
        })
    }

    pub fn save_replay(&self, output_path: &Path) -> Result<MuxResult, String> {
        let snap = self.snapshot()?;
        write_mp4(output_path, snap)
    }

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(j) = self.video_thread.take() {
            let _ = j.join();
        }
        if let Some(a) = self.audio_recorder.take() {
            a.join();
        }
    }
}

impl Drop for ReplayRecorder {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_video_loop(
    target_pid: u32,
    replay_seconds: u32,
    fps: u32,
    bitrate_kbps: u32,
    start_instant: Instant,
    video_ring: Arc<Mutex<VideoRing>>,
    stop_flag: Arc<AtomicBool>,
    log_dir: Option<&Path>,
) {
    let frame_interval = Duration::from_nanos(1_000_000_000 / fps.max(1) as u64);
    let frame_duration_hns = (10_000_000 / fps.max(1)) as i64;

    let mut current_hwnd: HWND = 0;
    let mut dib: Option<DibCapture> = None;
    let mut encoder: Option<H264Encoder> = None;
    let mut nv12_buf: Vec<u8> = Vec::new();
    let mut force_sw = false;
    let mut next_frame_at = Instant::now();

    while !stop_flag.load(Ordering::Acquire) {
        let now = Instant::now();
        if now < next_frame_at {
            let sleep_dur = (next_frame_at - now).min(Duration::from_millis(50));
            thread::sleep(sleep_dur);
            continue;
        }
        next_frame_at = now + frame_interval;

        // Ensure valid target window
        let hwnd_valid = current_hwnd != 0
            && unsafe { IsWindow(current_hwnd) != 0 && IsWindowVisible(current_hwnd) != 0 };
        if !hwnd_valid {
            if let Some(h) = find_main_window_for_pid(target_pid) {
                current_hwnd = h;
                if let Some(d) = dib.as_mut() {
                    d.use_print_window = None;
                }
            } else {
                thread::sleep(Duration::from_millis(200));
                next_frame_at = Instant::now() + frame_interval;
                continue;
            }
        }

        if unsafe { IsIconic(current_hwnd) != 0 } {
            thread::sleep(Duration::from_millis(100));
            next_frame_at = Instant::now() + frame_interval;
            continue;
        }

        let mut rect = RECT::default();
        if unsafe { GetClientRect(current_hwnd, &mut rect) } == 0 {
            current_hwnd = 0;
            continue;
        }
        let w = (rect.right - rect.left) & !1;
        let h = (rect.bottom - rect.top) & !1;
        if w < 64 || h < 64 {
            thread::sleep(Duration::from_millis(100));
            continue;
        }

        // Rebuild DIB + Encoder if resolution changed or not yet initialized
        let need_rebuild = match (&dib, &encoder) {
            (Some(d), Some(e)) => {
                d.width != w || d.height != h || e.width != w as u32 || e.height != h as u32
            }
            _ => true,
        };

        if need_rebuild {
            dib = None;
            encoder = None;

            match unsafe { DibCapture::new(w, h) } {
                Ok(d) => dib = Some(d),
                Err(e) => {
                    if let Some(dir) = log_dir {
                        log_line(dir, &format!("ReplayRecorder DibCapture error: {}", e));
                    }
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
            }

            match H264Encoder::new(w as u32, h as u32, fps, bitrate_kbps, force_sw) {
                Ok(enc) => {
                    let enc_name = enc.name.clone();
                    if let Some(dir) = log_dir {
                        log_line(
                            dir,
                            &format!(
                                "ReplayRecorder active: {}x{} @ {}fps, {}kbps, encoder={} (hw={})",
                                w, h, fps, bitrate_kbps, enc_name, enc.is_hardware
                            ),
                        );
                    }
                    if let Ok(mut vr) = video_ring.lock() {
                        vr.reset(w as u32, h as u32, enc_name);
                    }
                    nv12_buf.resize((w as usize) * (h as usize) * 3 / 2, 0);
                    encoder = Some(enc);
                }
                Err(e) => {
                    if let Some(dir) = log_dir {
                        log_line(dir, &format!("ReplayRecorder H264Encoder init failed: {}", e));
                    }
                    thread::sleep(Duration::from_secs(2));
                    continue;
                }
            }
        }

        let (Some(d), Some(enc)) = (dib.as_mut(), encoder.as_mut()) else {
            continue;
        };

        let pts_hns = (start_instant.elapsed().as_nanos() / 100) as i64;
        let bgra = match unsafe { d.grab_client_bgra(current_hwnd) } {
            Some(b) => b,
            None => continue,
        };

        bgra_to_nv12(bgra, w as usize, h as usize, &mut nv12_buf);

        match enc.encode_nv12(&nv12_buf, pts_hns, frame_duration_hns) {
            Ok(pkts) => {
                if !pkts.is_empty() {
                    if let Ok(mut vr) = video_ring.lock() {
                        for pkt in pkts {
                            vr.push_and_trim(pkt, &enc.sps_pps, replay_seconds);
                        }
                    }
                }
            }
            Err(e) => {
                if let Some(dir) = log_dir {
                    log_line(
                        dir,
                        &format!("ReplayRecorder encode error ({}): {}", enc.name, e),
                    );
                }
                if enc.is_hardware {
                    force_sw = true;
                    if let Some(dir) = log_dir {
                        log_line(
                            dir,
                            "ReplayRecorder: falling back to software H.264 encoder.",
                        );
                    }
                }
                encoder = None;
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}
