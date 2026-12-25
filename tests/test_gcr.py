"""Pure-Python GCR recovery for Commodore 1541/1571 and Apple II 16-sector disks.

Exercises bit-exact codec round-trips, narrow-checksum false-positive
discipline, 3-capture damaged SCP flux merges across all 4 Commodore speed
zones and Apple II DOS 3.3 / ProDOS / nofs interleaves, D64/D71 error-byte
tails, truncated images, bad-sector filler handling, caching, and gw read
retry command generation.
"""

from __future__ import annotations

import json
import random
from pathlib import Path
from typing import Dict, List, Sequence, Tuple

import pytest
from bitarray import bitarray
from click.testing import CliRunner

from diskstack import cache, candidates, formats, gcr, stack
from diskstack._vendor.greaseweazle.image.scp import SCP
from diskstack._vendor.greaseweazle.tools.util import TrackSet
from diskstack._vendor.greaseweazle.track import PLLTrack
from diskstack.cli import main
from diskstack.filler import is_filler, make_filler
from diskstack.soft_flux import SectorFlux

C64_ZONES = (
    (0, 17, 21, 3.25e-6),
    (17, 24, 19, 3.50e-6),
    (24, 30, 18, 3.75e-6),
    (30, 35, 17, 4.00e-6),
)

# One hard sector in each of the four 1541 speed zones.
C64_HARD_SECTORS = ((3, 0, 5), (18, 0, 7), (26, 0, 9), (32, 0, 4))
APPLE2_HARD_SECTORS = ((4, 0, 3), (17, 0, 11), (28, 0, 6))


def run_cli(*args) -> object:
    return CliRunner().invoke(main, [str(a) for a in args])


def _c64_zone(cyl: int) -> Tuple[int, float]:
    for lo, hi, nsec, clock in C64_ZONES:
        if lo <= cyl < hi:
            return nsec, clock
    return 17, 4.00e-6


def _make_c64_sectors(cyls: int = 35, heads: int = 1,
                      seed: int = 0xC64) -> Dict[Tuple[int, int], List[bytes]]:
    rng = random.Random(seed)
    out: Dict[Tuple[int, int], List[bytes]] = {}
    for head in range(heads):
        for cyl in range(cyls):
            nsec, _ = _c64_zone(cyl)
            out[cyl, head] = [
                bytes(rng.randrange(256) for _ in range(gcr.SECTOR_SIZE))
                for _ in range(nsec)
            ]
    return out


def _pack_c64_image(tracks: Dict[Tuple[int, int], List[bytes]],
                    cyls: int = 35, heads: int = 1) -> bytes:
    """Pack C64 tracks into .d64 (heads=1) or sequential .d71 (heads=2)."""
    out = bytearray()
    for head in range(heads):
        for cyl in range(cyls):
            for sec in tracks[cyl, head]:
                out += sec
    return bytes(out)


def _make_apple2_sectors(seed: int = 0xA2) -> Dict[int, List[bytes]]:
    rng = random.Random(seed)
    return {
        cyl: [bytes(rng.randrange(256) for _ in range(gcr.SECTOR_SIZE))
              for _ in range(16)]
        for cyl in range(35)
    }


def _pack_apple2_image(tracks: Dict[int, List[bytes]], fmt_name: str) -> bytes:
    fmt = formats.get_format(fmt_name)
    out = bytearray()
    for cyl in range(35):
        tdef = fmt.track_map[cyl, 0]
        for sec_id in tdef.secs:
            out += tracks[cyl][sec_id]
    return bytes(out)


def _flip_c64_sector_data(bits: bitarray, target_sec: int,
                          gcr_byte_offset: int, count: int) -> None:
    """Corrupt ``count`` GCR bytes inside ``target_sec``'s data block."""
    for hdr_offs in bits.search(gcr.C64_SECTOR_SYNC):
        raw_hdr = bits[hdr_offs + 10:hdr_offs + 10 + 80].tobytes()
        if len(raw_hdr) != 10:
            continue
        hdr = gcr.decode_c64_gcr(raw_hdr)
        if hdr[0] != 0x08 or hdr[2] != target_sec:
            continue
        dat_pos = gcr._find_data_sync(bits, hdr_offs + 10 + 64, 100 * 8,
                                      gcr.C64_DATA_SYNC, gcr.C64_SECTOR_SYNC)
        if dat_pos is None:
            continue
        # Skip 10-bit data block ID (0x07) plus gcr_byte_offset encoded bytes.
        pos = dat_pos + 10 + 10 + gcr_byte_offset * 8
        for i in range(count * 8):
            bits[pos + i] ^= 1
        return
    raise AssertionError(f'C64 sector {target_sec} not found in track bits')


