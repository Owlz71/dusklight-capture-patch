use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{implement, IUnknown, Interface, Result as WinResult, HRESULT, PROPVARIANT};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, BLOB, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

const VT_BLOB_U16: u16 = 65;

#[repr(C)]
struct PropVariantBlob {
    vt: u16,
    w_reserved1: u16,
    w_reserved2: u16,
    w_reserved3: u16,
    blob: BLOB,
}

const _: () = assert!(std::mem::size_of::<PropVariantBlob>() == std::mem::size_of::<PROPVARIANT>());

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;
pub const AUDIO_BITS_PER_SAMPLE: u16 = 16;
pub const AUDIO_BLOCK_ALIGN: u16 = AUDIO_CHANNELS * (AUDIO_BITS_PER_SAMPLE / 8); // 4 bytes

#[derive(Clone)]
pub struct AudioChunk {
    pub data: Vec<u8>,
    pub pts_hns: i64,
    pub duration_hns: i64,
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct ActivationHandler {
    event: HANDLE,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        _activateoperation: Option<&IActivateAudioInterfaceAsyncOperation>,
    ) -> WinResult<()> {
        unsafe {
            let _ = SetEvent(self.event);
        }
        Ok(())
    }
}

pub struct AudioRecorder {
    join: Option<JoinHandle<()>>,
    pub active: Arc<AtomicBool>,
    pub status_msg: Arc<Mutex<String>>,
}

impl AudioRecorder {
    pub fn start(
        target_pid: u32,
        replay_seconds: u32,
        start_instant: Instant,
        buffer: Arc<Mutex<VecDeque<AudioChunk>>>,
        stop_flag: Arc<AtomicBool>,
    ) -> Self {
        let active = Arc::new(AtomicBool::new(false));
        let status_msg = Arc::new(Mutex::new("initializing".to_string()));
        let active_cl = Arc::clone(&active);
        let status_cl = Arc::clone(&status_msg);

        let join = thread::spawn(move || {
            unsafe {
                let hr_co = CoInitializeEx(None, COINIT_MULTITHREADED);
                let did_co = hr_co.is_ok();

                let res = run_process_loopback(
                    target_pid,
                    replay_seconds,
                    start_instant,
                    buffer,
                    stop_flag,
                    &active_cl,
                    &status_cl,
                );
                if let Err(e) = res {
                    if let Ok(mut s) = status_cl.lock() {
                        *s = format!("disabled ({})", e);
                    }
                }
                active_cl.store(false, Ordering::Release);

                if did_co {
                    CoUninitialize();
                }
            }
        });

        Self {
            join: Some(join),
            active,
            status_msg,
        }
    }

    pub fn join(mut self) {
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

unsafe fn activate_process_loopback_client(target_pid: u32) -> Result<IAudioClient, String> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: target_pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };

    // Stack-allocated PROPVARIANT(VT_BLOB) matching Win32 ABI; never calls PropVariantClear on stack memory
    let prop = PropVariantBlob {
        vt: VT_BLOB_U16,
        w_reserved1: 0,
        w_reserved2: 0,
        w_reserved3: 0,
        blob: BLOB {
            cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: &mut params as *mut _ as *mut u8,
        },
    };

    let event = CreateEventW(None, true, false, None)
        .map_err(|e| format!("CreateEventW failed: {}", e))?;

    let handler: IActivateAudioInterfaceCompletionHandler = ActivationHandler { event }.into();
    let op_res = ActivateAudioInterfaceAsync(
        VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        &IAudioClient::IID,
        Some(&prop as *const PropVariantBlob as *const PROPVARIANT),
        &handler,
    );

    let op = match op_res {
        Ok(o) => o,
        Err(e) => {
            let _ = CloseHandle(event);
            return Err(format!("ActivateAudioInterfaceAsync failed: {}", e));
        }
    };

    let wait = WaitForSingleObject(event, 5000);
    let _ = CloseHandle(event);
    if wait != WAIT_OBJECT_0 {
        return Err("ActivateAudioInterfaceAsync timed out".to_string());
    }

