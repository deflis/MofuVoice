use super::{Carrier, Error, Harmonic, Order, N};
use crate::dsp::stft_pitch::{api::Frame, time::FFT_ORIGIN};

#[derive(Clone, Copy, Debug)]
pub(crate) struct FitOptions {
    pub(crate) order: Order,
    pub(crate) mu_amplitude: f64,
    pub(crate) mu_slope: f64,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Diagnostics {
    pub(crate) requested_condition: f64,
    pub(crate) raw_condition: f64,
    pub(crate) regularized_condition: f64,
    pub(crate) condition_warning: bool,
    pub(crate) order: Order,
    pub(crate) weighted_rms: f64,
}

pub(crate) struct Fit<'a> {
    pub(crate) harmonics: &'a [Harmonic],
}

/// Dense harmonic regression with caller-selected, preallocated track capacity.
pub(crate) struct Regression {
    max_tracks: usize,
    matrix: Vec<f64>,
    rhs: Vec<f64>,
    #[cfg(test)]
    singular: Vec<f64>,
    #[cfg(test)]
    right: Vec<f64>,
    #[cfg(test)]
    reference: Vec<f64>,
    #[cfg(test)]
    svd_harmonics: Vec<Harmonic>,
    harmonics: Vec<Harmonic>,
}

impl Regression {
    pub(crate) fn new(max_tracks: usize) -> Result<Self, Error> {
        if !(1..=N / 4).contains(&max_tracks) {
            return Err(Error::Capacity);
        }
        let cols = 4 * max_tracks;
        Ok(Self {
            max_tracks,
            matrix: vec![0.0; N.max(2 * cols) * cols],
            rhs: vec![0.0; N.max(2 * cols)],
            harmonics: Vec::with_capacity(max_tracks),
            #[cfg(test)]
            singular: vec![0.0; cols * cols],
            #[cfg(test)]
            right: vec![0.0; cols * cols],
            #[cfg(test)]
            reference: vec![0.0; cols],
            #[cfg(test)]
            svd_harmonics: Vec::with_capacity(max_tracks),
        })
    }

    /// The default objective is W = analysis_window². Pass normalized or
    /// unnormalized objective weights for experiments with custom W.
    pub(crate) fn fit(
        &mut self,
        frame: Frame<'_>,
        carriers: &[Carrier],
        options: FitOptions,
        weights: Option<&[f64; N]>,
    ) -> Result<Fit<'_>, Error> {
        if carriers.is_empty() || carriers.len() > self.max_tracks {
            return Err(Error::Capacity);
        }
        if !carriers.iter().all(|carrier| carrier.valid())
            || ![options.mu_amplitude, options.mu_slope]
                .iter()
                .all(|v| v.is_finite() && *v >= 0.0)
            || !frame.samples.iter().all(|v| v.is_finite())
        {
            return Err(Error::InvalidInput);
        }
        let mut root_weights = match weights {
            Some(weights) => weights.map(f64::sqrt),
            None => frame.analysis_window.map(f64::abs),
        };
        let norm = squared_norm(&root_weights).sqrt();
        if !norm.is_finite() || norm <= 0.0 {
            return Err(Error::InvalidInput);
        }
        root_weights.iter_mut().for_each(|weight| *weight /= norm);
        let mut order = options.order;
        let (first_raw, first_regularized) =
            self.factor(frame, carriers, options, order, &root_weights);
        let (raw, regularized) =
            if order == Order::ComplexAm && first_raw.max(first_regularized) > 1e6 {
                order = Order::Stationary;
                self.factor(frame, carriers, options, order, &root_weights)
            } else {
                (first_raw, first_regularized)
            };
        if raw.max(regularized) > 1e6 {
            return Err(Error::IllConditioned);
        }

