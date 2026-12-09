//! Shared audio conditioning for every local transcription backend.

use std::f32::consts::PI;

const HIGH_PASS_HZ: f32 = 80.0;
const VAD_FRAME_MS: usize = 20;
const VAD_MARGIN_MS: usize = 250;
const PAD_MS: usize = 200;
const TARGET_RMS: f32 = 0.10;
const TARGET_PEAK: f32 = 0.707_945_76; // -3 dBFS
const MAX_GAIN: f32 = 10.0; // +20 dB
const MAX_VAD_THRESHOLD: f32 = 0.025;
const MIN_VAD_THRESHOLD: f32 = 0.003;
const SOFT_LIMIT_KNEE: f32 = 0.90;
const SOFT_LIMIT_HEADROOM: f32 = 0.08;

pub(crate) fn condition_audio(samples: &[f32], sample_rate: u32) -> Vec<f32> {
    if samples.is_empty() || sample_rate == 0 {
        return Vec::new();
    }

    let mut filtered = remove_dc_and_high_pass(samples, sample_rate);
    let speech = trim_silence(&filtered, sample_rate);
    filtered = speech.to_vec();
    normalize(&mut filtered);

    let padding = samples_for_ms(sample_rate, PAD_MS);
    let mut output = Vec::with_capacity(filtered.len() + padding * 2);
    output.resize(padding, 0.0);
    output.extend(filtered);
    output.resize(output.len() + padding, 0.0);
    output
}

pub(crate) fn downmix_interleaved(samples: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return samples.to_vec();
    }
    let complete_len = samples.len() / channels * channels;
    if complete_len == 0 {
        return Vec::new();
    }

    let frames = complete_len / channels;
    let mut rms = vec![0.0_f32; channels];
    for frame in samples[..complete_len].chunks_exact(channels) {
        for (channel, sample) in frame.iter().enumerate() {
            rms[channel] += sample * sample;
        }
    }
    for value in &mut rms {
        *value = (*value / frames as f32).sqrt();
    }
    let loudest = rms.iter().copied().fold(0.0_f32, f32::max);
    let live = rms
        .iter()
        .enumerate()
        .filter_map(|(index, value)| (loudest == 0.0 || *value >= loudest * 0.1).then_some(index))
        .collect::<Vec<_>>();

    samples[..complete_len]
        .chunks_exact(channels)
        .map(|frame| live.iter().map(|index| frame[*index]).sum::<f32>() / live.len() as f32)
        .collect()
}

fn remove_dc_and_high_pass(samples: &[f32], sample_rate: u32) -> Vec<f32> {
    let mean = samples.iter().sum::<f32>() / samples.len() as f32;
    let dt = 1.0 / sample_rate as f32;
    let rc = 1.0 / (2.0 * PI * HIGH_PASS_HZ);
    let alpha = rc / (rc + dt);
    let mut previous_input = samples[0] - mean;
    let mut previous_output = 0.0_f32;
    let mut output = Vec::with_capacity(samples.len());
    for sample in samples {
        let input = *sample - mean;
        let value = alpha * (previous_output + input - previous_input);
        output.push(value);
        previous_input = input;
        previous_output = value;
    }
    output
}

fn trim_silence(samples: &[f32], sample_rate: u32) -> &[f32] {
    let frame_len = samples_for_ms(sample_rate, VAD_FRAME_MS).max(1);
    let frame_rms = samples
        .chunks(frame_len)
        .map(|frame| {
            (frame.iter().map(|sample| sample * sample).sum::<f32>() / frame.len() as f32).sqrt()
        })
        .collect::<Vec<_>>();
    if frame_rms.is_empty() {
        return samples;
    }

    // Use robust percentiles instead of raw max RMS so a single keyboard tap,
    // desk thump, or mic pop cannot push the VAD threshold above normal speech.
    let mut sorted_rms = frame_rms.clone();
    let ref_rms = percentile_in_place(&mut sorted_rms, 0.95);
    let noise_floor = percentile_in_place(&mut sorted_rms, 0.15);
    let threshold = (ref_rms * 0.10)
        .max(noise_floor * 2.5)
        .max(MIN_VAD_THRESHOLD)
        .min(MAX_VAD_THRESHOLD);

    let Some(first_frame) = frame_rms.iter().position(|rms| *rms >= threshold) else {
        return samples;
    };
    let last_frame = frame_rms
        .iter()
        .rposition(|rms| *rms >= threshold)
        .unwrap_or(first_frame);
    let margin = samples_for_ms(sample_rate, VAD_MARGIN_MS);
    let start = (first_frame * frame_len).saturating_sub(margin);
    let end = ((last_frame + 1) * frame_len)
        .saturating_add(margin)
        .min(samples.len());

    // Guard against degenerate trimming: if >85% of the recording would be
    // discarded while speech-level frames still exist outside [start..end],
    // keep the full buffer rather than risk slicing away real speech.
    let trimmed_len = end.saturating_sub(start);
    if trimmed_len * 100 < samples.len() * 15 {
        let start_frame = start / frame_len;
        let end_frame = (end + frame_len - 1) / frame_len;
        let dropped_has_speech = frame_rms
            .iter()
            .enumerate()
            .any(|(idx, rms)| (idx < start_frame || idx >= end_frame) && *rms >= 0.005);
        if dropped_has_speech {
            return samples;
        }
    }

    &samples[start..end]
}

