"""Soft-decision flux-transition LLR pooling and bounded erasure decoding."""

from __future__ import annotations

import copy
import json
import random
from pathlib import Path
from typing import List, Sequence, Tuple

from bitarray import bitarray
from click.testing import CliRunner

from diskstack import cache, candidates, formats, report, soft_flux, stack
from diskstack._vendor.greaseweazle.codec.amiga import amigados
from diskstack._vendor.greaseweazle.codec.ibm import ibm
from diskstack._vendor.greaseweazle.flux import Flux
from diskstack._vendor.greaseweazle.image.scp import SCP
from diskstack._vendor.greaseweazle.track import PLLTrack
from diskstack.cli import main

FORMAT = 'ibm.360'
SECSZ = 512


def _make_ibm_track(fmt, cyl: int = 0, head: int = 0,
                    seed: int = 0x50F7) -> Tuple[object, bytes]:
    """Build a populated IBM MFM track and return ``(track, track_bytes)``."""
    rng = random.Random(seed)
    track = fmt.mk_track(cyl, head)
    raw = bytes(rng.randrange(256) for _ in range(len(track.sectors) * SECSZ))
    track.set_img_track(raw)
    return track, raw


def _find_ibm_dam_bit(bits: bitarray, target_sec_id: int) -> int:
    """Bitcell start offset of ``target_sec_id``'s DAM sync in ``bits``."""
    pending = None
    for offs in bits.search(ibm.mfm_sync):
        if offs + 8 * 16 > len(bits):
            continue
        mark = ibm.decode(bits[offs + 3 * 16:offs + 4 * 16].tobytes())[0]
        if mark == ibm.Mark.IDAM:
            _, _, sec_id, _ = ibm.decode(
                bits[offs + 4 * 16:offs + 8 * 16].tobytes())
            pending = sec_id
        elif mark in (ibm.Mark.DAM, ibm.Mark.DDAM) and pending is not None:
            if pending == target_sec_id:
                return offs
            pending = None
    raise AssertionError(f'sector {target_sec_id} not found in bitstream')


def _flux_from_bits(bits: bitarray, time_per_rev: float,
                    speed: float = 1.0) -> Flux:
    """Turn a track bitstream into a single-revolution 40 MHz Flux."""
    sample_freq = 40e6
    bit_ticks = (time_per_rev * speed / len(bits)) * sample_freq
    flux_list: List[float] = []
    acc = 0.0
    for bit in bits:
        acc += bit_ticks
        if bit:
            flux_list.append(acc)
            acc = 0.0
    total_ticks = len(bits) * bit_ticks
    if acc > 0.0:
        flux_list.append(acc)
    return Flux([total_ticks], flux_list, sample_freq, index_cued=True)


def _locate_pulse_at_bit(flux: Flux, target_bit: int,
                         total_bits: int) -> int:
    """Index in ``flux.list`` of the transition closest to ``target_bit``."""
    ticks_per_bit = flux.index_list[0] / total_bits
    target_ticks = target_bit * ticks_per_bit
    acc = 0.0
    best_i = 0
    best_dist = float('inf')
    for i, val in enumerate(flux.list):
        acc += val
        dist = abs(acc - target_ticks)
        if dist < best_dist:
            best_dist = dist
            best_i = i
    return best_i


def _inject_cumulative_slip(flux: Flux, bit_pos: int, total_bits: int,
                            slip_bitcells: float) -> Flux:
    """Stretch or shrink one inter-pulse interval so all later pulses slip."""
    out = copy.deepcopy(flux)
    ticks_per_bit = out.index_list[0] / total_bits
    idx = _locate_pulse_at_bit(out, bit_pos, total_bits)
    delta = slip_bitcells * ticks_per_bit
    out.list[idx] = max(ticks_per_bit * 1.5, out.list[idx] + delta)
    out.index_list[0] += delta
    return out


def _inject_peak_shift(flux: Flux, bit_pos: int, total_bits: int,
                       shift_bitcells: float) -> Flux:
    """Shift one pulse without moving subsequent transitions (zero-sum jitter)."""
    out = copy.deepcopy(flux)
    ticks_per_bit = out.index_list[0] / total_bits
    idx = _locate_pulse_at_bit(out, bit_pos, total_bits)
    delta = shift_bitcells * ticks_per_bit
    out.list[idx] += delta
    if idx + 1 < len(out.list):
        out.list[idx + 1] = max(ticks_per_bit * 0.5, out.list[idx + 1] - delta)
    return out


