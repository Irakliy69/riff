//! Offline, bounded-memory tempo, beat-phase and energy extraction for local
//! user-selected FLAC files. Decodes directly in memory without opening an
//! audio device or scanning folders.
#![forbid(unsafe_code)]

use std::{fs::File, io::Read, path::Path};

const MAX_ANALYSIS_SECS: u64 = 25;
const MAX_READ_BYTES: u64 = 128 * 1024 * 1024;
const TARGET_ENV_HZ: usize = 200;
const MIN_BPM: f32 = 65.0;
const MAX_BPM: f32 = 185.0;
const PHASE_BINS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Features {
    pub bpm: Option<f32>,
    pub beat_offset: Option<f32>,
    pub energy: f32,
}

#[derive(Clone, Copy)]
struct HopFrame {
    rms: f32,
    attack_frac: f32,
}

pub fn analyze(path: &Path) -> Option<Features> {
    if !path.is_absolute()
        || !path
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("flac"))
    {
        return None;
    }
    let file = File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }

    let mut reader = claxon::FlacReader::new_ext(
        file.take(MAX_READ_BYTES),
        claxon::FlacReaderOptions {
            metadata_only: false,
            read_vorbis_comment: true,
        },
    )
    .ok()?;

    let info = reader.streaminfo();
    if !(1_000..=655_350).contains(&info.sample_rate)
        || !(1..=8).contains(&info.channels)
        || !(4..=32).contains(&info.bits_per_sample)
    {
        return None;
    }

    let tagged_bpm = trusted_tag_bpm(&reader);
    let max_samples = (u64::from(info.sample_rate) * MAX_ANALYSIS_SECS) as usize;
    let hop = ((info.sample_rate as usize) / TARGET_ENV_HZ).max(4);
    let max_hops = max_samples / hop + 1;

    let scale = 1.0_f32 / ((1_u64 << (info.bits_per_sample - 1)) as f32);
    let dc_rate =
        (1.0 - (-2.0 * std::f64::consts::PI * 0.5 / f64::from(info.sample_rate)).exp()) as f32;

    let mut dc_ready = false;
    let mut dc_est = [0.0_f32; 8];

    let mut hops = Vec::with_capacity(max_hops.min(5_050));
    let mut hop_abs = Vec::with_capacity(hop);
    let mut hop_sq_sum = 0.0_f64;
    let mut hop_peak = 0.0_f32;

    let mut total_ac_sq = 0.0_f64;
    let mut decoded_samples = 0_usize;

    let mut blocks = reader.blocks();
    let mut pcm_buf = Vec::new();
    while decoded_samples < max_samples {
        let block = match blocks.read_next_or_eof(pcm_buf) {
            Ok(Some(b)) => b,
            Ok(None) => break,
            Err(_) => return None,
        };
        if block.channels() != info.channels {
            return None;
        }
        let take_len = (block.duration() as usize).min(max_samples - decoded_samples);
        if take_len > 0 && !dc_ready {
            for ch in 0..info.channels {
                let sum: f64 = block.channel(ch)[..take_len]
                    .iter()
                    .map(|&s| f64::from((s as f32 * scale).clamp(-1.0, 1.0)))
                    .sum();
                dc_est[ch as usize] = (sum / (take_len as f64)) as f32;
            }
            dc_ready = true;
        }

        let ch_inv = 1.0_f32 / (info.channels as f32);
        for i in 0..take_len {
            let mut frame_sq = 0.0_f32;
            for ch in 0..info.channels {
                let idx = ch as usize;
                let x = (block.channel(ch)[i] as f32 * scale).clamp(-1.0, 1.0);
                dc_est[idx] += dc_rate * (x - dc_est[idx]);
                let y = x - dc_est[idx];
                frame_sq += y * y;
            }
            frame_sq *= ch_inv;
            let amp = frame_sq.sqrt();

            total_ac_sq += f64::from(frame_sq);
            hop_sq_sum += f64::from(frame_sq);
            if amp > hop_peak {
                hop_peak = amp;
            }
            hop_abs.push(amp);

            if hop_abs.len() == hop {
                let rms = (hop_sq_sum / (hop as f64)).sqrt() as f32;
                let attack_frac = if hop_peak > 1e-6 {
                    let thresh = 0.5 * hop_peak;
                    let idx = hop_abs.iter().position(|&a| a >= thresh).unwrap_or(0);
                    (idx as f32) / (hop as f32)
                } else {
                    0.5
                };
                hops.push(HopFrame { rms, attack_frac });
                hop_abs.clear();
                hop_sq_sum = 0.0;
                hop_peak = 0.0;
            }
        }

        decoded_samples += take_len;
        pcm_buf = block.into_buffer();
    }

    if decoded_samples == 0 {
        return None;
    }
    if let Some(expected) = info.samples {
        let target = expected.min(max_samples as u64);
        if (decoded_samples as u64) < target {
            return None;
        }
    }

    let energy = compute_energy(total_ac_sq, decoded_samples, &hops);
    let dt = (hop as f64) / f64::from(info.sample_rate);
    let (bpm, beat_offset) = analyze_rhythm(&hops, dt, tagged_bpm);

    Some(Features {
        bpm,
        beat_offset,
        energy,
    })
}

