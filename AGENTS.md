# Repository Guidelines

## Product Goals & Development Priorities

- Build a voice changer for streamers, primarily targeting male-to-female voice conversion.
- Target a total monitoring latency of 10 ms or less from microphone input to headphone output, including input/output buffering, DSP algorithmic delay, and hardware conversion. Verify through actual conversation that monitoring the processed voice does not disrupt the user's thinking or speech.
- Consider implementing DSP features needed for streaming.
- Prioritize voice quality first. Improve processing speed after improving quality, while preserving the achieved quality.
- Do not use existing libraries for DSP algorithms (pitch/formant processing, FFT, gates, leveling, compression, or resampling). Implement and validate DSP in this repository.
- Existing libraries may be used for audio device access and platform integration. Use CPAL for cross-platform audio input/output; keep its sample transport and device configuration separate from the custom DSP.

## Testing Guidelines

Use adjacent unit tests and integration tests. Cover formats, mapping, transitions, phase continuity, formant correction, invalid arguments, and block boundaries. Preserve neutral bypass output bits; run DSP quality tests in Release. Measure processing time per pitch setting while preserving achieved quality.

For standard offline pitch-shifter evaluations, follow `evaluation/README.md` and `evaluation/AGENTS.md` using the fixed Matsukaze corpus and default scenario set.

Record hardware settings, overruns, sample-position discontinuities, and listening results locally. Distinguish DSP delay, reported driver latency, and measured round-trip latency.

## Documentation Guidelines

The `docs/` directory is for documentation intended for general users, such as setup instructions, usage guides, and troubleshooting. Do not place developer notes, implementation reports, work logs, or validation results there.

## Commit Guidelines

Before committing or pushing Rust changes, run `mise run check` (`cargo fmt --check` and the CI-equivalent Clippy feature matrix) in addition to the relevant tests. Enable repository Git hooks once per clone via `mise run hooks:install` so `pre-commit` checks formatting and `pre-push` runs `mise run check:push` (fmt plus `--all-features` Clippy, skipped when the push has no Rust-related paths). The full three-way Clippy matrix remains on CI and in `mise run check`.

After each algorithm improvement, run the relevant validation and commit the changes.

Do not commit incidental reports, work logs, validation summaries, benchmark outputs, or listening notes. Keep these records locally. Commit documentation only when it is necessary for maintaining or using the project, or when explicitly requested by the user.
