//! Live FFmpeg encode pipeline, encoder selection, and GIF export helpers.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as ProcessCommand, Stdio};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::ffmpeg::find_ffmpeg;
use crate::settings::{AudioCodec, Container, Settings, VideoCodec};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NvencSupport {
    pub h264: bool,
    pub hevc: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncoderChoice {
    pub video_encoder: String,
    pub hardware: bool,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncoderCapabilities {
    pub available: Vec<String>,
    pub nvenc: NvencSupport,
}

/// NVENC smoke-test frame. 64x64 and 128x128 fail on RTX 3090 with
/// "Frame Dimension less than the minimum supported value"; 320x240 succeeds
/// for both h264_nvenc and hevc_nvenc.
pub const NVENC_PROBE_WIDTH: u32 = 320;
pub const NVENC_PROBE_HEIGHT: u32 = 240;
/// Safe recording minimum covering both h264_nvenc and hevc_nvenc.
pub const NVENC_MIN_WIDTH: u32 = 256;
pub const NVENC_MIN_HEIGHT: u32 = 144;

#[cfg(test)]
static PROBE_RUNS: AtomicUsize = AtomicUsize::new(0);

pub fn nvenc_supports_dimensions(width: u32, height: u32) -> bool {
    width >= NVENC_MIN_WIDTH && height >= NVENC_MIN_HEIGHT
}

pub fn nvenc_probe_source() -> String {
    format!("color=c=black:s={}x{}:d=0.04", NVENC_PROBE_WIDTH, NVENC_PROBE_HEIGHT)
}

pub fn hide_console(cmd: &mut ProcessCommand) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let _ = cmd;
}

pub fn probe_encoder_names(ffmpeg: &Path) -> Vec<String> {
    let mut cmd = ProcessCommand::new(ffmpeg);
    cmd.args(["-hide_banner", "-encoders"]);
    hide_console(&mut cmd);
    let Ok(out) = cmd.output() else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let wanted = [
        "libx264",
        "libx265",
        "h264_nvenc",
        "hevc_nvenc",
        "libvpx",
        "libvpx-vp9",
        "mpeg4",
        "aac",
        "libmp3lame",
        "libopus",
        "gif",
    ];
    wanted
        .iter()
        .filter(|e| encoder_listed(&text, e))
        .map(|s| (*s).to_string())
        .collect()
}

fn encoder_listed(encoders_stdout: &str, name: &str) -> bool {
    encoders_stdout.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.split_whitespace().nth(1) == Some(name)
    })
}

pub fn nvidia_gpu_present() -> bool {
    let mut cmd = ProcessCommand::new("nvidia-smi");
    cmd.args(["-L"]);
    hide_console(&mut cmd);
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    matches!(cmd.status(), Ok(status) if status.success())
}

fn capability_cache() -> &'static Mutex<HashMap<PathBuf, EncoderCapabilities>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, EncoderCapabilities>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn encoder_capabilities(ffmpeg: &Path) -> EncoderCapabilities {
    let key = ffmpeg.to_path_buf();
    let mut cache = capability_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(hit) = cache.get(&key) {
        return hit.clone();
    }
    #[cfg(test)]
    PROBE_RUNS.fetch_add(1, Ordering::SeqCst);
    let available = probe_encoder_names(ffmpeg);
    let nvenc = probe_nvenc_uncached(ffmpeg, &available);
    let caps = EncoderCapabilities { available, nvenc };
    cache.insert(key, caps.clone());
    caps
}

fn probe_nvenc_uncached(ffmpeg: &Path, available: &[String]) -> NvencSupport {
    if !nvidia_gpu_present() {
        return NvencSupport::default();
    }
    NvencSupport {
        h264: available.iter().any(|e| e == "h264_nvenc") && nvenc_smoke_test(ffmpeg, "h264_nvenc"),
        hevc: available.iter().any(|e| e == "hevc_nvenc") && nvenc_smoke_test(ffmpeg, "hevc_nvenc"),
    }
}

pub fn probe_nvenc(ffmpeg: &Path, available: &[String]) -> NvencSupport {
    let caps = encoder_capabilities(ffmpeg);
    if caps.available == available {
        caps.nvenc
    } else {
        probe_nvenc_uncached(ffmpeg, available)
    }
}

