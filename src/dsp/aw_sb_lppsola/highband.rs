//! High-band periodicity estimation and adaptive pitch-synchronous processing.
//!
//! Shares low-band F0 / GCI / synthesis marks (converted to full-rate fractional
//! timestamps). Does not run an independent high-band F0 estimator.

const RING: usize = 16384;
const RING_MASK: usize = RING - 1;
const UNITY_EPS: f64 = 1e-12;
const WEIGHT_EPS: f64 = 1e-12;
const ENERGY_EPS: f64 = 1e-20;
const COVERAGE_SOFT: f64 = 0.08;
/// f64 integers are exact only below 2^53; reject mark coordinates beyond this.
const MAX_EXACT_F64_INT: u64 = 1u64 << 53;
/// Relative tolerance for `synthesis_period_high ≈ source_period_high / pitch_ratio`.
const SYNTH_PERIOD_TOL: f64 = 1e-3;
/// Exponential smoother for rising periodicity (GCI cadence only).
const Q_SMOOTH_UP: f64 = 0.72;
/// Faster smoother toward unvoiced / fricative (voiced-to-noise transitions).
const Q_SMOOTH_DOWN: f64 = 0.45;
/// Source-GCI gap (in units of max(source, synthesis) period) that forces decay.
/// Larger than 1.0 so intentional downshift GCI skips (~2·T source steps) do not
/// falsely decay; still catches genuine missing GCIs beyond ~1.75 units.
const Q_GAP_PERIODS: f64 = 1.75;
/// Past / future flank fractions of the grain period (asymmetric raised-cosine).
const LEFT_FRAC: f64 = 0.7;
const RIGHT_FRAC: f64 = 0.3;
/// Correlation window length as a fraction of the source period.
const CORR_FRAC: f64 = 0.4;
/// Supported F0 range used to bound high-band periods (design §2).
const MIN_F0_HZ: f64 = 70.0;
const MAX_F0_HZ: f64 = 1000.0;
/// Pitch-ratio envelope around ±12 semitones with a small margin.
const MIN_PITCH_RATIO: f64 = 0.45;
const MAX_PITCH_RATIO: f64 = 2.25;

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct HighBandSyncMark {
    /// Source GCI timestamp in full-rate (48 kHz / 44.1 kHz) fractional samples.
    pub source_time_high: f64,
    /// Target synthesis output timestamp in full-rate fractional samples
    /// (including fixed_delay_high).
    pub output_time_high: f64,
    /// Pitch period in full-rate samples (e.g. 2.0 * period_low).
    pub source_period_high: f64,
    /// Synthesis period in full-rate samples (source_period_high / pitch_ratio).
    pub synthesis_period_high: f64,
    /// Pitch ratio at this mark.
    pub pitch_ratio: f64,
    /// Low-band voicing confidence in [0.0, 1.0].
    pub voicing_confidence: f64,
}

pub(crate) struct HighBandProcessor {
    sample_rate: u32,
    fixed_delay_high: usize,
    input_high: Box<[f64; RING]>,
    /// Absolute timestamp resident in each input slot (`None` = empty).
    input_tag: Box<[Option<u64>; RING]>,
    ola_output: Box<[f64; RING]>,
    ola_weights: Box<[f64; RING]>,
    /// Weighted periodicity sum aligned to each output slot.
    ola_q_sum: Box<[f64; RING]>,
    /// Absolute destination timestamp resident in each OLA slot.
    ola_tag: Box<[Option<u64>; RING]>,
    smoothed_q_high: f64,
    /// Last source-GCI time that updated periodicity (fractional, for gap checks).
    last_q_source_time: Option<f64>,
    /// Quantized source-GCI key of the last periodicity update (dedup).
    last_q_source_key: Option<u64>,
    /// Last successfully emitted output timestamp.
    last_emitted: Option<u64>,
    /// Latest pushed input timestamp (high-water mark), if any.
    latest_input_time_high: Option<u64>,
}

