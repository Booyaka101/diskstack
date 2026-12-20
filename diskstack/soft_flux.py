"""Soft-decision flux-transition LLR pooling for unresolved sectors.

When hard-decoding each revolution independently fails CRC on every attempt and
byte-wise voting cannot recover the sector (for example because a 1-bitcell
slip shifts all subsequent bytes on each revolution), this module aligns the
raw inter-pulse flux streams at the sector's DAM/sync anchor, pools weighted
Gaussian timing densities into per-bitcell log-likelihood ratios (LLRs),
synthesises a denoised flux track for Greaseweazle's ``PLLTrack``, and accepts
the result only when ``verify_sector()`` passes the on-disk CRC/checksum.

If the denoised synthetic track still fails CRC due to a small number of
marginal transitions, bounded erasure-list decoding flips combinations of up to
``MAX_ERASURE_BITS`` (4) lowest-confidence data bitcells and accepts only when
``verify_sector()`` passes.
"""

from __future__ import annotations

import bisect
import itertools
import math
import statistics
import struct
from dataclasses import dataclass
from typing import Dict, List, Optional, Sequence, Tuple

from bitarray import bitarray

from diskstack._vendor.greaseweazle.codec.amiga import amigados
from diskstack._vendor.greaseweazle.codec.ibm import ibm
from diskstack._vendor.greaseweazle.flux import Flux
from diskstack._vendor.greaseweazle.track import PLL, PLLTrack

IBM_FM = 'ibm.fm'
IBM_MFM = 'ibm.mfm'
AMIGA = 'amiga'

SOFT_FLUX = 'soft_flux'
SOFT_FLUX_ERASURE = 'soft_flux_erasure'

MIN_REVOLUTIONS = 2
MAX_ERASURE_BITS = 4

# Sigma chosen so exp(-d^2 / (2 * sigma^2)) == 0.5 at the half-bitcell boundary
# d == 0.5, giving LLR == 0 right at the decision boundary.
DEFAULT_SIGMA = 0.5 / math.sqrt(2.0 * math.log(2.0))
_TWO_SIGMA_SQ = 2.0 * DEFAULT_SIGMA * DEFAULT_SIGMA

# Symmetric drop/spurious probability floor for per-revolution LLR clipping.
_PROB_EPS = 0.03

# Per-revolution normalized |LLR| below which a data bitcell is considered
# uncertain.  A single clean revolution contributes log(0.97 / 0.03) ~= 3.48.
LOW_CONF_THRESHOLD = 1.5

# Refuse erasure-list bit-flipping when too many data bitcells are uncertain:
# trying 4 flips across hundreds of scrambled bits cannot legitimately recover
# the sector and would only invite a CRC-16 false positive.
MAX_UNCERTAIN_FOR_ERASURE = 16

# Extraction padding (in bitcells) around [start_bit, end_bit] so sync pulses
# and trailing CRC transitions are always captured even under local jitter.
FLUX_MARGIN_BITS = 24

# Synthetic track framing so PLLTrack locks cleanly before bitcell 0.
_PRE_SYNC_BITS = 192
_POST_GAP_BITS = 32
_SYNTH_SAMPLE_FREQ = 40e6

# Exact ideal pulse positions (in bitcells from sector anchor 0) for syncs.
_MFM_SYNC_PULSES = (1, 5, 8, 12, 15, 17, 21, 24, 28, 31, 33, 37, 40, 44, 47)
_AMIGA_SYNC_PULSES = (1, 5, 8, 12, 15, 17, 21, 24, 28, 31)
_FM_PRESYNC_PULSES = (-16, -14, -12, -10, -8, -6, -4, -2)

# Sliding-window parameters for local drift tracking and slip re-locking.
_STEP_BITS = 32
_WINDOW_BITS = 64
_SLIP_SHIFTS = (-2.0, -1.5, -1.0, -0.5, 0.5, 1.0, 1.5, 2.0)


