use super::*;

fn all_bins(amplitude: &[f64; BINS]) -> Observation<'_> {
    Observation {
        amplitude,
        constraints: Constraints::AllBins,
        f0_hz: Some(900.0),
        voiced_confidence: 1.0,
        transition: Transition::Steady,
    }
}

#[test]
fn stop_states_and_residual_weight_follow_the_projection() {
    let mut amplitude = [1.0; BINS];
    let mut envelope = Envelope::new(IterationLimit::Eight);
    let flat = envelope.update(all_bins(&amplitude));
    assert_eq!(flat.stop, Stop::Converged);
    assert_eq!(flat.iterations, 0);
    assert_eq!(flat.residual_db, Some(0.0));
    assert_eq!(flat.update_db, None);
    assert_eq!(flat.lifter, Some(16));
    assert_eq!(flat.constraints, BINS);
    assert_eq!(flat.coverage, 1.0);

    amplitude[K / 4] = 2.0;
    let stalled = envelope.update(all_bins(&amplitude));
    assert_eq!(stalled.stop, Stop::Stalled, "{stalled:?}");
    assert!(stalled.update_db.unwrap() <= 0.1);
    assert!(stalled.residual_db.unwrap() > 0.5);
    assert_eq!(
        envelope.env_confidence(12_000.0),
        0.5 / stalled.residual_db.unwrap()
    );

    amplitude[K / 4] = 100.0;
    for limit in [
        IterationLimit::Eight,
        IterationLimit::Sixteen,
        IterationLimit::ThirtyTwo,
    ] {
        let max = Envelope::new(limit).update(all_bins(&amplitude));
        assert_eq!(max.stop, Stop::MaxIterations, "{max:?}");
        assert_eq!(max.iterations, limit as usize);
        assert!(max.residual_db.unwrap() > 0.5);
        assert!(max.update_db.unwrap() > 0.1);
    }

    amplitude[1] = f64::NAN;
    let bad = envelope.update(all_bins(&amplitude));
    assert_eq!(bad.stop, Stop::InsufficientData);
    assert_eq!(bad.residual_db, None);
}

fn vowel(hz: f64, sign: f64) -> f64 {
    let phase = std::f64::consts::TAU * hz / SAMPLE_RATE as f64;
    sign * (0.35 * (8.0 * phase).cos() + 0.22 * (18.0 * phase).cos())
}

#[test]
fn bandlimited_envelope_and_both_gain_coordinates() {
    let amplitude = std::array::from_fn(|k| vowel(k as f64 * BIN_HZ, 1.0).exp());
    let mut input = all_bins(&amplitude);
    input.f0_hz = Some(160.0);
    let mut envelope = Envelope::new(IterationLimit::ThirtyTwo);
    let result = envelope.update(input);
    assert_eq!(result.lifter, Some(90));
    assert_eq!(result.iterations, 0);
    for (k, &a) in amplitude.iter().enumerate() {
        assert!((envelope.log_envelope[k] - a.ln()).abs() < 1e-12);
    }
    let source = 100.5 * BIN_HZ;
    let output = 192.0 * BIN_HZ;
    let expected = (vowel(output, 1.0) - vowel(source, 1.0)).exp();
    let gain = envelope.harmonic_gain(source, output, 1.0, 1.0);
    assert!((gain - expected).abs() < 1e-4);
    assert_eq!(envelope.roi_gain(192.0, 91.5, 1.0, 1.0), gain);
    assert_eq!(
        envelope.harmonic_gain(source, output * 1.25, 1.25, 1.0),
        gain
    );
    assert_eq!(
        envelope.harmonic_gain(source, output, 1.0, 0.0).to_bits(),
        1.0_f64.to_bits()
    );
    assert_eq!(
        envelope.roi_gain(192.0, 0.0, 1.0, 1.0).to_bits(),
        1.0_f64.to_bits()
    );
    assert_eq!(envelope.harmonic_gain(source, 25_000.0, 1.0, 1.0), 1.0);
}

