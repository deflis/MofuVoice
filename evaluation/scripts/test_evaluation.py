"""Regression checks for corpus verification and generic scoring/listening tools."""
from contextlib import nullcontext, redirect_stderr
import hashlib
import io
import json
from pathlib import Path
import struct
import sys
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch
import warnings
import wave

import numpy as np
from scipy.signal import lfilter, sosfilt

import corpus
import listening
import score
from score import (
    DEFAULT_CEILING,
    FORMANTS,
    MAX_CEILING,
    aligned_pitch,
    formant_errors,
    pitch_track,
    round_trip,
    score_formants,
    score_roundtrip,
    track_formants,
)


def write_wav(path, samples):
    pcm = np.asarray(samples, dtype="<i2").tobytes()
    with wave.open(str(path), "wb") as output:
        output.setparams((1, 2, corpus.RATE, 0, "NONE", "not compressed"))
        output.writeframes(pcm)
    return path


def sine_wav(path, frequency=220.0, frames=corpus.MIN_EVALUATION_FRAMES, amplitude=8000):
    time_axis = np.arange(frames) / corpus.RATE
    samples = np.rint(amplitude * np.sin(2 * np.pi * frequency * time_axis))
    return write_wav(path, samples), samples


def run_module(module, *argv):
    with patch.object(sys, "argv", [module.__name__, *map(str, argv)]), \
            patch.object(sys, "stdout", io.StringIO()) as stdout, redirect_stderr(io.StringIO()) as stderr:
        try:
            module.main()
            return 0, stdout.getvalue(), stderr.getvalue()
        except SystemExit as error:
            return error.code, stdout.getvalue(), stderr.getvalue()


