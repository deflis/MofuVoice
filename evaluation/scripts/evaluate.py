"""Render and score the manifest corpus using one MofuVoice pitch algorithm."""
import argparse
from collections import namedtuple
from contextlib import contextmanager
from datetime import datetime
import errno
import hashlib
from importlib.metadata import PackageNotFoundError, version
from importlib.util import find_spec
import json
import os
from pathlib import Path
import platform
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time
from urllib.request import urlopen
import warnings

import numpy as np
import parselmouth
from pystoi import stoi
from scipy.io.wavfile import write as write_wav
from scipy.signal import resample_poly

from corpus import EVALUATION, RATE, RERUN, ROOT, corpus_identity, load_corpus, read_pcm, read_scored_pcm
from formants import DEFAULT_CEILING, MAX_CEILING, MIN_CEILING, FormantScorer, result_formant_config

if sys.platform == "win32":
    import msvcrt
else:
    import fcntl

# PESQ is opt-in (setup:pesq). An installed but broken package must still fail on import.
if find_spec("pesq") is None:
    pesq = None
else:
    from pesq import pesq

Scenario = namedtuple("Scenario", ("id", "pitch", "formant"))

# Fixed male-to-female beginner scenarios for the Matsukaze corpus.
SCENARIOS = (
    Scenario("p7f3", 7, 3),
    Scenario("p10f5", 10, 5),
    Scenario("p12f4", 12, 4),
    Scenario("p12f0", 12, 0),
)
# Pitch-0 formant-only checks added by --measure-formants.
FORMANT_ONLY_SCENARIOS = (
    Scenario("p0f3", 0, 3),
    Scenario("p0f5", 0, 5),
)
# Downward F0 regression stays on the synthetic control, not the speech corpus.
CONTROL_DOWN = Scenario("m4f0", -4, 0)
ALL_KNOWN_SCENARIOS = {scenario.id: scenario for scenario in (*SCENARIOS, *FORMANT_ONLY_SCENARIOS, CONTROL_DOWN)}

BLOCKS = (128, 512)
EDGE = RATE // 10
DEFAULT_TOOLS = EVALUATION / "out" / "tools"
UTMOS_REVISION = "ed25eacbfa42b99156c36ebec67a733b5dbb9b79"
UTMOS_CHECKPOINT = "utmos22_strong_step7459_v1.pt"
UTMOS_SHA256 = "38aa51ab79e2a4e09a1449758a4b37e9cbb2e8235a49662a732d33a9ba1e9bff"


def speech_scenarios(measure_formants):
    return (*SCENARIOS, *FORMANT_ONLY_SCENARIOS) if measure_formants else SCENARIOS


def control_scenarios(measure_formants):
    return (*speech_scenarios(measure_formants), CONTROL_DOWN)


def command(*args, input_bytes=None):
    result = subprocess.run(list(map(str, args)), cwd=ROOT, input=input_bytes,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False)
    output = result.stdout.decode("utf-8", errors="replace")
    errors = result.stderr.decode("utf-8", errors="replace")
    if result.returncode:
        raise RuntimeError(f"Exit {result.returncode} from {args!r}\n{output}\nstderr (last 4000 characters):\n"
                           f"{errors[-4000:]}")
    sys.stderr.write(errors)
    return output


def tool_binary(directory):
    suffix = ".exe" if sys.platform == "win32" else ""
    return directory / f"mofu-eval{suffix}"


def tools_stamp():
    return {
        "git": command("git", "rev-parse", "HEAD").strip(),
        "source_changes_sha256": source_changes_sha256(),
        "cargo_lock_sha256": hashlib.sha256((ROOT / "Cargo.lock").read_bytes()).hexdigest(),
        "rustc": command("rustc", "--version").strip(),
    }


def tools_fresh(directory, expected):
    tool = tool_binary(directory)
    stamp_path = directory / "tools.json"
    if not (tool.is_file() and stamp_path.is_file()):
        return False
    return json.loads(stamp_path.read_text(encoding="utf-8")) == expected


