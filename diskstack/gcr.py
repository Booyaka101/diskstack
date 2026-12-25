"""Pure-Python GCR codecs for Commodore 1541/1571 and Apple II 16-sector disks.

Greaseweazle's own ``C64GCR`` and ``Apple2GCR`` classes refuse to construct
when its optional C extension is absent (``optimised.enabled == False``), which
is always true for diskstack's pure-Python wheel.  This module implements the
same 5-to-4 Commodore GCR and 6-and-2 Apple II GCR bit-for-bit in Python, and
decodes every revolution of a flux track while preserving failed data-checksum
attempts for multi-dump voting.
"""

from __future__ import annotations

import bisect
import itertools
import struct
from pathlib import Path
from typing import Iterator, Optional, Sequence, Tuple

from bitarray import bitarray

from diskstack._vendor.greaseweazle.track import MasterTrack, PLLTrack
from diskstack.filler import make_filler

C64_GCR = 'c64.gcr'
APPLE2_GCR = 'apple2.gcr'
GCR_CODECS = frozenset({C64_GCR, APPLE2_GCR})

C64_TIME_PER_REV = 0.2
C64_LOWPASS_THRESH = 2.5e-6
APPLE2_TIME_PER_REV = 0.2
APPLE2_LOWPASS_THRESH = 2.5e-6

SECTOR_SIZE = 256
APPLE2_ENCODED_LEN = 342
APPLE2_NIBBLE_LEN = APPLE2_ENCODED_LEN + 1  # 86 aux + 256 primary + 1 csum

_BAD_SECTOR = make_filler(SECTOR_SIZE)

# Commodore 1541/1571 4-to-5 GCR table (greaseweazle/optimised/c64_gcr_code.h).
# Note 0xf encodes to 0x15 (10101), never 0x1f (11111), so data cannot forge a
# 10-bit sync mark.
_C64_ENC = (
    0x0a, 0x0b, 0x12, 0x13, 0x0e, 0x0f, 0x16, 0x17,
    0x09, 0x19, 0x1a, 0x1b, 0x0d, 0x1d, 0x1e, 0x15,
)
_C64_DEC_LIST = [-1] * 32
for _nibble, _code in enumerate(_C64_ENC):
    _C64_DEC_LIST[_code] = _nibble
_C64_DEC = tuple(_C64_DEC_LIST)

# GCR 0xffd49 = ...11111 01010 01001 = [sync] A 9 -> [sync] 0x08 (header id)
C64_SECTOR_SYNC = bitarray(endian='big')
C64_SECTOR_SYNC.frombytes(b'\xff\xd4\x90')
C64_SECTOR_SYNC = C64_SECTOR_SYNC[:20]

# GCR 0xffd57 = ...11111 01010 10111 = [sync] A 17 -> [sync] 0x07 (data id)
C64_DATA_SYNC = bitarray(endian='big')
C64_DATA_SYNC.frombytes(b'\xff\xd5\x70')
C64_DATA_SYNC = C64_DATA_SYNC[:20]

# Apple II 6-and-2 GCR table (greaseweazle/optimised/apple_gcr_6a2_code.h).
_APPLE2_6A2_ENC = (
    0x96, 0x97, 0x9a, 0x9b, 0x9d, 0x9e, 0x9f, 0xa6,
    0xa7, 0xab, 0xac, 0xad, 0xae, 0xaf, 0xb2, 0xb3,
    0xb4, 0xb5, 0xb6, 0xb7, 0xb9, 0xba, 0xbb, 0xbc,
    0xbd, 0xbe, 0xbf, 0xcb, 0xcd, 0xce, 0xcf, 0xd3,
    0xd6, 0xd7, 0xd9, 0xda, 0xdb, 0xdc, 0xdd, 0xde,
    0xdf, 0xe5, 0xe6, 0xe7, 0xe9, 0xea, 0xeb, 0xec,
    0xed, 0xee, 0xef, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6,
    0xf7, 0xf9, 0xfa, 0xfb, 0xfc, 0xfd, 0xfe, 0xff,
)
_APPLE2_6A2_DEC_LIST = [-1] * 256
for _val, _sym in enumerate(_APPLE2_6A2_ENC):
    _APPLE2_6A2_DEC_LIST[_sym] = _val
_APPLE2_6A2_DEC = tuple(_APPLE2_6A2_DEC_LIST)