fn trusted_tag_bpm<R: Read>(reader: &claxon::FlacReader<R>) -> Option<f32> {
    for key in ["BPM", "TBPM", "TEMPO"] {
        let mut found: Option<f32> = None;
        let mut conflict = false;
        for raw in reader.get_tag(key) {
            if let Some(val) = parse_bpm_value(raw) {
                match found {
                    None => found = Some(val),
                    Some(prev) if (prev - val).abs() <= 0.5 => {}
                    Some(_) => {
                        conflict = true;
                        break;
                    }
                }
            }
        }
        if !conflict && let Some(bpm) = found {
            return Some(bpm);
        }
    }
    None
}

fn parse_bpm_value(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .split_at_checked(trimmed.len().saturating_sub(3))
        .filter(|(_, suffix)| suffix.eq_ignore_ascii_case("bpm"))
        .map_or(trimmed, |(value, _)| value.trim());
    if stripped.is_empty()
        || stripped.len() > 16
        || !stripped.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        return None;
    }
    let bpm: f32 = stripped.parse().ok()?;
    (bpm.is_finite() && (MIN_BPM..=MAX_BPM).contains(&bpm)).then_some(bpm)
}

fn compute_energy(total_ac_sq: f64, decoded_samples: usize, hops: &[HopFrame]) -> f32 {
    let global_rms = (total_ac_sq / (decoded_samples as f64)).sqrt() as f32;
    if !global_rms.is_finite() || global_rms <= 1e-5 {
        return 0.0;
    }

    let (p95_rms, flux) = if hops.len() >= 10 {
        let mut blocks = Vec::with_capacity(hops.len() / 10);
        for chunk in hops.as_chunks::<10>().0 {
            let ms = chunk.iter().map(|h| h.rms * h.rms).sum::<f32>() * 0.1;
            blocks.push(ms.sqrt());
        }
        let flux = if blocks.len() >= 2 {
            blocks.windows(2).map(|w| (w[1] - w[0]).abs()).sum::<f32>()
                / ((blocks.len() - 1) as f32)
        } else {
            0.0
        };
        let rank = ((blocks.len() - 1) * 95) / 100;
        let (_, &mut p95, _) = blocks.select_nth_unstable_by(rank, |a, b| a.total_cmp(b));
        (p95, flux)
    } else {
        (global_rms, 0.0)
    };

    let eff_rms = 0.65 * global_rms + 0.35 * p95_rms;
    let db = 20.0 * eff_rms.max(1e-6).log10();
    let loudness = ((db + 54.0) / 54.0).clamp(0.0, 1.0);
    let dyn_punch = (flux / 0.12).sqrt().clamp(0.0, 1.0);
    (0.82 * loudness + 0.18 * dyn_punch).clamp(0.0, 1.0)
}

fn analyze_rhythm(
    hops: &[HopFrame],
    dt: f64,
    tagged_bpm: Option<f32>,
) -> (Option<f32>, Option<f32>) {
    let n = hops.len();
    if n < 64 {
        return (tagged_bpm, None);
    }

    let mut env = Vec::with_capacity(n);
    let mut env_sum = 0.0_f64;
    let mut win_sq = 0.0_f64;
    const WIN: usize = 4;
    for k in 0..n {
        let sq = f64::from(hops[k].rms) * f64::from(hops[k].rms);
        win_sq += sq;
        if k >= WIN {
            let old = f64::from(hops[k - WIN].rms);
            win_sq = (win_sq - old * old).max(0.0);
        }
        let denom = (k + 1).min(WIN) as f64;
        let smooth_rms = (win_sq / denom).sqrt() as f32;
        let e = (1.0 + 100.0 * smooth_rms).ln();
        env.push(e);
        env_sum += f64::from(e);
    }
    let env_mean = (env_sum / (n as f64)) as f32;
    if env_mean < 1e-3 {
        return (tagged_bpm, None);
    }

    let mut raw_onset = vec![0.0_f32; n];
    raw_onset[0] = env[0].max(0.0);
    for k in 1..n {
        raw_onset[k] = (env[k] - env[k - 1]).max(0.0);
    }

    // Reject steady tones and drones whose interior envelope hardly changes.
    if !has_onset_modulation(&raw_onset, env_mean) {
        return (tagged_bpm, None);
    }

    let bpm = tagged_bpm.or_else(|| estimate_tempo(&raw_onset, dt));
    let Some(final_bpm) = bpm else {
        return (None, None);
    };
    let beat_offset = estimate_beat_offset(final_bpm, dt, hops, &raw_onset);
    (Some(final_bpm), beat_offset)
}

