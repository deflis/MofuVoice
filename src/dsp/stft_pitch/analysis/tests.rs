use std::f64::consts::TAU;

use super::*;
use crate::dsp::stft_pitch::{api::ShortWindow, window::Windows};

fn analyze<'a>(
    analysis: &'a mut Analysis,
    input: &[f64],
    end: usize,
    short_window: ShortWindow,
    windows: &Windows,
) -> Observation<'a> {
    let mut history = [0.0; N];
    let count = end.min(N);
    history[N - count..].copy_from_slice(&input[end - count..end]);
    analysis.analyze(Frame {
        time: FrameTime { end: end as i64 },
        samples: &history,
        analysis_window: &windows.analysis,
        amplitude_centroid: windows.amplitude_centroid,
        energy_centroid: windows.energy_centroid,
        short_window,
    })
}

fn harmonic_sample(n: usize, f0: f64, slope: f64, harmonics: &[(u32, f64)]) -> f64 {
    let t = n as f64 / RATE;
    harmonics
        .iter()
        .map(|&(h, a)| {
            a * (TAU * f64::from(h) * (f0 * t + 0.5 * slope * t * t) + 0.31 * f64::from(h).powi(2))
                .cos()
        })
        .sum()
}

#[test]
fn absolute_timing_and_phase_match_fft_origin() {
    let windows = Windows::new();
    let input: Vec<_> = (0..N + H)
        .map(|i| harmonic_sample(i, 189.0, 0.0, &[(1, 0.5)]))
        .collect();
    let mut analysis = Analysis::new();
    for (short, len) in [
        (ShortWindow::Samples256, 256),
        (ShortWindow::Samples512, 512),
    ] {
        let first = analyze(&mut analysis, &input, N, short, &windows);
        assert_eq!(first.long.end, first.mid.end);
        assert_eq!(first.long.end, first.short.end);
        assert_eq!(first.mid.start, (N - NM) as i64);
        assert_eq!(first.short.start, (N - len) as i64);
        assert!((first.long.amplitude_time() - 1231.0058).abs() < 0.001);
        assert!((first.long.energy_time() - 1300.1744).abs() < 0.001);
        assert_eq!(first.mid.amplitude_time(), first.mid.energy_time());
        assert_eq!(first.short_band_flux, [0.0; BANDS]);
        let second = analyze(&mut analysis, &input, N + H, short, &windows);
        let peak = second
            .long_peaks
            .iter()
            .find(|p| (p.spectral_hz - 189.0).abs() < 5.0)
            .unwrap();
        assert_eq!(peak.spectral_sample, second.long.amplitude_time());
        assert_eq!(
            peak.instantaneous_sample,
            second.long.amplitude_time() - H as f64 / 2.0
        );
        assert!(
            (peak.instantaneous_hz.unwrap() - 189.0).abs() < 0.1,
            "{peak:?}"
        );
        assert_eq!(peak.phase_sample, second.time.origin());
        let truth = TAU * 189.0 * peak.phase_sample as f64 / RATE + 0.31;
        assert!(wrap(peak.phase - truth).abs() < 0.015, "{peak:?}");
        assert!((peak.amplitude - 0.5).abs() < 0.001);
        let mut reference = vec![Complex::default(); K];
        for n in 0..N {
            reference[super::super::time::fft_index(n)].re = input[H + n] * windows.analysis[n];
        }
        Fft::new(K).forward(&mut reference);
        assert!(second
            .long_spectrum
            .iter()
            .zip(reference)
            .all(|(a, b)| a.re == b.re && a.im == b.im));
    }
}

