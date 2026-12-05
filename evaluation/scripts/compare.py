"""Compare two evaluation runs, excluding machine-dependent processing times."""
import argparse
import json
import math
from pathlib import Path


def equal(left, right, label):
    if left != right:
        raise ValueError(f"{label}: {left!r} != {right!r}")


def close(left, right, tolerance, label):
    if left is None or right is None:
        equal(left, right, label)
    elif not math.isclose(left, right, rel_tol=0, abs_tol=tolerance):
        raise ValueError(f"{label}: {left} vs {right} (tolerance {tolerance})")


def settings(argv):
    index = argv.index("--output")
    return argv[:index] + argv[index + 2:]


def compare(left, right):
    equal(left["algorithm"], right["algorithm"], "algorithm")
    a, b = left["environment"], right["environment"]
    for key in ("git", "manifest_sha256", "cargo_lock_sha256", "rustc", "cargo", "python", "packages"):
        equal(a[key], b[key], key)
    equal(settings(a["argv"]), settings(b["argv"]), "evaluation options")

    for section, identifier, exact, approximate in (
        ("clips", "shift", ("samples", "frames", "ref_voiced", "both_voiced", "out_voiced",
                            "false_voiced", "trim_samples", "full_scale"),
         {"rmse_cents": 0.01, "utmos": 0.001, "utmos_input": 0.001}),
        ("round_trips", "k", ("samples", "trim_samples", "first_trim_samples", "active_lsd_frames"),
         {"lsd_db": 0.001, "lsd_to_8khz_db": 0.001, "sdr_db": 0.001, "si_sdr_db": 0.001,
          "stoi": 0.001, "pesq": 0.001}),
    ):
        rows, repeated = left[section], right[section]
        equal(len(rows), len(repeated), section)
        for first, second in zip(rows, repeated):
            label = f"{section}/{first['name']}/{first[identifier]}"
            for key in ("name", identifier, *exact):
                equal(first[key], second[key], f"{label}/{key}")
            for key, tolerance in approximate.items():
                if key in first or key in second:
                    equal(key in first, key in second, f"{label}/{key} coverage")
                    close(first[key], second[key], tolerance, f"{label}/{key}")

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
    print("Repeatability check passed. Timing is excluded; missing optional scores are listed in each report.")


if __name__ == "__main__":
    main()
