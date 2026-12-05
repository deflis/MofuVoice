# Offline Evaluation Guidelines

- Always use trusted, well-established, version-pinned external libraries and algorithms for offline corpus preparation and objective scoring (such as SciPy resampling and NumPy FFT). Do not re-implement evaluation algorithms in-house when a trusted external implementation exists, so evaluation results remain independent and credible.
- Use the latest stable toolchain for offline evaluation, while keeping versions explicitly pinned for reproducibility.
- Follow the root guidelines for DSP used by the product, including the processing exercised by the offline renderer.
