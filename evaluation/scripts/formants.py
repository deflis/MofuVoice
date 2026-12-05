"""Paired F1–F3 measurements for offline formant-shift evaluation."""
import math

import numpy as np
import parselmouth

from corpus import RATE

FORMANTS = ("F1", "F2", "F3")


def track_formants(samples, times, ceiling):
    if not len(times):
        return np.empty((len(FORMANTS), 0))
    track = parselmouth.Sound(samples, sampling_frequency=RATE).to_formant_burg(
        time_step=0.01, max_number_of_formants=5, maximum_formant=ceiling,
        window_length=0.025, pre_emphasis_from=50,
    )
    return np.array([[track.get_value_at_time(band, time) for time in times]
                     for band in range(1, len(FORMANTS) + 1)])


def formant_errors(reference, output, output_voiced, semitones):
    scores = {}
    for name, before, after in zip(FORMANTS, reference, output, strict=True):
        ref_valid = np.isfinite(before) & (before > 0)
        paired = ref_valid & output_voiced & np.isfinite(after) & (after > 0)
        shifts = 1200 * np.log2(after[paired] / before[paired])
        scores[name] = {
            "reference_frames": int(ref_valid.sum()),
            "paired_frames": len(shifts),
            "sum_shift_cents": float(shifts.sum()),
            "sum_squared_error_cents": float(np.sum((shifts - 100 * semitones) ** 2)),
        }
    return scores


def summarize_formant(rows):
    reference = sum(row["reference_frames"] for row in rows)
    paired = sum(row["paired_frames"] for row in rows)
    if not paired:
        return reference, paired, None, None
    shift = sum(row["sum_shift_cents"] for row in rows) / paired
    rmse = math.sqrt(sum(row["sum_squared_error_cents"] for row in rows) / paired)
    return reference, paired, shift, rmse
