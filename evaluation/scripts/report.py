"""Summarize one evaluation run as Markdown."""
import argparse
import json
import math
import os
from pathlib import Path
import shlex
from statistics import mean

from corpus import EVALUATION, RATE, ROOT, corpus_identity
from evaluate import require_current_results
from formants import FORMANTS, result_formant_config, summarize_formant


def value(number, digits=2):
    return "—" if number is None else f"{number:.{digits}f}"


def percent(num, denom):
    return value(100 * num / denom if denom else None, 1)


def aggregate(rows, key):
    scores = [row[key] for row in rows if row.get(key) is not None]
    return f"{value(mean(scores) if scores else None, 3)} ({len(scores)}/{len(rows)})"


def by_group(rows, condition):
    for group in ("全体", *dict.fromkeys(row["corpus"] for row in rows)):
        for setting in dict.fromkeys(row[condition] for row in rows):
            yield group, setting, [row for row in rows if row[condition] == setting
                                   and (group == "全体" or row["corpus"] == group)]


def table(headers, rows):
    return ["| " + " | ".join(headers) + " |", "|" + "---|" * len(headers),
            *("| " + " | ".join(map(str, row)) + " |" for row in rows)]


def scenario_label(row):
    return f"{row['scenario']} ({row['shift']:+g}/{row['formant_shift']:+g})"


def speech_tables(clips, rounds):
    f0, mos, rt = [], [], []
    for group, scenario, rows in by_group(clips, "scenario"):
        sums = {key: sum(row[key] for row in rows) for key in (
            "frames", "ref_voiced", "both_voiced", "sum_squared_cents", "sum_cents",
            "within_100_cents", "octave_like_1100_1300", "false_voiced", "full_scale", "samples")}
        joint, voiced = sums["both_voiced"], sums["ref_voiced"]
        label = scenario_label(rows[0])
        f0.append([group, label, value(math.sqrt(sums["sum_squared_cents"] / joint) if joint else None),
                   value(sums["sum_cents"] / joint if joint else None),
                   f"{joint}/{voiced} ({percent(joint, voiced)}%)",
                   percent(sums["within_100_cents"], voiced),
                   percent(sums["octave_like_1100_1300"], joint),
                   percent(sums["false_voiced"], sums["frames"] - voiced),
                   f"{sums['full_scale']}/{sums['samples']}"])
        deltas = [{"delta": row["utmos"] - row["utmos_input"]} if "utmos" in row else {} for row in rows]
        mos.append([group, label, aggregate(rows, "utmos_input"), aggregate(rows, "utmos"),
                    aggregate(deltas, "delta")])
    for group, scenario, rows in by_group(rounds, "scenario"):
        clipped = sum(row["full_scale"] for row in rows)
        samples = sum(row["samples"] for row in rows)
        rt.append([group, scenario_label(rows[0]), *(aggregate(rows, key) for key in (
            "lsd_db", "lsd_to_8khz_db", "pesq", "stoi", "snr_db", "si_sdr_db")), f"{clipped}/{samples}"])
    return [
        "## 単方向 F0", "",
        "RMSE と平均誤差は前後とも有声のフレームを集計。±100 cent 内率の分母は原音の全有声フレーム。", "",
        *table(["コーパス", "シナリオ (ピッチ/フォルマント)", "RMSE cent", "平均 cent", "出力も有声",
                "±100 cent 内 %", "オクターブ近傍 / 両方有声 %", "出力のみ有声 / 原音無声 %", "full scale"], f0),
        "", "## 単方向の予測音質", "",
        "発話ごとのモデル予測の平均と計測本数。差は同じ発話の出力 − 原音を集計。", "",
        *table(["コーパス", "シナリオ (ピッチ/フォルマント)", "原音 UTMOS", "出力 UTMOS", "差"], mos),
        "", "## 往復変換", "", "発話ごとの平均と計測本数。高シフトでは LSD 0–8 kHz を主指標として読む。", "",
        *table(["コーパス", "シナリオ (ピッチ/フォルマント)", "LSD 全帯域 dB", "LSD 0–8 kHz dB", "PESQ-WB", "STOI",
                "SNR dB", "SI-SDR dB", "復路 full scale"], rt),
    ]


def formant_table(results):
    config = result_formant_config(results)
    if config is None:
        return []
    rows = []
    for section, mode, target_key in (
        ("clips", "単方向", "formant_shift"),
        ("round_trips", "往復", None),
    ):
        for group, scenario, clips in by_group(results[section], "scenario"):
            target = 0 if target_key is None else clips[0][target_key]
            for band in FORMANTS:
                ref, paired, shift, rmse = summarize_formant([clip["formants"][band] for clip in clips])
                semitones = None if shift is None else shift / 100
                rows.append([mode, group, scenario_label(clips[0]), band, f"{target:+g}", value(semitones),
                             value(rmse), f"{paired}/{ref}"])
    return [
        "## フォルマントシフト", "",
        f"Praat Burg の上限は原音・単方向・往復で共通の {config['ceiling_hz']:g} Hz。"
        "計測数は対応フレーム数／原音での検出数。フォルマント移動量の定量はピッチ 0 行を主に読む。", "",
        *table(["経路", "コーパス", "シナリオ (ピッチ/フォルマント)", "帯域", "目標半音", "観測平均半音",
                "目標との差 RMSE cent", "計測数"], rows), "",
    ]


