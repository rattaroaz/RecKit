//! PCM conversion, resampling, channel mixing, and pause-aware WAV helpers.
//!
//! RecKit records microphone and system loopback into a common 48 kHz stereo
//! s16le format so pause/resume gating and later mux stay sample-aligned.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

pub const RECORDER_SAMPLE_RATE: u32 = 48_000;
pub const RECORDER_CHANNELS: u16 = 2;
pub const RECORDER_BITS: u16 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleKind {
    I16,
    I32,
    F32,
}

#[derive(Clone, Copy, Debug)]
pub struct PcmFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub kind: SampleKind,
}

pub fn write_wav_header<W: Write>(
    w: &mut W,
    audio_format: u16,
    channels: u16,
    sample_rate: u32,
    bits_per_sample: u16,
    data_bytes: u32,
) -> std::io::Result<()> {
    let block_align = channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * (block_align as u32);
    let riff_size = 36u32.saturating_add(data_bytes);

    w.write_all(b"RIFF")?;
    w.write_all(&riff_size.to_le_bytes())?;
    w.write_all(b"WAVE")?;
    w.write_all(b"fmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&audio_format.to_le_bytes())?;
    w.write_all(&channels.to_le_bytes())?;
    w.write_all(&sample_rate.to_le_bytes())?;
    w.write_all(&byte_rate.to_le_bytes())?;
    w.write_all(&block_align.to_le_bytes())?;
    w.write_all(&bits_per_sample.to_le_bytes())?;
    w.write_all(b"data")?;
    w.write_all(&data_bytes.to_le_bytes())?;
    Ok(())
}

pub fn write_recorder_wav_header<W: Write>(w: &mut W, data_bytes: u32) -> std::io::Result<()> {
    write_wav_header(
        w,
        1,
        RECORDER_CHANNELS,
        RECORDER_SAMPLE_RATE,
        RECORDER_BITS,
        data_bytes,
    )
}

/// Decode interleaved PCM bytes into f32 samples in `-1.0..=1.0`.
pub fn decode_to_f32(bytes: &[u8], format: PcmFormat) -> Vec<f32> {
    match format.kind {
        SampleKind::I16 => bytes
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0)
            .collect(),
        SampleKind::I32 => bytes
            .chunks_exact(4)
            .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f32 / 2147483648.0)
            .collect(),
        SampleKind::F32 => bytes
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect(),
    }
}

pub fn encode_s16le(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let clipped = s.clamp(-1.0, 1.0);
        let v = (clipped * 32767.0).round() as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Convert interleaved f32 frames to stereo. Mono is duplicated; extra channels
/// beyond stereo are mixed down with equal weight into L/R pairs.
pub fn to_stereo(samples: &[f32], channels: u16) -> Vec<f32> {
    let ch = channels.max(1) as usize;
    if ch == 2 {
        return samples.to_vec();
    }
    let frames = samples.len() / ch;
    let mut out = Vec::with_capacity(frames * 2);
    for f in 0..frames {
        let base = f * ch;
        if ch == 1 {
            let s = samples[base];
            out.push(s);
            out.push(s);
        } else {
            let mut l = 0.0;
            let mut r = 0.0;
            let mut lc = 0.0;
            let mut rc = 0.0;
            for c in 0..ch {
                if c % 2 == 0 {
                    l += samples[base + c];
                    lc += 1.0;
                } else {
                    r += samples[base + c];
                    rc += 1.0;
                }
            }
            out.push(if lc > 0.0 { l / lc } else { 0.0 });
            out.push(if rc > 0.0 { r / rc } else { l / lc.max(1.0) });
        }
    }
    out
}

/// Linear resample of interleaved stereo f32 from `src_rate` to `dst_rate`.
pub fn resample_stereo(samples: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if src_rate == 0 || dst_rate == 0 || samples.len() < 2 {
        return Vec::new();
    }
    if src_rate == dst_rate {
        return samples.to_vec();
    }
    let src_frames = samples.len() / 2;
    if src_frames == 0 {
        return Vec::new();
    }
    let dst_frames = ((src_frames as u64) * (dst_rate as u64) / (src_rate as u64)).max(1) as usize;
    let mut out = Vec::with_capacity(dst_frames * 2);
    let ratio = src_rate as f64 / dst_rate as f64;
    for i in 0..dst_frames {
        let src_pos = i as f64 * ratio;
        let i0 = src_pos.floor() as usize;
        let i1 = (i0 + 1).min(src_frames - 1);
        let frac = (src_pos - i0 as f64) as f32;
        let l = samples[i0 * 2] * (1.0 - frac) + samples[i1 * 2] * frac;
        let r = samples[i0 * 2 + 1] * (1.0 - frac) + samples[i1 * 2 + 1] * frac;
        out.push(l);
        out.push(r);
    }
    out
}

/// Convert a captured packet in `format` to 48 kHz stereo f32.
pub fn packet_to_recorder_f32(bytes: &[u8], format: PcmFormat) -> Vec<f32> {
    let decoded = decode_to_f32(bytes, format);
    let stereo = to_stereo(&decoded, format.channels);
    resample_stereo(&stereo, format.sample_rate.max(1), RECORDER_SAMPLE_RATE)
}

/// Mix two stereo f32 buffers of equal length with hard clipping protection.
#[cfg(test)]
pub fn mix_stereo_clipped(a: &[f32], b: &[f32]) -> Vec<f32> {
    let n = a.len().min(b.len());
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push((a[i] + b[i]).clamp(-1.0, 1.0));
    }
    out
}

