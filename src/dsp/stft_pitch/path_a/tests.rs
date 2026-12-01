use crate::dsp::fft::Fft;

use super::super::{
    api::{FrameProcessor, ShortWindow, M, N, SAMPLE_RATE},
    engine::Engine,
    time::{fft_index, FrameTime},
    window::Windows,
};
use super::*;

const SHORT: ShortWindow = ShortWindow::Samples256;

#[derive(Clone, Copy)]
struct Tone {
    bin: f64,
    sweep: f64,
    amplitude: f64,
}

impl Tone {
    fn phase(self, time: f64) -> f64 {
        TAU / K as f64 * time * (self.bin + 0.5 * self.sweep * time)
    }

    fn peak(self, id: u64, time: f64) -> Peak {
        Peak {
            id,
            source_bin: self.bin + self.sweep * (time - 561.0),
            local_bin: self.bin + self.sweep * time,
            input_phase: self.phase(time),
            core_width: 7.0,
            outer_width: 14.0,
            activity: 1.0,
        }
    }
}

/// Independently compute each ROI's DTFT shift through signed-time
/// modulation. Only the partition, horizontal phase and boundary policy
/// are shared with the interpolated path.
fn exact_shift(
    path: &mut PathA,
    bins: &mut [Complex; BINS],
    peaks: &[Peak],
    fft: &Fft,
    work: &mut [Complex; K],
) {
    path.partition(bins, peaks, None);
    for (peak, phase) in peaks.iter().zip(&path.phases) {
        work.fill(Complex::default());
        for k in peak.support() {
            work[k] = path.input[k].scale(path.weights[k] * peak.weight(k));
        }
        let radians = TAU * (phase.target_bin - peak.local_bin) / K as f64;
        fft.inverse(work);
        for (i, value) in work.iter_mut().enumerate() {
            let q = if i < K / 2 {
                i as f64
            } else {
                i as f64 - K as f64
            };
            *value = value.mul(Complex::polar(
                1.0,
                q * radians + phase.output_phase - peak.input_phase,
            ));
        }
        fft.forward(work);
        for k in 1..NYQUIST {
            accumulate(
                &mut bins[k],
                work[k].scale(edge_gain(phase.target_bin) * edge_gain(k as f64)),
            );
        }
    }
}

struct Runner {
    tone: Tone,
    ratio: f64,
    path: PathA,
    oracle: Option<(Fft, Box<[Complex; K]>)>,
}

impl FrameProcessor for Runner {
    fn render(&mut self, frame: Frame<'_>, output: Render<'_>) -> Synthesis {
        let peaks = &[self.tone.peak(0, frame.time.origin() as f64)];
        let Some((fft, work)) = self.oracle.as_mut() else {
            return self.path.render(frame, output, self.ratio, peaks, None);
        };
        self.path.prepare(frame, self.ratio, peaks, None);
        output.spectral(frame, |bins| {
            exact_shift(&mut self.path, bins, peaks, fft, work)
        })
    }
}

fn compare_frame(tones: &[Tone], ratio: f64, origin: i64) -> (f64, f64) {
    let windows = Windows::new();
    let frame_time = FrameTime {
        end: origin + (M / 2) as i64,
    };
    let samples = std::array::from_fn(|i| {
        let t = (frame_time.analysis_start() + i as i64) as f64;
        tones
            .iter()
            .map(|tone| tone.amplitude * tone.phase(t).cos())
            .sum()
    });
    let frame = Frame {
        time: frame_time,
        samples: &samples,
        analysis_window: &windows.analysis,
        amplitude_centroid: windows.amplitude_centroid,
        energy_centroid: windows.energy_centroid,
        short_window: SHORT,
    };
    let fft = Fft::new(K);
    let mut work = Box::new([Complex::default(); K]);
    for (n, sample) in samples.iter().enumerate() {
        work[fft_index(n)].re = sample * windows.analysis[n];
    }
    fft.forward(work.as_mut_slice());
    let mut actual: [Complex; BINS] = work[..BINS].try_into().unwrap();
    let mut expected = actual;
    let peaks = tones
        .iter()
        .enumerate()
        .map(|(i, tone)| tone.peak(i as u64, origin as f64))
        .collect::<Vec<_>>();
    let mut path = PathA::new();
    path.prepare(frame, ratio, &peaks, None);
    path.shift(&mut actual, ratio, &peaks, None, |_, _| 1.0, |_| 1.0);
    exact_shift(&mut path, &mut expected, &peaks, &fft, &mut work);

    let reference = expected
        .iter()
        .map(|v| v.re.powi(2) + v.im.powi(2))
        .sum::<f64>();
    let error = actual
        .iter()
        .zip(expected)
        .map(|(a, b)| (a.re - b.re).powi(2) + (a.im - b.im).powi(2))
        .sum::<f64>();
    let peak_error = tones
        .iter()
        .map(|tone| {
            let k = (ratio * (tone.bin + tone.sweep * origin as f64)).round() as usize;
            20.0 * (actual[k].re.hypot(actual[k].im) / expected[k].re.hypot(expected[k].im))
                .log10()
                .abs()
        })
        .fold(0.0, f64::max);
    ((error / reference).sqrt(), peak_error)
}