@dataclass(frozen=True)
class SectorFlux:
    """Raw inter-pulse flux timing anchored to one sector's DAM/sync."""

    deltas: Tuple[float, ...]
    anchor_offset: float
    bit_length: int
    clock: float
    time_per_rev: float
    codec: str
    mark: int
    id_crc_ok: bool


@dataclass(frozen=True)
class SoftFluxResult:
    """Verified sector recovered by soft-decision flux pulse pooling."""

    data: bytes
    check: bytes
    mark: int
    method: str
    revolutions_used: int
    erasure_flips: int
    mean_confidence: float
    min_confidence: float
    low_confidence_bits: int

    def confidence_report(self) -> Dict[str, object]:
        """JSON-serialisable confidence summary for the sector report."""
        return {
            'mean_llr': round(self.mean_confidence, 4),
            'min_llr': round(self.min_confidence, 4),
            'low_confidence_bits': self.low_confidence_bits,
            'erasure_flips': self.erasure_flips,
            'revolutions_used': self.revolutions_used,
        }


def _effective_freq(flux: Flux, time_per_rev: Optional[float]) -> float:
    freq = flux.sample_freq
    if time_per_rev is not None:
        freq *= flux.time_per_rev / time_per_rev
    return freq


def build_timing_index(flux: Flux, raw: PLLTrack,
                       time_per_rev: Optional[float]
                       ) -> Tuple[List[float], List[float], float]:
    """Precompute cumulative flux arrival times and PLL bitcell times.

    Only called on tracks that contain at least one failed sector.
    """
    freq = _effective_freq(flux, time_per_rev)
    flux_times = list(itertools.accumulate(x / freq for x in flux.list))
    _, timearray = raw.get_all_data()
    bit_times = list(itertools.accumulate(timearray))
    return flux_times, bit_times, freq


def extract_sector_flux(flux: Flux,
                        flux_times: Sequence[float],
                        bit_times: Sequence[float],
                        freq: float,
                        start_bit: int,
                        end_bit: int,
                        *,
                        clock: float,
                        time_per_rev: float,
                        codec: str,
                        mark: int,
                        id_crc_ok: bool) -> Optional[SectorFlux]:
    """Slice raw inter-pulse deltas covering ``[start_bit, end_bit]``.

    ``deltas`` are expressed in nominal bitcell units (``dt / clock``).
    Pulse 0 sits at ``anchor_offset`` bitcells relative to ``start_bit``, and
    pulse ``k`` sits at ``anchor_offset + sum(deltas[:k])``.
    """
    if not flux_times or not bit_times or start_bit < 0 or end_bit <= start_bit:
        return None
    if end_bit > len(bit_times) or clock <= 0 or freq <= 0:
        return None

    t_start = bit_times[start_bit - 1] if start_bit > 0 else 0.0
    t_end = bit_times[end_bit - 1]
    bit_length = end_bit - start_bit
    local_clock = (t_end - t_start) / bit_length
    # Use the PLL's locked local bitcell period when within +-15% of nominal
    # so captures written on slightly fast/slow drives align without drift.
    if not (0.85 * clock <= local_clock <= 1.15 * clock):
        local_clock = clock
    margin = FLUX_MARGIN_BITS * local_clock

    lo = bisect.bisect_left(flux_times, t_start - margin)
    hi = bisect.bisect_right(flux_times, t_end + margin)
    if hi - lo < 8:
        return None

    scale = 1.0 / (freq * local_clock)
    anchor_offset = (flux_times[lo] - t_start) / local_clock
    deltas = tuple(flux.list[i] * scale for i in range(lo + 1, hi))
    return SectorFlux(
        deltas=deltas,
        anchor_offset=anchor_offset,
        bit_length=bit_length,
        clock=clock,
        time_per_rev=time_per_rev,
        codec=codec,
        mark=mark,
        id_crc_ok=id_crc_ok,
    )