#[test]
fn missing_fundamental_retains_harmonic_ids_and_common_phase() {
    let windows = Windows::new();
    let harmonics = [(2, 0.48), (3, 0.11), (4, 0.32), (5, 0.05)];
    let input: Vec<_> = (0..N + 24 * H)
        .map(|n| harmonic_sample(n, 94.0, 0.0, &harmonics))
        .collect();
    let mut analysis = Analysis::new();
    let mut tracked = None;
    let mut previous_residual = None;
    for end in (N..=input.len()).step_by(H) {
        let observed = analyze(
            &mut analysis,
            &input,
            end,
            ShortWindow::Samples256,
            &windows,
        );
        let f0 = observed
            .f0
            .unwrap_or_else(|| panic!("{:?}", observed.candidates));
        assert!(
            (f0.hz - 94.0).abs() < 0.4 && f0.confidence > 0.85,
            "{:?}",
            observed.candidates
        );
        assert!(observed
            .candidates
            .iter()
            .all(|c| (50.0..=600.0).contains(&c.hz)));
        assert!(observed.tracks.iter().all(|t| t.harmonic != Some(1)));
        for harmonic in [2, 3, 4, 5] {
            assert!(
                observed
                    .tracks
                    .iter()
                    .filter(|t| t.harmonic == Some(harmonic) && t.state != TrackState::Release)
                    .count()
                    <= 1
            );
        }
        let second = observed
            .tracks
            .iter()
            .filter(|t| t.harmonic == Some(2))
            .max_by(|a, b| a.amplitude.total_cmp(&b.amplitude))
            .unwrap();
        let id = *tracked.get_or_insert(second.id);
        assert_eq!(second.id, id);
        assert!(second.confidence > 0.6, "{second:?}");
        let residual = second.residual_phase.unwrap();
        let common = observed.common_phase.unwrap();
        if let Some(previous) = previous_residual {
            assert_eq!(second.state, TrackState::Active);
            assert!(
                (common.increment.unwrap() - TAU * 94.0 * H as f64 / RATE).abs() < 0.02,
                "{common:?}"
            );
            assert!(
                wrap(residual - previous).abs() < 0.08,
                "end={end}, delta={}, {common:?}, {second:?}",
                wrap(residual - previous)
            );
            assert!(common.confidence > 0.5);
        } else {
            assert_eq!(second.state, TrackState::Birth);
            assert_eq!(common.increment, None);
        }
        previous_residual = Some(residual);
    }
}

#[test]
fn low_f0_and_even_dominance_resist_false_selected_octaves() {
    let windows = Windows::new();
    for f0 in [50.0, 60.0, 80.0, 100.0, 600.0] {
        for ratio in [1.0, 0.1, 0.01] {
            let harmonics = [(2, 0.4), (3, 0.4 * ratio), (4, 0.32), (5, 0.32 * ratio)];
            let input: Vec<_> = (0..N + 8 * H)
                .map(|n| harmonic_sample(n, f0, 0.0, &harmonics))
                .collect();
            let mut analysis = Analysis::new();
            for end in (N..=input.len()).step_by(H) {
                let o = analyze(
                    &mut analysis,
                    &input,
                    end,
                    ShortWindow::Samples512,
                    &windows,
                );
                let estimate =
                    o.f0.unwrap_or_else(|| panic!("{f0} {ratio}: {:?}", o.candidates));
                assert!(
                    (estimate.hz - f0).abs() < 0.8,
                    "{f0} {ratio} at {end}: {:?}",
                    o.candidates
                );
                if ratio == 0.01 {
                    for h in [2, 4] {
                        let track = o
                            .tracks
                            .iter()
                            .find(|t| t.harmonic == Some(h) && t.state != TrackState::Release)
                            .unwrap();
                        assert!((track.hz - f64::from(h) * f0).abs() < 5.0, "{track:?}");
                        assert!(track.confidence > 0.55, "{track:?}");
                    }
                }
            }
        }
    }
    // Even-only harmonics have a genuinely shorter period.
    let input: Vec<_> = (0..N)
        .map(|n| harmonic_sample(n, 94.0, 0.0, &[(2, 0.5), (4, 0.3)]))
        .collect();
    let o = analyze(
        &mut Analysis::new(),
        &input,
        N,
        ShortWindow::Samples512,
        &windows,
    )
    .f0
    .unwrap();
    assert!((o.hz - 188.0).abs() < 0.5, "{o:?}");
}

#[test]
fn dense_low_f0_harmonics_keep_peak_confidence() {
    let windows = Windows::new();
    let f0 = 60.0;
    // Glottal pulse train: equal amplitudes with aligned phases.
    let input: Vec<_> = (0..N + 16 * H)
        .map(|n| {
            (1..=40)
                .map(|h| 0.05 * (TAU * f64::from(h) * f0 * n as f64 / RATE).cos())
                .sum::<f64>()
        })
        .collect();
    let mut analysis = Analysis::new();
    let mut previous_failed = false;
    let mut failed_hops = 0;
    for end in (N..=input.len()).step_by(H) {
        let o = analyze(
            &mut analysis,
            &input,
            end,
            ShortWindow::Samples512,
            &windows,
        );
        let mut failed = false;
        for h in 2..=39 {
            let hz = f64::from(h) * f0;
            let peak = o
                .long_peaks
                .iter()
                .find(|p| (p.spectral_hz - hz).abs() < 0.25 * f0)
                .unwrap_or_else(|| panic!("harmonic {h} missing at {end}"));
            assert!(peak.confidence > 0.25, "harmonic {h} at {end}: {peak:?}");
            failed |= peak.confidence <= 0.35;
        }
        // A single dropped hop is bridged by track release.
        assert!(!(failed && previous_failed), "consecutive drops at {end}");
        previous_failed = failed;
        failed_hops += usize::from(failed);
    }
    assert!(failed_hops <= 3, "{failed_hops} hops below threshold");
}

