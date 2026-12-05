"""Prepare replayable single-run or blind A/B listening trials from evaluation WAVs."""
import argparse
import hashlib
import json
from pathlib import Path
import random

import numpy as np
from scipy.io.wavfile import write

from corpus import MANIFEST, RATE, verify
from evaluate import SHIFTS, wave_float


def read_run(directory, paths, shifts):
    results = json.loads((directory / "results.json").read_text(encoding="utf-8"))
    expected = hashlib.sha256(MANIFEST.read_bytes()).hexdigest()
    if results["environment"]["manifest_sha256"] != expected:
        raise ValueError(f"Manifest mismatch: {directory}")
    outputs = {(row["name"], row["shift"]): directory / row["audio"] for row in results["clips"]}
    settings = results["environment"]["argv"]
    formant = float(settings[settings.index("--formant-shift") + 1]) if "--formant-shift" in settings else 0.0
    sounds = {}
    for path in paths:
        for shift in shifts:
            key = path.name, shift
            result = outputs[key]
            if not result.is_file():
                raise FileNotFoundError(result)
            sounds[key] = result
    return sounds, {"algorithm": results["algorithm"], "formant_shift": formant,
                    "git": results["environment"]["git"], "argv": settings, "run": str(directory)}


def playback_pair(reference, candidates):
    # Estimate speech level from the same 20 ms reference blocks for all candidates.
    size = RATE // 50
    blocks = len(reference) // size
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference_run", type=Path)
    parser.add_argument("--candidate", type=Path, help="A second completed run for same-shift A/B")
    parser.add_argument("--output", type=Path, required=True, help="A new output directory")
    parser.add_argument("--shift", type=int, choices=SHIFTS, action="append", help="Repeat to select shifts")
    parser.add_argument("--seed", type=int, default=427)
    args = parser.parse_args()
    shifts = tuple(dict.fromkeys(args.shift or SHIFTS))
    paths = verify()
    files, metadata = read_run(args.reference_run.resolve(), paths, shifts)
    runs = [(files, metadata)]
    if args.candidate:
        if args.reference_run.resolve() == args.candidate.resolve():
            parser.error("Provide distinct runs for A/B")
        runs.append(read_run(args.candidate.resolve(), paths, shifts))
        if metadata["formant_shift"] != runs[1][1]["formant_shift"]:
            parser.error("A/B requires the same requested formant shift")

    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    order = [(path, shift) for path in paths for shift in shifts]
    rng = random.Random(args.seed)
    rng.shuffle(order)
    key = {}
    scores = [
        "# ブラインド試聴票", "",
        "自然さは 1（非常に不自然）〜5（自然）。摩擦・破裂、有声／無声の接続、金属音、母音のゆらぎを聴く。",
        "A/B では A・B を個別に採点し、総合の好みは A／B／同等で記録する。再生条件と試聴者 ID を記録してから始める。",
        "", "- 試聴者 ID", "- 日付・再生機器・音量", "",
        "| 試行 | 音声 | 自然さ A | 自然さ B | 好み | 気づいた箇所／時刻・症状 |",
        "|---|---|---|---|---|---|",
    ]
    for index, (source, shift) in enumerate(order, 1):
        trial = f"{index:03d}"
        trial_dir = output / trial
        trial_dir.mkdir()
        positions = list(range(len(runs)))
        rng.shuffle(positions)
        candidates = [wave_float(runs[pos][0][source.name, shift]) for pos in positions]
        pair = playback_pair(wave_float(source), candidates)
        key[trial] = {"source": source.name, "semitones": shift, "labels": {}}
        labels = []
        for label, (audio, gain), pos in zip("AB", pair, positions):
            write(trial_dir / f"{label}.wav", RATE, audio)
            labels.append(f"[{label}]({trial}/{label}.wav)")
            key[trial]["labels"][label] = {"run_index": pos, "playback_gain_db": float(20 * np.log10(gain))}
        scores.append(f"| {trial} | {' / '.join(labels)} | | | | |")
    (output / "試聴票.md").write_text("\n".join(scores) + "\n", encoding="utf-8")
    (output / "key.json").write_text(
        json.dumps({"seed": args.seed, "shifts": shifts, "runs": [meta for _, meta in runs], "trials": key},
                   ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote {len(order)} trials in {output}. Keep key.json hidden until scoring is complete.")


if __name__ == "__main__":
    main()