def _pulse_positions(obs: SectorFlux) -> List[float]:
    pos = obs.anchor_offset
    out = [pos]
    for delta in obs.deltas:
        pos += delta
        out.append(pos)
    return out


def _sync_pulses(codec: str, mark: int) -> Tuple[int, ...]:
    if codec == IBM_MFM:
        return _MFM_SYNC_PULSES
    if codec == AMIGA:
        return _AMIGA_SYNC_PULSES
    # IBM FM: pre-sync 0x00 byte (0xAAAA) followed by the FM mark with clock 0xC7.
    mark_bits = bitarray(endian='big')
    mark_bits.frombytes(ibm.sync(mark, 0xc7))
    mark_pulses = tuple(i for i, bit in enumerate(mark_bits) if bit)
    return _FM_PRESYNC_PULSES + mark_pulses


def _nearest_distance(pulses: Sequence[float], target: float) -> Tuple[float, float]:
    """Return ``(signed_diff, abs_diff)`` for the pulse closest to ``target``."""
    idx = bisect.bisect_left(pulses, target)
    best_diff = float('inf')
    best_abs = float('inf')
    if idx < len(pulses):
        diff = pulses[idx] - target
        if abs(diff) < best_abs:
            best_diff, best_abs = diff, abs(diff)
    if idx > 0:
        diff = pulses[idx - 1] - target
        if abs(diff) < best_abs:
            best_diff, best_abs = diff, abs(diff)
    return best_diff, best_abs


def _align_to_sync(pulses: List[float], codec: str,
                   mark: int) -> Optional[List[float]]:
    """Shift ``pulses`` so the known DAM/sync pattern lands on exact bitcells.

    Returns ``None`` if the revolution does not exhibit a valid sync anchor.
    """
    ideal = _sync_pulses(codec, mark)
    if not ideal or not pulses:
        return None

    # Coarse search over [-4.0, +4.0] bitcells in 0.25-bitcell steps.
    best_shift = 0.0
    best_score = -1.0
    for step in range(-16, 17):
        shift = step * 0.25
        score = 0.0
        for target in ideal:
            _, dist = _nearest_distance(pulses, target + shift)
            if dist <= 0.45:
                score += math.exp(-(dist * dist) / _TWO_SIGMA_SQ)
        if score > best_score:
            best_score = score
            best_shift = shift

    # Fine refinement using median residual of matched sync pulses.
    residuals = []
    for target in ideal:
        diff, dist = _nearest_distance(pulses, target + best_shift)
        if dist <= 0.45:
            residuals.append(diff)

    min_matches = max(6, int(math.ceil(0.75 * len(ideal))))
    if len(residuals) < min_matches:
        return None

    fine_shift = best_shift + statistics.median(residuals)
    aligned = [p - fine_shift for p in pulses]

    # Final verification that the aligned anchor actually matches the sync.
    matched = sum(1 for target in ideal
                  if _nearest_distance(aligned, target)[1] <= 0.45)
    if matched < min_matches:
        return None
    return aligned


def _window_quality(pulses: Sequence[float], start: int, end: int,
                    offset: float, codec: str) -> float:
    """Local pulse-train quality in ``[0.15, 1.0]`` for one revolution window.

    Revolutions whose inter-pulse deltas stay within the codec's legal RLL
    range and close to integer bitcells get higher weight than revolutions
    experiencing a local dropout, glitch, or heavy jitter.
    """
    lo = bisect.bisect_left(pulses, start + offset)
    hi = bisect.bisect_right(pulses, end + offset)
    if hi - lo < 3:
        return 0.15

    min_delta, max_delta = (0.6, 2.4) if codec == IBM_FM else (1.5, 4.5)
    legal = 0
    jitter_sum = 0.0
    total = hi - lo - 1
    for i in range(lo, hi - 1):
        delta = pulses[i + 1] - pulses[i]
        if min_delta <= delta <= max_delta:
            legal += 1
        jitter_sum += abs(delta - round(delta))

    legal_ratio = legal / total
    mean_jitter = jitter_sum / total
    quality = legal_ratio * max(0.2, 1.0 - 1.5 * mean_jitter)
    return max(0.15, min(1.0, quality))


