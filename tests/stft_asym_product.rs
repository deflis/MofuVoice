use mofu_voice::{
    audio::{AudioProcessor, DspSettings},
    cli::Options,
    mute::Mute,
    pitch::{PitchAlgorithm, PitchSettings, StftMode},
};

const RATE: u32 = 48_000;
const DELAY: usize = 512;

fn signal(sample: usize) -> f64 {
    let tone = |hz: f64| (std::f64::consts::TAU * hz * sample as f64 / f64::from(RATE)).sin();
    0.2 * tone(400.0) + 0.13 * tone(600.0) + 0.08 * tone(4200.0)
}

fn render(options: &Options, input: &[f64], block: usize) -> Vec<f64> {
    let mut processor =
        AudioProcessor::new(
            options.sample_rate,
            block,
            DspSettings::from(options),
            Mute::shared(),
        )
        .unwrap();
    let mut output = vec![0.0; input.len()];
    for (input, output) in input.chunks(block).zip(output.chunks_mut(block)) {
        processor.process_block(input, output).unwrap();
    }
    output
}

#[test]
fn cli_routes_start_at_48_khz_and_ignore_callback_partitioning() {
    let input: Vec<_> = (0..4096).map(signal).collect();
    let mut previous = Vec::new();
    for mode in StftMode::ALL {
        let options = Options::parse(
            [
                "--sample-rate",
                "48000",
                "--pitch-algorithm",
                "stft-asym",
                "--stft-mode",
                mode.name(),
                "--pitch",
                "5",
                "--formant-shift",
                "2",
            ]
            .map(String::from),
        )
        .unwrap();
        let output = render(&options, &input, 512);
        assert_eq!(output, render(&options, &input, 97), "{mode:?}");
        assert!(output[..DELAY].iter().all(|&sample| sample == 0.0));
        assert!(output[DELAY..].iter().any(|sample| sample.abs() > 0.01));
        assert!(
            !previous.contains(&output),
            "{mode:?} duplicated another mode"
        );
        previous.push(output);
    }
}

#[test]
fn stft_asym_neutral_delay_preserves_bits_in_every_route() {
    let mut input: Vec<_> = (0..2051).map(signal).collect();
    input[17] = -0.0;
    input[128] = f64::from_bits(0x7ff8_0000_0000_1234);
    for mode in StftMode::ALL {
        let mut options = Options {
            pitch: PitchSettings {
                algorithm: PitchAlgorithm::StftAsym,
                stft_mode: mode,
                ..PitchSettings::default()
            },
            ..Options::default()
        };
        assert_eq!(options.pitch.active_latency(true), DELAY);
        for (preserve, shift, strength) in [(true, 0.0, 1.0), (false, 3.0, 1.0), (true, 3.0, 0.0)] {
            options.pitch.preserve_formants = preserve;
            options.pitch.formant_shift = shift;
            options.pitch.stft_formant_strength = strength;
            let output = render(&options, &input, 131);
            let expected = std::iter::repeat_n(0.0, DELAY).chain(input.iter().copied());
            for (&actual, expected) in output.iter().zip(expected) {
                assert_eq!(actual.to_bits(), expected.to_bits(), "{mode:?}");
            }
        }
    }
}

#[test]
fn stft_asym_pitch_and_formant_updates_preserve_the_timeline() {
    let settings = PitchSettings {
        algorithm: PitchAlgorithm::StftAsym,
        stft_mode: StftMode::HybridBA,
        ..PitchSettings::default()
    };
    let input: Vec<_> = (0..14000).map(signal).collect();
    let run = |block| {
        let mut shifter = settings.build_with_sample_rate(RATE).unwrap();
        let mut output = vec![0.0; input.len()];
        for (start, end, pitch, formant) in [
            (0, 913, 0.0, 0.0),
            (913, 3911, 5.0, 3.0),
            (3911, input.len(), 0.0, 0.0),
        ] {
            shifter.set_semitones(pitch).unwrap();
            shifter.set_stft_formants(formant, true, 0.8).unwrap();
            for (input, output) in input[start..end]
                .chunks(block)
                .zip(output[start..end].chunks_mut(block))
            {
                shifter.process_block(input, output);
            }
        }
        output
    };
    let output = run(512);
    assert_eq!(output, run(73));
    assert_eq!(output[DELAY..913], input[..913 - DELAY]);
    assert_ne!(output[3000..3900], input[3000 - DELAY..3900 - DELAY]);
    assert_eq!(output[13000..], input[13000 - DELAY..input.len() - DELAY]);
}
