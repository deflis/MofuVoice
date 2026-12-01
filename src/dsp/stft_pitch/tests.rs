use std::f64::consts::TAU;

use crate::dsp::complex::Complex;

use super::{
    api::{
        Error, Frame, FrameProcessor, IdentityMode, Render, ShortWindow, Synthesis, H, K, M, N, NM,
        SAMPLE_RATE,
    },
    engine::Engine,
    time::{fft_index, FrameTime, FFT_ORIGIN},
    window::Windows,
};

const SHORT: ShortWindow = ShortWindow::Samples256;

#[test]
fn verifies_window_overlap_and_distinct_centroids() {
    let windows = Windows::new();
    for phase in 0..H {
        let mut spectral = 0.0;
        let mut direct = 0.0;
        for j in (phase..M).step_by(H) {
            spectral += windows.analysis[N - M + j] * windows.synthesis[j];
            direct += windows.direct[j];
        }
        assert!((spectral - 1.0).abs() < 1e-14);
        assert!((direct - 1.0).abs() < 1e-14);
    }
    assert!((windows.amplitude_centroid - 1231.0058).abs() < 1e-4);
    assert!((windows.energy_centroid - 1300.1744).abs() < 1e-4);
}

#[test]
fn phase_and_normalization_match_absolute_origin() {
    struct Inspect {
        next_end: i64,
        impulse_time: i64,
    }
    impl FrameProcessor for Inspect {
        fn render(&mut self, frame: Frame<'_>, output: Render<'_>) -> Synthesis {
            let time = frame.time;
            assert_eq!(time, FrameTime { end: self.next_end });
            self.next_end += H as i64;
            assert_eq!(frame.short_window.len(), 512);
            assert_eq!(
                time.finalized(),
                time.end - M as i64..time.end - M as i64 + H as i64
            );
            assert_eq!(time.origin() - time.analysis_start(), FFT_ORIGIN as i64);
            let index = (self.impulse_time - time.analysis_start()) as usize;
            let offset = self.impulse_time - time.origin();
            for (n, &sample) in frame.samples.iter().enumerate() {
                assert_eq!(sample, if n == index { 1.0 } else { 0.0 });
            }
            output.spectral(frame, |bins| {
                for (k, &actual) in bins.iter().enumerate() {
                    let expected = if index < N {
                        Complex::polar(
                            frame.analysis_window[index],
                            -TAU * k as f64 * offset as f64 / K as f64,
                        )
                    } else {
                        Complex::default()
                    };
                    assert!((actual.re - expected.re).hypot(actual.im - expected.im) < 2e-12);
                }
            })
        }
    }

    assert_eq!(NM, 1024);
    assert_eq!(SHORT.len(), 256);
    assert_eq!(fft_index(0), K - FFT_ORIGIN);
    assert_eq!(fft_index(FFT_ORIGIN - 1), K - 1);
    assert_eq!(fft_index(FFT_ORIGIN), 0);

    let impulse_time = H + 5;
    let mut input = [0.0_f64; M + 7 * H];
    input[impulse_time] = 1.0;
    let mut output = [0.0; M + 7 * H];
    let mut engine = Engine::with_processor(
        SAMPLE_RATE,
        ShortWindow::Samples512,
        Inspect {
            next_end: H as i64,
            impulse_time: impulse_time as i64,
        },
    )
    .unwrap();
    assert_eq!(engine.latency_samples(), M);
    engine.process(&input, &mut output).unwrap();
    for (n, &actual) in output.iter().enumerate() {
        let expected = if n == impulse_time + M { 1.0 } else { 0.0 };
        assert!((actual - expected).abs() < 1e-12, "sample {n}: {actual}");
    }
}

fn process_split<T: crate::dsp::Sample, P: FrameProcessor>(
    engine: &mut Engine<T, P>,
    input: &[T],
    output: &mut [T],
) {
    let sizes = [0, 1, H - 1, H + 3, M + H + 7, 5, 2 * H];
    let mut start = 0;
    for size in sizes.into_iter().cycle() {
        let end = (start + size).min(input.len());
        engine
            .process(&input[start..end], &mut output[start..end])
            .unwrap();
        start = end;
        if start == input.len() {
            break;
        }
    }
}

#[test]
fn delayed_dry_preserves_every_sample_bit() {
    let patterns: [u32; 8] = [
        0, 0x80000000, 1, 0x80000001, 0x7fc01234, 0x7f801234, 0x7f800000, 0xbf800000,
    ];
    let mut seed = 42_u32;
    let mut input: Vec<_> = (0..9 * M)
        .map(|n| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            f32::from_bits(if n % 2 == 0 {
                patterns[n / 2 % patterns.len()]
            } else {
                seed
            })
        })
        .collect();
    input.extend([0.0; M]);
    let mut output = vec![1.0; input.len()];
    let mut engine = Engine::new(SAMPLE_RATE, SHORT, IdentityMode::DelayedDry).unwrap();
    process_split(&mut engine, &input, &mut output);
    let expected = [0.0_f32; M].iter().chain(&input);
    for (&actual, &sample) in output.iter().zip(expected) {
        assert_eq!(actual.to_bits(), sample.to_bits());
    }
}

