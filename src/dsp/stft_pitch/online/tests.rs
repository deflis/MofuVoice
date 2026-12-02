use super::*;
use crate::dsp::stft_pitch::api::SAMPLE_RATE;

const MODES: [Mode; 4] = [Mode::AFull, Mode::BLimited, Mode::BFull, Mode::HybridBA];

fn online(mode: Mode, parameters: Parameters, identity: bool) -> OnlineEngine<f64> {
    OnlineEngine::new(
        SAMPLE_RATE,
        ShortWindow::Samples256,
        mode,
        parameters,
        identity,
    )
    .unwrap()
}

fn render(engine: &mut OnlineEngine<f64>, signal: &[f64], block: usize) -> Vec<f64> {
    let mut output = vec![0.0; signal.len()];
    for (input, output) in signal.chunks(block).zip(output.chunks_mut(block)) {
        engine.process(input, output).unwrap();
    }
    output
}

fn tone(hz: f64, i: usize) -> f64 {
    (TAU * hz * i as f64 / f64::from(SAMPLE_RATE)).cos()
}

fn amplitude(signal: &[f64], hz: f64) -> f64 {
    let mut re = 0.0;
    let mut im = 0.0;
    for (i, &sample) in signal.iter().enumerate() {
        let (sin, cos) = (TAU * hz * i as f64 / f64::from(SAMPLE_RATE)).sin_cos();
        re += sample * cos;
        im += sample * sin;
    }
    2.0 * re.hypot(im) / signal.len() as f64
}

fn missing_fundamental(i: usize) -> f64 {
    0.16 * tone(400.0, i)
        + 0.13 * tone(600.0, i)
        + 0.10 * tone(1000.0, i)
        + 0.08 * tone(1_400.0, i)
        + 0.07 * tone(4_200.0, i)
        + 0.0005 * tone(8_700.0, i)
}

#[test]
fn all_modes_offer_bit_exact_dry_and_forced_processing_identity() {
    let input: Vec<_> = (0..4096).map(missing_fundamental).collect();
    for mode in MODES {
        let mut dry = online(mode, Parameters::NEUTRAL, true);
        assert_eq!(dry.latency_samples(), M);
        let mut exceptional = input.clone();
        exceptional[0] = -0.0;
        exceptional[1] = f64::from_bits(0x7ff8_0000_0000_1234);
        let output = render(&mut dry, &exceptional, 193);
        assert!(output[..M].iter().all(|v| v.to_bits() == 0));
        for (&actual, &expected) in output[M..].iter().zip(&exceptional) {
            assert_eq!(actual.to_bits(), expected.to_bits(), "{mode:?}");
        }
        let mut forced = online(mode, Parameters::NEUTRAL, false);
        let output = render(&mut forced, &input, 193);
        assert!(output[..M].iter().all(|&v| v == 0.0));
        assert!(
            output[M..]
                .iter()
                .zip(&input)
                .all(|(a, b)| (a - b).abs() < 2e-12),
            "{mode:?}"
        );
    }
}

#[test]
fn missing_fundamental_routing_and_residuals_per_mode() {
    let input: Vec<_> = (0..(6_400 + 4_800)).map(missing_fundamental).collect();
    let params = Parameters {
        pitch: 1.35,
        envelope_strength: 0.0,
        ..Parameters::NEUTRAL
    };
    for mode in MODES {
        let output = render(&mut online(mode, params, false), &input, 231);
        let steady = &output[6_400..];
        let low_added = amplitude(steady, 540.0);
        let low_residual = amplitude(steady, 400.0);
        let high_added = amplitude(steady, 5_670.0);
        let high_residual = amplitude(steady, 4_200.0);
        let noise = amplitude(steady, 8_700.0);
        eprintln!("{mode:?}: low={low_added:.5}/{low_residual:.5} high={high_added:.5}/{high_residual:.5} residual={noise:.5}");
        assert!(
            (0.10..0.19).contains(&low_added),
            "{mode:?} low add {low_added}"
        );
        assert!(low_residual < 0.045, "{mode:?} low residual {low_residual}");
        assert!(
            amplitude(steady, 270.0) < 0.01,
            "{mode:?} synthesized missing fundamental"
        );
        assert!(
            (0.00035..0.00065).contains(&noise),
            "{mode:?} nonperiodic residual {noise}"
        );
        if mode == Mode::BLimited {
            assert!(high_added < 0.01 && (0.06..0.08).contains(&high_residual));
        } else {
            assert!(
                (0.04..0.085).contains(&high_added),
                "{mode:?} high add {high_added}"
            );
            assert!(
                high_residual < 0.025,
                "{mode:?} high residual {high_residual}"
            );
        }
    }
}