#[test]
fn processing_reuses_buffers_and_rejects_sparse_support() {
    #[cfg(not(feature = "cpal-backend"))]
    use crate::dsp::test_alloc::COUNT;

    let amplitude = [1.0; BINS];
    let mut confidence = [0.0; BINS];
    for k in [20, 200, 400] {
        confidence[k] = 1.0;
    }
    let noise_floor = [0.01; BINS];
    let mut envelope = Envelope::new(IterationLimit::ThirtyTwo);
    #[cfg(not(feature = "cpal-backend"))]
    COUNT.set(Some(0));
    let sparse = envelope.update(Observation {
        amplitude: &amplitude,
        constraints: Constraints::Harmonics {
            confidence: &confidence,
            noise_floor: &noise_floor,
        },
        f0_hz: Some(50.0),
        voiced_confidence: 1.0,
        transition: Transition::Steady,
    });
    let dense = envelope.update(all_bins(&amplitude));
    let gain = envelope.roi_gain(80.0, 2.5, 1.0, 1.0);
    #[cfg(not(feature = "cpal-backend"))]
    assert_eq!(COUNT.replace(None), Some(0));
    assert_eq!(dense.stop, Stop::Converged);
    assert_eq!(gain, 1.0);
    assert_eq!(sparse.stop, Stop::InsufficientData);
    assert_eq!(sparse.lifter, Some(240));
    assert_eq!(sparse.constraints, 3);
    assert_eq!(sparse.coverage, 0.0);
}

#[test]
fn tracked_constraints_ignore_high_spikes_and_follow_vowel_boundaries() {
    let mut amplitude = [1e-8; BINS];
    let mut confidence = [0.0; BINS];
    let mut noise_floor = [1e-8; BINS];
    for k in (16..VOICE_END).step_by(16) {
        amplitude[k] = vowel(k as f64 * BIN_HZ, 1.0).exp();
        confidence[k] = 1.0;
    }
    // A tracked bin with inadequate prominence is also excluded.
    confidence[17] = 1.0;
    noise_floor[17] = amplitude[17];
    let observation = |amplitude, transition| Observation {
        amplitude,
        constraints: Constraints::Harmonics {
            confidence: &confidence,
            noise_floor: &noise_floor,
        },
        f0_hz: Some(16.0 * BIN_HZ),
        voiced_confidence: 1.0,
        transition,
    };
    let mut clean = Envelope::new(IterationLimit::ThirtyTwo);
    let baseline = clean.update(observation(&amplitude, Transition::Steady));
    assert_eq!(baseline.constraints, (VOICE_END - 1) / 16);
    assert!(baseline.coverage > 0.9);
    assert!(baseline.residual_db.unwrap() <= 0.5);
    for k in 32..VOICE_END - 32 {
        assert!((clean.log_envelope[k] - vowel(k as f64 * BIN_HZ, 1.0)).abs() < 0.06);
    }
    let mut with_spike = amplitude;
    with_spike[VOICE_END + 1] = 1e12;
    let mut noisy = Envelope::new(IterationLimit::ThirtyTwo);
    assert_eq!(
        noisy.update(observation(&with_spike, Transition::Steady)),
        baseline
    );
    assert!(
        noisy.log_envelope == clean.log_envelope,
        "spike changed the estimated curve"
    );
    assert_eq!(noisy.env_confidence(9_000.0), 0.0);

    let mut next_vowel = with_spike;
    for k in (16..VOICE_END).step_by(16) {
        next_vowel[k] = vowel(k as f64 * BIN_HZ, -1.0).exp();
    }
    let amplitude = next_vowel;
    let mut fresh = Envelope::new(IterationLimit::ThirtyTwo);
    let shifted = fresh.update(observation(&amplitude, Transition::Steady));
    assert_eq!(
        noisy.update(observation(&amplitude, Transition::VowelChange)),
        shifted
    );
    assert!(
        noisy.log_envelope == fresh.log_envelope,
        "previous vowel affected the new curve"
    );
    let source = 110.0 * BIN_HZ;
    let target = 310.0 * BIN_HZ;
    let gain = noisy.harmonic_gain(source, target, 1.0, 1.0);
    assert!((gain - 1.0).abs() > 0.05);
    for hop in 1..=3 {
        let mut unvoiced = observation(&amplitude, Transition::Steady);
        unvoiced.f0_hz = None;
        assert_eq!(noisy.update(unvoiced).stop, Stop::InsufficientData);
        let released = noisy.harmonic_gain(source, target, 1.0, 1.0);
        assert!((released.ln() - gain.ln() * (1.0 - hop as f64 / 3.0)).abs() < 1e-12);
    }
    assert_eq!(
        fresh
            .update(observation(&amplitude, Transition::Transient))
            .stop,
        Stop::InsufficientData
    );
    assert_eq!(fresh.harmonic_gain(source, target, 1.0, 1.0), 1.0);
}
