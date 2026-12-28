use serde::Serialize;

use crate::bits::BitVec;
use crate::candidates::verify_sector;
use crate::codecs::{amiga, ibm};
use crate::flux::{Flux, Pll, PllTrack};

pub const IBM_FM: &str = "ibm.fm";
pub const IBM_MFM: &str = "ibm.mfm";
pub const AMIGA: &str = "amiga";

pub const SOFT_FLUX: &str = "soft_flux";
pub const SOFT_FLUX_ERASURE: &str = "soft_flux_erasure";

pub const MIN_REVOLUTIONS: usize = 2;
pub const MAX_ERASURE_BITS: usize = 4;

const PROB_EPS: f64 = 0.03;
pub const LOW_CONF_THRESHOLD: f64 = 1.5;
const MAX_UNCERTAIN_FOR_ERASURE: usize = 16;
pub const FLUX_MARGIN_BITS: usize = 24;

const PRE_SYNC_BITS: isize = 192;
const POST_GAP_BITS: f64 = 32.0;
const SYNTH_SAMPLE_FREQ: f64 = 40e6;

const MFM_SYNC_PULSES: &[isize] = &[1, 5, 8, 12, 15, 17, 21, 24, 28, 31, 33, 37, 40, 44, 47];
const AMIGA_SYNC_PULSES: &[isize] = &[1, 5, 8, 12, 15, 17, 21, 24, 28, 31];
const FM_PRESYNC_PULSES: &[isize] = &[-16, -14, -12, -10, -8, -6, -4, -2];

const STEP_BITS: usize = 32;
const WINDOW_BITS: usize = 64;
const SLIP_SHIFTS: &[f64] = &[-2.0, -1.5, -1.0, -0.5, 0.5, 1.0, 1.5, 2.0];

#[inline]
fn two_sigma_sq() -> f64 {
    // Sigma = 0.5 / sqrt(2 * ln(2)) => 2 * sigma^2 = 0.25 / ln(2).
    0.25 / std::f64::consts::LN_2
}

