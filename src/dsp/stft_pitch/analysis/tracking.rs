use std::f64::consts::TAU;

use super::{
    pitch::MIN_HZ,
    spectrum::{BIN_HZ, MAX_PEAKS},
    wrap, F0Candidate, Peak, TrackState, H, RATE,
};

const RELEASE_HOPS: u8 = 3;
pub(super) const MAX_TRACKS: usize = MAX_PEAKS * (1 + RELEASE_HOPS as usize);
const MAX_COLUMNS: usize = MAX_TRACKS + MAX_PEAKS;
const MAX_HARMONIC: usize = (RATE / (2.0 * MIN_HZ)) as usize;
const UNMATCHED: f64 = 1.0;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Track {
    pub(crate) id: u64,
    pub(crate) harmonic: Option<u32>,
    pub(crate) source_bin: f64,
    pub(in crate::dsp::stft_pitch) birth_hz: f64,
    pub(crate) hz: f64,
    pub(crate) sample: f64,
    pub(crate) slope_hz_per_second: f64,
    pub(crate) amplitude: f64,
    pub(crate) phase: f64,
    pub(crate) phase_sample: i64,
    pub(crate) confidence: f64,
    pub(crate) age: u32,
    pub(crate) state: TrackState,
    pub(crate) residual_phase: Option<f64>,
    missing: u8,
}