def _llr_from_distance(dist: float) -> float:
    if dist > 1.25:
        p1 = _PROB_EPS
    else:
        p1 = math.exp(-(dist * dist) / _TWO_SIGMA_SQ)
        p1 = max(_PROB_EPS, min(1.0 - _PROB_EPS, p1))
    return math.log(p1 / (1.0 - p1))


def _nearest_in_sorted(pulses: Sequence[float], pos: int,
                       target: float) -> Tuple[int, float, float]:
    """Advance ``pos`` to track ``target`` and return ``(pos, signed, abs)``."""
    n = len(pulses)
    while pos + 1 < n and pulses[pos + 1] < target:
        pos += 1
    best_diff = float('inf')
    best_abs = float('inf')
    if pos < n:
        diff = pulses[pos] - target
        if abs(diff) < best_abs:
            best_diff, best_abs = diff, abs(diff)
    if pos + 1 < n:
        diff = pulses[pos + 1] - target
        if abs(diff) < best_abs:
            best_diff, best_abs = diff, abs(diff)
    return pos, best_diff, best_abs


def _match_score(pulses: Sequence[float], consensus_bits: Sequence[int],
                 shift: float) -> float:
    """Fraction of consensus transitions matched within +-0.4 bitcells."""
    if not consensus_bits:
        return 0.0
    pos = bisect.bisect_left(pulses, consensus_bits[0] + shift)
    pos = max(0, pos - 1)
    score = 0.0
    for b in consensus_bits:
        pos, _, dist = _nearest_in_sorted(pulses, pos, b + shift)
        if dist <= 0.45:
            score += math.exp(-(dist * dist) / _TWO_SIGMA_SQ)
    return score / len(consensus_bits)