#[derive(Debug, Clone, PartialEq)]
pub struct SectorFlux {
    pub deltas: Vec<f64>,
    pub anchor_offset: f64,
    pub bit_length: usize,
    pub clock: f64,
    pub time_per_rev: f64,
    pub codec: String,
    pub mark: u8,
    pub id_crc_ok: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConfidenceReport {
    pub mean_llr: f64,
    pub min_llr: f64,
    pub low_confidence_bits: usize,
    pub erasure_flips: usize,
    pub revolutions_used: usize,
}

#[derive(Debug, Clone)]
pub struct SoftFluxResult {
    pub data: Vec<u8>,
    pub check: Vec<u8>,
    pub mark: u8,
    pub method: &'static str,
    pub revolutions_used: usize,
    pub erasure_flips: usize,
    pub mean_confidence: f64,
    pub min_confidence: f64,
    pub low_confidence_bits: usize,
}

impl SoftFluxResult {
    pub fn confidence_report(&self) -> ConfidenceReport {
        ConfidenceReport {
            mean_llr: round4(self.mean_confidence),
            min_llr: round4(self.min_confidence),
            low_confidence_bits: self.low_confidence_bits,
            erasure_flips: self.erasure_flips,
            revolutions_used: self.revolutions_used,
        }
    }
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round_ties_even() / 10_000.0
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(|a, b| a.total_cmp(b));
    let n = values.len();
    if n % 2 == 1 {
        values[n / 2]
    } else {
        0.5 * (values[n / 2 - 1] + values[n / 2])
    }
}

fn effective_freq(flux: &Flux, time_per_rev: Option<f64>) -> f64 {
    let mut freq = flux.sample_freq;
    if let Some(tpr) = time_per_rev {
        freq *= flux.time_per_rev() / tpr;
    }
    freq
}

pub fn build_timing_index(
    flux: &Flux,
    raw: &PllTrack,
    time_per_rev: Option<f64>,
) -> (Vec<f64>, Vec<f64>, f64) {
    let freq = effective_freq(flux, time_per_rev);
    let mut flux_times = Vec::with_capacity(flux.list.len());
    let mut acc = 0.0f64;
    for &x in &flux.list {
        acc += x / freq;
        flux_times.push(acc);
    }
    let mut bit_times = Vec::with_capacity(raw.time_array.len());
    let mut bacc = 0.0f64;
    for &dt in &raw.time_array {
        bacc += dt;
        bit_times.push(bacc);
    }
    (flux_times, bit_times, freq)
}

#[allow(clippy::too_many_arguments)]
pub fn extract_sector_flux(
    flux: &Flux,
    flux_times: &[f64],
    bit_times: &[f64],
    freq: f64,
    start_bit: usize,
    end_bit: usize,
    clock: f64,
    time_per_rev: f64,
    codec: &str,
    mark: u8,
    id_crc_ok: bool,
) -> Option<SectorFlux> {
    if flux_times.is_empty() || bit_times.is_empty() || end_bit <= start_bit {
        return None;
    }
    if end_bit > bit_times.len() || clock <= 0.0 || freq <= 0.0 {
        return None;
    }
    let t_start = if start_bit > 0 {
        bit_times[start_bit - 1]
    } else {
        0.0
    };
    let t_end = bit_times[end_bit - 1];
    let bit_length = end_bit - start_bit;
    let mut local_clock = (t_end - t_start) / (bit_length as f64);
    if !(0.85 * clock <= local_clock && local_clock <= 1.15 * clock) {
        local_clock = clock;
    }
    let margin = (FLUX_MARGIN_BITS as f64) * local_clock;

    let lo = flux_times.partition_point(|&t| t < t_start - margin);
    let hi = flux_times.partition_point(|&t| t <= t_end + margin);
    if hi.saturating_sub(lo) < 8 {
        return None;
    }

    let scale = 1.0 / (freq * local_clock);
    let anchor_offset = (flux_times[lo] - t_start) / local_clock;
    let deltas = (lo + 1..hi).map(|i| flux.list[i] * scale).collect();
    Some(SectorFlux {
        deltas,
        anchor_offset,
        bit_length,
        clock,
        time_per_rev,
        codec: codec.to_string(),
        mark,
        id_crc_ok,
    })
}

fn pulse_positions(obs: &SectorFlux) -> Vec<f64> {
    let mut pos = obs.anchor_offset;
    let mut out = Vec::with_capacity(obs.deltas.len() + 1);
    out.push(pos);
    for &d in &obs.deltas {
        pos += d;
        out.push(pos);
    }
    out
}

fn sync_pulses(codec: &str, mark: u8) -> Vec<isize> {
    if codec == IBM_MFM {
        return MFM_SYNC_PULSES.to_vec();
    }
    if codec == AMIGA {
        return AMIGA_SYNC_PULSES.to_vec();
    }
    let mut out = FM_PRESYNC_PULSES.to_vec();
    let mark_bytes = ibm::sync_bytes(mark, 0xc7);
    let bv = BitVec::from_bytes(&mark_bytes);
    for i in 0..bv.len() {
        if bv.get(i) {
            out.push(i as isize);
        }
    }
    out
}

#[inline]
fn closest_around(
    pulses: &[f64],
    first: Option<usize>,
    second: Option<usize>,
    target: f64,
) -> (f64, f64) {
    let mut best_diff = f64::INFINITY;
    let mut best_abs = f64::INFINITY;
    for idx in [first, second].into_iter().flatten() {
        if idx < pulses.len() {
            let diff = pulses[idx] - target;
            if diff.abs() < best_abs {
                best_diff = diff;
                best_abs = diff.abs();
            }
        }
    }
    (best_diff, best_abs)
}

fn nearest_distance(pulses: &[f64], target: f64) -> (f64, f64) {
    let idx = pulses.partition_point(|&p| p < target);
    closest_around(pulses, Some(idx), idx.checked_sub(1), target)
}

fn align_to_sync(pulses: &[f64], codec: &str, mark: u8) -> Option<Vec<f64>> {
    let ideal = sync_pulses(codec, mark);
    if ideal.is_empty() || pulses.is_empty() {
        return None;
    }
    let denom = two_sigma_sq();

    let mut best_shift = 0.0f64;
    let mut best_score = -1.0f64;
    for step in -16..=16 {
        let shift = (step as f64) * 0.25;
        let mut score = 0.0f64;
        for &target in &ideal {
            let (_, dist) = nearest_distance(pulses, (target as f64) + shift);
            if dist <= 0.45 {
                score += (-(dist * dist) / denom).exp();
            }
        }
        if score > best_score {
            best_score = score;
            best_shift = shift;
        }
    }

    let mut residuals = Vec::new();
    for &target in &ideal {
        let (diff, dist) = nearest_distance(pulses, (target as f64) + best_shift);
        if dist <= 0.45 {
            residuals.push(diff);
        }
    }

    let min_matches = 6usize.max(((0.75 * (ideal.len() as f64)).ceil()) as usize);
    if residuals.len() < min_matches {
        return None;
    }

    let fine_shift = best_shift + median(&mut residuals);
    let aligned: Vec<f64> = pulses.iter().map(|&p| p - fine_shift).collect();

    let matched = ideal
        .iter()
        .filter(|&&target| nearest_distance(&aligned, target as f64).1 <= 0.45)
        .count();
    if matched < min_matches {
        return None;
    }
    Some(aligned)
}

fn window_quality(pulses: &[f64], start: usize, end: usize, offset: f64, codec: &str) -> f64 {
    let lo = pulses.partition_point(|&p| p < (start as f64) + offset);
    let hi = pulses.partition_point(|&p| p <= (end as f64) + offset);
    if hi.saturating_sub(lo) < 3 {
        return 0.15;
    }
    let (min_delta, max_delta) = if codec == IBM_FM {
        (0.6, 2.4)
    } else {
        (1.5, 4.5)
    };
    let mut legal = 0usize;
    let mut jitter_sum = 0.0f64;
    let total = hi - lo - 1;
    for i in lo..(hi - 1) {
        let delta = pulses[i + 1] - pulses[i];
        if min_delta <= delta && delta <= max_delta {
            legal += 1;
        }
        jitter_sum += (delta - delta.round_ties_even()).abs();
    }
    let legal_ratio = (legal as f64) / (total as f64);
    let mean_jitter = jitter_sum / (total as f64);
    let quality = legal_ratio * (1.0 - 1.5 * mean_jitter).max(0.2);
    quality.clamp(0.15, 1.0)
}

#[inline]
fn llr_from_distance(dist: f64) -> f64 {
    let p1 = if dist > 1.25 {
        PROB_EPS
    } else {
        (-(dist * dist) / two_sigma_sq())
            .exp()
            .clamp(PROB_EPS, 1.0 - PROB_EPS)
    };
    (p1 / (1.0 - p1)).ln()
}

#[inline]
fn nearest_in_sorted(pulses: &[f64], mut pos: usize, target: f64) -> (usize, f64, f64) {
    while pos + 1 < pulses.len() && pulses[pos + 1] < target {
        pos += 1;
    }
    let (best_diff, best_abs) = closest_around(pulses, Some(pos), Some(pos + 1), target);
    (pos, best_diff, best_abs)
}

fn match_score(pulses: &[f64], consensus_bits: &[usize], shift: f64) -> f64 {
    if consensus_bits.is_empty() {
        return 0.0;
    }
    let denom = two_sigma_sq();
    let mut pos = pulses
        .partition_point(|&p| p < (consensus_bits[0] as f64) + shift)
        .saturating_sub(1);
    let mut score = 0.0f64;
    for &b in consensus_bits {
        let (next_pos, _, dist) = nearest_in_sorted(pulses, pos, (b as f64) + shift);
        pos = next_pos;
        if dist <= 0.45 {
            score += (-(dist * dist) / denom).exp();
        }
    }
    score / (consensus_bits.len() as f64)
}

fn pool_bitcell_llrs(
    aligned_revs: &[Vec<f64>],
    bit_length: usize,
    codec: &str,
    base_weights: &[f64],
) -> (Vec<f64>, Vec<f64>) {
    let n_revs = aligned_revs.len();
    let mut offsets = vec![0.0f64; n_revs];
    let mut llrs = vec![0.0f64; bit_length];
    let mut mean_offsets = vec![0.0f64; bit_length];
    let denom = two_sigma_sq();

    let mut step_start = 0usize;
    while step_start < bit_length {
        let step_end = bit_length.min(step_start + STEP_BITS);
        let win_end = bit_length.min(step_start + WINDOW_BITS);

        let mut qualities: Vec<f64> = (0..n_revs)
            .map(|r| {
                base_weights[r]
                    * window_quality(&aligned_revs[r], step_start, win_end, offsets[r], codec)
            })
            .collect();

        if step_start > 0 && n_revs >= 3 {
            let mut prelim_peaks = Vec::new();
            let mut ptrs: Vec<usize> = (0..n_revs)
                .map(|r| {
                    aligned_revs[r]
                        .partition_point(|&p| p < (step_start as f64) + offsets[r])
                        .saturating_sub(1)
                })
                .collect();
            for b in step_start..win_end {
                let mut acc = 0.0f64;
                for r in 0..n_revs {
                    let (np, _, dist) =
                        nearest_in_sorted(&aligned_revs[r], ptrs[r], (b as f64) + offsets[r]);
                    ptrs[r] = np;
                    acc += qualities[r] * llr_from_distance(dist);
                }
                if acc > 0.0 {
                    prelim_peaks.push(b);
                }
            }

            if prelim_peaks.len() >= 4 {
                for r in 0..n_revs {
                    let cur_score = match_score(&aligned_revs[r], &prelim_peaks, offsets[r]);
                    if cur_score < 0.55 {
                        let mut best_shift = 0.0f64;
                        let mut best_score = cur_score;
                        for &s in SLIP_SHIFTS {
                            let sc = match_score(&aligned_revs[r], &prelim_peaks, offsets[r] + s);
                            if sc > best_score {
                                best_score = sc;
                                best_shift = s;
                            }
                        }
                        if best_shift != 0.0 && best_score >= 0.75f64.max(cur_score + 0.25) {
                            let mut candidate_off = offsets[r] + best_shift;
                            let mut fine_res = Vec::new();
                            let mut pos = aligned_revs[r]
                                .partition_point(|&p| p < (prelim_peaks[0] as f64) + candidate_off)
                                .saturating_sub(1);
                            for &b in &prelim_peaks {
                                let (np, diff, dist) = nearest_in_sorted(
                                    &aligned_revs[r],
                                    pos,
                                    (b as f64) + candidate_off,
                                );
                                pos = np;
                                if dist <= 0.4 {
                                    fine_res.push(diff);
                                }
                            }
                            if fine_res.len() >= 4 {
                                candidate_off += median(&mut fine_res);
                            }
                            offsets[r] = candidate_off;
                            qualities[r] = base_weights[r]
                                * window_quality(
                                    &aligned_revs[r],
                                    step_start,
                                    win_end,
                                    offsets[r],
                                    codec,
                                );
                        }
                    }
                }
            }
        }

        let w_sum_raw: f64 = qualities.iter().sum();
        let w_sum = if w_sum_raw != 0.0 { w_sum_raw } else { 1.0 };
        let mut ptrs: Vec<usize> = (0..n_revs)
            .map(|r| {
                aligned_revs[r]
                    .partition_point(|&p| p < (step_start as f64) + offsets[r])
                    .saturating_sub(1)
            })
            .collect();
        let mut rev_residuals: Vec<Vec<f64>> = vec![Vec::new(); n_revs];

        for b in step_start..step_end {
            let mut llr_acc = 0.0f64;
            let mut off_num = 0.0f64;
            let mut off_den = 0.0f64;
            let mut diffs_at_b = Vec::with_capacity(n_revs);
            for r in 0..n_revs {
                let (np, diff, dist) =
                    nearest_in_sorted(&aligned_revs[r], ptrs[r], (b as f64) + offsets[r]);
                ptrs[r] = np;
                let w = qualities[r];
                llr_acc += w * llr_from_distance(dist);
                if dist <= 0.45 {
                    let density = (-(dist * dist) / denom).exp();
                    off_num += w * density * diff;
                    off_den += w * density;
                    diffs_at_b.push((r, diff, dist));
                }
            }
            let norm = (n_revs as f64) / w_sum;
            llrs[b] = llr_acc * norm;
            if off_den > 0.0 {
                mean_offsets[b] = (off_num / off_den).clamp(-0.25, 0.25);
            }
            if llrs[b] > 0.0 {
                for (r, diff, dist) in diffs_at_b {
                    if dist <= 0.35 {
                        rev_residuals[r].push(diff);
                    }
                }
            }
        }

        for r in 0..n_revs {
            if rev_residuals[r].len() >= 4 {
                let med = median(&mut rev_residuals[r]);
                offsets[r] += (0.3 * med).clamp(-0.15, 0.15);
            }
        }

        step_start += STEP_BITS;
    }

    (llrs, mean_offsets)
}

fn consensus_pulses(llrs: &[f64], mean_offsets: &[f64], codec: &str) -> Vec<f64> {
    let total = llrs.len();
    let mut active: Vec<bool> = llrs.iter().map(|&v| v > 0.0).collect();

    if codec != IBM_FM {
        let mut run_start = 0usize;
        while run_start < total {
            if !active[run_start] {
                run_start += 1;
                continue;
            }
            let mut run_end = run_start;
            while run_end < total && active[run_end] {
                run_end += 1;
            }
            if run_end - run_start > 1 {
                let run_len = run_end - run_start;
                let mut dp = vec![0.0f64; run_len + 1];
                let mut take = vec![false; run_len];
                for offset in 0..run_len {
                    let val = llrs[run_start + offset];
                    let with_cur = val + if offset >= 1 { dp[offset - 1] } else { 0.0 };
                    let without_cur = dp[offset];
                    if with_cur >= without_cur {
                        dp[offset + 1] = with_cur;
                        take[offset] = true;
                    } else {
                        dp[offset + 1] = without_cur;
                    }
                }
                for flag in &mut active[run_start..run_end] {
                    *flag = false;
                }
                let mut back = (run_len as isize) - 1;
                while back >= 0 {
                    let idx = back as usize;
                    if take[idx] {
                        active[run_start + idx] = true;
                        back -= 2;
                    } else {
                        back -= 1;
                    }
                }
            }
            run_start = run_end;
        }
    }

    let mut pulses = Vec::new();
    for (b, &is_one) in active.iter().enumerate() {
        if is_one {
            pulses.push((b as f64) + 0.25 * mean_offsets[b]);
        }
    }
    pulses
}

fn build_synthetic_flux(pulses: &[f64], bit_length: usize, clock: f64) -> Flux {
    let mut full_pulses: Vec<f64> = (-PRE_SYNC_BITS..0).step_by(2).map(|p| p as f64).collect();
    for &p in pulses {
        if p > -1.0 {
            full_pulses.push(p);
        }
    }
    let tail_start = (bit_length as f64).max(
        full_pulses
            .last()
            .map_or(bit_length as f64, |&last| last + 2.0),
    );
    let mut p = tail_start;
    let end = tail_start + POST_GAP_BITS;
    while p <= end {
        full_pulses.push(p);
        p += 2.0;
    }

    let ticks_per_bit = clock * SYNTH_SAMPLE_FREQ;
    let mut flux_list = Vec::with_capacity(full_pulses.len());
    flux_list.push(2.0 * ticks_per_bit);
    for pair in full_pulses.windows(2) {
        let delta = (pair[1] - pair[0]).max(0.5);
        flux_list.push(delta * ticks_per_bit);
    }
    let total: f64 = flux_list.iter().sum();
    Flux::new(vec![total], flux_list, SYNTH_SAMPLE_FREQ, true)
}

struct DecodedSynthetic {
    sec_bits: BitVec,
    mark: u8,
    data: Vec<u8>,
    check: Vec<u8>,
    data_start_bit: usize,
}

fn decode_synthetic_bits(
    bits: &BitVec,
    codec: &str,
    size: usize,
    expected_mark: u8,
) -> Option<DecodedSynthetic> {
    if codec == IBM_MFM {
        let bit_len = (4 + size + 2) * 16;
        for offs in bits.search(&ibm::mfm_sync_pattern()) {
            if offs + bit_len > bits.len() {
                continue;
            }
            let sec_bits = bits.slice(offs, bit_len);
            let raw_bytes = ibm::decode(&sec_bits.to_bytes());
            let mark = raw_bytes[3];
            if mark != ibm::MARK_DAM && mark != ibm::MARK_DDAM {
                continue;
            }
            let data = raw_bytes[4..4 + size].to_vec();
            let check = raw_bytes[4 + size..6 + size].to_vec();
            return Some(DecodedSynthetic {
                sec_bits,
                mark,
                data,
                check,
                data_start_bit: 4 * 16,
            });
        }
        return None;
    }
    if codec == IBM_FM {
        let bit_len = (1 + size + 2) * 16;
        for offs in bits.search(&ibm::fm_sync_prefix_pattern()) {
            let s = offs + 16;
            if s + bit_len > bits.len() {
                continue;
            }
            let clock = ibm::decode(&bits.slice_to_bytes(s - 1, 16))[0];
            if clock != 0xc7 {
                continue;
            }
            let sec_bits = bits.slice(s, bit_len);
            let raw_bytes = ibm::decode(&sec_bits.to_bytes());
            let mark = raw_bytes[0];
            if mark != expected_mark
                && mark != ibm::MARK_DAM
                && mark != ibm::MARK_DDAM
                && mark != ibm::MARK_DAM_TRS80_DIR
            {
                continue;
            }
            let data = raw_bytes[1..1 + size].to_vec();
            let check = raw_bytes[1 + size..3 + size].to_vec();
            return Some(DecodedSynthetic {
                sec_bits,
                mark,
                data,
                check,
                data_start_bit: 16,
            });
        }
        return None;
    }
    if codec == AMIGA {
        let bit_len = 544 * 16;
        for offs in bits.search(&amiga::sync_pattern()) {
            if offs + bit_len > bits.len() {
                continue;
            }
            let sec_bits = bits.slice(offs, bit_len);
            let sec = sec_bits.to_bytes();
            let header = amiga::decode(&sec[4..12]);
            if header[0] != 0xff {
                continue;
            }
            let label = amiga::decode(&sec[12..44]);
            let hsum_b = amiga::decode(&sec[44..52]);
            let hsum = u32::from_be_bytes([hsum_b[0], hsum_b[1], hsum_b[2], hsum_b[3]]);
            let mut hdr_label = Vec::with_capacity(20);
            hdr_label.extend_from_slice(&header);
            hdr_label.extend_from_slice(&label);
            if hsum != amiga::checksum(&hdr_label) {
                continue;
            }
            let check = amiga::decode(&sec[52..60]);
            let data = amiga::decode(&sec[60..1084]);
            return Some(DecodedSynthetic {
                sec_bits,
                mark: 0,
                data,
                check,
                data_start_bit: 52 * 8,
            });
        }
        return None;
    }
    None
}

fn decode_sector_bits(sec_bits: &BitVec, codec: &str, size: usize) -> (u8, Vec<u8>, Vec<u8>) {
    if codec == IBM_MFM {
        let raw_bytes = ibm::decode(&sec_bits.to_bytes());
        return (
            raw_bytes[3],
            raw_bytes[4..4 + size].to_vec(),
            raw_bytes[4 + size..6 + size].to_vec(),
        );
    }
    if codec == IBM_FM {
        let raw_bytes = ibm::decode(&sec_bits.to_bytes());
        return (
            raw_bytes[0],
            raw_bytes[1..1 + size].to_vec(),
            raw_bytes[1 + size..3 + size].to_vec(),
        );
    }
    let sec = sec_bits.to_bytes();
    (
        0,
        amiga::decode(&sec[60..1084]),
        amiga::decode(&sec[52..60]),
    )
}

fn erasure_decode(
    sec_bits: &BitVec,
    llrs: &[f64],
    codec: &str,
    size: usize,
    data_start_bit: usize,
    n_revs: usize,
    max_erasure_bits: usize,
) -> Option<(u8, Vec<u8>, Vec<u8>, usize)> {
    if max_erasure_bits == 0 || sec_bits.len() != llrs.len() {
        return None;
    }
    let end_bit = if codec == AMIGA {
        1084 * 8
    } else {
        sec_bits.len()
    };
    let first_odd = if (data_start_bit & 1) != 0 {
        data_start_bit
    } else {
        data_start_bit + 1
    };
    let mut uncertain: Vec<(f64, usize)> = (first_odd..end_bit)
        .step_by(2)
        .map(|b| (llrs[b].abs() / (n_revs as f64), b))
        .filter(|&(c, _)| c < LOW_CONF_THRESHOLD)
        .collect();

    if uncertain.is_empty() || uncertain.len() > MAX_UNCERTAIN_FOR_ERASURE {
        return None;
    }
    uncertain.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let positions: Vec<usize> = uncertain
        .into_iter()
        .take(max_erasure_bits)
        .map(|(_, b)| b)
        .collect();

    let mut trial = sec_bits.clone();
    let k_max = positions.len();
    for flips in 1..=k_max {
        let mut indices: Vec<usize> = (0..flips).collect();
        loop {
            for &idx in &indices {
                trial.toggle(positions[idx]);
            }
            let (mark, data, check) = decode_sector_bits(&trial, codec, size);
            if verify_sector(codec, mark, &data, &check) {
                return Some((mark, data, check, flips));
            }
            for &idx in &indices {
                trial.toggle(positions[idx]);
            }
            // Advance combination.
            let mut i = flips;
            while i > 0 {
                i -= 1;
                if indices[i] != i + k_max - flips {
                    break;
                }
                if i == 0 {
                    indices[0] = k_max;
                    break;
                }
            }
            if indices[0] == k_max {
                break;
            }
            indices[i] += 1;
            for j in (i + 1)..flips {
                indices[j] = indices[j - 1] + 1;
            }
        }
    }
    None
}

fn confidence_stats(
    llrs: &[f64],
    data_start_bit: usize,
    codec: &str,
    n_revs: usize,
) -> (f64, f64, usize) {
    let end_bit = llrs
        .len()
        .min(if codec == AMIGA { 1084 * 8 } else { llrs.len() });
    let first_odd = if (data_start_bit & 1) != 0 {
        data_start_bit
    } else {
        data_start_bit + 1
    };
    let mut count = 0usize;
    let mut sum = 0.0f64;
    let mut min_v = f64::INFINITY;
    let mut low = 0usize;
    for b in (first_odd..end_bit).step_by(2) {
        let c = llrs[b].abs() / (n_revs as f64);
        count += 1;
        sum += c;
        if c < min_v {
            min_v = c;
        }
        if c < LOW_CONF_THRESHOLD {
            low += 1;
        }
    }
    if count == 0 {
        return (0.0, 0.0, 0);
    }
    (sum / (count as f64), min_v, low)
}

pub fn soft_stack_sector(
    observations: &[&SectorFlux],
    size: usize,
    pll: Option<&Pll>,
    max_erasure_bits: usize,
    weights: Option<&[f64]>,
) -> Option<SoftFluxResult> {
    if weights.is_some_and(|ws| ws.len() != observations.len()) {
        return None;
    }
    let first_valid = observations
        .iter()
        .find(|obs| obs.id_crc_ok && !obs.deltas.is_empty())?;
    let valid_count = observations
        .iter()
        .filter(|obs| obs.id_crc_ok && !obs.deltas.is_empty())
        .count();
    if valid_count < MIN_REVOLUTIONS {
        return None;
    }

    let codec = first_valid.codec.as_str();
    let bit_length = first_valid.bit_length;
    let clock = first_valid.clock;
    let mark = first_valid.mark;
    if bit_length == 0 || bit_length > 200_000 || !clock.is_finite() || clock <= 0.0 {
        return None;
    }

    let mut aligned_revs = Vec::new();
    let mut aligned_weights = Vec::new();
    for (idx, &obs) in observations.iter().enumerate() {
        let w = weights.map_or(1.0, |ws| ws[idx]);
        if !obs.id_crc_ok
            || obs.deltas.is_empty()
            || obs.codec != codec
            || obs.bit_length != bit_length
        {
            continue;
        }
        let pulses = pulse_positions(obs);
        if let Some(aligned) = align_to_sync(&pulses, codec, obs.mark) {
            aligned_revs.push(aligned);
            aligned_weights.push(w.max(0.01));
        }
    }

    if aligned_revs.len() < MIN_REVOLUTIONS {
        return None;
    }

    let n_revs = aligned_revs.len();
    let (llrs, mean_offsets) =
        pool_bitcell_llrs(&aligned_revs, bit_length, codec, &aligned_weights);
    let pulses = consensus_pulses(&llrs, &mean_offsets, codec);
    if pulses.len() < 16 {
        return None;
    }

    let synth_flux = build_synthetic_flux(&pulses, bit_length, clock);
    let raw = PllTrack::new(clock, &synth_flux, None, pll, None);
    let DecodedSynthetic {
        sec_bits,
        mark: dec_mark,
        data,
        check,
        data_start_bit,
    } = decode_synthetic_bits(&raw.bits, codec, size, mark)?;

    let (mean_conf, min_conf, low_bits) = confidence_stats(&llrs, data_start_bit, codec, n_revs);

    if verify_sector(codec, dec_mark, &data, &check) {
        return Some(SoftFluxResult {
            data,
            check,
            mark: dec_mark,
            method: SOFT_FLUX,
            revolutions_used: n_revs,
            erasure_flips: 0,
            mean_confidence: mean_conf,
            min_confidence: min_conf,
            low_confidence_bits: low_bits,
        });
    }

    let cap = max_erasure_bits.min(MAX_ERASURE_BITS);
    if let Some((e_mark, e_data, e_check, flips)) =
        erasure_decode(&sec_bits, &llrs, codec, size, data_start_bit, n_revs, cap)
    {
        return Some(SoftFluxResult {
            data: e_data,
            check: e_check,
            mark: e_mark,
            method: SOFT_FLUX_ERASURE,
            revolutions_used: n_revs,
            erasure_flips: flips,
            mean_confidence: mean_conf,
            min_confidence: min_conf,
            low_confidence_bits: low_bits,
        });
    }

    None
}