def _flip_apple2_sector_nibbles(bits: bitarray, target_sec: int,
                                nibble_offset: int, count: int) -> None:
    """Corrupt ``count`` 6-and-2 disk nibbles in ``target_sec``'s data field."""
    for hdr_offs in bits.search(gcr.APPLE2_ADDR_SYNC):
        raw_hdr = bits[hdr_offs + 24:hdr_offs + 88].tobytes()
        if len(raw_hdr) != 8:
            continue
        _, _, sec_id, _ = gcr.decode_apple2_4a4(raw_hdr)
        if sec_id != target_sec:
            continue
        dat_pos = gcr._find_data_sync(bits, hdr_offs + 88, 100 * 8,
                                      gcr.APPLE2_DATA_SYNC,
                                      gcr.APPLE2_ADDR_SYNC)
        if dat_pos is None:
            continue
        # Replace target nibbles with valid-timing (<=2 consecutive zeros,
        # MSB=1) invalid 6-and-2 bytes (0xa5) so the PLL stays locked while
        # guaranteeing the damaged sector never collides on the 6-bit checksum.
        base = dat_pos + 24 + nibble_offset * 8
        corrupt = bitarray(endian='big')
        corrupt.frombytes(b'\xa5' * count)
        bits[base:base + count * 8] = corrupt
        return
    raise AssertionError(f'Apple II sector {target_sec} not found in bits')


def _write_c64_scp(path: Path, tracks: Dict[Tuple[int, int], List[bytes]],
                   index: int, hard_sectors: Sequence[Tuple[int, int, int]],
                   cyls: int = 35, heads: int = 1, revs: int = 2) -> Path:
    rng = random.Random(0xC640 + index)
    speed = 1.0 + (index - 1) * 0.015
    hard_set = set(hard_sectors)
    out = SCP(str(path), None)
    for cyl in range(cyls):
        _, clock = _c64_zone(cyl)
        for head in range(heads):
            mt = gcr.encode_c64_master_track(cyl, head, tracks[cyl, head], clock)
            bits = bitarray(mt.bits, endian='big')
            for hc, hh, hs in hard_set:
                if (hc, hh) == (cyl, head):
                    _flip_c64_sector_data(bits, hs, 30 + index * 80, 6)
            # Solo damage unique to this capture so each dump has holes the
            # others fill cleanly.
            if cyl % 7 == index and head == 0:
                _flip_c64_sector_data(bits, index + 1, 100, 8)
            phase = rng.randrange(len(bits))
            mt.bits = bits[phase:] + bits[:phase]
            mt.time_per_rev *= speed * (1.0 + rng.uniform(-0.002, 0.002))
            out.emit_track(cyl, head, mt.flux(revs=revs))
    path.write_bytes(out.get_image())
    return path


def _write_apple2_scp(path: Path, tracks: Dict[int, List[bytes]],
                      index: int, hard_sectors: Sequence[Tuple[int, int, int]],
                      revs: int = 2) -> Path:
    rng = random.Random(0xA200 + index)
    speed = 1.0 + (index - 1) * 0.015
    hard_set = set(hard_sectors)
    out = SCP(str(path), None)
    for cyl in range(35):
        mt = gcr.encode_apple2_master_track(cyl, 0, tracks[cyl], 3.92e-6)
        bits = bitarray(mt.bits, endian='big')
        for hc, _hh, hs in hard_set:
            if hc == cyl:
                _flip_apple2_sector_nibbles(bits, hs, 25 + index * 90, 4)
        if cyl % 7 == index:
            _flip_apple2_sector_nibbles(bits, index + 2, 120, 6)
        phase = rng.randrange(len(bits))
        mt.bits = bits[phase:] + bits[:phase]
        mt.time_per_rev *= speed * (1.0 + rng.uniform(-0.002, 0.002))
        out.emit_track(cyl, 0, mt.flux(revs=revs))
    path.write_bytes(out.get_image())
    return path


# ---------------------------------------------------------------------------
# Bit-exact codec tests
# ---------------------------------------------------------------------------

def test_c64_gcr_table_and_round_trip():
    # Verify exact upstream c64_gcr_code.h nibble mapping (0xf -> 0x15, not 0x1f).
    assert gcr._C64_ENC == (
        0x0a, 0x0b, 0x12, 0x13, 0x0e, 0x0f, 0x16, 0x17,
        0x09, 0x19, 0x1a, 0x1b, 0x0d, 0x1d, 0x1e, 0x15,
    )
    # 0x08 -> nibbles 0, 8 -> 01010 01001; 0x07 -> nibbles 0, 7 -> 01010 10111
    # Check against sync constants 0xffd49 and 0xffd57.
    hdr_enc = gcr.encode_c64_gcr(b'\x08\x00\x00\x00')
    assert (hdr_enc[0] << 2 | hdr_enc[1] >> 6) == 0b0101001001
    dat_enc = gcr.encode_c64_gcr(b'\x07\x00\x00\x00')
    assert (dat_enc[0] << 2 | dat_enc[1] >> 6) == 0b0101010111

    # Round-trip all 256 byte values and random payloads.
    all_bytes = bytes(range(256))
    encoded = gcr.encode_c64_gcr(all_bytes)
    assert len(encoded) == 320
    assert gcr.decode_c64_gcr(encoded) == all_bytes

    # Invalid 5-bit symbols decode gracefully matching c64.c without raising.
    assert gcr.decode_c64_gcr(bytes(5)) == b'\xff\xff\xff\xff'
    assert gcr.decode_c64_gcr(b'\xff' * 5) == b'\xff\xff\xff\xff'

    with pytest.raises(ValueError):
        gcr.encode_c64_gcr(b'\x00\x01\x02')
    with pytest.raises(ValueError):
        gcr.decode_c64_gcr(b'\x00\x01\x02\x03')