fn has_onset_modulation(raw_onset: &[f32], env_mean: f32) -> bool {
    if raw_onset.len() <= 6 {
        return false;
    }
    let mut interior: Vec<f32> = raw_onset[2..].to_vec();
    let rank = (((interior.len() - 1) * 997) / 1000).min(interior.len() - 3);
    let (_, &mut hi, _) = interior.select_nth_unstable_by(rank, |a, b| a.total_cmp(b));
    hi >= 0.01 && hi >= 0.04 * env_mean
}

fn estimate_tempo(raw_onset: &[f32], dt: f64) -> Option<f32> {
    let n = raw_onset.len();
    let env_rate = 1.0 / dt;
    let min_lag = ((60.0 / f64::from(MAX_BPM)) * env_rate).floor() as usize;
    let max_lag = ((60.0 / f64::from(MIN_BPM)) * env_rate).ceil() as usize;
    if min_lag < 4 || n < 3 * min_lag {
        return None;
    }

    // Zero-phase 5-tap smoothing preserves beat timing and handles fractional periods.
    let mut sm = vec![0.0_f32; n];
    for k in 2..n {
        let mut acc = raw_onset[k];
        if k >= 3 {
            acc += 0.5 * raw_onset[k - 1];
        }
        if k + 1 < n {
            acc += 0.5 * raw_onset[k + 1];
        }
        if k >= 4 {
            acc += 0.25 * raw_onset[k - 2];
        }
        if k + 2 < n {
            acc += 0.25 * raw_onset[k + 2];
        }
        sm[k] = acc;
    }

    // Subtract ~1-second local moving average via prefix sums to remove fades.
    let mut prefix = vec![0.0_f64; n + 1];
    for k in 0..n {
        prefix[k + 1] = prefix[k] + f64::from(sm[k]);
    }
    let half_win = ((0.5 * env_rate).round() as usize).max(16);
    let mut u = vec![0.0_f32; n];
    let mut sq_prefix = vec![0.0_f64; n + 1];
    for k in 0..n {
        let lo = k.saturating_sub(half_win);
        let hi = (k + half_win + 1).min(n);
        let local_mean = (prefix[hi] - prefix[lo]) / ((hi - lo) as f64);
        let val = (f64::from(sm[k]) - local_mean) as f32;
        u[k] = val;
        sq_prefix[k + 1] = sq_prefix[k] + f64::from(val) * f64::from(val);
    }
    if sq_prefix[n] <= 1e-9 {
        return None;
    }

    let max_corr_lag = (2 * max_lag + 2).min(n / 2);
    if max_corr_lag < min_lag {
        return None;
    }
    let mut corr = vec![0.0_f32; max_corr_lag + 1];
    for (lag, slot) in corr.iter_mut().enumerate().skip(min_lag) {
        let len = n - lag;
        let e_left = sq_prefix[len];
        let e_right = sq_prefix[n] - sq_prefix[lag];
        let denom = (e_left * e_right).sqrt();
        if denom > 1e-9 {
            let mut dot = 0.0_f64;
            for k in 0..len {
                dot += f64::from(u[k]) * f64::from(u[k + lag]);
            }
            *slot = (dot / denom) as f32;
        }
    }

    let eval_max = max_lag.min(n / 3).min(max_corr_lag);
    if eval_max < min_lag {
        return None;
    }

    let mut scores = vec![0.0_f32; eval_max + 1];
    let mut best_lag = min_lag;
    let mut pos_sum = 0.0_f32;
    let mut count = 0_usize;

    for lag in min_lag..=eval_max {
        let r1 = corr[lag];
        pos_sum += r1.max(0.0);
        count += 1;

        let double = 2 * lag;
        let score = if double <= max_corr_lag {
            let r2 = ((double.saturating_sub(1))..=(double + 1).min(max_corr_lag))
                .map(|l| corr[l])
                .fold(0.0_f32, f32::max);
            0.65 * r1 + 0.35 * r2
        } else {
            r1
        };
        scores[lag] = score;
        if score > scores[best_lag] {
            best_lag = lag;
        }
    }

    let noise_floor = 0.24_f32.max(2.8 / ((n as f32) / 3.0).sqrt());
    let mean_pos = pos_sum / (count.max(1) as f32);
    if corr[best_lag] < noise_floor
        || scores[best_lag] < noise_floor
        || corr[best_lag] - mean_pos < 0.12
    {
        return None;
    }

    // Prefer the shortest fundamental period when a sub-harmonic lag (2*T or 3*T)
    // matched an integer multiple of the true beat period.
    let mut chosen_lag = best_lag;
    for div in [3_usize, 2] {
        let center = ((best_lag as f64) / (div as f64)).round() as usize;
        let lo = center.saturating_sub(2).max(min_lag);
        let hi = (center + 2).min(eval_max);
        if lo <= hi
            && let Some(sub_lag) = (lo..=hi).max_by(|&a, &b| corr[a].total_cmp(&corr[b]))
            && corr[sub_lag] >= 0.78 * corr[best_lag]
            && scores[sub_lag] >= 0.78 * scores[best_lag]
        {
            chosen_lag = sub_lag;
            break;
        }
    }

    let frac_shift = if chosen_lag > min_lag && chosen_lag < max_corr_lag {
        let left = corr[chosen_lag - 1];
        let mid = corr[chosen_lag];
        let right = corr[chosen_lag + 1];
        let denom = left - 2.0 * mid + right;
        if denom < -1e-6 {
            (0.5 * (left - right) / denom).clamp(-0.5, 0.5)
        } else {
            0.0
        }
    } else {
        0.0
    };

    let coarse_bpm = (60.0 * env_rate / (chosen_lag as f64 + f64::from(frac_shift)))
        .clamp(f64::from(MIN_BPM), f64::from(MAX_BPM));

    Some(refine_bpm(&sm, dt, coarse_bpm))
}

