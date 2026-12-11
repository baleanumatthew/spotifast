//! Independent pitch and tempo processing for this computer's audio.
//!
//! SoundTouch stays on the player thread. The interface only shares the
//! three control values, which are read once per decoded packet. Defaults
//! bypass processing entirely, preserving the existing audio path.

use std::sync::{Arc, Mutex, PoisonError};

use librespot_playback::{NUM_CHANNELS, SAMPLE_RATE};
use soundtouch::SoundTouch;

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Settings {
    pub semitones: f32,
    pub cents: f32,
    /// Playback speed in percent, with pitch preserved.
    pub speed: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            semitones: 0.0,
            cents: 0.0,
            speed: 100.0,
        }
    }
}

impl Settings {
    pub fn clamped(self) -> Self {
        fn finite(value: f32, fallback: f32, min: f32, max: f32) -> f32 {
            if value.is_finite() {
                value.clamp(min, max)
            } else {
                fallback
            }
        }
        Self {
            semitones: finite(self.semitones, 0.0, -12.0, 12.0),
            cents: finite(self.cents, 0.0, -100.0, 100.0),
            speed: finite(self.speed, 100.0, 50.0, 200.0),
        }
    }

    fn pitch(self) -> f64 {
        2.0_f64.powf((f64::from(self.semitones) + f64::from(self.cents) / 100.0) / 12.0)
    }
}

pub type Shared = Arc<Mutex<Settings>>;

pub fn shared() -> Shared {
    Arc::new(Mutex::new(Settings::default()))
}

pub struct Processor {
    shared: Shared,
    applied: Settings,
    engine: SoundTouch,
    processing: bool,
    input: Vec<f32>,
    scratch: [f32; 4096],
    memory: Option<Arc<crate::pitch_memory::Source>>,
}

impl Processor {
    pub fn new(shared: Shared) -> Self {
        let mut engine = SoundTouch::new();
        engine
            .set_channels(u32::from(NUM_CHANNELS))
            .set_sample_rate(SAMPLE_RATE);
        Self {
            shared,
            applied: Settings::default(),
            engine,
            processing: false,
            input: Vec::new(),
            scratch: [0.0; 4096],
            memory: None,
        }
    }

    pub fn with_memory(mut self, memory: Arc<crate::pitch_memory::Source>) -> Self {
        self.memory = Some(memory);
        self
    }

    pub fn heard(&self, samples: usize) {
        if let Some(memory) = &self.memory {
            memory.heard(samples);
        }
    }

    /// Discard history on a seek or explicit replacement, or after flushing.
    pub fn reset(&mut self) {
        self.engine.clear();
        self.processing = false;
    }

    /// Returns whether the output was processed and needs bounded sink chunks.
    /// This includes draining buffered audio when returning to defaults.
    pub fn process(&mut self, samples: &mut Vec<f64>) -> bool {
        let mut tail = Vec::new();
        if let Some(memory) = self.memory.clone() {
            for (sequence, uri, duration_ms) in memory.tracks() {
                // Finish the old song with its own parameters. The next song
                // must neither inherit those parameters nor lose the old tail.
                self.flush(&mut tail);
                self.reset();
                memory.select(sequence, uri, duration_ms);
            }
        }
        let settings = self
            .shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clamped();
        if settings != self.applied {
            self.engine
                .set_pitch(settings.pitch())
                .set_tempo(f64::from(settings.speed) / 100.0);
            self.applied = settings;
        }
        if settings == Settings::default() && !self.processing {
            if tail.is_empty() {
                return false;
            }
            tail.append(samples);
            *samples = tail;
            return true;
        }
        self.processing = true;
        self.input.clear();
        self.input
            .extend(samples.iter().map(|sample| *sample as f32));
        self.engine
            .put_samples(&self.input, self.input.len() / usize::from(NUM_CHANNELS));
        samples.clear();
        samples.extend(tail);
        self.receive(samples);
        // Returning to defaults must not throw away buffered sound. Flush
        // it before resuming the exact bypass on the following packet.
        if settings == Settings::default() {
            self.flush(samples);
            self.reset();
        }
        true
    }

    fn receive(&mut self, samples: &mut Vec<f64>) {
        loop {
            let frames = self
                .engine
                .receive_samples(&mut self.scratch, 4096 / usize::from(NUM_CHANNELS));
            if frames == 0 {
                break;
            }
            samples.extend(
                self.scratch[..frames * usize::from(NUM_CHANNELS)]
                    .iter()
                    .map(|sample| f64::from(*sample)),
            );
        }
    }