def test_apple2_6a2_and_4a4_round_trip():
    assert len(gcr._APPLE2_6A2_ENC) == 64
    assert len(set(gcr._APPLE2_6A2_ENC)) == 64
    assert all(b >= 0x96 for b in gcr._APPLE2_6A2_ENC)

    # 4-and-4 round-trip over every byte value.
    for val in range(256):
        enc4 = gcr.encode_apple2_4a4([val, 255 - val, val ^ 0x55, 0xaa])
        assert len(enc4) == 8
        assert all((b & 0xaa) == 0xaa for b in enc4)
        assert gcr.decode_apple2_4a4(enc4) == (val, 255 - val, val ^ 0x55, 0xaa)

    # 6-and-2 round-trip on edge patterns and random payloads.
    rng = random.Random(1234)
    samples = [
        bytes(256),
        b'\xff' * 256,
        bytes(range(256)),
        bytes(rng.randrange(256) for _ in range(256)),
    ]
    for data in samples:
        nibbles = gcr.encode_apple2_sector(data)
        assert len(nibbles) == gcr.APPLE2_NIBBLE_LEN == 343
        decoded, status = gcr.decode_apple2_sector(nibbles)
        assert status == 0
        assert decoded == data

    # Extra 0-bit sync gap before data nibbles is absorbed like Disk II hardware.
    nibbles = gcr.encode_apple2_sector(samples[2])
    shifted = bitarray('0', endian='big')
    shifted.frombytes(nibbles)
    shifted.extend('0000000')
    decoded, status = gcr.decode_apple2_sector(shifted.tobytes())
    assert status == 0 and decoded == samples[2]

    # Single-byte nibble corruption fails checksum and propagates via XOR.
    bad = bytearray(nibbles)
    bad[10] ^= 0x01
    bad_dec, bad_status = gcr.decode_apple2_nibbles(bytes(bad))
    assert bad_status != 0
    assert bad_dec != samples[2]

    # Invalid 6-and-2 byte (0x80) is rejected even if XOR were crafted to match.
    invalid = bytearray(nibbles)
    invalid[5] = 0x80
    _, inv_status = gcr.decode_apple2_nibbles(bytes(invalid))
    assert inv_status != 0


# ---------------------------------------------------------------------------
# Verification & false-positive discipline
# ---------------------------------------------------------------------------

def test_verify_sector_gcr_codecs():
    data = bytes(range(256))
    csum = bytes([gcr.c64_xor_checksum(data)])
    assert candidates.verify_sector(candidates.C64_GCR, 0x07, data, csum)
    flipped = bytearray(data)
    flipped[10] ^= 1
    assert not candidates.verify_sector(
        candidates.C64_GCR, 0x07, bytes(flipped), csum)
    assert not candidates.verify_sector(candidates.C64_GCR, 0x07, data, b'')

    nibbles = gcr.encode_apple2_sector(data)
    assert candidates.verify_sector(candidates.APPLE2_GCR, 0xad, data, nibbles)
    assert candidates.verify_sector(
        candidates.APPLE2_GCR, 0xad, nibbles, nibbles)
    assert not candidates.verify_sector(
        candidates.APPLE2_GCR, 0xad, bytes(flipped), nibbles)
    bad_nib = bytearray(nibbles)
    bad_nib[0] = 0x80
    assert not candidates.verify_sector(
        candidates.APPLE2_GCR, 0xad, data, bytes(bad_nib))


