#![cfg_attr(windows, windows_subsystem = "windows")]

use mofu_voice::gui;
use std::process::ExitCode;

fn main() -> ExitCode {
    let result = gui::initial_settings(std::env::args().skip(1)).and_then(|startup| {
        if startup.options.help {
            gui::show_message(
                "MofuVoice [--backend auto|cpal|asio] [--device NAME] [--output-device NAME] [--frames N] [--pitch SEMITONES] [--analysis-window 1024|2048|4096|8192] [--synthesis-window 256|512|1024|2048] [--psola-analysis-window 1024|2048|4096|8192] [--psola-synthesis-window 256|512|1024|2048] [--pitch-algorithm phase-locked|pvsola|pvsola-sync|td-psola|td-psola-resampled|fd-psola|aw-sb-lppsola|stft-asym] [--stft-mode a-full|b-limited|b-full|hybrid-b-a] [--stft-formant-strength 0..1] [--formant preserve|off] [--formant-shift SEMITONES] [--auto-level on|off] [--level-target DB] [--level-max-gain DB] [--level-floor DB] [--level-response MS] [--compress-threshold DB] [--compress-ratio N] [--compress-attack MS] [--compress-release MS] [--deesser on|off] [--deesser-mode simple|pro] [--deesser-frequency HZ] [--deesser-threshold DBFS] [--deesser-range DB] [--deesser-attack MS] [--deesser-release MS] [--rumble-filter on|off] [--gate on|off] [--gate-threshold auto|DB] [--gate-attack MS] [--gate-release MS]\n\nAuto prefers registered ASIO drivers on Windows, otherwise CPAL. Select input/output devices in Settings, or use OS defaults. Direct ASIO is optional.\nDefault: 512 frames / pitch 0 / preserve formants / rumble filter off / de-esser off / gate off / auto level off.\nPitch and formant shift range: -12..12 (fractional allowed). Formant shift defaults to 0. asymmetric STFT retains the shift when correction is off.\nAuto level is a post-pitch RMS leveler and soft-knee compressor with a -1 dBFS peak guard. Defaults: target -20 dBFS RMS, max gain +9 dB, activity floor -50 dBFS, response 1500 ms; compression -12 dBFS / 3:1 / attack 5 ms / release 150 ms. All parameters are customizable. No added sample delay.\nGate is a soft pre-pitch expander; threshold defaults to auto.\nUse Inspect, Start and Stop in the main window. Open Settings, Log, and Spectrum from there as needed. Stop before changing settings.",
                false,
            );
            Ok(())
        } else {
            gui::run(startup, |error| {
                gui::show_message(&error, true);
                std::process::exit(1);
            })
        }
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            gui::show_message(&error.to_string(), true);
            ExitCode::FAILURE
        }
    }
}