#[test]
fn dense_harmonics_shift_the_fundamental_in_every_mode() {
    let f0 = 200.0;
    let pitch = 2f64.powf(7.0 / 12.0);
    let input: Vec<_> = (0..12_800)
        .map(|i| {
            (1..=20)
                .map(|h| {
                    let weight = 0.1 / (f64::from(h)).sqrt();
                    weight * tone(f0 * f64::from(h), i)
                })
                .sum::<f64>()
        })
        .collect();
    let params = Parameters {
        pitch,
        envelope_strength: 0.0,
        ..Parameters::NEUTRAL
    };
    for mode in MODES {
        let output = render(&mut online(mode, params, false), &input, 251);
        let steady = &output[6_400..];
        let target = amplitude(steady, f0 * pitch);
        let residual = amplitude(steady, f0);
        eprintln!("{mode:?}: target={target:.5} residual={residual:.5}");
        assert!(
            target > 0.05,
            "{mode:?} missing shifted fundamental {target}"
        );
        assert!(
            residual < 0.02,
            "{mode:?} original fundamental residual {residual}"
        );
    }
}

#[test]
fn formant_only_keeps_pitch_and_changes_tracked_amplitudes() {
    let input: Vec<_> = (0..11_200)
        .map(|i| {
            (2..=15)
                .map(|h| {
                    let hz = 200.0 * f64::from(h);
                    let a = 0.015 + 0.12 * (-((hz - 1200.0) / 420.0).powi(2)).exp();
                    a * tone(hz, i)
                })
                .sum()
        })
        .collect();
    for mode in MODES {
        let params = Parameters {
            formant: 1.3,
            ..Parameters::NEUTRAL
        };
        let output = render(&mut online(mode, params, false), &input, 317);
        let steady = &output[6400..];
        let original = &input[6400 - M..input.len() - M];
        let before = amplitude(original, 1200.0);
        let after = amplitude(steady, 1200.0);
        eprintln!("{mode:?}: formant-only at 1200 Hz {before:.5} -> {after:.5}");
        // Formant 1.3 should pull the 1200 Hz peak down toward ~923 Hz (~-3 dB).
        assert!(
            after < before * 0.85,
            "{mode:?}: formant attenuation too weak {before:.5} -> {after:.5}"
        );
        assert!(amplitude(steady, 1_250.0) < 0.015, "{mode:?}");
    }
}

#[test]
fn parameter_changes_preserve_time_and_resynchronize_to_dry() {
    let input: Vec<_> = (0..17_408).map(missing_fundamental).collect();
    for mode in MODES {
        let automate = |block| {
            let mut engine = online(mode, Parameters::NEUTRAL, false);
            let mut result = render(&mut engine, &input[..2201], block);
            for (range, pitch, formant, aperiodic_strength) in [
                (2201..3961, 1.25, 1.1, 0.5),
                (3961..6137, 1.45, 1.25, 0.5),
                (6137..input.len(), 1.0, 1.0, 0.0),
            ] {
                engine
                    .set_parameters(Parameters {
                        pitch,
                        formant,
                        aperiodic_strength,
                        ..Parameters::NEUTRAL
                    })
                    .unwrap();
                result.extend(render(&mut engine, &input[range], block));
            }
            result
        };
        let output = automate(79);
        assert_eq!(output, automate(512), "{mode:?}");
        assert!(output[..M].iter().all(|&v| v == 0.0));
        assert!(
            output.iter().all(|v| v.is_finite() && v.abs() < 1.0),
            "{mode:?}"
        );
        assert!(
            output[15_360..]
                .iter()
                .zip(&input[15_360 - M..])
                .all(|(a, b)| (a - b).abs() < 2e-12),
            "{mode:?}"
        );
    }
}

#[test]
fn invalid_parameters_are_rejected_before_processing() {
    for pitch in [f64::NAN, f64::INFINITY, 0.0, -1.0, 17.0] {
        let parameters = Parameters {
            pitch,
            ..Parameters::NEUTRAL
        };
        assert!(matches!(
            OnlineEngine::<f64>::new(
                SAMPLE_RATE,
                ShortWindow::Samples256,
                Mode::BFull,
                parameters,
                false
            ),
            Err(Error::InvalidParameter("pitch"))
        ));
    }
    let mut engine = online(Mode::AFull, Parameters::NEUTRAL, false);
    let invalid = Parameters {
        aperiodic_strength: 1.1,
        ..Parameters::NEUTRAL
    };
    assert_eq!(
        engine.set_parameters(invalid),
        Err(Error::InvalidParameter("aperiodic_strength"))
    );
}

#[cfg(not(feature = "cpal-backend"))]
#[test]
fn active_routes_do_not_allocate() {
    use crate::dsp::test_alloc::COUNT;

    let input: Vec<_> = (0..4096).map(missing_fundamental).collect();
    let mut output = vec![0.0; input.len()];
    for mode in MODES {
        for aperiodic_strength in [0.0, 0.5] {
            let mut engine = online(
                mode,
                Parameters {
                    pitch: 1.2,
                    formant: 1.3,
                    aperiodic_strength,
                    ..Parameters::NEUTRAL
                },
                false,
            );
            COUNT.set(Some(0));
            let result = engine.process(&input, &mut output);
            let allocations = COUNT.replace(None);
            result.unwrap();
            assert_eq!(
                allocations,
                Some(0),
                "{mode:?} strength {aperiodic_strength}"
            );
            assert!(output.iter().all(|sample| sample.is_finite()));
        }
    }
}