impl HighBandProcessor {
    pub(crate) fn new(sample_rate: u32, fixed_delay_high: usize) -> Result<Self, &'static str> {
        crate::validate_sample_rate(sample_rate)?;
        if fixed_delay_high == 0 {
            return Err("fixed_delay_high must be greater than 0");
        }
        if fixed_delay_high >= RING / 2 {
            return Err("fixed_delay_high must be less than RING / 2");
        }
        Ok(Self {
            sample_rate,
            fixed_delay_high,
            input_high: ring_f64(0.0),
            input_tag: ring_option_u64(),
            ola_output: ring_f64(0.0),
            ola_weights: ring_f64(0.0),
            ola_q_sum: ring_f64(0.0),
            ola_tag: ring_option_u64(),
            smoothed_q_high: 0.0,
            last_q_source_time: None,
            last_q_source_key: None,
            last_emitted: None,
            latest_input_time_high: None,
        })
    }

    /// Convert a low-rate fractional timestamp to a full-rate fractional timestamp.
    #[inline]
    pub(crate) fn low_to_high_time(low_time: f64, high_alignment_offset: f64) -> f64 {
        2.0 * low_time + high_alignment_offset
    }

    pub(crate) fn push_input(&mut self, time_high: u64, sample: f64) {
        // Reject late writes that would evict newer resident data.
        if let Some(latest) = self.latest_input_time_high {
            if time_high < latest {
                return;
            }
        }
        let index = slot(time_high);
        // Non-finite samples become silence so correlation / OLA stay finite.
        // Finite samples keep their exact bit pattern for unity transparency.
        self.input_high[index] = if sample.is_finite() { sample } else { 0.0 };
        self.input_tag[index] = Some(time_high);
        self.latest_input_time_high = Some(time_high);
    }

    pub(crate) fn schedule_mark(&mut self, mark: HighBandSyncMark, latest_input_time_high: u64) {
        if !self.mark_is_valid(&mark) {
            return;
        }

        let watermark = match self.latest_input_time_high {
            Some(pushed) => pushed.min(latest_input_time_high),
            None => latest_input_time_high,
        };

        let source_key = match quantize_nonneg_time(mark.source_time_high) {
            Some(key) => key,
            None => return,
        };

        // Update periodicity only on source-GCI cadence (never on pop ticks).
        if self.last_q_source_key != Some(source_key) {
            if let Some(prev) = self.last_q_source_time {
                let gap = mark.source_time_high - prev;
                // Use max(source, synthesis) so intentional downshift skips (~2·T)
                // are not treated as missing GCIs.
                let gap_unit = mark
                    .source_period_high
                    .max(mark.synthesis_period_high)
                    .max(1.0);
                if gap > Q_GAP_PERIODS * gap_unit {
                    let missed = (gap / gap_unit).floor() as i32;
                    let steps = missed.clamp(1, 8);
                    for _ in 0..steps {
                        self.smoothed_q_high = smooth_q(self.smoothed_q_high, 0.0);
                    }
                }
            }
            let q_inst = self.estimate_periodicity(
                mark.source_time_high,
                mark.source_period_high,
                watermark,
                mark.voicing_confidence,
            );
            self.smoothed_q_high = smooth_q(self.smoothed_q_high, q_inst);
            self.last_q_source_key = Some(source_key);
            self.last_q_source_time = Some(mark.source_time_high);
        }

        let period = mark.source_period_high;
        let synth_period = mark.synthesis_period_high;
        let (left, mut right) = grain_flanks(period, synth_period);

        let Some(source_floor) = floor_nonneg_time(mark.source_time_high) else {
            return;
        };
        // Exact integer causal future: never read taps beyond the watermark.
        let available_future = watermark.saturating_sub(source_floor) as f64;
        right = right.min(available_future);

        // Clip the write range without changing the grain's window shape.
        let write_start = self.next_writable();

        let destination = mark.output_time_high;
        let source = mark.source_time_high;

        let first = ceil_nonneg_time(destination - left)
            .unwrap_or(0)
            .max(write_start);
        let right_endpoint = (destination + right).min(MAX_EXACT_F64_INT as f64);
        let last_unclamped = floor_nonneg_time(right_endpoint).unwrap_or(0);
        if last_unclamped < first {
            return;
        }
        let max_write = write_start.saturating_add((RING as u64).saturating_sub(1));
        let last = last_unclamped.min(max_write);
        if last < first {
            return;
        }

        let q_for_grain = self.smoothed_q_high.clamp(0.0, 1.0);
        let mut t = first;
        loop {
            let offset = t as f64 - destination;
            let radius = if offset < 0.0 { left } else { right };
            if radius > 0.0 {
                let normalized = (offset / radius).clamp(-1.0, 1.0);
                let window = 0.5 + 0.5 * (std::f64::consts::PI * normalized).cos();
                let sample_position = source + offset;
                if let Some(sample) = self.read_input_cubic(sample_position, watermark) {
                    if sample.is_finite() {
                        let index = slot(t);
                        if self.ola_tag[index] != Some(t) {
                            self.ola_output[index] = 0.0;
                            self.ola_weights[index] = 0.0;
                            self.ola_q_sum[index] = 0.0;
                            self.ola_tag[index] = Some(t);
                        }
                        let add_s = sample * window;
                        let add_w = window;
                        let add_q = q_for_grain * window;
                        let new_s = self.ola_output[index] + add_s;
                        let new_w = self.ola_weights[index] + add_w;
                        let new_q = self.ola_q_sum[index] + add_q;
                        // Guard finite+finite overflow before mutating the slot.
                        if new_s.is_finite() && new_w.is_finite() && new_q.is_finite() {
                            self.ola_output[index] = new_s;
                            self.ola_weights[index] = new_w;
                            self.ola_q_sum[index] = new_q;
                        }
                    }
                }
            }
            if t == last || t == u64::MAX {
                break;
            }
            t += 1;
        }
    }

    pub(crate) fn pop_output(&mut self, output_time_high: u64, pitch_ratio: f64) -> f64 {
        let dry = self.dry_sample(output_time_high);

        // Reject backward / repeated pops before touching any OLA slot.
        // Also rejects a second pop at u64::MAX so decay is not reapplied.
        if let Some(last) = self.last_emitted {
            if output_time_high <= last {
                return dry;
            }
        }

        let index = slot(output_time_high);
        let (wet_acc, weight, q_sum, tag_ok) = match self.ola_tag[index] {
            Some(tag) if tag == output_time_high => {
                let wet_acc = self.ola_output[index];
                let weight = self.ola_weights[index];
                let q_sum = self.ola_q_sum[index];
                // Consume this destination's accumulator.
                self.ola_output[index] = 0.0;
                self.ola_weights[index] = 0.0;
                self.ola_q_sum[index] = 0.0;
                self.ola_tag[index] = None;
                (wet_acc, weight, q_sum, true)
            }
            Some(tag) if tag > output_time_high => {
                // Future wet shares this ring slot (modulo alias): leave it intact.
                (0.0, 0.0, 0.0, false)
            }
            Some(_) => {
                // Stale past wet — drop so it cannot revive after a wrap.
                self.ola_output[index] = 0.0;
                self.ola_weights[index] = 0.0;
                self.ola_q_sum[index] = 0.0;
                self.ola_tag[index] = None;
                (0.0, 0.0, 0.0, false)
            }
            None => (0.0, 0.0, 0.0, false),
        };

        self.last_emitted = Some(output_time_high);

        if !pitch_ratio.is_finite() || pitch_ratio <= 0.0 {
            return dry;
        }
        if (pitch_ratio - 1.0).abs() < UNITY_EPS {
            return dry;
        }
        if weight <= WEIGHT_EPS || !tag_ok {
            return dry;
        }

        let wet = wet_acc / weight;
        if !wet.is_finite() {
            return dry;
        }
        // Per-slot q with a soft coverage envelope so truncated grains fade to dry.
        let q = (q_sum / weight).clamp(0.0, 1.0);
        let coverage = (weight / (weight + COVERAGE_SOFT)).clamp(0.0, 1.0);
        let mix = q * coverage;
        let out = dry * (1.0 - mix) + wet * mix;
        if out.is_finite() {
            out
        } else {
            dry
        }
    }

    pub(crate) fn latest_periodicity(&self) -> f64 {
        self.smoothed_q_high.clamp(0.0, 1.0)
    }

    pub(crate) fn fixed_delay_high(&self) -> usize {
        self.fixed_delay_high
    }

    pub(crate) fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub(crate) fn reset(&mut self) {
        self.input_high.fill(0.0);
        self.input_tag.fill(None);
        self.ola_output.fill(0.0);
        self.ola_weights.fill(0.0);
        self.ola_q_sum.fill(0.0);
        self.ola_tag.fill(None);
        self.smoothed_q_high = 0.0;
        self.last_q_source_time = None;
        self.last_q_source_key = None;
        self.last_emitted = None;
        self.latest_input_time_high = None;
    }

    /// Test/inspection helper: OLA tag and weight at an absolute output time.
    #[cfg(test)]
    pub(super) fn ola_state_at(&self, output_time_high: u64) -> (Option<u64>, f64) {
        let index = slot(output_time_high);
        (self.ola_tag[index], self.ola_weights[index])
    }

    fn next_writable(&self) -> u64 {
        match self.last_emitted {
            Some(t) => t.saturating_add(1),
            None => 0,
        }
    }

    fn mark_is_valid(&self, mark: &HighBandSyncMark) -> bool {
        if !mark.source_time_high.is_finite()
            || !mark.output_time_high.is_finite()
            || !mark.source_period_high.is_finite()
            || !mark.synthesis_period_high.is_finite()
            || !mark.pitch_ratio.is_finite()
            || !mark.voicing_confidence.is_finite()
        {
            return false;
        }
        if mark.source_time_high < 0.0 || mark.output_time_high < 0.0 {
            return false;
        }
        if !(0.0..=1.0).contains(&mark.voicing_confidence) {
            return false;
        }
        if quantize_nonneg_time(mark.source_time_high).is_none()
            || quantize_nonneg_time(mark.output_time_high).is_none()
        {
            return false;
        }
        let (min_period, max_period) = period_bounds(self.sample_rate);
        if mark.source_period_high < min_period || mark.source_period_high > max_period {
            return false;
        }
        if mark.synthesis_period_high < min_period * 0.4
            || mark.synthesis_period_high > max_period * 2.5
        {
            return false;
        }
        if mark.pitch_ratio < MIN_PITCH_RATIO || mark.pitch_ratio > MAX_PITCH_RATIO {
            return false;
        }
        let expected = mark.source_period_high / mark.pitch_ratio;
        let denom = expected.abs().max(1e-12);
        if (mark.synthesis_period_high - expected).abs() / denom > SYNTH_PERIOD_TOL {
            return false;
        }
        true
    }

    fn dry_sample(&self, output_time_high: u64) -> f64 {
        let delay = self.fixed_delay_high as u64;
        if output_time_high < delay {
            return 0.0;
        }
        let src = output_time_high - delay;
        if self.resident(src) {
            self.input_high[slot(src)]
        } else {
            0.0
        }
    }

    #[inline]
    fn resident(&self, time: u64) -> bool {
        let Some(latest) = self.latest_input_time_high else {
            return false;
        };
        // Forward jumps expire anything older than one ring behind the high-water mark.
        if latest.saturating_sub(time) >= RING as u64 {
            return false;
        }
        self.input_tag[slot(time)] == Some(time)
    }

    fn estimate_periodicity(
        &self,
        source_time: f64,
        period: f64,
        watermark: u64,
        voicing: f64,
    ) -> f64 {
        let voicing = if voicing.is_finite() {
            voicing.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if voicing <= 0.0 || period < 2.0 {
            return 0.0;
        }
        let Some(source_floor) = floor_nonneg_time(source_time) else {
            return 0.0;
        };
        if source_floor > watermark {
            return 0.0;
        }

        let (min_period, max_period) = period_bounds(self.sample_rate);
        if period < min_period || period > max_period {
            return 0.0;
        }

        // Exact u64 residency / watermark bounds; fractional lag via
        // integer-relative reads so precision survives large representable ticks.
        let lag_int = period.floor() as u64;
        let lag_frac = period - lag_int as f64;
        let (lag_floor, frac) = if lag_frac == 0.0 {
            (lag_int, 0.0)
        } else {
            (lag_int + 1, 1.0 - lag_frac)
        };
        let half_u = ((CORR_FRAC * period).max(4.0)).floor() as u64;
        let t1_end = source_floor.min(watermark);
        let t1_start = t1_end.saturating_sub(half_u);
        if t1_end.saturating_sub(t1_start) < 2 {
            return 0.0;
        }
        let Some(earliest_floor) = t1_start.checked_sub(lag_floor) else {
            return 0.0;
        };
        if t1_end.saturating_sub(earliest_floor) >= RING as u64 {
            return 0.0;
        }

        let steps = (t1_end - t1_start) as usize;
        if steps < 2 || steps > max_period.ceil() as usize {
            return 0.0;
        }

        let mut max_abs: f64 = 0.0;
        let mut ok = true;
        let mut xs = [0.0_f64; 2048];
        let mut ys = [0.0_f64; 2048];
        let steps = steps.min(xs.len());
        for i in 0..steps {
            let t1 = t1_start + i as u64;
            if t1 > watermark || !self.resident(t1) {
                ok = false;
                break;
            }
            let x = self.input_high[slot(t1)];
            let Some(y) = self.read_resident_sample_relative(t1 - lag_floor, frac, watermark)
            else {
                ok = false;
                break;
            };
            xs[i] = x;
            ys[i] = y;
            max_abs = max_abs.max(x.abs()).max(y.abs());
        }
        if !ok || max_abs <= ENERGY_EPS {
            return 0.0;
        }

        let inv = 1.0 / max_abs;
        let mut sum_xy = 0.0;
        let mut sum_xx = 0.0;
        let mut sum_yy = 0.0;
        for i in 0..steps {
            let x = xs[i] * inv;
            let y = ys[i] * inv;
            sum_xy += x * y;
            sum_xx += x * x;
            sum_yy += y * y;
        }
        let denom = (sum_xx * sum_yy).sqrt();
        if !denom.is_finite() || denom <= ENERGY_EPS {
            return 0.0;
        }
        let corr = (sum_xy / denom).clamp(0.0, 1.0);
        if !corr.is_finite() {
            return 0.0;
        }
        corr * voicing
    }

    fn read_resident_sample_relative(&self, base: u64, frac: f64, watermark: u64) -> Option<f64> {
        debug_assert!((0.0..1.0).contains(&frac));
        if base > watermark || !self.resident(base) {
            return None;
        }
        let a = self.input_high[slot(base)];
        if frac == 0.0 {
            return Some(a);
        }
        let next = base.checked_add(1)?;
        if next > watermark || !self.resident(next) {
            return None;
        }
        let b = self.input_high[slot(next)];
        lerp_safe(a, b, frac)
    }

    fn read_input_cubic(&self, position: f64, watermark: u64) -> Option<f64> {
        if !position.is_finite() || position < 0.0 {
            return None;
        }
        let base = floor_nonneg_time(position)?;
        let frac = position - base as f64;
        if frac == 0.0 || base < 1 {
            return self.read_resident_sample_relative(base, frac, watermark);
        }
        let i_m1 = base - 1;
        let i_0 = base;
        let i_1 = base.checked_add(1)?;
        let i_2 = base.checked_add(2)?;
        if i_2 > watermark
            || !self.resident(i_m1)
            || !self.resident(i_0)
            || !self.resident(i_1)
            || !self.resident(i_2)
        {
            return self.read_resident_sample_relative(base, frac, watermark);
        }
        let a = self.input_high[slot(i_m1)];
        let b = self.input_high[slot(i_0)];
        let c = self.input_high[slot(i_1)];
        let d = self.input_high[slot(i_2)];
        let scale = a.abs().max(b.abs()).max(c.abs()).max(d.abs());
        if scale <= ENERGY_EPS {
            return Some(0.0);
        }
        let an = a / scale;
        let bn = b / scale;
        let cn = c / scale;
        let dn = d / scale;
        // Catmull-Rom / cubic Hermite on normalized taps, then rescale.
        let c0 = cn - an;
        let c1 = 2.0 * an - 5.0 * bn + 4.0 * cn - dn;
        let c2 = 3.0 * (bn - cn) + dn - an;
        let yn = bn + 0.5 * frac * (c0 + frac * (c1 + frac * c2));
        let y = yn * scale;
        if y.is_finite() {
            Some(y)
        } else {
            None
        }
    }
}