def _pool_bitcell_llrs(aligned_revs: Sequence[List[float]],
                       bit_length: int,
                       codec: str,
                       base_weights: Sequence[float]
                       ) -> Tuple[List[float], List[float]]:
    """Pool aligned revolution pulse streams into per-bitcell LLRs and offsets.

    Tracks per-revolution local phase offset across sliding windows so both
    slow intra-revolution motor drift and sudden 1-bitcell slips on individual
    revolutions re-lock smoothly to the consensus timeline.
    """
    n_revs = len(aligned_revs)
    offsets = [0.0] * n_revs
    llrs = [0.0] * bit_length
    mean_offsets = [0.0] * bit_length

    for step_start in range(0, bit_length, _STEP_BITS):
        step_end = min(bit_length, step_start + _STEP_BITS)
        win_end = min(bit_length, step_start + _WINDOW_BITS)

        # Compute local quality weights for this window.
        qualities = [
            base_weights[r] * _window_quality(aligned_revs[r], step_start,
                                              win_end, offsets[r], codec)
            for r in range(n_revs)
        ]

        # Preliminary consensus over [step_start, win_end) for slip re-locking.
        if step_start > 0 and n_revs >= 3:
            prelim_peaks: List[int] = []
            ptrs = [
                max(0, bisect.bisect_left(aligned_revs[r],
                                          step_start + offsets[r]) - 1)
                for r in range(n_revs)
            ]
            for b in range(step_start, win_end):
                acc = 0.0
                for r in range(n_revs):
                    ptrs[r], _, dist = _nearest_in_sorted(
                        aligned_revs[r], ptrs[r], b + offsets[r])
                    acc += qualities[r] * _llr_from_distance(dist)
                if acc > 0.0:
                    prelim_peaks.append(b)

            if len(prelim_peaks) >= 4:
                for r in range(n_revs):
                    cur_score = _match_score(aligned_revs[r], prelim_peaks,
                                             offsets[r])
                    if cur_score < 0.55:
                        best_shift = 0.0
                        best_score = cur_score
                        for s in _SLIP_SHIFTS:
                            sc = _match_score(aligned_revs[r], prelim_peaks,
                                              offsets[r] + s)
                            if sc > best_score:
                                best_score = sc
                                best_shift = s
                        if best_shift != 0.0 and best_score >= max(0.75, cur_score + 0.25):
                            candidate_off = offsets[r] + best_shift
                            # Fine-align sub-bitcell residual right away so
                            # fractional cumulative slips lock in one window.
                            fine_res = []
                            pos = max(0, bisect.bisect_left(
                                aligned_revs[r],
                                prelim_peaks[0] + candidate_off) - 1)
                            for b in prelim_peaks:
                                pos, diff, dist = _nearest_in_sorted(
                                    aligned_revs[r], pos, b + candidate_off)
                                if dist <= 0.4:
                                    fine_res.append(diff)
                            if len(fine_res) >= 4:
                                candidate_off += statistics.median(fine_res)
                            offsets[r] = candidate_off
                            qualities[r] = base_weights[r] * _window_quality(
                                aligned_revs[r], step_start, win_end,
                                offsets[r], codec)

        # Pool weighted LLRs across [step_start, step_end).
        w_sum = sum(qualities) or 1.0
        ptrs = [
            max(0, bisect.bisect_left(aligned_revs[r],
                                      step_start + offsets[r]) - 1)
            for r in range(n_revs)
        ]
        rev_residuals: List[List[float]] = [[] for _ in range(n_revs)]

        for b in range(step_start, step_end):
            llr_acc = 0.0
            off_num = 0.0
            off_den = 0.0
            diffs_at_b: List[Tuple[int, float, float]] = []
            for r in range(n_revs):
                ptrs[r], diff, dist = _nearest_in_sorted(
                    aligned_revs[r], ptrs[r], b + offsets[r])
                w = qualities[r]
                llr_acc += w * _llr_from_distance(dist)
                if dist <= 0.45:
                    density = math.exp(-(dist * dist) / _TWO_SIGMA_SQ)
                    off_num += w * density * diff
                    off_den += w * density
                    diffs_at_b.append((r, diff, dist))
            # Normalize by mean weight so LLR scales cleanly with revolution count.
            norm = n_revs / w_sum
            llrs[b] = llr_acc * norm
            if off_den > 0.0:
                mean_offsets[b] = max(-0.25, min(0.25, off_num / off_den))
            if llrs[b] > 0.0:
                for r, diff, dist in diffs_at_b:
                    if dist <= 0.35:
                        rev_residuals[r].append(diff)

        # Gently track smooth sub-bitcell motor drift per revolution.
        for r in range(n_revs):
            if len(rev_residuals[r]) >= 4:
                med = statistics.median(rev_residuals[r])
                nudge = max(-0.15, min(0.15, 0.3 * med))
                offsets[r] += nudge

    return llrs, mean_offsets