fn nvenc_smoke_test(ffmpeg: &Path, encoder: &str) -> bool {
    let source = nvenc_probe_source();
    let mut cmd = ProcessCommand::new(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        &source,
        "-frames:v",
        "1",
        "-c:v",
        encoder,
        "-f",
        "null",
        "-",
    ]);
    hide_console(&mut cmd);
    matches!(cmd.status(), Ok(status) if status.success())
}

#[cfg(test)]
pub fn nvenc_probe_runs() -> usize {
    PROBE_RUNS.load(Ordering::SeqCst)
}

pub fn select_video_encoder(
    settings: &Settings,
    available: &[String],
    nvenc: NvencSupport,
) -> EncoderChoice {
    if settings.container == Container::Gif {
        return EncoderChoice {
            video_encoder: "gif".into(),
            hardware: false,
            label: "GIF palettegen/paletteuse".into(),
        };
    }
    if settings.container == Container::Webm || settings.video_codec == VideoCodec::Vp8 {
        return EncoderChoice {
            video_encoder: "libvpx".into(),
            hardware: false,
            label: "libvpx (CPU)".into(),
        };
    }
    if settings.video_codec == VideoCodec::Mpeg4 {
        return EncoderChoice {
            video_encoder: "mpeg4".into(),
            hardware: false,
            label: "mpeg4 (CPU)".into(),
        };
    }
    if settings.video_codec == VideoCodec::Hevc {
        if nvenc.hevc {
            return EncoderChoice {
                video_encoder: "hevc_nvenc".into(),
                hardware: true,
                label: "hevc_nvenc (NVIDIA)".into(),
            };
        }
        if available.iter().any(|e| e == "libx265") {
            return EncoderChoice {
                video_encoder: "libx265".into(),
                hardware: false,
                label: "libx265 (CPU fallback)".into(),
            };
        }
    }
    if nvenc.h264 && settings.video_codec != VideoCodec::Hevc {
        return EncoderChoice {
            video_encoder: "h264_nvenc".into(),
            hardware: true,
            label: "h264_nvenc (NVIDIA)".into(),
        };
    }
    EncoderChoice {
        video_encoder: "libx264".into(),
        hardware: false,
        label: if settings.video_codec == VideoCodec::Hevc {
            "libx264 (CPU fallback)".into()
        } else if nvenc.h264 {
            "libx264 (CPU)".into()
        } else {
            "libx264 (CPU fallback)".into()
        },
    }
}

pub fn cpu_fallback_encoder(settings: &Settings) -> EncoderChoice {
    select_video_encoder(settings, &["libx264".into(), "libx265".into(), "libvpx".into()], NvencSupport::default())
}

pub fn select_video_encoder_for_size(
    settings: &Settings,
    available: &[String],
    nvenc: NvencSupport,
    width: u32,
    height: u32,
) -> EncoderChoice {
    let choice = select_video_encoder(settings, available, nvenc);
    if choice.hardware && !nvenc_supports_dimensions(width, height) {
        EncoderChoice {
            video_encoder: "libx264".into(),
            hardware: false,
            label: format!(
                "libx264 (CPU fallback: {width}x{height} below NVENC minimum {NVENC_MIN_WIDTH}x{NVENC_MIN_HEIGHT})"
            ),
        }
    } else {
        choice
    }
}

fn even_pad_filter() -> &'static str {
    "pad=ceil(iw/2)*2:ceil(ih/2)*2,scale=in_range=pc:out_range=tv,format=yuv420p"
}

fn append_video_codec_args(args: &mut Vec<String>, settings: &Settings, encoder: &str) {
    args.extend(["-c:v".into(), encoder.to_string()]);
    match encoder {
        "libvpx" => {
            args.extend([
                "-crf".into(),
                settings.x264_crf.clamp(4, 63).to_string(),
                "-b:v".into(),
                "2M".into(),
            ]);
        }
        "mpeg4" => {
            args.extend(["-q:v".into(), "4".into()]);
        }
        "h264_nvenc" | "hevc_nvenc" => {
            args.extend([
                "-preset".into(),
                "p4".into(),
                "-rc".into(),
                "vbr".into(),
                "-cq".into(),
                settings.x264_crf.to_string(),
                "-b:v".into(),
                "0".into(),
            ]);
        }
        "libx265" => {
            args.extend([
                "-preset".into(),
                settings.x264_preset.clone(),
                "-crf".into(),
                settings.x264_crf.to_string(),
            ]);
        }
        _ => {
            args.extend([
                "-preset".into(),
                settings.x264_preset.clone(),
                "-crf".into(),
                settings.x264_crf.to_string(),
            ]);
        }
    }
}