fn refine_bpm(sm: &[f32], dt: f64, coarse_bpm: f64) -> f32 {
    const STEPS: usize = 61;
    const STEP_BPM: f64 = 0.05;

    let start_bpm = (coarse_bpm - 1.5).max(f64::from(MIN_BPM));
    let mut mags = [0.0_f64; STEPS];
    let mut bpms = [0.0_f64; STEPS];
    let mut best_idx = 0_usize;

    for i in 0..STEPS {
        let cand = (start_bpm + (i as f64) * STEP_BPM).min(f64::from(MAX_BPM));
        bpms[i] = cand;
        let omega = 2.0 * std::f64::consts::PI * (cand / 60.0) * dt;
        let (cos1, sin1) = (omega.cos(), omega.sin());
        let (cos2, sin2) = ((2.0 * omega).cos(), (2.0 * omega).sin());

        let (mut c1, mut s1) = (1.0_f64, 0.0_f64);
        let (mut c2, mut s2) = (1.0_f64, 0.0_f64);
        let (mut re1, mut im1) = (0.0_f64, 0.0_f64);
        let (mut re2, mut im2) = (0.0_f64, 0.0_f64);

        for &val in sm {
            let v = f64::from(val);
            re1 += v * c1;
            im1 += v * s1;
            re2 += v * c2;
            im2 += v * s2;

            let next_c1 = c1 * cos1 - s1 * sin1;
            s1 = c1 * sin1 + s1 * cos1;
            c1 = next_c1;

            let next_c2 = c2 * cos2 - s2 * sin2;
            s2 = c2 * sin2 + s2 * cos2;
            c2 = next_c2;
        }

        let mag = re1.hypot(im1) + 0.5 * re2.hypot(im2);
        mags[i] = mag;
        if mag > mags[best_idx] {
            best_idx = i;
        }
    }

    let mut refined = bpms[best_idx];
    if best_idx > 0
        && best_idx + 1 < STEPS
        && (bpms[best_idx + 1] - bpms[best_idx - 1] - 2.0 * STEP_BPM).abs() < 1e-6
    {
        let left = mags[best_idx - 1];
        let mid = mags[best_idx];
        let right = mags[best_idx + 1];
        let denom = left - 2.0 * mid + right;
        if denom < -1e-9 {
            let delta = (0.5 * (left - right) / denom).clamp(-0.5, 0.5);
            refined += delta * STEP_BPM;
        }
    }

    (refined as f32).clamp(MIN_BPM, MAX_BPM)
}

