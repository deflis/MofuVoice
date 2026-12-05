"""Compare two evaluation runs, excluding machine-dependent processing times."""
import argparse
import json
import math
from pathlib import Path

from corpus import CORPUS_HASH_KEYS, read_scored_pcm
from evaluate import evaluation_parser
from formants import FORMANTS, result_formant_config, summarize_formant


def equal(left, right, label):
    if left != right:
        raise ValueError(f"{label}: {left!r} != {right!r}")


def close(left, right, tolerance, label):
    if left is None or right is None:
        equal(left, right, label)
    elif not math.isclose(left, right, rel_tol=0, abs_tol=tolerance):
        raise ValueError(f"{label}: {left} vs {right} (tolerance {tolerance})")


def settings(argv):
    args = evaluation_parser().parse_args(argv)
    return args.formant_shift, args.utmos, args.dsp_args, args.measure_formants, (
        args.formant_ceiling if args.measure_formants else None
    )


F0_COUNTS = ("samples", "frames", "ref_voiced", "both_voiced", "out_voiced", "false_voiced",
             "within_100_cents", "octave_like_1100_1300")


def compare_f0(left, right, label):
    for key in F0_COUNTS:
        equal(left[key], right[key], f"{label}/{key}")
    close(left["rmse_cents"], right["rmse_cents"], 0.01, f"{label}/RMSE cents")
    if voiced := left["both_voiced"]:
        close(left["sum_cents"] / voiced, right["sum_cents"] / voiced,
              0.01, f"{label}/mean signed cents")
        close(math.sqrt(left["sum_squared_cents"] / voiced),
              math.sqrt(right["sum_squared_cents"] / voiced),
              0.01, f"{label}/reported RMSE cents")


def compare(left, right):
    formant_config = result_formant_config(left)
    equal(formant_config, result_formant_config(right), "formant evaluation settings")
    equal(left["algorithm"], right["algorithm"], "algorithm")
    a, b = left["environment"], right["environment"]
    for key in ("git", "cargo_lock_sha256", "rustc", "cargo", "python", "packages"):
        equal(a[key], b[key], key)
    for key in CORPUS_HASH_KEYS:
        equal(a.get(key), b.get(key), key)
    if "source_changes_sha256" in a or "source_changes_sha256" in b:
        equal(a.get("source_changes_sha256"), b.get("source_changes_sha256"), "source changes")
    elif a["tracked_changes"] or b["tracked_changes"]:
        raise ValueError("Older dirty runs lack a source fingerprint")
    equal(settings(a["argv"]), settings(b["argv"]), "evaluation options")
    equal(formant_config is not None, evaluation_parser().parse_args(a["argv"]).measure_formants,
          "formant evaluation coverage")

    for section, identifier, exact, approximate, optional in (
        ("clips", "shift", ("trim_samples", "full_scale"),
         {}, {"utmos": 0.001, "utmos_input": 0.001}),
        ("round_trips", "k", ("samples", "trim_samples", "first_trim_samples", "active_lsd_frames", "full_scale"),
         {"lsd_db": 0.001, "lsd_to_8khz_db": 0.001, "sdr_db": 0.001, "si_sdr_db": 0.001},
         {"stoi": 0.001, "pesq": 0.001}),
    ):
        rows, repeated = left[section], right[section]
        equal(len(rows), len(repeated), section)
        for first, second in zip(rows, repeated):
            label = f"{section}/{first['name']}/{first[identifier]}"
            for key in ("name", identifier, *exact):
                equal(first[key], second[key], f"{label}/{key}")
            for key, tolerance in approximate.items():
                close(first[key], second[key], tolerance, f"{label}/{key}")
            for key, tolerance in optional.items():
                if key in first or key in second:
                    equal(key in first, key in second, f"{label}/{key} coverage")
                    close(first[key], second[key], tolerance, f"{label}/{key}")
            if section == "clips":
                compare_f0(first, second, label)
            if formant_config is not None:
                for band in FORMANTS:
                    before = summarize_formant([first["formants"][band]])
                    after = summarize_formant([second["formants"][band]])
                    equal(before[:2], after[:2], f"{label}/{band} frame counts")
                    close(before[2], after[2], 0.01, f"{label}/{band} mean shift cents")
                    close(before[3], after[3], 0.01, f"{label}/{band} RMSE cents")

    compare_f0(left["dry_control"]["f0"], right["dry_control"]["f0"], "dry control")
    close(left["dry_control"]["lsd_db"], right["dry_control"]["lsd_db"], 0.001, "dry control LSD")
    equal(left["harmonic_control"].keys(), right["harmonic_control"].keys(), "harmonic shifts")
    for shift, first in left["harmonic_control"].items():
        second = right["harmonic_control"][shift]
        for key in ("known_target", "rendered"):
            compare_f0(first[key], second[key], f"harmonic {shift}/{key}")
        for key in ("samples", "trim_samples", "full_scale"):
            equal(first[key], second[key], f"harmonic {shift}/{key}")

    equal(left["probes"].keys(), right["probes"].keys(), "probe pitch settings")
    for shift, probes in left["probes"].items():
        def positions(rows):
            return [(row["block"], row["n"], row["declared_samples"],
                     [(pulse["offset"], pulse["peak"], pulse["onset"]) for pulse in row["impulses"]])
                    for row in rows]
        equal(positions(probes), positions(right["probes"][shift]), f"{shift} impulse positions")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("runs", nargs=2, type=Path, help="Two complete run directories")
    args = parser.parse_args()
    results = [json.loads((run / "results.json").read_text(encoding="utf-8")) for run in args.runs]
    compare(*results)
    for run, result in zip(args.runs, results):
        require_hash = result["environment"].get("scored_pcm_sha256", False)
        if not require_hash:
            print(f"Legacy output has no required PCM hashes: {run}")
        for section in ("clips", "round_trips"):
            for row in result[section]:
                read_scored_pcm(run / row["audio"], row, require_hash)
        for shift, row in result["harmonic_control"].items():
            read_scored_pcm(run / "control" / f"{int(shift):+d}" / "processed.wav", row, require_hash)
    print("Repeatability check passed. Timing is excluded; missing optional scores are listed in each report.")


if __name__ == "__main__":
    main()