def _consensus_pulses(llrs: Sequence[float],
                      mean_offsets: Sequence[float],
                      codec: str) -> List[float]:
    """Select denoised consensus pulse positions from pooled bitcell LLRs.

    Enforces MFM RLL non-adjacency (no consecutive ``1`` bitcells) for MFM
    codecs while allowing adjacent ``1`` bitcells for FM.
    """
    n = len(llrs)
    active = [v > 0.0 for v in llrs]

    if codec != IBM_FM:
        # Resolve any illegal MFM adjacent 11 runs by keeping the higher-LLR
        # non-adjacent subset via greedy peak picking on each run.
        i = 0
        while i < n:
            if not active[i]:
                i += 1
                continue
            j = i
            while j < n and active[j]:
                j += 1
            if j - i > 1:
                # Dynamic programming for maximum-LLR independent set on [i, j).
                m = j - i
                dp = [0.0] * (m + 1)
                take = [False] * m
                for k in range(m):
                    val = llrs[i + k]
                    with_k = val + (dp[k - 1] if k >= 1 else 0.0)
                    without_k = dp[k]
                    if with_k >= without_k:
                        dp[k + 1] = with_k
                        take[k] = True
                    else:
                        dp[k + 1] = without_k
                for k in range(i, j):
                    active[k] = False
                k = m - 1
                while k >= 0:
                    if take[k]:
                        active[i + k] = True
                        k -= 2
                    else:
                        k -= 1
            i = j

    pulses: List[float] = []
    for b, is_one in enumerate(active):
        if is_one:
            # Blend slightly toward integer grid to prevent accumulated jitter.
            pulses.append(b + 0.25 * mean_offsets[b])
    return pulses


def _build_synthetic_flux(pulses: Sequence[float],
                          bit_length: int,
                          clock: float) -> Flux:
    """Wrap consensus sector pulses with clean pre-sync/post-gap into a Flux."""
    # Pre-sync: 192 bitcells of 0x00 (transitions every 2 bitcells at -192..-2).
    full_pulses = [float(p) for p in range(-_PRE_SYNC_BITS, 0, 2)]
    for p in pulses:
        if p > -1.0:
            full_pulses.append(p)
    tail_start = max(float(bit_length),
                     (full_pulses[-1] + 2.0) if full_pulses else float(bit_length))
    p = tail_start
    end = tail_start + _POST_GAP_BITS
    while p <= end:
        full_pulses.append(p)
        p += 2.0

    ticks_per_bit = clock * _SYNTH_SAMPLE_FREQ
    flux_list = [2.0 * ticks_per_bit]
    for a, b in itertools.pairwise(full_pulses):
        delta = max(0.5, b - a)
        flux_list.append(delta * ticks_per_bit)

    index_list = [sum(flux_list)]
    return Flux(index_list=index_list, flux_list=flux_list,
                sample_freq=_SYNTH_SAMPLE_FREQ, index_cued=True)


def _decode_synthetic_bits(bits: bitarray, codec: str, size: int,
                           expected_mark: int
                           ) -> Optional[Tuple[bitarray, int, bytes, bytes, int]]:
    """Locate and decode the sector inside a synthetic ``PLLTrack`` bitstream.

    Returns ``(sector_bits, mark, data, check, data_start_bit)`` or ``None``.
    """
    if codec == IBM_MFM:
        bit_len = (4 + size + 2) * 16
        for offs in bits.search(ibm.mfm_sync):
            if offs + bit_len > len(bits):
                continue
            sec_bits = bits[offs:offs + bit_len]
            raw_bytes = ibm.decode(sec_bits.tobytes())
            mark = raw_bytes[3]
            if mark not in (ibm.Mark.DAM, ibm.Mark.DDAM):
                continue
            data = raw_bytes[4:-2]
            check = raw_bytes[-2:]
            return sec_bits, mark, data, check, 4 * 16
        return None

    if codec == IBM_FM:
        bit_len = (1 + size + 2) * 16
        for offs in bits.search(ibm.fm_sync_prefix):
            s = offs + 16
            if s + bit_len > len(bits):
                continue
            clock = ibm.decode(bits[s - 1:s + 16 - 1].tobytes())[0]
            if clock != 0xc7:
                continue
            sec_bits = bits[s:s + bit_len]
            raw_bytes = ibm.decode(sec_bits.tobytes())
            mark = raw_bytes[0]
            if mark != expected_mark and mark not in (
                    ibm.Mark.DAM, ibm.Mark.DDAM, ibm.Mark.DAM_TRS80_DIR):
                continue
            data = raw_bytes[1:-2]
            check = raw_bytes[-2:]
            return sec_bits, mark, data, check, 16
        return None

    if codec == AMIGA:
        bit_len = 544 * 16
        for offs in bits.search(amigados.sync):
            if offs + bit_len > len(bits):
                continue
            sec_bits = bits[offs:offs + bit_len]
            sec = sec_bits.tobytes()
            header = amigados.decode(sec[4:12])
            if header[0] != 0xff:
                continue
            label = amigados.decode(sec[12:44])
            hsum, = struct.unpack('>I', amigados.decode(sec[44:52]))
            if hsum != amigados.checksum(header + label):
                continue
            check = amigados.decode(sec[52:60])
            data = amigados.decode(sec[60:1084])
            return sec_bits, 0, data, check, 52 * 8
        return None

    return None


