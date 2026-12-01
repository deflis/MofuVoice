use std::f64::consts::{PI, TAU};

use super::*;
use crate::dsp::stft_pitch::{
    api::{Frame, FrameProcessor, Render, ShortWindow, Synthesis, H, M},
    engine::Engine,
    time::{FrameTime, FFT_ORIGIN},
    window::Windows,
};
use regression::{FitOptions, Regression};
use synthesis::{Controls, MergeSpectra, Phase, RatioHistory, Strength};

const AM: FitOptions = FitOptions {
    order: Order::ComplexAm,
    mu_amplitude: 0.0,
    mu_slope: 0.0,
};

fn model(origin: i64) -> Harmonic {
    Harmonic {
        origin,
        carrier: Carrier {
            hz: 183.0,
            hz_per_second: 1_500.0,
        },
        coefficients: [0.6, -0.22, 0.3, 0.13],
    }
}

fn frame<'a>(origin: i64, samples: &'a [f64; N], windows: &'a Windows) -> Frame<'a> {
    Frame {
        time: FrameTime {
            end: origin + (M / 2) as i64,
        },
        samples,
        analysis_window: &windows.analysis,
        amplitude_centroid: windows.amplitude_centroid,
        energy_centroid: windows.energy_centroid,
        short_window: ShortWindow::Samples512,
    }
}

fn controls(strength: Strength) -> Controls {
    Controls {
        strength,
        formant_gain: 1.0,
        alias_transition: 0.0,
        amplitude_floor: 1e-9,
    }
}

fn ramp(from: f64, to: f64) -> Strength {
    Strength {
        start: -100,
        end: 125,
        from,
        to,
    }
}

#[test]
fn regression_recovers_low_f0_am_fm_and_reports_both_solvers() {
    let windows = Windows::new();
    let carriers = [73.0, 146.0, 219.0].map(|hz| Carrier {
        hz,
        hz_per_second: hz * 3.0,
    });
    let models = carriers.map(|carrier| Harmonic {
        carrier,
        ..model(0)
    });
    let samples = std::array::from_fn(|n| {
        models
            .iter()
            .map(|model| model.source(n as f64 - FFT_ORIGIN as f64))
            .sum::<f64>()
    });
    let mut regression = Regression::new(3).unwrap();
    let (fit, diagnostics, svd_reference, svd_weighted_rms) = regression
        .compare_solvers(frame(0, &samples, &windows), &carriers, AM, None)
        .unwrap();
    assert!(diagnostics.raw_condition < 1e4, "{diagnostics:?}");
    println!(
        "73 Hz harmonic regression condition: {:.3}",
        diagnostics.raw_condition
    );
    assert!(diagnostics.weighted_rms < 1e-14);
    assert!(svd_weighted_rms < 1e-14);
    for (model, (qr, svd)) in models
        .iter()
        .zip(fit.harmonics.iter().zip(svd_reference))
    {
        for (&expected, (&qr, &svd)) in model
            .coefficients
            .iter()
            .zip(qr.coefficients.iter().zip(&svd.coefficients))
        {
            assert!((expected - qr).abs() < 1e-13);
            assert!((expected - svd).abs() < 1e-13);
        }
    }
}

#[test]
fn normalized_objective_and_slope_penalties_match_normal_equations() {
    let windows = Windows::new();
    let model = model(0);
    let samples = std::array::from_fn(|n| {
        model.source(n as f64 - FFT_ORIGIN as f64) + (n as f64 * 0.37).cos()
    });
    let weights = std::array::from_fn(|n| (n % 9) as f64 / 9.0);
    let options = FitOptions {
        mu_amplitude: 1e-4,
        mu_slope: 0.03,
        ..AM
    };
    let mut regression = Regression::new(1).unwrap();
    let p = regression
        .fit(
            frame(0, &samples, &windows),
            &[model.carrier],
            options,
            Some(&weights),
        )
        .unwrap()
        .harmonics[0];
    let weight_sum = weights.iter().sum::<f64>();
    let mut gradient = [0.0; 4];
    for (n, (&sample, &weight)) in samples.iter().zip(&weights).enumerate() {
        let q = n as f64 - FFT_ORIGIN as f64;
        let u = q / N as f64;
        let (sin, cos) = model.carrier.phase(q).sin_cos();
        for (gradient, basis) in gradient.iter_mut().zip([cos, sin, cos * u, sin * u]) {
            *gradient += basis * weight / weight_sum * (p.source(q) - sample);
        }
    }
    for (n, gradient) in gradient.iter().enumerate() {
        let penalty = if n < 2 {
            options.mu_amplitude
        } else {
            options.mu_slope
        };
        assert!((gradient + penalty * p.coefficients[n]).abs() < 1e-14);
    }
}

