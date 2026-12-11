"""Score 48 kHz mono PCM16 WAV pairs with reusable offline metrics."""
import argparse
from contextlib import contextmanager
import errno
import hashlib
from importlib.util import find_spec
import json
import os
from pathlib import Path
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

from corpus import EVALUATION, MIN_EVALUATION_FRAMES, RATE, list_wavs, read_pcm, wave_float

if sys.platform == "win32":
    import msvcrt
else:
    import fcntl

# PESQ is opt-in (setup:pesq). An installed but broken package must still fail on import.
if find_spec("pesq") is None:
    pesq = None
else:
    from pesq import pesq

EDGE = RATE // 10
FORMANTS = ("F1", "F2", "F3")
DEFAULT_CEILING = 6000
MIN_CEILING = 200
MAX_CEILING = RATE // 2
UTMOS_REVISION = "ed25eacbfa42b99156c36ebec67a733b5dbb9b79"
UTMOS_CHECKPOINT = "utmos22_strong_step7459_v1.pt"
UTMOS_SHA256 = "38aa51ab79e2a4e09a1449758a4b37e9cbb2e8235a49662a732d33a9ba1e9bff"


def prepare_json_output(output):
    if output is None:
        return
    if output.exists():
        raise FileExistsError(f"Refusing to overwrite existing output: {output}")
    output.parent.mkdir(parents=True, exist_ok=True)


def dump_json(payload, output):
    text = json.dumps(payload, ensure_ascii=False, allow_nan=False, indent=2) + "\n"
    if output is None:
        sys.stdout.write(text)
    else:
        prepare_json_output(output)
        with output.open("x", encoding="utf-8") as handle:
            handle.write(text)


def pair_wavs(reference, processed):
    refs = list_wavs(reference)
    outs = list_wavs(processed)
    # Explicit file paths may differ in name; directories always pair by filename.
    if reference.is_file() and processed.is_file() and len(refs) == 1 and len(outs) == 1:
        return [(refs[0], outs[0])]
    by_name = {path.name: path for path in outs}
    if len(by_name) != len(outs):
        raise ValueError(f"Duplicate WAV names under {processed}")
    pairs = []
    for ref in refs:
        out = by_name.get(ref.name)
        if out is None:
            raise ValueError(f"Missing processed WAV for {ref.name} under {processed}")
        pairs.append((ref, out))
    extra = sorted(set(by_name) - {ref.name for ref in refs})
    if extra:
        raise ValueError(f"Extra processed WAV without reference under {processed}: {', '.join(extra)}")
    return pairs


def load_wav_pair(reference, processed):
    ref = wave_float(reference)
    out = wave_float(processed)
    if len(ref) != len(out):
        raise ValueError(f"Length mismatch: {reference} ({len(ref)}) vs {processed} ({len(out)})")
    return ref, out


def score_pairs(reference, processed, scorer):
    rows = [scorer(ref, out) for ref, out in pair_wavs(reference, processed)]
    # Keep a stable {"pairs": ...} shape for directory inputs, even with one WAV.
    if reference.is_file() and processed.is_file():
        return rows[0]
    return {"pairs": rows}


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
    with path.open("a+b") as handle:
        if not try_lock(handle):
            print(f"Waiting for another process to release {path}", file=sys.stderr, flush=True)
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


def pitch_track(samples):
    pitch = parselmouth.Sound(samples, sampling_frequency=RATE).to_pitch_ac(
        time_step=0.01, pitch_floor=45, pitch_ceiling=1400,
    )
    times, hz = pitch.xs(), pitch.selected_array["frequency"]
    keep = (times >= EDGE / RATE) & (times < (len(samples) - EDGE) / RATE)
    return times[keep], hz[keep]


def aligned_pitch(reference, processed):
    t_ref, _ = reference
    t_out, f_out = pitch_track(processed)
    if len(t_ref) != len(t_out) or not np.allclose(t_ref, t_out, rtol=0, atol=1e-9):
        raise ValueError("Praat time grids differ")
    return f_out