pub fn live_encode_args(
    settings: &Settings,
    width: u32,
    height: u32,
    fps: u32,
    encoder: &str,
    output: &Path,
) -> Vec<String> {
    let mut args = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "bgra".into(),
        "-s".into(),
        format!("{width}x{height}"),
        "-r".into(),
        fps.max(1).to_string(),
        "-i".into(),
        "pipe:0".into(),
        "-vf".into(),
        even_pad_filter().into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-color_range".into(),
        "tv".into(),
        "-an".into(),
    ];
    append_video_codec_args(&mut args, settings, encoder);
    if matches!(settings.container, Container::Mp4 | Container::Mov) {
        args.extend(["-movflags".into(), "+faststart".into()]);
    }
    args.push(output.to_string_lossy().into_owned());
    args
}

pub fn mux_audio_args(
    settings: &Settings,
    video: &Path,
    audio_inputs: &[&Path],
    output: &Path,
) -> Vec<String> {
    let mut args = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-i".into(),
        video.to_string_lossy().into_owned(),
    ];
    for wav in audio_inputs {
        args.extend(["-i".into(), wav.to_string_lossy().into_owned()]);
    }
    if audio_inputs.len() >= 2 {
        args.extend([
            "-filter_complex".into(),
            "[1:a][2:a]amix=inputs=2:duration=longest:dropout_transition=0[aout]".into(),
            "-map".into(),
            "0:v:0".into(),
            "-map".into(),
            "[aout]".into(),
        ]);
    } else if audio_inputs.len() == 1 {
        args.extend(["-map".into(), "0:v:0".into(), "-map".into(), "1:a:0".into()]);
    }
    args.extend(["-c:v".into(), "copy".into()]);
    if !audio_inputs.is_empty() {
        let acodec = match settings.container {
            Container::Webm => "libopus",
            Container::Mp4 | Container::Mov => match settings.audio_codec {
                AudioCodec::Mp3 => "libmp3lame",
                _ => "aac",
            },
            _ => match settings.audio_codec {
                AudioCodec::Aac => "aac",
                AudioCodec::Mp3 => "libmp3lame",
                AudioCodec::Opus => "libopus",
            },
        };
        args.extend([
            "-c:a".into(),
            acodec.into(),
            "-b:a".into(),
            "128k".into(),
            "-shortest".into(),
        ]);
    }
    if matches!(settings.container, Container::Mp4 | Container::Mov) {
        args.extend(["-movflags".into(), "+faststart".into()]);
    }
    args.push(output.to_string_lossy().into_owned());
    args
}

pub fn gif_palettegen_args(input: &Path, palette: &Path, fps: u32) -> Vec<String> {
    vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
        "-vf".into(),
        format!("fps={},scale=iw:-1:flags=lanczos,palettegen=stats_mode=diff", fps.max(1)),
        palette.to_string_lossy().into_owned(),
    ]
}

pub fn gif_paletteuse_args(input: &Path, palette: &Path, output: &Path, fps: u32) -> Vec<String> {
    vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
        "-i".into(),
        palette.to_string_lossy().into_owned(),
        "-lavfi".into(),
        format!(
            "fps={},scale=iw:-1:flags=lanczos[x];[x][1:v]paletteuse=dither=bayer:bayer_scale=5",
            fps.max(1)
        ),
        output.to_string_lossy().into_owned(),
    ]
}

pub struct LiveEncoder {
    child: Child,
    stdin: Option<ChildStdin>,
    output: PathBuf,
    frame_bytes: usize,
}

impl LiveEncoder {
    pub fn start(
        ffmpeg: &Path,
        settings: &Settings,
        width: u32,
        height: u32,
        fps: u32,
        encoder: &str,
        output: PathBuf,
    ) -> Result<Self, String> {
        let args = live_encode_args(settings, width, height, fps, encoder, &output);
        let mut cmd = ProcessCommand::new(ffmpeg);
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        hide_console(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("ffmpeg spawn: {e}"))?;
        let stdin = child.stdin.take().ok_or_else(|| "ffmpeg stdin missing".to_string())?;
        Ok(Self {
            child,
            stdin: Some(stdin),
            output,
            frame_bytes: (width as usize) * (height as usize) * 4,
        })
    }

