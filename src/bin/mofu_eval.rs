//! Offline evaluation CLI for rendering WAV files and measuring DSP timing and impulse latency.
use mofu_voice::{
    audio::{AudioProcessor, DspSettings},
    cli::Options,
    mute::Mute,
    RATE,
};
use std::{
    error::Error,
    fs,
    hint::black_box,
    io::{self, Read, Write},
    path::Path,
    time::Instant,
};

const WARMUP_SAMPLES: usize = 8192;
const REPEATS: usize = 3;
const IMPULSE_OFFSETS: [usize; 8] = [0, 32, 64, 96, 128, 256, 384, 480];
const LIVE_ONLY_FLAGS: &[&str] = &[
    "--help",
    "--list-devices",
    "--inspect",
    "--backend",
    "--device",
    "--output-device",
    "--preview-device",
    "--input-channel",
    "--output-channels",
    "--sample-rate",
    "--frames",
    "--seconds",
];

// Runs before Options::parse so its errors never advertise live-only flags.
fn reject_live_only_flags(args: &[String]) -> Result<(), Box<dyn Error>> {
    match args
        .iter()
        .find(|token| LIVE_ONLY_FLAGS.contains(&token.as_str()))
    {
        Some(flag) => Err(format!(
            "Flag {flag} is not supported by mofu-eval: it selects live audio I/O or a CLI mode, while offline evaluation always processes {RATE} Hz WAV or stdin PCM"
        )
        .into()),
        None => Ok(()),
    }
}

fn parse_dsp_options(option_args: &[String]) -> Result<Options, Box<dyn Error>> {
    Options::parse(option_args.iter().cloned())
        .map_err(|error| format!("Invalid DSP options {option_args:?}: {error}").into())
}

fn require_finite(samples: &[f64], context: impl FnOnce() -> String) -> Result<(), Box<dyn Error>> {
    match samples.iter().position(|sample| !sample.is_finite()) {
        Some(index) => Err(format!(
            "{} produced non-finite output {} at sample {index}",
            context(),
            samples[index]
        )
        .into()),
        None => Ok(()),
    }
}

fn describe(options: &Options) -> String {
    format!(
        "{} (pitch {} st, formant {} st)",
        options.pitch.algorithm.name(),
        options.pitch.semitones,
        options.pitch.formant_shift
    )
}

fn read_wav(path: &Path) -> Result<Vec<f64>, Box<dyn Error>> {
    let bytes = fs::read(path)
        .map_err(|error| format!("Cannot read input WAV {}: {error}", path.display()))?;
    parse_wav(&bytes)
        .map_err(|error| format!("Invalid input WAV {}: {error}", path.display()).into())
}

fn parse_wav(bytes: &[u8]) -> Result<Vec<f64>, Box<dyn Error>> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("Expected a RIFF WAV file".into());
    }
    let end = 8_usize
        .checked_add(u32::from_le_bytes(bytes[4..8].try_into()?) as usize)
        .ok_or("RIFF size overflow")?;
    if end != bytes.len() {
        return Err("RIFF size does not match file length".into());
    }
    let mut position = 12;
    let mut format = false;
    let mut samples = None;
    while position + 8 <= end {
        let size = u32::from_le_bytes(bytes[position + 4..position + 8].try_into()?) as usize;
        let start = position + 8;
        let stop = start.checked_add(size).ok_or("WAV chunk size overflow")?;
        let chunk = bytes.get(start..stop).ok_or("Truncated WAV chunk")?;
        match &bytes[position..position + 4] {
            b"fmt " => {
                if format || size < 16 {
                    return Err("Invalid or repeated fmt chunk".into());
                }
                let encoding = u16::from_le_bytes(chunk[0..2].try_into()?);
                let channels = u16::from_le_bytes(chunk[2..4].try_into()?);
                let rate = u32::from_le_bytes(chunk[4..8].try_into()?);
                let byte_rate = u32::from_le_bytes(chunk[8..12].try_into()?);
                let alignment = u16::from_le_bytes(chunk[12..14].try_into()?);
                let bits = u16::from_le_bytes(chunk[14..16].try_into()?);
                if (encoding, channels, rate, byte_rate, alignment, bits)
                    != (1, 1, RATE, RATE * 2, 2, 16)
                {
                    return Err(
                        "Use mono 48000 Hz PCM16 WAV; no implicit conversion is performed".into(),
                    );
                }
                format = true;
            }
            b"data" => {
                if samples.is_some() || !size.is_multiple_of(2) {
                    return Err("Invalid or repeated data chunk".into());
                }
                samples = Some(
                    chunk
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]) as f64 / 32768.0)
                        .collect(),
                );
            }
            _ => {}
        }
        position = stop + size % 2;
    }
    if position != end || !format {
        return Err("Malformed WAV or missing format chunk".into());
    }
    samples.ok_or_else(|| "Missing WAV data chunk".into())
}