#[test]
fn ill_conditioned_orders_degrade_and_invalid_data_is_rejected() {
    let windows = Windows::new();
    let model = model(0);
    let samples = std::array::from_fn(|n| model.source(n as f64 - FFT_ORIGIN as f64));
    let mut regression = Regression::new(2).unwrap();
    let view = frame(0, &samples, &windows);
    let close = [
        model.carrier,
        Carrier {
            hz: model.carrier.hz + 0.03,
            ..model.carrier
        },
    ];
    let (fit, diagnostics, _, _) = regression
        .compare_solvers(view, &close, AM, None)
        .unwrap();
    assert!(
        diagnostics.requested_condition > 1e6,
        "{diagnostics:?}"
    );
    assert_eq!(diagnostics.order, Order::Stationary);
    assert!(fit.harmonics.iter().all(|model| model.valid()));
    assert!(matches!(
        regression.fit(view, &[model.carrier; 2], AM, None),
        Err(Error::IllConditioned)
    ));
    let mut invalid = samples;
    invalid[N - 1] = f64::NAN;
    assert!(matches!(
        regression.fit(frame(0, &invalid, &windows), &close, AM, None),
        Err(Error::InvalidInput)
    ));
    assert!(matches!(
        regression.fit(view, &close, AM, Some(&[-1.0; N])),
        Err(Error::InvalidInput)
    ));
}

struct ForcedIdentity {
    regression: Regression,
    carrier: Carrier,
    spectral: bool,
    merge: MergeSpectra,
}

impl FrameProcessor for ForcedIdentity {
    fn render(&mut self, frame: Frame<'_>, output: Render<'_>) -> Synthesis {
        let fit = self
            .regression
            .fit(frame, &[self.carrier], AM, None)
            .unwrap();
        let phase = Phase::seed(fit.harmonics[0]);
        let ratios = [1.0; N];
        let ratios = RatioHistory::new(frame.time.analysis_start(), &ratios).unwrap();
        let controls = controls(ramp(0.27, 0.91));
        if self.spectral {
            self.merge.clear();
            self.merge
                .accumulate(frame, phase, ratios, controls)
                .unwrap();
            let (remove, add) = self.merge.transform();
            output.spectral(frame, |spectrum| {
                for ((bin, remove), add) in spectrum.iter_mut().zip(remove).zip(add) {
                    bin.re += add.re - remove.re;
                    bin.im += add.im - remove.im;
                }
            })
        } else {
            output.direct(|buffer| {
                buffer.copy_from_slice(&frame.samples[N - M..]);
                phase.add_direct(frame, ratios, controls, buffer).unwrap();
            })
        }
    }
}

#[test]
fn forced_am_identity_meets_minus_240_db_with_the_engine() {
    let harmonic = Harmonic {
        carrier: Carrier {
            hz_per_second: 0.0,
            ..model(0).carrier
        },
        ..model(0)
    };
    let mut input: Vec<_> = (0..5 * N).map(|n| harmonic.source(n as f64)).collect();
    assert!(harmonic.coefficients[2..].iter().all(|&v| v != 0.0));
    input.resize(input.len() + M, 0.0);
    for spectral in [false, true] {
        let mut engine = Engine::<f64, _>::with_processor(
            SAMPLE_RATE,
            ShortWindow::Samples512,
            ForcedIdentity {
                regression: Regression::new(1).unwrap(),
                carrier: harmonic.carrier,
                spectral,
                merge: MergeSpectra::new(),
            },
        )
        .unwrap();
        let mut output = vec![0.0; input.len()];
        for (x, y) in input.chunks(211).zip(output.chunks_mut(211)) {
            engine.process(x, y).unwrap();
        }
        let (signal, error) = input
            .iter()
            .zip(&output[M..])
            .fold((0.0, 0.0), |(s, e), (&x, &y)| {
                (s + x * x, e + (x - y).powi(2))
            });
        let db = 10.0 * (error / signal).log10();
        println!("forced AM identity spectral={spectral}: {db:.2} dB");
        assert!(db <= -240.0, "{db}");
    }
}

