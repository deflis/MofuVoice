use crate::dsp::{complex::Complex, fft::Fft, Sample};

use super::{
    api::{
        Domain, Error, Frame, FrameProcessor, Identity, IdentityMode, Render, ShortWindow, H, K, M,
        N, SAMPLE_RATE,
    },
    fifo::DelayLine,
    time::{fft_index, FrameTime},
    window::Windows,
};

pub(crate) struct Engine<T, P = Identity> {
    position: i64,
    exact_dry: Option<Box<DelayLine<T, M>>>,
    state: State<T, P>,
}

enum State<T, P> {
    Dry(Box<DelayLine<T, M>>),
    Wet(Box<Wet<P>>),
}

impl<T: Sample> Engine<T> {
    pub(crate) fn new(
        sample_rate: u32,
        short_window: ShortWindow,
        mode: IdentityMode,
    ) -> Result<Self, Error> {
        match mode {
            IdentityMode::DelayedDry => Self::delayed_dry(sample_rate),
            IdentityMode::ForcedWola => Self::with_processor(sample_rate, short_window, Identity),
        }
    }
}

impl<T: Sample, P: FrameProcessor> Engine<T, P> {
    pub(super) fn processor_mut(&mut self) -> Option<&mut P> {
        match &mut self.state {
            State::Dry(_) => None,
            State::Wet(wet) => Some(&mut wet.processor),
        }
    }

    pub(super) fn delayed_dry(sample_rate: u32) -> Result<Self, Error> {
        validate_rate(sample_rate)?;
        Ok(Self {
            position: 0,
            exact_dry: None,
            state: State::Dry(Box::new(DelayLine::new())),
        })
    }

    pub(crate) fn with_processor(
        sample_rate: u32,
        short_window: ShortWindow,
        processor: P,
    ) -> Result<Self, Error> {
        validate_rate(sample_rate)?;
        Ok(Self {
            position: 0,
            exact_dry: None,
            state: State::Wet(Box::new(Wet::new(short_window, processor))),
        })
    }

    pub(super) fn enable_exact_dry(&mut self) {
        self.exact_dry = Some(Box::new(DelayLine::new()));
    }

    pub(crate) const fn latency_samples(&self) -> usize {
        M
    }

    /// Consume and emit the same number of samples regardless of host block sizes.
    /// Feed M zero samples to drain the delayed end of a finite input.
    pub(crate) fn process(&mut self, input: &[T], output: &mut [T]) -> Result<(), Error> {
        if input.len() != output.len() {
            return Err(Error::BlockLengthMismatch {
                input: input.len(),
                output: output.len(),
            });
        }
        let count = i64::try_from(input.len()).map_err(|_| Error::SampleTimeOverflow)?;
        let end = self
            .position
            .checked_add(count)
            .ok_or(Error::SampleTimeOverflow)?;

        match &mut self.state {
            State::Dry(delay) => {
                for (&sample, dest) in input.iter().zip(output) {
                    *dest = delay.push(sample);
                }
            }
            State::Wet(wet) => {
                for (offset, (&sample, dest)) in input.iter().zip(output).enumerate() {
                    let time = self.position + offset as i64;
                    let slot = (time % H as i64) as usize;
                    let dry = self.exact_dry.as_mut().map(|line| line.push(sample));
                    *dest = match dry {
                        Some(sample) if wet.ready_identity => sample,
                        _ => T::from_normalized(wet.ready[slot]),
                    };
                    let normalized = sample.normalized();
                    wet.input.push(if normalized.is_finite() {
                        normalized
                    } else {
                        0.0
                    });
                    wet.processor.push_sample();
                    if slot == H - 1 {
                        wet.finish_hop(FrameTime { end: time + 1 });
                    }
                }
            }
        }
        self.position = end;
        Ok(())
    }
}

pub(super) fn validate_rate(rate: u32) -> Result<(), Error> {
    if rate != SAMPLE_RATE {
        return Err(Error::UnsupportedSampleRate(rate));
    }
    Ok(())
}

struct Wet<P> {
    processor: P,
    short_window: ShortWindow,
    windows: Windows,
    fft: Fft,
    input: DelayLine<f64, N>,
    history: [f64; N],
    spectrum: Box<[Complex; K]>,
    direct: [f64; M],
    overlap: [f64; M],
    ready: [f64; H],
    ready_identity: bool,
    recent_wet_frames: usize,
}

impl<P: FrameProcessor> Wet<P> {
    fn new(short_window: ShortWindow, processor: P) -> Self {
        Self {
            processor,
            short_window,
            windows: Windows::new(),
            fft: Fft::new(K),
            input: DelayLine::new(),
            history: [0.0; N],
            spectrum: Box::new([Complex::default(); K]),
            direct: [0.0; M],
            overlap: [0.0; M],
            ready: [0.0; H],
            ready_identity: true,
            recent_wet_frames: 0,
        }
    }

    fn finish_hop(&mut self, time: FrameTime) {
        self.input.copy_history(&mut self.history);
        let frame = Frame {
            time,
            samples: &self.history,
            analysis_window: &self.windows.analysis,
            amplitude_centroid: self.windows.amplitude_centroid,
            energy_centroid: self.windows.energy_centroid,
            short_window: self.short_window,
        };
        let output = Render {
            fft: &self.fft,
            spectrum: &mut self.spectrum,
            direct: &mut self.direct,
        };
        match self.processor.render(frame, output).0 {
            Domain::Spectral => {
                self.spectrum[0].im = 0.0;
                self.spectrum[K / 2].im = 0.0;
                for k in 1..K / 2 {
                    let Complex { re, im } = self.spectrum[k];
                    self.spectrum[K - k] = Complex { re, im: -im };
                }
                self.fft.inverse(self.spectrum.as_mut_slice());
                for (j, (sum, &weight)) in self
                    .overlap
                    .iter_mut()
                    .zip(&self.windows.synthesis)
                    .enumerate()
                {
                    *sum += weight * self.spectrum[fft_index(N - M + j)].re;
                }
            }
            Domain::Direct => {
                for ((sum, &sample), &weight) in self
                    .overlap
                    .iter_mut()
                    .zip(&self.direct)
                    .zip(&self.windows.direct)
                {
                    *sum += weight * sample;
                }
            }
        }

        // A completed hop is dry only if every overlapping frame was identity.
        self.recent_wet_frames = ((self.recent_wet_frames << 1)
            | usize::from(!self.processor.is_identity()))
            & ((1 << (M / H)) - 1);
        self.ready_identity = self.recent_wet_frames == 0;

        // Retire the completed hop. It becomes readable at the next sample.
        if time.finalized().start >= 0 {
            self.ready.copy_from_slice(&self.overlap[..H]);
        }
        self.overlap.copy_within(H.., 0);
        self.overlap[M - H..].fill(0.0);
    }
}