def test_gcr_disables_soft_flux_and_rejects_unconfirmed_two_read_collisions():
    """Narrow GCR checksums (8-bit/6-bit) must not accept 1-vs-1 ties or soft_flux."""
    good = bytes(range(256))
    csum = bytes([gcr.c64_xor_checksum(good)])
    # Construct two bad C64 reads whose tie-break picks `a` (which differs from
    # `b`), and craft `b`'s check so it happens to equal `a`'s XOR checksum.
    # Neither `a`'s payload nor `b`'s check has >=2 agreeing reads, so GCR must
    # refuse to call this a verified recovery.
    a = bytearray(good)
    a[0] ^= 0x01
    b = bytearray(good)
    b[1] ^= 0x01
    a_csum = bytes([gcr.c64_xor_checksum(bytes(a))])
    fake_flux = SectorFlux(
        deltas=(1.0, 1.0), anchor_offset=0.0, bit_length=100,
        clock=3.25e-6, time_per_rev=0.2, codec=candidates.C64_GCR,
        mark=0x07, id_crc_ok=True)
    group = [
        candidates.Candidate(
            cyl=0, head=0, sec_id=0, data=bytes(a), id_crc_ok=True,
            data_crc_ok=False, source=Path('a.scp'), rev=0,
            codec=candidates.C64_GCR, check=csum, mark=0x07, flux=fake_flux),
        candidates.Candidate(
            cyl=0, head=0, sec_id=0, data=bytes(b), id_crc_ok=True,
            data_crc_ok=False, source=Path('b.scp'), rev=0,
            codec=candidates.C64_GCR, check=a_csum, mark=0x07, flux=fake_flux),
    ]
    res = stack.resolve((0, 0, 0), 256, group)
    assert res.status == stack.UNRESOLVED
    assert res.method == ''

    # Same-revolution repeated --pll attempts cannot self-confirm either.
    c = bytearray(good)
    c[2] ^= 0x01
    same_rev = [
        candidates.Candidate(
            cyl=0, head=0, sec_id=0, data=bytes(a), id_crc_ok=True,
            data_crc_ok=False, source=Path('a.scp'), rev=0,
            codec=candidates.C64_GCR, check=csum, mark=0x07),
        candidates.Candidate(
            cyl=0, head=0, sec_id=0, data=bytes(b), id_crc_ok=True,
            data_crc_ok=False, source=Path('a.scp'), rev=0,
            codec=candidates.C64_GCR, check=csum, mark=0x07),
        candidates.Candidate(
            cyl=0, head=0, sec_id=0, data=bytes(c), id_crc_ok=True,
            data_crc_ok=False, source=Path('a.scp'), rev=0,
            codec=candidates.C64_GCR, check=csum, mark=0x07),
    ]
    assert stack.resolve((0, 0, 0), 256, same_rev).status == stack.UNRESOLVED

    # Three distinct captures with disjoint damage DO confirm and recover.
    three = [
        candidates.Candidate(
            cyl=0, head=0, sec_id=0, data=bytes(buf), id_crc_ok=True,
            data_crc_ok=False, source=Path(f'c{i}.scp'), rev=0,
            codec=candidates.C64_GCR, check=csum, mark=0x07)
        for i, buf in enumerate((a, b, c))
    ]
    ok = stack.resolve((0, 0, 0), 256, three)
    assert ok.status == stack.VOTED
    assert ok.method == 'majority'
    assert ok.data == good


def test_apple2_raw_nibble_voting_recovers_differential_xor_damage():
    """Single-nibble corruption wrecks decoded bytes; raw-nibble voting fixes it."""
    good = bytes((i * 37 + 11) & 0xff for i in range(256))
    nib = gcr.encode_apple2_sector(good)

    # Damage 3 different nibbles across 3 captures; every decoded payload is
    # corrupted from its damaged index onward.
    cands = []
    for idx, pos in enumerate((12, 95, 210)):
        damaged = bytearray(nib)
        damaged[pos] = gcr._APPLE2_6A2_ENC[
            (gcr._APPLE2_6A2_DEC[damaged[pos]] + 1) & 0x3f]
        bad_payload, status = gcr.decode_apple2_nibbles(bytes(damaged))
        assert status != 0
        cands.append(candidates.Candidate(
            cyl=2, head=0, sec_id=5, data=bad_payload, id_crc_ok=True,
            data_crc_ok=False, source=Path(f'a2_{idx}.scp'), rev=0,
            codec=candidates.APPLE2_GCR, check=bytes(damaged), mark=0xad))

    # Byte-wise voting on decoded bytes would fail because of XOR propagation.
    assert stack.majority_bytes([c.data for c in cands]) != good

    # Raw 343-byte nibble voting recovers the exact 256-byte sector.
    res = stack.resolve((2, 0, 5), 256, cands)
    assert res.status == stack.VOTED
    assert res.method == 'majority'
    assert res.verified
    assert res.data == good

    # Two damaged Apple II reads alone must NOT pass even if tie-break happens
    # to collide on the 6-bit checksum.
    assert stack.resolve((2, 0, 5), 256, cands[:2]).status == stack.UNRESOLVED


# ---------------------------------------------------------------------------
# End-to-end 3-capture damaged SCP merges (C64 1541 & Apple II DOS/ProDOS)
# ---------------------------------------------------------------------------

def test_commodore_1541_three_capture_scp_merge_all_four_zones(tmp_path: Path):
    tracks = _make_c64_sectors(cyls=35, heads=1)
    original_d64 = _pack_c64_image(tracks, cyls=35, heads=1)
    assert len(original_d64) == formats.D64_35_SIZE

    caps = [
        _write_c64_scp(tmp_path / f'c64_{i}.scp', tracks, i,
                       C64_HARD_SECTORS, revs=2)
        for i in range(3)
    ]

    # Auto-detect from pure SCP flux.
    fmt_name, _ = formats.detect_format(caps)
    assert fmt_name == 'commodore.1541'

    # 2 captures leave the 4 hard sectors unresolved and emit valid gw read.
    out2 = tmp_path / 'pass1.d64'
    r2 = run_cli(caps[0], caps[1], '-o', out2, '-j', '2')
    assert r2.exit_code == 2, r2.output
    assert 'commodore.1541' in r2.output
    assert '4 unresolved' in r2.output
    assert 'gw read retry.scp --tracks=c=3,18,26,32:h=0' in r2.output
    rep2 = json.loads((tmp_path / 'diskstack-report.json').read_text())
    for spec in rep2['reread']['tracks']:
        assert str(TrackSet(spec)) == spec

    # 3 captures recover all 4 zones byte-identically to the original .d64.
    out3 = tmp_path / 'merged.d64'
    r3 = run_cli(caps[0], caps[1], caps[2], '-o', out3, '-j', '2')
    assert r3.exit_code == 0, r3.output
    assert '683 sectors: 679 clean (from 3 files), 4 recovered by vote' \
        in r3.output
    assert out3.read_bytes() == original_d64

    # Re-running hits .diskstack-cache cleanly and writes identical bytes.
    r3_cached = run_cli(caps[0], caps[1], caps[2], '-o', out3, '-j', '2')
    assert r3_cached.exit_code == 0, r3_cached.output
    assert '3 of 3 inputs came out of the cache' in r3_cached.output
    assert out3.read_bytes() == original_d64