def _concat_revolutions(revs: Sequence[Flux]) -> Flux:
    """Concatenate single-revolution Flux objects into one multi-rev Flux."""
    combined = copy.deepcopy(revs[0])
    for rev in revs[1:]:
        combined.append(copy.deepcopy(rev))
    return combined


def _decode_ibm_flux(flux: Flux, proto, cyl: int, head: int,
                     source: Path) -> List[candidates.Candidate]:
    raw = PLLTrack(time_per_rev=proto.time_per_rev, clock=proto.clock,
                   data=flux)
    info = candidates.SourceInfo(path=source, kind='scp')
    inner = proto.raw if isinstance(proto, ibm.IBMTrack_Fixed) else proto
    expected = candidates._expected_ibm(proto)
    return list(candidates._ibm_flux_candidates(
        raw, inner, cyl, head, source, expected, info, flux=flux))


def test_baseline_captures_stay_byte_identical_and_use_byte_vote(
        decoded, tmp_path: Path):
    """Existing passing and byte-voted sectors must not change a single byte."""
    three = decoded.stacked()
    out = tmp_path / 'merged.img'
    formats.write_image(out, decoded.fmt, three.sector_data(),
                        three.bad_sectors())
    assert out.read_bytes() == decoded.source_image.read_bytes()

    byte_methods = {'majority', 'per_source_majority', 'cross_check'}
    for res in three.resolutions:
        if res.status == stack.VOTED:
            assert res.method in byte_methods
        assert res.confidence is None

    # Two captures with soft_flux=False leave the 6 scrambled sectors unresolved;
    # with soft_flux=True, 5 of those 6 are recovered bit-identically by CRC.
    two_byte = decoded.stacked('capture_a.scp', 'capture_b.scp',
                               soft_flux=False)
    assert two_byte.counts()[stack.UNRESOLVED] == 6
    assert report.reread_trackspecs(two_byte) == ['c=17-19:h=0']

    two = decoded.stacked('capture_a.scp', 'capture_b.scp')
    assert two.counts()[stack.UNRESOLVED] == 1
    assert report.reread_trackspecs(two) == ['c=18:h=0']
    orig = decoded.source_image.read_bytes()
    soft_recovered = [
        (i, r) for i, r in enumerate(two.resolutions)
        if r.method == soft_flux.SOFT_FLUX
    ]
    assert len(soft_recovered) == 5
    for idx, res in soft_recovered:
        assert res.verified
        assert res.confidence is not None
        assert res.data == orig[idx * SECSZ:(idx + 1) * SECSZ]


def test_cumulative_one_bitcell_slips_across_all_revolutions_recovered():
    """Every revolution slips 1 bitcell at a different offset; byte vote fails,
    soft_stack_sector() recovers the exact sector with valid CRC."""
    fmt = formats.get_format(FORMAT)
    track, raw_bytes = _make_ibm_track(fmt, cyl=2, head=0, seed=101)
    master = track.master_track()
    base_bits = bitarray(master.bits, endian='big')
    target_sec = 5
    expected_data = raw_bytes[(target_sec - 1) * SECSZ:target_sec * SECSZ]

    # Build 3 independent captures/revolutions with different index phases,
    # motor speeds, and a 1-bitcell cumulative slip at a different byte offset.
    specs = [
        (0, 1.012, 40, +1.0),
        (17321, 0.990, 160, -1.0),
        (41009, 1.004, 320, +1.0),
    ]
    all_cands: List[candidates.Candidate] = []
    sources: List[Path] = []
    for i, (phase, speed, slip_byte, slip_cells) in enumerate(specs):
        rotated = base_bits[phase:] + base_bits[:phase]
        dam_bit = _find_ibm_dam_bit(rotated, target_sec)
        flux = _flux_from_bits(rotated, master.time_per_rev, speed=speed)
        flux = _inject_cumulative_slip(
            flux, dam_bit + (4 + slip_byte) * 16, len(rotated), slip_cells)
        src = Path(f'slip_{i}.scp')
        sources.append(src)
        all_cands += _decode_ibm_flux(flux, track, 2, 0, src)

    sec_cands = [c for c in all_cands if c.sec_id == target_sec]
    assert len(sec_cands) == 3
    assert all(c.id_crc_ok and not c.data_crc_ok for c in sec_cands)
    assert all(c.flux is not None for c in sec_cands)

    # Confirm byte-wise voting fails completely on this sector.
    trials = stack._check_trials(sec_cands)
    for _, payload in stack.reconstructions(sec_cands):
        assert not any(
            candidates.verify_sector(candidates.IBM_MFM, m, payload, chk)
            for m, chk in trials)

    # Soft-decision flux pooling recovers it cleanly with valid CRC.
    res = stack.resolve((2, 0, target_sec), SECSZ, sec_cands)
    assert res.status == stack.VOTED
    assert res.method == soft_flux.SOFT_FLUX
    assert res.verified
    assert res.data == expected_data
    assert res.confidence is not None
    assert res.confidence['revolutions_used'] == 3
    assert res.confidence['erasure_flips'] == 0
    assert res.confidence['mean_llr'] > 2.0


