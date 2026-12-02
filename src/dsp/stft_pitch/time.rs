use super::api::{H, K, M, N};

pub(crate) const FFT_ORIGIN: usize = N - M / 2;

/// Absolute stream samples, with signed offsets for zero-padded startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameTime {
    pub(crate) end: i64,
}

impl FrameTime {
    pub(crate) const fn analysis_start(self) -> i64 {
        self.end - N as i64
    }

    pub(crate) const fn origin(self) -> i64 {
        self.end - (M / 2) as i64
    }

    pub(crate) const fn synthesis_start(self) -> i64 {
        self.end - M as i64
    }

    pub(crate) fn finalized(self) -> std::ops::Range<i64> {
        let start = self.synthesis_start();
        start..start + H as i64
    }
}

/// Wrap relative to the origin on the full K-point FFT grid.
pub(crate) const fn fft_index(n: usize) -> usize {
    (n + K - FFT_ORIGIN) % K
}

/// Pull a returning synthesis phase toward the current input by at most
/// 0.2 radians per hop. Once acquired, the caller can follow input exactly.
pub(super) fn resync_phase(output: f64, input: f64) -> (f64, bool) {
    use crate::dsp::phase::wrap;
    let error = wrap(input - output);
    if error.abs() <= 0.2 {
        (input, true)
    } else {
        (wrap(output + error.clamp(-0.2, 0.2)), false)
    }
}