def fake_torch(hub_dir, load):
    hub = SimpleNamespace(set_dir=lambda path: None, get_dir=lambda: str(hub_dir), load=load)
    return SimpleNamespace(set_num_threads=lambda count: None, hub=hub,
                           from_numpy=lambda array: array, inference_mode=nullcontext)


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
            clips[0].source.write_bytes(data[:-2] + b"\x02\x00")
            with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
                clips[0].read()
            self.assertNotEqual(metadata, corpus.load_corpus(root)[1])
            broken = data[:4] + (len(data) + 100).to_bytes(4, "little") + data[8:]
            with self.assertRaisesRegex(ValueError, "truncated RIFF"):
                corpus.converted_wav(broken)

    def test_custom_corpus_sorts_by_name_regardless_of_directory_order(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            for name in ("b.wav", "C.wav", "a.wav"):
                write_wav(root / name, np.ones(corpus.MIN_EVALUATION_FRAMES))
            listed = {path.name: path for path in root.iterdir()}
            unsorted = [listed["b.wav"], listed["a.wav"], listed["C.wav"]]
            with patch.object(Path, "iterdir", lambda self: iter(unsorted)):
                clips, _ = corpus.load_corpus(root)
            self.assertEqual([clip.source.name for clip in clips], ["C.wav", "a.wav", "b.wav"])
            self.assertEqual([clip.output_id for clip in clips], ["0001", "0002", "0003"])

    def test_manifest_fingerprint_covers_selected_rows_only(self):
        manifest = corpus.MANIFEST.read_text(encoding="utf-8")
        _, _, digest = corpus.parse_entries(manifest)[0]
        with TemporaryDirectory() as directory:
            path = Path(directory) / "MANIFEST.md"

            def metadata(text):
                path.write_text(text, encoding="utf-8")
                return corpus.load_corpus(None)[1]

            with patch.object(corpus, "MANIFEST", path):
                original = metadata(manifest)
                self.assertEqual(list(original), ["manifest_entries_sha256"])
                edited = "Extra prose.\n\n" + manifest.replace("| racitation002.wav", "|  racitation002.wav")
                self.assertEqual(metadata(edited), original)
                changed = digest[:-1] + ("1" if digest[-1] == "0" else "0")
                self.assertNotEqual(metadata(manifest.replace(digest, changed)), original)


class ScoringTests(unittest.TestCase):
    def test_formant_identity_at_nonzero_target(self):
        samples = np.zeros(corpus.RATE)
        samples[::corpus.RATE // 100] = 0.5
        reference = pitch_track(samples)
        voiced = reference[1] > 0
        self.assertGreater(voiced.sum(), 50)
        times = reference[0][voiced]
        baseline = track_formants(samples, times, DEFAULT_CEILING)
        output_voiced = aligned_pitch(reference, samples)[voiced] > 0
        for target in (-12, -3, 3, 12):
            scores = formant_errors(baseline, baseline, output_voiced, target)
            for band in FORMANTS:
                self.assertEqual(scores[band]["reference_frames"], voiced.sum())
                self.assertEqual(scores[band]["paired_frames"], voiced.sum())
                self.assertEqual(scores[band]["mean_shift_cents"], 0)
                self.assertEqual(scores[band]["rmse_cents"], abs(target) * 100)

    def test_formant_shift_at_fixed_pitch(self):
        resonances = np.array([500, 1500, 2500, 3500, 4500])
        excitation = np.zeros(corpus.RATE)
        excitation[::corpus.RATE // 100] = 1
        radius = np.exp(-np.pi * 80 / corpus.RATE)

        def vowel(source, ratio):
            poles = -2 * radius * np.cos(2 * np.pi * resonances * ratio / corpus.RATE)
            sections = [[1, 0, 0, 1, pole, radius ** 2] for pole in poles]
            return sosfilt(sections, source)

        tilted = lfilter([1], [1, -np.exp(-2 * np.pi * 40 / corpus.RATE)], excitation)
        for source, ceiling, targets, atol_hz in (
            (excitation, DEFAULT_CEILING, (-3, 0, 3), 100),
            (tilted, MAX_CEILING, range(-12, 13, 3), 20),
        ):
            original = vowel(source, 1)
            reference = pitch_track(original)
            voiced = reference[1] > 0
            times = reference[0][voiced]
            self.assertGreater(len(times), 50)
            baseline = track_formants(original, times, ceiling)
            for target in targets:
                with self.subTest(ceiling=ceiling, target=target):
                    ratio = 2 ** (target / 12)
                    shifted = vowel(source, ratio)
                    output_pitch = aligned_pitch(reference, shifted)[voiced]
                    np.testing.assert_allclose(output_pitch, 100, atol=1)
                    tracks = track_formants(shifted, times, ceiling)
                    np.testing.assert_allclose(np.median(tracks, axis=1), resonances[:3] * ratio, atol=atol_hz)
                    scores = formant_errors(baseline, tracks, output_pitch > 0, target)
                    for band in FORMANTS:
                        self.assertEqual(scores[band]["reference_frames"], len(times))
                        self.assertEqual(scores[band]["paired_frames"], len(times))
                        self.assertLess(scores[band]["rmse_cents"], 100)

    def test_formant_missing_frames_are_not_counted_as_zero_shift(self):
        reference = np.array([[500., 500., np.nan]] * 3)
        output = np.array([[550., 550., 550.]] * 3)
        scores = formant_errors(reference, output, np.array([False, False, True]), 3)
        for band in FORMANTS:
            self.assertEqual(scores[band]["reference_frames"], 2)
            self.assertEqual(scores[band]["paired_frames"], 0)
            self.assertIsNone(scores[band]["mean_shift_cents"])
            self.assertIsNone(scores[band]["rmse_cents"])

    def test_octave_target_above_reference_band(self):
        time = np.arange(corpus.RATE) / corpus.RATE

        def harmonics(frequency):
            return sum(np.sin(2 * np.pi * frequency * h * time) / h for h in range(1, 7))

        reference = pitch_track(harmonics(340))
        scores = score.pitch_errors(reference[1], aligned_pitch(reference, harmonics(680)),
                                    len(harmonics(680)), 12)
        self.assertGreater(scores["ref_voiced"], 0)
        self.assertEqual(scores["ref_voiced"], scores["both_voiced"])
        self.assertLess(scores["rmse_cents"], 5)

    def test_si_sdr_missing_for_silent_output(self):
        reference = np.sin(2 * np.pi * 160 * np.arange(corpus.RATE) / corpus.RATE)
        scores = round_trip(reference, np.zeros_like(reference))
        self.assertEqual(scores["snr_db"], 0)
        self.assertIsNone(scores["si_sdr_db"])

    def test_snr_and_si_sdr_follow_documented_formulas(self):
        time_axis = np.arange(corpus.RATE) / corpus.RATE
        reference = np.sin(2 * np.pi * 160 * time_axis)
        noise = 0.1 * np.sin(2 * np.pi * 1234 * time_axis)
        scores = round_trip(reference, 0.5 * reference + noise)
        ref, out = reference[score.EDGE:-score.EDGE], (0.5 * reference + noise)[score.EDGE:-score.EDGE]
        self.assertAlmostEqual(scores["snr_db"], 10 * np.log10(np.sum(ref ** 2) / np.sum((ref - out) ** 2)))
        r, y = ref - ref.mean(), out - out.mean()
        target = r * np.dot(y, r) / np.dot(r, r)
        self.assertAlmostEqual(scores["si_sdr_db"], 10 * np.log10(np.sum(target ** 2) / np.sum((y - target) ** 2)))

    def test_stoi_and_pesq_row_failures_are_fatal(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            ref, _ = sine_wav(root / "ref.wav")
            out, _ = sine_wav(root / "out.wav", frequency=330)
            with patch.object(score, "pesq", None):
                with patch.object(score, "stoi", side_effect=ValueError("too short")), \
                        self.assertRaisesRegex(RuntimeError, r"STOI failed.*too short"):
                    score_roundtrip(ref, out)
                with patch.object(score, "stoi", return_value=float("nan")), \
                        self.assertRaisesRegex(ValueError, "Non-finite STOI score nan"):
                    score_roundtrip(ref, out)

                def warning_stoi(*args):
                    warnings.warn("invalid value encountered", RuntimeWarning)
                    return 0.5

                with patch.object(score, "stoi", side_effect=warning_stoi), \
                        self.assertRaisesRegex(RuntimeError, "STOI failed.*invalid value encountered"):
                    score_roundtrip(ref, out)
                with patch.object(score, "stoi", return_value=0.75):
                    scored = score_roundtrip(ref, out)
                self.assertEqual(scored["stoi"], 0.75)
                self.assertIsNone(scored["pesq"])
            with patch.object(score, "stoi", return_value=0.75), \
                    patch.object(score, "pesq", Mock(side_effect=RuntimeError("No utterances detected"))), \
                    self.assertRaisesRegex(RuntimeError, "PESQ failed.*No utterances detected"):
                score_roundtrip(ref, out)

    def test_non_finite_utmos_prediction_is_fatal(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            wav, _ = sine_wav(root / "clip.wav")
            model = Mock(return_value=SimpleNamespace(item=lambda: float("nan")))
            with patch.object(score, "load_utmos", return_value=(model, "weights")), \
                    patch.dict(sys.modules, {"torch": fake_torch(root, Mock())}), \
                    self.assertRaisesRegex(ValueError, "Non-finite UTMOS prediction nan"):
                score.score_utmos([wav])

    def test_score_cli_f0_and_harmonic(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            ref, _ = sine_wav(root / "ref.wav", frequency=160)
            out, _ = sine_wav(root / "out.wav", frequency=160 * 2 ** (7 / 12))
            code, stdout, _ = run_module(score, "f0", ref, out, "--target-pitch", "7")
            self.assertEqual(code, 0)
            payload = json.loads(stdout)
            self.assertEqual(payload["target_pitch"], 7)
            self.assertIn("rmse_cents", payload)
            harmonic = root / "harmonic.wav"
            meta = root / "harmonic.json"
            code, _, _ = run_module(score, "harmonic", harmonic, "--output", meta)
            self.assertEqual(code, 0)
            self.assertTrue(harmonic.is_file())
            self.assertEqual(json.loads(meta.read_text())["frequency_hz"], 160.0)

    def test_pair_wavs_by_name(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            left = root / "left"
            right = root / "right"
            left.mkdir()
            right.mkdir()
            sine_wav(left / "a.wav")
            sine_wav(left / "b.wav")
            sine_wav(right / "b.wav")
            sine_wav(right / "a.wav")
            pairs = score.pair_wavs(left, right)
            self.assertEqual([(a.name, b.name) for a, b in pairs], [("a.wav", "a.wav"), ("b.wav", "b.wav")])
            with self.assertRaisesRegex(ValueError, "Missing processed WAV"):
                score.pair_wavs(left, right / "a.wav")
            only_left = root / "only-left"
            only_right = root / "only-right"
            only_left.mkdir()
            only_right.mkdir()
            sine_wav(only_left / "utterance1.wav")
            sine_wav(only_right / "utterance2.wav")
            with self.assertRaisesRegex(ValueError, "Missing processed WAV for utterance1.wav"):
                score.pair_wavs(only_left, only_right)
            # Explicit files may still differ in name.
            pairs = score.pair_wavs(only_left / "utterance1.wav", only_right / "utterance2.wav")
            self.assertEqual([(a.name, b.name) for a, b in pairs], [("utterance1.wav", "utterance2.wav")])
            sine_wav(right / "extra.wav")
            with self.assertRaisesRegex(ValueError, "Extra processed WAV without reference"):
                score.pair_wavs(left, right)

    def test_score_pairs_directory_shape_and_json_output(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            left = root / "left"
            right = root / "right"
            left.mkdir()
            right.mkdir()
            ref, _ = sine_wav(left / "a.wav", frequency=160)
            out, _ = sine_wav(right / "a.wav", frequency=160 * 2 ** (7 / 12))
            payload = score.score_pairs(left, right, lambda a, b: score.score_f0(a, b, 7))
            self.assertIn("pairs", payload)
            self.assertEqual(len(payload["pairs"]), 1)
            single = score.score_pairs(ref, out, lambda a, b: score.score_f0(a, b, 7))
            self.assertNotIn("pairs", single)
            self.assertEqual(single["target_pitch"], 7)

            nested = root / "out" / "scores" / "f0.json"
            score.prepare_json_output(nested)
            self.assertTrue(nested.parent.is_dir())
            score.dump_json(single, nested)
            self.assertTrue(nested.is_file())
            with self.assertRaisesRegex(FileExistsError, "Refusing to overwrite"):
                score.prepare_json_output(nested)

    def test_round_trip_rejects_short_wav(self):
        short = np.zeros(corpus.MIN_EVALUATION_FRAMES - 1)
        with self.assertRaisesRegex(ValueError, f"Expected at least {corpus.MIN_EVALUATION_FRAMES} frames"):
            round_trip(short, short)

    def test_lock_wait_message_goes_to_stderr(self):
        with TemporaryDirectory() as directory, \
                patch.object(score.sys, "stderr", io.StringIO()) as stderr, \
                patch.object(score, "try_lock", side_effect=[False, True]):
            with score.exclusive_lock(Path(directory) / ".lock"):
                pass
            self.assertIn("Waiting for another process to release", stderr.getvalue())

    def test_bad_formant_ceiling_is_rejected(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            ref, _ = sine_wav(root / "ref.wav")
            out, _ = sine_wav(root / "out.wav")
            with self.assertRaisesRegex(ValueError, "ceiling must be between"):
                score_formants(ref, out, 3, 80)

    def test_utmos_checkpoint_mismatch_and_hub_failure_are_fatal(self):
        with TemporaryDirectory() as directory:
            hub = Path(directory)
            checkpoint = hub / "checkpoints" / score.UTMOS_CHECKPOINT
            checkpoint.parent.mkdir()
            checkpoint.write_bytes(b"wrong weights")
            load = Mock()
            with patch.dict(sys.modules, {"torch": fake_torch(hub, load)}), \
                    self.assertRaisesRegex(ValueError, "Delete it and rerun"):
                score.load_utmos()
            load.assert_not_called()
            sha = hashlib.sha256(b"wrong weights").hexdigest()
            load = Mock(side_effect=OSError("network down"))
            with patch.dict(sys.modules, {"torch": fake_torch(hub, load)}), \
                    patch.object(score, "UTMOS_SHA256", sha), \
                    self.assertRaisesRegex(RuntimeError, r"tarepan/SpeechMOS:.*network down"):
                score.load_utmos()

    def test_parse_probe_summary(self):
        lines = ["declared,512"]
        for offset in (0, 32, 64, 96, 128, 256, 384, 480):
            lines.append(f"impulse,{offset},500,512,0.1")
        lines.extend(["block,0,1000", "block,0,2000"])
        summary = score.parse_probe("\n".join(lines), 128)
        self.assertEqual(summary["declared_samples"], 512)
        self.assertEqual(summary["n"], 2)
        self.assertEqual(summary["mean_us"], 1.5)


class ListeningTests(unittest.TestCase):
    def test_listening_seed_is_random_by_default_and_replayable(self):
        parsed = [listening.listening_parser().parse_args(["clip.wav", "--output", "out"]).seed for _ in range(2)]
        self.assertNotEqual(parsed[0], parsed[1])
        with TemporaryDirectory() as directory:
            root = Path(directory)
            wav, _ = sine_wav(root / "clip.wav")
            keys = []
            for name, extra in (("random-1", []), ("random-2", []), ("replay-1", ["--seed", "7"]),
                                ("replay-2", ["--seed", "7"])):
                code, _, _ = run_module(listening, wav, "--output", root / name, *extra)
                self.assertEqual(code, 0)
                keys.append(json.loads((root / name / "key.json").read_text(encoding="utf-8")))
            self.assertNotEqual(keys[0]["seed"], keys[1]["seed"])
            self.assertEqual(keys[2]["seed"], 7)
            self.assertEqual(keys[2]["trials"], keys[3]["trials"])

    def assert_player(self, output, mode, labels):
        player = output / "player"
        key = json.loads((output / "key.json").read_text(encoding="utf-8"))
        page = (player / "index.html").read_text(encoding="utf-8")
        self.assertEqual(key["mode"], mode)
        self.assertFalse((output / "試聴票.md").exists())
        self.assertFalse((player / "key.json").exists())
        session = {"mode": mode, "id": key["session_id"], "trials": list(key["trials"])}
        self.assertIn(json.dumps(session), page)
        for label in labels:
            self.assertTrue((player / "001" / f"{label}.wav").is_file())
        return key

    def test_single_and_ab_players(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            left = root / "left"
            right = root / "right"
            left.mkdir()
            right.mkdir()
            sine_wav(left / "a.wav")
            sine_wav(right / "a.wav", frequency=330)
            single = root / "single"
            code, _, _ = run_module(listening, left / "a.wav", "--output", single)
            self.assertEqual(code, 0)
            key = self.assert_player(single, "single", "A")
            self.assertFalse((single / "player" / "001" / "B.wav").exists())
            self.assertEqual(key["inputs"][0]["source"], str((left / "a.wav").resolve()))

            ab = root / "ab"
            code, _, _ = run_module(listening, "--a", left, "--b", right, "--output", ab)
            self.assertEqual(code, 0)
            key = self.assert_player(ab, "ab", "AB")
            self.assertEqual({key["trials"]["001"]["labels"][label]["source"] for label in "AB"},
                             {str((left / "a.wav").resolve()), str((right / "a.wav").resolve())})

            sine_wav(right / "other.wav", frequency=440)
            ab_files = root / "ab-files"
            code, _, _ = run_module(listening, "--a", left / "a.wav", "--b", right / "other.wav", "--output", ab_files)
            self.assertEqual(code, 0)
            key = self.assert_player(ab_files, "ab", "AB")
            self.assertEqual({key["trials"]["001"]["labels"][label]["source"] for label in "AB"},
                             {str((left / "a.wav").resolve()), str((right / "other.wav").resolve())})

            mismatched = root / "mismatched"
            mismatched.mkdir()
            sine_wav(mismatched / "utterance2.wav")
            code, _, stderr = run_module(listening, "--a", left, "--b", mismatched, "--output", root / "bad-dirs")
            self.assertEqual(code, 2)
            self.assertIn("Missing matching WAV for a.wav on the B side", stderr)

            sine_wav(right / "extra.wav")
            code, _, stderr = run_module(listening, "--a", left, "--b", right, "--output", root / "extra-b")
            self.assertEqual(code, 2)
            self.assertIn("Extra WAV on the B side without a match", stderr)

    def test_ab_normalization_is_stable_across_seeds_without_ref(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            left = root / "left"
            right = root / "right"
            left.mkdir()
            right.mkdir()
            # Left has continuous energy; right is mostly silent then a burst.
            frames = corpus.MIN_EVALUATION_FRAMES
            active = np.rint(8000 * np.sin(2 * np.pi * 220 * np.arange(frames) / corpus.RATE))
            quiet = np.zeros(frames)
            quiet[-frames // 10:] = active[-frames // 10:]
            write_wav(left / "a.wav", active)
            write_wav(right / "a.wav", quiet)
            gains = []
            for seed, name in ((1, "seed-1"), (2, "seed-2")):
                code, _, _ = run_module(listening, "--a", left, "--b", right, "--seed", str(seed),
                                        "--output", root / name)
                self.assertEqual(code, 0)
                key = json.loads((root / name / "key.json").read_text(encoding="utf-8"))
                by_source = {row["source"]: row["playback_gain_db"]
                             for row in key["trials"]["001"]["labels"].values()}
                gains.append(by_source)
            self.assertEqual(gains[0], gains[1])

    def test_listening_rejects_incomplete_ab_and_missing_pairs(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            left = root / "left"
            right = root / "right"
            left.mkdir()
            right.mkdir()
            sine_wav(left / "a.wav")
            sine_wav(left / "b.wav")
            sine_wav(right / "a.wav")
            code, _, stderr = run_module(listening, "--a", left, "--output", root / "bad")
            self.assertEqual(code, 2)
            self.assertIn("both --a and --b", stderr)
            code, _, stderr = run_module(listening, "--a", left, "--b", right, "--output", root / "missing")
            self.assertEqual(code, 2)
            self.assertIn("Missing matching WAV for b.wav on the B side", stderr)

    def test_ref_directory_requires_filename_match(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            clip, _ = sine_wav(root / "utterance.wav")
            refs = root / "refs"
            refs.mkdir()
            sine_wav(refs / "unrelated.wav")
            bad_ref = root / "bad-ref-dir"
            code, _, stderr = run_module(listening, clip, "--ref", refs, "--output", bad_ref)
            self.assertEqual(code, 2)
            self.assertIn("No reference WAV matching utterance.wav", stderr)
            self.assertFalse(bad_ref.exists())
            code, _, _ = run_module(listening, clip, "--ref", refs / "unrelated.wav",
                                    "--output", root / "ok-ref-file")
            self.assertEqual(code, 0)
            self.assert_player(root / "ok-ref-file", "single", "A")
            # Same path can be reused after a failed partial run was cleaned up.
            code, _, stderr = run_module(listening, clip, "--ref", refs, "--output", bad_ref)
            self.assertEqual(code, 2)
            self.assertFalse(bad_ref.exists())


if __name__ == "__main__":
    unittest.main()