def test_two_revolutions_with_peak_shift_timing_jitter_break_tie_via_llr():
    """With only 2 revolutions (50/50 byte tie), soft Gaussian LLR uses timing
    centering to recover the sector cleanly."""
    fmt = formats.get_format(FORMAT)
    track, raw_bytes = _make_ibm_track(fmt, cyl=4, head=1, seed=202)
    master = track.master_track()
    base_bits = bitarray(master.bits, endian='big')
    target_sec = 3
    expected_data = raw_bytes[(target_sec - 1) * SECSZ:target_sec * SECSZ]

    dam_bit = _find_ibm_dam_bit(base_bits, target_sec)
    flux_a = _flux_from_bits(base_bits, master.time_per_rev, speed=1.008)
    flux_a = _inject_peak_shift(
        flux_a, dam_bit + (4 + 80) * 16, len(base_bits), +0.62)

    flux_b = _flux_from_bits(base_bits, master.time_per_rev, speed=0.993)
    flux_b = _inject_peak_shift(
        flux_b, dam_bit + (4 + 310) * 16, len(base_bits), -0.62)

    cands = (_decode_ibm_flux(flux_a, track, 4, 1, Path('a.scp'))
             + _decode_ibm_flux(flux_b, track, 4, 1, Path('b.scp')))
    sec_cands = [c for c in cands if c.sec_id == target_sec]
    assert len(sec_cands) == 2
    assert all(c.id_crc_ok and not c.data_crc_ok for c in sec_cands)

    trials = stack._check_trials(sec_cands)
    for _, payload in stack.reconstructions(sec_cands):
        assert not any(
            candidates.verify_sector(candidates.IBM_MFM, m, payload, chk)
            for m, chk in trials)

    res = stack.resolve((4, 1, target_sec), SECSZ, sec_cands)
    assert res.status == stack.VOTED
    assert res.method == soft_flux.SOFT_FLUX
    assert res.verified
    assert res.data == expected_data
    assert res.confidence is not None
    assert res.confidence['revolutions_used'] == 2


