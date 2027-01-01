use std::mem::ManuallyDrop;
use std::ptr::null_mut;

use windows::core::{Interface, GUID, VARIANT};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};

/// Microsoft built-in Software H.264 Video Encoder MFT CLSID
const CLSID_CMS_H264_ENCODER_MFT: GUID = GUID::from_u128(0x6ca50344_051a_4ded_9779_a43305165e35);

// CodecAPI GUIDs
const CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE: GUID =
    GUID::from_u128(0x1c0608e9_370c_4710_8a58_cb6181c42423);
const CODECAPI_AVENC_COMMON_MEAN_BIT_RATE: GUID =
    GUID::from_u128(0xf7222374_2144_4815_b550_a37f8e12ee52);
const CODECAPI_AVENC_MPV_GOP_SIZE: GUID =
    GUID::from_u128(0x95f31b26_95a4_41aa_9303_246a7fc6eef1);
const CODECAPI_AV_LOW_LATENCY_MODE: GUID =
    GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);

const RATE_CONTROL_CBR: u32 = 0;

#[derive(Clone)]
pub struct EncodedPacket {
    pub data: Vec<u8>,
    pub pts_hns: i64,
    pub duration_hns: i64,
    pub is_keyframe: bool,
}

pub struct H264Encoder {
    mft: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    is_async: bool,
    pending_need_input: usize,
    mft_provides_samples: bool,
    output_buf_size: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub name: String,
    pub is_hardware: bool,
    pub sps_pps: Vec<u8>,
}

#[inline]
fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

/// Fast BGRA (top-down, 4 bytes/pixel) -> NV12 (Y plane + interleaved UV plane, BT.601 studio).
/// `width` and `height` must be even.
pub fn bgra_to_nv12(bgra: &[u8], width: usize, height: usize, nv12_out: &mut [u8]) {
    let y_plane_len = width * height;
    debug_assert!(bgra.len() >= y_plane_len * 4);
    debug_assert!(nv12_out.len() >= y_plane_len + y_plane_len / 2);

    let (y_plane, uv_plane) = nv12_out.split_at_mut(y_plane_len);
    let stride = width * 4;

    // Process 2 rows at a time for 2x2 chroma subsampling
    let mut y = 0usize;
    while y < height {
        let row0 = &bgra[y * stride..(y + 1) * stride];
        let row1 = &bgra[(y + 1) * stride..(y + 2) * stride];
        let (y_row0, y_row1) = y_plane[y * width..(y + 2) * width].split_at_mut(width);
        let uv_row = &mut uv_plane[(y / 2) * width..(y / 2 + 1) * width];

        let mut x = 0usize;
        while x < width {
            let i0 = x * 4;
            let i1 = i0 + 4;

            let b00 = row0[i0] as i32;
            let g00 = row0[i0 + 1] as i32;
            let r00 = row0[i0 + 2] as i32;

            let b01 = row0[i1] as i32;
            let g01 = row0[i1 + 1] as i32;
            let r01 = row0[i1 + 2] as i32;

            let b10 = row1[i0] as i32;
            let g10 = row1[i0 + 1] as i32;
            let r10 = row1[i0 + 2] as i32;

            let b11 = row1[i1] as i32;
            let g11 = row1[i1 + 1] as i32;
            let r11 = row1[i1 + 2] as i32;

            y_row0[x] = (((66 * r00 + 129 * g00 + 25 * b00 + 128) >> 8) + 16).clamp(16, 235) as u8;
            y_row0[x + 1] =
                (((66 * r01 + 129 * g01 + 25 * b01 + 128) >> 8) + 16).clamp(16, 235) as u8;
            y_row1[x] = (((66 * r10 + 129 * g10 + 25 * b10 + 128) >> 8) + 16).clamp(16, 235) as u8;
            y_row1[x + 1] =
                (((66 * r11 + 129 * g11 + 25 * b11 + 128) >> 8) + 16).clamp(16, 235) as u8;

            let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
            let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
            let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;

            let u = (((-38 * r_avg - 74 * g_avg + 112 * b_avg + 128) >> 8) + 128).clamp(16, 240);
            let v = (((112 * r_avg - 94 * g_avg - 18 * b_avg + 128) >> 8) + 128).clamp(16, 240);

            uv_row[x] = u as u8;
            uv_row[x + 1] = v as u8;

            x += 2;
        }
        y += 2;
    }
}

