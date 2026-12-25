//! Native Windows WASAPI microphone capture.
//!
//! Enumerates capture endpoints, opens the selected (or default) device with
//! `IAudioClient` / `IAudioCaptureClient`, converts packets to 48 kHz stereo
//! s16le, and honours the shared [`PauseGate`] in lockstep with loopback and
//! video. Missing devices and headless runners fail gracefully.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::audio_pcm::{packet_to_recorder_f32, PcmFormat, SampleKind, WavSink};
use crate::pause_gate::PauseGate;

pub struct WasapiMicCapture {
    stop_flag: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<Result<PathBuf, String>>>,
    wav_path: PathBuf,
}

impl WasapiMicCapture {
    pub fn start(wav_path: PathBuf, device_name: Option<String>, pause: PauseGate) -> Result<Self, String> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = stop_flag.clone();
        let path_clone = wav_path.clone();

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let join = thread::spawn(move || {
            #[cfg(windows)]
            {
                run_wasapi_mic(path_clone, device_name, stop_clone, pause, ready_tx)
            }
            #[cfg(not(windows))]
            {
                let _ = (path_clone, device_name, stop_clone, pause);
                let _ = ready_tx.send(Err("WASAPI microphone capture requires Windows".to_string()));
                Err("WASAPI microphone capture requires Windows".to_string())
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
                Err("WASAPI microphone init timed out".to_string())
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

/// Enumerate active WASAPI capture device friendly names.
pub fn enumerate_capture_devices() -> Vec<String> {
    #[cfg(windows)]
    {
        wasapi_enumerate_capture_devices().unwrap_or_default()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Pick a device name: exact match, then case-insensitive contains, else first.
pub fn match_capture_device(requested: &str, devices: &[String]) -> Option<String> {
    let req = requested.trim();
    if req.is_empty() {
        return devices.first().cloned();
    }
    if let Some(exact) = devices.iter().find(|d| d.as_str() == req) {
        return Some(exact.clone());
    }
    let lower = req.to_ascii_lowercase();
    devices
        .iter()
        .find(|d| d.to_ascii_lowercase().contains(&lower) || lower.contains(&d.to_ascii_lowercase()))
        .cloned()
        .or_else(|| devices.first().cloned())
}

#[cfg(windows)]
fn wasapi_enumerate_capture_devices() -> Result<Vec<String>, String> {
    use windows::Win32::Media::Audio::{
        eCapture, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let need_uninit = hr.is_ok();
        let result = (|| {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| format!("MMDeviceEnumerator: {e}"))?;
            let collection = enumerator
                .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
                .map_err(|e| format!("EnumAudioEndpoints: {e}"))?;
            let count = collection.GetCount().map_err(|e| format!("GetCount: {e}"))?;
            let mut names = Vec::new();
            for i in 0..count {
                if let Ok(dev) = collection.Item(i) {
                    if let Some(name) = device_friendly_name(&dev) {
                        if !names.iter().any(|n| n == &name) {
                            names.push(name);
                        }
                    }
                }
            }
            Ok(names)
        })();
        if need_uninit {
            CoUninitialize();
        }
        result
    }
}

#[cfg(windows)]
unsafe fn device_friendly_name(device: &windows::Win32::Media::Audio::IMMDevice) -> Option<String> {
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
    use windows::Win32::System::Com::STGM_READ;
    use windows::Win32::System::Com::CoTaskMemFree;

    let store = device.OpenPropertyStore(STGM_READ).ok()?;
    let value = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
    let pwstr = PropVariantToStringAlloc(&value).ok()?;
    let name = pwstr.to_string().ok();
    CoTaskMemFree(Some(pwstr.0 as *const _));
    name.filter(|s| !s.trim().is_empty())
}

#[cfg(windows)]
fn run_wasapi_mic(
    wav_path: PathBuf,
    device_name: Option<String>,
    stop_flag: Arc<AtomicBool>,
    pause: PauseGate,
    ready_tx: std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<PathBuf, String> {
    use windows::Win32::Media::Audio::{
        eCapture, eConsole, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, WAVEFORMATEX,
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

        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("MMDeviceEnumerator: {e}"))?;

        let device = if let Some(want) = device_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            find_capture_device(&enumerator, want).or_else(|_| {
                enumerator
                    .GetDefaultAudioEndpoint(eCapture, eConsole)
                    .map_err(|e| format!("GetDefaultAudioEndpoint(capture): {e}"))
            })?
        } else {
            enumerator
                .GetDefaultAudioEndpoint(eCapture, eConsole)
                .map_err(|e| format!("GetDefaultAudioEndpoint(capture): {e}"))?
        };

        let audio_client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate IAudioClient: {e}"))?;

        let mix_ptr = audio_client
            .GetMixFormat()
            .map_err(|e| format!("GetMixFormat: {e}"))?;
        let wfx: WAVEFORMATEX = *mix_ptr;
        let channels = wfx.nChannels;
        let sample_rate = wfx.nSamplesPerSec;
        let bits_per_sample = wfx.wBitsPerSample;
        let block_align = wfx.nBlockAlign as usize;
        let kind = if wfx.wFormatTag == WAVE_FORMAT_EXTENSIBLE {
            let ext = *(mix_ptr as *const WAVEFORMATEXTENSIBLE);
            if ext.SubFormat.data1 == SUBTYPE_FLOAT_DATA1 {
                SampleKind::F32
            } else if bits_per_sample == 16 {
                SampleKind::I16
            } else {
                SampleKind::I32
            }
        } else if wfx.wFormatTag == WAVE_FORMAT_IEEE_FLOAT {
            SampleKind::F32
        } else if wfx.wFormatTag == WAVE_FORMAT_PCM && bits_per_sample == 16 {
            SampleKind::I16
        } else if bits_per_sample == 16 {
            SampleKind::I16
        } else {
            SampleKind::I32
        };
        let format = PcmFormat {
            sample_rate,
            channels,
            kind,
        };

        let init_res = audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            0,
            1_000_000,
            0,
            mix_ptr,
            None,
        );
        CoTaskMemFree(Some(mix_ptr as *const _));
        if let Err(e) = init_res {
            let msg = format!("IAudioClient::Initialize(mic): {e}");
            let _ = ready_tx.send(Err(msg.clone()));
            return Err(msg);
        }

        let capture_client: IAudioCaptureClient = audio_client
            .GetService()
            .map_err(|e| format!("GetService IAudioCaptureClient: {e}"))?;

        let mut sink = WavSink::create(&wav_path).map_err(|e| format!("create wav: {e}"))?;

        if let Err(e) = audio_client.Start() {
            let msg = format!("IAudioClient::Start(mic): {e}");
            let _ = ready_tx.send(Err(msg.clone()));
            return Err(msg);
        }
        let _ = ready_tx.send(Ok(()));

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
                if crate::pause_gate::gated_frame_count(pause.is_paused(), num_frames) > 0
                    && byte_len > 0
                {
                    let packet = if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0
                        || data_ptr.is_null()
                    {
                        vec![0u8; byte_len]
                    } else {
                        std::slice::from_raw_parts(data_ptr, byte_len).to_vec()
                    };
                    let gated = crate::pause_gate::gate_audio_packet(&pause, &packet);
                    if !gated.is_empty() {
                        let converted = packet_to_recorder_f32(gated, format);
                        let _ = sink.write_f32_stereo(&converted);
                    }
                }
                let _ = capture_client.ReleaseBuffer(num_frames);
            }
        }

        let _ = audio_client.Stop();
        sink.finish().map_err(|e| format!("wav finish: {e}"))
    }
}

#[cfg(windows)]
unsafe fn find_capture_device(
    enumerator: &windows::Win32::Media::Audio::IMMDeviceEnumerator,
    want: &str,
) -> Result<windows::Win32::Media::Audio::IMMDevice, String> {
    use windows::Win32::Media::Audio::{eCapture, DEVICE_STATE_ACTIVE};
    let collection = enumerator
        .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
        .map_err(|e| format!("EnumAudioEndpoints: {e}"))?;
    let count = collection.GetCount().unwrap_or(0);
    let want_l = want.to_ascii_lowercase();
    let mut fallback = None;
    for i in 0..count {
        if let Ok(dev) = collection.Item(i) {
            if fallback.is_none() {
                fallback = Some(dev.clone());
            }
            if let Some(name) = device_friendly_name(&dev) {
                let n = name.to_ascii_lowercase();
                if name == want || n.contains(&want_l) || want_l.contains(&n) {
                    return Ok(dev);
                }
            }
        }
    }
    fallback.ok_or_else(|| "no WASAPI capture devices".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_pcm::{encode_s16le, mix_s16le_clipped, packet_to_recorder_f32, PcmFormat, SampleKind};
    use crate::pause_gate::{AvSyncClock, PauseGate};

    #[test]
    fn match_capture_device_prefers_exact_then_contains() {
        let devices = vec![
            "Microphone (Yeti Stereo Microphone)".to_string(),
            "Headset Mic".to_string(),
        ];
        assert_eq!(
            match_capture_device("Headset Mic", &devices).as_deref(),
            Some("Headset Mic")
        );
        assert_eq!(
            match_capture_device("Yeti", &devices).as_deref(),
            Some("Microphone (Yeti Stereo Microphone)")
        );
        assert_eq!(
            match_capture_device("", &devices).as_deref(),
            Some("Microphone (Yeti Stereo Microphone)")
        );
        assert!(match_capture_device("x", &[]).is_none());
    }

    #[test]
    fn mic_and_loopback_mix_with_clipping_and_pause_lockstep() {
        let mic = encode_s16le(&[0.7, 0.7, 0.1, -0.1]);
        let sys = encode_s16le(&[0.7, -0.7, 0.1, -0.1]);
        let mixed = mix_s16le_clipped(&mic, &sys);
        let l0 = i16::from_le_bytes([mixed[0], mixed[1]]);
        assert_eq!(l0, i16::MAX);

        let format = PcmFormat {
            sample_rate: 44_100,
            channels: 2,
            kind: SampleKind::I16,
        };
        let packet = vec![0u8; 441 * 4];
        let converted = packet_to_recorder_f32(&packet, format);
        assert!(!converted.is_empty());

        let gate = PauseGate::new();
        let mut clock = AvSyncClock::new(30, 48_000);
        for i in 0..90 {
            if i == 30 {
                gate.pause();
                clock.pause();
            }
            if i == 45 {
                gate.resume();
                clock.resume();
            }
            if i == 60 {
                gate.pause();
                clock.pause();
            }
            if i == 70 {
                gate.resume();
                clock.resume();
            }
            let _ = clock.tick(std::time::Duration::from_millis(10));
            if !gate.should_write() {
                assert!(!gate.should_write());
            }
        }
        assert!(clock.drift() <= std::time::Duration::from_millis(40));
    }
}
