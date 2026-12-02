use std::{f64::consts::TAU, time::Instant};

use super::{
    api::{IdentityMode, ShortWindow, H, M, SAMPLE_RATE},
    engine::Engine,
    online::{Mode, OnlineEngine, Parameters},
};

const RATE: f64 = SAMPLE_RATE as f64;
const SHORT: ShortWindow = ShortWindow::Samples256;
pub(super) const STEPS: [i32; 8] = [-12, -6, -3, -1, 1, 3, 6, 12];
const MODES: [Mode; 4] = [Mode::AFull, Mode::BLimited, Mode::BFull, Mode::HybridBA];
const F0: f64 = 117.3;
const HARMONICS: [i32; 12] = [1, 3, 5, 7, 9, 11, 13, 15, 17, 35, 47, 61];
const TONE_HZ: f64 = 2241.9;
const TONE_AMPLITUDE: f64 = 0.55;
const WARMUP: usize = 8192;
pub(super) const QUALITY_LENGTH: usize = 32768;
const TIMED_HOPS: usize = 256;

fn tone(hz: f64, time: usize) -> f64 {
    (TAU * hz / RATE * time as f64).cos()
}

// Odd harmonics avoid exact input/output line collisions at either octave.
// The last three components also exercise the differing A/B assignments
// above 4 kHz.
fn harmonic_fixture(samples: usize) -> Vec<f32> {
    (0..samples)
        .map(|time| {
            HARMONICS
                .iter()
                .map(|&harmonic| {
                    let harmonic = f64::from(harmonic);
                    0.22 * tone(F0 * harmonic, time) / harmonic.sqrt()
                })
                .sum::<f64>() as f32
        })
        .collect()
}

// Exact two-component least squares, including the sine/cosine cross term
// for frequencies that do not complete an integer number of cycles.
fn fit(samples: &[f64], hz: f64, taper: bool) -> (f64, f64, f64) {
    let (mut cc, mut ss, mut cs, mut xc, mut xs) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (i, &sample) in samples.iter().enumerate() {
        let (s, c) = (TAU * hz / RATE * i as f64).sin_cos();
        let w = if taper {
            0.5 - 0.5 * (TAU * i as f64 / samples.len() as f64).cos()
        } else {
            1.0
        };
        cc += w * c * c;
        ss += w * s * s;
        cs += w * c * s;
        xc += w * sample * c;
        xs += w * sample * s;
    }
    let determinant = cc * ss - cs * cs;
    let c = (ss * xc - cs * xs) / determinant;
    let s = (cc * xs - cs * xc) / determinant;
    (c, s, c * xc + s * xs)
}

fn amplitude(samples: &[f64], hz: f64) -> f64 {
    let (c, s, _) = fit(samples, hz, true);
    c.hypot(s)
}

pub(super) fn tone_metrics(samples: &[f64], target: f64, reference_amplitude: f64) -> [f64; 3] {
    let bin_hz = RATE / samples.len() as f64;
    // Find the strongest carrier near the target, then refine within its lobe.
    let center = (-8..=8)
        .map(|offset| target + f64::from(offset) * bin_hz / 2.0)
        .map(|hz| (hz, fit(samples, hz, false).2))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap()
        .0;
    let (mut lo, mut hi) = (center - bin_hz / 2.0, center + bin_hz / 2.0);
    for _ in 0..22 {
        let left = (2.0 * lo + hi) / 3.0;
        let right = (lo + 2.0 * hi) / 3.0;
        if fit(samples, left, false).2 < fit(samples, right, false).2 {
            lo = left;
        } else {
            hi = right;
        }
    }
    let hz = (lo + hi) / 2.0;
    let (c, s, _) = fit(samples, hz, false);
    let (mut residual, mut carrier) = (0.0, 0.0);
    for (i, &sample) in samples.iter().enumerate() {
        let (sin, cos) = (TAU * hz / RATE * i as f64).sin_cos();
        let fitted = c * cos + s * sin;
        residual += (sample - fitted).powi(2);
        carrier += fitted.powi(2);
    }
    [
        1200.0 * (hz / target).log2(),
        20.0 * (c.hypot(s) / reference_amplitude).log10(),
        10.0 * (residual / carrier).log10(),
    ]
}

fn online(input: &[f32], mode: Mode, pitch: f64, envelope_strength: f64) -> Vec<f64> {
    let mut engine = OnlineEngine::new(
        SAMPLE_RATE,
        SHORT,
        mode,
        Parameters {
            pitch,
            envelope_strength,
            ..Parameters::NEUTRAL
        },
        false,
    )
    .unwrap();
    let mut output = vec![0.0; input.len()];
    engine.process(input, &mut output).unwrap();
    output[WARMUP + engine.latency_samples()..]
        .iter()
        .map(|&sample| f64::from(sample))
        .collect()
}