    let mut activate_hr = HRESULT(0);
    let mut activated_iface: Option<IUnknown> = None;
    op.GetActivateResult(&mut activate_hr, &mut activated_iface)
        .map_err(|e| format!("GetActivateResult failed: {}", e))?;
    if activate_hr.is_err() {
        return Err(format!(
            "Process loopback activation HR=0x{:08X}",
            activate_hr.0 as u32
        ));
    }

    let unk = activated_iface.ok_or_else(|| "Activated interface is null".to_string())?;
    unk.cast::<IAudioClient>()
        .map_err(|e| format!("QI IAudioClient failed: {}", e))
}

unsafe fn run_process_loopback(
    target_pid: u32,
    replay_seconds: u32,
    start_instant: Instant,
    buffer: Arc<Mutex<VecDeque<AudioChunk>>>,
    stop_flag: Arc<AtomicBool>,
    active_flag: &AtomicBool,
    status_msg: &Mutex<String>,
) -> Result<(), String> {
    let audio_client = activate_process_loopback_client(target_pid)?;

    let wfex = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: AUDIO_CHANNELS,
        nSamplesPerSec: AUDIO_SAMPLE_RATE,
        nAvgBytesPerSec: AUDIO_SAMPLE_RATE * AUDIO_BLOCK_ALIGN as u32,
        nBlockAlign: AUDIO_BLOCK_ALIGN,
        wBitsPerSample: AUDIO_BITS_PER_SAMPLE,
        cbSize: 0,
    };

    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

    // 200ms buffer in 100ns units
    let hns_buffer_duration: i64 = 2_000_000;
    audio_client
        .Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            hns_buffer_duration,
            0,
            &wfex,
            None,
        )
        .map_err(|e| format!("IAudioClient::Initialize failed: {}", e))?;

    let capture_client: IAudioCaptureClient = audio_client
        .GetService()
        .map_err(|e| format!("GetService(IAudioCaptureClient) failed: {}", e))?;

    audio_client
        .Start()
        .map_err(|e| format!("IAudioClient::Start failed: {}", e))?;

    active_flag.store(true, Ordering::Release);
    if let Ok(mut s) = status_msg.lock() {
        *s = format!(
            "WASAPI Process Loopback (PID={}, {}Hz {}ch {}bit)",
            target_pid, AUDIO_SAMPLE_RATE, AUDIO_CHANNELS, AUDIO_BITS_PER_SAMPLE
        );
    }

    let max_keep_hns = (replay_seconds as i64 + 3) * 10_000_000;

    while !stop_flag.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(10));

        loop {
            let next_len = match capture_client.GetNextPacketSize() {
                Ok(n) => n,
                Err(_) => break,
            };
            if next_len == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut pkt_flags: u32 = 0;
            if capture_client
                .GetBuffer(&mut data_ptr, &mut num_frames, &mut pkt_flags, None, None)
                .is_err()
            {
                break;
            }

            let now_hns = (start_instant.elapsed().as_nanos() / 100) as i64;
            let duration_hns =
                (num_frames as i64 * 10_000_000) / AUDIO_SAMPLE_RATE as i64;
            let pts_hns = (now_hns - duration_hns).max(0);
            let byte_len = num_frames as usize * AUDIO_BLOCK_ALIGN as usize;

            let data = if (pkt_flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0
                || data_ptr.is_null()
            {
                vec![0u8; byte_len]
            } else {
                std::slice::from_raw_parts(data_ptr, byte_len).to_vec()
            };

            let _ = capture_client.ReleaseBuffer(num_frames);

            if !data.is_empty() {
                if let Ok(mut guard) = buffer.lock() {
                    guard.push_back(AudioChunk {
                        data,
                        pts_hns,
                        duration_hns,
                    });
                    let cutoff = now_hns - max_keep_hns;
                    while let Some(front) = guard.front() {
                        if front.pts_hns < cutoff {
                            guard.pop_front();
                        } else {
                            break;
                        }
                    }
                }
            }
        }
    }

    let _ = audio_client.Stop();
    Ok(())
}