#[test]
fn spectra_against_exact_time_domain_shift() {
    let sine = Tone {
        bin: 192.0,
        sweep: 0.0,
        amplitude: 0.55,
    };
    let fraction = Tone {
        bin: 192.31,
        ..sine
    };
    let chirp = Tone {
        bin: 187.1,
        sweep: 0.003,
        ..sine
    };
    let close = Tone {
        bin: 204.45,
        amplitude: 0.35,
        ..sine
    };
    for (name, tones, ratio, complex_limit, amplitude_limit) in [
        ("integer sine", &[sine][..], 1.125, 1e-12, 1e-10),
        ("fractional sine", &[fraction][..], 1.137, 0.0006, 0.003),
        ("chirp", &[chirp][..], 1.13, 0.001, 0.003),
        (
            "close harmonics, overlapping ROIs",
            &[fraction, close][..],
            0.72,
            0.004,
            0.005,
        ),
        (
            "DC and Nyquist edges",
            &[
                Tone { bin: 10.7, ..sine },
                Tone {
                    bin: 2036.3,
                    ..close
                },
            ][..],
            1.003,
            0.0002,
            0.002,
        ),
    ] {
        let (complex, amplitude) = compare_frame(tones, ratio, 2304);
        println!("{name}: relative complex RMS {complex:.6e}, max peak-bin amplitude error {amplitude:.6} dB");
        assert!(
            complex < complex_limit && amplitude < amplitude_limit,
            "{name}"
        );
    }
}

fn sidebands(output: &[f64], bin: f64) -> f64 {
    let angle = TAU * bin / K as f64;
    let (mut re, mut im) = (0.0, 0.0);
    for (i, &sample) in output.iter().enumerate() {
        let phase = angle * i as f64;
        re += sample * phase.cos();
        im += sample * phase.sin();
    }
    let norm = 2.0 / output.len() as f64;
    let carrier = (re * norm, im * norm);
    let residual: f64 = output
        .iter()
        .enumerate()
        .map(|(i, &sample)| {
            let phase = angle * i as f64;
            (sample - carrier.0 * phase.cos() - carrier.1 * phase.sin()).powi(2)
        })
        .sum();
    10.0 * (residual / (0.5 * output.len() as f64 * (carrier.0.powi(2) + carrier.1.powi(2))))
        .log10()
}

