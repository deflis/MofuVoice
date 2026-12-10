"""Regression checks for corpus verification and evaluation settings."""
from contextlib import nullcontext, redirect_stderr
import hashlib
import io
import json
from pathlib import Path
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch
import warnings
import wave

import numpy as np
from scipy.signal import lfilter, sosfilt

from compare import compare, settings
import corpus
import evaluate
from evaluate import aligned_pitch, pitch_track, ratio_errors, round_trip
from formants import DEFAULT_CEILING, FORMANTS, MAX_CEILING, FormantScorer, formant_errors, summarize_formant, track_formants
import listening
import report
from report import aggregate, formant_table

SCRIPTS = Path(__file__).resolve().parent


def write_scored_wav(path, samples):
    pcm = np.asarray(samples, dtype="<i2").tobytes()
    with wave.open(str(path), "wb") as output:
        output.setparams((1, 2, corpus.RATE, 0, "NONE", "not compressed"))
        output.writeframes(pcm)
    return {"samples": len(pcm) // 2, "output_pcm_sha256": hashlib.sha256(pcm).hexdigest()}


F0_ROW = {"samples": 100, "frames": 10, "ref_voiced": 8, "both_voiced": 8, "out_voiced": 8, "false_voiced": 0,
          "within_100_cents": 8, "octave_like_1100_1300": 0, "sum_cents": 8.0, "sum_squared_cents": 8.0,
          "rmse_cents": 1.0}


def results_fixture():
    return {
        "algorithm": "phase-locked",
        "scenarios": [{"id": "p7f3", "pitch": 7, "formant": 3}],
        "environment": {"git": "abc", "source_changes_sha256": "src", "manifest_entries_sha256": "rows",
                        "cargo_lock_sha256": "lock", "rustc": "rustc 1", "cargo": "cargo 1", "python": "3.14",
                        "packages": {}, "tracked_changes": "", "argv": ["phase-locked", "--output", "out"]},
        "clips": [{"name": "a.wav", "corpus": "ITA", "scenario": "p7f3", "shift": 7, "formant_shift": 3,
                   "audio": "single/p7f3/a/processed.wav", "trim_samples": 512, "full_scale": 0,
                   "output_pcm_sha256": "x", **F0_ROW}],
        "round_trips": [{"name": "a.wav", "corpus": "ITA", "scenario": "p7f3", "shift": 7, "formant_shift": 3,
                         "audio": "roundtrip/p7f3/a/processed.wav", "samples": 100, "trim_samples": 512,
                         "first_trim_samples": 512, "active_lsd_frames": 5, "full_scale": 0,
                         "output_pcm_sha256": "y", "lsd_db": 1.0, "lsd_to_8khz_db": 1.0,
                         "snr_db": 2.0, "si_sdr_db": 3.0, "stoi": 0.9}],
        "harmonic_control": {"p7f3": {"scenario": "p7f3", "shift": 7, "formant_shift": 3,
                                      "known_target": F0_ROW, "rendered": F0_ROW, "samples": 100,
                                      "trim_samples": 512, "full_scale": 0, "output_pcm_sha256": "z"}},
        "dry_control": {"f0": F0_ROW, "lsd_db": 0.0},
        "probes": {"p7f3": [{"block": 128, "n": 10, "declared_samples": 512,
                             "impulses": [{"offset": 0, "peak": 512, "onset": 500}]}]},
    }


def listening_corpus(root):
    directory = root / "corpus"
    directory.mkdir()
    time_axis = np.arange(corpus.MIN_EVALUATION_FRAMES) / corpus.RATE
    samples = np.rint(8000 * np.sin(2 * np.pi * 220 * time_axis))
    write_scored_wav(directory / "clip.wav", samples)
    return directory, samples, corpus.load_corpus(directory)[1]


def listening_run(root, name, samples, corpus_metadata, scenarios=("p7f3", "p10f5", "p12f4", "p12f0"),
                  measure_formants=False):
    run = root / name
    clips = []
    scenario_rows = []
    for scenario_id in scenarios:
        scenario = evaluate.ALL_KNOWN_SCENARIOS[scenario_id]
        audio = Path("single") / scenario_id / "clip.wav"
        (run / audio).parent.mkdir(parents=True)
        clips.append({"name": "clip.wav", "scenario": scenario_id, "shift": scenario.pitch,
                      "formant_shift": scenario.formant, "audio": audio.as_posix(),
                      **write_scored_wav(run / audio, samples)})
        scenario_rows.append({"id": scenario.id, "pitch": scenario.pitch, "formant": scenario.formant})
    argv = ["stft-asym", "--output", str(run)]
    if measure_formants:
        argv.append("--measure-formants")
    results = {"algorithm": "stft-asym", "scenarios": scenario_rows, "clips": clips, "round_trips": [],
               "environment": {"argv": argv, "git": "abc", "source_changes_sha256": "src", **corpus_metadata}}
    (run / "results.json").write_text(json.dumps(results), encoding="utf-8")
    return run


def run_listening(*argv):
    with patch.object(sys, "argv", ["listening.py", *map(str, argv)]), \
            patch.object(sys, "stdout", io.StringIO()), redirect_stderr(io.StringIO()) as stderr:
        try:
            listening.main()
        except SystemExit as error:
            return error.code, stderr.getvalue()
    return 0, ""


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
            pcm = clips[0].read()
            row = {"samples": len(pcm) // 2, "output_pcm_sha256": hashlib.sha256(pcm).hexdigest()}
            clips[0].source.write_bytes(data[:-2] + b"\x02\x00")
            with self.assertRaisesRegex(ValueError, "Scored WAV PCM hash mismatch"):
                corpus.read_scored_pcm(clips[0].source, row)
            with self.assertRaisesRegex(ValueError, "lacks output_pcm_sha256. Rerun evaluate.py"):
                corpus.read_scored_pcm(clips[0].source, {"samples": row["samples"]})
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
                write_scored_wav(root / name, np.ones(corpus.MIN_EVALUATION_FRAMES))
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
            settings(["phase-locked", "--output=a", "--measure-formants"]),
            settings(["phase-locked", "--output", "b", "--measure-formants"]),
        )
        self.assertNotEqual(
            settings(["phase-locked", "--output=a", "--measure-formants"]),
            settings(["phase-locked", "--output=b"]),
        )

    def test_si_sdr_missing_for_silent_output(self):
        reference = np.sin(2 * np.pi * 160 * np.arange(corpus.RATE) / corpus.RATE)
        scores = round_trip(reference, np.zeros_like(reference))
        self.assertEqual(scores["snr_db"], 0)
        self.assertIsNone(scores["si_sdr_db"])
        self.assertEqual(aggregate([scores], "si_sdr_db"), "— (0/1)")

    def test_snr_and_si_sdr_follow_documented_formulas(self):
        time_axis = np.arange(corpus.RATE) / corpus.RATE
        reference = np.sin(2 * np.pi * 160 * time_axis)
        noise = 0.1 * np.sin(2 * np.pi * 1234 * time_axis)
        scores = round_trip(reference, 0.5 * reference + noise)
        ref, out = reference[evaluate.EDGE:-evaluate.EDGE], (0.5 * reference + noise)[evaluate.EDGE:-evaluate.EDGE]
        self.assertAlmostEqual(scores["snr_db"], 10 * np.log10(np.sum(ref ** 2) / np.sum((ref - out) ** 2)))
        r, y = ref - ref.mean(), out - out.mean()
        target = r * np.dot(y, r) / np.dot(r, r)
        self.assertAlmostEqual(scores["si_sdr_db"], 10 * np.log10(np.sum(target ** 2) / np.sum((y - target) ** 2)))

    def test_stoi_and_pesq_row_failures_are_fatal(self):
        row = {"audio": "roundtrip/p7f3/a/processed.wav"}
        ref = out = np.zeros(10)
        with patch.object(evaluate, "pesq", None):
            with patch.object(evaluate, "stoi", side_effect=ValueError("too short")), \
                    self.assertRaisesRegex(RuntimeError, r"STOI failed for roundtrip/p7f3/a/processed.wav.*too short"):
                evaluate.intelligibility_scores(dict(row), ref, out)
            with patch.object(evaluate, "stoi", return_value=float("nan")), \
                    self.assertRaisesRegex(ValueError, "Non-finite STOI score nan"):
                evaluate.intelligibility_scores(dict(row), ref, out)

            def warning_stoi(*args):
                warnings.warn("invalid value encountered", RuntimeWarning)
                return 0.5

            with patch.object(evaluate, "stoi", side_effect=warning_stoi), \
                    self.assertRaisesRegex(RuntimeError, "STOI failed.*invalid value encountered"):
                evaluate.intelligibility_scores(dict(row), ref, out)
            scored = dict(row)
            with patch.object(evaluate, "stoi", return_value=0.75):
                evaluate.intelligibility_scores(scored, ref, out)
            self.assertEqual(scored, {**row, "stoi": 0.75})
        with patch.object(evaluate, "stoi", return_value=0.75), \
                patch.object(evaluate, "pesq", Mock(side_effect=RuntimeError("No utterances detected"))), \
                self.assertRaisesRegex(RuntimeError, "PESQ failed for .*No utterances detected"):
            evaluate.intelligibility_scores(dict(row), ref, out)

    def test_only_unrequested_utmos_and_uninstalled_pesq_are_reported_missing(self):
        with TemporaryDirectory() as directory:
            with patch.object(evaluate, "pesq", None):
                missing = evaluate.extra_metrics(Path(directory), [], [], None, {})
            self.assertEqual(len(missing), 2)
            self.assertIn("no --utmos", missing[0])
            self.assertIn("pesq package is not installed", missing[1])
            with patch.object(evaluate, "pesq", Mock()):
                self.assertEqual(len(evaluate.extra_metrics(Path(directory), [], [], None, {})), 1)

    def test_non_finite_utmos_prediction_is_fatal(self):
        with TemporaryDirectory() as directory:
            run = Path(directory)
            source = run / "source.wav"
            write_scored_wav(source, [0, 100, -100, 0])
            (run / "single").mkdir()
            clip = {"name": "source.wav", "audio": "single/out.wav",
                    **write_scored_wav(run / "single" / "out.wav", [0, 50, -50, 0])}
            model = Mock(return_value=SimpleNamespace(item=lambda: float("nan")))
            with patch.dict(sys.modules, {"torch": fake_torch(run, Mock())}), \
                    self.assertRaisesRegex(ValueError, "Non-finite UTMOS prediction nan for .*source.wav"):
                evaluate.utmos_scores(model, run, [clip], {"source.wav": source})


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
        self.assertFalse(parsed.measure_formants)
        self.assertEqual(parsed.formant_ceiling, DEFAULT_CEILING)
        self.assertEqual([scenario.id for scenario in evaluate.speech_scenarios(False)],
                         ["p7f3", "p10f5", "p12f4", "p12f0"])
        self.assertEqual([scenario.id for scenario in evaluate.speech_scenarios(True)],
                         ["p7f3", "p10f5", "p12f4", "p12f0", "p0f3", "p0f5"])
        self.assertEqual(evaluate.control_scenarios(False)[-1].id, "m4f0")

    def test_prepare_tools_builds_reuses_and_rebuilds_single_binary(self):
        with TemporaryDirectory() as directory:
            tools = Path(directory) / "tools"
            tool = evaluate.tool_binary(tools)
            stamp = {"git": "111111", "source_changes_sha256": "abc", "cargo_lock_sha256": "def", "rustc": "rustc 1"}

            def fake_compile(path, expected):
                path.mkdir(parents=True, exist_ok=True)
                tool.write_bytes(b"mofu-eval")
                (path / "tools.json").write_text(json.dumps(expected), encoding="utf-8")
                return str(tool)

            argv = ["evaluate.py", "--prepare-tools", "--tools-dir", str(tools)]
            with patch.object(evaluate.sys, "argv", argv), \
                    patch.object(evaluate, "tools_stamp", return_value=stamp), \
                    patch.object(evaluate, "compile_tools", side_effect=fake_compile) as compile_tools, \
                    patch.object(evaluate.sys, "stdout", io.StringIO()) as stdout:
                evaluate.main()
            compile_tools.assert_called_once_with(tools.resolve(), stamp)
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
            compile_tools.assert_called_once_with(tools.resolve(), stamp)

    def test_prepare_tools_rejects_run_only_flags(self):
        for extra in (
            ["phase-locked"],
            ["--output", "out"],
            ["--corpus-dir", "corpus"],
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
            with patch.object(evaluate, "compile_tools") as compile_tools:
                got = evaluate.resolve_tools(run, tools, rebuild=False, snapshot=stamp)
            compile_tools.assert_not_called()
            run_tool = evaluate.tool_binary(run)
            self.assertEqual(got, str(run_tool))
            self.assertEqual(run_tool.read_bytes(), b"mofu-eval")
            record = json.loads((run / "cargo.jsonl").read_text(encoding="utf-8").splitlines()[0])
            self.assertEqual(record["reason"], "reused-tools")
            self.assertEqual(record["tool"], run_tool.as_posix())
            self.assertEqual(record["tools_dir"], tools.resolve().as_posix())
            self.assertEqual(record["tool_sha256"], hashlib.sha256(b"mofu-eval").hexdigest())
            self.assertEqual(record["stamp"], stamp)

            # A HEAD change invalidates the cached binary and triggers a rebuild.
            new_stamp = {**stamp, "git": "222222"}
            run_rebuilt = root / "run-rebuilt"
            run_rebuilt.mkdir()

            def fake_rebuild(path, expected):
                tool.write_bytes(b"mofu-eval-v2")
                (path / "tools.json").write_text(json.dumps(expected), encoding="utf-8")
                return str(tool)

            self.assertFalse(evaluate.tools_fresh(tools, new_stamp))
            with patch.object(evaluate, "compile_tools", side_effect=fake_rebuild) as compile_tools:
                got_rebuilt = evaluate.resolve_tools(run_rebuilt, tools, rebuild=False, snapshot=new_stamp)
            compile_tools.assert_called_once_with(tools.resolve(), new_stamp)
            self.assertEqual(got_rebuilt, str(evaluate.tool_binary(run_rebuilt)))
            rebuilt_record = json.loads((run_rebuilt / "cargo.jsonl").read_text(encoding="utf-8").splitlines()[0])
            self.assertEqual(rebuilt_record["reason"], "compiled-tools")
            self.assertEqual(rebuilt_record["tool_sha256"], hashlib.sha256(b"mofu-eval-v2").hexdigest())
            # The first run keeps executing its own copy after the shared binary is rebuilt.
            self.assertEqual(evaluate.tool_binary(run).read_bytes(), b"mofu-eval")

    def test_compile_tools_rejects_sources_changed_during_build(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            tools = root / "tools"
            tools.mkdir()
            tool = evaluate.tool_binary(tools)
            tool.write_bytes(b"old-binary")
            built = root / "built-mofu-eval"
            built.write_bytes(b"new-binary")
            stamp = {"git": "abc123", "source_changes_sha256": "src", "cargo_lock_sha256": "lock", "rustc": "rustc 1"}
            (tools / "tools.json").write_text(json.dumps(stamp), encoding="utf-8")
            cargo_json = json.dumps({"reason": "compiler-artifact", "target": {"name": "mofu-eval", "kind": ["bin"]},
                                     "executable": str(built)})
            with patch.object(evaluate, "command", return_value=cargo_json), \
                    patch.object(evaluate, "tools_stamp",
                                 side_effect=[stamp, {**stamp, "source_changes_sha256": "edited"}]), \
                    self.assertRaisesRegex(RuntimeError, "source_changes_sha256 changed while building"):
                evaluate.compile_tools(tools, stamp)
            self.assertEqual(tool.read_bytes(), b"old-binary")
            self.assertFalse((tools / "tools.json").exists())
            self.assertFalse((tools / "cargo.jsonl").exists())
            self.assertEqual(list(tools.glob("*.tmp")), [])
            self.assertFalse(evaluate.tools_fresh(tools, stamp))

    def test_command_failure_includes_stderr_tail(self):
        script = "import sys; print('partial'); sys.stderr.write('x' * 5000 + 'Error: Flag --frames is not supported'); sys.exit(3)"
        with self.assertRaises(RuntimeError) as error:
            evaluate.command(sys.executable, "-c", script)
        message = str(error.exception)
        self.assertIn("Exit 3", message)
        self.assertIn("partial", message)
        self.assertIn("Error: Flag --frames is not supported", message)
        self.assertLess(len(message), 4500)

    def test_tools_must_match_the_run_snapshot_not_the_current_tree(self):
        snapshot = {"git": "abc123", "source_changes_sha256": "original", "cargo_lock_sha256": "lock", "rustc": "rustc 1"}
        edited = {**snapshot, "source_changes_sha256": "edited"}
        with TemporaryDirectory() as directory:
            root = Path(directory)
            tools = root / "tools"
            tools.mkdir()
            tool = evaluate.tool_binary(tools)
            for name, cached in (("stale", {**snapshot, "git": "old"}), ("built-from-edit", edited)):
                with self.subTest(cached=name):
                    run = root / name
                    run.mkdir()
                    tool.write_bytes(b"cached")
                    (tools / "tools.json").write_text(json.dumps(cached), encoding="utf-8")
                    # The tree was edited after the run snapshot; tools fresh against it must not be used or built.
                    with patch.object(evaluate, "tools_stamp", return_value=edited), \
                            patch.object(evaluate, "command") as command, \
                            self.assertRaisesRegex(RuntimeError, "source_changes_sha256 changed since"):
                        evaluate.resolve_tools(run, tools, rebuild=False, snapshot=snapshot)
                    command.assert_not_called()
                    self.assertFalse(evaluate.tool_binary(run).exists())
                    self.assertEqual(json.loads((tools / "tools.json").read_text(encoding="utf-8")), cached)

    def test_edit_then_restore_during_run_cannot_mix_sources(self):
        snapshot = {"git": "abc123", "source_changes_sha256": "original", "cargo_lock_sha256": "lock", "rustc": "rustc 1"}
        edited = {**snapshot, "source_changes_sha256": "edited"}
        with TemporaryDirectory() as directory:
            root = Path(directory)
            tools = root / "tools"
            tools.mkdir()
            evaluate.tool_binary(tools).write_bytes(b"stale")
            (tools / "tools.json").write_text(json.dumps({**snapshot, "git": "old"}), encoding="utf-8")
            output = root / "run"
            argv = ["evaluate.py", "phase-locked", "--output", str(output), "--tools-dir", str(tools)]
            # Snapshot at start, edited tree when tools are resolved, restored tree at the final check.
            with patch.object(evaluate.sys, "argv", argv), \
                    patch.object(evaluate, "load_corpus", return_value=([], {})), \
                    patch.object(evaluate, "tools_stamp", side_effect=[snapshot, edited, snapshot]), \
                    patch.object(evaluate, "command") as command, \
                    patch.object(evaluate.sys, "stdout", io.StringIO()), \
                    self.assertRaisesRegex(RuntimeError, "source_changes_sha256 changed since"):
                evaluate.main()
            command.assert_not_called()
            self.assertFalse((output / "results.json").exists())
            self.assertFalse(evaluate.tool_binary(output).exists())

    def test_lock_is_released_when_its_holder_dies(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / ".lock"
            script = ("import sys, time\nsys.path.insert(0, sys.argv[1])\nimport evaluate\n"
                      "with evaluate.exclusive_lock(evaluate.Path(sys.argv[2])):\n"
                      "    print('locked', flush=True)\n    time.sleep(120)\n")
            holder = subprocess.Popen([sys.executable, "-B", "-c", script, str(SCRIPTS), str(path)],
                                      stdout=subprocess.PIPE, text=True)
            try:
                self.assertEqual(holder.stdout.readline().strip(), "locked")
                with path.open("a+b") as handle:
                    self.assertFalse(evaluate.try_lock(handle))
                    holder.kill()
                    holder.wait()
                    deadline = time.monotonic() + 10
                    while not evaluate.try_lock(handle):
                        self.assertLess(time.monotonic(), deadline, f"{path} stayed locked after its holder died")
                        time.sleep(0.1)
                    evaluate.unlock(handle)
                with evaluate.exclusive_lock(path):
                    self.assertTrue(path.exists())
            finally:
                holder.kill()
                holder.wait()
                holder.stdout.close()

    def test_utmos_checkpoint_mismatch_and_hub_failure_are_fatal(self):
        with TemporaryDirectory() as directory:
            hub = Path(directory)
            checkpoint = hub / "checkpoints" / evaluate.UTMOS_CHECKPOINT
            checkpoint.parent.mkdir()
            checkpoint.write_bytes(b"wrong weights")
            load = Mock()
            with patch.dict(sys.modules, {"torch": fake_torch(hub, load)}), \
                    self.assertRaisesRegex(ValueError, "Delete it and rerun"):
                evaluate.load_utmos()
            load.assert_not_called()

            sha = hashlib.sha256(b"wrong weights").hexdigest()
            load = Mock(side_effect=OSError("network down"))
            with patch.dict(sys.modules, {"torch": fake_torch(hub, load)}), \
                    patch.object(evaluate, "UTMOS_SHA256", sha), \
                    self.assertRaisesRegex(RuntimeError, r"tarepan/SpeechMOS:.*network down"):
                evaluate.load_utmos()

    def test_utmos_checkpoint_download_is_verified_then_replaced_atomically(self):
        with TemporaryDirectory() as directory:
            hub = Path(directory)
            checkpoint = hub / "checkpoints" / evaluate.UTMOS_CHECKPOINT
            load = Mock()
            with patch.dict(sys.modules, {"torch": fake_torch(hub, load)}), \
                    patch.object(evaluate, "urlopen", return_value=io.BytesIO(b"truncated")), \
                    self.assertRaisesRegex(ValueError, "downloaded from .* have SHA-256"):
                evaluate.load_utmos()
            self.assertFalse(checkpoint.exists())
            self.assertEqual(list(checkpoint.parent.glob("*.tmp")), [])
            load.assert_not_called()

            data = b"pinned weights"
            sha = hashlib.sha256(data).hexdigest()
            with patch.dict(sys.modules, {"torch": fake_torch(hub, load)}), \
                    patch.object(evaluate, "urlopen", return_value=io.BytesIO(data)), \
                    patch.object(evaluate, "UTMOS_SHA256", sha):
                _, weights = evaluate.load_utmos()
            self.assertEqual(weights, sha)
            self.assertEqual(checkpoint.read_bytes(), data)
            self.assertEqual(list(checkpoint.parent.glob("*.tmp")), [])
            load.assert_called_once()

    def test_utmos_load_failure_stops_before_creating_the_run(self):
        with TemporaryDirectory() as directory:
            output = Path(directory) / "run"
            argv = ["evaluate.py", "phase-locked", "--output", str(output), "--utmos"]
            with patch.object(evaluate.sys, "argv", argv), \
                    patch.object(evaluate, "load_corpus", return_value=([], {})), \
                    patch.object(evaluate, "load_utmos", side_effect=RuntimeError("--utmos needs torch")), \
                    patch.object(evaluate, "resolve_tools") as resolve_tools, \
                    self.assertRaisesRegex(RuntimeError, "--utmos needs torch"):
                evaluate.main()
            resolve_tools.assert_not_called()
            self.assertFalse(output.exists())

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
                    evaluate.compile_tools(tools, stamp)

            self.assertFalse((tools / "tools.json").exists())
            self.assertEqual(list(tools.glob("*.tmp")), [])

            with patch.object(evaluate, "command", return_value=cargo_json), \
                    patch.object(evaluate, "tools_stamp", return_value=stamp):
                result = evaluate.compile_tools(tools, stamp)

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
            root = Path(directory)
            _, samples, metadata = listening_corpus(root)
            run = listening_run(root, "run", samples, metadata, scenarios=("p7f3",))
            with self.assertRaisesRegex(ValueError,
                                        r"missing scenario p0f3 audio for clip\.wav.*--measure-formants") as err:
                listening.read_run(run, [Path("clip.wav")], ("p0f3",), metadata)
            self.assertIn(str(run), str(err.exception))

    def test_listening_seed_is_random_by_default_and_replayable(self):
        parsed = [listening.listening_parser().parse_args(["run", "--output", "out"]).seed for _ in range(2)]
        self.assertNotEqual(parsed[0], parsed[1])
        with TemporaryDirectory() as directory:
            root = Path(directory)
            corpus_dir, samples, metadata = listening_corpus(root)
            run = listening_run(root, "run", samples, metadata)
            keys = []
            for name, extra in (("random-1", []), ("random-2", []), ("replay-1", ["--seed", "7"]),
                                ("replay-2", ["--seed", "7"])):
                self.assertEqual(run_listening(run, "--corpus-dir", corpus_dir, "--output", root / name, *extra)[0], 0)
                keys.append(json.loads((root / name / "key.json").read_text(encoding="utf-8")))
            self.assertNotEqual(keys[0]["seed"], keys[1]["seed"])
            self.assertEqual(keys[2]["seed"], 7)
            self.assertEqual(keys[2]["trials"], keys[3]["trials"])

    def test_listening_omits_pitch_zero_unless_requested(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            corpus_dir, samples, metadata = listening_corpus(root)
            run = listening_run(root, "run", samples, metadata,
                                scenarios=("p7f3", "p10f5", "p12f4", "p12f0", "p0f3", "p0f5"),
                                measure_formants=True)
            for name, extra, expected in (
                ("default", [], ["p7f3", "p10f5", "p12f4", "p12f0"]),
                ("zero", ["--scenario", "p0f3"], ["p0f3"]),
            ):
                self.assertEqual(run_listening(run, "--corpus-dir", corpus_dir, "--output", root / name, *extra)[0], 0)
                key = json.loads((root / name / "key.json").read_text(encoding="utf-8"))
                self.assertEqual(key["scenarios"], expected)
                self.assertEqual(sorted({trial["scenario"] for trial in key["trials"].values()}), sorted(expected))

    def test_ab_player_can_be_shared_separately_from_the_key(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            corpus_dir, samples, metadata = listening_corpus(root)
            reference = listening_run(root, "reference", samples, metadata)
            candidate = listening_run(root, "candidate", samples, metadata)
            output = root / "ab"
            self.assertEqual(run_listening(reference, "--candidate", candidate, "--corpus-dir", corpus_dir,
                                           "--scenario", "p7f3", "--output", output)[0], 0)
            player = output / "player"
            key = json.loads((output / "key.json").read_text(encoding="utf-8"))
            page = (player / "index.html").read_text(encoding="utf-8")
            session = {"id": key["session_id"], "trials": ["001"]}
            self.assertIn(json.dumps(session), page)
            self.assertNotIn(str(reference), page)
            self.assertNotIn(str(candidate), page)
            self.assertFalse((player / "key.json").exists())
            for label in "AB":
                self.assertTrue((player / "001" / f"{label}.wav").is_file())

    def test_listening_rejects_scenario_set_and_corpus_mismatches(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            corpus_dir, samples, metadata = listening_corpus(root)
            reference = listening_run(root, "reference", samples, metadata)
            shifted = listening_run(root, "shifted", samples, metadata,
                                    scenarios=("p7f3", "p10f5", "p12f4", "p12f0", "p0f3", "p0f5"),
                                    measure_formants=True)
            code, stderr = run_listening(reference, "--candidate", shifted, "--corpus-dir", corpus_dir,
                                         "--output", root / "ab")
            self.assertEqual(code, 2)
            self.assertIn("A/B requires the same evaluation scenario set", stderr)
            other = listening_run(root, "other", samples, {"corpus_sha256": "0" * 64})
            code, stderr = run_listening(other, "--corpus-dir", corpus_dir, "--output", root / "mismatch")
            self.assertEqual(code, 2)
            self.assertIn("Corpus mismatch", stderr)
            self.assertFalse((root / "ab").exists() or (root / "mismatch").exists())

    def test_compare_accepts_repeat_and_rejects_differences(self):
        left = results_fixture()
        compare(left, results_fixture())
        for label, edit in (
            ("snr_db", lambda r: r["round_trips"][0].update(snr_db=2.01)),
            ("corpus", lambda r: r["environment"].update(manifest_entries_sha256="other")),
            ("source_changes_sha256", lambda r: r["environment"].update(source_changes_sha256="edited")),
            ("evaluation options", lambda r: r["environment"]["argv"].extend(["--measure-formants"])),
        ):
            right = results_fixture()
            edit(right)
            with self.subTest(label=label), self.assertRaisesRegex(ValueError, label):
                compare(left, right)

    def test_outdated_results_require_rerun(self):
        def renamed_sdr(results):
            row = results["round_trips"][0]
            row["sdr_db"] = row.pop("snr_db")

        for label, edit in (
            ("lacks snr_db", renamed_sdr),
            ("lacks stoi", lambda r: r["round_trips"][0].pop("stoi")),
            ("lacks a corpus fingerprint", lambda r: r["environment"].update(
                manifest_sha256=r["environment"].pop("manifest_entries_sha256"))),
            ("lacks source_changes_sha256", lambda r: r["environment"].pop("source_changes_sha256")),
            ("lacks output_pcm_sha256", lambda r: r["clips"][0].pop("output_pcm_sha256")),
            ("lacks scenarios", lambda r: r.pop("scenarios")),
        ):
            outdated = results_fixture()
            edit(outdated)
            with self.subTest(label=label):
                with self.assertRaisesRegex(ValueError, f"{label}.*Rerun evaluate.py"):
                    compare(results_fixture(), outdated)
                with self.assertRaisesRegex(ValueError, f"{label}.*Rerun evaluate.py"):
                    report.markdown(outdated, Path("run"), Path("report.md"))


if __name__ == "__main__":
    unittest.main()
