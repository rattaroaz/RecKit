//! Real Windows WASAPI loopback audio capture (System Sound -> WAV).
//!
//! Captures the default audio render endpoint in shared loopback mode
//! (AUDCLNT_STREAMFLAGS_LOOPBACK) and writes a standard WAV file (PCM or
//! IEEE float, matching the system mix format) that ffmpeg muxes directly.
//! A companion silent render stream keeps the Windows audio engine clocking
//! continuously during silent periods so A/V sync stays exact and silent
//! recordings still produce a valid audio track.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub struct WasapiLoopbackCapture {
    stop_flag: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<Result<PathBuf, String>>>,
    wav_path: PathBuf,
}

impl WasapiLoopbackCapture {
    pub fn start(wav_path: PathBuf) -> Result<Self, String> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = stop_flag.clone();
        let path_clone = wav_path.clone();

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let join = thread::spawn(move || {
            #[cfg(windows)]
            {
                run_wasapi_loopback(path_clone, stop_clone, ready_tx)
            }
            #[cfg(not(windows))]
            {
                let _ = ready_tx.send(Err("WASAPI loopback requires Windows".to_string()));
                Err("WASAPI loopback requires Windows".to_string())
            }
        });

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                stop_flag,
                join: Some(join),
                wav_path,
            }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                stop_flag.store(true, Ordering::SeqCst);
                let _ = join.join();
                Err("WASAPI loopback init timed out".to_string())
            }
        }
    }

    pub fn stop(mut self) -> Option<PathBuf> {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            match j.join() {
                Ok(Ok(p)) => {
                    if std::fs::metadata(&p).map(|m| m.len() > 64).unwrap_or(false) {
                        return Some(p);
                    }
                    let _ = std::fs::remove_file(&p);
                    None
                }
                _ => {
                    let _ = std::fs::remove_file(&self.wav_path);
                    None
                }
            }
        } else {
            None
        }
    }
}

fn write_wav_header<W: Write>(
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

#[cfg(windows)]
fn run_wasapi_loopback(
    wav_path: PathBuf,
    stop_flag: Arc<AtomicBool>,
    ready_tx: std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<PathBuf, String> {
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioCaptureClient, IAudioClient, IAudioRenderClient,
        IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX,
        WAVEFORMATEXTENSIBLE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED,
    };

    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
    const SUBTYPE_FLOAT_DATA1: u32 = 3;

    struct ComGuard;
    impl Drop for ComGuard {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.is_err() {
            let msg = format!("CoInitializeEx failed: {:?}", hr);
            let _ = ready_tx.send(Err(msg.clone()));
            return Err(msg);
        }
        let _com = ComGuard;

        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("MMDeviceEnumerator: {}", e))?;

        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| format!("GetDefaultAudioEndpoint: {}", e))?;

        let audio_client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate IAudioClient: {}", e))?;

        let mix_ptr = audio_client
            .GetMixFormat()
            .map_err(|e| format!("GetMixFormat: {}", e))?;

        let wfx: WAVEFORMATEX = *mix_ptr;
        let channels = wfx.nChannels;
        let sample_rate = wfx.nSamplesPerSec;
        let bits_per_sample = wfx.wBitsPerSample;
        let block_align = wfx.nBlockAlign as usize;

        let wav_format_tag = if wfx.wFormatTag == WAVE_FORMAT_EXTENSIBLE {
            let ext = *(mix_ptr as *const WAVEFORMATEXTENSIBLE);
            if ext.SubFormat.data1 == SUBTYPE_FLOAT_DATA1 {
                WAVE_FORMAT_IEEE_FLOAT
            } else {
                WAVE_FORMAT_PCM
            }
        } else if wfx.wFormatTag == WAVE_FORMAT_IEEE_FLOAT {
            WAVE_FORMAT_IEEE_FLOAT
        } else {
            WAVE_FORMAT_PCM
        };

        let silent_render: Option<IAudioClient> = device
            .Activate::<IAudioClient>(CLSCTX_ALL, None)
            .ok()
            .and_then(|rc| {
                if rc
                    .Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, mix_ptr, None)
                    .is_ok()
                {
                    if let Ok(buf_frames) = rc.GetBufferSize() {
                        if let Ok(render_svc) = rc.GetService::<IAudioRenderClient>() {
                            if render_svc.GetBuffer(buf_frames).is_ok() {
                                let _ = render_svc.ReleaseBuffer(
                                    buf_frames,
                                    AUDCLNT_BUFFERFLAGS_SILENT.0 as u32,
                                );
                            }
                        }
                    }
                    let _ = rc.Start();
                    Some(rc)
                } else {
                    None
                }
            });

        let init_res = audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            1_000_000,
            0,
            mix_ptr,
            None,
        );
        CoTaskMemFree(Some(mix_ptr as *const _));
        if let Err(e) = init_res {
            if let Some(rc) = &silent_render {
                let _ = rc.Stop();
            }
            let msg = format!("IAudioClient::Initialize(LOOPBACK): {}", e);
            let _ = ready_tx.send(Err(msg.clone()));
            return Err(msg);
        }

        let capture_client: IAudioCaptureClient = audio_client
            .GetService()
            .map_err(|e| format!("GetService IAudioCaptureClient: {}", e))?;

        let file = File::create(&wav_path).map_err(|e| format!("create wav: {}", e))?;
        let mut writer = BufWriter::new(file);
        write_wav_header(&mut writer, wav_format_tag, channels, sample_rate, bits_per_sample, 0)
            .map_err(|e| format!("wav header: {}", e))?;

        if let Err(e) = audio_client.Start() {
            if let Some(rc) = &silent_render {
                let _ = rc.Stop();
            }
            let msg = format!("IAudioClient::Start: {}", e);
            let _ = ready_tx.send(Err(msg.clone()));
            return Err(msg);
        }

        let _ = ready_tx.send(Ok(()));

        let mut total_bytes: u64 = 0;
        let silence_buf = vec![0u8; 4096 * block_align.max(4)];

        while !stop_flag.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(10));
            loop {
                let packet_frames = match capture_client.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(_) => break,
                };
                if packet_frames == 0 {
                    break;
                }
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut flags: u32 = 0;
                if capture_client
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                    .is_err()
                {
                    break;
                }
                let byte_len = (num_frames as usize) * block_align;
                if byte_len > 0 {
                    if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                        let mut rem = byte_len;
                        while rem > 0 {
                            let chunk = rem.min(silence_buf.len());
                            let _ = writer.write_all(&silence_buf[..chunk]);
                            rem -= chunk;
                        }
                    } else {
                        let slice = std::slice::from_raw_parts(data_ptr, byte_len);
                        let _ = writer.write_all(slice);
                    }
                    total_bytes += byte_len as u64;
                }
                let _ = capture_client.ReleaseBuffer(num_frames);
            }
        }

        let _ = audio_client.Stop();
        if let Some(rc) = &silent_render {
            let _ = rc.Stop();
        }
        let _ = writer.flush();
        if let Ok(mut file) = writer.into_inner() {
            let data_u32 = total_bytes.min(u32::MAX as u64) as u32;
            let _ = file.seek(SeekFrom::Start(0));
            let _ = write_wav_header(
                &mut file,
                wav_format_tag,
                channels,
                sample_rate,
                bits_per_sample,
                data_u32,
            );
            let _ = file.flush();
        }
        Ok(wav_path)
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
}
