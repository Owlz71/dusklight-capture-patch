use std::path::{Path, PathBuf};
use std::ptr::null_mut;

use windows::core::PCWSTR;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use crate::audio::{
    AudioChunk, AUDIO_BITS_PER_SAMPLE, AUDIO_BLOCK_ALIGN, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE,
};
use crate::encoder::{inspect_h264_annexb, EncodedPacket};
use crate::win32::to_wide_null;

pub struct ReplaySnapshot {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub encoder_name: String,
    pub sps_pps: Vec<u8>,
    pub video_packets: Vec<EncodedPacket>,
    pub audio_chunks: Vec<AudioChunk>,
}

#[derive(Debug, Clone)]
pub struct MuxResult {
    pub path: PathBuf,
    pub file_size: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub duration_secs: f64,
    pub video_frames: usize,
    pub audio_chunks: usize,
    pub has_audio: bool,
    pub encoder_name: String,
}

#[inline]
fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

pub fn write_mp4(output_path: &Path, snapshot: ReplaySnapshot) -> Result<MuxResult, String> {
    if snapshot.video_packets.is_empty() {
        return Err("No video packets in replay snapshot".to_string());
    }

    unsafe {
        let hr_co = CoInitializeEx(None, COINIT_MULTITHREADED);
        let did_co = hr_co.is_ok();
        let did_mf = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_ok();

        let res = write_mp4_inner(output_path, snapshot);

        if did_mf {
            let _ = MFShutdown();
        }
        if did_co {
            CoUninitialize();
        }
        res
    }
}

unsafe fn write_mp4_inner(
    output_path: &Path,
    mut snapshot: ReplaySnapshot,
) -> Result<MuxResult, String> {
    let mut attrs: Option<IMFAttributes> = None;
    MFCreateAttributes(&mut attrs, 2).map_err(|e| format!("MFCreateAttributes: {}", e))?;
    let attrs = attrs.ok_or_else(|| "MFCreateAttributes returned None".to_string())?;
    let _ = attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);
    let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);

    let wide_path = to_wide_null(&output_path.to_string_lossy());
    let sink_writer = MFCreateSinkWriterFromURL(PCWSTR(wide_path.as_ptr()), None, Some(&attrs))
        .map_err(|e| format!("MFCreateSinkWriterFromURL failed: {}", e))?;

    // --- Video Stream (H.264 direct pass-through) ---
    let video_type = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType(v): {}", e))?;
    video_type
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
        .map_err(|e| format!("SetGUID(v major): {}", e))?;
    video_type
        .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
        .map_err(|e| format!("SetGUID(v H264): {}", e))?;
    video_type
        .SetUINT32(&MF_MT_AVG_BITRATE, snapshot.bitrate_kbps * 1000)
        .map_err(|e| format!("SetUINT32(v bitrate): {}", e))?;
    video_type
        .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
        .map_err(|e| format!("SetUINT32(v interlace): {}", e))?;
    video_type
        .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(snapshot.width, snapshot.height))
        .map_err(|e| format!("SetUINT64(v size): {}", e))?;
    video_type
        .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(snapshot.fps, 1))
        .map_err(|e| format!("SetUINT64(v fps): {}", e))?;
    let _ = video_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1));
    let _ = video_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32);
    if !snapshot.sps_pps.is_empty() {
        let _ = video_type.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &snapshot.sps_pps);
    }

    let video_stream_idx = sink_writer
        .AddStream(&video_type)
        .map_err(|e| format!("AddStream(video) failed: {}", e))?;
    sink_writer
        .SetInputMediaType(video_stream_idx, &video_type, None)
        .map_err(|e| format!("SetInputMediaType(video) failed: {}", e))?;

    // --- Audio Stream (PCM -> AAC via SinkWriter) ---
    let mut audio_stream_idx: Option<u32> = None;
    if !snapshot.audio_chunks.is_empty() {
        if let Ok(idx) = add_audio_stream(&sink_writer) {
            audio_stream_idx = Some(idx);
        }
    }

    sink_writer
        .BeginWriting()
        .map_err(|e| format!("BeginWriting failed: {}", e))?;

    // Ensure first video packet has SPS/PPS if we cached it
    if !snapshot.sps_pps.is_empty() {
        let (_idr, has_sps, _) = inspect_h264_annexb(&snapshot.video_packets[0].data);
        if !has_sps {
            let mut prefixed = Vec::with_capacity(
                snapshot.sps_pps.len() + snapshot.video_packets[0].data.len(),
            );
            prefixed.extend_from_slice(&snapshot.sps_pps);
            prefixed.extend_from_slice(&snapshot.video_packets[0].data);
            snapshot.video_packets[0].data = prefixed;
        }
    }

    let base_pts = snapshot.video_packets[0].pts_hns;
    let default_frame_dur = 10_000_000 / snapshot.fps.max(1) as i64;
    let mut last_v_pts: i64 = -1;
    let mut written_video = 0usize;

    for pkt in &snapshot.video_packets {
        let mut pts = (pkt.pts_hns - base_pts).max(0);
        if pts <= last_v_pts {
            pts = last_v_pts + 1;
        }
        last_v_pts = pts;
        let dur = if pkt.duration_hns > 0 {
            pkt.duration_hns
        } else {
            default_frame_dur
        };

        let sample = create_sample_from_bytes(&pkt.data, pts, dur, pkt.is_keyframe)?;
        sink_writer
            .WriteSample(video_stream_idx, &sample)
            .map_err(|e| format!("WriteSample(video) failed: {}", e))?;
        written_video += 1;
    }

    let mut written_audio = 0usize;
    if let Some(a_idx) = audio_stream_idx {
        let mut last_a_end: i64 = 0;
        for chunk in &snapshot.audio_chunks {
            if chunk.data.is_empty() {
                continue;
            }
            let mut pts = (chunk.pts_hns - base_pts).max(0);
            if pts < last_a_end {
                pts = last_a_end;
            }
            let dur = if chunk.duration_hns > 0 {
                chunk.duration_hns
            } else {
                let frames = chunk.data.len() as i64 / AUDIO_BLOCK_ALIGN as i64;
                (frames * 10_000_000) / AUDIO_SAMPLE_RATE as i64
            };
            last_a_end = pts + dur;

            let sample = create_sample_from_bytes(&chunk.data, pts, dur, false)?;
            if sink_writer.WriteSample(a_idx, &sample).is_ok() {
                written_audio += 1;
            }
        }
    }

    sink_writer
        .Finalize()
        .map_err(|e| format!("IMFSinkWriter::Finalize failed: {}", e))?;

    let file_size = std::fs::metadata(output_path)
        .map(|m| m.len())
        .unwrap_or(0);
    let last_pts = snapshot
        .video_packets
        .last()
        .map(|p| p.pts_hns + p.duration_hns.max(default_frame_dur))
        .unwrap_or(base_pts);
    let duration_secs = ((last_pts - base_pts).max(0) as f64) / 10_000_000.0;

    Ok(MuxResult {
        path: output_path.to_path_buf(),
        file_size,
        width: snapshot.width,
        height: snapshot.height,
        fps: snapshot.fps,
        duration_secs,
        video_frames: written_video,
        audio_chunks: written_audio,
        has_audio: audio_stream_idx.is_some() && written_audio > 0,
        encoder_name: snapshot.encoder_name,
    })
}

