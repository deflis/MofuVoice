use crate::dsp::{complex::Complex, fft::Fft};

use super::time::{fft_index, FrameTime};

pub(crate) const SAMPLE_RATE: u32 = 48_000;
pub(crate) const N: usize = 2048;
pub(crate) const NM: usize = 1024;
pub(crate) const K: usize = 4096;
pub(crate) const M: usize = 512;
pub(crate) const H: usize = 128;
pub(crate) const BINS: usize = K / 2 + 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShortWindow {
    Samples256,
    Samples512,
}

impl ShortWindow {
    pub(crate) const fn len(self) -> usize {
        match self {
            Self::Samples256 => 256,
            Self::Samples512 => 512,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    UnsupportedSampleRate(u32),
    BlockLengthMismatch { input: usize, output: usize },
    SampleTimeOverflow,
    InvalidParameter(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::UnsupportedSampleRate(rate) => {
                write!(
                    f,
                    "asymmetric STFT requires {SAMPLE_RATE} Hz, received {rate} Hz"
                )
            }
            Self::BlockLengthMismatch { input, output } => {
                write!(
                    f,
                    "input has {input} samples and output has {output} samples"
                )
            }
            Self::SampleTimeOverflow => {
                f.write_str("asymmetric STFT absolute sample time overflow")
            }
            Self::InvalidParameter(name) => write!(f, "invalid asymmetric STFT parameter: {name}"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IdentityMode {
    DelayedDry,
    ForcedWola,
}

/// The input history ends at time.end, exclusive, and is zero padded at startup.
#[derive(Clone, Copy)]
pub(crate) struct Frame<'a> {
    pub(crate) time: FrameTime,
    pub(crate) samples: &'a [f64; N],
    pub(crate) analysis_window: &'a [f64; N],
    pub(crate) amplitude_centroid: f64,
    pub(crate) energy_centroid: f64,
    pub(crate) short_window: ShortWindow,
}

/// Called once per hop. Implementations own their analysis and synthesis state.
pub(crate) trait FrameProcessor {
    fn push_sample(&mut self) {}

    fn is_identity(&self) -> bool {
        false
    }

    fn render(&mut self, frame: Frame<'_>, output: Render<'_>) -> Synthesis;
}

pub(crate) struct Render<'a> {
    pub(super) fft: &'a Fft,
    pub(super) spectrum: &'a mut [Complex; K],
    pub(super) direct: &'a mut [f64; M],
}

/// Identifies which of the engine-owned buffers has been prepared.
pub(crate) struct Synthesis(pub(super) Domain);

pub(super) enum Domain {
    Spectral,
    Direct,
}

impl Render<'_> {
    pub(super) fn spectrum(self, fill: impl FnOnce(&mut [Complex; BINS])) -> Synthesis {
        fill((&mut self.spectrum[..BINS]).try_into().unwrap());
        Synthesis(Domain::Spectral)
    }

    /// Edit the long-window spectrum in place. Bins are DC through Nyquist,
    /// with phase referenced to frame.time.origin(). The engine handles
    /// Hermitian completion, inverse FFT and the asymmetric synthesis window.
    pub(crate) fn spectral(
        self,
        frame: Frame<'_>,
        edit: impl FnOnce(&mut [Complex; BINS]),
    ) -> Synthesis {
        self.spectrum.fill(Complex::default());
        for (n, (&sample, &weight)) in frame.samples.iter().zip(frame.analysis_window).enumerate() {
            self.spectrum[fft_index(n)].re = sample * weight;
        }
        self.fft.forward(self.spectrum);
        edit((&mut self.spectrum[..BINS]).try_into().unwrap());
        Synthesis(Domain::Spectral)
    }

    /// Write unwindowed samples for [frame.time.synthesis_start(), frame.time.end).
    /// The engine applies the normalized overlap weights. No FFT is invoked.
    pub(crate) fn direct(self, fill: impl FnOnce(&mut [f64; M])) -> Synthesis {
        self.direct.fill(0.0);
        fill(self.direct);
        Synthesis(Domain::Direct)
    }
}

pub(crate) struct Identity;

impl FrameProcessor for Identity {
    fn render(&mut self, frame: Frame<'_>, output: Render<'_>) -> Synthesis {
        output.spectral(frame, |_| {})
    }
}
