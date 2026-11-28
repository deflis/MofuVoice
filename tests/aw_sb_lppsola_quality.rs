use mofu_voice::{
    audio::{AudioProcessor, DspSettings},
    cli::Options,
    pitch::{PitchAlgorithm, PitchSettings},
};
use std::f64::consts::{PI, TAU};

const RATES: [u32; 2] = [44_100, 48_000];
const ALGORITHM: PitchAlgorithm = PitchAlgorithm::AwSbLppsola;
const DELAY: usize = 480;
const F0: f64 = 120.0;

fn settings(semitones: f64, preserve_formants: bool, formant_shift: f64) -> PitchSettings {
    PitchSettings {
        algorithm: ALGORITHM,
        semitones,
        preserve_formants,
        formant_shift,
        ..PitchSettings::default()
    }
}

fn vowel(rate: u32, len: usize, f0: f64, glide: bool) -> Vec<f64> {
    let mut phase = 1.0;
    let mut memory = [[0.0; 2]; 3];
    let poles = [(730.0, 80.0), (1090.0, 95.0), (2440.0, 130.0)].map(|(frequency, bandwidth)| {
        let radius = (-PI * bandwidth / f64::from(rate)).exp();
        (
            2.0 * radius * (TAU * frequency / f64::from(rate)).cos(),
            radius * radius,
        )
    });
    let mut input: Vec<_> = (0..len)
        .map(|i| {
            let mut sample = 0.0;
            if phase >= 1.0 {
                phase -= 1.0;
                sample = 1.0;
            }
            let frequency = if glide {
                105.0 + 65.0 * i as f64 / len as f64
            } else {
                f0
            };
            phase += frequency / f64::from(rate);
            for ((feedback, radius_squared), history) in poles.into_iter().zip(&mut memory) {
                sample += feedback * history[0] - radius_squared * history[1];
                *history = [sample, history[0]];
            }
            sample
        })
        .collect();
    let gain = 0.2 / input.iter().map(|x| x.abs()).fold(0.0, f64::max);
    input.iter_mut().for_each(|sample| *sample *= gain);
    input
}

fn render(rate: u32, control: PitchSettings, input: &[f64]) -> Vec<f64> {
    let mut shifter = control.build_with_sample_rate(rate).unwrap();
    let mut output = vec![0.0; input.len()];
    shifter.process_block(input, &mut output);
    output
}

fn assert_same_bits(expected: &[f64], actual: &[f64]) {
    assert_eq!(expected.len(), actual.len());
    for (i, (&expected, &actual)) in expected.iter().zip(actual).enumerate() {
        assert_eq!(expected.to_bits(), actual.to_bits(), "sample {i}");
    }
}

fn assert_bounded(signal: &[f64]) {
    assert!(signal.iter().all(|x| x.is_finite() && x.abs() <= 1.0));
}

fn rms(signal: &[f64]) -> f64 {
    (signal.iter().map(|x| x * x).sum::<f64>() / signal.len() as f64).sqrt()
}

fn ratio(semitones: f64) -> f64 {
    2.0_f64.powf(semitones / 12.0)
}

fn power(signal: &[f64], rate: u32, frequency: f64) -> f64 {
    let omega = TAU * frequency / f64::from(rate);
    let window_step = TAU / signal.len() as f64;
    let (re, im) = signal
        .iter()
        .enumerate()
        .fold((0.0, 0.0), |(re, im), (i, x)| {
            let (sin, cos) = (omega * i as f64).sin_cos();
            let weight = 0.5 - 0.5 * (window_step * i as f64).cos();
            (re + x * weight * cos, im + x * weight * sin)
        });
    re * re + im * im
}

fn assert_pitch(signal: &[f64], rate: u32, expected: f64) {
    let lag = (f64::from(rate) / expected).round() as usize;
    let correlation = |lag| {
        let (cross, a_energy, b_energy) = signal
            .iter()
            .zip(&signal[lag..])
            .fold((0.0, 0.0, 0.0), |(cross, aa, bb), (a, b)| {
                (cross + a * b, aa + a * a, bb + b * b)
            });
        cross / (a_energy * b_energy).sqrt()
    };
    assert!(
        correlation(lag) > 0.55,
        "{rate} Hz, expected {expected} Hz: {}",
        correlation(lag)
    );
    if (expected - F0).abs() > 10.0 && (expected - 2.0 * F0).abs() > 10.0 {
        let dry_lag = (f64::from(rate) / F0).round() as usize;
        assert!(
            correlation(lag) > correlation(dry_lag) + 0.1,
            "{rate} Hz, expected {expected} Hz"
        );
    }
}