_APPLE2_GAP4 = bitarray([1], endian='big')
_APPLE2_FF40 = bitarray([1] * 8 + [0] * 2, endian='big')
_APPLE2_FF32 = _APPLE2_FF40[:8]

APPLE2_ADDR_SYNC = bitarray(endian='big')
APPLE2_ADDR_SYNC.frombytes(b'\xd5\xaa\x96')

APPLE2_DATA_SYNC = bitarray(endian='big')
APPLE2_DATA_SYNC.frombytes(b'\xd5\xaa\xad')

APPLE2_TRAILER = bitarray(endian='big')
APPLE2_TRAILER.frombytes(b'\xde\xaa\xeb')


def c64_xor_checksum(data: bytes) -> int:
    """8-bit XOR checksum used by Commodore 1541/1571 headers and data."""
    acc = 0
    for b in data:
        acc ^= b
    return acc


def encode_c64_gcr(data: bytes) -> bytes:
    """Encode 4-byte groups into 5-byte Commodore GCR (matches ``c64.c``)."""
    if len(data) % 4 != 0:
        raise ValueError(
            f'C64 GCR encode length must be a multiple of 4, got {len(data)}')
    enc = _C64_ENC
    out = bytearray((len(data) // 4) * 5)
    o = 0
    for i in range(0, len(data), 4):
        b0, b1, b2, b3 = data[i], data[i + 1], data[i + 2], data[i + 3]
        v = (
            (enc[b0 >> 4] << 35) | (enc[b0 & 0x0f] << 30)
            | (enc[b1 >> 4] << 25) | (enc[b1 & 0x0f] << 20)
            | (enc[b2 >> 4] << 15) | (enc[b2 & 0x0f] << 10)
            | (enc[b3 >> 4] << 5) | enc[b3 & 0x0f]
        )
        out[o:o + 5] = v.to_bytes(5, 'big')
        o += 5
    return bytes(out)


def _decode_c64_gcr_checked(raw: bytes,
                            check_bytes: Optional[int] = None
                            ) -> Tuple[bytes, bool]:
    """Decode Commodore GCR and report whether checked 5-bit symbols were valid.

    Invalid 5-bit symbols map to ``-1`` before combining ``((hi << 4) | lo) &
    0xff``, matching Greaseweazle's ``c64.c`` bit-for-bit.
    """
    if len(raw) % 5 != 0:
        raise ValueError(
            f'C64 GCR decode length must be a multiple of 5, got {len(raw)}')
    dec = _C64_DEC
    out_len = (len(raw) // 5) * 4
    limit = out_len if check_bytes is None else min(check_bytes, out_len)
    out = bytearray(out_len)
    valid = True
    o = 0
    for i in range(0, len(raw), 5):
        v = int.from_bytes(raw[i:i + 5], 'big')
        for shift in (30, 20, 10, 0):
            hi = dec[(v >> (shift + 5)) & 0x1f]
            lo = dec[(v >> shift) & 0x1f]
            if o < limit and (hi < 0 or lo < 0):
                valid = False
            out[o] = ((hi << 4) | lo) & 0xff
            o += 1
    return bytes(out), valid


def decode_c64_gcr(raw: bytes) -> bytes:
    """Decode 5-byte Commodore GCR groups into 4-byte data (matches ``c64.c``)."""
    decoded, _ = _decode_c64_gcr_checked(raw)
    return decoded


def decode_apple2_4a4(raw: bytes) -> Tuple[int, int, int, int]:
    """Decode an 8-byte Apple II 4-and-4 address field to (vol, trk, sec, csum)."""
    if len(raw) != 8:
        raise ValueError(f'Apple II 4-and-4 header must be 8 bytes, got {len(raw)}')
    v, t, s, c = struct.unpack('>4H', raw)
    return (
        (v & (v >> 7)) & 0xff,
        (t & (t >> 7)) & 0xff,
        (s & (s >> 7)) & 0xff,
        (c & (c >> 7)) & 0xff,
    )


def encode_apple2_4a4(values: Sequence[int]) -> bytes:
    """Encode byte values in Apple II 4-and-4 odd/even clock-interleaved form."""
    return b''.join(bytes([(x >> 1) | 0xaa, x | 0xaa]) for x in values)


def extract_apple2_nibbles(raw: bytes,
                           count: int = APPLE2_NIBBLE_LEN) -> Optional[bytes]:
    """Extract ``count`` MSB-1 disk nibbles, skipping inter-byte 0 sync bits.

    Matches ``extract_encoded_sector_bytes`` in Greaseweazle's ``apple2.c``:
    real Apple II disks sometimes insert a 0-bit gap after ``D5 AA AD``, which
    the Disk II shift register ignored because bytes latch when bit 7 hits 1.
    """
    out = bytearray()
    result = 0
    for x in raw:
        if result == 0 and (x & 0x80):
            out.append(x)
            if len(out) == count:
                return bytes(out)
            continue
        for _ in range(8):
            result = ((result << 1) | (x >> 7)) & 0xff
            x = (x << 1) & 0xff
            if result & 0x80:
                out.append(result)
                if len(out) == count:
                    return bytes(out)
                result = 0
    return None


def decode_apple2_nibbles(nibbles: bytes) -> Tuple[bytes, int]:
    """Decode a 343-byte Apple II 6-and-2 nibble stream into (data, status).

    Returns ``(256-byte payload, 0)`` only when all 343 bytes are valid 6-and-2
    disk symbols and the differential 6-bit XOR checksum matches; otherwise
    returns ``(payload, 1)``.
    """
    if len(nibbles) != APPLE2_NIBBLE_LEN:
        return bytes(SECTOR_SIZE), 1
    dec = _APPLE2_6A2_DEC
    out = bytearray(SECTOR_SIZE)
    checksum = 0
    invalid = False
    for i in range(APPLE2_ENCODED_LEN):
        sym = dec[nibbles[i]]
        if sym < 0:
            invalid = True
            checksum = (checksum ^ 0xff) & 0xff
        else:
            checksum = (checksum ^ sym) & 0xff
        if i >= 86:
            out[i - 86] |= (checksum << 2) & 0xff
        else:
            out[i] = ((checksum >> 1) & 0x01) | ((checksum << 1) & 0x02)
            out[i + 86] = ((checksum >> 3) & 0x01) | ((checksum >> 1) & 0x02)
            if i + 172 < SECTOR_SIZE:
                out[i + 172] = (
                    ((checksum >> 5) & 0x01) | ((checksum >> 3) & 0x02))
    checksum &= 0x3f
    disk_csum = dec[nibbles[APPLE2_ENCODED_LEN]]
    if invalid or disk_csum < 0 or checksum != disk_csum:
        return bytes(out), 1
    return bytes(out), 0


def decode_apple2_sector(raw: bytes) -> Tuple[bytes, int]:
    """Decode an Apple II 6-and-2 sector from raw bitstream bytes."""
    nibbles = extract_apple2_nibbles(raw, APPLE2_NIBBLE_LEN)
    if nibbles is None:
        return bytes(SECTOR_SIZE), 1
    return decode_apple2_nibbles(nibbles)


def encode_apple2_sector(data: bytes) -> bytes:
    """Encode a 256-byte sector into 343 Apple II 6-and-2 GCR nibbles."""
    if len(data) != SECTOR_SIZE:
        raise ValueError(
            f'Apple II sector must be {SECTOR_SIZE} bytes, got {len(data)}')
    enc = _APPLE2_6A2_ENC
    out = bytearray(APPLE2_NIBBLE_LEN)
    checksum = 0
    for i in range(APPLE2_ENCODED_LEN):
        if i >= 86:
            value = data[i - 86] >> 2
        else:
            tmp = data[i]
            value = ((tmp & 1) << 1) | ((tmp & 2) >> 1)
            tmp = data[i + 86]
            value |= ((tmp & 1) << 3) | ((tmp & 2) << 1)
            if i + 172 < SECTOR_SIZE:
                tmp = data[i + 172]
                value |= ((tmp & 1) << 5) | ((tmp & 2) << 3)
        out[i] = enc[checksum ^ value]
        checksum = value
    out[APPLE2_ENCODED_LEN] = enc[checksum]
    return bytes(out)


def _find_data_sync(bits: bitarray, start: int, window_bits: int,
                    data_sync: bitarray, addr_sync: bitarray) -> Optional[int]:
    """Offset of the sector's data sync within ``window_bits``, before any next
    sector header sync."""
    window = bits[start:start + window_bits]
    dat_offs = list(window.search(data_sync))
    if not dat_offs:
        return None
    first = dat_offs[0]
    if list(window[:first].search(addr_sync)):
        return None
    return start + first


def decode_c64_track(raw: PLLTrack, cyl: int, head: int, nsec: int,
                     source: Path, info) -> Iterator:
    """Decode every Commodore GCR sector attempt across all revolutions.

    Keeps every sector whose 8-byte header passes both GCR validity and its
    XOR checksum, including sectors whose data checksum fails so multi-dump
    voting can reconstruct them.
    """
    from diskstack.candidates import Candidate

    bits, _ = raw.get_all_data()
    bounds = list(itertools.accumulate(r.nr_bits for r in raw.revolutions))
    expected_tracknr = head * 35 + cyl + 1

    for hdr_offs in bits.search(C64_SECTOR_SYNC):
        # Header: 8 bytes (=10 bytes GCR): 0x08, csum, sec, track, id[2], gap[2]
        offs = hdr_offs + 10
        if offs + 80 > len(bits):
            continue
        raw_hdr = bits[offs:offs + 80].tobytes()
        hdr, hdr_valid = _decode_c64_gcr_checked(raw_hdr, check_bytes=6)
        if not hdr_valid or hdr[0] != 0x08:
            continue
        if c64_xor_checksum(hdr[1:6]) != 0:
            continue
        sec_id, trk_nr, _disk_id = struct.unpack('>2BH', hdr[2:6])
        if trk_nr != expected_tracknr or sec_id >= nsec:
            info.unexpected.append((trk_nr, head, sec_id))
            continue

        # Locate the data sync (0xffd57) in the gap after the header.
        dat_pos = _find_data_sync(bits, offs + 8 * 8, 100 * 8,
                                  C64_DATA_SYNC, C64_SECTOR_SYNC)
        if dat_pos is None:
            continue

        # Data block: 260 bytes (=325 bytes GCR): 0x07, data[256], csum, gap[2]
        data_start = dat_pos + 10
        if data_start + 2600 > len(bits):
            continue
        raw_dat = bits[data_start:data_start + 2600].tobytes()
        sec, dat_valid = _decode_c64_gcr_checked(raw_dat, check_bytes=258)
        payload = sec[1:257]
        check = sec[257:258]
        data_ok = (dat_valid and sec[0] == 0x07
                   and c64_xor_checksum(payload) == check[0])
        info.candidates += 1
        if data_ok:
            info.good += 1
        yield Candidate(
            cyl=cyl, head=head, sec_id=sec_id, data=payload,
            id_crc_ok=True, data_crc_ok=data_ok, source=source,
            rev=bisect.bisect_right(bounds, hdr_offs),
            codec=C64_GCR, check=check, mark=0x07,
        )


def decode_apple2_track(raw: PLLTrack, cyl: int, head: int, nsec: int,
                        source: Path, info) -> Iterator:
    """Decode every Apple II 6-and-2 GCR sector attempt across all revolutions.

    Preserves the raw 343-byte 6-and-2 disk nibble stream on ``Candidate.check``
    because differential XOR decoding propagates a single corrupted disk byte
    through the rest of the payload; voting must run on raw nibbles first.
    """
    from diskstack.candidates import Candidate

    bits, _ = raw.get_all_data()
    bounds = list(itertools.accumulate(r.nr_bits for r in raw.revolutions))

    for hdr_offs in bits.search(APPLE2_ADDR_SYNC):
        offs = hdr_offs + 3 * 8
        if offs + 64 > len(bits):
            continue
        raw_hdr = bits[offs:offs + 64].tobytes()
        if any((b & 0xaa) != 0xaa for b in raw_hdr):
            continue
        vol_id, trk_id, sec_id, hdr_csum = decode_apple2_4a4(raw_hdr)
        if hdr_csum != (vol_id ^ trk_id ^ sec_id):
            continue
        if trk_id != cyl or sec_id >= nsec:
            info.unexpected.append((trk_id, head, sec_id))
            continue

        dat_pos = _find_data_sync(bits, offs + 8 * 8, 100 * 8,
                                  APPLE2_DATA_SYNC, APPLE2_ADDR_SYNC)
        if dat_pos is None:
            continue

        raw_dat = bits[dat_pos + 3 * 8:dat_pos + 400 * 8].tobytes()
        nibbles = extract_apple2_nibbles(raw_dat, APPLE2_NIBBLE_LEN)
        if nibbles is None:
            continue
        payload, status = decode_apple2_nibbles(nibbles)
        data_ok = status == 0
        info.candidates += 1
        if data_ok:
            info.good += 1
        yield Candidate(
            cyl=cyl, head=head, sec_id=sec_id, data=payload,
            id_crc_ok=True, data_crc_ok=data_ok, source=source,
            rev=bisect.bisect_right(bounds, hdr_offs),
            codec=APPLE2_GCR, check=nibbles, mark=0xad,
        )


def encode_c64_master_track(cyl: int, head: int,
                            sectors: Sequence[Optional[bytes]],
                            clock: float,
                            disk_id: int = 0x4142) -> MasterTrack:
    """Build a Greaseweazle ``MasterTrack`` for one Commodore 1541/1571 track."""
    tracknr = head * 35 + cyl + 1
    out = bytearray(b'\x55' * 10)
    for sec_id, sector in enumerate(sectors):
        data = _BAD_SECTOR if sector is None else sector
        if len(data) != SECTOR_SIZE:
            raise ValueError(
                f'C64 sector {sec_id} must be {SECTOR_SIZE} bytes, '
                f'got {len(data)}')
        hdr_body = struct.pack('>2BH', sec_id, tracknr, disk_id)
        hdr = (bytes([0x08, c64_xor_checksum(hdr_body)])
               + hdr_body + b'\x0f\x0f')
        out += b'\xff' * 5 + encode_c64_gcr(hdr) + b'\x55' * 9
        dat = bytes([0x07]) + data + bytes([c64_xor_checksum(data), 0x0f, 0x0f])
        out += b'\xff' * 5 + encode_c64_gcr(dat) + b'\x55' * 9
    tlen = int(C64_TIME_PER_REV / clock) & ~31
    pad = tlen // 8 - len(out)
    if pad > 0:
        out += b'\x55' * pad
    return MasterTrack(bits=bytes(out), time_per_rev=C64_TIME_PER_REV)


def encode_apple2_master_track(cyl: int, head: int,
                               sectors: Sequence[Optional[bytes]],
                               clock: float = 3.92e-6,
                               vol_id: int = 254) -> MasterTrack:
    """Build a Greaseweazle ``MasterTrack`` for one Apple II 16-sector track."""
    del head  # Apple II 5.25" GCR headers encode only (vol, track, sector).
    bits = _APPLE2_GAP4 * 300
    for sec_id, sector in enumerate(sectors):
        data = _BAD_SECTOR if sector is None else sector
        if len(data) != SECTOR_SIZE:
            raise ValueError(
                f'Apple II sector {sec_id} must be {SECTOR_SIZE} bytes, '
                f'got {len(data)}')
        bits += _APPLE2_FF40 * 18 + _APPLE2_FF32 + APPLE2_ADDR_SYNC
        bits.frombytes(encode_apple2_4a4(
            [vol_id, cyl, sec_id, vol_id ^ cyl ^ sec_id]))
        bits += APPLE2_TRAILER + _APPLE2_FF40 * 6 + APPLE2_DATA_SYNC
        bits.frombytes(encode_apple2_sector(data))
        bits += APPLE2_TRAILER
    tlen = int(APPLE2_TIME_PER_REV / clock)
    if tlen > len(bits):
        bits += _APPLE2_GAP4 * (tlen - len(bits))
    return MasterTrack(bits=bits, time_per_rev=APPLE2_TIME_PER_REV)


__all__ = [
    'APPLE2_ADDR_SYNC', 'APPLE2_DATA_SYNC', 'APPLE2_ENCODED_LEN',
    'APPLE2_GCR', 'APPLE2_LOWPASS_THRESH', 'APPLE2_NIBBLE_LEN',
    'APPLE2_TIME_PER_REV', 'APPLE2_TRAILER',
    'C64_DATA_SYNC', 'C64_GCR', 'C64_LOWPASS_THRESH', 'C64_SECTOR_SYNC',
    'C64_TIME_PER_REV', 'GCR_CODECS', 'SECTOR_SIZE',
    'c64_xor_checksum', 'decode_apple2_4a4', 'decode_apple2_nibbles',
    'decode_apple2_sector', 'decode_apple2_track',
    'decode_c64_gcr', 'decode_c64_track',
    'encode_apple2_4a4', 'encode_apple2_master_track', 'encode_apple2_sector',
    'encode_c64_gcr', 'encode_c64_master_track', 'extract_apple2_nibbles',
]
