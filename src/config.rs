use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::win32::{format_local_timestamp, GetModuleFileNameW, HMODULE};

pub const DEFAULT_OUTPUT_DIR: &str = r"E:\NS\Dusklight\screenshots";
pub const INI_FILENAME: &str = "dusklight_screenshot.ini";
pub const LOG_FILENAME: &str = "dusklight_screenshot.log";

static LOG_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone)]
pub struct Config {
    pub output_dir: PathBuf,
    pub sound: bool,
    pub replay_enabled: bool,
    pub replay_seconds: u32,
    pub replay_fps: u32,
    pub replay_bitrate_kbps: u32,
    pub replay_audio: bool,
    pub hold_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            output_dir: PathBuf::from(DEFAULT_OUTPUT_DIR),
            sound: true,
            replay_enabled: true,
            replay_seconds: 30,
            replay_fps: 30,
            replay_bitrate_kbps: 8000,
            replay_audio: true,
            hold_ms: 1000,
        }
    }
}

pub fn get_module_dir(hmodule: HMODULE) -> PathBuf {
    let mut buf = vec![0u16; 1024];
    let len = unsafe { GetModuleFileNameW(hmodule, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len > 0 && len < buf.len() {
        let path_str = String::from_utf16_lossy(&buf[..len]);
        let path = PathBuf::from(path_str);
        if let Some(parent) = path.parent() {
            return parent.to_path_buf();
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn parse_bool(val: &str) -> bool {
    let lower = val.to_ascii_lowercase();
    matches!(lower.as_str(), "true" | "1" | "yes" | "on")
}

pub fn load_config(base_dir: &Path) -> Config {
    let mut cfg = Config::default();
    let ini_path = base_dir.join(INI_FILENAME);
    let content = match fs::read_to_string(&ini_path) {
        Ok(c) => c,
        Err(_) => return cfg,
    };

    for raw_line in content.lines() {
        let line = raw_line.trim_start_matches('\u{feff}').trim();
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with(';')
            || line.starts_with('[')
        {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "output_dir" if !val.is_empty() => {
                    cfg.output_dir = PathBuf::from(val);
                }
                "sound" => {
                    cfg.sound = parse_bool(val);
                }
                "replay_enabled" => {
                    cfg.replay_enabled = parse_bool(val);
                }
                "replay_seconds" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.replay_seconds = n.clamp(5, 120);
                    }
                }
                "replay_fps" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.replay_fps = n.clamp(10, 60);
                    }
                }
                "replay_bitrate_kbps" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.replay_bitrate_kbps = n.clamp(1000, 50000);
                    }
                }
                "replay_audio" => {
                    cfg.replay_audio = parse_bool(val);
                }
                "hold_ms" => {
                    if let Ok(n) = val.parse::<u64>() {
                        cfg.hold_ms = n.clamp(300, 5000);
                    }
                }
                _ => {}
            }
        }
    }
    cfg
}

pub fn log_line(base_dir: &Path, msg: &str) {
    let _guard = LOG_LOCK.lock();
    let (ts, _) = format_local_timestamp();
    let log_path = base_dir.join(LOG_FILENAME);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = writeln!(file, "[{}] {}", ts, msg);
    }
}