#[test]
fn neutral_is_bit_exact_on_entry_and_after_wet_audio() {
    for rate in RATES {
        let input = [-0.0, 0.0, 0.123, -0.438].repeat(512);
        let mut shifter = settings(-0.0, true, -0.0)
            .build_with_sample_rate(rate)
            .unwrap();
        let mut output = vec![0.0; input.len()];
        shifter.process_block(&input, &mut output);
        assert_same_bits(&input, &output);
        shifter.set_semitones(7.0).unwrap();
        shifter.process_block(&vowel(rate, input.len(), F0, false), &mut output);
        shifter.set_semitones(0.0).unwrap();
        shifter.process_block(&vec![0.0; input.len()], &mut output);
        shifter.process_block(&input, &mut output);
        assert_same_bits(&input, &output);
    }
}

#[test]
fn voiced_glides_remain_continuous_and_bounded() {
    for rate in RATES {
        let input = vowel(rate, rate as usize / 2, F0, true);
        for shift in [-6.0, 3.0, 7.0, 12.0] {
            let output = render(rate, settings(shift, true, 0.0), &input);
            assert_bounded(&output);
            let steady = &output[rate as usize / 8..];
            for frame in steady.as_chunks::<480>().0 {
                assert!(rms(frame) > 0.002, "{rate} Hz, {shift} st: voiced dropout");
            }
            let max_step = steady
                .windows(2)
                .map(|pair| (pair[1] - pair[0]).abs())
                .fold(0.0, f64::max);
            assert!(
                max_step < 0.25,
                "{rate} Hz, {shift} st: sample step {max_step}"
            );
        }
    }
}

#[test]
fn voiced_pitch_and_formant_controls_are_independent() {
    for rate in RATES {
        let input = vowel(rate, rate as usize / 2, F0, false);
        let start = rate as usize / 8;
        for shift in [-6.0, -3.0, 3.0, 7.0, 12.0] {
            let output = render(rate, settings(shift, true, 0.0), &input);
            let steady = &output[start..];
            let f0 = F0 * ratio(shift);
            assert_pitch(steady, rate, f0);
            // Different fundamental frequencies put harmonics in each resonance
            // and its adjacent valleys, even at an octave up.
            let mut spectrum = Vec::new();
            for dry_f0 in [103.0, 110.0, 116.0, F0, 126.0, 132.0, 137.0] {
                let probe = vowel(rate, input.len(), dry_f0, false);
                let rendered = render(rate, settings(shift, true, 0.0), &probe);
                let steady = &rendered[start..];
                let f0 = dry_f0 * ratio(shift);
                let harmonics: Vec<_> = (1..=(2700.0 / f0) as usize)
                    .map(|h| {
                        let frequency = h as f64 * f0;
                        (frequency, power(steady, rate, frequency))
                    })
                    .collect();
                let strongest = harmonics.iter().map(|&(_, p)| p).fold(0.0, f64::max);
                spectrum.extend(harmonics.into_iter().map(|(f, p)| (f, p / strongest)));
            }
            let peak = |center: f64, radius: f64| {
                spectrum
                    .iter()
                    .filter(|&&(f, _)| (f - center).abs() < radius)
                    .map(|&(_, p)| p)
                    .fold(0.0, f64::max)
            };
            for (formant, valley, radius) in [
                (730.0, 910.0, 80.0),
                (1090.0, 910.0, 80.0),
                (2440.0, 1765.0, 100.0),
            ] {
                let mut valley_powers: Vec<_> = spectrum
                    .iter()
                    .filter(|&&(f, _)| (f - valley).abs() < 60.0)
                    .map(|&(_, p)| p)
                    .collect();
                valley_powers.sort_unstable_by(f64::total_cmp);
                let contrast = peak(formant, radius) / valley_powers[valley_powers.len() / 2];
                assert!(
                    contrast > 1.5,
                    "{rate} Hz, {shift} st, {formant} Hz: contrast {contrast}"
                );
            }
        }
        let shifted = [-4.0, 4.0].map(|shift| render(rate, settings(0.0, true, shift), &input));
        let [down, up] = shifted.each_ref().map(|output| &output[start..]);
        for steady in [down, up] {
            assert_pitch(steady, rate, F0);
        }
        let band_power = |signal, low, high| {
            (low..=high)
                .map(|h| power(signal, rate, f64::from(h) * F0))
                .sum::<f64>()
        };
        assert!(
            band_power(up, 22, 27) / band_power(up, 14, 18)
                > band_power(down, 22, 27) / band_power(down, 14, 18)
        );

        let following = render(rate, settings(4.0, false, 0.0), &input);
        let explicit = render(rate, settings(4.0, true, 4.0), &input);
        assert_same_bits(&following, &explicit);
        assert_pitch(&following[start..], rate, F0 * ratio(4.0));
    }
}