        let cols = order.columns() * carriers.len();
        for j in (0..cols).rev() {
            let row = &self.matrix[j * cols..][..cols];
            let remainder = row[j + 1..]
                .iter()
                .zip(&self.rhs[j + 1..cols])
                .map(|(a, b)| a * b)
                .sum::<f64>();
            self.rhs[j] = (self.rhs[j] - remainder) / row[j];
        }
        let origin = frame.time.origin();
        let models = |coefficients: &[f64], output: &mut Vec<Harmonic>| {
            output.clear();
            output.extend(
                carriers
                    .iter()
                    .zip(coefficients.chunks_exact(order.columns()))
                    .map(|(&carrier, p)| {
                        let mut coefficients = [0.0; 4];
                        coefficients[..p.len()].copy_from_slice(p);
                        Harmonic {
                            origin,
                            carrier,
                            coefficients,
                        }
                    }),
            );
        };
        models(&self.rhs[..cols], &mut self.harmonics);
        // Avoid a second N×P model evaluation on the realtime path; validity is enough.
        if !self.harmonics.iter().all(|model| model.valid()) {
            return Err(Error::InvalidInput);
        }
        Ok(Fit {
            harmonics: &self.harmonics,
        })
    }

    /// Test-only path that also reconstructs the dense SVD reference solution.
    #[cfg(test)]
    pub(crate) fn compare_solvers(
        &mut self,
        frame: Frame<'_>,
        carriers: &[Carrier],
        options: FitOptions,
        weights: Option<&[f64; N]>,
    ) -> Result<(Fit<'_>, Diagnostics, &[Harmonic], f64), Error> {
        if carriers.is_empty() || carriers.len() > self.max_tracks {
            return Err(Error::Capacity);
        }
        if !carriers.iter().all(|carrier| carrier.valid())
            || ![options.mu_amplitude, options.mu_slope]
                .iter()
                .all(|v| v.is_finite() && *v >= 0.0)
            || !frame.samples.iter().all(|v| v.is_finite())
        {
            return Err(Error::InvalidInput);
        }
        let mut root_weights = match weights {
            Some(weights) => weights.map(f64::sqrt),
            None => frame.analysis_window.map(f64::abs),
        };
        let norm = squared_norm(&root_weights).sqrt();
        if !norm.is_finite() || norm <= 0.0 {
            return Err(Error::InvalidInput);
        }
        root_weights.iter_mut().for_each(|weight| *weight /= norm);
        let mut order = options.order;
        let (first_raw, first_regularized) =
            self.factor_with_svd(frame, carriers, options, order, &root_weights);
        let (raw, regularized) =
            if order == Order::ComplexAm && first_raw.max(first_regularized) > 1e6 {
                order = Order::Stationary;
                self.factor_with_svd(frame, carriers, options, order, &root_weights)
            } else {
                (first_raw, first_regularized)
            };
        if raw.max(regularized) > 1e6 {
            return Err(Error::IllConditioned);
        }

        let cols = order.columns() * carriers.len();
        for j in (0..cols).rev() {
            let row = &self.matrix[j * cols..][..cols];
            let remainder = row[j + 1..]
                .iter()
                .zip(&self.rhs[j + 1..cols])
                .map(|(a, b)| a * b)
                .sum::<f64>();
            self.rhs[j] = (self.rhs[j] - remainder) / row[j];
        }
        let origin = frame.time.origin();
        let models = |coefficients: &[f64], output: &mut Vec<Harmonic>| {
            output.clear();
            output.extend(
                carriers
                    .iter()
                    .zip(coefficients.chunks_exact(order.columns()))
                    .map(|(&carrier, p)| {
                        let mut coefficients = [0.0; 4];
                        coefficients[..p.len()].copy_from_slice(p);
                        Harmonic {
                            origin,
                            carrier,
                            coefficients,
                        }
                    }),
            );
        };
        models(&self.rhs[..cols], &mut self.harmonics);
        models(&self.reference[..cols], &mut self.svd_harmonics);
        let weighted_rms = Self::weighted_rms(frame, &root_weights, &self.harmonics);
        let svd_weighted_rms = Self::weighted_rms(frame, &root_weights, &self.svd_harmonics);
        if !weighted_rms.is_finite() || !svd_weighted_rms.is_finite() {
            return Err(Error::InvalidInput);
        }
        Ok((
            Fit {
                harmonics: &self.harmonics,
            },
            Diagnostics {
                requested_condition: first_raw,
                raw_condition: raw,
                regularized_condition: regularized,
                condition_warning: first_raw.max(first_regularized) > 1e4,
                order,
                weighted_rms,
            },
            &self.svd_harmonics,
            svd_weighted_rms,
        ))
    }

    fn weighted_rms(frame: Frame<'_>, root_weights: &[f64; N], harmonics: &[Harmonic]) -> f64 {
        frame
            .samples
            .iter()
            .zip(root_weights)
            .enumerate()
            .map(|(n, (&x, &w))| {
                let q = n as f64 - FFT_ORIGIN as f64;
                let estimate = harmonics.iter().map(|model| model.source(q)).sum::<f64>();
                ((x - estimate) * w).powi(2)
            })
            .sum::<f64>()
            .sqrt()
    }

    fn factor(
        &mut self,
        frame: Frame<'_>,
        carriers: &[Carrier],
        options: FitOptions,
        order: Order,
        root_weights: &[f64; N],
    ) -> (f64, f64) {
        let stride = order.columns();
        let cols = stride * carriers.len();
        for (n, ((&sample, &weight), row)) in frame
            .samples
            .iter()
            .zip(root_weights)
            .zip(self.matrix.chunks_exact_mut(cols))
            .enumerate()
        {
            self.rhs[n] = weight * sample;
            let q = n as f64 - FFT_ORIGIN as f64;
            let u = q / N as f64;
            for (carrier, col) in carriers.iter().zip(row.chunks_exact_mut(stride)) {
                let (sin, cos) = carrier.phase(q).sin_cos();
                col[0] = weight * cos;
                col[1] = weight * sin;
                if order == Order::ComplexAm {
                    col[2] = col[0] * u;
                    col[3] = col[1] * u;
                }
            }
        }
        householder(&mut self.matrix[..N * cols], &mut self.rhs[..N], cols);
        // Realtime path: estimate κ(R) from the QR diagonal instead of Jacobi SVD.
        let raw = triangular_condition(&self.matrix, cols);
        if options.mu_amplitude == 0.0 && (order == Order::Stationary || options.mu_slope == 0.0) {
            return (raw, raw);
        }
        // Appending sqrt(Λ) to [R; 0] preserves the original least-squares objective.
        for row in 0..cols {
            self.matrix[row * cols..row * cols + row].fill(0.0);
        }
        self.matrix[cols * cols..2 * cols * cols].fill(0.0);
        self.rhs[cols..2 * cols].fill(0.0);
        for j in 0..cols {
            let penalty = if j % stride < 2 {
                options.mu_amplitude
            } else {
                options.mu_slope
            };
            self.matrix[(cols + j) * cols + j] = penalty.sqrt();
        }
        householder(
            &mut self.matrix[..2 * cols * cols],
            &mut self.rhs[..2 * cols],
            cols,
        );
        let regularized = triangular_condition(&self.matrix, cols);
        (raw, regularized)
    }

    #[cfg(test)]
    fn factor_with_svd(
        &mut self,
        frame: Frame<'_>,
        carriers: &[Carrier],
        options: FitOptions,
        order: Order,
        root_weights: &[f64; N],
    ) -> (f64, f64) {
        let stride = order.columns();
        let cols = stride * carriers.len();
        for (n, ((&sample, &weight), row)) in frame
            .samples
            .iter()
            .zip(root_weights)
            .zip(self.matrix.chunks_exact_mut(cols))
            .enumerate()
        {
            self.rhs[n] = weight * sample;
            let q = n as f64 - FFT_ORIGIN as f64;
            let u = q / N as f64;
            for (carrier, col) in carriers.iter().zip(row.chunks_exact_mut(stride)) {
                let (sin, cos) = carrier.phase(q).sin_cos();
                col[0] = weight * cos;
                col[1] = weight * sin;
                if order == Order::ComplexAm {
                    col[2] = col[0] * u;
                    col[3] = col[1] * u;
                }
            }
        }
        householder(&mut self.matrix[..N * cols], &mut self.rhs[..N], cols);
        let raw = singular_values(
            &self.matrix,
            &mut self.singular,
            cols,
            Some((
                &mut self.right,
                &self.rhs[..cols],
                &mut self.reference[..cols],
            )),
        );
        if options.mu_amplitude == 0.0 && (order == Order::Stationary || options.mu_slope == 0.0) {
            return (raw, raw);
        }
        for row in 0..cols {
            self.matrix[row * cols..row * cols + row].fill(0.0);
        }
        self.matrix[cols * cols..2 * cols * cols].fill(0.0);
        self.rhs[cols..2 * cols].fill(0.0);
        for j in 0..cols {
            let penalty = if j % stride < 2 {
                options.mu_amplitude
            } else {
                options.mu_slope
            };
            self.matrix[(cols + j) * cols + j] = penalty.sqrt();
        }
        householder(
            &mut self.matrix[..2 * cols * cols],
            &mut self.rhs[..2 * cols],
            cols,
        );
        let regularized = singular_values(&self.matrix, &mut self.singular, cols, None);
        (raw, regularized)
    }
}

