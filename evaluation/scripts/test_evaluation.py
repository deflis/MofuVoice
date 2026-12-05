"""Regression checks for corpus verification and evaluation settings."""
from contextlib import redirect_stderr
import hashlib
import io
import json
from pathlib import Path
import struct
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
import wave

import numpy as np
from scipy.signal import lfilter, sosfilt

from compare import compare, settings
import corpus
import evaluate
from evaluate import aligned_pitch, pitch_track, ratio_errors, round_trip
from formants import DEFAULT_CEILING, FORMANTS, MAX_CEILING, FormantScorer, formant_errors, summarize_formant, track_formants
import listening
from report import aggregate, formant_table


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
    def test_formant_identity_at_nonzero_target(self):
        samples = np.zeros(corpus.RATE)
        samples[::corpus.RATE // 100] = 0.5
        reference = pitch_track(samples)
        voiced = reference[1] > 0
        self.assertGreater(voiced.sum(), 50)
        scorer = FormantScorer(samples, reference[0][voiced], DEFAULT_CEILING)
        output_voiced = aligned_pitch(reference, samples)[voiced] > 0
        for target in (-12, -3, 3, 12):
            scores = scorer.score(samples.copy(), output_voiced, target)
            for band in FORMANTS:
                available, paired, achieved, rmse = summarize_formant([scores[band]])
                self.assertEqual(available, voiced.sum())
                self.assertEqual(paired, available)
                self.assertEqual(achieved, 0)
                self.assertEqual(rmse, abs(target) * 100)

    def test_formant_shift_at_fixed_pitch(self):
        resonances = np.array([500, 1500, 2500, 3500, 4500])
        excitation = np.zeros(corpus.RATE)
        excitation[::corpus.RATE // 100] = 1
        radius = np.exp(-np.pi * 80 / corpus.RATE)

        def vowel(source, ratio):
            poles = -2 * radius * np.cos(2 * np.pi * resonances * ratio / corpus.RATE)
            sections = [[1, 0, 0, 1, pole, radius ** 2] for pole in poles]
            return sosfilt(sections, source)

        # Leave room for all five resonances at +12 in the wide-band control.
        # The same low-pass source tilt (40 Hz corner) is used at every shift.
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
            scorer = FormantScorer(original, times, ceiling)
            for target in targets:
                with self.subTest(ceiling=ceiling, target=target):
                    ratio = 2 ** (target / 12)
                    shifted = vowel(source, ratio)
                    output_pitch = aligned_pitch(reference, shifted)[voiced]
                    np.testing.assert_allclose(output_pitch, 100, atol=1)
                    tracks = track_formants(shifted, times, ceiling)
                    np.testing.assert_allclose(np.median(tracks, axis=1), resonances[:3] * ratio, atol=atol_hz)
                    scores = scorer.score(shifted, output_pitch > 0, target)
                    for band in FORMANTS:
                        available, paired, _, rmse = summarize_formant([scores[band]])
                        self.assertEqual(available, len(times))
                        self.assertEqual(paired, available)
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


class EvaluationCliTests(unittest.TestCase):
    def test_bad_formant_ceiling_fails_before_loading_corpus(self):
        for ceiling in ("80", "nan", "inf", "24001"):
            argv = ["evaluate.py", "stft-asym", "--output", "unused", "--measure-formants",
                    "--formant-ceiling", ceiling]
            with self.subTest(ceiling=ceiling), patch.object(evaluate.sys, "argv", argv), \
                    patch.object(evaluate, "load_corpus") as load, redirect_stderr(io.StringIO()) as stderr:
                with self.assertRaises(SystemExit) as error:
                    evaluate.main()
                self.assertEqual(error.exception.code, 2)
                self.assertIn("--formant-ceiling must be between 200 and 24000 Hz", stderr.getvalue())
                load.assert_not_called()

    def test_evaluation_parser_preserves_formant_defaults(self):
        parsed = evaluate.evaluation_parser().parse_args(["phase-locked", "--output", "out"])
        self.assertEqual(parsed.formant_shift, 0)
        self.assertEqual(parsed.formant_ceiling, DEFAULT_CEILING)

    def test_prepare_tools_builds_reuses_and_rebuilds_single_binary(self):
        with TemporaryDirectory() as directory:
            tools = Path(directory) / "tools"
            tool = evaluate.tool_binary(tools)
            stamp = {"git": "111111", "source_changes_sha256": "abc", "cargo_lock_sha256": "def", "rustc": "rustc 1"}

            def fake_compile(path):
                path.mkdir(parents=True, exist_ok=True)
                tool.write_bytes(b"mofu-eval")
                (path / "tools.json").write_text(json.dumps(stamp), encoding="utf-8")
                return str(tool)

            argv = ["evaluate.py", "--prepare-tools", "--tools-dir", str(tools)]
            with patch.object(evaluate.sys, "argv", argv), \
                    patch.object(evaluate, "tools_stamp", return_value=stamp), \
                    patch.object(evaluate, "compile_tools", side_effect=fake_compile) as compile_tools, \
                    patch.object(evaluate.sys, "stdout", io.StringIO()) as stdout:
                evaluate.main()
            compile_tools.assert_called_once_with(tools.resolve())
            self.assertIn(str(tool.resolve()), stdout.getvalue())

            # Fresh binary is reused without recompiling.
            with patch.object(evaluate.sys, "argv", argv), \
                    patch.object(evaluate, "tools_stamp", return_value=stamp), \
                    patch.object(evaluate, "compile_tools", side_effect=fake_compile) as compile_tools, \
                    patch.object(evaluate.sys, "stdout", io.StringIO()) as stdout:
                evaluate.main()
            compile_tools.assert_not_called()
            self.assertIn(str(tool.resolve()), stdout.getvalue())

            # --rebuild-tools forces a rebuild even when fresh.
            rebuild_argv = [*argv, "--rebuild-tools"]
            with patch.object(evaluate.sys, "argv", rebuild_argv), \
                    patch.object(evaluate, "tools_stamp", return_value=stamp), \
                    patch.object(evaluate, "compile_tools", side_effect=fake_compile) as compile_tools, \
                    patch.object(evaluate.sys, "stdout", io.StringIO()):
                evaluate.main()
            compile_tools.assert_called_once_with(tools.resolve())

    def test_prepare_tools_rejects_run_only_flags(self):
        for extra in (
            ["phase-locked"],
            ["--output", "out"],
            ["--corpus-dir", "corpus"],
            ["--formant-shift", "0"],
            ["--formant-ceiling", str(DEFAULT_CEILING)],
            ["--measure-formants"],
            ["--utmos"],
            ["--dsp-args"],
            ["--dsp-args", "--formant", "off"],
        ):
            argv = ["evaluate.py", "--prepare-tools", *extra]
            with self.subTest(extra=extra), patch.object(evaluate.sys, "argv", argv), \
                    patch.object(evaluate, "compile_tools") as compile_tools, \
                    redirect_stderr(io.StringIO()) as stderr:
                with self.assertRaises(SystemExit) as error:
                    evaluate.main()
                self.assertEqual(error.exception.code, 2)
                self.assertIn("--prepare-tools cannot be combined", stderr.getvalue())
                compile_tools.assert_not_called()

    def test_resolve_tools_reuses_fresh_binary_and_head_change_makes_tools_stale(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            tools = root / "tools"
            run = root / "run"
            run.mkdir()
            tool = evaluate.tool_binary(tools)
            tools.mkdir()
            tool.write_bytes(b"mofu-eval")
            stamp = {"git": "111111", "source_changes_sha256": "abc", "cargo_lock_sha256": "def", "rustc": "rustc 1"}
            (tools / "tools.json").write_text(json.dumps(stamp), encoding="utf-8")
            with patch.object(evaluate, "tools_stamp", return_value=stamp), \
                    patch.object(evaluate, "compile_tools") as compile_tools:
                got = evaluate.resolve_tools(run, tools, rebuild=False)
            compile_tools.assert_not_called()
            self.assertEqual(got, str(tool.resolve()))
            record = json.loads((run / "cargo.jsonl").read_text(encoding="utf-8").splitlines()[0])
            self.assertEqual(record["reason"], "reused-tools")
            self.assertEqual(record["tool"], tool.resolve().as_posix())
            self.assertEqual(record["tool_sha256"], hashlib.sha256(b"mofu-eval").hexdigest())

            # A HEAD change invalidates the cached binary and triggers a rebuild.
            new_stamp = {**stamp, "git": "222222"}
            run_rebuilt = root / "run-rebuilt"
            run_rebuilt.mkdir()

            def fake_rebuild(path):
                tool.write_bytes(b"mofu-eval-v2")
                (path / "tools.json").write_text(json.dumps(new_stamp), encoding="utf-8")
                return str(tool)

            with patch.object(evaluate, "tools_stamp", return_value=new_stamp):
                self.assertFalse(evaluate.tools_fresh(tools))
                with patch.object(evaluate, "compile_tools", side_effect=fake_rebuild) as compile_tools:
                    got_rebuilt = evaluate.resolve_tools(run_rebuilt, tools, rebuild=False)
            compile_tools.assert_called_once_with(tools.resolve())
            self.assertEqual(got_rebuilt, str(tool.resolve()))
            rebuilt_record = json.loads((run_rebuilt / "cargo.jsonl").read_text(encoding="utf-8").splitlines()[0])
            self.assertEqual(rebuilt_record["reason"], "compiled-tools")
            self.assertEqual(rebuilt_record["tool_sha256"], hashlib.sha256(b"mofu-eval-v2").hexdigest())

    def test_compile_tools_stages_atomically_and_cleans_temps_on_failure(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            tools = root / "tools"
            built = root / "built-mofu-eval"
            built.write_bytes(b"fresh-binary")
            stamp = {"git": "abc123", "source_changes_sha256": "src", "cargo_lock_sha256": "lock", "rustc": "rustc 1"}
            cargo_json = "\n".join([
                json.dumps({"reason": "compiler-artifact", "target": {"name": "mofu_voice", "kind": ["lib"]}, "executable": None}),
                json.dumps({"reason": "compiler-artifact", "target": {"name": "mofu-eval", "kind": ["bin"]}, "executable": str(built)}),
            ])

            tools.mkdir()
            (tools / "tools.json").write_text(json.dumps({**stamp, "git": "old"}), encoding="utf-8")

            with patch.object(evaluate, "command", return_value=cargo_json), \
                    patch.object(evaluate, "tools_stamp", return_value=stamp), \
                    patch.object(evaluate.os, "replace", side_effect=OSError("simulated replace failure")):
                with self.assertRaises(OSError):
                    evaluate.compile_tools(tools)

            self.assertFalse((tools / "tools.json").exists())
            self.assertEqual(list(tools.glob("*.tmp")), [])

            with patch.object(evaluate, "command", return_value=cargo_json), \
                    patch.object(evaluate, "tools_stamp", return_value=stamp):
                result = evaluate.compile_tools(tools)

            tool = evaluate.tool_binary(tools)
            self.assertEqual(result, str(tool))
            self.assertEqual(tool.read_bytes(), b"fresh-binary")
            self.assertEqual(json.loads((tools / "tools.json").read_text(encoding="utf-8")), stamp)
            self.assertEqual(list(tools.glob("*.tmp")), [])

    def test_formant_scores_with_different_analysis_ceilings_require_rerun(self):
        old = {"formant_evaluation": {"source_ceiling_hz": 5000, "shifted_ceiling_hz": 6000}}
        with self.assertRaisesRegex(ValueError, "Rerun evaluate.py"):
            formant_table(old)
        with self.assertRaisesRegex(ValueError, "Rerun evaluate.py"):
            compare(old, old)

    def test_listening_reports_the_run_missing_pitch_zero(self):
        with TemporaryDirectory() as directory:
            run = Path(directory)
            results = {"algorithm": "stft-asym", "clips": [{"name": "clip.wav", "shift": 4}],
                       "environment": {"argv": ["stft-asym", "--output", str(run)], "scored_pcm_sha256": True}}
            (run / "results.json").write_text(json.dumps(results), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, r"missing pitch \+0 audio for clip\.wav.*--measure-formants") as err:
                listening.read_run(run, [Path("clip.wav")], (0,), {})
            self.assertIn(str(run), str(err.exception))


if __name__ == "__main__":
    unittest.main()