#[test]
fn chirp_tracks_separate_observation_time_from_prediction() {
    let windows = Windows::new();
    let (start, slope) = (110.0, 350.0);
    let input: Vec<_> = (0..N + 40 * H)
        .map(|n| harmonic_sample(n, start, slope, &[(1, 0.45), (2, 0.18), (3, 0.08)]))
        .collect();
    let mut analysis = Analysis::new();
    let mut id = None;
    for end in (N..=input.len()).step_by(H) {
        let o = analyze(
            &mut analysis,
            &input,
            end,
            ShortWindow::Samples512,
            &windows,
        );
        let f0 = o.f0.unwrap_or_else(|| panic!("{:?}", o.candidates));
        assert!(
            (f0.hz - (start + slope * f0.sample / RATE)).abs() < 2.0,
            "{f0:?}"
        );
        let track = o
            .tracks
            .iter()
            .find(|t| t.harmonic == Some(1) && t.state != TrackState::Release)
            .unwrap();
        assert_eq!(*id.get_or_insert(track.id), track.id);
        assert!(track.confidence > 0.6);
        if end >= N + 5 * H {
            assert!(
                (track.hz - (start + slope * track.sample / RATE)).abs() < 1.5,
                "{track:?}"
            );
            let center = o.time.origin() as f64;
            assert!(
                (track.frequency_at(center, 10.0) - (start + slope * center / RATE)).abs() < 2.0,
                "{track:?}"
            );
            assert_eq!(track.frequency_at(center, 0.0), track.hz);
        }
    }
}

#[test]
fn onset_flux_unvoiced_release_and_rebirth() {
    let windows = Windows::new();
    let mut seed = 0x9e37_79b9_u32;
    let input: Vec<_> = (0..6 * N)
        .map(|n| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            match n / N {
                0 => 0.0,
                2 | 3 => 0.35 * (2.0 * f64::from(seed) / f64::from(u32::MAX) - 1.0),
                _ => harmonic_sample(n, 142.0, 0.0, &[(1, 0.5), (2, 0.22)]),
            }
        })
        .collect();
    let mut analysis = Analysis::new();
    let mut voice_id = None;
    let mut release = 0;
    let mut last_confidence = 1.0;
    for end in (H..=input.len()).step_by(H) {
        let o = analyze(
            &mut analysis,
            &input,
            end,
            ShortWindow::Samples256,
            &windows,
        );
        if end <= N {
            assert!(o.f0.is_none());
        }
        if end == N + H || end == 2 * N + H {
            assert!(
                o.short_band_flux.iter().any(|&flux| flux > 0.20),
                "{:?}",
                o.short_band_flux
            );
        }
        if end == 2 * N {
            voice_id = Some(o.tracks.iter().find(|t| t.harmonic == Some(1)).unwrap().id);
            assert!(o.periodicity > 0.85);
        }
        if let Some(t) = o
            .tracks
            .iter()
            .find(|t| Some(t.id) == voice_id && t.state == TrackState::Release)
        {
            release += 1;
            assert!(t.confidence < last_confidence);
            last_confidence = t.confidence;
        }
        if (3 * N..=4 * N).contains(&end) {
            assert!(o.f0.is_none(), "{:?}", o.candidates);
            assert!(o.candidates.is_empty(), "{:?}", o.candidates);
            assert!(o.tracks.is_empty());
            assert_eq!(o.periodicity, 0.0);
        }
        if end == input.len() {
            let t = o.tracks.iter().find(|t| t.harmonic == Some(1)).unwrap();
            assert_ne!(Some(t.id), voice_id);
            assert_eq!(t.state, TrackState::Active);
        }
    }
    assert_eq!(release, 3);
}

#[cfg(not(feature = "cpal-backend"))]
#[test]
fn analyzing_a_hop_does_not_allocate() {
    use crate::dsp::test_alloc::COUNT;
    let windows = Windows::new();
    let input: Vec<_> = (0..N + 2 * H)
        .map(|n| harmonic_sample(n, 102.0, 0.0, &[(2, 0.43), (3, 0.21)]))
        .collect();
    let mut analysis = Analysis::new();
    COUNT.with(|count| count.set(Some(0)));
    for end in (N..=input.len()).step_by(H) {
        std::hint::black_box(analyze(
            &mut analysis,
            &input,
            end,
            ShortWindow::Samples256,
            &windows,
        ));
    }
    let allocations = COUNT.with(|count| count.replace(None).unwrap());
    assert_eq!(allocations, 0);
}