fn write_wav(path: &Path, samples: &[f64]) -> Result<(), Box<dyn Error>> {
    let size = u32::try_from(samples.len().checked_mul(2).ok_or("WAV too large")?)?;
    let riff_size = size.checked_add(36).ok_or("WAV too large")?;
    let mut bytes = Vec::with_capacity(44 + size as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&riff_size.to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&RATE.to_le_bytes());
    bytes.extend_from_slice(&(RATE * 2).to_le_bytes());
    bytes.extend_from_slice(&2_u16.to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&size.to_le_bytes());
    for &sample in samples {
        bytes.extend_from_slice(&((sample * 32768.0).round() as i16).to_le_bytes());
    }
    // Avoid overwriting listening material from an earlier comparison.
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .and_then(|mut file| file.write_all(&bytes))
        .map_err(|error| format!("Cannot write {}: {error}", path.display()))?;
    Ok(())
}

fn run_render(args: &[String], stdout: &mut impl Write) -> Result<(), Box<dyn Error>> {
    reject_live_only_flags(args)?;
    if args.len() < 5 {
        return Err(
            "Usage: mofu-eval render INPUT.wav OUTPUT_DIRECTORY PITCH_SEMITONES FORMANT_SEMITONES phase-locked|pvsola|pvsola-sync|td-psola|td-psola-resampled|fd-psola|aw-sb-lppsola|stft-asym [DSP options...]"
                .into(),
        );
    }
    let mut option_args = vec![
        "--pitch-algorithm".to_string(),
        args[4].clone(),
        "--pitch".to_string(),
        args[2].clone(),
        "--formant-shift".to_string(),
        args[3].clone(),
    ];
    option_args.extend(args.iter().skip(5).cloned());
    let options = parse_dsp_options(&option_args)?;
    let mut input = read_wav(Path::new(&args[0]))?;
    let count = input.len();
    if count == 0 {
        return Err("Input WAV is empty".into());
    }
    let latency = options.pitch.active_latency(options.voice_enabled);
    let mut dsp =
        AudioProcessor::<f64>::new(RATE, 512, DspSettings::from(&options), Mute::shared())?;
    let directory = Path::new(&args[1]);
    for name in ["input.wav", "processed.wav"] {
        if directory.join(name).exists() {
            return Err(
                format!("Output already exists: {}", directory.join(name).display()).into(),
            );
        }
    }
    input.resize(count + latency * 2, 0.0);
    let mut output = vec![0.0; input.len()];
    for (a, b) in input.chunks(512).zip(output.chunks_mut(512)) {
        dsp.process_block(a, b)?;
    }
    require_finite(&output, || describe(&options))?;
    let delay = latency;
    let output = &output[delay..delay + count];
    let clipped = output.iter().filter(|&&x| x.abs() >= 1.0).count();
    fs::create_dir_all(directory).map_err(|error| {
        format!(
            "Cannot create output directory {}: {error}",
            directory.display()
        )
    })?;
    write_wav(&directory.join("input.wav"), &input[..count])?;
    write_wav(&directory.join("processed.wav"), output)?;
    writeln!(
        stdout,
        "Wrote input.wav and processed.wav. Output trimmed by {delay} samples. Full-scale samples: {clipped}/{count}. Levels are not loudness-matched. Compare vowels, consonants, and voice transitions."
    )?;
    Ok(())
}