def pitch_errors(f_ref, f_out, sample_count, semitones):
    eligible = (f_ref == 0) | ((f_ref >= 60) & (f_ref <= 650))
    f_ref, f_out = f_ref[eligible], f_out[eligible]
    valid = (f_ref > 0) & (f_out > 0)
    cents = 1200 * np.log2(f_out[valid] / f_ref[valid]) - 100 * semitones
    return {
        "samples": sample_count,
        "frames": len(f_ref),
        "ref_voiced": int(np.count_nonzero(f_ref)),
        "out_voiced": int(np.count_nonzero(f_out)),
        "both_voiced": len(cents),
        "false_voiced": int(np.count_nonzero((f_ref == 0) & (f_out > 0))),
        "over_100_cents": int(np.count_nonzero(np.abs(cents) > 100)),
        "within_100_cents": int(np.count_nonzero(np.abs(cents) <= 100)),
        "octave_like_1100_1300": int(np.count_nonzero((np.abs(cents) >= 1100) & (np.abs(cents) <= 1300))),
        "sum_cents": float(np.sum(cents)),
        "sum_squared_cents": float(np.sum(cents ** 2)),
        "rmse_cents": float(np.sqrt(np.mean(cents ** 2))) if len(cents) else None,
        "mean_cents": float(np.mean(cents)) if len(cents) else None,
    }


def score_f0(reference, processed, target_pitch):
    ref, out = load_wav_pair(reference, processed)
    track = pitch_track(ref)
    return {
        "reference": str(reference),
        "processed": str(processed),
        "target_pitch": target_pitch,
        **pitch_errors(track[1], aligned_pitch(track, out), len(out), target_pitch),
    }


def round_trip(reference, result):
    if len(reference) < MIN_EVALUATION_FRAMES:
        raise ValueError(f"Expected at least {MIN_EVALUATION_FRAMES} frames, got {len(reference)}")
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


def score_row(metric, label, compute):
    try:
        score = float(compute())
    except Exception as error:
        raise RuntimeError(f"{metric} failed for {label}: {type(error).__name__}: {error}") from error
    if not np.isfinite(score):
        raise ValueError(f"Non-finite {metric} score {score} for {label}")
    return score


def strict_stoi(ref, out):
    with warnings.catch_warnings():
        warnings.simplefilter("error", RuntimeWarning)
        return stoi(ref, out, RATE)


def score_roundtrip(reference, processed):
    ref, out = load_wav_pair(reference, processed)
    scores = {
        "reference": str(reference),
        "processed": str(processed),
        **round_trip(ref, out),
    }
    ref_edge, out_edge = ref[EDGE:-EDGE], out[EDGE:-EDGE]
    label = f"{reference.name}->{processed.name}"
    scores["stoi"] = score_row("STOI", label, lambda: strict_stoi(ref_edge, out_edge))
    if pesq is None:
        scores["pesq"] = None
        scores["pesq_status"] = (
            "PESQ skipped: the optional pesq package is not installed (mise -C evaluation run setup:pesq)."
        )
    else:
        scores["pesq"] = score_row(
            "PESQ",
            label,
            lambda: pesq(16000, resample_poly(ref_edge, 1, 3), resample_poly(out_edge, 1, 3), "wb"),
        )
    return scores


def track_formants(samples, times, ceiling):
    if not len(times):
        return np.empty((len(FORMANTS), 0))
    track = parselmouth.Sound(samples, sampling_frequency=RATE).to_formant_burg(
        time_step=0.01,
        max_number_of_formants=5,
        maximum_formant=ceiling,
        window_length=0.025,
        pre_emphasis_from=50,
    )
    return np.array([[track.get_value_at_time(band, time) for time in times]
                     for band in range(1, len(FORMANTS) + 1)])


def formant_errors(reference, output, output_voiced, semitones):
    scores = {}
    for name, before, after in zip(FORMANTS, reference, output, strict=True):
        ref_valid = np.isfinite(before) & (before > 0)
        paired = ref_valid & output_voiced & np.isfinite(after) & (after > 0)
        shifts = 1200 * np.log2(after[paired] / before[paired])
        mean_shift = float(shifts.mean()) if len(shifts) else None
        rmse = float(np.sqrt(np.mean((shifts - 100 * semitones) ** 2))) if len(shifts) else None
        scores[name] = {
            "reference_frames": int(ref_valid.sum()),
            "paired_frames": len(shifts),
            "mean_shift_cents": mean_shift,
            "rmse_cents": rmse,
            "sum_shift_cents": float(shifts.sum()),
            "sum_squared_error_cents": float(np.sum((shifts - 100 * semitones) ** 2)),
        }
    return scores


