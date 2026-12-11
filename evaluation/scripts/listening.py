"""Prepare replayable single-run or blind A/B listening trials from WAV files."""
import argparse
import json
from pathlib import Path
import random
import secrets
import shutil

import numpy as np
from scipy.io.wavfile import write

from corpus import RATE, list_wavs, wave_float


def collect_inputs(paths):
    files = [wav for path in paths for wav in list_wavs(path)]
    if not files:
        raise ValueError("No WAV inputs provided")
    return files


def pair_by_name(left, right):
    left_files = list_wavs(left)
    right_list = list_wavs(right)
    # Explicit file paths may differ in name; directories always pair by filename.
    if left.is_file() and right.is_file() and len(left_files) == 1 and len(right_list) == 1:
        return [(left_files[0], right_list[0])]
    right_files = {path.name: path for path in right_list}
    if len(right_files) != len(right_list):
        raise ValueError("Duplicate WAV names on the B side")
    pairs = []
    for path in left_files:
        other = right_files.get(path.name)
        if other is None:
            raise ValueError(f"Missing matching WAV for {path.name} on the B side")
        pairs.append((path, other))
    extra = sorted(set(right_files) - {path.name for path in left_files})
    if extra:
        raise ValueError(f"Extra WAV on the B side without a match: {', '.join(extra)}")
    return pairs


def playback_pair(reference, candidates):
    # Estimate speech level from the same 20 ms reference blocks for all candidates.
    size = RATE // 50
    blocks = len(reference) // size
    if blocks == 0:
        raise ValueError("Listening reference is shorter than one analysis block")
    ref_frames = reference[:blocks * size].reshape(blocks, size)
    rms = np.sqrt(np.mean(ref_frames ** 2, axis=1))
    if not np.any(rms):
        raise ValueError("Silent listening reference")
    active = rms >= rms.max() * 10 ** (-30 / 20)
    norm = []
    for samples in candidates:
        if len(samples) != len(reference):
            raise ValueError("Listening files differ in length")
        speech = samples[:blocks * size].reshape(blocks, size)[active]
        level = np.sqrt(np.mean(speech ** 2))
        gain = 10 ** (-24 / 20) / level if level else 1.0
        norm.append((samples * gain, gain))
    peak = max(np.max(np.abs(audio)) for audio, _ in norm)
    common = min(1.0, 0.95 / peak) if peak else 1.0
    return [(np.rint(audio * common * 32768).astype("<i2"), gain * common)
            for audio, gain in norm]


def listening_parser():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("inputs", nargs="*", type=Path,
                        help="WAV files or directories for single-mode listening")
    parser.add_argument("--a", type=Path, help="A side WAV/directory for A/B listening")
    parser.add_argument("--b", type=Path, help="B side WAV/directory for A/B listening")
    parser.add_argument("--ref", type=Path,
                        help="Optional reference WAV/directory for loudness matching")
    parser.add_argument("--output", type=Path, required=True, help="A new output directory")
    parser.add_argument("--seed", type=int, default=secrets.randbits(64),
                        help="Trial order seed; defaults to a fresh random value. Pass the seed from key.json to replay.")
    return parser


def build_reference_index(ref_path):
    if ref_path is None:
        return None
    # Explicit files may differ in name; directories always match by filename.
    return {
        "by_name": {path.name: path for path in list_wavs(ref_path)},
        "explicit_file": ref_path.is_file(),
    }


def resolve_reference(ref_index, primary, fallback_samples):
    if ref_index is None:
        return fallback_samples
    by_name = ref_index["by_name"]
    if primary.name in by_name:
        return wave_float(by_name[primary.name])
    if ref_index["explicit_file"] and len(by_name) == 1:
        return wave_float(next(iter(by_name.values())))
    raise ValueError(f"No reference WAV matching {primary.name}")


def plan_trials(args, parser):
    if bool(args.a) != bool(args.b):
        parser.error("Provide both --a and --b for A/B listening")
    if args.a and args.inputs:
        parser.error("Do not combine positional inputs with --a/--b")
    if not args.a and not args.inputs:
        parser.error("Provide WAV inputs, or both --a and --b")

    mode = "ab" if args.a else "single"
    try:
        order = list(pair_by_name(args.a, args.b)) if mode == "ab" else [(path,) for path in collect_inputs(args.inputs)]
        ref_index = build_reference_index(args.ref)
    except ValueError as error:
        parser.error(str(error))
    return mode, order, ref_index


def write_ab_trial(trial, trial_dir, pair_paths, ref_index, rng):
    left, right = pair_paths
    candidates = [wave_float(left), wave_float(right)]
    # Normalize against a stable source before label shuffle so seed only blinds order.
    reference = resolve_reference(ref_index, left, candidates[0])
    positions = [0, 1]
    rng.shuffle(positions)
    ordered = [candidates[pos] for pos in positions]
    rendered = playback_pair(reference, ordered)

    sources = [left, right]
    labels = {}
    for label, (audio, gain), pos in zip("AB", rendered, positions):
        write(trial_dir / f"{label}.wav", RATE, audio)
        labels[label] = {
            "source": str(sources[pos]),
            "playback_gain_db": float(20 * np.log10(gain)),
        }
    return {"sources": [str(left), str(right)], "labels": labels}, {"trial": trial, "a": str(left), "b": str(right)}


def write_single_trial(trial, trial_dir, path, ref_index):
    samples = wave_float(path)
    reference = resolve_reference(ref_index, path, samples)
    (audio, gain), = playback_pair(reference, [samples])
    write(trial_dir / "A.wav", RATE, audio)
    entry = {
        "sources": [str(path)],
        "labels": {"A": {"source": str(path), "playback_gain_db": float(20 * np.log10(gain))}},
    }
    return entry, {"trial": trial, "source": str(path)}


def write_player(playback_dir, mode, session_id, trial_ids):
    template = Path(__file__).with_name("listening_player.html").read_text(encoding="utf-8")
    session = json.dumps({"mode": mode, "id": session_id, "trials": trial_ids})
    (playback_dir / "index.html").write_text(template.replace("__SESSION__", session), encoding="utf-8")


def main():
    parser = listening_parser()
    args = parser.parse_args()
    mode, order, ref_index = plan_trials(args, parser)

    session_id = secrets.token_hex(16)
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    playback_dir = output / "player"
    playback_dir.mkdir()

    rng = random.Random(args.seed)
    rng.shuffle(order)
    trials = {}
    inputs = []
    try:
        for index, item in enumerate(order, 1):
            trial = f"{index:03d}"
            trial_dir = playback_dir / trial
            trial_dir.mkdir()
            if mode == "ab":
                entry, record = write_ab_trial(trial, trial_dir, item, ref_index, rng)
            else:
                entry, record = write_single_trial(trial, trial_dir, item[0], ref_index)
            trials[trial] = entry
            inputs.append(record)
        write_player(playback_dir, mode, session_id, list(trials))
        metadata = {
            "mode": mode,
            "session_id": session_id,
            "seed": args.seed,
            "inputs": inputs,
            "trials": trials,
        }
        (output / "key.json").write_text(json.dumps(metadata, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    except ValueError as error:
        shutil.rmtree(output, ignore_errors=True)
        parser.error(str(error))

    print(f"Wrote {len(order)} trials in {output}. Keep key.json hidden until scoring is complete.")
    print(f"Open {playback_dir / 'index.html'} to listen and share answers.")


if __name__ == "__main__":
    main()
