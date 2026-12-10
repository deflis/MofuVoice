"""Prepare replayable single-run or blind A/B listening trials from WAV files."""
import argparse
import json
from pathlib import Path
import random
import secrets

import numpy as np
from scipy.io.wavfile import write

from corpus import RATE, read_pcm


def pcm_float(pcm):
    return np.frombuffer(pcm, dtype="<i2").astype(np.float64) / 32768


def list_wavs(path):
    path = path.resolve(strict=True)
    if path.is_file():
        if path.suffix.lower() != ".wav":
            raise ValueError(f"Expected a .wav file: {path}")
        return [path]
    paths = sorted((item for item in path.iterdir()
                    if item.is_file() and item.suffix.lower() == ".wav"),
                   key=lambda item: item.name)
    if not paths:
        raise ValueError(f"No WAV files in {path}")
    return paths


def collect_inputs(paths):
    files = []
    for path in paths:
        files.extend(list_wavs(path))
    if not files:
        raise ValueError("No WAV inputs provided")
    return files


def pair_by_name(left, right):
    left_files = list_wavs(left)
    right_list = list_wavs(right)
    right_files = {path.name: path for path in right_list}
    if len(right_files) != len(right_list):
        raise ValueError("Duplicate WAV names on the B side")
    pairs = []
    for path in left_files:
        other = right_files.get(path.name)
        if other is None:
            raise ValueError(f"Missing matching WAV for {path.name} on the B side")
        pairs.append((path, other))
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


def resolve_reference(ref_path, primary, fallback_samples):
    if ref_path is None:
        return fallback_samples
    refs = {path.name: path for path in list_wavs(ref_path)}
    if primary.name in refs:
        return pcm_float(read_pcm(refs[primary.name]))
    if len(refs) == 1:
        return pcm_float(read_pcm(next(iter(refs.values()))))
    raise ValueError(f"No reference WAV matching {primary.name} under {ref_path}")


def main():
    parser = listening_parser()
    args = parser.parse_args()
    if bool(args.a) != bool(args.b):
        parser.error("Provide both --a and --b for A/B listening")
    if args.a and args.inputs:
        parser.error("Do not combine positional inputs with --a/--b")
    if not args.a and not args.inputs:
        parser.error("Provide WAV inputs, or both --a and --b")

    mode = "ab" if args.a else "single"
    session_id = secrets.token_hex(16)
    try:
        if mode == "ab":
            order = list(pair_by_name(args.a, args.b))
        else:
            order = [(path,) for path in collect_inputs(args.inputs)]
    except ValueError as error:
        parser.error(str(error))

    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    playback_dir = output / "player"
    playback_dir.mkdir()

    rng = random.Random(args.seed)
    rng.shuffle(order)
    key = {}
    inputs = []
    try:
        for index, item in enumerate(order, 1):
            trial = f"{index:03d}"
            trial_dir = playback_dir / trial
            trial_dir.mkdir()
            if mode == "ab":
                left, right = item
                candidates = [pcm_float(read_pcm(left)), pcm_float(read_pcm(right))]
                positions = [0, 1]
                rng.shuffle(positions)
                ordered = [candidates[pos] for pos in positions]
                reference = resolve_reference(args.ref, left, ordered[0])
                pair = playback_pair(reference, ordered)
                sources = [left, right]
                key[trial] = {"sources": [str(left), str(right)], "labels": {}}
                for label, (audio, gain), pos in zip("AB", pair, positions):
                    write(trial_dir / f"{label}.wav", RATE, audio)
                    key[trial]["labels"][label] = {
                        "source": str(sources[pos]),
                        "playback_gain_db": float(20 * np.log10(gain)),
                    }
                inputs.append({"trial": trial, "a": str(left), "b": str(right)})
            else:
                (path,) = item
                samples = pcm_float(read_pcm(path))
                reference = resolve_reference(args.ref, path, samples)
                (audio, gain), = playback_pair(reference, [samples])
                write(trial_dir / "A.wav", RATE, audio)
                key[trial] = {
                    "sources": [str(path)],
                    "labels": {"A": {"source": str(path), "playback_gain_db": float(20 * np.log10(gain))}},
                }
                inputs.append({"trial": trial, "source": str(path)})
    except ValueError as error:
        parser.error(str(error))

    template = Path(__file__).with_name("listening_player.html").read_text(encoding="utf-8")
    session = json.dumps({"mode": mode, "id": session_id, "trials": list(key)})
    (playback_dir / "index.html").write_text(template.replace("__SESSION__", session), encoding="utf-8")
    metadata = {
        "mode": mode,
        "session_id": session_id,
        "seed": args.seed,
        "inputs": inputs,
        "trials": key,
    }
    (output / "key.json").write_text(json.dumps(metadata, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote {len(order)} trials in {output}. Keep key.json hidden until scoring is complete.")
    print(f"Open {playback_dir / 'index.html'} to listen and share answers.")


if __name__ == "__main__":
    main()
