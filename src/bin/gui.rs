#![cfg_attr(windows, windows_subsystem = "windows")]

use mofu_voice::gui;
use std::process::ExitCode;

fn main() -> ExitCode {
    let result = gui::initial_settings(std::env::args().skip(1)).and_then(|startup| {
        if startup.options.help {
            gui::show_message(
                "MofuVoice [--backend auto|cpal|asio] [--device NAME] [--output-device NAME] [--preview-device NAME] [--input-channel N] [--output-channels N,N] [--frames N] [--sample-rate HZ] [--pitch SEMITONES] [--analysis-window 1024|2048|4096|8192] [--synthesis-window 256|512|1024|2048] [--psola-analysis-window 1024|2048|4096|8192] [--psola-synthesis-window 256|512|1024|2048] [--pitch-algorithm phase-locked|pvsola|pvsola-sync|td-psola|td-psola-resampled|fd-psola|aw-sb-lppsola|stft-asym] [--stft-mode a-full|b-limited|b-full|hybrid-b-a] [--stft-formant-strength 0..1] [--formant preserve|off] [--formant-shift SEMITONES] [--voice on|off] [--input-eq on|off] [--pre-conversion-eq on|off] [--eq on|off] [--limiter on|off] [--gate on|off] [--gate-threshold auto|DB] [--dereverb on|off] [--deesser on|off] [--pre-compressor on|off] [--auto-level on|off] [--compressor on|off] [--reverb on|off] [--rumble-filter on|off]\n\nAuto prefers registered ASIO drivers on Windows, otherwise Standard (CPAL). Configure audio devices in Settings, or use system defaults with Standard.\nDefaults: 48000 Hz / 512 samples / pitch 0 / preserve formants / voice conversion on / all other filters off.\nPitch and formant shift range: -12..12 semitones (fractional values allowed).\n\nUse Start audio, Stop audio, Mute (Ctrl+Shift+M), and Check devices in the main window.\nOpen Adjust voice, Settings, Log, and Spectrum as needed. Device settings and unsupported live DSP transitions require stopping audio before saving.",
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