#[test]
fn voicing_boundaries_and_retargeting_flush_cleanly() {
    for rate in RATES {
        let n = rate as usize / 8;
        let voiced = vowel(rate, n, F0, false);
        let mut seed = 17_u32;
        let noise: Vec<_> = (0..n)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                0.1 * (f64::from(seed) / f64::from(u32::MAX) - 0.5)
            })
            .collect();
        let mut shifter = settings(3.0, true, 0.0)
            .build_with_sample_rate(rate)
            .unwrap();
        let mut output = vec![0.0; n];
        shifter.process_block(&vec![0.0; n], &mut output);
        assert!(output.iter().all(|&x| x == 0.0));
        let mut noisy = noise.clone();
        noisy[351..354].copy_from_slice(&[f64::NAN, f64::INFINITY, f64::NEG_INFINITY]);
        let mut clean = noise;
        clean[351..354].fill(0.0);
        let mut reference = settings(3.0, true, 0.0)
            .build_with_sample_rate(rate)
            .unwrap();
        let mut comparison = vec![0.0; n];
        reference.process_block(&vec![0.0; n], &mut comparison);
        for (shift, input, expected) in [
            (-6.0, &voiced, &voiced),
            (7.0, &noisy, &clean),
            (12.0, &voiced, &voiced),
        ] {
            shifter.set_semitones(shift).unwrap();
            reference.set_semitones(shift).unwrap();
            shifter.process_block(input, &mut output);
            reference.process_block(expected, &mut comparison);
            assert_same_bits(&comparison, &output);
            assert_bounded(&output);
            assert!(rms(&output[DELAY..]) > 0.002);
        }
        shifter.process_block(&vec![0.0; n], &mut output);
        assert!(output[n - DELAY..].iter().all(|x| x.abs() < 1e-5));
    }
}

#[test]
fn audio_processor_has_fixed_wet_latency_and_exact_block_invariance() {
    for rate in RATES {
        let options = Options::parse(
            ["--pitch-algorithm", "aw-sb-lppsola", "--pitch", "3"].map(String::from),
        )
        .unwrap();
        assert_eq!(options.pitch.latency(), DELAY);
        assert_eq!(settings(0.0, true, 4.0).latency(), DELAY);
        let mut input = vec![0.0; 1024];
        input[0] = 0.15;
        input.extend(vowel(rate, rate as usize / 4, F0, true));
        input.extend([0.0; 1024]);
        let render_blocks = |sizes: &[usize]| {
            let mut dsp =
                AudioProcessor::<f64>::new(rate, 512, DspSettings::from(&options)).unwrap();
            let mut output = vec![0.0; input.len()];
            let mut start = 0;
            for size in sizes.iter().cycle() {
                let end = (start + size).min(input.len());
                dsp.process_block(&input[start..end], &mut output[start..end])
                    .unwrap();
                start = end;
                if end == input.len() {
                    break;
                }
            }
            output
        };
        let regular = render_blocks(&[512]);
        assert_same_bits(&regular, &render_blocks(&[1, 37, 511, 128, 263]));
        assert_same_bits(&render(rate, options.pitch, &input), &regular);
        let (peak, _) = regular[..1024]
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
            .unwrap();
        assert_eq!(peak, DELAY);
        assert!(regular[peak].abs() > 0.05);
    }
}

#[test]
fn invalid_rate_and_controls_fail_fast() {
    assert!(settings(3.0, true, 0.0)
        .build_with_sample_rate(96_000)
        .is_err());
    for invalid in [f64::NAN, f64::INFINITY, -12.01, 12.01] {
        assert!(settings(invalid, true, 0.0).build().is_err());
        assert!(settings(3.0, true, invalid).build().is_err());
        assert!(settings(3.0, true, 0.0)
            .build()
            .unwrap()
            .set_semitones(invalid)
            .is_err());
    }
    assert!(settings(3.0, false, 4.0).build().is_err());
}
