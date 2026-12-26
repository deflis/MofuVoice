//! Live output mute and temporary speech replacement. DSP keeps running while muted.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

/// Shared output controls visible to the audio callback and the UI.
#[derive(Debug, Default)]
pub struct Mute {
    muted: AtomicBool,
    pub(crate) censor_key_held: AtomicBool,
    pub(crate) censor_button_held: AtomicBool,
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

/// Renders the censor tone and applies the output mute with a linear fade.
/// Samples stay bit-exact when fully unmuted and no censor tone is active.
pub struct MuteFader {
    control: Arc<Mute>,
    gain: f64,
    step: f64,
    censor: CensorTone,
}

impl MuteFader {
    pub fn new(control: Arc<Mute>, sample_rate: u32) -> Self {
        let fade_samples = ((sample_rate as f64) * 0.005).round().max(1.0);
        Self {
            gain: if control.muted() { 0.0 } else { 1.0 },
            censor: CensorTone::new(sample_rate),
            control,
            step: 1.0 / fade_samples,
        }
    }

    pub fn apply(&mut self, samples: &mut [f64]) {
        self.censor.apply(&self.control, samples);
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

/// Fades speech out before fading the held tone in, and reverses on release.
struct CensorTone {
    position: usize,
    fade: usize,
    phase: f64,
    phase_step: f64,
}

impl CensorTone {
    fn new(sample_rate: u32) -> Self {
        let rate = f64::from(sample_rate.max(1));
        Self {
            position: 0,
            fade: (rate * 0.003).round().max(1.0) as usize,
            phase: 0.0,
            phase_step: std::f64::consts::TAU * 1000.0 / rate,
        }
    }

    fn apply(&mut self, control: &Mute, samples: &mut [f64]) {
        let held = control.censor_key_held.load(Ordering::Relaxed)
            || control.censor_button_held.load(Ordering::Relaxed);
        for sample in samples {
            if held {
                self.position = (self.position + 1).min(2 * self.fade);
            } else if self.position != 0 {
                self.position -= 1;
            } else {
                return;
            }
            if self.position <= self.fade {
                *sample *= (self.fade - self.position) as f64 / self.fade as f64;
            } else {
                let gain = (self.position - self.fade) as f64 / self.fade as f64;
                *sample = 0.25 * self.phase.sin() * gain;
                self.phase = (self.phase + self.phase_step) % std::f64::consts::TAU;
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
    fn censor_replaces_speech_across_blocks_and_restores_output() {
        let mute = Mute::shared();
        let mut fader = MuteFader::new(Arc::clone(&mute), 48_000);
        mute.censor_key_held.store(true, Ordering::Relaxed);

        let mut first = [0.75; 200];
        fader.apply(&mut first);
        assert!(first[0] < 0.75);
        assert_eq!(first[143], 0.0);
        assert!(first[144..].iter().any(|sample| sample.abs() > 0.01));

        let mut held = vec![0.75; 48_000];
        fader.apply(&mut held);
        assert!(held.iter().all(|sample| sample.abs() <= 0.25));
        assert!(held[47_000..].iter().any(|sample| sample.abs() > 0.1));

        mute.censor_button_held.store(true, Ordering::Relaxed);
        mute.censor_key_held.store(false, Ordering::Relaxed);
        let mut overlap = [0.75; 512];
        fader.apply(&mut overlap);
        assert!(overlap.iter().all(|sample| sample.abs() <= 0.25));

        mute.censor_button_held.store(false, Ordering::Relaxed);
        let mut released = [0.75; 512];
        fader.apply(&mut released);
        assert!(released[144] > 0.0 && released[144] < 0.75);
        assert!(released[288..].iter().all(|&sample| sample == 0.75));
        assert!(!mute.muted());
    }

    #[test]
    fn manual_mute_silences_censor_tone() {
        let mute = Mute::shared();
        mute.set_muted(true);
        let mut fader = MuteFader::new(Arc::clone(&mute), 48_000);
        mute.censor_key_held.store(true, Ordering::Relaxed);
        let mut samples = [0.75; 512];
        fader.apply(&mut samples);
        assert!(samples.iter().all(|&sample| sample == 0.0));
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
