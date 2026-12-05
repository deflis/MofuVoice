"""Synthetic regression checks for the evaluation DSP and its binary interface."""
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest

import numpy as np

from offline_dsp import FFT_SIZE, downsample, real_magnitudes


class DownsampleTests(unittest.TestCase):
    def test_short_and_odd_lengths_keep_sample_zero(self):
        for factor in (2, 3):
            for length in (1, 5, 17):
                with self.subTest(factor=factor, length=length):
                    impulse = np.zeros(length)
                    impulse[0] = 1
                    output = downsample(impulse, factor)
                    self.assertEqual(len(output), (length + factor - 1) // factor)
                    self.assertAlmostEqual(output[0], 1 / factor, delta=0.001)
                    np.testing.assert_allclose(output[1:], 0, atol=1e-15)

    def test_preserves_passband_phase_and_rejects_aliases(self):
        samples = np.arange(4097)
        for factor in (2, 3):
            with self.subTest(factor=factor):
                tone = np.sin(2 * np.pi * 0.02 * samples)
                low = downsample(tone, factor)
                high = downsample(np.sin(2 * np.pi * 0.4 * samples), factor)
                np.testing.assert_allclose(low[10:-10], tone[::factor][10:-10], atol=0.002)
                self.assertLess(np.max(np.abs(high[10:-10])), 0.002)

    def test_rejects_invalid_input(self):
        for samples, factor in ((np.zeros(4), 4), (np.zeros((4, 2)), 2), (np.zeros(0), 2)):
            with self.subTest(shape=samples.shape, factor=factor), self.assertRaises(ValueError):
                downsample(samples, factor)


class SpectrumTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        temp = TemporaryDirectory()
        cls.addClassCleanup(temp.cleanup)
        cls.helper = Path(temp.name) / ("spectrum.exe" if sys.platform == "win32" else "spectrum")
        subprocess.run(
            ["rustc", "--edition=2021", "-C", "opt-level=3",
             str(Path(__file__).with_name("spectrum.rs")), "-o", str(cls.helper)],
            check=True,
        )

    def test_bin_order_and_magnitude_for_multiple_frames(self):
        t = np.arange(FFT_SIZE)
        impulse = np.zeros(FFT_SIZE)
        impulse[1] = 1
        actual = real_magnitudes(
            self.helper, np.stack((impulse, np.ones(FFT_SIZE), np.sin(2 * np.pi * 7 * t / FFT_SIZE),
                                   (-1.0) ** t)),
        )
        expected = np.zeros((4, FFT_SIZE // 2 + 1))
        expected[0] = 1
        expected[1, 0] = FFT_SIZE
        expected[2, 7] = FFT_SIZE / 2
        expected[3, -1] = FFT_SIZE
        np.testing.assert_allclose(actual, expected, atol=1e-9)

    def test_rejects_partial_frame(self):
        result = subprocess.run([str(self.helper)], input=b"\0" * (8 * FFT_SIZE - 1),
                                capture_output=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, b"")


if __name__ == "__main__":
    unittest.main()