fn householder(matrix: &mut [f64], rhs: &mut [f64], cols: usize) {
    for j in 0..cols {
        let diagonal = matrix[j * cols + j];
        let norm = matrix[j * cols..]
            .chunks_exact(cols)
            .map(|row| row[j] * row[j])
            .sum::<f64>()
            .sqrt();
        if norm == 0.0 {
            continue;
        }
        let beta = -norm.copysign(diagonal);
        let tau = (beta - diagonal) / beta;
        for row in matrix[(j + 1) * cols..].chunks_exact_mut(cols) {
            row[j] /= diagonal - beta;
        }
        matrix[j * cols + j] = beta;
        for k in j + 1..cols {
            let mut dot = matrix[j * cols + k];
            for row in matrix[(j + 1) * cols..].chunks_exact(cols) {
                dot += row[j] * row[k];
            }
            dot *= tau;
            matrix[j * cols + k] -= dot;
            for row in matrix[(j + 1) * cols..].chunks_exact_mut(cols) {
                row[k] -= row[j] * dot;
            }
        }
        let tail = matrix[(j + 1) * cols..].chunks_exact(cols);
        let dot = tau
            * (rhs[j]
                + tail
                    .clone()
                    .zip(&rhs[j + 1..])
                    .map(|(row, y)| row[j] * y)
                    .sum::<f64>());
        rhs[j] -= dot;
        for (row, y) in tail.zip(&mut rhs[j + 1..]) {
            *y -= row[j] * dot;
        }
    }
}

