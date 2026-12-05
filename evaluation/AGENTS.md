# Offline Evaluation Guidelines

- Always use trusted, well-established, version-pinned external libraries and algorithms for offline corpus preparation and objective scoring (such as SciPy resampling and NumPy FFT). Do not re-implement evaluation algorithms in-house when a trusted external implementation exists, so evaluation results remain independent and credible.
- Use the latest stable toolchain for offline evaluation, while keeping versions explicitly pinned for reproducibility.
- Follow the root guidelines for DSP used by the product, including the processing exercised by the offline renderer.
- Keep ignore rules for evaluation artifacts (downloaded sources, generated corpora, outputs, caches, virtual environments) in `evaluation/.gitignore`; do not add evaluation-specific rules to the root `.gitignore`.
- When comparing evaluation runs, review both overall and per-corpus tables, read F0 RMSE together with voiced capture rate, read formant shift mean and RMSE together with paired frame counts using the same `--formant-ceiling`, cross-check round-trip results against single-pass results, and compare processing time only across settings with equivalent voice quality and F0 accuracy.