#[test]
fn strength_envelopes_link_removal_and_addition_and_aa_only_attenuates_add() {
    let windows = Windows::new();
    let view = frame(0, &[0.0; N], &windows);
    let model = Harmonic {
        carrier: Carrier {
            hz: 18_000.0,
            hz_per_second: 0.0,
        },
        ..model(0)
    };
    let phase = Phase::seed(model);
    let ones = [1.0; N];
    let twice = [2.0; N];
    for strength in [ramp(0.43, 0.43), ramp(0.0, 1.0), ramp(1.0, 0.0)] {
        for ratio in [&ones, &twice] {
            let ratios = RatioHistory::new(-(FFT_ORIGIN as i64), ratio).unwrap();
            let control = Controls {
                formant_gain: 0.4,
                alias_transition: 0.2,
                ..controls(strength)
            };
            let mut out = [0.0; M];
            phase.add_direct(view, ratios, control, &mut out).unwrap();
            for (j, &y) in out.iter().enumerate() {
                let q = j as i64 - M as i64 / 2;
                let x = model.source(q as f64);
                let expected = strength.at(q) * x * if ratio[0] == 1.0 { -0.6 } else { -1.0 };
                assert!((expected - y).abs() < 1e-12);
            }
        }
    }
}

fn transport(model: Harmonic, origin: i64) -> Harmonic {
    let q = (origin - model.origin) as f64;
    let (re, im) = model.envelope(q);
    let rotated = crate::dsp::complex::Complex { re, im }.mul(crate::dsp::complex::Complex::polar(
        1.0,
        model.carrier.phase(q),
    ));
    let [_, _, d, e] = model.coefficients;
    let slope = crate::dsp::complex::Complex { re: d, im: -e }.mul(
        crate::dsp::complex::Complex::polar(1.0, model.carrier.phase(q)),
    );
    Harmonic {
        origin,
        carrier: Carrier {
            hz: model.carrier.omega(q) / HZ_TO_OMEGA,
            ..model.carrier
        },
        coefficients: [rotated.re, -rotated.im, slope.re, -slope.im],
    }
}

#[test]
fn adjacent_frames_share_absolute_time_for_stationary_chirp_and_varying_ratio() {
    let windows = Windows::new();
    // The absolute offset is deliberately beyond f64's exact integer range.
    let start = (1_i64 << 54) + 1000;
    let next = start + H as i64;
    let absolute_ramp = Strength {
        start: start - 60,
        end: start + 150,
        from: 0.2,
        to: 0.7,
    };
    for harmonic in [
        Harmonic {
            carrier: Carrier {
                hz_per_second: 0.0,
                ..model(start).carrier
            },
            coefficients: [0.6, -0.22, 0.0, 0.0],
            ..model(start)
        },
        model(start),
    ] {
        let epsilon = 1e-3;
        let numeric_omega = (harmonic.relative_phase(epsilon) - harmonic.relative_phase(-epsilon))
            / (2.0 * epsilon);
        assert!((numeric_omega - harmonic.omega(0.0)).abs() < 1e-12);
        let shifted = transport(harmonic, next);
        for values in [
            vec![1.45; N + H],
            (0..N + H).map(|n| 1.15 + n as f64 * 0.0002).collect(),
        ] {
            let ratios = RatioHistory::new(start - FFT_ORIGIN as i64, &values).unwrap();
            let first = Phase::seed(harmonic);
            let second = first.advance(next, shifted, ratios, 1e-9).unwrap();
            let mut a = [0.0; M];
            let mut b = [0.0; M];
            let ctrl = controls(absolute_ramp);
            first
                .add_direct(frame(start, &[0.0; N], &windows), ratios, ctrl, &mut a)
                .unwrap();
            second
                .add_direct(frame(next, &[0.0; N], &windows), ratios, ctrl, &mut b)
                .unwrap();
            for (&a, &b) in a[H..].iter().zip(&b) {
                assert!((a - b).abs() < 1e-13, "{a} {b}");
            }
        }
    }
}

