"""Regression checks for corpus verification and evaluation settings."""
import hashlib
import io
from pathlib import Path
import struct
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
import wave

import numpy as np
from scipy.signal import sosfilt

from compare import settings
import corpus
from evaluate import pitch_track, ratio_errors, round_trip
from formants import FORMANTS, formant_errors, summarize_formant, track_formants
from report import aggregate


class CorpusTests(unittest.TestCase):
    def test_extensible_pcm_requires_consistent_extension_size(self):
        pcm_guid = bytes.fromhex("0100000000001000800000aa00389b71")
        for extension_size in (0, 22, 65535):
            with self.subTest(extension_size=extension_size):
                fmt = struct.pack("<HHIIHHHHI16s", 0xFFFE, 1, corpus.RATE, corpus.RATE * 2,
                                  2, 16, extension_size, 16, 4, pcm_guid)
                body = b"WAVEfmt " + struct.pack("<I", len(fmt)) + fmt + b"data\x02\x00\x00\x00\x01\x00"
                wav = b"RIFF" + struct.pack("<I", len(body)) + body
                if extension_size == 22:
                    self.assertEqual(corpus.read_pcm_bytes(wav, "extensible PCM"), b"\x01\x00")
                else:
                    with self.assertRaisesRegex(ValueError, "extensible PCM format size"):
                        corpus.read_pcm_bytes(wav, "extensible PCM")

    def test_non_pcm16_bits_and_odd_data_are_rejected(self):
        buffer = io.BytesIO()
        with wave.open(buffer, "wb") as output:
            output.setparams((1, 2, corpus.RATE, 0, "NONE", "not compressed"))
            output.writeframes(b"\x00" * 4)
        wav = buffer.getvalue()
        with self.assertRaisesRegex(ValueError, "16-bit PCM"):
            corpus.read_pcm_bytes(wav[:34] + b"\x0f\x00" + wav[36:], "15-bit fixture")
        with self.assertRaisesRegex(ValueError, "16-bit PCM"):
            corpus.read_pcm_bytes(wav[:32] + b"\x04\x00" + wav[34:], "wrong block alignment")
        odd = (wav[:4] + (len(wav) - 6).to_bytes(4, "little") + wav[8:40]
               + b"\x05\x00\x00\x00" + b"\x00" * 6)
        with self.assertRaisesRegex(ValueError, "Unaligned PCM"):
            corpus.read_pcm_bytes(odd, "odd data fixture")
        duplicate = wav + wav[36:]
        duplicate = duplicate[:4] + (len(duplicate) - 8).to_bytes(4, "little") + duplicate[8:]
        with self.assertRaisesRegex(ValueError, "Duplicate data"):
            corpus.read_pcm_bytes(duplicate, "duplicate data fixture")

    def test_manifest_whitespace_and_missing_clip(self):
        manifest = corpus.MANIFEST.read_text(encoding="utf-8")
        with TemporaryDirectory() as directory:
            path = Path(directory) / "MANIFEST.md"
            with patch.object(corpus, "MANIFEST", path):
                path.write_text(manifest.replace("| racitation002.wav", "|  racitation002.wav"),
                                encoding="utf-8")
                self.assertEqual(len(corpus.entries()), 12)
                path.write_text("\n".join(line for line in manifest.splitlines()
                                          if not line.startswith("| racitation002.wav")),
                                encoding="utf-8")
                with self.assertRaisesRegex(ValueError, "four unique WAVs"):
                    corpus.entries()

    def test_custom_corpus_order_and_content_fingerprint(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            for name in ("日本語.wav", "A.WAV"):
                with wave.open(str(root / name), "wb") as output:
                    output.setparams((1, 2, corpus.RATE, 0, "NONE", "not compressed"))
                    output.writeframes(b"\x01\x00" * corpus.MIN_EVALUATION_FRAMES)
            clips, metadata = corpus.load_corpus(root)
            self.assertEqual([clip.source.name for clip in clips], ["A.WAV", "日本語.wav"])
            self.assertEqual([clip.output_id for clip in clips], ["0001", "0002"])
            data = clips[0].source.read_bytes()
            pcm = clips[0].read()
            row = {"samples": len(pcm) // 2, "output_pcm_sha256": hashlib.sha256(pcm).hexdigest()}
            clips[0].source.write_bytes(data[:-2] + b"\x02\x00")
            with self.assertRaisesRegex(ValueError, "Scored WAV PCM hash mismatch"):
                corpus.read_scored_pcm(clips[0].source, row, True)
            with self.assertRaisesRegex(ValueError, "Scored WAV PCM hash mismatch"):
                corpus.read_scored_pcm(clips[0].source, {"samples": row["samples"]}, True)
            with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
                clips[0].read()
            self.assertNotEqual(metadata, corpus.load_corpus(root)[1])
            broken = data[:4] + (len(data) + 100).to_bytes(4, "little") + data[8:]
            with self.assertRaisesRegex(ValueError, "truncated RIFF"):
                corpus.converted_wav(broken)


class ScoringTests(unittest.TestCase):
    def test_formant_shift_at_fixed_pitch(self):
        resonances = np.array([500, 1500, 2500, 3500, 4500])
        excitation = np.zeros(corpus.RATE)
        excitation[::corpus.RATE // 100] = 1
        radius = np.exp(-np.pi * 80 / corpus.RATE)

        def vowel(ratio):
            poles = -2 * radius * np.cos(2 * np.pi * resonances * ratio / corpus.RATE)
            sections = [[1, 0, 0, 1, pole, radius ** 2] for pole in poles]
            return sosfilt(sections, excitation)

        original = vowel(1)
        times, pitch = pitch_track(original)
        times = times[pitch > 0]
        self.assertGreater(len(times), 50)
        reference = track_formants(original, times, 5000)
        np.testing.assert_allclose(np.median(reference, axis=1), resonances[:3], atol=75)
        for target in (-3, 0, 3, 12):
            with self.subTest(target=target):
                ratio = 2 ** (target / 12)
                shifted = track_formants(vowel(ratio), times, 5000 * ratio)
                scores = formant_errors(reference, shifted, np.ones(len(times), dtype=bool), target)
                for band in FORMANTS:
                    available, paired, achieved, rmse = summarize_formant([scores[band]])
                    self.assertEqual(available, len(times))
                    self.assertEqual(paired, available)
                    self.assertAlmostEqual(achieved, 100 * target, delta=100)
                    self.assertLess(rmse, 100)

    def test_formant_missing_frames_are_not_counted_as_zero_shift(self):
        reference = np.array([[500., 500., np.nan]] * 3)
        output = np.array([[550., 550., 550.]] * 3)
        scores = formant_errors(reference, output, np.array([False, False, True]), 3)
        for band in FORMANTS:
            self.assertEqual(summarize_formant([scores[band]]), (2, 0, None, None))

    def test_octave_target_above_reference_band(self):
        time = np.arange(corpus.RATE) / corpus.RATE

        def harmonics(frequency):
            return sum(np.sin(2 * np.pi * frequency * h * time) / h for h in range(1, 7))

        reference = pitch_track(harmonics(340))
        scores = ratio_errors(reference, harmonics(680), 12)
        self.assertGreater(scores["ref_voiced"], 0)
        self.assertEqual(scores["ref_voiced"], scores["both_voiced"])
        self.assertLess(scores["rmse_cents"], 5)

    def test_semantically_identical_cli_settings(self):
        self.assertEqual(
            settings(["phase-locked", "--output=a", "--formant-shift=3"]),
            settings(["phase-locked", "--output", "b", "--formant-shift", "3"]),
        )
        self.assertNotEqual(
            settings(["phase-locked", "--output=a", "--formant-shift=3"]),
            settings(["phase-locked", "--output=b"]),
        )

    def test_si_sdr_missing_for_silent_output(self):
        reference = np.sin(2 * np.pi * 160 * np.arange(corpus.RATE) / corpus.RATE)
        scores = round_trip(reference, np.zeros_like(reference))
        self.assertEqual(scores["sdr_db"], 0)
        self.assertIsNone(scores["si_sdr_db"])
        self.assertEqual(aggregate([scores], "si_sdr_db"), "— (0/1)")


if __name__ == "__main__":
    unittest.main()