def _decode_sector_bits(sec_bits: bitarray, codec: str,
                        size: int) -> Tuple[int, bytes, bytes]:
    if codec == IBM_MFM:
        raw_bytes = ibm.decode(sec_bits.tobytes())
        return raw_bytes[3], raw_bytes[4:4 + size], raw_bytes[4 + size:6 + size]
    if codec == IBM_FM:
        raw_bytes = ibm.decode(sec_bits.tobytes())
        return raw_bytes[0], raw_bytes[1:1 + size], raw_bytes[1 + size:3 + size]
    sec = sec_bits.tobytes()
    return 0, amigados.decode(sec[60:1084]), amigados.decode(sec[52:60])


def _erasure_decode(sec_bits: bitarray,
                    llrs: Sequence[float],
                    codec: str,
                    size: int,
                    data_start_bit: int,
                    n_revs: int,
                    max_erasure_bits: int,
                    verify) -> Optional[Tuple[int, bytes, bytes, int]]:
    """Bounded erasure-list bit-flip decoding on lowest-confidence data bits.

    Only flips data bitcells (odd indices in IBM FM/MFM and AmigaDOS raw MFM)
    after the sync/header, and only when the total count of uncertain data
    bitcells is small enough to avoid false-positive CRC matches on noise.
    """
    if max_erasure_bits <= 0 or len(sec_bits) != len(llrs):
        return None

    end_bit = 1084 * 8 if codec == AMIGA else len(sec_bits)
    # Data bitcells are odd indices (bit 1, 3, 5, ...) in big-endian bitarray.
    first_odd = data_start_bit if (data_start_bit & 1) else data_start_bit + 1
    scored = [(abs(llrs[b]) / n_revs, b) for b in range(first_odd, end_bit, 2)]
    uncertain = [item for item in scored if item[0] < LOW_CONF_THRESHOLD]

    if not uncertain or len(uncertain) > MAX_UNCERTAIN_FOR_ERASURE:
        return None

    uncertain.sort(key=lambda item: item[0])
    erasure_positions = [b for _, b in uncertain[:max_erasure_bits]]

    trial = sec_bits.copy()
    for flips in range(1, len(erasure_positions) + 1):
        for combo in itertools.combinations(erasure_positions, flips):
            for pos in combo:
                trial[pos] ^= 1
            mark, data, check = _decode_sector_bits(trial, codec, size)
            if verify(codec, mark, data, check):
                return mark, data, check, flips
            for pos in combo:
                trial[pos] ^= 1

    return None


def _confidence_stats(llrs: Sequence[float], data_start_bit: int,
                      codec: str, n_revs: int) -> Tuple[float, float, int]:
    end_bit = min(len(llrs), 1084 * 8 if codec == AMIGA else len(llrs))
    first_odd = data_start_bit if (data_start_bit & 1) else data_start_bit + 1
    confs = [abs(llrs[b]) / n_revs for b in range(first_odd, end_bit, 2)]
    if not confs:
        return 0.0, 0.0, 0
    low = sum(1 for c in confs if c < LOW_CONF_THRESHOLD)
    return sum(confs) / len(confs), min(confs), low


