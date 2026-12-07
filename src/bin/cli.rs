use mofu_voice::TARGET_FRAMES;
use mofu_voice::{audio::DspSettings, backend, cli};
use std::{
    error::Error,
    io,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

fn main() -> Result<(), Box<dyn Error>> {
    let options = cli::Options::parse(std::env::args().skip(1))?;
    if options.help {
        println!("Independent filters (all new stages default off): --voice on|off bypasses pitch/formants without discarding settings.\nInput/pre-conversion EQ: --input-eq on|off, --input-eq-mode simple|pro, --input-eq-bandN HZ,DB,Q, --input-eq-output DB; replace input with pre-conversion for the second EQ.\nLimiter: --limiter on|off --limiter-ceiling DB (-24..0) --limiter-release MS (1..2000).\nTail suppression: --dereverb on|off --dereverb-amount 0..1 --dereverb-decay MS (20..2000); causal attenuation, not direct/reverberant separation.\nPre-compressor: --pre-compressor on|off --pre-compress-threshold DB (-36..0) --pre-compress-ratio 1..20 --pre-compress-attack MS (0.1..100) --pre-compress-release MS (10..2000). Existing --compressor remains the independent post-conversion compressor.\nReverb: --reverb on|off --reverb-mix 0..1 --reverb-pre-delay MS (0..200) --reverb-decay MS (100..10000).\nFixed order: input EQ/HPF -> limiter -> gate -> dereverb -> de-esser -> pre-compressor -> pre-conversion EQ -> voice -> post EQ -> auto-level/post-compressor -> reverb.");
        let aw_delay = mofu_voice::pitch::PitchAlgorithm::AwSbLppsola.latency();
        let pvsola_delay = mofu_voice::pitch::PitchAlgorithm::Pvsola.latency();
        println!("Usage: mofu-voice-cli [--backend auto|cpal|asio] [--device NAME] [--output-device NAME] [--preview-device NAME] [--input-channel N] [--output-channels N,N] [--frames N] [--sample-rate HZ] [--seconds N] [--pitch SEMITONES] [--math-precision standard|accurate] [--analysis-window 1024|2048|4096|8192] [--synthesis-window 256|512|1024|2048] [--psola-pitch-estimator yin|mpm|mpm-fft|nccf] [--psola-analysis-window 1024|2048|4096|8192] [--psola-synthesis-window 256|512|1024|2048] [--pitch-algorithm phase-locked|pvsola|pvsola-sync|td-psola|td-psola-resampled|fd-psola|aw-sb-lppsola|stft-asym] [--stft-mode a-full|b-limited|b-full|hybrid-b-a] [--stft-formant-strength 0..1] [--formant preserve|off] [--formant-shift SEMITONES] [--eq on|off] [--eq-mode simple|pro] [--eq-bandN HZ,DB,Q] [--eq-output DB] [--auto-level on|off] [--compressor on|off] [--level-target DB] [--level-max-gain DB] [--level-floor DB] [--level-response MS] [--compress-threshold DB] [--compress-ratio N] [--compress-attack MS] [--compress-release MS] [--deesser on|off] [--deesser-mode simple|pro] [--deesser-frequency HZ] [--deesser-threshold DBFS] [--deesser-range DB] [--deesser-attack MS] [--deesser-release MS] [--rumble-filter on|off] [--gate on|off] [--gate-threshold auto|DB] [--gate-attack MS] [--gate-release MS]\n       mofu-voice-cli --inspect --device NAME [--frames N] [--sample-rate HZ]\n       mofu-voice-cli --list-devices\nBackend: --backend auto|cpal|asio (default auto, ASIO preferred on Windows when a registered driver is available); CPAL uses the default input/output unless selected with --device INPUT and --output-device OUTPUT.\nSelect a device with --device NAME; use --list-devices to see registered names.\nSample rate: 44100 or 48000 (default) Hz. ASIO driver settings must match.\nDefault: 512 frames / pitch 0 / rumble filter off / de-esser off / gate off / EQ off / auto level off / compressor off. Pitch and formant shift range: -12..12 (fractional allowed). Formant shift defaults to 0. asymmetric STFT retains the shift when correction is off.\nAuto level is a post-pitch RMS leveler; --compressor independently enables soft-knee compression with a -1 dBFS peak guard. Defaults: target -20 dBFS RMS, max gain +9 dB, activity floor -50 dBFS, response 1500 ms; compression -12 dBFS / 3:1 / attack 5 ms / release 150 ms. All parameters are customizable. No added sample delay.\nRumble filter is an optional pre-gate 80 Hz Butterworth high-pass (default off); no lookahead or buffered sample delay.\nEQ is a post-pitch peaking filter with 1..16 contiguous bands (--eq-band1..--eq-band16): frequency 40..16000 Hz, gain -12..12 dB, Q 0.2..8; output trim -18..0 dB. Positive gains reserve headroom automatically. No added buffered sample delay. --eq-mode changes GUI controls only.\nGate is a soft pre-pitch expander; threshold defaults to auto noise-floor tracking; attack/release default to 5/80 ms.\nRouting: --input-channel N --output-channels 1,2 (default 1 -> 1); other outputs silent. For algorithms with neutral bypass, pitch 0, formant shift 0, rumble filter off, de-esser off, gate off, EQ off, auto level off, and compressor off: bit-preserving zero-DSP-delay bypass; backend queue and hardware latency are separate.\nPitch algorithm: phase-locked (default), pvsola (paper time-stretch synchronized overlap-add), pvsola-sync (previous spectral phase synchronization), td-psola, td-psola-resampled, fd-psola, aw-sb-lppsola, or stft-asym.\nasymmetric STFT requires 48 kHz and has a fixed 512-sample DSP delay, including neutral. A Full is the default mode. Restart to change mode.\nWet DSP: phase-locked and pvsola-sync use the synthesis window length (default 512 samples); PVSOLA uses {pvsola_delay} samples. AW-SB-LPPSOLA uses a fixed {aw_delay} samples ({:.2} ms at 44.1 kHz, {:.2} ms at 48 kHz). TD-PSOLA and FD-PSOLA use independently configured PSOLA windows (default 5376 samples). TD-PSOLA requires --formant preserve. TD-PSOLA/FD-PSOLA nonzero formant shift adds a vocoder post-filter with its own synthesis-window delay. --analysis-window/--synthesis-window configure the vocoder; --psola-analysis-window/--psola-synthesis-window configure PSOLA. Formant correction: cepstral envelope, default preserve; --formant off disables it.\nAW-SB-LPPSOLA CPAL monitoring: use --backend cpal --sample-rate 48000 --frames 20 with native 48 kHz input and output, fixed 20-frame callbacks, and headphones on the main output. DSP plus the main queue is 9.58–10.00 ms under those callback conditions. Brief queue shortages insert silence and keep the session running instead of stopping. Measure driver and hardware latency on your setup.\nEnter stops interactive mode.", aw_delay as f64 / 44.1, aw_delay as f64 / 48.0);
        return Ok(());
    }
    if !options.list
        && backend::resolve(options.backend) == backend::BackendKind::Asio
        && options.device.is_empty()
    {
        return Err("--device requires an exact audio device name; use --list-devices".into());
    }
    let mut backend = backend::select_with_sample_rate(
        options.backend,
        &options.output_device,
        options.sample_rate,
    )?;
    backend.set_preview_device(&options.preview_device)?;
    if options.list {
        println!("Available audio devices (not opened):");
        for name in backend.device_names()? {
            println!("  {name}");
        }
        println!("Available output devices (CPAL only):");
        for name in backend.output_device_names()? {
            println!("  {name}");
        }
        return Ok(());
    }
    run_audio(backend.as_ref(), &options)
}

fn run_audio(backend: &dyn backend::AudioBackend, options: &cli::Options) -> backend::Result<()> {
    let routing = backend::ChannelRouting::from(options);
    let run = mofu_voice::live_dsp::RunControl::new(options)?;
    if options.inspect {
        let details = backend.inspect(&options.device, options.frames, &routing, &run)?;
        println!(
            "Selected: {}\n{details}",
            if options.device.is_empty() {
                "OS default"
            } else {
                &options.device
            }
        );
        println!(
            "Requested {} Hz / {} frames supported. No audio buffers created.",
            options.sample_rate, options.frames
        );
        return Ok(());
    }
    let mut engine = backend.open(
        &options.device,
        options.frames,
        &routing,
        DspSettings::from(options),
        mofu_voice::mute::Mute::shared(),
        run,
    )?;
    if backend::resolve(options.backend) != backend::BackendKind::Cpal {
        mofu_voice::spectrum::set_sample_rate(options.sample_rate);
    }
    engine.print_latencies()?;
    println!("Pitch algorithm: {}", options.pitch.algorithm.name());
    println!(
        "Rumble filter: {}; 80 Hz high-pass; no lookahead or buffered sample delay.",
        if options.rumble_filter { "on" } else { "off" }
    );
    println!(
        "EQ: {}; automatic headroom={} dB; output trim={} dB; added buffered DSP delay=0 samples.",
        if options.eq.enabled { "on" } else { "off" },
        options.eq.headroom_db(),
        options.eq.output_db
    );
    println!(
        "De-esser: {}; cutoff={} Hz; range={} dB; no buffered sample delay.",
        if options.deesser { "on" } else { "off" },
        options.deesser_parameters.frequency_hz,
        options.deesser_parameters.range_db
    );
    println!(
        "Auto level: {}; compressor: {}; added DSP delay=0 samples.",
        if options.level.enabled { "on" } else { "off" },
        if options.level.compressor_enabled {
            "on"
        } else {
            "off"
        }
    );
    let latency = options.pitch.active_latency(options.voice_enabled);
    if options.voice_enabled
        && options.pitch.algorithm == mofu_voice::pitch::PitchAlgorithm::StftAsym
    {
        println!(
            "asymmetric STFT mode={}; fixed DSP delay={latency} samples ({:.3} ms).",
            options.pitch.stft_mode.name(),
            latency as f64 * 1000.0 / options.sample_rate as f64
        );
    } else if latency == 0 {
        println!("Pitch/formant DSP=0 samples; rumble filter, de-esser, gate, EQ, auto level and compressor add 0 buffered samples; backend queue latency is reported separately. Selected input -> selected outputs.");
    } else {
        println!(
            "Pitch={} semitones; wet DSP delay={latency} samples ({:.3} ms).",
            options.pitch.semitones,
            latency as f64 * 1000.0 / options.sample_rate as f64
        );
    }
    println!(
        "Noise gate: {}; threshold={:?}; attack={} ms; release={} ms (pre-pitch soft expander, no lookahead).",
        if options.gate { "on" } else { "off" },
        options.gate_threshold,
        options.gate_attack_ms,
        options.gate_release_ms
    );
    println!(
        "Requested audio period: {:.3} ms; target {} samples / {:.3} ms. Total latency remains unmeasured.",
        options.frames as f64 * 1000.0 / options.sample_rate as f64,
        TARGET_FRAMES,
        TARGET_FRAMES as f64 * 1000.0 / options.sample_rate as f64
    );
    if options.pitch.algorithm == mofu_voice::pitch::PitchAlgorithm::TdPsola {
        println!("TD-PSOLA: time-domain pitch-synchronous waveform grains; formants preserved; independent formant shifting uses a unity-pitch spectral post-filter (512 extra samples when enabled).");
    } else if options.pitch.algorithm == mofu_voice::pitch::PitchAlgorithm::StftAsym {
        let strength = if options.pitch.preserve_formants {
            options.pitch.stft_formant_strength
        } else {
            0.0
        };
        println!("asymmetric STFT True Envelope correction strength: {strength}.");
    } else {
        println!("Formant correction: {}. Cepstral spectral envelope; window=2048 samples, update=128 samples. Listening quality unverified.", if options.pitch.preserve_formants { "preserve" } else { "off" });
    }
    engine.start()?;
    println!(
        "Selected: {}\n{}",
        engine.configuration().device,
        engine.details()
    );
    println!(
        "Formant shift: {} semitones (independent of pitch).",
        options.pitch.formant_shift
    );
    println!("Audio running. Press Enter to stop.");
    let (stop_tx, stop_rx) = mpsc::channel();
    if options.seconds.is_none() {
        thread::spawn(move || {
            let mut line = String::new();
            let _ = stop_tx.send(io::stdin().read_line(&mut line));
        });
    }
    let start = Instant::now();
    let mut next_report = Duration::from_secs(1);
    let mut last_blocks = 0;
    let mut last_progress = Instant::now();
    let result: Result<(), Box<dyn Error>> = (|| {
        loop {
            if options.seconds.is_none() {
                if let Ok(result) = stop_rx.try_recv() {
                    result?;
                    break;
                }
            }
            engine.check_events()?;
            let blocks = engine.blocks();
            if blocks != last_blocks {
                last_progress = Instant::now();
                last_blocks = blocks;
            }
            if last_progress.elapsed() > Duration::from_secs(2) {
                return Err("No audio callbacks for 2 seconds".into());
            }
            let elapsed = start.elapsed();
            if elapsed >= next_report {
                engine.report();
                next_report += Duration::from_secs(1);
            }
            if options
                .seconds
                .is_some_and(|seconds| elapsed >= Duration::from_secs(seconds))
            {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    })();
    let stop_result = engine.stop();
    engine.release_processing();
    engine.report();
    let checked = engine
        .check_events()
        .and_then(|()| engine.check_test_result());
    let released = engine.release();
    result.and(stop_result).and(checked).and(released)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct UnavailablePreview;

    impl backend::AudioBackend for UnavailablePreview {
        fn device_names(&self) -> backend::Result<Vec<String>> {
            unreachable!()
        }

        fn inspect_configuration(
            &self,
            _: &str,
            _: u32,
            _: &backend::ChannelRouting,
            _: &mofu_voice::live_dsp::RunControl,
        ) -> backend::Result<backend::AudioInspection> {
            Err("preview device unavailable during inspection".into())
        }

        fn open(
            &self,
            _: &str,
            _: u32,
            _: &backend::ChannelRouting,
            _: DspSettings,
            _: std::sync::Arc<mofu_voice::mute::Mute>,
            _: std::sync::Arc<mofu_voice::live_dsp::RunControl>,
        ) -> backend::Result<Box<dyn backend::AudioStream>> {
            // Stop before playback and prove the CLI reached the primary open.
            Err("primary open reached".into())
        }
    }

    #[test]
    fn live_cli_reaches_primary_open_when_explicit_preview_inspection_would_fail() {
        let mut options = cli::Options::parse(
            ["--backend", "cpal", "--preview-device", "missing"].map(String::from),
        )
        .unwrap();
        assert_eq!(
            run_audio(&UnavailablePreview, &options)
                .unwrap_err()
                .to_string(),
            "primary open reached"
        );
        options.inspect = true;
        assert_eq!(
            run_audio(&UnavailablePreview, &options)
                .unwrap_err()
                .to_string(),
            "preview device unavailable during inspection"
        );
    }
}