    /// Drain at the end of a processing segment, including pause. The sink
    /// queues this tail before stopping so buffered samples are not lost.
    pub fn flush(&mut self, samples: &mut Vec<f64>) {
        if self.processing && self.engine.num_unprocessed_samples() > 0 {
            self.engine.flush();
            self.receive(samples);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(seconds: usize) -> Vec<f64> {
        (0..SAMPLE_RATE as usize * seconds)
            .flat_map(|frame| {
                [440.0, 660.0].map(|hz| {
                    (frame as f64 * hz * std::f64::consts::TAU / f64::from(SAMPLE_RATE)).sin() * 0.2
                })
            })
            .collect()
    }

    fn frequency(samples: &[f64], channel: usize) -> f64 {
        // Measure the central second, away from the stretching boundaries.
        let offset = samples.len() / 4 / 2 * 2;
        let wave: Vec<_> = samples[offset..]
            .iter()
            .skip(channel)
            .step_by(2)
            .take(SAMPLE_RATE as usize)
            .copied()
            .collect();
        let crossings = wave
            .windows(2)
            .filter(|pair| pair[0] <= 0.0 && pair[1] > 0.0)
            .count();
        crossings as f64 * f64::from(SAMPLE_RATE) / wave.len() as f64
    }

    fn rendered(settings: Settings) -> Vec<f64> {
        let shared = shared();
        *shared.lock().unwrap() = settings;
        let mut processor = Processor::new(shared);
        let mut result = Vec::new();
        for packet in tone(3).chunks(1024) {
            let mut samples = packet.to_vec();
            processor.process(&mut samples);
            result.extend(samples);
        }
        processor.flush(&mut result);
        result
    }

    #[test]
    fn defaults_preserve_samples_exactly() {
        let mut processor = Processor::new(shared());
        let original = vec![0.123456789123, -0.987654321, 0.0, 0.5];
        let mut samples = original.clone();
        processor.process(&mut samples);
        assert_eq!(samples, original);
    }

    #[test]
    fn pitch_changes_preserve_duration_and_stereo() {
        for (semitones, cents, ratio) in [(12.0, 0.0, 2.0), (0.0, 100.0, 2.0_f64.powf(1.0 / 12.0))]
        {
            let output = rendered(Settings {
                semitones,
                cents,
                ..Settings::default()
            });
            assert!(output.len().abs_diff(SAMPLE_RATE as usize * 3 * 2) < 32);
            for (channel, original_hz) in [440.0, 660.0].into_iter().enumerate() {
                assert!((frequency(&output, channel) - original_hz * ratio).abs() < 5.0);
            }
        }
    }

    #[test]
    fn tempo_changes_preserve_pitch() {
        for speed in [50.0, 150.0, 200.0] {
            let output = rendered(Settings {
                speed,
                ..Settings::default()
            });
            let expected = (f64::from(SAMPLE_RATE) * 3.0 * 2.0 * 100.0 / f64::from(speed)) as usize;
            assert!(
                output.len().abs_diff(expected) < 32,
                "{} vs {expected}",
                output.len()
            );
            assert!((frequency(&output, 0) - 440.0).abs() < 5.0);
        }
    }

    #[test]
    fn seek_discards_buffered_audio_and_keeps_controls() {
        let shared = shared();
        *shared.lock().unwrap() = Settings {
            semitones: 5.0,
            speed: 150.0,
            ..Settings::default()
        };
        let mut processor = Processor::new(shared);
        for packet in tone(1).chunks(1024) {
            processor.process(&mut packet.to_vec());
        }
        processor.reset();
        let mut output = Vec::new();
        for _ in 0..100 {
            let mut samples = vec![0.0; 1024];
            processor.process(&mut samples);
            output.extend(samples);
        }
        assert!(!output.is_empty());
        assert!(output.iter().all(|sample| *sample == 0.0));
        assert_eq!(processor.applied.speed, 150.0);
    }

    #[test]
    fn resetting_controls_resumes_exact_bypass() {
        let shared = shared();
        *shared.lock().unwrap() = Settings {
            cents: 25.0,
            ..Settings::default()
        };
        let mut processor = Processor::new(Arc::clone(&shared));
        for packet in tone(1).chunks(1024) {
            processor.process(&mut packet.to_vec());
        }
        *shared.lock().unwrap() = Settings::default();
        processor.process(&mut vec![0.0; 1024]);
        let original = vec![0.123456789123; 1024];
        let mut next = original.clone();
        processor.process(&mut next);
        assert_eq!(next, original);
    }

    #[test]
    fn invalid_controls_are_safe() {
        assert_eq!(
            Settings {
                semitones: f32::NAN,
                cents: f32::INFINITY,
                speed: 0.0
            }
            .clamped(),
            Settings {
                speed: 50.0,
                ..Settings::default()
            }
        );
        assert_eq!(
            Settings {
                semitones: -99.0,
                cents: 999.0,
                speed: 999.0
            }
            .clamped(),
            Settings {
                semitones: -12.0,
                cents: 100.0,
                speed: 200.0
            }
        );
    }
}