def soft_stack_sector(observations: Sequence[SectorFlux],
                      size: int,
                      *,
                      pll: Optional[PLL] = None,
                      max_erasure_bits: int = MAX_ERASURE_BITS,
                      weights: Optional[Sequence[float]] = None
                      ) -> Optional[SoftFluxResult]:
    """Recover an unresolved sector by soft-decision flux pulse pooling.

    Requires at least two revolutions sharing valid IDAM/DAM timing anchors.
    Returns ``None`` unless a CRC-verified payload is recovered.
    """
    valid = [obs for obs in observations if obs.id_crc_ok and obs.deltas]
    if len(valid) < MIN_REVOLUTIONS:
        return None

    codec = valid[0].codec
    bit_length = valid[0].bit_length
    clock = valid[0].clock
    mark = valid[0].mark

    if weights is not None and len(weights) != len(observations):
        raise ValueError('weights must match the length of observations')
    paired_weights = (list(weights) if weights is not None
                      else [1.0] * len(observations))
    filtered: List[Tuple[SectorFlux, float]] = [
        (obs, w) for obs, w in zip(observations, paired_weights, strict=True)
        if obs.id_crc_ok and obs.deltas and obs.codec == codec
        and obs.bit_length == bit_length
    ]
    if len(filtered) < MIN_REVOLUTIONS:
        return None

    aligned_revs: List[List[float]] = []
    aligned_weights: List[float] = []
    for obs, w in filtered:
        pulses = _pulse_positions(obs)
        aligned = _align_to_sync(pulses, codec, obs.mark)
        if aligned is not None:
            aligned_revs.append(aligned)
            aligned_weights.append(max(0.01, float(w)))

    if len(aligned_revs) < MIN_REVOLUTIONS:
        return None

    n_revs = len(aligned_revs)
    llrs, mean_offsets = _pool_bitcell_llrs(aligned_revs, bit_length, codec,
                                            aligned_weights)
    pulses = _consensus_pulses(llrs, mean_offsets, codec)
    if len(pulses) < 16:
        return None

    synth_flux = _build_synthetic_flux(pulses, bit_length, clock)
    raw = PLLTrack(clock=clock, data=synth_flux, time_per_rev=None, pll=pll)
    bits, _ = raw.get_all_data()

    decoded = _decode_synthetic_bits(bits, codec, size, mark)
    if decoded is None:
        return None

    from diskstack.candidates import verify_sector

    sec_bits, dec_mark, data, check, data_start_bit = decoded
    mean_conf, min_conf, low_bits = _confidence_stats(
        llrs, data_start_bit, codec, n_revs)

    if verify_sector(codec, dec_mark, data, check):
        return SoftFluxResult(
            data=data,
            check=check,
            mark=dec_mark,
            method=SOFT_FLUX,
            revolutions_used=n_revs,
            erasure_flips=0,
            mean_confidence=mean_conf,
            min_confidence=min_conf,
            low_confidence_bits=low_bits,
        )

    erased = _erasure_decode(
        sec_bits, llrs, codec, size, data_start_bit, n_revs,
        min(max_erasure_bits, MAX_ERASURE_BITS), verify_sector)
    if erased is not None:
        e_mark, e_data, e_check, flips = erased
        return SoftFluxResult(
            data=e_data,
            check=e_check,
            mark=e_mark,
            method=SOFT_FLUX_ERASURE,
            revolutions_used=n_revs,
            erasure_flips=flips,
            mean_confidence=mean_conf,
            min_confidence=min_conf,
            low_confidence_bits=low_bits,
        )

    return None


__all__ = [
    'FLUX_MARGIN_BITS',
    'LOW_CONF_THRESHOLD',
    'MAX_ERASURE_BITS',
    'MIN_REVOLUTIONS',
    'SOFT_FLUX',
    'SOFT_FLUX_ERASURE',
    'SectorFlux',
    'SoftFluxResult',
    'build_timing_index',
    'extract_sector_flux',
    'soft_stack_sector',
]