fn estimate_beat_offset(bpm: f32, dt: f64, hops: &[HopFrame], raw_onset: &[f32]) -> Option<f32> {
    let period = 60.0 / f64::from(bpm);
    let n = hops.len();
    if (n as f64) * dt < 3.0 * period {
        return None;
    }

    let mut raw_hist = [0.0_f64; PHASE_BINS];
    let mut half1 = [0.0_f64; PHASE_BINS];
    let mut half2 = [0.0_f64; PHASE_BINS];
    let mid_frame = n / 2;

    for (k, (&hop, &onset)) in hops.iter().zip(raw_onset.iter()).enumerate() {
        if onset <= 0.0 {
            continue;
        }
        let w = f64::from(onset) * f64::from(onset);
        let t = (k as f64 + f64::from(hop.attack_frac)) * dt;
        let phase = (t.rem_euclid(period) / period) * (PHASE_BINS as f64);
        let b0 = (phase.floor() as usize) % PHASE_BINS;
        let b1 = (b0 + 1) % PHASE_BINS;
        let frac = phase - phase.floor();

        let w0 = (1.0 - frac) * w;
        let w1 = frac * w;
        raw_hist[b0] += w0;
        raw_hist[b1] += w1;
        if k < mid_frame {
            half1[b0] += w0;
            half1[b1] += w1;
        } else {
            half2[b0] += w0;
            half2[b1] += w1;
        }
    }

    let hist = smooth_circular(&raw_hist);
    let total_w: f64 = hist.iter().sum();
    if total_w <= 1e-12 {
        return None;
    }

    let peak_bin = argmax_bin(&hist);
    let mean_bin = total_w / (PHASE_BINS as f64);
    if hist[peak_bin] / mean_bin < 3.2 {
        return None;
    }

    let mut near_w = 0.0_f64;
    for off in -3_isize..=3 {
        let b = (peak_bin as isize + off).rem_euclid(PHASE_BINS as isize) as usize;
        near_w += hist[b];
    }
    if near_w / total_w < 0.18 {
        return None;
    }

    let sm1 = smooth_circular(&half1);
    let sm2 = smooth_circular(&half2);
    let sum1: f64 = sm1.iter().sum();
    let sum2: f64 = sm2.iter().sum();
    if sum1 >= 0.1 * total_w && sum2 >= 0.1 * total_w {
        let p1 = argmax_bin(&sm1);
        let p2 = argmax_bin(&sm2);
        let diff = p1.abs_diff(p2);
        let circ_diff = diff.min(PHASE_BINS - diff);
        if circ_diff > PHASE_BINS / 7 {
            return None;
        }
    }

    let mut num = 0.0_f64;
    let mut den = 0.0_f64;
    for off in -2_isize..=2 {
        let b = (peak_bin as isize + off).rem_euclid(PHASE_BINS as isize) as usize;
        let w = raw_hist[b];
        num += (off as f64) * w;
        den += w;
    }
    let refined_bin =
        (peak_bin as f64 + if den > 0.0 { num / den } else { 0.0 }).rem_euclid(PHASE_BINS as f64);

    let period_f32 = (60.0 / bpm).max(f32::EPSILON);
    let mut offset = ((refined_bin / (PHASE_BINS as f64)) * period) as f32;
    if !offset.is_finite() || offset < 0.0 || offset >= period_f32 {
        offset = offset.rem_euclid(period_f32);
        if offset >= period_f32 {
            offset = 0.0;
        }
    }
    Some(offset)
}

fn smooth_circular(bins: &[f64; PHASE_BINS]) -> [f64; PHASE_BINS] {
    let mut out = [0.0_f64; PHASE_BINS];
    for (i, slot) in out.iter_mut().enumerate() {
        let m2 = (i + PHASE_BINS - 2) % PHASE_BINS;
        let m1 = (i + PHASE_BINS - 1) % PHASE_BINS;
        let p1 = (i + 1) % PHASE_BINS;
        let p2 = (i + 2) % PHASE_BINS;
        *slot = 0.25 * bins[m2] + 0.5 * bins[m1] + bins[i] + 0.5 * bins[p1] + 0.25 * bins[p2];
    }
    out
}