fn processor(options: &Options, block: usize) -> Result<AudioProcessor<f64>, Box<dyn Error>> {
    AudioProcessor::new(RATE, block, DspSettings::from(options), Mute::shared())
}

fn impulse(
    options: &Options,
    block: usize,
    offset: usize,
    latency: usize,
    stdout: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let position = WARMUP_SAMPLES + offset;
    let mut input = vec![0.0; position + latency + WARMUP_SAMPLES];
    input[position] = 0.5;
    let mut output = vec![0.0; input.len()];
    let mut dsp = processor(options, block)?;
    for (source, dest) in input.chunks(block).zip(output.chunks_mut(block)) {
        dsp.process_block(source, dest)?;
    }
    require_finite(&output, || {
        format!(
            "{} impulse at offset {offset} with block {block}",
            describe(options)
        )
    })?;
    let (peak_position, peak) = output
        .iter()
        .map(|x| x.abs())
        .enumerate()
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .unwrap();
    if peak < 1e-9 {
        writeln!(stdout, "impulse,{offset},NA,NA,{peak}")?;
        return Ok(());
    }
    let onset = output.iter().position(|x| x.abs() >= peak * 0.001).unwrap();
    let difference = |index| index as isize - position as isize;
    writeln!(
        stdout,
        "impulse,{offset},{},{},{peak}",
        difference(onset),
        difference(peak_position)
    )?;
    Ok(())
}

fn benchmark(
    options: &Options,
    block: usize,
    input: &[f64],
    input_index: usize,
    stdout: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let mut output = vec![0.0; block];
    let mut elapsed = Vec::with_capacity(REPEATS * (input.len() / block));
    for _ in 0..REPEATS {
        let mut dsp = processor(options, block)?;
        for (block_index, samples) in input.chunks_exact(block).enumerate() {
            let start = Instant::now();
            let result = dsp.process_block(black_box(samples), black_box(&mut output));
            let duration = start.elapsed();
            black_box(result?);
            require_finite(&output, || {
                format!(
                    "{} on probe clip {input_index}, block {block_index} of size {block}",
                    describe(options)
                )
            })?;
            if block_index * block >= WARMUP_SAMPLES {
                elapsed.push(duration.as_nanos());
            }
        }
    }
    for duration in elapsed {
        writeln!(stdout, "block,{input_index},{duration}")?;
    }
    Ok(())
}

const PROBE_PROTOCOL: &str =
    "probe stdin is a u32 LE clip count, then per clip a u32 LE sample count and that many PCM16 LE samples";