fn signal() -> Vec<f64> {
    let mut seed = 22_u32;
    let mut signal: Vec<_> = (0..80 * H + 11)
        .map(|n| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            0.2 + 0.25 * (TAU * 0.031 * n as f64).sin()
                + 0.5 * (f64::from(seed) / f64::from(u32::MAX) - 0.5)
        })
        .collect();
    signal.extend([0.0; M]);
    signal
}

#[test]
fn forced_wola_null_and_block_partition_invariance() {
    let input = signal();
    let mut split = vec![0.0; input.len()];
    let mut whole = vec![0.0; input.len()];
    let mut engine = Engine::new(SAMPLE_RATE, SHORT, IdentityMode::ForcedWola).unwrap();
    process_split(&mut engine, &input, &mut split);
    Engine::new(SAMPLE_RATE, SHORT, IdentityMode::ForcedWola)
        .unwrap()
        .process(&input, &mut whole)
        .unwrap();
    assert!(split
        .iter()
        .zip(&whole)
        .all(|(&a, &b)| a.to_bits() == b.to_bits()));
    assert_eq!(&split[..M], &[0.0; M]);
    let max_error = split[M..]
        .iter()
        .zip(&input)
        .map(|(&a, &b)| (a - b).abs())
        .fold(0.0, f64::max);
    println!("Forced WOLA f64 peak error: {max_error:e}");
    assert!(max_error <= 1e-12);

    let input: Vec<_> = input.into_iter().map(|sample| sample as f32).collect();
    let mut output = vec![0.0; input.len()];
    let mut engine = Engine::new(SAMPLE_RATE, SHORT, IdentityMode::ForcedWola).unwrap();
    process_split(&mut engine, &input, &mut output);
    let (error, reference) = output[M..].iter().zip(&input).fold(
        (0.0, 0.0),
        |(error, reference), (&actual, &expected)| {
            (
                error + (f64::from(actual) - f64::from(expected)).powi(2),
                reference + f64::from(expected).powi(2),
            )
        },
    );
    let null_db = 10.0 * (error / reference).log10();
    println!("Forced WOLA f32 I/O relative RMS null: {null_db:.2} dB");
    assert!(null_db <= -110.0);
}

struct DirectIdentity;

impl FrameProcessor for DirectIdentity {
    fn render(&mut self, frame: Frame<'_>, output: Render<'_>) -> Synthesis {
        output.direct(|samples| samples.copy_from_slice(&frame.samples[N - M..]))
    }
}

#[test]
fn direct_output_uses_the_same_fixed_delay_and_normalization() {
    let input = signal();
    let mut output = vec![0.0; input.len()];
    let mut engine = Engine::with_processor(SAMPLE_RATE, SHORT, DirectIdentity).unwrap();
    process_split(&mut engine, &input, &mut output);
    assert_eq!(&output[..M], &[0.0; M]);
    assert!(output[M..]
        .iter()
        .zip(&input)
        .all(|(&a, &b)| (a - b).abs() <= 1e-12));
}

#[test]
fn rejects_invalid_rate_and_block_without_advancing() {
    assert!(matches!(
        Engine::<f64>::new(44_100, SHORT, IdentityMode::ForcedWola),
        Err(Error::UnsupportedSampleRate(44_100))
    ));
    let mut engine = Engine::new(SAMPLE_RATE, SHORT, IdentityMode::DelayedDry).unwrap();
    let mut output = [2.0; M + 1];
    assert_eq!(
        engine.process(&[7.0], &mut output),
        Err(Error::BlockLengthMismatch {
            input: 1,
            output: M + 1
        })
    );
    assert_eq!(output, [2.0; M + 1]);
    let mut input = [0.0; M + 1];
    input[0] = 1.0;
    engine.process(&input, &mut output).unwrap();
    assert_eq!(&output[..M], &[0.0; M]);
    assert_eq!(output[M], 1.0);
}

#[cfg(not(feature = "cpal-backend"))]
#[test]
fn all_foundation_routes_process_without_allocating() {
    use crate::dsp::test_alloc::COUNT;

    fn check<P: FrameProcessor>(mut engine: Engine<f64, P>) {
        let input = [0.5; 3 * M + H + 1];
        let mut output = [0.0; 3 * M + H + 1];
        COUNT.with(|count| count.set(Some(0)));
        process_split(&mut engine, &input, &mut output);
        let count = COUNT.with(|count| count.replace(None));
        assert_eq!(count, Some(0));
    }
    check(Engine::new(SAMPLE_RATE, SHORT, IdentityMode::DelayedDry).unwrap());
    check(Engine::new(SAMPLE_RATE, SHORT, IdentityMode::ForcedWola).unwrap());
    check(Engine::with_processor(SAMPLE_RATE, SHORT, DirectIdentity).unwrap());
}
