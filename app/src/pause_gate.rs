//! Shared pause/resume gate for video frames and WASAPI audio packets.
//!
//! Video, loopback, and microphone capture all consult the same atomic flag so
//! a pause never writes extra audio (drift) or leaves a capture buffer unread
//! (overflow). Resume continues the same timeline: paused wall time is omitted
//! from both streams.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicU64;
#[cfg(test)]
use std::time::Duration;

/// Cloneable pause flag shared by the recorder thread and audio capture threads.
#[derive(Clone, Debug)]
pub struct PauseGate {
    paused: Arc<AtomicBool>,
}

impl PauseGate {
    pub fn new() -> Self {
        Self {
            paused: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
    }

    pub fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// True when captured samples/frames should be written to the encoder/WAV.
    pub fn should_write(&self) -> bool {
        !self.is_paused()
    }
}

impl Default for PauseGate {
    fn default() -> Self {
        Self::new()
    }
}

/// Deterministic A/V clock used by tests (and as documentation of the lockstep rule).
///
/// Each tick advances wall time. While paused, neither video frames nor audio
/// samples are counted. After any number of pause/resume cycles the written
/// audio duration matches the written video duration.
#[cfg(test)]
#[derive(Debug)]
pub struct AvSyncClock {
    fps: u32,
    sample_rate: u32,
    paused: bool,
    video_frames: u64,
    audio_samples: u64,
    video_accum_ns: u64,
    audio_accum_ns: u64,
}

#[cfg(test)]
impl AvSyncClock {
    pub fn new(fps: u32, sample_rate: u32) -> Self {
        Self {
            fps: fps.max(1),
            sample_rate: sample_rate.max(1),
            paused: false,
            video_frames: 0,
            audio_samples: 0,
            video_accum_ns: 0,
            audio_accum_ns: 0,
        }
    }

    pub fn pause(&mut self) {
        self.paused = true;
    }

    pub fn resume(&mut self) {
        self.paused = false;
    }

    /// Advance the shared capture clock by `dt`. Returns `(frames, samples)` written.
    pub fn tick(&mut self, dt: Duration) -> (u64, u64) {
        if self.paused {
            return (0, 0);
        }
        let ns = dt.as_nanos() as u64;
        self.video_accum_ns = self.video_accum_ns.saturating_add(ns);
        self.audio_accum_ns = self.audio_accum_ns.saturating_add(ns);

        let frame_ns = 1_000_000_000u64 / self.fps as u64;
        let mut frames = 0u64;
        while self.video_accum_ns >= frame_ns {
            self.video_accum_ns -= frame_ns;
            self.video_frames += 1;
            frames += 1;
        }

        let samples = (self.audio_accum_ns as u128 * self.sample_rate as u128 / 1_000_000_000u128) as u64;
        self.audio_accum_ns -= samples * 1_000_000_000u64 / self.sample_rate as u64;
        self.audio_samples += samples;
        (frames, samples)
    }

    pub fn video_frames(&self) -> u64 {
        self.video_frames
    }

    pub fn audio_samples(&self) -> u64 {
        self.audio_samples
    }

    pub fn video_duration(&self) -> Duration {
        Duration::from_secs_f64(self.video_frames as f64 / self.fps as f64)
    }

    pub fn audio_duration(&self) -> Duration {
        Duration::from_secs_f64(self.audio_samples as f64 / self.sample_rate as f64)
    }

    /// Absolute difference between audio and video durations.
    pub fn drift(&self) -> Duration {
        let v = self.video_duration();
        let a = self.audio_duration();
        if a > v {
            a - v
        } else {
            v - a
        }
    }
}

/// Gate a slice of interleaved PCM: while paused, drop the packet (return empty)
/// so the WAV/encoder never sees pause-period samples. Callers must still drain
/// the capture device so the WASAPI buffer cannot overflow.
pub fn gate_audio_packet<'a>(gate: &PauseGate, packet: &'a [u8]) -> &'a [u8] {
    if gate.should_write() {
        packet
    } else {
        &[]
    }
}

/// Count how many audio frames from `packet_frames` should be kept.
pub fn gated_frame_count(paused: bool, packet_frames: u32) -> u32 {
    if paused {
        0
    } else {
        packet_frames
    }
}

/// Shared generation counter so tests can observe pause/resume edges.
#[cfg(test)]
#[derive(Clone, Debug, Default)]
pub struct PauseEpoch {
    epoch: Arc<AtomicU64>,
    paused: Arc<AtomicBool>,
}

#[cfg(test)]
impl PauseEpoch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pause(&self) {
        if !self.paused.swap(true, Ordering::SeqCst) {
            self.epoch.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub fn resume(&self) {
        if self.paused.swap(false, Ordering::SeqCst) {
            self.epoch.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_gate_blocks_writes_until_resume() {
        let gate = PauseGate::new();
        assert!(gate.should_write());
        let packet = [1u8, 2, 3, 4];
        assert_eq!(gate_audio_packet(&gate, &packet), &packet);
        gate.pause();
        assert!(!gate.should_write());
        assert!(gate_audio_packet(&gate, &packet).is_empty());
        gate.resume();
        assert_eq!(gate_audio_packet(&gate, &packet), &packet);
    }

    #[test]
    fn gated_frame_count_drops_packets_while_paused() {
        assert_eq!(gated_frame_count(false, 480), 480);
        assert_eq!(gated_frame_count(true, 480), 0);
    }

    #[test]
    fn av_sync_clock_zero_drift_across_multiple_pause_resume_cycles() {
        let mut clock = AvSyncClock::new(25, 48_000);
        let step = Duration::from_millis(10);
        // 400 ms record
        for _ in 0..40 {
            clock.tick(step);
        }
        clock.pause();
        for _ in 0..30 {
            let (f, s) = clock.tick(step);
            assert_eq!((f, s), (0, 0), "paused ticks must write nothing");
        }
        clock.resume();
        for _ in 0..40 {
            clock.tick(step);
        }
        clock.pause();
        for _ in 0..20 {
            clock.tick(step);
        }
        clock.resume();
        for _ in 0..50 {
            clock.tick(step);
        }
        // 400+400+500 = 1300 ms of unpaused time
        assert_eq!(clock.video_frames(), 32); // 1.3s * 25fps = 32.5 -> 32 complete frames
        let expected_samples = 48_000 * 1300 / 1000;
        let delta = clock.audio_samples().abs_diff(expected_samples);
        assert!(delta <= 48, "audio samples {} vs expected {}", clock.audio_samples(), expected_samples);
        assert!(
            clock.drift() <= Duration::from_millis(40),
            "A/V drift {:?} exceeds one 25fps frame",
            clock.drift()
        );
    }

    #[test]
    fn pause_epoch_counts_edges() {
        let e = PauseEpoch::new();
        e.pause();
        e.pause();
        assert_eq!(e.epoch(), 1);
        e.resume();
        assert_eq!(e.epoch(), 2);
        assert!(!e.is_paused());
    }
}