fn read_u32(stdin: &mut impl Read, field: &str) -> Result<u32, Box<dyn Error>> {
    let mut bytes = [0; 4];
    stdin
        .read_exact(&mut bytes)
        .map_err(|error| format!("stdin ended before {field} ({error}); {PROBE_PROTOCOL}"))?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_probe_inputs(stdin: &mut impl Read) -> Result<Vec<Vec<u8>>, Box<dyn Error>> {
    let total = read_u32(stdin, "the clip count")? as usize;
    let mut inputs = Vec::new();
    for clip in 1..=total {
        let samples = read_u32(stdin, &format!("the sample count of clip {clip}/{total}"))?;
        let byte_len = (samples as usize)
            .checked_mul(2)
            .ok_or("PCM byte length overflow")?;
        let mut pcm = Vec::new();
        stdin
            .by_ref()
            .take(byte_len as u64)
            .read_to_end(&mut pcm)
            .map_err(|error| format!("Cannot read PCM of clip {clip}/{total}: {error}"))?;
        if pcm.len() != byte_len {
            return Err(format!(
                "Truncated PCM payload for clip {clip}/{total}: expected {samples} samples ({byte_len} bytes), got {} bytes; {PROBE_PROTOCOL}",
                pcm.len()
            )
            .into());
        }
        inputs.push(pcm);
    }
    let mut trailing = [0; 1];
    if stdin.read(&mut trailing)? != 0 {
        return Err(format!(
            "Unexpected trailing data on stdin after {total} clips; {PROBE_PROTOCOL}"
        )
        .into());
    }
    Ok(inputs)
}

fn run_probe(
    args: &[String],
    stdin: &mut impl Read,
    stdout: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    reject_live_only_flags(args)?;
    let Some((block_arg, option_args)) = args.split_first() else {
        return Err("Usage: mofu-eval probe 128|512 [DSP options...] < probe payload".into());
    };
    let block = match block_arg.parse::<usize>() {
        Ok(block @ (128 | 512)) => block,
        _ => return Err(format!("Invalid block size {block_arg:?}; expected 128 or 512").into()),
    };
    let options = parse_dsp_options(option_args)?;
    let inputs = read_probe_inputs(stdin)?;
    let latency = options.pitch.active_latency(options.voice_enabled);
    writeln!(stdout, "declared,{latency}")?;
    for offset in IMPULSE_OFFSETS {
        impulse(&options, block, offset, latency, stdout)?;
    }
    for (index, pcm) in inputs.iter().enumerate() {
        let samples: Vec<_> = pcm
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&bytes| f64::from(i16::from_le_bytes(bytes)) / 32768.0)
            .collect();
        benchmark(&options, block, &samples, index, stdout)?;
    }
    Ok(())
}