/// O(cols) condition estimate from the absolute diagonal of upper-triangular R.
fn triangular_condition(matrix: &[f64], cols: usize) -> f64 {
    let mut max = 0.0_f64;
    let mut min = f64::INFINITY;
    for j in 0..cols {
        let diagonal = matrix[j * cols + j].abs();
        max = max.max(diagonal);
        min = min.min(diagonal);
    }
    if min > 0.0 && min.is_finite() {
        max / min
    } else {
        f64::INFINITY
    }
}

// One-sided Jacobi SVD of R. R has the singular values of the weighted
// design, so the condition estimate does not square the condition number.
#[cfg(test)]
fn singular_values(
    matrix: &[f64],
    work: &mut [f64],
    cols: usize,
    mut reference: Option<(&mut [f64], &[f64], &mut [f64])>,
) -> f64 {
    let work = &mut work[..cols * cols];
    work.fill(0.0);
    for j in 0..cols {
        for i in 0..=j {
            work[j * cols + i] = matrix[i * cols + j];
        }
    }
    if let Some((right, _, _)) = reference.as_mut() {
        right[..cols * cols].fill(0.0);
        for j in 0..cols {
            right[j * cols + j] = 1.0;
        }
    }
    for _ in 0..32 {
        let mut changed = false;
        for p in 0..cols {
            for q in p + 1..cols {
                let (left, right) = work.split_at_mut(q * cols);
                let x = &mut left[p * cols..][..cols];
                let y = &mut right[..cols];
                let xx = squared_norm(x);
                let yy = squared_norm(y);
                let xy = x.iter().zip(y.iter()).map(|(x, y)| x * y).sum::<f64>();
                if xy.abs() <= 8.0 * f64::EPSILON * xx.sqrt() * yy.sqrt() {
                    continue;
                }
                changed = true;
                let z = (yy - xx) / (2.0 * xy);
                let t = z.signum() / (z.abs() + z.hypot(1.0));
                let c = (1.0 + t * t).sqrt().recip();
                let s = c * t;
                for (x, y) in x.iter_mut().zip(y) {
                    (*x, *y) = (c * *x - s * *y, s * *x + c * *y);
                }
                if let Some((right, _, _)) = reference.as_mut() {
                    let (left, right) = right.split_at_mut(q * cols);
                    for (x, y) in left[p * cols..][..cols].iter_mut().zip(&mut right[..cols]) {
                        (*x, *y) = (c * *x - s * *y, s * *x + c * *y);
                    }
                }
            }
        }
        if !changed {
            let (min, max) = work
                .chunks_exact(cols)
                .map(squared_norm)
                .fold((f64::INFINITY, 0.0_f64), |(lo, hi), v| {
                    (lo.min(v), hi.max(v))
                });
            if let Some((right, rhs, solution)) = reference {
                solution.fill(0.0);
                let threshold = (cols as f64 * f64::EPSILON).powi(2) * max;
                for (column, vector) in work.chunks_exact(cols).zip(right.chunks_exact(cols)) {
                    let power = squared_norm(column);
                    if power > threshold {
                        let projection =
                            column.iter().zip(rhs).map(|(x, y)| x * y).sum::<f64>() / power;
                        for (coefficient, &v) in solution.iter_mut().zip(vector) {
                            *coefficient += v * projection;
                        }
                    }
                }
            }
            return if min > 0.0 {
                max.sqrt() / min.sqrt()
            } else {
                f64::MAX
            };
        }
    }
    f64::INFINITY
}

fn squared_norm(vector: &[f64]) -> f64 {
    vector.iter().map(|v| v * v).sum()
}