def test_apple2_three_capture_scp_merge_dos_and_prodos_interleave(
        tmp_path: Path):
    tracks = _make_apple2_sectors()
    expected_do = _pack_apple2_image(tracks, 'apple2.appledos.140')
    expected_po = _pack_apple2_image(tracks, 'apple2.prodos.140')
    expected_nofs = _pack_apple2_image(tracks, 'apple2.nofs.140')
    assert len(expected_do) == len(expected_po) == formats.APPLE2_140_SIZE
    assert expected_do != expected_po
    assert expected_do != expected_nofs

    caps = [
        _write_apple2_scp(tmp_path / f'a2_{i}.scp', tracks, i,
                          APPLE2_HARD_SECTORS, revs=2)
        for i in range(3)
    ]

    # Auto-detect from pure SCP flux.
    fmt_name, _ = formats.detect_format(caps)
    assert fmt_name == 'apple2.appledos.140'

    # 2 captures leave the 3 hard sectors unresolved with valid retry command.
    out2 = tmp_path / 'pass1.do'
    r2 = run_cli(caps[0], caps[1], '-o', out2, '-j', '2')
    assert r2.exit_code == 2, r2.output
    assert '3 unresolved' in r2.output
    assert 'gw read retry.scp --tracks=c=4,17,28:h=0' in r2.output
    rep2 = json.loads((tmp_path / 'diskstack-report.json').read_text())
    for spec in rep2['reread']['tracks']:
        assert str(TrackSet(spec)) == spec

    # 3 captures -> DOS 3.3 .do byte-identical.
    out_do = tmp_path / 'merged.do'
    r_do = run_cli(caps[0], caps[1], caps[2], '-o', out_do, '-j', '2')
    assert r_do.exit_code == 0, r_do.output
    assert '560 sectors: 557 clean (from 3 files), 3 recovered by vote' \
        in r_do.output
    assert out_do.read_bytes() == expected_do

    # 3 captures -> ProDOS .po byte-identical (auto-selecting ProDOS from .po
    # extension as well as explicit --format).
    out_po = tmp_path / 'merged.po'
    r_po = run_cli(caps[0], caps[1], caps[2], '-o', out_po, '-j', '2')
    assert r_po.exit_code == 0, r_po.output
    assert 'apple2.prodos.140' in r_po.output
    assert out_po.read_bytes() == expected_po

    # Re-run against cache to confirm 343-byte Apple II checks round-trip.
    r_po_cached = run_cli(caps[0], caps[1], caps[2], '-o', out_po, '-j', '2')
    assert r_po_cached.exit_code == 0, r_po_cached.output
    assert '3 of 3 inputs came out of the cache' in r_po_cached.output
    assert out_po.read_bytes() == expected_po

    # Explicit apple2.nofs.140 writes physical sector order.
    out_nofs = tmp_path / 'merged.dsk'
    r_nofs = run_cli(caps[0], caps[1], caps[2], '-o', out_nofs,
                     '-f', 'apple2.nofs.140', '-j', '2', '--no-report')
    assert r_nofs.exit_code == 0, r_nofs.output
    assert out_nofs.read_bytes() == expected_nofs


# ---------------------------------------------------------------------------
# D64 40-track, D64 error-byte tail, D71 sequential, truncated & filler images
# ---------------------------------------------------------------------------

def test_d64_40_track_and_error_byte_tail(tmp_path: Path):
    # 40-track .d64 (196,608 bytes) round-trips cleanly.
    tracks40 = _make_c64_sectors(cyls=40, heads=1, seed=40)
    raw40 = _pack_c64_image(tracks40, cyls=40, heads=1)
    assert len(raw40) == formats.D64_40_SIZE

    a40 = tmp_path / 'a40.d64'
    b40 = tmp_path / 'b40.d64'
    buf_a = bytearray(raw40)
    buf_a[0:256] = make_filler(256)
    a40.write_bytes(bytes(buf_a))
    b40.write_bytes(raw40)
    out40 = tmp_path / 'merged40.d64'
    res40 = run_cli(a40, b40, '-o', out40, '--no-report')
    assert res40.exit_code == 0, res40.output
    assert '768 sectors: 768 clean' in res40.output
    assert out40.read_bytes() == raw40

    # 35-track .d64 with 683-byte error tail (175,531 bytes): sector 5 flagged
    # with error code 0x05 (data checksum error) is replaced by dump B's clean
    # sector, with no spurious wrong-size warning.
    tracks35 = _make_c64_sectors(cyls=35, heads=1, seed=35)
    raw35 = _pack_c64_image(tracks35, cyls=35, heads=1)
    corrupt = bytearray(raw35)
    corrupt[5 * 256:6 * 256] = b'\xee' * 256
    err_tail = bytearray([0x01] * 683)
    err_tail[5] = 0x05
    a_err = tmp_path / 'a_err.d64'
    b_clean = tmp_path / 'b_clean.d64'
    a_err.write_bytes(bytes(corrupt) + bytes(err_tail))
    b_clean.write_bytes(raw35)
    out35 = tmp_path / 'merged35.d64'
    res35 = run_cli(a_err, b_clean, '-o', out35, '--no-report')
    assert res35.exit_code == 0, res35.output
    assert 'extra sectors were ignored' not in res35.output
    assert out35.read_bytes() == raw35


