//! Timing and untrimmed impulse measurements through the offline processing path.
use mofu_voice::{
    audio::{AudioProcessor, DspSettings},
    cli::Options,
    mute::Mute,
    RATE,
};
use std::{
    error::Error,
    hint::black_box,
    io::{self, Read},
    time::Instant,
};

const WARMUP_SAMPLES: usize = 8192;
const REPEATS: usize = 3;

fn processor(options: &Options, block: usize) -> Result<AudioProcessor<f64>, Box<dyn Error>> {
    Ok(AudioProcessor::new(
        RATE,
        block,
        DspSettings::from(options),
        Mute::shared(),
    )?)
}

fn impulse(
    options: &Options,
    block: usize,
    offset: usize,
    latency: usize,
) -> Result<(), Box<dyn Error>> {
    let position = WARMUP_SAMPLES + offset;
    let mut input = vec![0.0; position + latency + WARMUP_SAMPLES];
    input[position] = 0.5;
    let mut output = vec![0.0; input.len()];
    let mut dsp = processor(options, block)?;
    for (source, dest) in input.chunks(block).zip(output.chunks_mut(block)) {
        dsp.process_block(source, dest)?;
    }
    let (peak_position, peak) = output
        .iter()
        .map(|x| x.abs())
        .enumerate()
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .unwrap();
    if peak < 1e-9 {
        println!("impulse,{offset},NA,NA,{peak}");
        return Ok(());
    }
    let onset = output.iter().position(|x| x.abs() >= peak * 0.001).unwrap();
    let difference = |index| index as isize - position as isize;
    println!(
        "impulse,{offset},{},{},{peak}",
        difference(onset),
        difference(peak_position)
    );
    Ok(())
}

fn benchmark(
    options: &Options,
    block: usize,
    input: &[f64],
    index: usize,
) -> Result<(), Box<dyn Error>> {
    let mut output = vec![0.0; block];
    let mut elapsed = Vec::with_capacity(REPEATS * (input.len() / block));
    for _ in 0..REPEATS {
        let mut dsp = processor(options, block)?;
        for (index, samples) in input.chunks_exact(block).enumerate() {
            let start = Instant::now();
            let result = dsp.process_block(black_box(samples), black_box(&mut output));
            let duration = start.elapsed();
            black_box(result?);
            if index * block >= WARMUP_SAMPLES {
                elapsed.push(duration.as_nanos());
            }
        }
    }
    for duration in elapsed {
        println!("block,{index},{duration}");
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let block: usize = args.next().ok_or("Missing block size")?.parse()?;
    if block != 128 && block != 512 {
        return Err("Expected block size 128 or 512".into());
    }
    let options = Options::parse(args)?;
    let latency = options.pitch.active_latency(options.voice_enabled);
    println!("declared,{latency}");
    for offset in [0, 32, 64, 96, 128, 256, 384, 480] {
        impulse(&options, block, offset, latency)?;
    }
    let mut stdin = io::stdin().lock();
    let mut input_count = [0; 4];
    stdin.read_exact(&mut input_count)?;
    for index in 0..u32::from_le_bytes(input_count) as usize {
        let mut count = [0; 4];
        stdin.read_exact(&mut count)?;
        let mut pcm = vec![0; 2 * u32::from_le_bytes(count) as usize];
        stdin.read_exact(&mut pcm)?;
        let samples: Vec<_> = pcm
            .chunks_exact(2)
            .map(|bytes| f64::from(i16::from_le_bytes([bytes[0], bytes[1]])) / 32768.0)
            .collect();
        benchmark(&options, block, &samples, index)?;
    }
    Ok(())
}