impl Track {
    /// Limit extrapolation in fundamental-equivalent Hz. Pass zero to disable it.
    pub(crate) fn frequency_at(self, sample: f64, max_correction_hz: f64) -> f64 {
        let limit = max_correction_hz * f64::from(self.harmonic.unwrap_or(1));
        (self.hz + (self.slope_hz_per_second * (sample - self.sample) / RATE).clamp(-limit, limit))
            .max(0.0)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CommonPhase {
    pub(crate) phase: f64,
    pub(crate) increment: Option<f64>,
    pub(crate) sample: i64,
    pub(crate) confidence: f64,
}

pub(super) struct Tracker {
    pub(super) tracks: Vec<Track>,
    peaks: Vec<(Peak, Option<u32>)>,
    changes: Vec<(f64, f64)>,
    assignment: Assignment,
    next_id: u64,
    common: Option<(f64, f64)>,
}

impl Tracker {
    pub(super) fn new() -> Self {
        Self {
            tracks: Vec::with_capacity(MAX_TRACKS),
            peaks: Vec::with_capacity(MAX_PEAKS),
            changes: Vec::with_capacity(MAX_PEAKS),
            assignment: Assignment::new(),
            next_id: 0,
            common: None,
        }
    }

    pub(super) fn reset(&mut self) {
        self.tracks.clear();
        self.common = None;
    }

    pub(super) fn update(
        &mut self,
        peaks: &[Peak],
        mid: &[Peak],
        origin: i64,
        f0: Option<F0Candidate>,
    ) -> Option<CommonPhase> {
        self.tracks.retain(|track| track.missing < RELEASE_HOPS);
        self.peaks.clear();
        self.changes.clear();
        if let Some(f0) = f0 {
            let loudest = peaks.iter().map(|p| p.amplitude).fold(0.0, f64::max);
            let mut best_harmonic = [None::<(usize, f64)>; MAX_HARMONIC + 1];
            for &peak in peaks {
                if peak.confidence <= 0.35 || peak.amplitude < loudest * 0.004 {
                    continue;
                }
                let mut harmonic = harmonic_number(peak.spectral_hz, f0.hz);
                if let Some(h) = harmonic {
                    let distance = (peak.spectral_hz - f64::from(h) * f0.hz).abs() / BIN_HZ;
                    let strength = peak.amplitude * peak.confidence / (1.0 + distance * distance);
                    let best = &mut best_harmonic[h as usize];
                    match *best {
                        Some((index, old_strength)) if strength > old_strength => {
                            self.peaks[index].1 = None;
                            *best = Some((self.peaks.len(), strength));
                        }
                        Some(_) => harmonic = None,
                        None => *best = Some((self.peaks.len(), strength)),
                    }
                }
                self.peaks.push((peak, harmonic));
            }
            self.peaks
                .retain(|(peak, harmonic)| harmonic.is_some() || peak.amplitude >= loudest * 0.06);
        }
        let rows = self.tracks.len();
        let columns = self.peaks.len();
        if rows > 0 && columns > 0 {
            self.assignment.solve(rows, columns, |row, col| {
                let (peak, harmonic) = self.peaks[col];
                cost(self.tracks[row], peak, harmonic)
            });
        } else {
            self.assignment.row_at[..=columns].fill(0);
        }

        let mut matched = [false; MAX_TRACKS];
        let same_pitch = f0
            .zip(self.common)
            .is_some_and(|(f0, (previous, _))| (f0.hz / previous).log2().abs() < 0.25);
        for (col, &(peak, harmonic)) in self.peaks.iter().enumerate() {
            let row = self.assignment.row_at[col + 1];
            if row == 0 {
                self.tracks.push(new_track(self.next_id, peak, harmonic));
                self.next_id += 1;
                continue;
            }
            matched[row - 1] = true;
            let track = &mut self.tracks[row - 1];
            let previous = *track;
            let confidence = peak.confidence * (1.0 - 0.5 * cost(previous, peak, harmonic));
            let hz = peak.instantaneous_hz.unwrap_or(peak.spectral_hz);
            let sample = if peak.instantaneous_hz.is_some() {
                peak.instantaneous_sample
            } else {
                peak.spectral_sample
            };
            let seconds = (sample - previous.sample) / RATE;
            let slope =
                if seconds > 0.0 && peak.instantaneous_hz.is_some() && previous.confidence > 0.4 {
                    let measured = (hz - previous.hz) / seconds;
                    let smoothed = 0.55 * previous.slope_hz_per_second + 0.45 * measured;
                    // Compare the same partial at the two windows' own phase-difference timestamps.
                    mid_slope(mid, hz, sample, smoothed)
                } else {
                    0.0
                };
            if same_pitch
                && previous.missing == 0
                && previous.harmonic == harmonic
                && confidence > 0.55
            {
                if let Some(h) = harmonic {
                    let expected = predicted_advance(previous, peak.phase_sample);
                    let increment = expected + wrap(peak.phase - previous.phase - expected);
                    self.changes.push((
                        increment / f64::from(h),
                        confidence * previous.confidence / f64::from(h).sqrt(),
                    ));
                }
            }
            *track = Track {
                id: previous.id,
                harmonic,
                source_bin: peak.source_bin,
                birth_hz: previous.birth_hz,
                hz,
                sample,
                slope_hz_per_second: slope,
                amplitude: peak.amplitude,
                phase: peak.phase,
                phase_sample: peak.phase_sample,
                confidence,
                age: previous.age.saturating_add(1),
                state: TrackState::Active,
                residual_phase: None,
                missing: 0,
            };
        }
        for (track, matched) in self.tracks[..rows].iter_mut().zip(matched) {
            if !matched {
                track.missing += 1;
                track.state = TrackState::Release;
                track.confidence *= 0.5;
                track.amplitude *= 0.5;
                track.phase = wrap(track.phase + predicted_advance(*track, origin));
                track.phase_sample = origin;
                track.residual_phase = None;
            }
        }

        let Some(f0) = f0 else {
            self.common = None;
            return None;
        };
        let (increment, support) = if same_pitch {
            common_increment(&mut self.changes, TAU * f0.hz * H as f64 / RATE)
        } else {
            (None, 0.0)
        };
        let phase = match self.common {
            Some((previous, phase)) if same_pitch => {
                let predicted = TAU * (previous + f0.hz) * 0.5 * H as f64 / RATE;
                wrap(phase + increment.unwrap_or(predicted))
            }
            _ => 0.0,
        };
        self.common = Some((f0.hz, phase));
        for track in &mut self.tracks {
            if track.state != TrackState::Release {
                track.residual_phase = track
                    .harmonic
                    .map(|h| wrap(track.phase - f64::from(h) * phase));
            }
        }
        Some(CommonPhase {
            phase,
            increment,
            sample: origin,
            confidence: f0.confidence * support,
        })
    }
}

fn new_track(id: u64, peak: Peak, harmonic: Option<u32>) -> Track {
    let (hz, sample) = peak
        .instantaneous_hz
        .map_or((peak.spectral_hz, peak.spectral_sample), |hz| {
            (hz, peak.instantaneous_sample)
        });
    Track {
        id,
        harmonic,
        source_bin: peak.source_bin,
        birth_hz: peak.spectral_hz,
        hz,
        sample,
        slope_hz_per_second: 0.0,
        amplitude: peak.amplitude,
        phase: peak.phase,
        phase_sample: peak.phase_sample,
        confidence: 0.7 * peak.confidence,
        age: 1,
        state: TrackState::Birth,
        residual_phase: None,
        missing: 0,
    }
}

fn harmonic_number(hz: f64, f0: f64) -> Option<u32> {
    let harmonic = (hz / f0).round();
    (harmonic >= 1.0
        && harmonic <= MAX_HARMONIC as f64
        && (hz - harmonic * f0).abs() < (0.19 * f0).max(BIN_HZ))
    .then_some(harmonic as u32)
}

fn mid_slope(mid: &[Peak], hz: f64, sample: f64, slope: f64) -> f64 {
    let Some(peak) = mid
        .iter()
        .filter(|p| p.confidence > 0.6 && p.instantaneous_hz.is_some())
        .min_by(|a, b| {
            (a.spectral_hz - hz)
                .abs()
                .total_cmp(&(b.spectral_hz - hz).abs())
        })
    else {
        return slope;
    };
    let seconds = (peak.instantaneous_sample - sample) / RATE;
    if seconds <= 0.0 || (peak.spectral_hz - hz).abs() > 2.0 * BIN_HZ {
        return slope;
    }
    let measured = (peak.instantaneous_hz.unwrap() - hz) / seconds;
    if (measured - slope).abs() > 250.0 + slope.abs() * 0.75 {
        return slope;
    }
    0.7 * slope + 0.3 * measured
}

fn predicted_advance(track: Track, to: i64) -> f64 {
    let from = track.phase_sample;
    let hz = track.frequency_at((from as f64 + to as f64) * 0.5, 25.0);
    TAU * hz * (to - from) as f64 / RATE
}

fn cost(track: Track, peak: Peak, harmonic: Option<u32>) -> f64 {
    let (hz, sample) = peak
        .instantaneous_hz
        .map_or((peak.spectral_hz, peak.spectral_sample), |hz| {
            (hz, peak.instantaneous_sample)
        });
    let bandwidth = (2.0 * BIN_HZ).max(track.hz * 0.026);
    let frequency = (hz - track.frequency_at(sample, 25.0)).abs() / bandwidth;
    if frequency >= 1.0 {
        return UNMATCHED;
    }
    let phase = wrap(peak.phase - track.phase - predicted_advance(track, peak.phase_sample)).abs()
        / std::f64::consts::PI;
    let amplitude = (peak.amplitude / track.amplitude.max(1e-20))
        .log2()
        .abs()
        .min(4.0)
        / 4.0;
    let harmonic_penalty = if track.harmonic == harmonic {
        0.0
    } else {
        0.15
    };
    0.72 * frequency
        + 0.27 * phase
        + 0.13 * amplitude
        + harmonic_penalty
        + f64::from(track.missing) * 0.04
}

fn common_increment(changes: &mut [(f64, f64)], expected: f64) -> (Option<f64>, f64) {
    changes.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let total: f64 = changes.iter().map(|&(_, weight)| weight).sum();
    let mut cumulative = 0.0;
    for &(increment, weight) in changes.iter() {
        cumulative += weight;
        if cumulative >= total * 0.5 {
            let tolerance = 0.22 + 0.09 * expected;
            let agreed: f64 = changes
                .iter()
                .filter(|&&(d, _)| (d - increment).abs() <= tolerance)
                .map(|&(_, weight)| weight)
                .sum();
            if (increment - expected).abs() <= 2.0 * tolerance && agreed >= 0.2 {
                return (Some(increment), agreed.min(1.0) * agreed / total);
            }
            break;
        }
    }
    (None, 0.0)
}

/// Rectangular shortest-augmenting-path assignment. Each track has a private
/// dummy column so an implausible match cannot occupy a real peak.
struct Assignment {
    row_at: Vec<usize>,
    parent: Vec<usize>,
    row_price: Vec<f64>,
    col_price: Vec<f64>,
    distance: Vec<f64>,
    used: Vec<bool>,
    costs: Vec<f64>,
}

impl Assignment {
    fn new() -> Self {
        Self {
            row_at: vec![0; MAX_COLUMNS + 1],
            parent: vec![0; MAX_COLUMNS + 1],
            row_price: vec![0.0; MAX_TRACKS + 1],
            col_price: vec![0.0; MAX_COLUMNS + 1],
            distance: vec![0.0; MAX_COLUMNS + 1],
            used: vec![false; MAX_COLUMNS + 1],
            costs: vec![0.0; MAX_TRACKS * MAX_PEAKS],
        }
    }

    fn solve(&mut self, rows: usize, real_columns: usize, cost: impl Fn(usize, usize) -> f64) {
        let columns = rows + real_columns;
        self.row_at[..=columns].fill(0);
        self.row_price[..=rows].fill(0.0);
        self.col_price[..=columns].fill(0.0);
        for row in 0..rows {
            for col in 0..real_columns {
                self.costs[row * real_columns + col] = cost(row, col);
            }
        }
        for row in 1..=rows {
            self.row_at[0] = row;
            self.distance[..=columns].fill(f64::INFINITY);
            self.used[..=columns].fill(false);
            let mut from = 0;
            loop {
                self.used[from] = true;
                let active = self.row_at[from];
                let mut delta = f64::INFINITY;
                let mut next = 0;
                for col in 1..=columns {
                    if self.used[col] {
                        continue;
                    }
                    let edge = if col <= real_columns {
                        let value = self.costs[(active - 1) * real_columns + col - 1];
                        if value < UNMATCHED {
                            value
                        } else {
                            f64::INFINITY
                        }
                    } else if col - real_columns == active {
                        UNMATCHED
                    } else {
                        f64::INFINITY
                    };
                    let reduced = edge - self.row_price[active] - self.col_price[col];
                    if reduced < self.distance[col] {
                        self.distance[col] = reduced;
                        self.parent[col] = from;
                    }
                    if self.distance[col] < delta {
                        delta = self.distance[col];
                        next = col;
                    }
                }
                for col in 0..=columns {
                    if self.used[col] {
                        self.row_price[self.row_at[col]] += delta;
                        self.col_price[col] -= delta;
                    } else {
                        self.distance[col] -= delta;
                    }
                }
                from = next;
                if self.row_at[from] == 0 {
                    break;
                }
            }
            while from != 0 {
                let previous = self.parent[from];
                self.row_at[from] = self.row_at[previous];
                from = previous;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assignment_minimizes_joint_cost_and_leaves_unmatched_tracks() {
        let mut assignment = Assignment::new();
        let costs = [[0.13, 0.20], [0.15, 1.0], [1.0, 1.0]];
        assignment.solve(3, 2, |row, col| costs[row][col]);
        assert_eq!(&assignment.row_at[1..=2], &[2, 1]);
        assert_eq!(assignment.row_at[5], 3);
    }
}