fn run(
    args: &[String],
    stdin: &mut impl Read,
    stdout: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let Some((subcommand, rest)) = args.split_first() else {
        return Err("Usage: mofu-eval <render|probe> ...".into());
    };
    match subcommand.as_str() {
        "render" => run_render(rest, stdout),
        "probe" => run_probe(rest, stdin, stdout),
        other => Err(format!("Unknown subcommand {other:?}; expected render or probe").into()),
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    run(&args, &mut io::stdin().lock(), &mut io::stdout().lock())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_TEMP_ID: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "mofu_eval_test_{}_{}_{}",
            std::process::id(),
            id,
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn to_strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_string()).collect()
    }

    fn run_cli(args: &[&str], stdin: &[u8]) -> Result<String, Box<dyn Error>> {
        let mut cursor = io::Cursor::new(stdin);
        let mut out = Vec::new();
        run(&to_strings(args), &mut cursor, &mut out)?;
        Ok(String::from_utf8(out)?)
    }

    fn wav_bytes(channels: u16, rate: u32, bits: u16, data: &[u8]) -> Vec<u8> {
        let alignment = channels * (bits / 8);
        let byte_rate = rate * u32::from(alignment);
        let pad = data.len() % 2;
        let riff_size = (36 + data.len() + pad) as u32;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&riff_size.to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&byte_rate.to_le_bytes());
        bytes.extend_from_slice(&alignment.to_le_bytes());
        bytes.extend_from_slice(&bits.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(data);
        if pad == 1 {
            bytes.push(0);
        }
        bytes
    }

    #[test]
    fn missing_and_unknown_subcommands_fail_fast() {
        assert!(run_cli(&[], &[]).is_err());
        assert!(run_cli(&["unknown"], &[]).is_err());
        assert!(run_cli(&["--help"], &[]).is_err());
    }

    fn cli_error(args: &[&str], stdin: &[u8]) -> String {
        run_cli(args, stdin)
            .expect_err(&format!("expected {args:?} to fail"))
            .to_string()
    }

    // Values Options::parse would reject with its own live-CLI message are included.
    const LIVE_ARGS: &[&[&str]] = &[
        &["--help"],
        &["--list-devices"],
        &["--inspect"],
        &["--sample-rate", "48000"],
        &["--sample-rate", "44100"],
        &["--frames", "512"],
        &["--frames", "0"],
        &["--seconds", "1"],
        &["--seconds", "0"],
        &["--backend", "auto"],
        &["--backend", "unknown"],
        &["--device", "Mic"],
        &["--output-device", "Speakers"],
        &["--preview-device", "Headphones"],
        &["--input-channel", "1"],
        &["--input-channel", "0"],
        &["--output-channels", "1"],
    ];

    #[test]
    fn render_rejects_bad_args_and_live_only_flags() {
        assert!(cli_error(&["render"], &[]).contains("Usage: mofu-eval render"));
        assert!(cli_error(&["render", "in.wav", "out", "4", "0"], &[])
            .contains("Usage: mofu-eval render"));
        assert!(
            cli_error(&["render", "in.wav", "out", "4", "0", "unknown-algo"], &[])
                .contains("Invalid DSP options")
        );
        assert!(cli_error(
            &["render", "missing.wav", "out", "0", "0", "phase-locked"],
            &[]
        )
        .contains("Cannot read input WAV missing.wav"));

        for live_args in LIVE_ARGS {
            for prefix in [
                &["render", "in.wav", "out", "0", "0", "phase-locked"][..],
                &[
                    "render",
                    "in.wav",
                    "out",
                    "4",
                    "3",
                    "phase-locked",
                    "--formant",
                    "preserve",
                ],
            ] {
                let mut argv = prefix.to_vec();
                argv.extend_from_slice(live_args);
                let error = cli_error(&argv, &[]);
                assert!(
                    error.contains(&format!(
                        "Flag {} is not supported by mofu-eval",
                        live_args[0]
                    )),
                    "render {live_args:?}: {error}"
                );
            }
        }
    }

    #[test]
    fn non_finite_output_names_the_algorithm_and_sample() {
        let options = parse_dsp_options(&to_strings(&[
            "--pitch-algorithm",
            "td-psola",
            "--pitch",
            "4",
        ]))
        .unwrap();
        assert!(require_finite(&[0.0, 0.5, -1.0], || describe(&options)).is_ok());
        let error = require_finite(&[0.0, f64::NAN, 0.0], || describe(&options))
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "td-psola (pitch 4 st, formant 0 st) produced non-finite output NaN at sample 1"
        );
        assert!(require_finite(&[f64::INFINITY], || describe(&options)).is_err());
    }

    #[test]
    fn render_validates_wav_format_and_outputs() {
        let dir = temp_dir("render_wav");
        let out_dir = dir.join("out");

        // Invalid WAV files.
        for (name, bytes) in [
            ("not_riff.wav", b"NOPE0000WAVE".to_vec()),
            ("stereo.wav", wav_bytes(2, RATE, 16, &[0; 16])),
            ("wrong_rate.wav", wav_bytes(1, 44100, 16, &[0; 16])),
            ("wrong_bits.wav", wav_bytes(1, RATE, 24, &[0; 24])),
            ("odd_data.wav", wav_bytes(1, RATE, 16, &[0; 3])),
            ("empty_data.wav", wav_bytes(1, RATE, 16, &[])),
        ] {
            let input = dir.join(name);
            fs::write(&input, bytes).unwrap();
            let result = run_cli(
                &[
                    "render",
                    input.to_str().unwrap(),
                    out_dir.to_str().unwrap(),
                    "0",
                    "0",
                    "phase-locked",
                ],
                &[],
            );
            assert!(result.is_err(), "expected {name} to fail");
        }

        // Valid mono 48 kHz PCM16 WAV renders cleanly and refuses overwrite.
        let valid_input = dir.join("valid.wav");
        let samples = vec![0.0_f64; 256];
        write_wav(&valid_input, &samples).unwrap();
        let output = run_cli(
            &[
                "render",
                valid_input.to_str().unwrap(),
                out_dir.to_str().unwrap(),
                "0",
                "0",
                "phase-locked",
            ],
            &[],
        )
        .unwrap();
        assert!(output.contains("trimmed by 0 samples. Full-scale samples: 0/256."));
        assert!(out_dir.join("input.wav").is_file());
        assert!(out_dir.join("processed.wav").is_file());

        let second = run_cli(
            &[
                "render",
                valid_input.to_str().unwrap(),
                out_dir.to_str().unwrap(),
                "0",
                "0",
                "phase-locked",
            ],
            &[],
        );
        assert!(second.is_err(), "existing output must not be overwritten");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_validates_block_live_flags_and_stdin() {
        let zero_inputs = 0_u32.to_le_bytes();

        // Missing / bad block sizes.
        assert!(cli_error(&["probe"], &zero_inputs).contains("Usage: mofu-eval probe"));
        for block in ["abc", "256", "-1"] {
            assert!(
                cli_error(&["probe", block], &zero_inputs).contains(&format!(
                    "Invalid block size \"{block}\"; expected 128 or 512"
                ))
            );
        }

        // Live-only flags must fail fast even with values Options::parse rejects,
        // including the argv shape score.py / offline scripts send.
        for live_args in LIVE_ARGS {
            for prefix in [
                &["probe", "128"][..],
                &[
                    "probe",
                    "512",
                    "--pitch-algorithm",
                    "phase-locked",
                    "--pitch",
                    "4",
                    "--formant-shift",
                    "0",
                    "--formant",
                    "preserve",
                ],
            ] {
                let mut argv = prefix.to_vec();
                argv.extend_from_slice(live_args);
                let error = cli_error(&argv, &zero_inputs);
                assert!(
                    error.contains(&format!(
                        "Flag {} is not supported by mofu-eval",
                        live_args[0]
                    )),
                    "probe {live_args:?}: {error}"
                );
            }
        }
        assert!(cli_error(&["probe", "--frames", "512"], &zero_inputs)
            .contains("Flag --frames is not supported by mofu-eval"));

        // Empty, truncated, and trailing stdin payloads must fail fast.
        assert!(cli_error(&["probe", "128"], &[]).contains("stdin ended before the clip count"));
        let mut truncated_count = Vec::new();
        truncated_count.extend_from_slice(&1_u32.to_le_bytes());
        assert!(cli_error(&["probe", "128"], &truncated_count)
            .contains("stdin ended before the sample count of clip 1/1"));

        let mut truncated_pcm = Vec::new();
        truncated_pcm.extend_from_slice(&1_u32.to_le_bytes());
        truncated_pcm.extend_from_slice(&4_u32.to_le_bytes());
        truncated_pcm.extend_from_slice(&[0; 6]);
        assert!(cli_error(&["probe", "128"], &truncated_pcm).contains(
            "Truncated PCM payload for clip 1/1: expected 4 samples (8 bytes), got 6 bytes"
        ));

        let mut trailing = Vec::new();
        trailing.extend_from_slice(&0_u32.to_le_bytes());
        trailing.push(0x42);
        assert!(cli_error(&["probe", "128"], &trailing)
            .contains("Unexpected trailing data on stdin after 0 clips"));

        // Valid probe with 0 clips produces declared + 8 impulses.
        let out = run_cli(
            &["probe", "128", "--pitch-algorithm", "phase-locked"],
            &zero_inputs,
        )
        .unwrap();
        let lines: Vec<_> = out.lines().collect();
        assert_eq!(lines[0], "declared,0");
        assert_eq!(lines.len(), 1 + IMPULSE_OFFSETS.len());
        assert!(lines[1..].iter().all(|line| line.starts_with("impulse,")));

        // Valid probe with 1 clip long enough to emit block timings.
        let sample_count = WARMUP_SAMPLES + 512;
        let mut payload = Vec::new();
        payload.extend_from_slice(&1_u32.to_le_bytes());
        payload.extend_from_slice(&(sample_count as u32).to_le_bytes());
        payload.resize(payload.len() + sample_count * 2, 0);
        let timed = run_cli(
            &["probe", "512", "--pitch-algorithm", "phase-locked"],
            &payload,
        )
        .unwrap();
        assert!(timed.lines().any(|line| line.starts_with("block,0,")));
    }
}