def test_bounded_erasure_list_recovers_shared_marginal_bitcells():
    """When 2 transitions are pushed onto the decision boundary in every
    revolution, bounded erasure-list decoding (<= 4 bits) recovers the CRC."""
    fmt = formats.get_format(FORMAT)
    track, raw_bytes = _make_ibm_track(fmt, cyl=6, head=0, seed=303)
    master = track.master_track()
    base_bits = bitarray(master.bits, endian='big')
    target_sec = 7
    expected_data = raw_bytes[(target_sec - 1) * SECSZ:target_sec * SECSZ]
    dam_bit = _find_ibm_dam_bit(base_bits, target_sec)

    # Pick 2 odd (data) bitcells in the payload that currently hold transitions
    # ('1') and nudge their pulse right past the 0.5-bitcell boundary across
    # all 3 revolutions so the pooled consensus flips them with low |LLR|.
    marginal_bits: List[int] = []
    for offset_bytes in (75, 290):
        start = dam_bit + (4 + offset_bytes) * 16
        for b in range(start + 1, start + 64, 2):
            if base_bits[b] and not base_bits[b - 1] and not base_bits[b + 1]:
                marginal_bits.append(b)
                break
    assert len(marginal_bits) == 2

    revs: List[Flux] = []
    for shift in (0.56, 0.58, 0.54):
        flux = _flux_from_bits(base_bits, master.time_per_rev)
        for b in marginal_bits:
            flux = _inject_peak_shift(flux, b, len(base_bits), shift)
        revs.append(flux)

    multi = _concat_revolutions(revs)
    cands = _decode_ibm_flux(multi, track, 6, 0, Path('weak.scp'))
    sec_cands = [c for c in cands if c.sec_id == target_sec]
    assert len(sec_cands) == 3
    assert all(c.id_crc_ok and not c.data_crc_ok for c in sec_cands)

    # Without erasure-list decoding, pooled synthetic flux alone fails CRC.
    assert soft_flux.soft_stack_sector(
        [c.flux for c in sec_cands], SECSZ, max_erasure_bits=0) is None

    # With bounded erasure-list decoding (<= 4 bits), CRC passes cleanly.
    res = stack.resolve((6, 0, target_sec), SECSZ, sec_cands)
    assert res.status == stack.VOTED
    assert res.method == soft_flux.SOFT_FLUX_ERASURE
    assert res.verified
    assert res.data == expected_data
    assert res.confidence is not None
    assert 1 <= res.confidence['erasure_flips'] <= soft_flux.MAX_ERASURE_BITS


def test_erasure_bound_refuses_more_than_four_corrupted_bitcells():
    """More than 4 corrupted transitions across all reads must stay unresolved."""
    fmt = formats.get_format(FORMAT)
    track, _ = _make_ibm_track(fmt, cyl=7, head=0, seed=404)
    master = track.master_track()
    base_bits = bitarray(master.bits, endian='big')
    target_sec = 2
    dam_bit = _find_ibm_dam_bit(base_bits, target_sec)

    marginal_bits: List[int] = []
    for offset_bytes in (30, 90, 150, 210, 270, 330):
        start = dam_bit + (4 + offset_bytes) * 16
        for b in range(start + 1, start + 64, 2):
            if base_bits[b] and not base_bits[b - 1] and not base_bits[b + 1]:
                marginal_bits.append(b)
                break
    assert len(marginal_bits) == 6

    revs: List[Flux] = []
    for shift in (0.58, 0.56, 0.60):
        flux = _flux_from_bits(base_bits, master.time_per_rev)
        for b in marginal_bits:
            flux = _inject_peak_shift(flux, b, len(base_bits), shift)
        revs.append(flux)

    multi = _concat_revolutions(revs)
    cands = _decode_ibm_flux(multi, track, 7, 0, Path('too_weak.scp'))
    sec_cands = [c for c in cands if c.sec_id == target_sec]
    assert len(sec_cands) == 3

    res = stack.resolve((7, 0, target_sec), SECSZ, sec_cands)
    assert res.status == stack.UNRESOLVED
    assert not res.verified
    assert res.confidence is None


def test_corrupt_noise_does_not_false_pass_crc():
    """Unrecoverable random noise and mismatched CRCs must never pass."""
    fmt = formats.get_format(FORMAT)
    track, _ = _make_ibm_track(fmt, cyl=8, head=0, seed=505)
    master = track.master_track()
    base_bits = bitarray(master.bits, endian='big')
    target_sec = 4
    dam_bit = _find_ibm_dam_bit(base_bits, target_sec)

    # Case 1: Heavy random scramble across 48 bytes differently per revolution.
    revs: List[Flux] = []
    for seed in range(3):
        rng = random.Random(900 + seed)
        damaged = bitarray(base_bits, endian='big')
        start = dam_bit + (4 + 60) * 16
        end = start + 48 * 16
        damaged[start:end] = bitarray(
            [rng.randint(0, 1) for _ in range(end - start)], endian='big')
        revs.append(_flux_from_bits(damaged, master.time_per_rev))

    cands = _decode_ibm_flux(
        _concat_revolutions(revs), track, 8, 0, Path('noise.scp'))
    sec_cands = [c for c in cands if c.sec_id == target_sec]
    assert len(sec_cands) == 3
    res = stack.resolve((8, 0, target_sec), SECSZ, sec_cands)
    assert res.status == stack.UNRESOLVED
    assert not res.verified

    # Case 2: All revolutions agree cleanly on wrong CRC bytes -> must reject.
    bad_crc_bits = bitarray(base_bits, endian='big')
    crc_start = dam_bit + (4 + SECSZ) * 16
    bad_crc_bits[crc_start + 1] ^= 1
    bad_crc_bits[crc_start + 5] ^= 1
    bad_crc_bits[crc_start + 9] ^= 1
    bad_crc_bits[crc_start + 13] ^= 1
    bad_crc_bits[crc_start + 17] ^= 1
    same_revs = [_flux_from_bits(bad_crc_bits, master.time_per_rev)
                 for _ in range(3)]
    cands2 = _decode_ibm_flux(
        _concat_revolutions(same_revs), track, 8, 0, Path('badcrc.scp'))
    sec_cands2 = [c for c in cands2 if c.sec_id == target_sec]
    assert len(sec_cands2) == 3
    assert soft_flux.soft_stack_sector(
        [c.flux for c in sec_cands2], SECSZ) is None


