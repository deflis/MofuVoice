use std::f64::consts::PI;

use super::api::{H, M, N};

pub(super) struct Windows {
    pub(super) analysis: [f64; N],
    pub(super) synthesis: [f64; M],
    pub(super) direct: [f64; M],
    pub(super) amplitude_centroid: f64,
    pub(super) energy_centroid: f64,
}

impl Windows {
    pub(super) fn new() -> Self {
        let analysis = std::array::from_fn(|n| {
            let phase = if n < N - M {
                PI * (n as f64 + 0.5) / (2 * (N - M)) as f64
            } else {
                PI * ((N - n) as f64 - 0.5) / (2 * M) as f64
            };
            phase.sin().powi(2)
        });
        let gain: [f64; M] =
            std::array::from_fn(|j| (PI * (j as f64 + 0.5) / M as f64).sin().powi(4));
        let mut phase_gain = [0.0; H];
        for (j, &value) in gain.iter().enumerate() {
            phase_gain[j % H] += value;
        }
        assert!(phase_gain.iter().all(|&q| q > 0.0));

        let mut amplitude = 0.0;
        let mut energy = 0.0;
        let mut amplitude_moment = 0.0;
        let mut energy_moment = 0.0;
        for (n, &value) in analysis.iter().enumerate() {
            amplitude += value;
            energy += value * value;
            amplitude_moment += n as f64 * value;
            energy_moment += n as f64 * value * value;
        }
        Self {
            analysis,
            synthesis: std::array::from_fn(|j| {
                let z = PI * (j as f64 + 0.5) / (2 * M) as f64;
                let (sine, cosine) = z.sin_cos();
                16.0 * sine.powi(4) * cosine.powi(2) / phase_gain[j % H]
            }),
            direct: std::array::from_fn(|j| gain[j] / phase_gain[j % H]),
            amplitude_centroid: amplitude_moment / amplitude,
            energy_centroid: energy_moment / energy,
        }
    }
}