def require_stamp(expected, directory, when):
    actual = tools_stamp()
    if actual != expected:
        changed = ", ".join(key for key in expected if actual.get(key) != expected[key])
        raise RuntimeError(f"{changed} changed {when}, so mofu-eval in {directory} was not updated. "
                           "Rerun after the edits are finished.")


def try_lock(handle):
    try:
        if sys.platform == "win32":
            handle.seek(0)
            msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError as error:
        if error.errno not in (errno.EACCES, errno.EAGAIN, errno.EDEADLK):
            raise
        return False
    return True


def unlock(handle):
    if sys.platform == "win32":
        handle.seek(0)
        msvcrt.locking(handle.fileno(), msvcrt.LK_UNLCK, 1)
    else:
        fcntl.flock(handle.fileno(), fcntl.LOCK_UN)


@contextmanager
def exclusive_lock(path):
    path.parent.mkdir(parents=True, exist_ok=True)
    # The OS drops the lock when its holder exits, so the file is never deleted and never goes stale.
    with path.open("a+b") as handle:
        if not try_lock(handle):
            print(f"Waiting for another evaluate.py process to release {path}", flush=True)
            while not try_lock(handle):
                time.sleep(0.5)
        try:
            yield
        finally:
            unlock(handle)


def stage_temp(directory, name):
    fd, temp = tempfile.mkstemp(prefix=f".{name}.", suffix=".tmp", dir=directory)
    os.close(fd)
    return Path(temp)