fn argmax_bin(bins: &[f64; PHASE_BINS]) -> usize {
    let mut best = 0;
    for (i, &v) in bins.iter().enumerate().skip(1) {
        if v > bins[best] {
            best = i;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const RATE: u32 = 44_100;

    fn crc8(bytes: &[u8]) -> u8 {
        let mut crc = 0_u8;
        for &b in bytes {
            crc ^= b;
            for _ in 0..8 {
                crc = if crc & 0x80 != 0 {
                    (crc << 1) ^ 0x07
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    fn crc16(bytes: &[u8]) -> u16 {
        let mut crc = 0_u16;
        for &b in bytes {
            crc ^= u16::from(b) << 8;
            for _ in 0..8 {
                crc = if crc & 0x8000 != 0 {
                    (crc << 1) ^ 0x8005
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    fn write_flac_varint(val: u64, out: &mut Vec<u8>) {
        if val < 0x80 {
            out.push(val as u8);
            return;
        }
        let bits = 64 - val.leading_zeros();
        let len = match bits {
            8..=11 => 2,
            12..=16 => 3,
            17..=21 => 4,
            22..=26 => 5,
            27..=31 => 6,
            _ => 7,
        };
        let shift_top = 6 * (len - 1);
        let prefix = (!0_u8) << (8 - len);
        let mask_top = (1_u8 << (7 - len)) - 1;
        out.push(prefix | (((val >> shift_top) as u8) & mask_top));
        for i in (0..len - 1).rev() {
            out.push(0x80 | (((val >> (6 * i)) as u8) & 0x3f));
        }
    }

    fn encode_flac(rate: u32, tags: &[(&str, &str)], mono: &[i16]) -> Vec<u8> {
        let mut out = Vec::from(&b"fLaC"[..]);

        // STREAMINFO metadata block (34 bytes).
        out.push(if tags.is_empty() { 0x80 } else { 0x00 });
        out.extend_from_slice(&[0x00, 0x00, 0x22]);
        out.extend_from_slice(&16_u16.to_be_bytes());
        out.extend_from_slice(&4096_u16.to_be_bytes());
        out.extend_from_slice(&[0; 6]);
        let packed =
            (u64::from(rate) << 44) | (15_u64 << 36) | ((mono.len() as u64) & 0x0f_ffff_ffff);
        out.extend_from_slice(&packed.to_be_bytes());
        out.extend_from_slice(&[0; 16]);

        if !tags.is_empty() {
            let mut body = Vec::new();
            let vendor = b"riff-test";
            body.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
            body.extend_from_slice(vendor);
            body.extend_from_slice(&(tags.len() as u32).to_le_bytes());
            for (k, v) in tags {
                let entry = format!("{k}={v}");
                body.extend_from_slice(&(entry.len() as u32).to_le_bytes());
                body.extend_from_slice(entry.as_bytes());
            }
            let len = body.len() as u32;
            out.push(0x84);
            out.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8]);
            out.extend_from_slice(&body);
        }

        let mut offset = 0_usize;
        while offset < mono.len() {
            let chunk = &mono[offset..(offset + 4096).min(mono.len())];
            let start = out.len();
            out.extend_from_slice(&[0xff, 0xf9, 0x7d, 0x08]);
            write_flac_varint(offset as u64, &mut out);
            out.extend_from_slice(&((chunk.len() - 1) as u16).to_be_bytes());
            out.extend_from_slice(&(rate as u16).to_be_bytes());
            let h_crc = crc8(&out[start..]);
            out.push(h_crc);

            // Verbatim 16-bit mono subframe.
            out.push(0x02);
            for &sample in chunk {
                out.extend_from_slice(&sample.to_be_bytes());
            }
            let f_crc = crc16(&out[start..]);
            out.extend_from_slice(&f_crc.to_be_bytes());
            offset += chunk.len();
        }
        out
    }

    fn pulse_train(
        bpm: f32,
        offset_secs: f32,
        duration_secs: f32,
        width_samples: usize,
        amp: i16,
    ) -> Vec<i16> {
        let total = (duration_secs * RATE as f32).round() as usize;
        let mut pcm = vec![0_i16; total];
        let period = 60.0 / bpm;
        let mut beat = 0_usize;
        loop {
            let start_t = offset_secs + (beat as f32) * period;
            let start_idx = (start_t * RATE as f32).round() as usize;
            if start_idx >= total {
                break;
            }
            for s in &mut pcm[start_idx..(start_idx + width_samples).min(total)] {
                *s = amp;
            }
            beat += 1;
        }
        pcm
    }

    #[test]
    fn detects_two_pulse_train_tempos_and_150ms_beat_offset() {
        let dir = tempfile::tempdir().unwrap();
        let slow_path = dir.path().join("slow_92_dirac.flac");
        let fast_path = dir.path().join("fast_140_150ms.flac");

        // 1-sample Dirac impulse train at 92 BPM and unipolar 25ms pulse train at 140 BPM @ 150ms.
        fs::write(
            &slow_path,
            encode_flac(RATE, &[], &pulse_train(92.0, 0.220, 12.0, 1, 26_000)),
        )
        .unwrap();
        fs::write(
            &fast_path,
            encode_flac(RATE, &[], &pulse_train(140.0, 0.150, 12.0, 1_100, 24_000)),
        )
        .unwrap();

        let slow = analyze(&slow_path).unwrap();
        let slow_bpm = slow.bpm.expect("92 BPM pulse train should have tempo");
        assert!(
            (slow_bpm - 92.0).abs() < 0.8,
            "expected ~92 BPM, got {slow_bpm}"
        );
        let slow_off = slow.beat_offset.expect("92 BPM phase should be confident");
        assert!(
            (slow_off - 0.220).abs() < 0.012,
            "expected ~0.220s offset, got {slow_off}"
        );

        // 140 BPM also verifies sub-harmonic disambiguation against 70 BPM (inside 65..=185).
        let fast = analyze(&fast_path).unwrap();
        let fast_bpm = fast.bpm.expect("140 BPM pulse train should have tempo");
        assert!(
            (fast_bpm - 140.0).abs() < 0.8,
            "expected ~140 BPM, got {fast_bpm}"
        );
        let fast_off = fast
            .beat_offset
            .expect("150ms pulse train phase should be confident");
        assert!(
            (0.0..60.0 / fast_bpm).contains(&fast_off),
            "offset {fast_off} outside [0, 60/bpm)"
        );
        assert!(
            (fast_off - 0.150).abs() < 0.010,
            "expected ~0.150s beat_offset, got {fast_off}"
        );
    }

    #[test]
    fn silence_dc_steady_tone_and_noise_do_not_estimate_tempo_or_phase() {
        let dir = tempfile::tempdir().unwrap();
        let len = (RATE as usize) * 8;

        let silence_path = dir.path().join("silence.flac");
        fs::write(&silence_path, encode_flac(RATE, &[], &vec![0_i16; len])).unwrap();
        let silence = analyze(&silence_path).unwrap();
        assert_eq!(silence.bpm, None);
        assert_eq!(silence.beat_offset, None);
        assert_eq!(silence.energy, 0.0);

        let dc_path = dir.path().join("dc.flac");
        fs::write(&dc_path, encode_flac(RATE, &[], &vec![18_000_i16; len])).unwrap();
        let dc = analyze(&dc_path).unwrap();
        assert_eq!(dc.bpm, None);
        assert_eq!(dc.beat_offset, None);
        assert_eq!(dc.energy, 0.0);

        // Near-hop-rate sine tone (101 Hz) must not alias into a fake beat.
        let tone: Vec<i16> = (0..len)
            .map(|i| {
                let t = (i as f32) / (RATE as f32);
                (12_000.0 * (2.0 * std::f32::consts::PI * 101.0 * t).sin()) as i16
            })
            .collect();
        let tone_path = dir.path().join("tone.flac");
        fs::write(&tone_path, encode_flac(RATE, &[], &tone)).unwrap();
        let tone_feat = analyze(&tone_path).unwrap();
        assert_eq!(tone_feat.bpm, None);
        assert_eq!(tone_feat.beat_offset, None);
        assert!(tone_feat.energy > 0.0 && tone_feat.energy <= 1.0);

        // Deterministic xorshift64 white noise without periodicity.
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let noise: Vec<i16> = (0..len)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                ((seed >> 48) as i16) / 2
            })
            .collect();
        let noise_path = dir.path().join("noise.flac");
        fs::write(&noise_path, encode_flac(RATE, &[], &noise)).unwrap();
        let noise_feat = analyze(&noise_path).unwrap();
        assert_eq!(noise_feat.bpm, None);
        assert_eq!(noise_feat.beat_offset, None);
        assert!(noise_feat.energy > 0.0 && noise_feat.energy <= 1.0);
    }

    #[test]
    fn energy_reflects_rms_and_dynamics_within_unit_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let quiet_path = dir.path().join("quiet.flac");
        let med_path = dir.path().join("med.flac");
        let loud_path = dir.path().join("loud.flac");
        let max_path = dir.path().join("max.flac");

        fs::write(
            &quiet_path,
            encode_flac(RATE, &[], &pulse_train(120.0, 0.150, 6.0, 530, 1_200)),
        )
        .unwrap();
        fs::write(
            &med_path,
            encode_flac(RATE, &[], &pulse_train(120.0, 0.150, 6.0, 530, 8_000)),
        )
        .unwrap();
        fs::write(
            &loud_path,
            encode_flac(RATE, &[], &pulse_train(120.0, 0.150, 6.0, 530, 28_000)),
        )
        .unwrap();
        let full_scale: Vec<i16> = (0..(RATE as usize * 3))
            .map(|i| if i % 8 < 4 { i16::MAX } else { -i16::MAX })
            .collect();
        fs::write(&max_path, encode_flac(RATE, &[], &full_scale)).unwrap();

        let e_quiet = analyze(&quiet_path).unwrap().energy;
        let e_med = analyze(&med_path).unwrap().energy;
        let e_loud = analyze(&loud_path).unwrap().energy;
        let e_max = analyze(&max_path).unwrap().energy;

        assert!(0.0 < e_quiet && e_quiet < e_med && e_med < e_loud && e_loud <= e_max);
        assert!(e_max <= 1.0);

        // Dynamic gated bursts outscore a steady wave of matching global RMS.
        let len = RATE as usize * 4;
        let burst: Vec<i16> = (0..len)
            .map(|i| {
                let active = (i / (RATE as usize / 4)) % 2 == 0;
                if !active {
                    0
                } else if i % 16 < 8 {
                    14_142
                } else {
                    -14_142
                }
            })
            .collect();
        let steady: Vec<i16> = (0..len)
            .map(|i| if i % 16 < 8 { 10_000 } else { -10_000 })
            .collect();
        let burst_path = dir.path().join("burst.flac");
        let steady_path = dir.path().join("steady.flac");
        fs::write(&burst_path, encode_flac(RATE, &[], &burst)).unwrap();
        fs::write(&steady_path, encode_flac(RATE, &[], &steady)).unwrap();
        assert!(analyze(&burst_path).unwrap().energy > analyze(&steady_path).unwrap().energy);
    }

    #[test]
    fn metadata_bpm_used_when_trustworthy_and_ignored_when_bogus() {
        assert_eq!(parse_bpm_value("ударов"), None);
        assert_eq!(parse_bpm_value("108 BpM"), Some(108.0));
        let dir = tempfile::tempdir().unwrap();
        let tagged = dir.path().join("tagged.flac");
        let bogus = dir.path().join("bogus.flac");
        let silent_tagged = dir.path().join("silent_tagged.flac");

        fs::write(
            &tagged,
            encode_flac(
                RATE,
                &[("BPM", "126.5")],
                &pulse_train(126.5, 0.150, 8.0, 530, 22_000),
            ),
        )
        .unwrap();
        let feat = analyze(&tagged).unwrap();
        assert_eq!(feat.bpm, Some(126.5));
        assert!((feat.beat_offset.unwrap() - 0.150).abs() < 0.010);

        // Silent audio with a trustworthy tag still leaves beat_offset None (phase uncertain).
        fs::write(
            &silent_tagged,
            encode_flac(RATE, &[("BPM", "128")], &vec![0_i16; RATE as usize * 4]),
        )
        .unwrap();
        let silent_feat = analyze(&silent_tagged).unwrap();
        assert_eq!(silent_feat.bpm, Some(128.0));
        assert_eq!(silent_feat.beat_offset, None);

        // Bogus metadata tag falls back to audio estimation.
        fs::write(
            &bogus,
            encode_flac(
                RATE,
                &[("BPM", "999")],
                &pulse_train(118.0, 0.150, 10.0, 530, 22_000),
            ),
        )
        .unwrap();
        let fallback = analyze(&bogus).unwrap();
        assert!((fallback.bpm.unwrap() - 118.0).abs() < 0.8);
    }

    #[test]
    fn malformed_truncated_zero_duration_and_invalid_paths_return_none() {
        let dir = tempfile::tempdir().unwrap();

        assert_eq!(analyze(Path::new("relative.flac")), None);
        assert_eq!(analyze(dir.path()), None);

        let wrong_ext = dir.path().join("audio.wav");
        let valid_bytes = encode_flac(RATE, &[], &pulse_train(120.0, 0.150, 5.0, 530, 20_000));
        fs::write(&wrong_ext, &valid_bytes).unwrap();
        assert_eq!(analyze(&wrong_ext), None);

        let malformed = dir.path().join("malformed.flac");
        fs::write(&malformed, b"not a valid flac stream").unwrap();
        assert_eq!(analyze(&malformed), None);

        let zero_dur = dir.path().join("zero.flac");
        fs::write(&zero_dur, encode_flac(RATE, &[], &[])).unwrap();
        assert_eq!(analyze(&zero_dur), None);

        // Truncate mid-stream.
        let truncated = dir.path().join("truncated.flac");
        fs::write(&truncated, &valid_bytes[..valid_bytes.len() / 2]).unwrap();
        assert_eq!(analyze(&truncated), None);

        // Analysis caps at ~25s: silence in first 25s and loud audio in 26..30s stays 0 energy.
        let mut long_pcm = vec![0_i16; RATE as usize * 30];
        for s in &mut long_pcm[RATE as usize * 26..] {
            *s = 25_000;
        }
        let long_path = dir.path().join("long.flac");
        fs::write(&long_path, encode_flac(RATE, &[], &long_pcm)).unwrap();
        let capped = analyze(&long_path).unwrap();
        assert_eq!(capped.bpm, None);
        assert_eq!(capped.beat_offset, None);
        assert_eq!(capped.energy, 0.0);
    }
}
