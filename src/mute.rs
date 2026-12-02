//! Live output mute with a short linear fade. DSP keeps running while muted.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

/// Shared mute request visible to the audio callback and the UI.
#[derive(Debug, Default)]
pub struct Mute {
    muted: AtomicBool,
}

impl Mute {
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }

    pub fn toggle(&self) -> bool {
        let next = !self.muted();
        self.set_muted(next);
        next
    }
}

/// Applies a sample-accurate linear fade toward the shared mute target.
/// When fully unmuted (`gain == 1`), samples are left bit-exact.
pub struct MuteFader {
    control: Arc<Mute>,
    gain: f64,
    step: f64,
}

impl MuteFader {
    pub fn new(control: Arc<Mute>, sample_rate: u32) -> Self {
        let fade_samples = ((sample_rate as f64) * 0.005).round().max(1.0);
        Self {
            gain: if control.muted() { 0.0 } else { 1.0 },
            control,
            step: 1.0 / fade_samples,
        }
    }

    pub fn apply(&mut self, samples: &mut [f64]) {
        let target = if self.control.muted() { 0.0 } else { 1.0 };
        if self.gain == 1.0 && target == 1.0 {
            return;
        }
        for sample in samples {
            if self.gain != target {
                let delta = target - self.gain;
                self.gain = if delta.abs() <= self.step {
                    target
                } else if delta > 0.0 {
                    self.gain + self.step
                } else {
                    self.gain - self.step
                };
            }
            if self.gain == 0.0 {
                *sample = 0.0;
            } else if self.gain != 1.0 {
                *sample *= self.gain;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmuted_fader_preserves_bits() {
        let mute = Mute::shared();
        let mut fader = MuteFader::new(Arc::clone(&mute), 48_000);
        let mut samples = [1.0, -0.0, f64::from_bits(1), -0.5];
        let before = samples.map(f64::to_bits);
        fader.apply(&mut samples);
        assert_eq!(before, samples.map(f64::to_bits));
    }

    #[test]
    fn mute_request_fades_to_silence_and_back() {
        let mute = Mute::shared();
        let mut fader = MuteFader::new(Arc::clone(&mute), 48_000);
        mute.set_muted(true);
        let mut samples = vec![0.5; 512];
        fader.apply(&mut samples);
        assert!(samples[0] < 0.5);
        assert!(samples[240..].iter().all(|&s| s == 0.0));
        assert_eq!(fader.gain, 0.0);

        mute.set_muted(false);
        let mut rising = vec![1.0; 512];
        fader.apply(&mut rising);
        assert!(rising[0] > 0.0 && rising[0] < 1.0);
        assert_eq!(*rising.last().unwrap(), 1.0);
        assert_eq!(fader.gain, 1.0);
    }

    #[test]
    fn toggle_flips_shared_state() {
        let mute = Mute::shared();
        assert!(!mute.muted());
        assert!(mute.toggle());
        assert!(mute.muted());
        assert!(!mute.toggle());
        assert!(!mute.muted());
    }
}