def test_requires_two_distinct_valid_anchored_revolutions():
    """Soft flux pooling requires >=2 distinct revolutions with valid anchors."""
    fmt = formats.get_format(FORMAT)
    track, _ = _make_ibm_track(fmt, cyl=1, head=0, seed=606)
    master = track.master_track()
    base_bits = bitarray(master.bits, endian='big')
    target_sec = 1
    dam_bit = _find_ibm_dam_bit(base_bits, target_sec)

    flux = _flux_from_bits(base_bits, master.time_per_rev)
    flux = _inject_peak_shift(
        flux, dam_bit + (4 + 50) * 16, len(base_bits), +0.62)
    cands = _decode_ibm_flux(flux, track, 1, 0, Path('single.scp'))
    one = next(c for c in cands if c.sec_id == target_sec)
    assert one.flux is not None and not one.data_crc_ok

    # 1 revolution alone -> None.
    assert soft_flux.soft_stack_sector([one.flux], SECSZ) is None

    # Same (source, rev) duplicated (e.g. from repeated --pll) -> skipped!
    res = stack.resolve((1, 0, target_sec), SECSZ, [one, one])
    assert res.status == stack.UNRESOLVED

    # Invalid IDAM anchor (id_crc_ok=False) -> None.
    bad_id = soft_flux.SectorFlux(
        deltas=one.flux.deltas, anchor_offset=one.flux.anchor_offset,
        bit_length=one.flux.bit_length, clock=one.flux.clock,
        time_per_rev=one.flux.time_per_rev, codec=one.flux.codec,
        mark=one.flux.mark, id_crc_ok=False)
    assert soft_flux.soft_stack_sector([bad_id, bad_id], SECSZ) is None


def test_amiga_soft_flux_recovers_cumulative_slips():
    """AmigaDOS MFM sectors with per-revolution 1-bitcell slips also recover."""
    rng = random.Random(707)
    track = amigados.AmigaDOS_DD(5, 1)
    raw_bytes = bytes(rng.randrange(256) for _ in range(track.nsec * SECSZ))
    track.set_img_track(raw_bytes)
    master = track.master_track()
    base_bits = bitarray(master.bits, endian='big')
    target_sec = 4
    expected_data = raw_bytes[target_sec * SECSZ:(target_sec + 1) * SECSZ]

    # Locate sector 4 sync offset.
    sec_sync = None
    for offs in base_bits.search(amigados.sync):
        if offs + 544 * 16 > len(base_bits):
            continue
        sec = base_bits[offs:offs + 544 * 16].tobytes()
        hdr = amigados.decode(sec[4:12])
        if hdr[0] == 0xff and hdr[2] == target_sec:
            sec_sync = offs
            break
    assert sec_sync is not None

    revs: List[Flux] = []
    for slip_byte, slip_cells in ((80, +1.0), (240, -1.0), (400, +1.0)):
        flux = _flux_from_bits(base_bits, master.time_per_rev)
        flux = _inject_cumulative_slip(
            flux, sec_sync + (60 + slip_byte) * 8, len(base_bits), slip_cells)
        revs.append(flux)

    multi = _concat_revolutions(revs)
    raw = PLLTrack(time_per_rev=track.time_per_rev, clock=track.clock,
                   data=multi)
    info = candidates.SourceInfo(path=Path('amiga.scp'), kind='scp')
    cands = list(candidates._amiga_flux_candidates(
        raw, track, 5, 1, Path('amiga.scp'), info, flux=multi))
    sec_cands = [c for c in cands if c.sec_id == target_sec]
    assert len(sec_cands) == 3
    assert all(c.id_crc_ok and not c.data_crc_ok for c in sec_cands)

    res = stack.resolve((5, 1, target_sec), SECSZ, sec_cands)
    assert res.status == stack.VOTED
    assert res.method == soft_flux.SOFT_FLUX
    assert res.verified
    assert res.data == expected_data