def test_d71_sequential_double_sided_and_flux_detection(tmp_path: Path):
    tracks = _make_c64_sectors(cyls=35, heads=2, seed=71)
    raw_d71 = _pack_c64_image(tracks, cyls=35, heads=2)
    assert len(raw_d71) == formats.D71_SIZE

    a = tmp_path / 'a.d71'
    b = tmp_path / 'b.d71'
    # Put bad-sector filler on side 0 sector 0 in A, and side 1 sector 0 in B.
    buf_a = bytearray(raw_d71)
    buf_a[0:256] = make_filler(256)
    buf_b = bytearray(raw_d71)
    buf_b[formats.D64_35_SIZE:formats.D64_35_SIZE + 256] = make_filler(256)
    a.write_bytes(bytes(buf_a))
    b.write_bytes(bytes(buf_b))

    out = tmp_path / 'merged.d71'
    res = run_cli(a, b, '-o', out, '--no-report')
    assert res.exit_code == 0, res.output
    assert 'commodore.1571' in res.output
    assert '1366 sectors: 1366 clean' in res.output
    assert out.read_bytes() == raw_d71

    # Double-sided C64 flux auto-detects as commodore.1571, even when a
    # 40-track drive captured extra unformatted cylinders beyond track 34.
    scp_path = _write_c64_scp(tmp_path / 'disk1571.scp', tracks, 0, (),
                              cyls=4, heads=2, revs=1)
    assert formats.detect_format([scp_path])[0] == 'commodore.1571'
    assert formats.match_geometry(
        formats.Geometry(40, 2, 21, 256, codec=gcr.C64_GCR)) == 'commodore.1571'
    assert formats.match_geometry(
        formats.Geometry(42, 1, 21, 256, codec=gcr.C64_GCR)) == 'commodore.1541'
    assert formats.match_geometry(
        formats.Geometry(40, 1, 16, 256, codec=gcr.APPLE2_GCR)
    ) == 'apple2.appledos.140'


def test_truncated_gcr_images_and_filler_handling(tmp_path: Path):
    # Truncated .d64 contributes only backed sectors (no zero-fill fabrication).
    tracks_c64 = _make_c64_sectors(cyls=35, heads=1, seed=99)
    raw_d64 = _pack_c64_image(tracks_c64, cyls=35, heads=1)
    full_d64 = tmp_path / 'full.d64'
    short_d64 = tmp_path / 'short.d64'
    empty_d64 = tmp_path / 'empty.d64'
    full_d64.write_bytes(raw_d64)
    short_d64.write_bytes(raw_d64[:10 * 256 + 100])
    empty_d64.write_bytes(b'')

    fmt_1541 = formats.get_format('commodore.1541')
    short_cands, short_info = candidates.load(short_d64, fmt_1541)
    assert (short_info.candidates, short_info.good) == (10, 10)
    empty_cands, empty_info = candidates.load(empty_d64, fmt_1541)
    assert empty_cands == [] and empty_info.candidates == 0

    out_d64 = tmp_path / 'out.d64'
    res_d64 = run_cli(full_d64, short_d64, '-o', out_d64, '--no-report')
    assert res_d64.exit_code == 0, res_d64.output
    assert 'missing tail counts as unread' in res_d64.output
    assert out_d64.read_bytes() == raw_d64

    # Truncated .do + filler handling (with and without --keep-filler).
    tracks_a2 = _make_apple2_sectors(seed=77)
    raw_do = _pack_apple2_image(tracks_a2, 'apple2.appledos.140')
    a_do = tmp_path / 'a.do'
    b_do = tmp_path / 'b.do'
    short_do = tmp_path / 'short.do'
    buf_a = bytearray(raw_do)
    buf_a[2 * 256:3 * 256] = make_filler(256)
    buf_b = bytearray(raw_do)
    buf_b[2 * 256:3 * 256] = make_filler(256)
    buf_b[10 * 256:11 * 256] = make_filler(256)
    a_do.write_bytes(bytes(buf_a))
    b_do.write_bytes(bytes(buf_b))
    short_do.write_bytes(raw_do[:5 * 256])

    fmt_a2 = formats.get_format('apple2.appledos.140')
    short_a2, _ = candidates.load(short_do, fmt_a2)
    assert len(short_a2) == 5

    # Both dumps have filler on logical sector 2 -> unresolved unless --keep-filler.
    out_unres = tmp_path / 'unres.do'
    r_unres = run_cli(a_do, b_do, '-o', out_unres, '--no-report')
    assert r_unres.exit_code == 2, r_unres.output
    assert '1 unresolved' in r_unres.output
    assert is_filler(out_unres.read_bytes()[2 * 256:3 * 256])

    out_keep = tmp_path / 'keep.do'
    r_keep = run_cli(a_do, b_do, '-o', out_keep, '--keep-filler', '--no-report')
    assert r_keep.exit_code == 0, r_keep.output
    assert '560 sectors: 560 clean' in r_keep.output