def impulse_range(row, key):
    values = [item[key] for item in row["impulses"] if item[key] is not None]
    coverage = f"({len(values)}/{len(row['impulses'])})"
    if not values:
        return f"— {coverage}"
    lo, hi = min(values), max(values)
    samples = str(lo) if lo == hi else f"{lo}…{hi}"
    ms = f"{lo * 1000 / RATE:.3f}" if lo == hi else f"{lo * 1000 / RATE:.3f}…{hi * 1000 / RATE:.3f}"
    return f"{samples} / {ms} {coverage}"


def runtime_tables(probes):
    performance, delay = [], []
    for scenario, rows in probes.items():
        for row in rows:
            declared = row["declared_samples"]
            label = [scenario, row["block"]]
            performance.append([*label, row["n"], *(value(row[key]) for key in ("mean_us", "p99_us", "max_us")),
                                value(row["rtf"], 5), row["over_budget"]])
            delay.append([*label, f"{declared} / {declared * 1000 / RATE:.3f}",
                          impulse_range(row, "peak"), impulse_range(row, "onset")])
    return ["## 処理時間", "",
            *table(["シナリオ", "ブロック", "観測数", "平均 µs", "p99 µs", "最大 µs", "RTF", "ブロック時間超過数"],
                   performance),
            "", "## アルゴリズム遅延", "",
            *table(["シナリオ", "ブロック", "宣言 samples / ms", "実測ピーク samples / ms",
                    "相対 −60 dB 最初 samples / ms"], delay)]


def markdown(results, run, output):
    require_current_results(results, str(run))
    env = results["environment"]
    corpus_key, corpus_hash = corpus_identity(env, str(run))
    args = shlex.join(env["argv"])
    changes = "、".join(f"`{line.strip()}`" for line in env["tracked_changes"].splitlines())
    guide = EVALUATION / "README.md"
    try:
        guide_link = Path(os.path.relpath(guide, output.parent)).as_posix()
    except ValueError:  # The report may be on another Windows drive.
        guide_link = guide.as_uri()
    lines = [
        f"# {results['algorithm']} 評価結果", "", "## 実行条件", "",
        f"- {env['timestamp']}、48 kHz、mono PCM16、Release、オフライン",
        f"- OS {env['os']}、CPU 識別子 {env['processor']}",
        f"- {env['rustc']}、{env['cargo']}、Python {env['python']}",
        "- " + "、".join(f"{name} {version or 'なし'}" for name, version in env["packages"].items()),
        f"- Git HEAD {env['git']}、追跡ファイルの変更 {changes or 'なし'}",
        (f"- 入力一覧 SHA-256 {corpus_hash}" if corpus_key == "corpus_sha256"
         else f"- MANIFEST 選定行 SHA-256 {corpus_hash}"),
        f"- Cargo.lock SHA-256 {env['cargo_lock_sha256']}",
        f"- 指標の計算条件は [評価手順](<{guide_link}>)。",
        "", "```sh",
        f"python -X utf8 evaluation/scripts/evaluate.py {args}",
        "```", "",
        *speech_tables(results["clips"], results["round_trips"]), "",
        *formant_table(results),
        *runtime_tables(results["probes"]), "",
        "## 計測系の確認", "",
        f"- 合成原音の自己比較 F0 RMSE {results['dry_control']['f0']['rmse_cents']:.3f} cent、LSD {results['dry_control']['lsd_db']:.3f} dB。",
        "",
    ]
    checks = []
    for scenario, item in results["harmonic_control"].items():
        expected, observed = item["known_target"], item["rendered"]
        pitch = item.get("shift")
        label = scenario if pitch is None else f"{scenario} ({pitch:+g})"
        checks.append([label, value(expected["rmse_cents"], 3), value(observed["rmse_cents"], 3),
                       f"{observed['both_voiced']}/{observed['ref_voiced']}"])
    lines += table(["シナリオ", "既知の目標倍音列 RMSE cent", "DSP 出力 RMSE cent", "DSP 出力も有声"], checks)
    lines += ["", "## 欠測・生データ", ""]
    lines += [f"- {item}" for item in results["optional_status"]] or ["- 欠測した追加指標なし。"]
    run_label = run.relative_to(ROOT).as_posix() if run.is_relative_to(ROOT) else run.as_posix()
    lines.append(f"- WAV、発話別 JSON、DSP 計測ログは `{run_label}/`。")
    weights = run / "utmos-checkpoint-sha256.txt"
    if weights.exists():
        lines.append(f"- UTMOS22 Strong の重みは `utmos22_strong_step7459_v1.pt`、SHA-256 `{weights.read_text().strip()}`。")
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("run", type=Path, help="Run directory containing results.json")
    parser.add_argument("--output", type=Path, required=True, help="New Markdown file, typically under out/")
    args = parser.parse_args()
    run = args.run.resolve()
    results = json.loads((run / "results.json").read_text(encoding="utf-8"))
    contents = markdown(results, run, args.output.resolve())
    with args.output.open("x", encoding="utf-8") as report:
        report.write(contents)


if __name__ == "__main__":
    main()