def test_ibm_fm_soft_flux_recovers_peak_shifts():
    """IBM FM sectors with per-revolution timing shifts also recover."""
    rng = random.Random(757)
    track = ibm.IBMTrack_Fixed(0, 0, ibm.Mode.FM)
    track.clock = 4e-6
    track.time_per_rev = 0.2
    raw_bytes = bytes(rng.randrange(256) for _ in range(10 * 256))
    for i in range(10):
        start = 40 * 16 + i * 320 * 16
        idam = ibm.IDAM(start, start + 7 * 16, 0, c=0, h=0, r=i + 1, n=1)
        dam = ibm.DAM(start + 24 * 16, start + (24 + 1 + 256 + 2) * 16, 0,
                      mark=ibm.Mark.DAM, data=raw_bytes[i * 256:(i + 1) * 256])
        track.sectors.append(ibm.Sector(idam, dam))
    master = track.master_track()
    base_bits = bitarray(master.bits, endian='big')
    target_sec = 3
    expected_data = raw_bytes[(target_sec - 1) * 256:target_sec * 256]

    # Locate target sector's FM DAM mark start bit.
    dam_bit = None
    pending = None
    for offs in base_bits.search(ibm.fm_sync_prefix):
        s = offs + 16
        if s + 7 * 16 > len(base_bits):
            continue
        clk = ibm.decode(base_bits[s - 1:s + 16 - 1].tobytes())[0]
        if clk != 0xc7:
            continue
        mark = ibm.decode(base_bits[s:s + 16].tobytes())[0]
        if mark == ibm.Mark.IDAM:
            _, _, sec_id, _ = ibm.decode(base_bits[s + 16:s + 5 * 16].tobytes())
            pending = sec_id
        elif mark == ibm.Mark.DAM and pending is not None:
            if pending == target_sec:
                dam_bit = s
                break
            pending = None
    assert dam_bit is not None

    revs: List[Flux] = []
    for byte_off, slip in ((30, +1.0), (110, +1.0), (190, +1.0)):
        flux = _flux_from_bits(base_bits, master.time_per_rev)
        flux = _inject_cumulative_slip(
            flux, dam_bit + (1 + byte_off) * 16, len(base_bits), slip)
        revs.append(flux)

    multi = _concat_revolutions(revs)
    cands = _decode_ibm_flux(multi, track, 0, 0, Path('fm.scp'))
    sec_cands = [c for c in cands if c.sec_id == target_sec]
    assert len(sec_cands) == 3
    assert all(c.id_crc_ok and not c.data_crc_ok for c in sec_cands)

    res = stack.resolve((0, 0, target_sec), 256, sec_cands)
    assert res.status == stack.VOTED
    assert res.method == soft_flux.SOFT_FLUX
    assert res.verified
    assert res.data == expected_data


def test_cache_round_trips_sector_flux(tmp_path: Path):
    """Cache store/load preserves Candidate.flux bit-for-bit."""
    sf = soft_flux.SectorFlux(
        deltas=(2.0, 3.0, 4.0, 2.5, 3.5, 2.0, 2.0, 3.0),
        anchor_offset=-18.25,
        bit_length=8288,
        clock=2e-6,
        time_per_rev=0.2,
        codec=candidates.IBM_MFM,
        mark=ibm.Mark.DAM,
        id_crc_ok=True,
    )
    cand = candidates.Candidate(
        cyl=3, head=0, sec_id=5, data=bytes(SECSZ),
        id_crc_ok=True, data_crc_ok=False, source=Path('slip.scp'),
        rev=1, codec=candidates.IBM_MFM, check=b'\xab\xcd',
        mark=ibm.Mark.DAM, flux=sf)
    info = candidates.SourceInfo(path=Path('slip.scp'), kind='scp',
                                 revolutions=3, candidates=1, good=0, size=1024)

    cache.store(tmp_path, 'softkey', [cand], info)
    back, _ = cache.load(tmp_path, 'softkey', Path('slip.scp'))
    assert back == [cand]


