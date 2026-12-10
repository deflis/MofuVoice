"""Prepare replayable single-run or blind A/B listening trials from evaluation WAVs."""
import argparse
import json
from pathlib import Path
import random
import secrets

import numpy as np
from scipy.io.wavfile import write

from corpus import RATE, corpus_identity, load_corpus, read_scored_pcm
from evaluate import ALL_KNOWN_SCENARIOS, FORMANT_ONLY_SCENARIOS, SCENARIOS, pcm_float, require_current_results

DEFAULT_LISTENING = tuple(scenario.id for scenario in SCENARIOS)
FORMANT_LISTENING = tuple(scenario.id for scenario in FORMANT_ONLY_SCENARIOS)
KNOWN_LISTENING = (*DEFAULT_LISTENING, *FORMANT_LISTENING)


def read_run(directory, paths, scenarios, corpus_metadata):
    results = json.loads((directory / "results.json").read_text(encoding="utf-8"))
    require_current_results(results, str(directory))
    expected = corpus_identity(corpus_metadata, "Selected corpus")
    if corpus_identity(results["environment"], str(directory)) != expected:
        raise ValueError(f"Corpus mismatch: {directory} was evaluated on a different corpus than the one selected "
                         "here. Pass the --corpus-dir used for that run, or rerun evaluate.py on this corpus.")
    outputs = {(row["name"], row["scenario"]): row for row in results["clips"]}
    settings = results["environment"]["argv"]
    sounds = {}
    for path in paths:
        for scenario in scenarios:
            key = path.name, scenario
            row = outputs.get(key)
            if row is None:
                hint = ""
                if scenario in FORMANT_LISTENING:
                    hint = " Run evaluate.py with --measure-formants to include pitch-0 formant scenarios."
                raise ValueError(f"{directory}: missing scenario {scenario} audio for {path.name}.{hint}")
            result = directory / row["audio"]
            if not result.is_file():
                raise FileNotFoundError(result)
            sounds[key] = result, row
    return sounds, {"algorithm": results["algorithm"], "scenarios": [
                        {"id": row["id"], "pitch": row["pitch"], "formant": row["formant"]}
                        for row in results.get("scenarios", [])
                    ], "git": results["environment"]["git"], "argv": settings, "run": str(directory)}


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


def listening_parser():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference_run", type=Path)
    parser.add_argument("--candidate", type=Path, help="A second completed run for same-scenario A/B")
    parser.add_argument("--output", type=Path, required=True, help="A new output directory")
    parser.add_argument("--corpus-dir", type=Path, help="Directory of mono 48 kHz PCM16 WAV files")
    parser.add_argument("--scenario", choices=KNOWN_LISTENING, action="append",
                        help="Repeat to select scenarios; pitch-0 IDs require --measure-formants")
    parser.add_argument("--seed", type=int, default=secrets.randbits(64),
                        help="Trial order seed; defaults to a fresh random value. Pass the seed from key.json to replay.")
    return parser


def main():
    parser = listening_parser()
    args = parser.parse_args()
    scenarios = tuple(dict.fromkeys(args.scenario or DEFAULT_LISTENING))
    corpus, corpus_metadata = load_corpus(args.corpus_dir)
    paths = [clip.source for clip in corpus]
    directories = [args.reference_run.resolve()]
    if args.candidate:
        directories.append(args.candidate.resolve())
        if directories[0] == directories[1]:
            parser.error("Provide distinct runs for A/B")
    try:
        runs = [read_run(directory, paths, scenarios, corpus_metadata) for directory in directories]
    except ValueError as error:
        parser.error(str(error))
    if len(runs) == 2 and runs[0][1]["scenarios"] != runs[1][1]["scenarios"]:
        parser.error("A/B requires the same evaluation scenario set")

    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    order = [(clip, scenario) for clip in corpus for scenario in scenarios]
    rng = random.Random(args.seed)
    rng.shuffle(order)
    key = {}
    session_id = secrets.token_hex(16) if args.candidate else None
    playback_dir = output / "player" if args.candidate else output
    if args.candidate:
        playback_dir.mkdir()
    scores = [
        "# ブラインド試聴票", "",
        "採点は DSP 起因の劣化（金属音・ガビつき・歯擦音崩れ・母音のゆらぎ・有声／無声の接続不良）の少なさで行う。",
        "地声のまま高シフトしたときの声質そのものの違和感や好みは採点基準に含めない。",
        "自然さは 1（非常に不自然）〜5（自然）。A/B では A・B を個別に採点し、総合の好みは A／B／同等で記録する。",
        "再生条件と試聴者 ID を記録してから始める。",
        "", "- 試聴者 ID", "- 日付・再生機器・音量", "",
        "| 試行 | 音声 | 自然さ A | 自然さ B | 好み | 気づいた箇所／時刻・症状 |",
        "|---|---|---|---|---|---|",
    ]
    for index, (clip, scenario_id) in enumerate(order, 1):
        source = clip.source
        trial = f"{index:03d}"
        trial_dir = playback_dir / trial
        trial_dir.mkdir()
        positions = list(range(len(runs)))
        rng.shuffle(positions)
        candidates = [pcm_float(read_scored_pcm(*runs[pos][0][source.name, scenario_id])) for pos in positions]
        pair = playback_pair(pcm_float(clip.read()), candidates)
        scenario = ALL_KNOWN_SCENARIOS[scenario_id]
        key[trial] = {"source": source.name, "scenario": scenario_id, "semitones": scenario.pitch,
                      "formant_shift": scenario.formant, "labels": {}}
        labels = []
        for label, (audio, gain), pos in zip("AB", pair, positions):
            write(trial_dir / f"{label}.wav", RATE, audio)
            labels.append(f"[{label}]({trial_dir.relative_to(output).as_posix()}/{label}.wav)")
            key[trial]["labels"][label] = {"run_index": pos, "playback_gain_db": float(20 * np.log10(gain))}
        scores.append(f"| {trial} | {' / '.join(labels)} | | | | |")
    (output / "試聴票.md").write_text("\n".join(scores) + "\n", encoding="utf-8")
    metadata = {"seed": args.seed, "scenarios": scenarios, "runs": [meta for _, meta in runs], "trials": key}
    if session_id is not None:
        metadata["session_id"] = session_id
        template = Path(__file__).with_name("listening_player.html").read_text(encoding="utf-8")
        session = json.dumps({"id": session_id, "trials": list(key)})
        (playback_dir / "index.html").write_text(template.replace("__SESSION__", session), encoding="utf-8")
    (output / "key.json").write_text(json.dumps(metadata, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote {len(order)} trials in {output}. Keep key.json hidden until scoring is complete.")
    if session_id is not None:
        print(f"Open {playback_dir / 'index.html'} to listen and share answers.")


if __name__ == "__main__":
    main()