def score_formants(reference, processed, target_formant, ceiling):
    if not MIN_CEILING <= ceiling <= MAX_CEILING:
        raise ValueError(f"--ceiling must be between {MIN_CEILING} and {MAX_CEILING} Hz")
    ref, out = load_wav_pair(reference, processed)
    track = pitch_track(ref)
    voiced = (track[1] >= 60) & (track[1] <= 650)
    times = track[0][voiced]
    reference_formants = track_formants(ref, times, ceiling)
    output_voiced = aligned_pitch(track, out)[voiced] > 0
    measured = track_formants(out, times, ceiling)
    return {
        "reference": str(reference),
        "processed": str(processed),
        "target_formant": target_formant,
        "ceiling_hz": ceiling,
        "formants": formant_errors(reference_formants, measured, output_voiced, target_formant),
    }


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
        raise RuntimeError(
            "utmos needs the pinned torch packages. Run `mise -C evaluation run setup:utmos`."
        ) from error
    torch.set_num_threads(2)
    torch.hub.set_dir(str(EVALUATION / ".cache" / "torch" / "hub"))
    hub = Path(torch.hub.get_dir())
    checkpoint = hub / "checkpoints" / UTMOS_CHECKPOINT
    with exclusive_lock(hub / ".utmos.lock"):
        if not checkpoint.exists():
            download_utmos_checkpoint(checkpoint)
        weights = file_sha256(checkpoint)
        if weights != UTMOS_SHA256:
            raise ValueError(
                f"UTMOS checkpoint {checkpoint} has SHA-256 {weights}, expected {UTMOS_SHA256}. "
                "Delete it and rerun to download it again."
            )
        repository = f"tarepan/SpeechMOS:{UTMOS_REVISION}"
        try:
            model = torch.hub.load(repository, "utmos22_strong", trust_repo=True, skip_validation=True)
        except Exception as error:
            raise RuntimeError(
                f"Could not load utmos22_strong from torch.hub {repository} (hub dir {hub}): "
                f"{type(error).__name__}: {error}"
            ) from error
    return model.eval().cpu(), weights


def score_utmos(paths):
    import torch

    model, weights = load_utmos()
    rows = []
    with torch.inference_mode():
        for path in paths:
            for wav in list_wavs(path):
                samples = wave_float(wav)
                waveform = torch.from_numpy(samples.astype(np.float32))[None, :]
                score = float(model(waveform, RATE).item())
                if not np.isfinite(score):
                    raise ValueError(f"Non-finite UTMOS prediction {score} for {wav}")
                rows.append({"path": str(wav), "utmos": score})
    return {"checkpoint_sha256": weights, "scores": rows}


def parse_probe(log, block):
    latency = None
    impulses, durations = [], []
    for line in log.splitlines():
        kind, *fields = line.split(",")
        if kind == "declared":
            latency = int(fields[0])
        elif kind == "impulse":
            offset, onset, peak, amplitude = fields
            impulses.append({
                "offset": int(offset),
                "onset": None if onset == "NA" else int(onset),
                "peak": None if peak == "NA" else int(peak),
                "amplitude": float(amplitude),
            })
        elif kind == "block":
            durations.append(int(fields[1]) / 1000)
    if latency is None or not durations or len(impulses) != 8:
        raise ValueError(f"Incomplete probe output for block {block}")
    budget_us = block * 1e6 / RATE
    return {
        "block": block,
        "declared_samples": latency,
        "impulses": impulses,
        "n": len(durations),
        "mean_us": float(np.mean(durations)),
        "p99_us": float(np.quantile(durations, 0.99, method="higher")),
        "max_us": max(durations),
        "rtf": float(np.mean(durations) / budget_us),
        "over_budget": sum(x > budget_us for x in durations),
    }