def test_gcr_cache_round_trip_and_cli_error_handling(tmp_path: Path):
    # Direct cache round-trip of C64 (1-byte check) and Apple II (343-byte check).
    data = bytes(range(256))
    c64_cand = candidates.Candidate(
        cyl=0, head=0, sec_id=0, data=data, id_crc_ok=True, data_crc_ok=True,
        source=Path('c64.scp'), rev=0, codec=candidates.C64_GCR,
        check=bytes([gcr.c64_xor_checksum(data)]), mark=0x07)
    a2_cand = candidates.Candidate(
        cyl=1, head=0, sec_id=2, data=data, id_crc_ok=True, data_crc_ok=False,
        source=Path('a2.scp'), rev=1, codec=candidates.APPLE2_GCR,
        check=gcr.encode_apple2_sector(data), mark=0xad)
    info = candidates.SourceInfo(path=Path('a2.scp'), kind='scp',
                                 revolutions=2, candidates=2, good=1, size=100)
    cache.store(tmp_path, 'gcr', [c64_cand, a2_cand], info)
    back, _ = cache.load(tmp_path, 'gcr', Path('a2.scp'))
    assert back == [
        candidates.Candidate(
            cyl=0, head=0, sec_id=0, data=data, id_crc_ok=True,
            data_crc_ok=True, source=Path('a2.scp'), rev=0,
            codec=candidates.C64_GCR,
            check=bytes([gcr.c64_xor_checksum(data)]), mark=0x07),
        a2_cand,
    ]

    # --list-formats includes all five GCR formats.
    listed = run_cli('--list-formats')
    assert listed.exit_code == 0
    names = set(listed.output.split())
    assert formats.SUPPORTED_GCR_FORMATS <= names

    # Mismatched container/format produces a clear error, never a traceback.
    d64_a = tmp_path / 'x.d64'
    d64_b = tmp_path / 'y.d64'
    d64_a.write_bytes(bytes(formats.D64_35_SIZE))
    d64_b.write_bytes(bytes(formats.D64_35_SIZE))
    bad = run_cli(d64_a, d64_b, '-o', tmp_path / 'out.d64',
                  '-f', 'ibm.360', '--no-report')
    assert bad.exit_code != 0
    assert 'Traceback' not in bad.output
    assert 'GCR image' in bad.output

    bad_out = run_cli(d64_a, d64_b, '-o', tmp_path / 'out.adf', '--no-report')
    assert bad_out.exit_code != 0
    assert 'Traceback' not in bad_out.output
    assert 'cannot write a GCR format' in bad_out.output