fn time_hops(input: &[f32], mode: Mode, pitch: f64) -> [f64; 5] {
    let mut engine = OnlineEngine::new(
        SAMPLE_RATE,
        SHORT,
        mode,
        Parameters {
            pitch,
            ..Parameters::NEUTRAL
        },
        false,
    )
    .unwrap();
    let mut output = [0.0; H];
    let mut timings = Vec::with_capacity(TIMED_HOPS);
    let warmup = WARMUP.div_ceil(H);
    for (i, hop) in input.as_chunks::<H>().0.iter().enumerate() {
        let start = Instant::now();
        engine.process(hop, &mut output).unwrap();
        let elapsed = start.elapsed();
        std::hint::black_box(&output);
        if i >= warmup {
            timings.push(elapsed.as_secs_f64() * 1e6);
        }
    }
    assert_eq!(timings.len(), TIMED_HOPS);
    timings.sort_unstable_by(f64::total_cmp);
    let budget = H as f64 / RATE * 1e6;
    [
        timings[(TIMED_HOPS * 99).div_ceil(100) - 1],
        timings[(TIMED_HOPS * 999).div_ceil(1000) - 1],
        timings[TIMED_HOPS - 1],
        timings.iter().filter(|&&us| us > budget).count() as f64,
        budget,
    ]
}

// Run alone in Release. Timing measures a single DSP hop with the default
// envelope active, including conversion and OLA, excluding host I/O.
// At this sample count the nearest-rank P99.9 equals the maximum.
#[test]
#[ignore = "offline Release quality and wall-clock timing sweep"]
fn online_quality_and_hop_timing() {
    let size = WARMUP + M + QUALITY_LENGTH;
    let chord = harmonic_fixture(size);
    let timing = harmonic_fixture((WARMUP.div_ceil(H) + TIMED_HOPS) * H);
    let sine = (0..size)
        .map(|i| (TONE_AMPLITUDE * tone(TONE_HZ, i)) as f32)
        .collect::<Vec<_>>();

    println!("M/H,mode,semitones,sine_cents,sine_gain_dB,sine_residual_dBc,source_F0_dBc,shifted_F0_gain_dB,p99_us,p99.9_us,max_us,over_budget,budget_us");
    for &step in if (M, H) == (512, 128) {
        &STEPS[..]
    } else {
        &[6]
    } {
        let pitch = 2.0_f64.powf(f64::from(step) / 12.0);
        for mode in MODES {
            let [cents, gain, other] = tone_metrics(
                &online(&sine, mode, pitch, 0.0),
                pitch * TONE_HZ,
                TONE_AMPLITUDE,
            );
            let chord_output = online(&chord, mode, pitch, 0.0);
            let shifted = amplitude(&chord_output, F0 * pitch);
            let residual = 20.0 * (amplitude(&chord_output, F0) / shifted).log10();
            let fundamental_gain = 20.0 * (shifted / 0.22).log10();
            let [p99, p999, max, misses, budget] = time_hops(&timing, mode, pitch);
            assert!([cents, gain, other, residual, fundamental_gain]
                .iter()
                .all(|v| v.is_finite()));
            println!(
                "{M}/{H},{mode:?},{step:+},{cents:.3},{gain:.3},{other:.2},{residual:.2},{fundamental_gain:.2},{p99:.1},{p999:.1},{max:.1},{misses:.0},{budget:.1}"
            );
        }
    }
}

#[test]
fn candidate_wola_reconstructs_every_hop_phase_at_declared_delay() {
    let spacing = (M / H + 1) * H;
    let mut input = vec![0.0_f32; H * spacing + M];
    for phase in 0..H {
        input[phase * spacing + phase] = if phase % 2 == 0 { 0.75 } else { -0.75 };
    }
    let mut output = vec![0.0; input.len()];
    let mut engine = Engine::new(SAMPLE_RATE, SHORT, IdentityMode::ForcedWola).unwrap();
    assert_eq!(engine.latency_samples(), M);
    for (input, output) in input.chunks(137).zip(output.chunks_mut(137)) {
        engine.process(input, output).unwrap();
    }
    assert!(output[..M].iter().all(|&actual| actual == 0.0));
    let error: f64 = input
        .iter()
        .zip(&output[M..])
        .map(|(&expected, &actual)| f64::from(actual - expected).powi(2))
        .sum();
    let energy = H as f64 * 0.75_f64.powi(2);
    assert!(error / energy <= 1e-11);
}