    pub fn write_bgra(&mut self, bgra: &[u8]) -> Result<(), String> {
        if bgra.len() != self.frame_bytes {
            return Err(format!(
                "frame size mismatch: got {} bytes, expected {}",
                bgra.len(),
                self.frame_bytes
            ));
        }
        let stdin = self.stdin.as_mut().ok_or_else(|| "ffmpeg stdin closed".to_string())?;
        stdin.write_all(bgra).map_err(|e| format!("ffmpeg write: {e}"))
    }

    pub fn finish(mut self) -> Result<PathBuf, String> {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    if status.success() {
                        return Ok(self.output.clone());
                    }
                    let mut err = String::new();
                    if let Some(mut stderr) = self.child.stderr.take() {
                        let _ = std::io::Read::read_to_string(&mut stderr, &mut err);
                    }
                    let tail = err.lines().last().unwrap_or("encoder failed");
                    return Err(format!("ffmpeg encode failed ({status}): {tail}"));
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(40));
                }
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return Err("ffmpeg encode timed out".into());
                }
            }
        }
    }
}

pub fn run_ffmpeg(ffmpeg: &Path, args: &[String]) -> Result<(), String> {
    let mut cmd = ProcessCommand::new(ffmpeg);
    cmd.args(args);
    hide_console(&mut cmd);
    match cmd.output() {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let tail = stderr.lines().last().unwrap_or("ffmpeg failed");
            Err(format!("ffmpeg failed ({}): {tail}", out.status))
        }
        Err(e) => Err(format!("ffmpeg error: {e}")),
    }
}

pub fn resolve_runtime_encoder(settings: &Settings) -> EncoderChoice {
    resolve_runtime_encoder_for_size(settings, None)
}