def test_gcr_per_source_majority_and_confirmed_cross_check():
    """Unequal revolution counts and confirmed torn checksums both recover."""
    good = bytes([0x5a] + [(i * 19 + 7) & 0xff for i in range(1, 256)])
    csum = bytes([gcr.c64_xor_checksum(good)])
    assert csum != b'\x00'
    bad_csum = bytes([csum[0] ^ 0xff])

    # C64 per_source_majority: capture A has 5 identical bad revs; B and C have
    # 1 rev each with disjoint damage.
    a_bad = bytearray(good)
    a_bad[0] ^= 0x04
    b_bad = bytearray(good)
    b_bad[40] ^= 0x04
    c_bad = bytearray(good)
    c_bad[80] ^= 0x04
    c64_unequal = [
        candidates.Candidate(
            cyl=0, head=0, sec_id=1, data=bytes(a_bad), id_crc_ok=True,
            data_crc_ok=False, source=Path('a.scp'), rev=r,
            codec=candidates.C64_GCR, check=csum, mark=0x07)
        for r in range(5)
    ] + [
        candidates.Candidate(
            cyl=0, head=0, sec_id=1, data=bytes(b_bad), id_crc_ok=True,
            data_crc_ok=False, source=Path('b.scp'), rev=0,
            codec=candidates.C64_GCR, check=csum, mark=0x07),
        candidates.Candidate(
            cyl=0, head=0, sec_id=1, data=bytes(c_bad), id_crc_ok=True,
            data_crc_ok=False, source=Path('c.scp'), rev=0,
            codec=candidates.C64_GCR, check=csum, mark=0x07),
    ]
    res_ps = stack.resolve((0, 0, 1), 256, c64_unequal)
    assert res_ps.status == stack.VOTED
    assert res_ps.method == 'per_source_majority'
    assert res_ps.data == good

    # C64 cross_check: higher-ranked b.scp has 2 revs of wrecked payload + good
    # csum; a.scp has 2 revs of good payload + bad csum, so majority/per_source
    # pick wrecked and cross_check recovers a.scp's payload against b.scp's csum.
    c64_xc = [
        candidates.Candidate(
            cyl=0, head=0, sec_id=2, data=bytes(256), id_crc_ok=True,
            data_crc_ok=False, source=Path('b.scp'), rev=r,
            codec=candidates.C64_GCR, check=csum, mark=0x07)
        for r in range(2)
    ] + [
        candidates.Candidate(
            cyl=0, head=0, sec_id=2, data=good, id_crc_ok=True,
            data_crc_ok=False, source=Path('a.scp'), rev=r,
            codec=candidates.C64_GCR, check=bad_csum, mark=0x07)
        for r in range(2)
    ]
    res_xc = stack.resolve((0, 0, 2), 256, c64_xc)
    assert res_xc.status == stack.VOTED
    assert res_xc.method == 'cross_check'
    assert res_xc.data == good

    # Apple II per_source_majority & cross_check on raw 343-byte nibbles.
    nib = gcr.encode_apple2_sector(good)
    n_a, n_b, n_c = bytearray(nib), bytearray(nib), bytearray(nib)
    n_a[10] = 0xa5
    n_b[100] = 0xa5
    n_c[200] = 0xa5
    a2_unequal = [
        candidates.Candidate(
            cyl=1, head=0, sec_id=3,
            data=gcr.decode_apple2_nibbles(bytes(n_a))[0], id_crc_ok=True,
            data_crc_ok=False, source=Path('a.scp'), rev=r,
            codec=candidates.APPLE2_GCR, check=bytes(n_a), mark=0xad)
        for r in range(5)
    ] + [
        candidates.Candidate(
            cyl=1, head=0, sec_id=3,
            data=gcr.decode_apple2_nibbles(bytes(buf))[0], id_crc_ok=True,
            data_crc_ok=False, source=Path(f'{name}.scp'), rev=0,
            codec=candidates.APPLE2_GCR, check=bytes(buf), mark=0xad)
        for name, buf in (('b', n_b), ('c', n_c))
    ]
    res_a2_ps = stack.resolve((1, 0, 3), 256, a2_unequal)
    assert res_a2_ps.status == stack.VOTED
    assert res_a2_ps.method == 'per_source_majority'
    assert res_a2_ps.data == good

    torn_csum = bytearray(nib)
    torn_csum[-1] = 0xa5
    torn_body = bytearray(nib)
    torn_body[50] = 0xa5
    a2_xc = [
        candidates.Candidate(
            cyl=1, head=0, sec_id=4,
            data=gcr.decode_apple2_nibbles(bytes(torn_body))[0],
            id_crc_ok=True, data_crc_ok=False, source=Path('b.scp'), rev=r,
            codec=candidates.APPLE2_GCR, check=bytes(torn_body), mark=0xad)
        for r in range(2)
    ] + [
        candidates.Candidate(
            cyl=1, head=0, sec_id=4,
            data=gcr.decode_apple2_nibbles(bytes(torn_csum))[0],
            id_crc_ok=True, data_crc_ok=False, source=Path('a.scp'), rev=r,
            codec=candidates.APPLE2_GCR, check=bytes(torn_csum), mark=0xad)
        for r in range(2)
    ]
    res_a2_xc = stack.resolve((1, 0, 4), 256, a2_xc)
    assert res_a2_xc.status == stack.VOTED
    assert res_a2_xc.method == 'cross_check'
    assert res_a2_xc.data == good


def test_c64_invalid_gcr_symbol_never_passes_as_clean_even_on_xor_collision():
    """Corrupt 5-bit GCR must fail data_crc_ok even if decoded bytes XOR to csum."""
    secs = [bytes(256) for _ in range(21)]
    mt = gcr.encode_c64_master_track(0, 0, secs, 3.25e-6)
    bits = bitarray(mt.bits, endian='big')
    # Replace two adjacent encoded data bytes (bytes 0..1 of payload) with all
    # zeros (invalid 5-bit symbols 0x00 -> decoded 0xff, 0xff whose XOR is 0!).
    for hdr_offs in bits.search(gcr.C64_SECTOR_SYNC):
        raw_hdr = bits[hdr_offs + 10:hdr_offs + 90].tobytes()
        hdr = gcr.decode_c64_gcr(raw_hdr)
        if hdr[2] == 0:
            dat_pos = gcr._find_data_sync(bits, hdr_offs + 74, 100 * 8,
                                          gcr.C64_DATA_SYNC,
                                          gcr.C64_SECTOR_SYNC)
            # Zero out 20 bits (2 decoded bytes -> 0xff, 0xff; XOR == 0).
            pos = dat_pos + 20
            bits[pos:pos + 20] = bitarray('0' * 20, endian='big')
            break
    mt.bits = bits
    raw = PLLTrack(time_per_rev=0.2, clock=3.25e-6, data=mt.flux(revs=1),
                   lowpass_thresh=2.5e-6)
    info = candidates.SourceInfo(path=Path('bad.scp'), kind='scp')
    got = list(gcr.decode_c64_track(raw, 0, 0, 21, Path('bad.scp'), info))
    sec0 = [c for c in got if c.sec_id == 0]
    assert sec0
    assert not any(c.data_crc_ok for c in sec0)
