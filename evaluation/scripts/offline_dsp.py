"""DSP used by the corpus converter and the reference measurements."""
from functools import cache
import subprocess

import numpy as np

FFT_SIZE = 2048


@cache
def decimation_kernel(factor):
    radius = 10 * factor
    positions = np.arange(-radius, radius + 1, dtype=np.float64)
    kaiser = np.i0(5 * np.sqrt(1 - (positions / radius) ** 2)) / np.i0(5)
    taps = np.sinc(positions / factor) * kaiser
    return taps / taps.sum()


def downsample(samples, factor):
    """Apply a centered, zero-extended low-pass FIR and keep every factor-th sample."""
    if factor not in (2, 3):
        raise ValueError(f"Unsupported decimation factor: {factor}")
    if samples.ndim != 1 or not samples.size:
        raise ValueError("Expected nonempty mono audio for decimation")
    taps = decimation_kernel(factor)
    radius = len(taps) // 2
    padded = np.pad(samples, radius)
    output = np.zeros((len(samples) + factor - 1) // factor)
    for offset, coefficient in enumerate(taps):
        output += coefficient * padded[offset:offset + len(samples):factor]
    return output


def real_magnitudes(spectrum, frames):
    """Run the shared Rust FFT on a batch of already-windowed frames."""
    if frames.ndim != 2 or frames.shape[1] != FFT_SIZE or not len(frames):
        raise ValueError(f"Expected nonempty frames of {FFT_SIZE} samples")
    result = subprocess.run(
        [str(spectrum)], input=frames.astype("<f8", copy=False).tobytes(),
        stdout=subprocess.PIPE, check=True,
    )
    bins = FFT_SIZE // 2 + 1
    if len(result.stdout) != len(frames) * bins * 8:
        raise ValueError("Unexpected output length from spectrum helper")
    return np.frombuffer(result.stdout, dtype="<f8").reshape(len(frames), bins)