unsafe fn add_audio_stream(sink_writer: &IMFSinkWriter) -> Result<u32, String> {
    let out_type = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType(a out): {}", e))?;
    out_type
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
        .map_err(|e| format!("SetGUID(a major): {}", e))?;
    out_type
        .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
        .map_err(|e| format!("SetGUID(a AAC): {}", e))?;
    out_type
        .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, AUDIO_BITS_PER_SAMPLE as u32)
        .map_err(|e| format!("SetUINT32(a bits): {}", e))?;
    out_type
        .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)
        .map_err(|e| format!("SetUINT32(a rate): {}", e))?;
    out_type
        .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS as u32)
        .map_err(|e| format!("SetUINT32(a ch): {}", e))?;
    out_type
        .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000) // 192 kbps
        .map_err(|e| format!("SetUINT32(a bps): {}", e))?;
    let _ = out_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0);

    let stream_idx = sink_writer
        .AddStream(&out_type)
        .map_err(|e| format!("AddStream(audio): {}", e))?;

    let in_type = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType(a in): {}", e))?;
    in_type
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
        .map_err(|e| format!("SetGUID(a in major): {}", e))?;
    in_type
        .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
        .map_err(|e| format!("SetGUID(a in PCM): {}", e))?;
    in_type
        .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, AUDIO_BITS_PER_SAMPLE as u32)
        .map_err(|e| format!("SetUINT32(a in bits): {}", e))?;
    in_type
        .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)
        .map_err(|e| format!("SetUINT32(a in rate): {}", e))?;
    in_type
        .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS as u32)
        .map_err(|e| format!("SetUINT32(a in ch): {}", e))?;
    in_type
        .SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, AUDIO_BLOCK_ALIGN as u32)
        .map_err(|e| format!("SetUINT32(a in align): {}", e))?;
    in_type
        .SetUINT32(
            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
            AUDIO_SAMPLE_RATE * AUDIO_BLOCK_ALIGN as u32,
        )
        .map_err(|e| format!("SetUINT32(a in bps): {}", e))?;

    sink_writer
        .SetInputMediaType(stream_idx, &in_type, None)
        .map_err(|e| format!("SetInputMediaType(audio): {}", e))?;

    Ok(stream_idx)
}

unsafe fn create_sample_from_bytes(
    bytes: &[u8],
    pts_hns: i64,
    duration_hns: i64,
    is_keyframe: bool,
) -> Result<IMFSample, String> {
    let sample = MFCreateSample().map_err(|e| format!("MFCreateSample: {}", e))?;
    let buffer = MFCreateMemoryBuffer(bytes.len() as u32)
        .map_err(|e| format!("MFCreateMemoryBuffer: {}", e))?;

    let mut dst: *mut u8 = null_mut();
    buffer
        .Lock(&mut dst, None, None)
        .map_err(|e| format!("Lock: {}", e))?;
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
    buffer.Unlock().map_err(|e| format!("Unlock: {}", e))?;
    buffer
        .SetCurrentLength(bytes.len() as u32)
        .map_err(|e| format!("SetCurrentLength: {}", e))?;

    sample
        .AddBuffer(&buffer)
        .map_err(|e| format!("AddBuffer: {}", e))?;
    sample
        .SetSampleTime(pts_hns)
        .map_err(|e| format!("SetSampleTime: {}", e))?;
    sample
        .SetSampleDuration(duration_hns)
        .map_err(|e| format!("SetSampleDuration: {}", e))?;
    if is_keyframe {
        let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
    }
    Ok(sample)
}