def run_probe(tool, block, wavs, dsp_args):
    paths = [path for item in wavs for path in list_wavs(item)]
    samples = [read_pcm(path) for path in paths]
    payload = struct.pack("<I", len(samples)) + b"".join(
        struct.pack("<I", len(pcm) // 2) + pcm for pcm in samples
    )
    command = [str(tool), "probe", str(block), *dsp_args]
    result = subprocess.run(command, input=payload, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False)
    errors = result.stderr.decode("utf-8", errors="replace")
    if result.returncode:
        raise RuntimeError(
            f"Exit {result.returncode} from {command!r}\n"
            f"stderr (last 4000 characters):\n{errors[-4000:]}"
        )
    sys.stderr.write(errors)
    log = result.stdout.decode("utf-8", errors="replace")
    return {
        "tool": str(tool),
        "wavs": [str(path) for path in paths],
        "dsp_args": list(dsp_args),
        **parse_probe(log, block),
        "raw_log": log,
    }


def write_harmonic(path, frequency, duration):
    path = path.resolve()
    path.parent.mkdir(parents=True, exist_ok=True)
    t = np.arange(int(duration * RATE)) / RATE
    signal = sum(np.sin(2 * np.pi * frequency * h * t) / h for h in range(1, 7)) * 0.2
    signal *= np.clip(np.minimum(t, duration - t) / 0.02, 0, 1)
    write_wav(path, RATE, np.rint(signal * 32768).astype("<i2"))
    return {"path": str(path), "frequency_hz": frequency, "duration_s": duration, "rate": RATE}


def build_parser():
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    f0 = subparsers.add_parser("f0", help="Score single-pass F0 accuracy")
    f0.add_argument("reference", type=Path)
    f0.add_argument("processed", type=Path)
    f0.add_argument("--target-pitch", type=float, required=True)
    f0.add_argument("--output", type=Path)

    roundtrip = subparsers.add_parser("roundtrip", help="Score round-trip restoration metrics")
    roundtrip.add_argument("reference", type=Path)
    roundtrip.add_argument("processed", type=Path)
    roundtrip.add_argument("--output", type=Path)

    formants = subparsers.add_parser("formants", help="Score F1–F3 shift accuracy")
    formants.add_argument("reference", type=Path)
    formants.add_argument("processed", type=Path)
    formants.add_argument("--target-formant", type=float, required=True)
    formants.add_argument("--ceiling", type=float, default=DEFAULT_CEILING)
    formants.add_argument("--output", type=Path)

    utmos = subparsers.add_parser("utmos", help="Predict UTMOS for one or more WAV paths")
    utmos.add_argument("paths", nargs="+", type=Path)
    utmos.add_argument("--output", type=Path)

    probe = subparsers.add_parser("probe", help="Run mofu-eval probe and summarize timing/latency")
    probe.add_argument("--tool", type=Path, required=True)
    probe.add_argument("--block", type=int, choices=(128, 512), required=True)
    probe.add_argument("--wavs", nargs="+", type=Path, required=True)
    probe.add_argument("--output", type=Path)
    probe.add_argument("dsp_args", nargs=argparse.REMAINDER)

    harmonic = subparsers.add_parser("harmonic", help="Write a synthetic harmonic control WAV")
    harmonic.add_argument("output_wav", type=Path)
    harmonic.add_argument("--freq", type=float, default=160.0)
    harmonic.add_argument("--duration", type=float, default=2.0)
    harmonic.add_argument("--output", type=Path, help="Optional JSON metadata path")
    return parser


def run_command(args):
    if args.command == "f0":
        return score_pairs(args.reference, args.processed, lambda ref, out: score_f0(ref, out, args.target_pitch))
    if args.command == "roundtrip":
        return score_pairs(args.reference, args.processed, score_roundtrip)
    if args.command == "formants":
        return score_pairs(
            args.reference,
            args.processed,
            lambda ref, out: score_formants(ref, out, args.target_formant, args.ceiling),
        )
    if args.command == "utmos":
        return score_utmos(args.paths)
    if args.command == "probe":
        dsp_args = args.dsp_args[1:] if args.dsp_args[:1] == ["--"] else args.dsp_args
        return run_probe(args.tool.resolve(strict=True), args.block, args.wavs, dsp_args)
    if args.command == "harmonic":
        return write_harmonic(args.output_wav, args.freq, args.duration)
    raise ValueError(f"Unknown command {args.command}")


def main():
    parser = build_parser()
    args = parser.parse_args()
    # Fail before long work (utmos / probe / Praat) if --output already exists.
    prepare_json_output(args.output)
    dump_json(run_command(args), args.output)


if __name__ == "__main__":
    main()