/// Scans an Annex B H.264 bitstream for NAL unit types.
/// Returns `(has_idr, has_sps, extracted_sps_pps)`.
pub fn inspect_h264_annexb(data: &[u8]) -> (bool, bool, Option<Vec<u8>>) {
    let mut has_idr = false;
    let mut has_sps = false;
    let mut sps_pps = Vec::new();

    // Find start codes (00 00 01 or 00 00 00 01)
    let mut starts: Vec<(usize, usize)> = Vec::new(); // (start_code_pos, nal_header_pos)
    let mut i = 0usize;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 4 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    for idx in 0..starts.len() {
        let (sc_pos, nal_pos) = starts[idx];
        if nal_pos >= data.len() {
            continue;
        }
        let end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        let nal_type = data[nal_pos] & 0x1F;
        match nal_type {
            5 => has_idr = true,
            7 => {
                has_sps = true;
                sps_pps.extend_from_slice(&data[sc_pos..end]);
            }
            8 => {
                sps_pps.extend_from_slice(&data[sc_pos..end]);
            }
            _ => {}
        }
    }

    let extracted = if has_sps && !sps_pps.is_empty() {
        Some(sps_pps)
    } else {
        None
    };
    (has_idr, has_sps, extracted)
}

impl H264Encoder {
    /// Creates an H.264 encoder, trying hardware MFTs first unless `force_software` is true,
    /// then falling back to Microsoft's built-in software H.264 MFT.
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        force_software: bool,
    ) -> Result<Self, String> {
        let mut errors = Vec::new();

        if !force_software {
            match Self::try_hardware_mfts(width, height, fps, bitrate_kbps) {
                Ok(enc) => return Ok(enc),
                Err(e) => errors.push(format!("HW MFT: {}", e)),
            }
        }

        match Self::try_software_mft(width, height, fps, bitrate_kbps) {
            Ok(enc) => Ok(enc),
            Err(e) => {
                errors.push(format!("SW MFT: {}", e));
                Err(errors.join(" | "))
            }
        }
    }

    fn try_hardware_mfts(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self, String> {
        unsafe {
            let output_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };
            let mut activates_ptr: *mut Option<IMFActivate> = null_mut();
            let mut count: u32 = 0;

            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE
                    | MFT_ENUM_FLAG_ASYNCMFT
                    | MFT_ENUM_FLAG_SYNCMFT
                    | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(&output_info),
                &mut activates_ptr,
                &mut count,
            )
            .map_err(|e| format!("MFTEnumEx failed: {}", e))?;

            if count == 0 || activates_ptr.is_null() {
                return Err("No hardware H.264 MFT found".to_string());
            }

            let slice = std::slice::from_raw_parts_mut(activates_ptr, count as usize);
            let mut last_err = "All hardware MFTs failed".to_string();
            let mut chosen: Option<Self> = None;

            for slot in slice.iter_mut() {
                if let Some(activate) = slot.take() {
                    let name = Self::get_activate_name(&activate)
                        .unwrap_or_else(|| "Hardware H.264 MFT".to_string());
                    // Skip software MFT if enumerated
                    if name.contains("Microsoft H264 Video Encoder") {
                        continue;
                    }
                    match activate.ActivateObject::<IMFTransform>() {
                        Ok(mft) => {
                            match Self::configure_mft(
                                mft,
                                name.clone(),
                                true,
                                width,
                                height,
                                fps,
                                bitrate_kbps,
                            ) {
                                Ok(enc) => {
                                    chosen = Some(enc);
                                    break;
                                }
                                Err(e) => {
                                    last_err = format!("{}: {}", name, e);
                                }
                            }
                        }
                        Err(e) => {
                            last_err = format!("ActivateObject({}) failed: {}", name, e);
                        }
                    }
                }
            }

            // Release any remaining activates in the slice
            for slot in slice.iter_mut() {
                let _ = slot.take();
            }
            CoTaskMemFree(Some(activates_ptr as *const _));

            chosen.ok_or(last_err)
        }
    }

    fn try_software_mft(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self, String> {
        unsafe {
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_CMS_H264_ENCODER_MFT, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| format!("CoCreateInstance(CMSH264EncoderMFT) failed: {}", e))?;
            Self::configure_mft(
                mft,
                "Microsoft H264 Video Encoder MFT (Software)".to_string(),
                false,
                width,
                height,
                fps,
                bitrate_kbps,
            )
        }
    }

    unsafe fn get_activate_name(activate: &IMFActivate) -> Option<String> {
        let len = activate
            .GetStringLength(&MFT_FRIENDLY_NAME_Attribute)
            .ok()? as usize;
        let mut buf = vec![0u16; len + 1];
        let mut actual = 0u32;
        activate
            .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut actual))
            .ok()?;
        let s = String::from_utf16_lossy(&buf[..actual as usize]);
        Some(s.trim_end_matches('\0').to_string())
    }

    unsafe fn configure_mft(
        mft: IMFTransform,
        name: String,
        is_hardware: bool,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self, String> {
        // Check if async MFT and unlock it
        let mut is_async = false;
        let mut event_gen = None;
        if let Ok(attrs) = mft.GetAttributes() {
            if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                attrs
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                    .map_err(|e| format!("MF_TRANSFORM_ASYNC_UNLOCK failed: {}", e))?;
                is_async = true;
                event_gen = Some(
                    mft.cast::<IMFMediaEventGenerator>()
                        .map_err(|e| format!("QI IMFMediaEventGenerator failed: {}", e))?,
                );
            }
        }

        // Configure ICodecAPI properties (best effort)
        if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
            let _ = codec_api.SetValue(
                &CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE,
                &VARIANT::from(RATE_CONTROL_CBR),
            );
            let _ = codec_api.SetValue(
                &CODECAPI_AVENC_COMMON_MEAN_BIT_RATE,
                &VARIANT::from(bitrate_kbps * 1000),
            );
            // 1-second GOP for clean replay buffer slicing
            let _ = codec_api.SetValue(&CODECAPI_AVENC_MPV_GOP_SIZE, &VARIANT::from(fps));
            let _ = codec_api.SetValue(&CODECAPI_AV_LOW_LATENCY_MODE, &VARIANT::from(true));
        }

        // 1. Set Output Type (H.264) FIRST
        let out_type =
            MFCreateMediaType().map_err(|e| format!("MFCreateMediaType(out) failed: {}", e))?;
        out_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("SetGUID(out major): {}", e))?;
        out_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
            .map_err(|e| format!("SetGUID(out H264): {}", e))?;
        out_type
            .SetUINT32(&MF_MT_AVG_BITRATE, bitrate_kbps * 1000)
            .map_err(|e| format!("SetUINT32(bitrate): {}", e))?;
        out_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| format!("SetUINT32(interlace): {}", e))?;
        out_type
            .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
            .map_err(|e| format!("SetUINT64(out size): {}", e))?;
        out_type
            .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
            .map_err(|e| format!("SetUINT64(out fps): {}", e))?;
        let _ = out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32);
        let _ = out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1));

        mft.SetOutputType(0, &out_type, 0)
            .map_err(|e| format!("SetOutputType(H264) failed: {}", e))?;

        // 2. Set Input Type (NV12) SECOND
        let in_type =
            MFCreateMediaType().map_err(|e| format!("MFCreateMediaType(in) failed: {}", e))?;
        in_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("SetGUID(in major): {}", e))?;
        in_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| format!("SetGUID(in NV12): {}", e))?;
        in_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| format!("SetUINT32(in interlace): {}", e))?;
        in_type
            .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
            .map_err(|e| format!("SetUINT64(in size): {}", e))?;
        in_type
            .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
            .map_err(|e| format!("SetUINT64(in fps): {}", e))?;
        let _ = in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1));

        mft.SetInputType(0, &in_type, 0)
            .map_err(|e| format!("SetInputType(NV12) failed: {}", e))?;

        // Query output stream info to know if we need to allocate output samples
        let stream_info = mft
            .GetOutputStreamInfo(0)
            .map_err(|e| format!("GetOutputStreamInfo failed: {}", e))?;
        let provides_mask = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)
            | (MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32);
        let mft_provides_samples = (stream_info.dwFlags & provides_mask) != 0;
        let output_buf_size = stream_info.cbSize.max(width * height);

        // Start streaming
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .map_err(|e| format!("BEGIN_STREAMING failed: {}", e))?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .map_err(|e| format!("START_OF_STREAM failed: {}", e))?;

        Ok(Self {
            mft,
            event_gen,
            is_async,
            pending_need_input: 0,
            mft_provides_samples,
            output_buf_size,
            width,
            height,
            fps,
            bitrate_kbps,
            name,
            is_hardware,
            sps_pps: Vec::new(),
        })
    }

    /// Encodes a single NV12 frame and returns any immediately produced H.264 packets.
    pub fn encode_nv12(
        &mut self,
        nv12_data: &[u8],
        pts_hns: i64,
        duration_hns: i64,
    ) -> Result<Vec<EncodedPacket>, String> {
        unsafe {
            let sample =
                MFCreateSample().map_err(|e| format!("MFCreateSample failed: {}", e))?;
            let buffer = MFCreateMemoryBuffer(nv12_data.len() as u32)
                .map_err(|e| format!("MFCreateMemoryBuffer failed: {}", e))?;

            let mut dst_ptr: *mut u8 = null_mut();
            buffer
                .Lock(&mut dst_ptr, None, None)
                .map_err(|e| format!("IMFMediaBuffer::Lock failed: {}", e))?;
            std::ptr::copy_nonoverlapping(nv12_data.as_ptr(), dst_ptr, nv12_data.len());
            buffer
                .Unlock()
                .map_err(|e| format!("IMFMediaBuffer::Unlock failed: {}", e))?;
            buffer
                .SetCurrentLength(nv12_data.len() as u32)
                .map_err(|e| format!("SetCurrentLength failed: {}", e))?;

            sample
                .AddBuffer(&buffer)
                .map_err(|e| format!("AddBuffer failed: {}", e))?;
            sample
                .SetSampleTime(pts_hns)
                .map_err(|e| format!("SetSampleTime failed: {}", e))?;
            sample
                .SetSampleDuration(duration_hns)
                .map_err(|e| format!("SetSampleDuration failed: {}", e))?;

            let mut out_packets = Vec::new();

            if self.is_async {
                self.encode_async(&sample, &mut out_packets)?;
            } else {
                self.encode_sync(&sample, &mut out_packets)?;
            }

            Ok(out_packets)
        }
    }

    unsafe fn encode_sync(
        &mut self,
        sample: &IMFSample,
        out_packets: &mut Vec<EncodedPacket>,
    ) -> Result<(), String> {
        if let Err(e) = self.mft.ProcessInput(0, sample, 0) {
            if e.code() == MF_E_NOTACCEPTING {
                self.drain_sync_outputs(out_packets)?;
                self.mft
                    .ProcessInput(0, sample, 0)
                    .map_err(|e2| format!("ProcessInput retry failed: {}", e2))?;
            } else {
                return Err(format!("ProcessInput failed: {}", e));
            }
        }
        self.drain_sync_outputs(out_packets)?;
        Ok(())
    }

    unsafe fn drain_sync_outputs(
        &mut self,
        out_packets: &mut Vec<EncodedPacket>,
    ) -> Result<(), String> {
        loop {
            match self.pull_one_output()? {
                Some(pkt) => out_packets.push(pkt),
                None => break,
            }
        }
        Ok(())
    }

    unsafe fn encode_async(
        &mut self,
        sample: &IMFSample,
        out_packets: &mut Vec<EncodedPacket>,
    ) -> Result<(), String> {
        // Wait until we have a NeedInput token, draining any HaveOutput along the way
        let mut guard_iters = 0usize;
        while self.pending_need_input == 0 {
            guard_iters += 1;
            if guard_iters > 64 {
                return Err("Async MFT event loop exceeded 64 iterations without NeedInput".into());
            }
            let ev = {
                let eg = self
                    .event_gen
                    .as_ref()
                    .ok_or_else(|| "Missing IMFMediaEventGenerator".to_string())?;
                eg.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                    .map_err(|e| format!("GetEvent failed: {}", e))?
            };
            let ev_type = ev
                .GetType()
                .map_err(|e| format!("IMFMediaEvent::GetType failed: {}", e))?;
            if ev_type == METransformNeedInput.0 as u32 {
                self.pending_need_input += 1;
            } else if ev_type == METransformHaveOutput.0 as u32 {
                if let Some(pkt) = self.pull_one_output()? {
                    out_packets.push(pkt);
                }
            } else if ev_type == MEError.0 as u32 {
                let hr = ev.GetStatus().unwrap_or(E_FAIL);
                return Err(format!("Async MFT MEError: {:?}", hr));
            }
        }

        self.pending_need_input -= 1;
        self.mft
            .ProcessInput(0, sample, 0)
            .map_err(|e| format!("Async ProcessInput failed: {}", e))?;

        // Non-blockingly drain any immediately ready events
        for _ in 0..16 {
            let ev_res = {
                let eg = self.event_gen.as_ref().unwrap();
                eg.GetEvent(MF_EVENT_FLAG_NO_WAIT)
            };
            match ev_res {
                Ok(ev) => {
                    let ev_type = ev.GetType().unwrap_or(0);
                    if ev_type == METransformNeedInput.0 as u32 {
                        self.pending_need_input += 1;
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        if let Some(pkt) = self.pull_one_output()? {
                            out_packets.push(pkt);
                        }
                    } else if ev_type == MEError.0 as u32 {
                        let hr = ev.GetStatus().unwrap_or(E_FAIL);
                        return Err(format!("Async MFT MEError: {:?}", hr));
                    }
                }
                Err(_) => break,
            }
        }
        Ok(())
    }

    unsafe fn pull_one_output(&mut self) -> Result<Option<EncodedPacket>, String> {
        let pre_sample = if self.mft_provides_samples {
            None
        } else {
            let s = MFCreateSample().map_err(|e| format!("MFCreateSample(out): {}", e))?;
            let b = MFCreateMemoryBuffer(self.output_buf_size)
                .map_err(|e| format!("MFCreateMemoryBuffer(out): {}", e))?;
            s.AddBuffer(&b)
                .map_err(|e| format!("AddBuffer(out): {}", e))?;
            Some(s)
        };

        let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(pre_sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status: u32 = 0;

        let res = self.mft.ProcessOutput(0, &mut out_buf, &mut status);
        let sample_opt = ManuallyDrop::into_inner(std::ptr::read(&out_buf[0].pSample));
        let _events_opt = ManuallyDrop::into_inner(std::ptr::read(&out_buf[0].pEvents));

        match res {
            Ok(()) => {
                let sample = match sample_opt {
                    Some(s) => s,
                    None => return Ok(None),
                };
                let pts_hns = sample.GetSampleTime().unwrap_or(0);
                let duration_hns = sample
                    .GetSampleDuration()
                    .unwrap_or(10_000_000 / self.fps.max(1) as i64);
                let clean_point = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;

                let contiguous = sample
                    .ConvertToContiguousBuffer()
                    .map_err(|e| format!("ConvertToContiguousBuffer: {}", e))?;
                let mut ptr: *mut u8 = null_mut();
                let mut cur_len: u32 = 0;
                contiguous
                    .Lock(&mut ptr, None, Some(&mut cur_len))
                    .map_err(|e| format!("Lock(out): {}", e))?;
                let data = if !ptr.is_null() && cur_len > 0 {
                    std::slice::from_raw_parts(ptr, cur_len as usize).to_vec()
                } else {
                    Vec::new()
                };
                let _ = contiguous.Unlock();

                if data.is_empty() {
                    return Ok(None);
                }

                let (has_idr, _has_sps, extracted_sps_pps) = inspect_h264_annexb(&data);
                if let Some(sp) = extracted_sps_pps {
                    self.sps_pps = sp;
                }
                let is_keyframe = clean_point || has_idr;

                Ok(Some(EncodedPacket {
                    data,
                    pts_hns,
                    duration_hns,
                    is_keyframe,
                }))
            }
            Err(e) => {
                let code = e.code();
                if code == MF_E_TRANSFORM_NEED_MORE_INPUT {
                    Ok(None)
                } else if code == MF_E_TRANSFORM_STREAM_CHANGE {
                    // Re-confirm output type on stream change
                    if let Ok(new_type) = self.mft.GetOutputAvailableType(0, 0) {
                        let _ = self.mft.SetOutputType(0, &new_type, 0);
                        if let Ok(info) = self.mft.GetOutputStreamInfo(0) {
                            let provides_mask = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)
                                | (MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32);
                            self.mft_provides_samples = (info.dwFlags & provides_mask) != 0;
                            self.output_buf_size = info.cbSize.max(self.width * self.height);
                        }
                    }
                    Ok(None)
                } else {
                    Err(format!("ProcessOutput failed: {}", e))
                }
            }
        }
    }
}

impl Drop for H264Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}