fn normalize(samples: &mut [f32]) {
    if samples.is_empty() {
        return;
    }

    // Cap peak gain and RMS energy contribution using the 99.5th-percentile
    // amplitude so an isolated transient click neither caps peak gain nor
    // inflates the RMS estimate of quiet speech.
    let mut abs_samples = samples
        .iter()
        .map(|sample| sample.abs())
        .collect::<Vec<_>>();
    let p995_peak = percentile_in_place(&mut abs_samples, 0.995);
    if p995_peak <= f32::EPSILON {
        return;
    }
    let robust_rms = (samples
        .iter()
        .map(|sample| {
            let clamped = sample.abs().min(p995_peak);
            clamped * clamped
        })
        .sum::<f32>()
        / samples.len() as f32)
        .sqrt();
    if robust_rms <= f32::EPSILON {
        return;
    }

    let gain = (TARGET_RMS / robust_rms)
        .min(TARGET_PEAK / p995_peak)
        .min(MAX_GAIN);
    for sample in samples {
        *sample = soft_limit(*sample * gain);
    }
}

fn percentile_in_place(values: &mut [f32], quantile: f32) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let target = ((values.len() - 1) as f32 * quantile.clamp(0.0, 1.0)).round() as usize;
    let (_, value, _) = values.select_nth_unstable_by(target, |a, b| a.total_cmp(b));
    *value
}

fn soft_limit(sample: f32) -> f32 {
    let abs = sample.abs();
    if abs <= SOFT_LIMIT_KNEE {
        return sample;
    }
    let excess = abs - SOFT_LIMIT_KNEE;
    let limited = SOFT_LIMIT_KNEE + SOFT_LIMIT_HEADROOM * (excess / SOFT_LIMIT_HEADROOM).tanh();
    limited.copysign(sample).clamp(-1.0, 1.0)
}

fn samples_for_ms(sample_rate: u32, milliseconds: usize) -> usize {
    sample_rate as usize * milliseconds / 1000
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32).sqrt()
    }

    #[test]
    fn dc_and_sub_bass_are_attenuated() {
        let rate = 16_000;
        let input = (0..rate)
            .map(|index| 0.25 + 0.2 * (2.0 * PI * 20.0 * index as f32 / rate as f32).sin())
            .collect::<Vec<_>>();
        let output = remove_dc_and_high_pass(&input, rate);
        assert!(output.iter().sum::<f32>().abs() / (output.len() as f32) < 0.001);
        assert!(rms(&output[rate as usize / 2..]) < 0.05);
    }

    #[test]
    fn silent_channel_is_not_averaged_into_live_channel() {
        let stereo = [0.4, 0.0, -0.4, 0.0, 0.2, 0.0];
        assert_eq!(downmix_interleaved(&stereo, 2), vec![0.4, -0.4, 0.2]);
    }

    #[test]
    fn balanced_channels_are_averaged() {
        let stereo = [0.4, 0.2, -0.4, -0.2];
        assert_eq!(downmix_interleaved(&stereo, 2), vec![0.3, -0.3]);
    }

    #[test]
    fn vad_keeps_margin_and_conditioner_adds_padding() {
        let rate = 16_000;
        let mut input = vec![0.0; rate as usize];
        input[rate as usize / 2..rate as usize * 3 / 4].fill(0.2);
        let output = condition_audio(&input, rate);
        let expected_speech_and_margin_ms = 250 + VAD_MARGIN_MS * 2;
        let expected_ms = expected_speech_and_margin_ms + PAD_MS * 2;
        let actual_ms = output.len() * 1000 / rate as usize;
        assert!((actual_ms as isize - expected_ms as isize).abs() <= VAD_FRAME_MS as isize * 2);
        assert!(output[..samples_for_ms(rate, PAD_MS)]
            .iter()
            .all(|sample| *sample == 0.0));
    }

    #[test]
    fn normalization_obeys_gain_and_peak_caps() {
        let mut quiet = vec![0.001, -0.001];
        normalize(&mut quiet);
        assert!((quiet[0] - 0.01).abs() < 0.0001);

        let mut loud = vec![1.0, -1.0, 0.5];
        normalize(&mut loud);
        let peak = loud.iter().copied().map(f32::abs).fold(0.0, f32::max);
        assert!(peak <= TARGET_PEAK + 0.0001);
    }

    #[test]
    fn loud_keypress_spike_does_not_slice_away_quiet_speech_or_attenuate_it() {
        let rate = 16_000;
        // 5 seconds: quiet speech (~0.03 amplitude) for the first 4 seconds,
        // then a single 20 ms loud keypress spike (0.85 amplitude) near the end.
        let mut input = vec![0.0_f32; rate as usize * 5];
        for (i, sample) in input[..rate as usize * 4].iter_mut().enumerate() {
            *sample = 0.03 * (2.0 * PI * 300.0 * i as f32 / rate as f32).sin();
        }
        let spike_start = rate as usize * 4 + rate as usize / 2;
        let spike_len = samples_for_ms(rate, 20);
        for (i, sample) in input[spike_start..spike_start + spike_len]
            .iter_mut()
            .enumerate()
        {
            *sample = 0.85 * (2.0 * PI * 600.0 * i as f32 / rate as f32).sin();
        }

        let output = condition_audio(&input, rate);
        // Must preserve the 4+ seconds of speech rather than collapsing onto the 20 ms spike.
        assert!(
            output.len() >= rate as usize * 4,
            "speech was sliced away: output len {} samples",
            output.len()
        );
        // Speech region (after padding) should be boosted, not attenuated below original 0.021 RMS.
        let pad = samples_for_ms(rate, PAD_MS);
        let speech_rms = rms(&output[pad..pad + rate as usize * 3]);
        assert!(
            speech_rms > 0.05,
            "speech was attenuated by transient spike: rms={speech_rms}"
        );
    }
}