pub fn resolve_runtime_encoder_for_size(settings: &Settings, size: Option<(u32, u32)>) -> EncoderChoice {
    let Some(ffmpeg) = find_ffmpeg() else {
        return cpu_fallback_encoder(settings);
    };
    let caps = encoder_capabilities(&ffmpeg);
    match size {
        Some((w, h)) => select_video_encoder_for_size(settings, &caps.available, caps.nvenc, w, h),
        None => select_video_encoder(settings, &caps.available, caps.nvenc),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;

    #[test]
    fn encoder_listed_requires_exact_codec_column() {
        let sample = " V..... libx264              libx264 H.264\n V....D h264_nvenc           NVIDIA NVENC H.264 encoder\n";
        assert!(encoder_listed(sample, "libx264"));
        assert!(encoder_listed(sample, "h264_nvenc"));
        assert!(!encoder_listed(sample, "libx265"));
    }

    #[test]
    fn selects_nvenc_when_gpu_and_encoder_are_available() {
        let mut s = Settings::default();
        s.container = Container::Mp4;
        s.video_codec = VideoCodec::X264;
        let choice = select_video_encoder(
            &s,
            &["libx264".into(), "h264_nvenc".into()],
            NvencSupport { h264: true, hevc: false },
        );
        assert_eq!(choice.video_encoder, "h264_nvenc");
        assert!(choice.hardware);
    }

    #[test]
    fn falls_back_to_libx264_without_working_nvenc() {
        let mut s = Settings::default();
        s.video_codec = VideoCodec::X264;
        let choice = select_video_encoder(
            &s,
            &["libx264".into(), "h264_nvenc".into()],
            NvencSupport { h264: false, hevc: false },
        );
        assert_eq!(choice.video_encoder, "libx264");
        assert!(!choice.hardware);
        assert!(choice.label.contains("fallback"));
    }

    #[test]
    fn hevc_prefers_nvenc_then_libx265_then_libx264() {
        let mut s = Settings::default();
        s.video_codec = VideoCodec::Hevc;
        let nv = select_video_encoder(
            &s,
            &["hevc_nvenc".into(), "libx265".into(), "libx264".into()],
            NvencSupport { h264: true, hevc: true },
        );
        assert_eq!(nv.video_encoder, "hevc_nvenc");
        let x265 = select_video_encoder(
            &s,
            &["libx265".into(), "libx264".into()],
            NvencSupport::default(),
        );
        assert_eq!(x265.video_encoder, "libx265");
        let x264 = select_video_encoder(&s, &["libx264".into()], NvencSupport::default());
        assert_eq!(x264.video_encoder, "libx264");
    }

    #[test]
    fn live_encode_args_pipe_raw_bgra_frames() {
        let s = Settings::default();
        let args = live_encode_args(&s, 640, 480, 30, "libx264", Path::new("out.mp4"));
        assert!(args.contains(&"rawvideo".to_string()));
        assert!(args.contains(&"bgra".to_string()));
        assert!(args.contains(&"pipe:0".to_string()));
        assert!(args.contains(&"640x480".to_string()));
        assert!(args.contains(&"libx264".to_string()));
        assert!(args.contains(&"-an".to_string()));
    }

    #[test]
    fn mux_args_copy_video_and_mix_two_wavs() {
        let mut s = Settings::default();
        s.container = Container::Mp4;
        s.audio_codec = AudioCodec::Aac;
        let args = mux_audio_args(
            &s,
            Path::new("video.mp4"),
            &[Path::new("sys.wav"), Path::new("mic.wav")],
            Path::new("out.mp4"),
        );
        assert!(args.contains(&"copy".to_string()));
        assert!(args.iter().any(|a| a.contains("amix=inputs=2")));
        assert!(args.contains(&"aac".to_string()));
    }

    #[test]
    fn gif_pipeline_is_two_pass_palette() {
        let gen = gif_palettegen_args(Path::new("in.mp4"), Path::new("palette.png"), 12);
        let use_ = gif_paletteuse_args(Path::new("in.mp4"), Path::new("palette.png"), Path::new("out.gif"), 12);
        assert!(gen.iter().any(|a| a.contains("palettegen=stats_mode=diff")));
        assert!(use_.iter().any(|a| a.contains("paletteuse=dither=bayer")));
        assert!(use_.contains(&"out.gif".to_string()));
    }

    #[test]
    fn nvenc_probe_resolution_meets_safe_minimum() {
        assert!(NVENC_PROBE_WIDTH >= 320);
        assert!(NVENC_PROBE_HEIGHT >= 240);
        let src = nvenc_probe_source();
        assert!(src.contains("320x240"));
        assert!(!src.contains("64x64"));
        assert!(!src.contains("128x128"));
    }

    #[test]
    fn nvenc_minimum_dimensions_fall_back_to_libx264() {
        let mut s = Settings::default();
        s.container = Container::Mp4;
        s.video_codec = VideoCodec::X264;
        let available = ["libx264".into(), "h264_nvenc".into(), "hevc_nvenc".into()];
        let nvenc = NvencSupport { h264: true, hevc: true };

        for (w, h) in [(64, 48), (128, 128)] {
            let choice = select_video_encoder_for_size(&s, &available, nvenc, w, h);
            assert_eq!(choice.video_encoder, "libx264", "{w}x{h} should skip NVENC");
            assert!(!choice.hardware);
            assert!(choice.label.contains("below NVENC minimum"));
        }
        for (w, h) in [(320, 240), (1280, 720)] {
            let choice = select_video_encoder_for_size(&s, &available, nvenc, w, h);
            assert_eq!(choice.video_encoder, "h264_nvenc", "{w}x{h} should keep NVENC");
            assert!(choice.hardware);
        }

        s.video_codec = VideoCodec::Hevc;
        let small_hevc = select_video_encoder_for_size(&s, &available, nvenc, 64, 48);
        assert_eq!(small_hevc.video_encoder, "libx264");
        let large_hevc = select_video_encoder_for_size(&s, &available, nvenc, 320, 240);
        assert_eq!(large_hevc.video_encoder, "hevc_nvenc");
    }

    #[test]
    fn nvenc_capability_probe_is_cached_per_ffmpeg_path() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        let first = encoder_capabilities(&ffmpeg);
        let runs_after_first = nvenc_probe_runs();
        let second = encoder_capabilities(&ffmpeg);
        assert_eq!(first, second);
        assert_eq!(nvenc_probe_runs(), runs_after_first);
        let _ = resolve_runtime_encoder(&Settings::default());
        assert_eq!(nvenc_probe_runs(), runs_after_first);
    }
}