def test_cli_scp_end_to_end_with_cache_and_report(tmp_path: Path):
    """Full CLI run on two SCP captures recovers a 1-bitcell-slipped sector,
    records provenance and confidence in JSON, and round-trips through cache."""
    fmt = formats.get_format(FORMAT)
    rng = random.Random(808)
    expected_img = bytearray()
    scp_a = SCP(str(tmp_path / 'a.scp'), fmt)
    scp_b = SCP(str(tmp_path / 'b.scp'), fmt)

    slip_track = (0, 0)
    slip_sec = 5

    for cyl, head in candidates.track_list(fmt):
        track = fmt.mk_track(cyl, head)
        tbytes = bytes(rng.randrange(256)
                       for _ in range(len(track.sectors) * SECSZ))
        track.set_img_track(tbytes)
        expected_img += tbytes
        master = track.master_track()
        bits = bitarray(master.bits, endian='big')
        if (cyl, head) == slip_track:
            dam = _find_ibm_dam_bit(bits, slip_sec)
            rev_a0 = _inject_cumulative_slip(
                _flux_from_bits(bits, master.time_per_rev, speed=1.01),
                dam + (4 + 40) * 16, len(bits), +1.0)
            rev_a1 = _inject_cumulative_slip(
                _flux_from_bits(bits, master.time_per_rev, speed=1.01),
                dam + (4 + 160) * 16, len(bits), +1.0)
            rev_b0 = _inject_cumulative_slip(
                _flux_from_bits(bits, master.time_per_rev, speed=0.99),
                dam + (4 + 280) * 16, len(bits), +1.0)
            rev_b1 = _inject_cumulative_slip(
                _flux_from_bits(bits, master.time_per_rev, speed=0.99),
                dam + (4 + 400) * 16, len(bits), +1.0)
            scp_a.emit_track(cyl, head, _concat_revolutions([rev_a0, rev_a1]))
            scp_b.emit_track(cyl, head, _concat_revolutions([rev_b0, rev_b1]))
        else:
            scp_a.emit_track(cyl, head, master.flux(revs=2))
            scp_b.emit_track(cyl, head, master.flux(revs=2))

    path_a = tmp_path / 'a.scp'
    path_b = tmp_path / 'b.scp'
    path_a.write_bytes(scp_a.get_image())
    path_b.write_bytes(scp_b.get_image())
    out = tmp_path / 'merged.img'

    runner = CliRunner()
    first = runner.invoke(
        main, [str(path_a), str(path_b), '-o', str(out), '-f', FORMAT, '-j', '1'])
    assert first.exit_code == 0, first.output
    assert out.read_bytes() == bytes(expected_img)

    rep = json.loads((tmp_path / 'diskstack-report.json').read_text())
    assert rep['totals']['recovered_by_vote'] == 1
    assert rep['totals']['unresolved'] == 0
    sec_entry = next(
        s for s in rep['sectors']
        if (s['cyl'], s['head'], s['sec_id']) == (0, 0, slip_sec))
    assert sec_entry['status'] == stack.VOTED
    assert sec_entry['method'] == soft_flux.SOFT_FLUX
    assert sec_entry['verified'] is True
    assert sec_entry['confidence']['revolutions_used'] == 4
    assert sec_entry['confidence']['erasure_flips'] == 0
    assert sec_entry['confidence']['mean_llr'] > 2.0

    # Second run hits the cache and reproduces the exact same recovery.
    second = runner.invoke(
        main, [str(path_a), str(path_b), '-o', str(out), '-f', FORMAT, '-j', '1'])
    assert second.exit_code == 0, second.output
    assert 'came out of the cache' in second.output
    assert out.read_bytes() == bytes(expected_img)

    # --no-vote skips soft-flux fallback too, leaving the sector unresolved.
    no_vote = runner.invoke(
        main, [str(path_a), str(path_b), '-o', str(out), '-f', FORMAT,
               '-j', '1', '--no-vote', '--no-report'])
    assert no_vote.exit_code == 2, no_vote.output