def file_sha256(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def compile_tools(directory, expected):
    require_stamp(expected, directory, "since this evaluate.py process took its source snapshot")
    directory.mkdir(parents=True, exist_ok=True)
    stamp_path = directory / "tools.json"
    stamp_path.unlink(missing_ok=True)
    log = command("cargo", "build", "--locked", "--release", "--no-default-features",
                  "--bin", "mofu-eval", "--message-format=json")
    require_stamp(expected, directory, "while building")
    artifacts = [item for line in log.splitlines() if line.startswith("{")
                 if (item := json.loads(line)).get("reason") == "compiler-artifact"]
    built = next(
        (item["executable"] for item in artifacts
         if item["target"]["name"] == "mofu-eval"
         and "bin" in item["target"].get("kind", [])
         and item.get("executable")),
        None,
    )
    if not built:
        raise RuntimeError("Cargo build did not produce an executable for bin mofu-eval")
    tool = tool_binary(directory)
    cargo_log_path = directory / "cargo.jsonl"
    temps = []
    try:
        tool_tmp = None
        if Path(built).resolve() != tool.resolve():
            tool_tmp = stage_temp(directory, tool.name)
            temps.append(tool_tmp)
            shutil.copy2(built, tool_tmp)
        cargo_tmp = stage_temp(directory, cargo_log_path.name)
        temps.append(cargo_tmp)
        cargo_tmp.write_text(log, encoding="utf-8")
        stamp_tmp = stage_temp(directory, stamp_path.name)
        temps.append(stamp_tmp)
        stamp_tmp.write_text(json.dumps(expected, indent=2) + "\n", encoding="utf-8")
        if tool_tmp is not None:
            os.replace(tool_tmp, tool)
        os.replace(cargo_tmp, cargo_log_path)
        os.replace(stamp_tmp, stamp_path)
    finally:
        for temp in temps:
            temp.unlink(missing_ok=True)
    return str(tool)


def record_tools(run, tools_dir, reused, stamp):
    # Each run executes its own copy so a later rebuild never replaces a binary that is running.
    tool = tool_binary(run)
    shutil.copy2(tool_binary(tools_dir), tool)
    payload = {
        "reason": "reused-tools" if reused else "compiled-tools",
        "tools_dir": tools_dir.as_posix(),
        "tool": tool.as_posix(),
        "tool_sha256": file_sha256(tool),
        "stamp": stamp,
    }
    cargo_log = tools_dir / "cargo.jsonl"
    lines = [json.dumps(payload, ensure_ascii=False)]
    if cargo_log.is_file():
        lines.append(cargo_log.read_text(encoding="utf-8").rstrip("\n"))
    (run / "cargo.jsonl").write_text("\n".join(lines) + "\n", encoding="utf-8")
    return str(tool)


def prepare_tools(tools_dir, rebuild):
    tools_dir = tools_dir.resolve()
    with exclusive_lock(tools_dir / ".lock"):
        expected = tools_stamp()
        if tools_fresh(tools_dir, expected) and not rebuild:
            print(f"Reusing release mofu-eval from {tools_dir}", flush=True)
            return str(tool_binary(tools_dir))
        print(f"Building release mofu-eval in {tools_dir}", flush=True)
        return compile_tools(tools_dir, expected)


def resolve_tools(run, tools_dir, rebuild, snapshot):
    # Tools must match the state this run records, not whatever the tree holds by now.
    tools_dir = tools_dir.resolve()
    with exclusive_lock(tools_dir / ".lock"):
        reused = tools_fresh(tools_dir, snapshot) and not rebuild
        if reused:
            print(f"Reusing release mofu-eval from {tools_dir}", flush=True)
        else:
            print(f"Building release mofu-eval in {tools_dir}", flush=True)
            compile_tools(tools_dir, snapshot)
        return record_tools(run, tools_dir, reused, snapshot)


def processing_probe(tool, cli, payload, block, run, scenario):
    log = command(tool, "probe", block, *cli, input_bytes=payload)
    (run / f"probe_{scenario.id}_{block}.csv").write_text(log, encoding="utf-8")
    latency = None
    impulses, durations = [], []
    for line in log.splitlines():
        kind, *fields = line.split(",")
        if kind == "declared":
            latency = int(fields[0])
        elif kind == "impulse":
            offset, onset, peak, amplitude = fields
            impulses.append({"offset": int(offset), "onset": None if onset == "NA" else int(onset),
                             "peak": None if peak == "NA" else int(peak), "amplitude": float(amplitude)})
        elif kind == "block":
            durations.append(int(fields[1]) / 1000)
    if latency is None or not durations or len(impulses) != 8:
        raise ValueError(f"Incomplete probe output for scenario {scenario.id}, block {block}")
    budget_us = block * 1e6 / RATE
    return {"block": block, "declared_samples": latency, "impulses": impulses,
            "n": len(durations), "mean_us": float(np.mean(durations)),
            "p99_us": float(np.quantile(durations, 0.99, method="higher")),
            "max_us": max(durations), "rtf": float(np.mean(durations) / budget_us),
            "over_budget": sum(x > budget_us for x in durations)}


def pcm_float(pcm):
    return np.frombuffer(pcm, dtype="<i2").astype(np.float64) / 32768


def wave_float(path):
    return pcm_float(read_pcm(path))


def pitch_track(samples):
    pitch = parselmouth.Sound(samples, sampling_frequency=RATE).to_pitch_ac(
        time_step=0.01, pitch_floor=45, pitch_ceiling=1400)
    times, hz = pitch.xs(), pitch.selected_array["frequency"]
    keep = (times >= EDGE / RATE) & (times < (len(samples) - EDGE) / RATE)
    return times[keep], hz[keep]


def aligned_pitch(reference, processed):
    t_ref, _ = reference
    t_out, f_out = pitch_track(processed)
    if len(t_ref) != len(t_out) or not np.allclose(t_ref, t_out, rtol=0, atol=1e-9):
        raise ValueError("Praat time grids differ")
    return f_out


def ratio_errors(reference, processed, semitones):
    return pitch_errors(reference[1], aligned_pitch(reference, processed), len(processed), semitones)


def pitch_errors(f_ref, f_out, sample_count, semitones):
    # Keep the reference band used for scoring and allow its shifted targets.
    eligible = (f_ref == 0) | ((f_ref >= 60) & (f_ref <= 650))
    f_ref, f_out = f_ref[eligible], f_out[eligible]
    valid = (f_ref > 0) & (f_out > 0)
    cents = 1200 * np.log2(f_out[valid] / f_ref[valid]) - 100 * semitones
    return {
        "samples": sample_count, "frames": len(f_ref),
        "ref_voiced": int(np.count_nonzero(f_ref)), "out_voiced": int(np.count_nonzero(f_out)),
        "both_voiced": len(cents), "false_voiced": int(np.count_nonzero((f_ref == 0) & (f_out > 0))),
        "over_100_cents": int(np.count_nonzero(np.abs(cents) > 100)),
        "within_100_cents": int(np.count_nonzero(np.abs(cents) <= 100)),
        "octave_like_1100_1300": int(np.count_nonzero((np.abs(cents) >= 1100) & (np.abs(cents) <= 1300))),
        "sum_cents": float(np.sum(cents)), "sum_squared_cents": float(np.sum(cents ** 2)),
        "rmse_cents": float(np.sqrt(np.mean(cents ** 2))) if len(cents) else None,
    }


def round_trip(reference, result):
    ref, out = reference[EDGE:-EDGE], result[EDGE:-EDGE]
    window = np.hanning(2049)[:-1]  # Periodic Hann.
    frames = np.lib.stride_tricks.sliding_window_view(ref, len(window))[::480]
    out_frames = np.lib.stride_tricks.sliding_window_view(out, len(window))[::480]
    rms = np.sqrt(np.mean(frames ** 2, axis=1))
    if not np.any(rms):
        raise ValueError("Silent reference for LSD")
    active = rms >= np.max(rms) * 0.01

    def spectrum_db(audio_frames):
        magnitude = np.abs(np.fft.rfft(audio_frames[active] * window)) * (2 / window.sum())
        magnitude[:, [0, -1]] *= 0.5
        return 20 * np.log10(np.maximum(magnitude, 1e-4))

    delta_sq = (spectrum_db(frames) - spectrum_db(out_frames)) ** 2
    low_band = np.fft.rfftfreq(len(window), 1 / RATE) <= 8000
    r, y = ref - ref.mean(), out - out.mean()
    ref_energy = np.sum(r ** 2)
    tiny = np.finfo(float).tiny

    def energy_db(signal):
        return 10 * np.log10(max(np.sum(signal ** 2), tiny))

    si_sdr = None
    projection = np.sum(r * y)
    if ref_energy > 0 and projection != 0:
        target = r * (projection / ref_energy)
        si_sdr = float(energy_db(target) - energy_db(y - target))

    return {
        "active_lsd_frames": int(active.sum()),
        "lsd_db": float(np.mean(np.sqrt(np.mean(delta_sq, axis=1)))),
        "lsd_to_8khz_db": float(np.mean(np.sqrt(np.mean(delta_sq[:, low_band], axis=1)))),
        "snr_db": float(energy_db(ref) - energy_db(ref - out)),
        "si_sdr_db": si_sdr,
    }


def render(tool, source, destination, args, shift, formant_shift):
    log = command(tool, "render", source, destination, shift, formant_shift, args.algorithm, *args.dsp_args)
    (destination / "render.log").write_text(log, encoding="utf-8")
    match = re.search(r"trimmed by (\d+) samples\. Full-scale samples: (\d+)/(\d+)", log)
    if not match:
        raise ValueError(f"Missing trim/clipping metadata: {destination}")
    trim, clipped, length = map(int, match.groups())
    if read_pcm(source) != read_pcm(destination / "input.wav"):
        raise ValueError(f"Renderer input copy differs from source: {source}")
    output = destination / "processed.wav"
    pcm = read_pcm(output)
    if len(pcm) != length * 2:
        raise ValueError(f"Unexpected output duration: {output}")
    return output, {"trim_samples": trim, "full_scale": clipped, "samples": length,
                    "output_pcm_sha256": hashlib.sha256(pcm).hexdigest()}


def download_utmos_checkpoint(checkpoint):
    checkpoint.parent.mkdir(parents=True, exist_ok=True)
    url = f"https://github.com/tarepan/SpeechMOS/releases/download/v1.0.0/{UTMOS_CHECKPOINT}"
    temp = stage_temp(checkpoint.parent, checkpoint.name)
    try:
        with urlopen(url, timeout=120) as response, temp.open("wb") as file:
            shutil.copyfileobj(response, file)
        weights = file_sha256(temp)
        if weights != UTMOS_SHA256:
            raise ValueError(f"UTMOS weights downloaded from {url} have SHA-256 {weights}, expected {UTMOS_SHA256}")
        os.replace(temp, checkpoint)
    finally:
        temp.unlink(missing_ok=True)


def load_utmos():
    try:
        import torch
    except ImportError as error:
        raise RuntimeError("--utmos needs the pinned torch packages. Run `mise -C evaluation run setup:utmos`.") from error
    torch.set_num_threads(2)
    torch.hub.set_dir(str(EVALUATION / ".cache" / "torch" / "hub"))
    hub = Path(torch.hub.get_dir())
    checkpoint = hub / "checkpoints" / UTMOS_CHECKPOINT
    # Concurrent runs share the hub cache, including the repository torch.hub extracts.
    with exclusive_lock(hub / ".utmos.lock"):
        if not checkpoint.exists():
            download_utmos_checkpoint(checkpoint)
        weights = file_sha256(checkpoint)
        if weights != UTMOS_SHA256:
            raise ValueError(f"UTMOS checkpoint {checkpoint} has SHA-256 {weights}, expected {UTMOS_SHA256}. "
                             "Delete it and rerun to download it again.")
        repository = f"tarepan/SpeechMOS:{UTMOS_REVISION}"
        try:
            model = torch.hub.load(repository, "utmos22_strong", trust_repo=True, skip_validation=True)
        except Exception as error:
            raise RuntimeError(f"Could not load utmos22_strong from torch.hub {repository} (hub dir {hub}): "
                               f"{type(error).__name__}: {error}") from error
    return model.eval().cpu(), weights


def utmos_scores(model, run, clips, sources):
    import torch

    def utterance_mos(path, samples):
        waveform = torch.from_numpy(samples.astype(np.float32))[None, :]
        score = float(model(waveform, RATE).item())
        if not np.isfinite(score):
            raise ValueError(f"Non-finite UTMOS prediction {score} for {path}")
        return score

    originals = {}
    with torch.inference_mode():
        for clip in clips:
            key = clip["name"]
            dest = run / clip["audio"]
            if key not in originals:
                source = sources[key]
                originals[key] = utterance_mos(source, wave_float(source))
            clip["utmos"] = utterance_mos(dest, pcm_float(read_scored_pcm(dest, clip)))
            clip["utmos_input"] = originals[key]


def score_row(metric, row, compute):
    try:
        score = float(compute())
    except Exception as error:
        raise RuntimeError(f"{metric} failed for {row['audio']}: {type(error).__name__}: {error}") from error
    if not np.isfinite(score):
        raise ValueError(f"Non-finite {metric} score {score} for {row['audio']}")
    return score


def strict_stoi(ref, out):
    with warnings.catch_warnings():
        warnings.simplefilter("error", RuntimeWarning)
        return stoi(ref, out, RATE)


def intelligibility_scores(row, ref, out):
    row["stoi"] = score_row("STOI", row, lambda: strict_stoi(ref, out))
    if pesq is not None:
        row["pesq"] = score_row("PESQ", row, lambda: pesq(16000, resample_poly(ref, 1, 3),
                                                          resample_poly(out, 1, 3), "wb"))


def extra_metrics(run, clips, rounds, utmos, sources):
    missing = []
    if utmos is None:
        missing.append("UTMOS skipped (no --utmos). Listen to the saved single-pass WAVs using the procedure.")
    else:
        model, weights = utmos
        utmos_scores(model, run, clips, sources)
        (run / "utmos-checkpoint-sha256.txt").write_text(weights + "\n", encoding="utf-8")
    if pesq is None:
        missing.append("PESQ skipped: the optional pesq package is not installed (mise -C evaluation run setup:pesq).")
    for row in rounds:
        ref = wave_float(sources[row["name"]])[EDGE:-EDGE]
        out = pcm_float(read_scored_pcm(run / row["audio"], row))[EDGE:-EDGE]
        intelligibility_scores(row, ref, out)
    return missing


ROUND_TRIP_SCORES = ("lsd_db", "lsd_to_8khz_db", "snr_db", "si_sdr_db", "stoi")


def require_current_results(results, label):
    result_formant_config(results)
    environment = results["environment"]
    if "source_changes_sha256" not in environment:
        raise ValueError(f"{label} lacks source_changes_sha256. {RERUN}")
    if "scenarios" not in results:
        raise ValueError(f"{label} lacks scenarios. {RERUN}")
    corpus_identity(environment, label)
    for section in ("clips", "round_trips"):
        for row in results[section]:
            if "scenario" not in row or "formant_shift" not in row:
                raise ValueError(f"{label}: {row.get('audio', section)} lacks scenario fields. {RERUN}")
            if "output_pcm_sha256" not in row:
                raise ValueError(f"{label}: {row['audio']} lacks output_pcm_sha256. {RERUN}")
    for row in results["round_trips"]:
        if missing := [key for key in ROUND_TRIP_SCORES if key not in row]:
            raise ValueError(f"{label}: round trip {row['audio']} lacks {', '.join(missing)}. {RERUN}")


def package_versions():
    packages = {}
    for name in ("numpy", "scipy", "praat-parselmouth", "pystoi", "pesq", "torch", "torchaudio"):
        try:
            packages[name] = version(name)
        except PackageNotFoundError:
            packages[name] = None
    return packages


def source_changes_sha256():
    changes = subprocess.check_output(
        ["git", "diff", "--binary", "--no-ext-diff", "--no-textconv", "HEAD", "--"], cwd=ROOT,
    )
    digest = hashlib.sha256(changes)
    untracked = command("git", "ls-files", "-z", "--others", "--exclude-standard", "--",
                        "src", "vendor", ".cargo", "build.rs", "evaluation/scripts")
    for name in untracked.split("\0"):
        if name:
            digest.update(b"\0" + name.encode("utf-8") + b"\0")
            digest.update(hashlib.sha256((ROOT / name).read_bytes()).digest())
    return digest.hexdigest()


def evaluation_parser():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("algorithm", nargs="?", help="Value accepted by --pitch-algorithm")
    parser.add_argument("--output", type=Path, help="New run directory")
    parser.add_argument("--corpus-dir", type=Path, help="Directory of mono 48 kHz PCM16 WAV files")
    parser.add_argument("--measure-formants", action="store_true",
                        help="Measure F1–F3 and add pitch-0 formant-only scenarios")
    parser.add_argument("--formant-ceiling", type=float, default=DEFAULT_CEILING,
                        help=f"Shared Praat formant ceiling in Hz (default: {DEFAULT_CEILING})")
    parser.add_argument("--utmos", action="store_true")
    parser.add_argument("--tools-dir", type=Path, default=DEFAULT_TOOLS,
                        help="Shared mofu-eval directory (default: evaluation/out/tools)")
    parser.add_argument("--rebuild-tools", action="store_true",
                        help="Force a fresh cargo build of mofu-eval into --tools-dir")
    parser.add_argument("--prepare-tools", action="store_true",
                        help="Build or reuse shared mofu-eval in --tools-dir and exit")
    parser.add_argument("--dsp-args", nargs=argparse.REMAINDER, default=[],
                        help="Extra mofu-eval / Options DSP flags. Pass last.")
    return parser


def main():
    parser = evaluation_parser()
    args = parser.parse_args()
    if args.prepare_tools:
        prepare_parser = argparse.ArgumentParser(add_help=False)
        prepare_parser.add_argument("--prepare-tools", action="store_true")
        prepare_parser.add_argument("--tools-dir", type=Path, default=DEFAULT_TOOLS)
        prepare_parser.add_argument("--rebuild-tools", action="store_true")
        _, unexpected = prepare_parser.parse_known_args(sys.argv[1:])
        if unexpected:
            parser.error(f"--prepare-tools cannot be combined with run-only arguments: {' '.join(unexpected)}")
        print(prepare_tools(args.tools_dir, args.rebuild_tools), flush=True)
        return
    if not args.algorithm:
        parser.error("algorithm is required unless --prepare-tools is set")
    if args.output is None:
        parser.error("--output is required unless --prepare-tools is set")
    reserved = {"--pitch", "--pitch-algorithm", "--formant-shift"}
    if any(value in reserved for value in args.dsp_args):
        parser.error(f"Specify these settings via evaluate.py rather than --dsp-args: {sorted(reserved)}")
    scenarios = speech_scenarios(args.measure_formants)
    controls = control_scenarios(args.measure_formants)
    if args.measure_formants and not MIN_CEILING <= args.formant_ceiling <= MAX_CEILING:
        parser.error(f"--formant-ceiling must be between {MIN_CEILING} and {MAX_CEILING} Hz")
    corpus, corpus_metadata = load_corpus(args.corpus_dir)
    utmos = load_utmos() if args.utmos else None
    run = args.output.resolve()
    snapshot = tools_stamp()
    run.mkdir(parents=True, exist_ok=False)
    inputs = run / "inputs"
    inputs.mkdir()
    sources = {clip.source.name: clip.snapshot(inputs) for clip in corpus}
    tool = resolve_tools(run, args.tools_dir, args.rebuild_tools, snapshot)

    samples = [read_pcm(path) for path in sources.values()]
    payload = struct.pack("<I", len(samples)) + b"".join(struct.pack("<I", len(pcm) // 2) + pcm for pcm in samples)
    environment = {
        "git": snapshot["git"],
        "tracked_changes": command("git", "status", "--short", "--untracked-files=no").strip(),
        "source_changes_sha256": snapshot["source_changes_sha256"],
        **corpus_metadata,
        "cargo_lock_sha256": snapshot["cargo_lock_sha256"],
        "timestamp": datetime.now().astimezone().isoformat(), "os": platform.platform(),
        "processor": platform.processor(), "python": platform.python_version(),
        "rustc": snapshot["rustc"],
        "cargo": command("cargo", "--version").strip(), "packages": package_versions(),
        "argv": sys.argv[1:],
    }
    print("Benchmarking 128/512-sample blocks and impulses", flush=True)
    probes = {}
    for scenario in scenarios:
        cli = ["--pitch-algorithm", args.algorithm, "--pitch", str(scenario.pitch),
               "--formant-shift", str(scenario.formant), *args.dsp_args]
        probes[scenario.id] = [processing_probe(tool, cli, payload, block, run, scenario) for block in BLOCKS]
        if len({row["declared_samples"] for row in probes[scenario.id]}) != 1:
            raise ValueError("Block-size dependent declared latency")

    print("Rendering and scoring speech and a harmonic control", flush=True)
    control = run / "harmonic_160hz.wav"
    t = np.arange(2 * RATE) / RATE
    signal = sum(np.sin(2 * np.pi * 160 * h * t) / h for h in range(1, 7)) * 0.2
    signal *= np.clip(np.minimum(t, 2 - t) / 0.02, 0, 1)
    write_wav(control, RATE, np.rint(signal * 32768).astype("<i2"))
    control_input = wave_float(control)
    control_ref = pitch_track(control_input)
    dry_control = ratio_errors(control_ref, control_input, 0)
    dry_lsd = round_trip(control_input, control_input)["lsd_db"]
    if abs(np.median(control_ref[1][control_ref[1] > 0]) - 160) > 1 or dry_control["rmse_cents"] != 0 or dry_lsd != 0:
        raise RuntimeError("Dry analysis control failed")
    checks = {}
    for scenario in controls:
        path, metadata = render(tool, control, run / "control" / scenario.id,
                                args, scenario.pitch, scenario.formant)
        generated = t * (160 * 2 ** (scenario.pitch / 12))
        known = sum(np.sin(2 * np.pi * h * generated) / h for h in range(1, 7)) * 0.2
        expected = ratio_errors(control_ref, known, scenario.pitch)
        if expected["both_voiced"] < 0.95 * expected["ref_voiced"] or expected["rmse_cents"] is None or expected["rmse_cents"] > 5:
            raise RuntimeError(f"F0 estimator failed independent {scenario.id} synthetic control: {expected}")
        checks[scenario.id] = {
            "scenario": scenario.id, "shift": scenario.pitch, "formant_shift": scenario.formant,
            "known_target": expected,
            "rendered": ratio_errors(control_ref, pcm_float(read_scored_pcm(path, metadata)), scenario.pitch),
            **metadata,
        }

    clips, rounds = [], []
    for clip in corpus:
        source = sources[clip.source.name]
        original = wave_float(source)
        reference = pitch_track(original)
        if args.measure_formants:
            voiced = (reference[1] >= 60) & (reference[1] <= 650)
            formants = FormantScorer(original, reference[0][voiced], args.formant_ceiling)
        base = {"name": clip.source.name, "corpus": clip.group}
        for scenario in scenarios:
            path, metadata = render(tool, source, run / "single" / scenario.id / source.stem,
                                    args, scenario.pitch, scenario.formant)
            if metadata["trim_samples"] != probes[scenario.id][0]["declared_samples"]:
                raise ValueError(f"Probe and renderer latency differ for {path}")
            processed = pcm_float(read_scored_pcm(path, metadata))
            output_pitch = aligned_pitch(reference, processed)
            single = {**base, "scenario": scenario.id, "shift": scenario.pitch,
                      "formant_shift": scenario.formant, "audio": path.relative_to(run).as_posix(),
                      **metadata, **pitch_errors(reference[1], output_pitch, len(processed), scenario.pitch)}
            if args.measure_formants:
                single["formants"] = formants.score(processed, output_pitch[voiced] > 0, scenario.formant)
            clips.append(single)
            back, second = render(tool, path, run / "roundtrip" / scenario.id / source.stem,
                                  args, -scenario.pitch, -scenario.formant)
            returned = pcm_float(read_scored_pcm(back, second))
            round_score = {**base, "scenario": scenario.id, "shift": scenario.pitch,
                           "formant_shift": scenario.formant, "audio": back.relative_to(run).as_posix(),
                           "first_trim_samples": metadata["trim_samples"], **second,
                           **round_trip(original, returned)}
            if args.measure_formants:
                round_score["formants"] = formants.score(returned, aligned_pitch(reference, returned)[voiced] > 0, 0)
            rounds.append(round_score)

    print("Scoring STOI and the enabled UTMOS/PESQ metrics", flush=True)
    missing = extra_metrics(run, clips, rounds, utmos, sources)
    if tools_stamp() != snapshot:
        raise RuntimeError("Evaluation source changed during the run")
    results = {"environment": environment, "algorithm": args.algorithm, "scenarios": [
                   {"id": scenario.id, "pitch": scenario.pitch, "formant": scenario.formant}
                   for scenario in scenarios
               ], "probes": probes, "clips": clips, "round_trips": rounds, "harmonic_control": checks,
               "dry_control": {"f0": dry_control, "lsd_db": dry_lsd}, "optional_status": missing}
    if args.measure_formants:
        results["formant_evaluation"] = {"ceiling_hz": args.formant_ceiling}
    (run / "results.json").write_text(json.dumps(results, ensure_ascii=False, allow_nan=False, indent=2) + "\n",
                                      encoding="utf-8")
    print(f"Wrote {run / 'results.json'}", flush=True)


if __name__ == "__main__":
    main()