#[test]
fn envelope_zero_and_bad_ratio_history_do_not_generate_nonfinite_output() {
    let windows = Windows::new();
    let view = frame(0, &[0.0; N], &windows);
    let zero_crossing = Harmonic {
        coefficients: [0.02, 0.0, 1.0, 0.0],
        ..model(0)
    };
    let phase = Phase::seed(zero_crossing);
    assert!(matches!(
        RatioHistory::new(0, &[1.0, f64::NAN]),
        Err(Error::InvalidInput)
    ));
    let mut output = [0.0; M];
    let ratio = [TAU / PI; N];
    let ctrl = controls(ramp(1.0, 1.0));
    let incomplete = RatioHistory::new(0, &ratio).unwrap();
    assert_eq!(
        phase.add_direct(view, incomplete, ctrl, &mut output),
        Err(Error::InvalidTimeline)
    );
    let complete = RatioHistory::new(-(FFT_ORIGIN as i64), &ratio).unwrap();
    assert!(!phase.add_direct(view, complete, ctrl, &mut output).unwrap());
    assert!(output.iter().all(|&v| v == 0.0));
}

#[test]
fn release_keeps_the_previous_model_and_integrates_the_ratio_history() {
    let windows = Windows::new();
    let harmonic = Harmonic {
        carrier: Carrier {
            hz_per_second: 0.0,
            ..model(0).carrier
        },
        coefficients: [0.6, -0.22, 0.0, 0.0],
        ..model(0)
    };
    let start = -(FFT_ORIGIN as i64);
    let center = H as i64;
    let ratio = |q: f64| 1.5 + 0.0001 * q;
    let values: Vec<_> = (start..center + M as i64 / 2)
        .map(|sample| ratio(sample as f64))
        .collect();
    let ratios = RatioHistory::new(start, &values).unwrap();
    let phase = Phase::seed(harmonic)
        .advance(center, harmonic, ratios, 1e-9)
        .unwrap();
    let release = Strength {
        start: center - 32,
        end: center + 98,
        from: 0.8,
        to: 0.0,
    };
    let mut output = [0.0; M];
    phase
        .add_direct(
            frame(center, &[0.0; N], &windows),
            ratios,
            controls(release),
            &mut output,
        )
        .unwrap();
    for (j, &actual) in output.iter().enumerate() {
        let sample = center + j as i64 - M as i64 / 2;
        let q = sample as f64;
        let shifted_phase = harmonic.center_phase()
            + harmonic.carrier.omega(0.0) * q * (ratio(0.0) + ratio(q)) / 2.0;
        let (re, im) = harmonic.envelope(q);
        let expected =
            release.at(sample) * (re.hypot(im) * shifted_phase.cos() - harmonic.source(q));
        assert!((actual - expected).abs() < 1e-13);
    }
}

#[test]
fn spectral_merge_places_weighted_remove_and_add_at_the_shared_fft_origin() {
    use crate::dsp::{
        complex::Complex,
        fft::Fft,
        stft_pitch::{api::K, time::fft_index},
    };

    let windows = Windows::new();
    let view = frame(1000, &[0.0; N], &windows);
    let model = model(view.time.origin());
    let phase = Phase::seed(model);
    let ratio = [1.37; N];
    let ratios = RatioHistory::new(view.time.analysis_start(), &ratio).unwrap();
    let strengths = Strength {
        start: 700,
        end: 1100,
        from: 0.13,
        to: 0.91,
    };
    let controls = controls(strengths);
    let mut merge = MergeSpectra::new();
    merge.accumulate(view, phase, ratios, controls).unwrap();
    let (remove, add) = merge.transform();
    let fft = Fft::new(K);
    for (spectrum, shifted) in [(remove, false), (add, true)] {
        let mut full = vec![Complex::default(); K];
        full[..spectrum.len()].copy_from_slice(spectrum);
        for (k, bin) in spectrum.iter().enumerate().skip(1).take(K / 2 - 1) {
            full[K - k] = Complex {
                re: bin.re,
                im: -bin.im,
            };
        }
        fft.inverse(&mut full);
        for (n, &w) in windows.analysis.iter().enumerate() {
            let sample = view.time.analysis_start() + n as i64;
            let q = n as f64 - FFT_ORIGIN as f64;
            let (re, im) = model.envelope(q);
            let tone = if shifted {
                re.hypot(im) * (model.center_phase() + ratio[n] * model.relative_phase(q)).cos()
            } else {
                model.source(q)
            };
            let expected = w * strengths.at(sample) * tone;
            assert!((full[fft_index(n)].re - expected).abs() < 1e-13);
        }
    }
}