/// Mix two s16le stereo WAV payloads (after the 44-byte header) with clipping.
#[cfg(test)]
pub fn mix_s16le_clipped(a: &[u8], b: &[u8]) -> Vec<u8> {
    let n = (a.len().min(b.len()) / 2) * 2;
    let mut out = Vec::with_capacity(n);
    for i in (0..n).step_by(2) {
        let sa = i16::from_le_bytes([a[i], a[i + 1]]) as i32;
        let sb = i16::from_le_bytes([b[i], b[i + 1]]) as i32;
        let mixed = (sa + sb).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        out.extend_from_slice(&mixed.to_le_bytes());
    }
    out
}

pub struct WavSink {
    writer: BufWriter<File>,
    data_bytes: u64,
    path: std::path::PathBuf,
}

impl WavSink {
    pub fn create(path: &Path) -> std::io::Result<Self> {
        let file = File::create(path)?;
        let mut writer = BufWriter::new(file);
        write_recorder_wav_header(&mut writer, 0)?;
        Ok(Self {
            writer,
            data_bytes: 0,
            path: path.to_path_buf(),
        })
    }

    pub fn write_s16le(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.writer.write_all(bytes)?;
        self.data_bytes += bytes.len() as u64;
        Ok(())
    }

    pub fn write_f32_stereo(&mut self, samples: &[f32]) -> std::io::Result<()> {
        let bytes = encode_s16le(samples);
        self.write_s16le(&bytes)
    }

    pub fn finish(mut self) -> std::io::Result<std::path::PathBuf> {
        self.writer.flush()?;
        let mut file = self.writer.into_inner()?;
        let data_u32 = self.data_bytes.min(u32::MAX as u64) as u32;
        file.seek(SeekFrom::Start(0))?;
        write_recorder_wav_header(&mut file, data_u32)?;
        file.flush()?;
        Ok(self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_is_44_bytes_with_riff_and_data() {
        let mut buf = Vec::new();
        write_wav_header(&mut buf, 3, 2, 48000, 32, 1024).unwrap();
        assert_eq!(buf.len(), 44);
        assert_eq!(&buf[0..4], b"RIFF");
        assert_eq!(&buf[8..12], b"WAVE");
        assert_eq!(&buf[36..40], b"data");
        assert_eq!(u32::from_le_bytes(buf[40..44].try_into().unwrap()), 1024);
    }

    #[test]
    fn mono_s16_converts_to_stereo_and_resamples_to_48k() {
        // 16 kHz mono: 160 frames = 10 ms
        let mut bytes = Vec::new();
        for i in 0..160 {
            let v = if i < 80 { 1000i16 } else { -1000i16 };
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        let format = PcmFormat {
            sample_rate: 16_000,
            channels: 1,
            kind: SampleKind::I16,
        };
        let out = packet_to_recorder_f32(&bytes, format);
        // 10 ms at 48 kHz stereo = 480 frames * 2
        assert_eq!(out.len(), 480 * 2);
        assert!(out[0] > 0.0);
        assert!((out[0] - out[1]).abs() < 1e-6, "mono must duplicate to L/R");
    }

    #[test]
    fn stereo_float_passthrough_at_48k() {
        let samples = [0.5f32, -0.25, 0.1, 0.2];
        let mut bytes = Vec::new();
        for s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        let format = PcmFormat {
            sample_rate: 48_000,
            channels: 2,
            kind: SampleKind::F32,
        };
        let out = packet_to_recorder_f32(&bytes, format);
        assert_eq!(out.len(), 4);
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((out[1] + 0.25).abs() < 1e-6);
    }

    #[test]
    fn mix_clips_instead_of_wrapping() {
        let a = encode_s16le(&[0.9, 0.9]);
        let b = encode_s16le(&[0.9, -0.9]);
        let mixed = mix_s16le_clipped(&a, &b);
        let l = i16::from_le_bytes([mixed[0], mixed[1]]);
        let r = i16::from_le_bytes([mixed[2], mixed[3]]);
        assert_eq!(l, i16::MAX);
        assert!(r.abs() < 100, "0.9 + -0.9 should stay near 0, got {r}");

        let clipped = mix_stereo_clipped(&[0.8, -0.8], &[0.8, -0.8]);
        assert_eq!(clipped, vec![1.0, -1.0]);
    }

    #[test]
    fn resample_doubles_frame_count_from_24k_to_48k() {
        let src = vec![0.0f32, 0.0, 1.0, -1.0, 0.0, 0.0];
        let out = resample_stereo(&src, 24_000, 48_000);
        assert_eq!(out.len(), 12);
    }
}