#[test]
fn engine_sidebands_and_chunk_boundaries_against_exact_shift() {
    let tone = Tone {
        bin: 191.31,
        sweep: 0.0,
        amplitude: 0.55,
    };
    let target = 217.0;
    let ratio = target / tone.bin;
    let input: Vec<_> = (0..N + K + M)
        .map(|i| tone.amplitude * tone.phase(i as f64).cos())
        .collect();
    let render = |exact: bool, block| {
        let runner = Runner {
            tone,
            ratio,
            path: PathA::new(),
            oracle: exact.then(|| (Fft::new(K), Box::new([Complex::default(); K]))),
        };
        let mut engine = Engine::with_processor(SAMPLE_RATE, SHORT, runner).unwrap();
        let mut output = vec![0.0; input.len()];
        for (input, output) in input.chunks(block).zip(output.chunks_mut(block)) {
            engine.process(input, output).unwrap();
        }
        output
    };
    let actual = render(false, 137);
    assert_eq!(actual, render(false, input.len()));
    let exact = render(true, 137);
    let actual_db = sidebands(&actual[N + M..], target);
    let exact_db = sidebands(&exact[N + M..], target);
    println!("stationary WOLA sidebands {actual_db:.2} dBc, exact ROI shift {exact_db:.2} dBc");
    assert!(actual_db < -50.0 && exact_db < -50.0);
    assert!(actual_db < exact_db + 0.5);
}

#[test]
#[ignore = "offline Release sweep of the stationary core targets"]
fn stationary_core_quality() {
    use super::super::evaluation::{tone_metrics, QUALITY_LENGTH, STEPS};

    let tone = Tone {
        bin: 191.31,
        sweep: 0.0,
        amplitude: 0.55,
    };
    let start = 2 * N + M;
    let input: Vec<_> = (0..start + QUALITY_LENGTH)
        .map(|i| tone.amplitude * tone.phase(i as f64).cos())
        .collect();
    let mut output = vec![0.0; input.len()];
    println!("M/H,semitones,core_cents,core_gain_dB,core_residual_dBc");
    for step in STEPS {
        let ratio = 2.0_f64.powf(f64::from(step) / 12.0);
        let runner = Runner {
            tone,
            ratio,
            path: PathA::new(),
            oracle: None,
        };
        let mut engine = Engine::with_processor(SAMPLE_RATE, SHORT, runner).unwrap();
        engine.process(&input, &mut output).unwrap();
        let target_hz = tone.bin * ratio * f64::from(SAMPLE_RATE) / K as f64;
        let [cents, gain, residual] = tone_metrics(&output[start..], target_hz, tone.amplitude);
        assert!(cents.is_finite() && gain.is_finite() && residual.is_finite());
        println!("{M}/{H},{step:+},{cents:.3},{gain:.3},{residual:.2}");
    }
}

#[test]
fn neutral_spectral_path_preserves_bits_and_active_processing_is_allocation_free() {
    #[cfg(not(feature = "cpal-backend"))]
    use crate::dsp::test_alloc::COUNT;
    use std::time::Instant;

    let tone = Tone {
        bin: 191.31,
        sweep: 0.0,
        amplitude: 0.55,
    };
    let input: Vec<_> = (0..48000)
        .map(|i| tone.amplitude * tone.phase(i as f64).cos())
        .collect();
    let mut output = vec![0.0; input.len()];
    let mut identity = Engine::new(
        SAMPLE_RATE,
        SHORT,
        super::super::api::IdentityMode::ForcedWola,
    )
    .unwrap();
    let mut neutral = vec![0.0; input.len()];
    identity.process(&input, &mut neutral).unwrap();
    for ratio in [1.0, 0.72, 1.125, 1.137] {
        let runner = Runner {
            tone,
            ratio,
            path: PathA::new(),
            oracle: None,
        };
        let mut engine = Engine::with_processor(SAMPLE_RATE, SHORT, runner).unwrap();
        let start = Instant::now();
        #[cfg(not(feature = "cpal-backend"))]
        COUNT.set(Some(0));
        let result = engine.process(&input, &mut output);
        #[cfg(not(feature = "cpal-backend"))]
        assert_eq!(COUNT.replace(None), Some(0));
        let elapsed = start.elapsed();
        result.unwrap();
        println!(
            "ratio {ratio:.3}: {:.2} us/hop (one peak, including FFT/WOLA)",
            elapsed.as_secs_f64() * 1e6 / (input.len() / H) as f64
        );
        if ratio == 1.0 {
            assert!(output
                .iter()
                .zip(&neutral)
                .all(|(a, b)| a.to_bits() == b.to_bits()));
        }
    }
}