/// Asymmetric grain flanks with positive OLA overlap across synthesis spacing.
fn grain_flanks(source_period: f64, synth_period: f64) -> (f64, f64) {
    let right = RIGHT_FRAC * source_period;
    // Cover at least one synthesis period on the past side so adjacent grains
    // overlap with positive raised-cosine weight (not merely touch at zero).
    let left = synth_period.max(LEFT_FRAC * source_period);
    (left, right)
}

fn lerp_safe(a: f64, b: f64, frac: f64) -> Option<f64> {
    let scale = a.abs().max(b.abs());
    if scale <= ENERGY_EPS {
        return Some(0.0);
    }
    let an = a / scale;
    let bn = b / scale;
    let y = (an + frac * (bn - an)) * scale;
    if y.is_finite() {
        Some(y)
    } else {
        None
    }
}

fn smooth_q(previous: f64, instant: f64) -> f64 {
    let alpha = if instant < previous {
        Q_SMOOTH_DOWN
    } else {
        Q_SMOOTH_UP
    };
    let out = alpha * previous + (1.0 - alpha) * instant;
    if out.is_finite() {
        out.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn period_bounds(sample_rate: u32) -> (f64, f64) {
    let sr = sample_rate as f64;
    (sr / (MAX_F0_HZ * 1.05), sr / (MIN_F0_HZ * 0.95))
}

#[inline]
fn slot(time: u64) -> usize {
    (time as usize) & RING_MASK
}

fn quantize_nonneg_time(time: f64) -> Option<u64> {
    if !time.is_finite() || time < 0.0 {
        return None;
    }
    // Integers in [0, 2^53] are exact in f64; reject anything beyond.
    if time > MAX_EXACT_F64_INT as f64 {
        return None;
    }
    Some(time.round() as u64)
}

fn floor_nonneg_time(time: f64) -> Option<u64> {
    if !time.is_finite() || time < 0.0 {
        return None;
    }
    if time > MAX_EXACT_F64_INT as f64 {
        return None;
    }
    Some(time.floor() as u64)
}

fn ceil_nonneg_time(time: f64) -> Option<u64> {
    if !time.is_finite() || time < 0.0 {
        return None;
    }
    let c = time.ceil();
    if c > MAX_EXACT_F64_INT as f64 {
        return None;
    }
    Some(c as u64)
}

fn ring_f64(value: f64) -> Box<[f64; RING]> {
    match vec![value; RING].into_boxed_slice().try_into() {
        Ok(buf) => buf,
        Err(_) => panic!("high-band ring size must match its allocation"),
    }
}

fn ring_option_u64() -> Box<[Option<u64>; RING]> {
    match vec![None; RING].into_boxed_slice().try_into() {
        Ok(buf) => buf,
        Err(_) => panic!("high-band ring size must match its allocation"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: u32 = 48_000;
    const DELAY: usize = 256;
    /// Fixed delay large enough for ±6 st grain flanks (T≈320, left≈synth).
    const STREAM_DELAY: usize = 512;
    const SENTINEL: f64 = 12345.6789;
    const STEADY_START: usize = STREAM_DELAY + 3500;
    const STEADY_LEN: usize = 4096;

    fn processor() -> HighBandProcessor {
        HighBandProcessor::new(SR, DELAY).expect("valid construction")
    }

    fn processor_delay(delay: usize) -> HighBandProcessor {
        HighBandProcessor::new(SR, delay).expect("valid construction")
    }

    fn processor_at(sample_rate: u32, delay: usize) -> HighBandProcessor {
        HighBandProcessor::new(sample_rate, delay).expect("valid construction")
    }

    fn push_range(dsp: &mut HighBandProcessor, start: u64, samples: &[f64]) {
        for (i, &s) in samples.iter().enumerate() {
            dsp.push_input(start + i as u64, s);
        }
    }

    fn lcg(state: &mut u64) -> f64 {
        *state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((*state >> 33) as f64 / (1u64 << 31) as f64) * 2.0 - 1.0
    }

    fn highpass_noise(n: usize, seed: u64) -> Vec<f64> {
        let mut state = seed;
        let mut prev: f64 = 0.0;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let x = lcg(&mut state);
            out.push(x - prev);
            prev = x;
        }
        out
    }

    fn harmonic_comb(n: usize, sr: f64, f0: f64, f_lo: f64, f_hi: f64) -> Vec<f64> {
        let mut out = vec![0.0; n];
        let mut h = 1usize;
        loop {
            let f = f0 * h as f64;
            if f > f_hi {
                break;
            }
            if f >= f_lo {
                let w = std::f64::consts::TAU * f / sr;
                for (i, sample) in out.iter_mut().enumerate() {
                    *sample += (w * i as f64).sin();
                }
            }
            h += 1;
        }
        out
    }

    fn harmonic_band_power(sig: &[f64], sr: f64, f0: f64, f_lo: f64, f_hi: f64) -> f64 {
        let mut power = 0.0;
        let mut h = 1usize;
        loop {
            let f = f0 * h as f64;
            if f > f_hi {
                break;
            }
            if f >= f_lo {
                let w = std::f64::consts::TAU * f / sr;
                let mut re = 0.0;
                let mut im = 0.0;
                for (i, &x) in sig.iter().enumerate() {
                    let phase = w * i as f64;
                    re += x * phase.cos();
                    im += x * phase.sin();
                }
                power += re * re + im * im;
            }
            h += 1;
        }
        power
    }

    fn make_mark(
        source: f64,
        output: f64,
        source_period: f64,
        pitch_ratio: f64,
        voicing: f64,
    ) -> HighBandSyncMark {
        HighBandSyncMark {
            source_time_high: source,
            output_time_high: output,
            source_period_high: source_period,
            synthesis_period_high: source_period / pitch_ratio,
            pitch_ratio,
            voicing_confidence: voicing,
        }
    }

    /// Deterministic readiness: source causal AND output-left deadline reached.
    fn mark_deadline_ready(
        t: f64,
        source: f64,
        output: f64,
        source_period: f64,
        synth_period: f64,
    ) -> bool {
        let (left, right) = grain_flanks(source_period, synth_period);
        source + right <= t && output - left <= t
    }

    fn source_on_synthesis_clock(start: f64, index: u64, period: f64, ratio: f64) -> f64 {
        start + (index as f64 / ratio).floor() * period
    }

    /// Real-time streaming with an independent synthesis clock.
    ///
    /// Source GCIs advance at `source_period`. Synthesis marks advance at
    /// `synth_period`. Analysis index `floor(synth_idx / pitch_ratio)` reuses
    /// GCIs when shifting up and skips them when shifting down.
    fn stream_pitch_shift(
        sample_rate: u32,
        pitch_ratio: f64,
        n: usize,
        f0: f64,
    ) -> (Vec<f64>, f64, f64) {
        let mut dsp = processor_at(sample_rate, STREAM_DELAY);
        let sr = sample_rate as f64;
        let delay = STREAM_DELAY as f64;
        let source_period = sr / f0;
        let synth_period = source_period / pitch_ratio;
        let comb = harmonic_comb(n, sr, f0, 8_000.0, 16_000.0);
        let mut output = Vec::with_capacity(n);
        let start_source = source_period * 3.0;
        let mut next_output = delay + start_source;
        let mut synth_idx = 0u64;
        let mut min_q: f64 = 1.0;
        let mut covered = 0;
        assert!(n >= STEADY_START + STEADY_LEN);

        for t in 0..n as u64 {
            dsp.push_input(t, comb[t as usize]);
            loop {
                let source =
                    source_on_synthesis_clock(start_source, synth_idx, source_period, pitch_ratio);
                let ready =
                    mark_deadline_ready(t as f64, source, next_output, source_period, synth_period);
                if !ready {
                    break;
                }
                dsp.schedule_mark(
                    make_mark(source, next_output, source_period, pitch_ratio, 1.0),
                    t,
                );
                next_output += synth_period;
                synth_idx += 1;
            }
            if (STEADY_START..STEADY_START + STEADY_LEN).contains(&(t as usize)) {
                let (tag, weight) = dsp.ola_state_at(t);
                if tag == Some(t) && weight > WEIGHT_EPS {
                    let q = dsp.ola_q_sum[slot(t)] / weight;
                    min_q = min_q.min(q);
                    covered += 1;
                }
            }
            output.push(dsp.pop_output(t, pitch_ratio));
        }
        (output, min_q, covered as f64 / STEADY_LEN as f64)
    }

    fn run_partitioned(
        input: &[f64],
        period: f64,
        ratio: f64,
        schedule_block: usize,
        pop_block: usize,
    ) -> (Vec<f64>, f64, f64) {
        // Leave enough lookahead for a full downshift flank at every synthesis tick.
        let delay = STREAM_DELAY + 64;
        let mut dsp = processor_delay(delay);
        let n = input.len();
        let mut output = vec![0.0; n];
        let synth = period / ratio;
        let start_source = period * 2.0;
        let mut next_output = delay as f64 + start_source;
        let mut synth_idx = 0;
        let (left, _) = grain_flanks(period, synth);
        let mut t_in = 0usize;
        let mut t_out = 0usize;
        let mut max_q: f64 = 0.0;
        let mut wet_energy = 0.0;

        // (a) Chunked ingestion + scheduling + pop up to ingested cursor.
        while t_in < n {
            let in_end = (t_in + schedule_block).min(n);
            while t_in < in_end {
                dsp.push_input(t_in as u64, input[t_in]);
                loop {
                    let source = source_on_synthesis_clock(start_source, synth_idx, period, ratio);
                    if !mark_deadline_ready(t_in as f64, source, next_output, period, synth) {
                        break;
                    }
                    assert_eq!(t_in as f64, (next_output - left).ceil());
                    dsp.schedule_mark(
                        make_mark(source, next_output, period, ratio, 1.0),
                        t_in as u64,
                    );
                    synth_idx += 1;
                    next_output += synth;
                }
                max_q = max_q.max(dsp.latest_periodicity());
                t_in += 1;
            }
            let out_end = (t_out + pop_block).min(t_in);
            while t_out < out_end {
                let y = dsp.pop_output(t_out as u64, ratio);
                if t_out >= delay + 1000 && t_out + 500 < n {
                    let dry = input[t_out - delay];
                    wet_energy += (y - dry) * (y - dry);
                }
                output[t_out] = y;
                t_out += 1;
            }
        }

        // (b) Bounded final drain of any remaining outputs.
        while t_out < n {
            let y = dsp.pop_output(t_out as u64, ratio);
            if t_out >= delay + 1000 && t_out + 500 < n {
                let dry = input[t_out - delay];
                wet_energy += (y - dry) * (y - dry);
            }
            output[t_out] = y;
            t_out += 1;
        }
        (output, max_q, wet_energy)
    }

    #[test]
    fn unity_transparency() {
        let mut dsp = processor();
        let n = 2048usize;
        let mut state = 0xC0FFEEu64;
        let input: Vec<f64> = (0..n).map(|_| lcg(&mut state)).collect();
        push_range(&mut dsp, 0, &input);

        let period = 320.0;
        for k in 0..4 {
            let source = period + k as f64 * period;
            let output = DELAY as f64 + source;
            dsp.schedule_mark(make_mark(source, output, period, 1.0, 1.0), (n - 1) as u64);
        }

        for t in 0..n as u64 {
            let out = dsp.pop_output(t, 1.0);
            let expected = if t >= DELAY as u64 {
                input[(t - DELAY as u64) as usize]
            } else {
                0.0
            };
            assert!(
                (out - expected).abs() < 1e-12,
                "unity mismatch at t={t}: out={out} expected={expected}"
            );
        }
    }

    #[test]
    fn unity_exact_bits_across_ring_wrap() {
        let mut dsp = processor();
        let n = RING + 2048;
        let mut state = 0xABCDu64;
        let mut input = Vec::with_capacity(n);
        for t in 0..n as u64 {
            let s = lcg(&mut state);
            input.push(s);
            dsp.push_input(t, s);
            let out = dsp.pop_output(t, 1.0);
            let expected = if t >= DELAY as u64 {
                input[(t - DELAY as u64) as usize]
            } else {
                0.0
            };
            assert_eq!(
                out.to_bits(),
                expected.to_bits(),
                "unity bit mismatch at t={t}"
            );
        }
    }

    #[test]
    fn shared_lowband_mark_provenance_and_fixed_delay() {
        let alignment = 0.37;
        let gci_low = 1200.25_f64;
        let period_low = 160.5_f64;
        let synth_low = 1100.75_f64;

        let source_high = HighBandProcessor::low_to_high_time(gci_low, alignment);
        let period_high = 2.0 * period_low;
        // Independently derived full-rate destination (delay applied exactly once).
        let expected_dest = 2.0 * synth_low + alignment + STREAM_DELAY as f64;
        assert!(
            (expected_dest
                - (HighBandProcessor::low_to_high_time(synth_low, alignment)
                    + STREAM_DELAY as f64))
                .abs()
                < 1e-12
        );
        assert!((source_high - (2.0 * gci_low + alignment)).abs() < 1e-15);
        assert!((period_high - 321.0).abs() < 1e-12);

        let ratio = 1.2;
        let f0 = SR as f64 / period_high;
        let n = (expected_dest.ceil() as u64 + 4096).max(source_high.ceil() as u64 + 4096) as usize;
        let comb = harmonic_comb(n, SR as f64, f0, 8_000.0, 16_000.0);

        let mut wet_dsp = processor_delay(STREAM_DELAY);
        let mut dry_dsp = processor_delay(STREAM_DELAY);
        let synth = period_high / ratio;
        let mut next_source = period_high * 3.0;
        let mut next_output = STREAM_DELAY as f64 + next_source;
        let mut scheduled_anchor = false;

        for t in 0..n as u64 {
            wet_dsp.push_input(t, comb[t as usize]);
            dry_dsp.push_input(t, comb[t as usize]);
            while next_source + 1.0 < source_high
                && mark_deadline_ready(t as f64, next_source, next_output, period_high, synth)
            {
                wet_dsp.schedule_mark(
                    make_mark(next_source, next_output, period_high, ratio, 1.0),
                    t,
                );
                next_source += period_high;
                next_output += synth;
            }
            if !scheduled_anchor
                && mark_deadline_ready(t as f64, source_high, expected_dest, period_high, synth)
            {
                wet_dsp.schedule_mark(
                    make_mark(source_high, expected_dest, period_high, ratio, 1.0),
                    t,
                );
                scheduled_anchor = true;
            }
        }
        assert!(scheduled_anchor, "anchor mark must become causally ready");
        assert!(
            wet_dsp.latest_periodicity() > 0.5,
            "provenance setup needs active periodicity"
        );

        let dest_i = expected_dest.round() as u64;
        let win = 8u64;
        let mut wet_anchor = 0.0;
        let mut dry_anchor = 0.0;
        for t in 0..n as u64 {
            let y_wet = wet_dsp.pop_output(t, ratio);
            let y_dry = dry_dsp.pop_output(t, 1.0);
            if t.abs_diff(dest_i) <= win {
                wet_anchor += (y_wet - y_dry) * (y_wet - y_dry);
                dry_anchor += y_dry * y_dry;
            }
        }
        assert!(
            wet_anchor > 1e-4,
            "expected wet energy in ±{win} around dest {dest_i}"
        );
        assert!(
            wet_anchor > dry_anchor * 1e-6,
            "wet anchor should differ from dry-only baseline"
        );

        // Fixed delay alone: dry impulse appears exactly once at src + DELAY.
        let mut dsp2 = processor();
        let impulse_at = 500u64;
        for t in 0..2000u64 {
            dsp2.push_input(t, if t == impulse_at { 0.75 } else { 0.0 });
        }
        let out_at = impulse_at + DELAY as u64;
        for t in 0..2000u64 {
            let y = dsp2.pop_output(t, 1.0);
            if t == out_at {
                assert_eq!(y.to_bits(), 0.75_f64.to_bits());
            } else if t >= DELAY as u64 {
                assert_eq!(y, 0.0);
            }
        }
    }

    #[test]
    fn aperiodic_fricative_noise_preservation() {
        let delay = STREAM_DELAY;
        let mut dsp = processor_delay(delay);
        let n = 12_000usize;
        let period = 320.0;
        let ratio = 2.0_f64.sqrt();
        let synth = period / ratio;
        let voiced_end = 5_000usize;
        let mut input = harmonic_comb(voiced_end, SR as f64, 150.0, 8_000.0, 16_000.0);
        input.extend(highpass_noise(n - voiced_end, 0x5EED_u64));

        let start_source = period * 2.0;
        let mut next_output = delay as f64 + start_source;
        let mut synth_idx = 0;
        let mut prev: f64 = 0.0;
        let mut max_abs: f64 = 0.0;
        let mut fric_in = 0.0;
        let mut fric_out = 0.0;
        let mut voiced_q_max: f64 = 0.0;
        let mut fric_q_max: f64 = 0.0;
        let obs0 = delay + voiced_end + 1700;
        let obs1 = delay + voiced_end + 3500;

        for t in 0..n as u64 {
            dsp.push_input(t, input[t as usize]);
            loop {
                let source = source_on_synthesis_clock(start_source, synth_idx, period, ratio);
                if !mark_deadline_ready(t as f64, source, next_output, period, synth) {
                    break;
                }
                let voicing = if source < voiced_end as f64 {
                    1.0
                } else {
                    0.05
                };
                dsp.schedule_mark(make_mark(source, next_output, period, ratio, voicing), t);
                synth_idx += 1;
                next_output += synth;
            }
            let q = dsp.latest_periodicity();
            if (t as usize) > 1500 && (t as usize) < voiced_end - 200 {
                voiced_q_max = voiced_q_max.max(q);
            }
            let observing = (obs0..obs1).contains(&(t as usize));
            if observing {
                let (tag, weight) = dsp.ola_state_at(t);
                assert_eq!(tag, Some(t));
                assert!(
                    weight > WEIGHT_EPS,
                    "missing noise-window wet weight at {t}"
                );
                fric_q_max = fric_q_max.max(dsp.ola_q_sum[slot(t)] / weight);
            }
            let out = dsp.pop_output(t, ratio);
            assert!(out.is_finite(), "NaN/Inf at t={t}");
            max_abs = max_abs.max(out.abs());
            if observing {
                let dry = input[(t - delay as u64) as usize];
                fric_in += dry * dry;
                fric_out += out * out;
                if dry.abs() > 0.05 {
                    assert!(
                        out.abs() > 1e-6 || prev.abs() > 1e-6,
                        "silence dropout near energetic noise at t={t}"
                    );
                }
            }
            prev = out;
        }

        assert!(
            voiced_q_max > 0.7,
            "voiced lead-in periodicity too low: {voiced_q_max}"
        );
        assert!(
            fric_q_max < 0.25,
            "fricative periodicity too high: {fric_q_max}"
        );
        assert!(dsp.latest_periodicity() < 0.25);
        assert!(max_abs.is_finite() && max_abs < 100.0);
        assert!(fric_in > 0.0);
        let late_ratio = fric_out / fric_in;
        assert!(
            (0.95..=1.05).contains(&late_ratio),
            "fricative energy ratio out of band: {late_ratio}"
        );
    }

    #[test]
    fn harmonic_highband_pitch_shifting_realtime_pm6() {
        let n = 16_000usize;
        let f0 = 150.0;
        let up = 2.0_f64.sqrt();
        let down = 1.0 / up;

        for &sr in &[48_000u32, 44_100u32] {
            for &ratio in &[up, down] {
                let (output, min_q, coverage) = stream_pitch_shift(sr, ratio, n, f0);
                assert!(
                    min_q > 0.85,
                    "sr={sr} ratio={ratio}: steady-state periodicity too low ({min_q})"
                );
                assert!(
                    coverage > 0.95,
                    "sr={sr} ratio={ratio}: wet coverage too low ({coverage})"
                );
                let mut max_abs: f64 = 0.0;
                for &y in &output {
                    assert!(y.is_finite());
                    max_abs = max_abs.max(y.abs());
                }
                assert!(max_abs > 0.0 && max_abs < 1.0e3);

                let seg = &output[STEADY_START..STEADY_START + STEADY_LEN];
                let sr_f = sr as f64;
                let target_f0 = f0 * ratio;
                let f_lo = if sr == 44_100 { 7_000.0 } else { 8_000.0 };
                let target_power = harmonic_band_power(seg, sr_f, target_f0, f_lo, 16_000.0);
                let residual_power = harmonic_band_power(seg, sr_f, f0, f_lo, 16_000.0);
                assert!(
                    target_power > residual_power * 1.5,
                    "sr={sr} ratio={ratio}: target {target_power} vs residual {residual_power}"
                );
            }
        }
    }

    #[test]
    fn schedule_pop_block_partition_invariance() {
        let n = 8000usize;
        let period = 320.0;
        let input = harmonic_comb(n, SR as f64, 150.0, 8_000.0, 16_000.0);
        for ratio in [1.25, 2.0_f64.sqrt(), 1.0 / 2.0_f64.sqrt()] {
            let (reference, reference_q, reference_wet) =
                run_partitioned(&input, period, ratio, 1, 1);
            assert!(
                reference_wet > 1e-6,
                "ratio={ratio}: wet coverage at block 1"
            );
            for block in [7, 64, 512] {
                let (output, q, wet) = run_partitioned(&input, period, ratio, block, block);
                assert!(wet > 1e-6, "ratio={ratio}: wet coverage at block {block}");
                assert_eq!(q.to_bits(), reference_q.to_bits());
                for (t, (&actual, &expected)) in output.iter().zip(&reference).enumerate() {
                    assert_eq!(
                        actual.to_bits(),
                        expected.to_bits(),
                        "ratio={ratio} partition 1 vs {block} at {t}"
                    );
                }
            }
        }
    }

    #[test]
    fn intentional_downshift_skip_preserves_q_missing_gci_decays() {
        let period = 320.0;
        let ratio = 1.0 / 2.0_f64.sqrt();
        let synth = period / ratio;
        let mut dsp = processor_delay(STREAM_DELAY);
        let n = 6000u64;
        let comb = harmonic_comb(n as usize, SR as f64, SR as f64 / period, 8_000.0, 16_000.0);
        let mut source = period * 3.0;
        let mut output = STREAM_DELAY as f64 + source;
        for t in 0..n {
            dsp.push_input(t, comb[t as usize]);
            // Intentional skip: advance source by ~2 periods between marks.
            while mark_deadline_ready(t as f64, source, output, period, synth) {
                dsp.schedule_mark(make_mark(source, output, period, ratio, 1.0), t);
                source += 2.0 * period;
                output += synth;
            }
            let _ = dsp.pop_output(t, ratio);
        }
        assert!(
            dsp.latest_periodicity() > 0.7,
            "downshift skip must not false-decay q: {}",
            dsp.latest_periodicity()
        );

        // Both streams receive the same resident comb and end on the same voiced GCI.
        let mut gap = processor_delay(STREAM_DELAY);
        let mut control = processor_delay(STREAM_DELAY);
        let period_ticks = period as usize;
        let last_warm = 14;
        let final_gci = last_warm + 4;
        let input = harmonic_comb(
            (final_gci + 1) * period_ticks,
            SR as f64,
            SR as f64 / period,
            8_000.0,
            16_000.0,
        );
        let mut q_before = 0.0;
        for (t, sample) in input.into_iter().enumerate() {
            gap.push_input(t as u64, sample);
            control.push_input(t as u64, sample);
            if t < 3 * period_ticks || !t.is_multiple_of(period_ticks) {
                continue;
            }
            let gci = t / period_ticks;
            let mark = make_mark(t as f64, (t + STREAM_DELAY) as f64, period, 1.0, 1.0);
            control.schedule_mark(mark, t as u64);
            if gci <= last_warm || gci == final_gci {
                gap.schedule_mark(mark, t as u64);
            }
            if gci == last_warm {
                q_before = gap.latest_periodicity();
                assert!(q_before > 0.75, "warm-up periodicity too low: {q_before}");
            }
        }
        let q_control = control.latest_periodicity();
        let q_after = gap.latest_periodicity();
        assert!(
            q_control > 0.95 && q_after > 0.25 && q_after < q_before && q_after < 0.5 * q_control,
            "missing GCI gap must decay q: before={q_before} after={q_after} ctrl={q_control}"
        );
    }

    #[test]
    fn fractional_period_correlation_regression() {
        let period = 321.37;
        let f0 = SR as f64 / period;
        let n = 9000usize;
        let ratio = 1.15;
        let (output, min_q, coverage) = stream_pitch_shift(SR, ratio, n, f0);
        assert!(min_q > 0.7, "fractional period q too low: {min_q}");
        assert!(coverage > 0.95);
        assert!(output.iter().all(|y| y.is_finite()));

        // Fractional-lag correlation must beat an integer-rounded-lag baseline.
        let mut frac_dsp = processor_delay(STREAM_DELAY);
        let mut int_dsp = processor_delay(STREAM_DELAY);
        let comb = harmonic_comb(n, SR as f64, f0, 8_000.0, 16_000.0);
        let int_period = period.round();
        let mut source = period * 4.0;
        for t in 0..n as u64 {
            frac_dsp.push_input(t, comb[t as usize]);
            int_dsp.push_input(t, comb[t as usize]);
            if source + RIGHT_FRAC * period <= t as f64 && source < n as f64 - period {
                frac_dsp.schedule_mark(
                    make_mark(source, STREAM_DELAY as f64 + source, period, 1.0, 1.0),
                    t,
                );
                int_dsp.schedule_mark(
                    make_mark(source, STREAM_DELAY as f64 + source, int_period, 1.0, 1.0),
                    t,
                );
                source += period;
            }
            let _ = frac_dsp.pop_output(t, 1.0);
            let _ = int_dsp.pop_output(t, 1.0);
        }
        assert!(
            frac_dsp.latest_periodicity() > int_dsp.latest_periodicity(),
            "fractional lag q {} should beat rounded lag q {}",
            frac_dsp.latest_periodicity(),
            int_dsp.latest_periodicity()
        );
    }

    #[test]
    fn fractional_lag_preserves_precision_near_exact_tick_limit() {
        let period = 64.5;
        let samples = harmonic_comb(256, SR as f64, SR as f64 / period, 14_500.0, 16_000.0);
        let estimate = |start: u64, lag| {
            let mut dsp = processor();
            push_range(&mut dsp, start, &samples);
            let watermark = start + 255;
            dsp.estimate_periodicity(watermark as f64, lag, watermark, 1.0)
        };
        let small = estimate(0, period);
        let large = estimate(MAX_EXACT_F64_INT - 255, period);
        let rounded = estimate(0, period.round());
        assert!(small > 0.95 && small - rounded > 0.1);
        assert_eq!(large.to_bits(), small.to_bits());
    }

    #[test]
    fn grain_keeps_wet_coverage_at_exact_tick_limit() {
        let mut dsp = processor_delay(STREAM_DELAY);
        let destination = MAX_EXACT_F64_INT - 16;
        let ratio = 1.25;
        let _ = dsp.pop_output(destination - 257, ratio);
        for t in 0..1300 {
            dsp.push_input(t, 0.25);
        }
        let mark = make_mark(960.0, destination as f64, 320.0, ratio, 1.0);
        dsp.schedule_mark(mark, 1299);

        for t in [destination, MAX_EXACT_F64_INT] {
            let (tag, weight) = dsp.ola_state_at(t);
            assert_eq!(tag, Some(t));
            assert!(weight > WEIGHT_EPS);
            assert!(dsp.pop_output(t, ratio) > 0.0);
        }
        assert_eq!(dsp.ola_state_at(MAX_EXACT_F64_INT + 1), (None, 0.0));
    }

    #[test]
    fn strict_causality_sentinel_and_ring_wrap() {
        let n = 45_000;
        let period = 280.0;
        let ratio = 1.2;
        let delay = STREAM_DELAY;
        let mut input = harmonic_comb(n - 2048, SR as f64, SR as f64 / period, 8_000.0, 16_000.0);
        input.resize(n, 0.0);

        let source = RING as f64 + 4000.25;
        let destination = RING as f64 + 4500.5;
        let watermark = RING as u64 + 4002;
        let target = RING + 4502;
        assert!(watermark < destination.floor() as u64);
        assert_ne!(source, destination - delay as f64);
        // At target, the source coordinate is watermark - 0.25. Its fourth
        // cubic tap is watermark + 1, while both linear taps are causal.
        assert_eq!(
            source + (target as f64 - destination),
            watermark as f64 - 0.25
        );

        let run = |sentinel: bool, extra_lookahead: bool| {
            let mut dsp = processor_delay(delay);
            let mut output = Vec::with_capacity(n);
            for (t, &sample) in input.iter().enumerate() {
                let tick = t as u64;
                dsp.push_input(tick, sample);
                if tick == watermark {
                    let future = if sentinel { SENTINEL } else { input[t + 1] };
                    dsp.push_input(tick + 1, future);
                    dsp.schedule_mark(
                        make_mark(source, destination, period, ratio, 1.0),
                        tick + u64::from(extra_lookahead),
                    );
                    let (tag, weight) = dsp.ola_state_at(target as u64);
                    assert_eq!(tag, Some(target as u64));
                    assert!(weight > WEIGHT_EPS);
                }
                output.push(dsp.pop_output(tick, ratio));
            }
            output
        };

        let control = run(false, false);
        let blocked = run(true, false);
        let relaxed = run(true, true);
        let relaxed_control = run(false, true);
        let dry = input[target - delay];
        assert!((control[target] - dry).abs() > 1e-4);
        assert!((relaxed[target] - relaxed_control[target]).abs() > 10.0);
        for (&plain, &sentineled) in control.iter().zip(&blocked) {
            assert!(plain.is_finite());
            assert_eq!(plain.to_bits(), sentineled.to_bits());
        }
        assert!(control[n - 1024..].iter().all(|&sample| sample == 0.0));
    }

    #[test]
    fn backward_alias_preserves_live_wet_and_u64_max_exhaustion() {
        let mut dsp = processor_delay(STREAM_DELAY);
        let period = 320.0;
        let ratio = 1.5;
        let live_t = 20_000u64;
        let alias = live_t - RING as u64;
        let _ = dsp.pop_output(alias + 1, ratio);

        let source = 19_200u64;
        for t in (source - 640)..=(source + 100) {
            let phase = std::f64::consts::TAU * (t % 320) as f64 / period;
            dsp.push_input(t, phase.cos());
        }
        dsp.schedule_mark(
            make_mark(source as f64, live_t as f64, period, ratio, 1.0),
            source + 100,
        );

        let (tag_before, weight_before) = dsp.ola_state_at(live_t);
        assert_eq!(tag_before, Some(live_t));
        assert!(weight_before > WEIGHT_EPS);
        let _ = dsp.pop_output(alias, ratio);
        assert_eq!(dsp.last_emitted, Some(alias + 1));
        let (tag_after, weight_after) = dsp.ola_state_at(live_t);
        assert_eq!(tag_after, Some(live_t));
        assert_eq!(weight_after.to_bits(), weight_before.to_bits());
        assert!(dsp.pop_output(live_t, ratio) > 0.1);

        let mut edge = processor();
        let max = u64::MAX;
        let index = slot(max);
        edge.push_input(max - DELAY as u64, 0.25);
        let _ = edge.pop_output(max - 1, ratio);
        edge.ola_tag[index] = Some(max);
        edge.ola_output[index] = 0.75;
        edge.ola_weights[index] = 1.0;
        edge.ola_q_sum[index] = 1.0;
        assert!(edge.pop_output(max, ratio) > 0.5);
        assert_eq!(edge.ola_state_at(max), (None, 0.0));

        // Reseed the slot so an erroneous second consume would be observable.
        edge.ola_tag[index] = Some(max);
        edge.ola_output[index] = 0.5;
        edge.ola_weights[index] = 1.0;
        edge.ola_q_sum[index] = 1.0;
        assert_eq!(edge.pop_output(max, ratio).to_bits(), 0.25_f64.to_bits());
        assert_eq!(edge.ola_state_at(max), (Some(max), 1.0));
        assert_eq!(edge.ola_output[index].to_bits(), 0.5_f64.to_bits());
        assert_eq!(edge.ola_q_sum[index].to_bits(), 1.0_f64.to_bits());
    }

    #[test]
    fn residency_forward_jump_expiry_and_omitted_slots() {
        let mut dsp = processor();
        for t in 0..100u64 {
            dsp.push_input(t, 0.5);
        }
        // Late write rejected: dry path must keep the original 0.5, not 9.0.
        dsp.push_input(50, 9.0);
        for t in 0..(50 + DELAY as u64) {
            let _ = dsp.pop_output(t, 1.0);
        }
        let y = dsp.pop_output(50 + DELAY as u64, 1.0);
        assert_eq!(
            y.to_bits(),
            0.5_f64.to_bits(),
            "late write must not replace"
        );

        // Forward jump expires old / omitted slots under unity dry reads.
        let mut dsp2 = processor();
        for t in 0..300u64 {
            dsp2.push_input(t, 0.25);
        }
        let jumped = 300 + RING as u64;
        dsp2.push_input(jumped, 0.25);
        for t in 0..300u64 {
            let _ = dsp2.pop_output(t, 1.0);
        }
        let omitted = dsp2.pop_output(400 + DELAY as u64, 1.0);
        assert_eq!(omitted, 0.0, "omitted gap slot must be silence");
        for t in (400 + DELAY as u64 + 1)..(jumped + DELAY as u64) {
            let _ = dsp2.pop_output(t, 1.0);
        }
        let at_jump = dsp2.pop_output(jumped + DELAY as u64, 1.0);
        assert_eq!(at_jump.to_bits(), 0.25_f64.to_bits());

        // Follow one wet slot through source expiry and a never-written source.
        let mut wet = processor_delay(STREAM_DELAY);
        for t in 0..2000u64 {
            wet.push_input(t, 0.25);
        }
        let dest = STREAM_DELAY as u64 + 1500;
        let index = slot(dest);
        let mark = make_mark(900.0, dest as f64, 320.0, 1.2, 1.0);
        wet.schedule_mark(mark, 1999);
        let (tag, weight) = wet.ola_state_at(dest);
        let acc = wet.ola_output[index];
        let q_sum = wet.ola_q_sum[index];
        assert_eq!(tag, Some(dest));
        assert_eq!(weight.to_bits(), 1.0_f64.to_bits());
        assert_eq!(acc.to_bits(), 0.25_f64.to_bits());
        assert!(q_sum > 0.0);

        let jump = 2000 + RING as u64;
        wet.push_input(jump, 1.0);
        wet.push_input(jump + 10, 1.0);
        assert!(!wet.resident(900));
        assert!(!wet.resident(jump + 5));
        let omitted = make_mark((jump + 5) as f64, dest as f64, 320.0, 1.2, 1.0);
        for unavailable in [mark, omitted] {
            wet.schedule_mark(unavailable, jump + 10);
            let (tag_after, weight_after) = wet.ola_state_at(dest);
            assert_eq!(tag_after, Some(dest));
            assert_eq!(weight_after.to_bits(), weight.to_bits());
            assert_eq!(wet.ola_output[index].to_bits(), acc.to_bits());
            assert_eq!(wet.ola_q_sum[index].to_bits(), q_sum.to_bits());
        }
        let expected = acc * (q_sum * (1.0 / (1.0 + COVERAGE_SOFT)));
        assert_eq!(wet.pop_output(dest, 1.2).to_bits(), expected.to_bits());
    }

    #[test]
    fn watermark_above_f64_exact_int_no_sentinel_leak() {
        let watermark = MAX_EXACT_F64_INT + 3;
        let mut dsp = processor();
        dsp.push_input(watermark - 1, 0.25);
        dsp.push_input(watermark, 0.5);
        dsp.push_input(watermark + 1, SENTINEL);

        assert_eq!(
            dsp.read_resident_sample_relative(watermark - 1, 0.5, watermark),
            Some(0.375)
        );
        assert_eq!(
            dsp.read_resident_sample_relative(watermark, 0.0, watermark),
            Some(0.5)
        );
        assert_eq!(
            dsp.read_resident_sample_relative(watermark, 0.5, watermark),
            None
        );
        assert_eq!(
            dsp.read_resident_sample_relative(watermark + 1, 0.0, watermark),
            None
        );
        assert!(
            dsp.read_resident_sample_relative(watermark, 0.5, watermark + 1)
                .unwrap()
                > SENTINEL * 0.49
        );
    }

    #[test]
    fn overflow_safe_interpolation_large_samples() {
        let mut dsp = processor_delay(STREAM_DELAY);
        let big = f64::MAX * 0.75;
        for t in 0..2000u64 {
            dsp.push_input(t, big);
        }
        let period = 320.0;
        let dest = STREAM_DELAY as u64 + 900;
        let index = slot(dest);
        dsp.schedule_mark(make_mark(900.25, dest as f64, period, 1.15, 1.0), 1999);
        let (tag, weight) = dsp.ola_state_at(dest);
        let acc = dsp.ola_output[index];
        let q_sum = dsp.ola_q_sum[index];
        assert_eq!(tag, Some(dest));
        assert_eq!(weight.to_bits(), 1.0_f64.to_bits());
        assert_eq!(acc.to_bits(), big.to_bits());
        assert_eq!(dsp.read_input_cubic(905.5, 1999), Some(big));
        assert!((acc + big).is_infinite());

        dsp.schedule_mark(make_mark(905.5, dest as f64, period, 1.15, 1.0), 1999);
        let (tag_after, weight_after) = dsp.ola_state_at(dest);
        assert_eq!(tag_after, Some(dest));
        assert_eq!(weight_after.to_bits(), weight.to_bits());
        assert_eq!(dsp.ola_output[index].to_bits(), acc.to_bits());
        assert_eq!(dsp.ola_q_sum[index].to_bits(), q_sum.to_bits());
        assert!(dsp.pop_output(dest, 1.15).is_finite());
    }

    #[test]
    fn nonfinite_inputs_metadata_and_reset() {
        let mut dsp = processor();
        dsp.push_input(0, f64::NAN);
        dsp.push_input(1, f64::INFINITY);
        dsp.push_input(2, 0.5);
        assert_eq!(dsp.pop_output(0, 1.0), 0.0);
        assert_eq!(dsp.pop_output(1, 1.0), 0.0);

        let before = dsp.latest_periodicity();
        dsp.schedule_mark(
            HighBandSyncMark {
                source_time_high: f64::NAN,
                output_time_high: 100.0,
                source_period_high: 320.0,
                synthesis_period_high: 320.0,
                pitch_ratio: 1.2,
                voicing_confidence: 1.0,
            },
            2,
        );
        dsp.schedule_mark(make_mark(100.0, 200.0, 320.0, f64::NAN, 1.0), 2);
        dsp.schedule_mark(make_mark(100.0, 200.0, 1.0, 1.2, 1.0), 2);
        dsp.schedule_mark(make_mark(100.0, 200.0, 320.0, 1.2, 1.5), 2);
        dsp.schedule_mark(
            HighBandSyncMark {
                source_time_high: 100.0,
                output_time_high: 200.0,
                source_period_high: 320.0,
                synthesis_period_high: 400.0, // inconsistent with ratio
                pitch_ratio: 1.2,
                voicing_confidence: 1.0,
            },
            2,
        );
        assert!((dsp.latest_periodicity() - before).abs() < 1e-15);

        for t in 2..500u64 {
            dsp.push_input(t, 0.25);
            let y = dsp.pop_output(t, f64::NAN);
            assert!(y.is_finite());
            if t >= DELAY as u64 + 2 {
                assert_eq!(y.to_bits(), 0.25_f64.to_bits());
            }
        }

        // Reset clears pending wet grains before they are emitted.
        let mut dsp_w = processor_delay(STREAM_DELAY);
        for t in 0..2000u64 {
            dsp_w.push_input(t, (t as f64 * 0.02).sin());
        }
        let pending_dest = STREAM_DELAY as u64 + 1500;
        dsp_w.schedule_mark(make_mark(900.0, pending_dest as f64, 320.0, 1.3, 1.0), 1999);
        let (tag_before, weight_before) = dsp_w.ola_state_at(pending_dest);
        assert_eq!(tag_before, Some(pending_dest));
        assert!(
            weight_before > WEIGHT_EPS,
            "pending wet must exist before reset"
        );
        dsp_w.reset();
        assert_eq!(dsp_w.latest_periodicity(), 0.0);
        let (tag_after, weight_after) = dsp_w.ola_state_at(pending_dest);
        assert_eq!(tag_after, None);
        assert_eq!(weight_after, 0.0);
        for t in 0..=pending_dest {
            dsp_w.push_input(t, 0.0);
            assert_eq!(dsp_w.pop_output(t, 1.3), 0.0);
        }
    }

    #[test]
    fn fractional_taps_at_exact_watermark_boundary() {
        let mut dsp = processor();
        for t in 0..100u64 {
            dsp.push_input(t, 0.1 * t as f64);
        }
        dsp.push_input(100, SENTINEL);
        let causal = dsp.read_input_cubic(98.5, 99).unwrap();
        assert!((causal - 9.85).abs() < 1e-12);
        assert_eq!(dsp.read_input_cubic(99.5, 99), None);
        let relaxed = dsp.read_input_cubic(98.5, 100).unwrap();
        assert!((relaxed - causal).abs() > 100.0);
    }

    #[test]
    fn sample_rate_and_parameter_validation() {
        assert!(HighBandProcessor::new(44_100, DELAY).is_ok());
        assert!(HighBandProcessor::new(48_000, DELAY).is_ok());
        assert!(HighBandProcessor::new(22_050, DELAY).is_err());
        assert!(HighBandProcessor::new(96_000, DELAY).is_err());
        assert!(HighBandProcessor::new(48_000, 0).is_err());
        assert!(HighBandProcessor::new(48_000, RING / 2).is_err());
        assert!(HighBandProcessor::new(48_000, RING).is_err());

        let dsp = HighBandProcessor::new(48_000, DELAY).unwrap();
        assert_eq!(dsp.fixed_delay_high(), DELAY);
        assert_eq!(dsp.sample_rate(), 48_000);
        assert_eq!(
            HighBandProcessor::low_to_high_time(100.5, 1.25),
            2.0 * 100.5 + 1.25
        );
    }
}