#[test]
fn partition_is_complementary_and_omits_dc_and_nyquist() {
    let first = Tone {
        bin: 4.2,
        sweep: 0.0,
        amplitude: 1.0,
    }
    .peak(0, 0.0);
    let second = Peak {
        id: 1,
        source_bin: 12.7,
        activity: 0.65,
        ..first
    };
    let peaks = [first, second];
    let mut path = PathA::new();
    let mut bins = [Complex::polar(1.0, 0.7); BINS];
    let mask = [0.75; BINS];
    path.partition(&mut bins, &peaks, Some(&mask));
    for (k, residual) in bins.into_iter().enumerate() {
        let allocations = peaks
            .iter()
            .filter(|p| p.support().contains(&k))
            .map(|p| p.weight(k) * path.weights[k])
            .sum::<f64>();
        assert!((residual.re.hypot(residual.im) + allocations - 1.0).abs() < 1e-14);
        if k == 0 || k == NYQUIST || k == 40 {
            assert_eq!(allocations, 0.0);
        }
    }
    let k = 10;
    assert!(first.weight(k) > 0.0 && second.weight(k) > 0.0);
    assert!((path.weights[k] * (first.weight(k) + second.weight(k)) - 0.75).abs() < 1e-14);
}

#[test]
fn phase_integrates_targets_and_resets_on_route_gap() {
    let window = Windows::new();
    let mut frame = Frame {
        time: FrameTime { end: 1024 },
        samples: &[0.0; N],
        analysis_window: &window.analysis,
        amplitude_centroid: window.amplitude_centroid,
        energy_centroid: window.energy_centroid,
        short_window: SHORT,
    };
    let mut peak = Tone {
        bin: 190.0,
        sweep: 0.0,
        amplitude: 1.0,
    }
    .peak(3, 0.0);
    peak.input_phase = 0.3;
    let mut path = PathA::new();
    path.prepare(frame, 1.2, &[peak], None);
    frame.time.end += H as i64;
    peak.local_bin = 191.5;
    peak.input_phase = -0.4;
    path.prepare(frame, 1.1, &[peak], None);
    let expected = wrap_phase(0.3 + TAU * H as f64 / K as f64 * (190.0 * 1.2 + 191.5 * 1.1) / 2.0);
    assert!((path.phases[0].output_phase - expected).abs() < 1e-13);

    frame.time.end += 2 * H as i64;
    path.prepare(frame, 1.1, &[peak], None);
    assert_eq!(path.phases[0].output_phase, peak.input_phase);
    frame.time.end += H as i64;
    path.prepare(frame, 1.0, &[peak], None);
    assert!(!path.phases[0].aligned);
    assert_ne!(path.phases[0].output_phase, peak.input_phase);
    for _ in 0..16 {
        frame.time.end += H as i64;
        peak.input_phase =
            wrap_phase(peak.input_phase + TAU * H as f64 * peak.local_bin / K as f64);
        path.prepare(frame, 1.0, &[peak], None);
    }
    assert!(path.phases[0].aligned);
    assert_eq!(path.phases[0].output_phase, peak.input_phase);
}

#[test]
fn out_of_band_peak_is_removed_without_wraparound() {
    let window = Windows::new();
    let frame = Frame {
        time: FrameTime { end: N as i64 },
        samples: &[0.0; N],
        analysis_window: &window.analysis,
        amplitude_centroid: window.amplitude_centroid,
        energy_centroid: window.energy_centroid,
        short_window: SHORT,
    };
    let tone = Tone {
        bin: 2043.0,
        sweep: 0.0,
        amplitude: 1.0,
    };
    let peaks = [tone.peak(0, 0.0)];
    let mut path = PathA::new();
    let mut bins = [Complex::default(); BINS];
    for k in [0, 2043, NYQUIST] {
        bins[k].re = 1.0;
    }
    path.prepare(frame, 1.01, &peaks, None);
    path.shift(&mut bins, 1.01, &peaks, None, |_, _| 1.0, |_| 1.0);
    assert_eq!(bins[0].re, 1.0);
    assert_eq!(bins[NYQUIST].re, 1.0);
    assert!(bins[1..NYQUIST].iter().all(|v| v.re == 0.0 && v.im == 0.0));
}
