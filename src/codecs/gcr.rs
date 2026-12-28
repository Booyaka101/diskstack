use std::path::Path;

use crate::bits::BitVec;
use crate::candidates::{Candidate, SourceInfo};
use crate::filler::make_filler;
use crate::flux::{revolution_index, MasterTrack, PllTrack};

pub const C64_GCR: &str = "c64.gcr";
pub const APPLE2_GCR: &str = "apple2.gcr";

pub const C64_TIME_PER_REV: f64 = 0.2;
pub const C64_LOWPASS_THRESH: f64 = 2.5e-6;
pub const APPLE2_TIME_PER_REV: f64 = 0.2;
pub const APPLE2_LOWPASS_THRESH: f64 = 2.5e-6;

pub const SECTOR_SIZE: usize = 256;
pub const APPLE2_ENCODED_LEN: usize = 342;
pub const APPLE2_NIBBLE_LEN: usize = APPLE2_ENCODED_LEN + 1;

pub const C64_ENC: [u8; 16] = [
    0x0a, 0x0b, 0x12, 0x13, 0x0e, 0x0f, 0x16, 0x17, 0x09, 0x19, 0x1a, 0x1b, 0x0d, 0x1d, 0x1e, 0x15,
];

const fn build_c64_dec() -> [i8; 32] {
    let mut table = [-1i8; 32];
    let mut i = 0usize;
    while i < 16 {
        table[C64_ENC[i] as usize] = i as i8;
        i += 1;
    }
    table
}

pub const C64_DEC: [i8; 32] = build_c64_dec();

pub const APPLE2_6A2_ENC: [u8; 64] = [
    0x96, 0x97, 0x9a, 0x9b, 0x9d, 0x9e, 0x9f, 0xa6, 0xa7, 0xab, 0xac, 0xad, 0xae, 0xaf, 0xb2, 0xb3,
    0xb4, 0xb5, 0xb6, 0xb7, 0xb9, 0xba, 0xbb, 0xbc, 0xbd, 0xbe, 0xbf, 0xcb, 0xcd, 0xce, 0xcf, 0xd3,
    0xd6, 0xd7, 0xd9, 0xda, 0xdb, 0xdc, 0xdd, 0xde, 0xdf, 0xe5, 0xe6, 0xe7, 0xe9, 0xea, 0xeb, 0xec,
    0xed, 0xee, 0xef, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf9, 0xfa, 0xfb, 0xfc, 0xfd, 0xfe, 0xff,
];

const fn build_apple2_dec() -> [i8; 256] {
    let mut table = [-1i8; 256];
    let mut i = 0usize;
    while i < 64 {
        table[APPLE2_6A2_ENC[i] as usize] = i as i8;
        i += 1;
    }
    table
}

pub const APPLE2_6A2_DEC: [i8; 256] = build_apple2_dec();

pub fn c64_sector_sync() -> BitVec {
    BitVec::from_bytes_truncated(&[0xff, 0xd4, 0x90], 20)
}

pub fn c64_data_sync() -> BitVec {
    BitVec::from_bytes_truncated(&[0xff, 0xd5, 0x70], 20)
}

pub fn apple2_addr_sync() -> BitVec {
    BitVec::from_bytes(&[0xd5, 0xaa, 0x96])
}

pub fn apple2_data_sync() -> BitVec {
    BitVec::from_bytes(&[0xd5, 0xaa, 0xad])
}

pub fn apple2_trailer() -> BitVec {
    BitVec::from_bytes(&[0xde, 0xaa, 0xeb])
}

pub fn is_gcr_codec(codec: &str) -> bool {
    codec == C64_GCR || codec == APPLE2_GCR
}

pub fn c64_xor_checksum(data: &[u8]) -> u8 {
    data.iter().fold(0u8, |acc, &b| acc ^ b)
}

pub fn encode_c64_gcr(data: &[u8]) -> Vec<u8> {
    assert_eq!(
        data.len() % 4,
        0,
        "C64 GCR encode length must be multiple of 4"
    );
    let mut out = Vec::with_capacity((data.len() / 4) * 5);
    for chunk in data.chunks_exact(4) {
        let (b0, b1, b2, b3) = (chunk[0], chunk[1], chunk[2], chunk[3]);
        let v: u64 = (u64::from(C64_ENC[(b0 >> 4) as usize]) << 35)
            | (u64::from(C64_ENC[(b0 & 0x0f) as usize]) << 30)
            | (u64::from(C64_ENC[(b1 >> 4) as usize]) << 25)
            | (u64::from(C64_ENC[(b1 & 0x0f) as usize]) << 20)
            | (u64::from(C64_ENC[(b2 >> 4) as usize]) << 15)
            | (u64::from(C64_ENC[(b2 & 0x0f) as usize]) << 10)
            | (u64::from(C64_ENC[(b3 >> 4) as usize]) << 5)
            | u64::from(C64_ENC[(b3 & 0x0f) as usize]);
        let bytes = v.to_be_bytes();
        out.extend_from_slice(&bytes[3..8]);
    }
    out
}

pub fn decode_c64_gcr_checked(raw: &[u8], check_bytes: Option<usize>) -> (Vec<u8>, bool) {
    assert_eq!(
        raw.len() % 5,
        0,
        "C64 GCR decode length must be multiple of 5"
    );
    let out_len = (raw.len() / 5) * 4;
    let limit = check_bytes.map_or(out_len, |c| c.min(out_len));
    let mut out = vec![0u8; out_len];
    let mut valid = true;
    let mut o = 0usize;
    for chunk in raw.chunks_exact(5) {
        let v = (u64::from(chunk[0]) << 32)
            | (u64::from(chunk[1]) << 24)
            | (u64::from(chunk[2]) << 16)
            | (u64::from(chunk[3]) << 8)
            | u64::from(chunk[4]);
        for shift in [30u32, 20, 10, 0] {
            let hi = C64_DEC[((v >> (shift + 5)) & 0x1f) as usize];
            let lo = C64_DEC[((v >> shift) & 0x1f) as usize];
            if o < limit && (hi < 0 || lo < 0) {
                valid = false;
            }
            out[o] = (((hi as i32) << 4) | (lo as i32)) as u8;
            o += 1;
        }
    }
    (out, valid)
}

pub fn decode_c64_gcr(raw: &[u8]) -> Vec<u8> {
    decode_c64_gcr_checked(raw, None).0
}

pub fn decode_apple2_4a4(raw: &[u8]) -> (u8, u8, u8, u8) {
    debug_assert_eq!(raw.len(), 8);
    let dec = |hi: u8, lo: u8| -> u8 {
        let w = u16::from_be_bytes([hi, lo]);
        (w & (w >> 7)) as u8
    };
    (
        dec(raw[0], raw[1]),
        dec(raw[2], raw[3]),
        dec(raw[4], raw[5]),
        dec(raw[6], raw[7]),
    )
}

pub fn encode_apple2_4a4(values: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 2);
    for &x in values {
        out.push((x >> 1) | 0xaa);
        out.push(x | 0xaa);
    }
    out
}

pub fn extract_apple2_nibbles(raw: &[u8], count: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(count);
    let mut result = 0u8;
    for &byte in raw {
        if result == 0 && (byte & 0x80) != 0 {
            out.push(byte);
            if out.len() == count {
                return Some(out);
            }
            continue;
        }
        let mut x = byte;
        for _ in 0..8 {
            result = (result << 1) | (x >> 7);
            x <<= 1;
            if (result & 0x80) != 0 {
                out.push(result);
                if out.len() == count {
                    return Some(out);
                }
                result = 0;
            }
        }
    }
    None
}

pub fn decode_apple2_nibbles(nibbles: &[u8]) -> (Vec<u8>, u8) {
    if nibbles.len() != APPLE2_NIBBLE_LEN {
        return (vec![0u8; SECTOR_SIZE], 1);
    }
    let mut out = vec![0u8; SECTOR_SIZE];
    let mut checksum = 0u8;
    let mut invalid = false;
    for i in 0..APPLE2_ENCODED_LEN {
        let sym = APPLE2_6A2_DEC[nibbles[i] as usize];
        if sym < 0 {
            invalid = true;
            checksum ^= 0xff;
        } else {
            checksum ^= sym as u8;
        }
        if i >= 86 {
            out[i - 86] |= checksum << 2;
        } else {
            out[i] = ((checksum >> 1) & 0x01) | ((checksum << 1) & 0x02);
            out[i + 86] = ((checksum >> 3) & 0x01) | ((checksum >> 1) & 0x02);
            if i + 172 < SECTOR_SIZE {
                out[i + 172] = ((checksum >> 5) & 0x01) | ((checksum >> 3) & 0x02);
            }
        }
    }
    checksum &= 0x3f;
    let disk_csum = APPLE2_6A2_DEC[nibbles[APPLE2_ENCODED_LEN] as usize];
    if invalid || disk_csum < 0 || checksum != disk_csum as u8 {
        return (out, 1);
    }
    (out, 0)
}

pub fn decode_apple2_sector(raw: &[u8]) -> (Vec<u8>, u8) {
    match extract_apple2_nibbles(raw, APPLE2_NIBBLE_LEN) {
        Some(nibbles) => decode_apple2_nibbles(&nibbles),
        None => (vec![0u8; SECTOR_SIZE], 1),
    }
}

pub fn encode_apple2_sector(data: &[u8]) -> Vec<u8> {
    assert_eq!(data.len(), SECTOR_SIZE);
    let mut out = vec![0u8; APPLE2_NIBBLE_LEN];
    let mut checksum = 0u8;
    for i in 0..APPLE2_ENCODED_LEN {
        let value = if i >= 86 {
            data[i - 86] >> 2
        } else {
            let t0 = data[i];
            let mut v = ((t0 & 1) << 1) | ((t0 & 2) >> 1);
            let t1 = data[i + 86];
            v |= ((t1 & 1) << 3) | ((t1 & 2) << 1);
            if i + 172 < SECTOR_SIZE {
                let t2 = data[i + 172];
                v |= ((t2 & 1) << 5) | ((t2 & 2) << 3);
            }
            v
        };
        out[i] = APPLE2_6A2_ENC[(checksum ^ value) as usize];
        checksum = value;
    }
    out[APPLE2_ENCODED_LEN] = APPLE2_6A2_ENC[checksum as usize];
    out
}

pub fn find_data_sync(
    bits: &BitVec,
    start: usize,
    window_bits: usize,
    data_sync: &BitVec,
    addr_sync: &BitVec,
) -> Option<usize> {
    let end = (start + window_bits).min(bits.len());
    let dat_offs = bits.search_range(data_sync, start, end);
    let first = *dat_offs.first()?;
    if !bits.search_range(addr_sync, start, first).is_empty() {
        return None;
    }
    Some(first)
}

#[allow(clippy::too_many_arguments)]
fn push_gcr_candidate(
    out: &mut Vec<Candidate>,
    info: &mut SourceInfo,
    (cyl, head, sec_id): (usize, usize, usize),
    data: Vec<u8>,
    data_ok: bool,
    source: &Path,
    rev: usize,
    codec: &str,
    check: Vec<u8>,
    mark: u8,
) {
    info.candidates += 1;
    if data_ok {
        info.good += 1;
    }
    out.push(Candidate {
        cyl,
        head,
        sec_id,
        data,
        id_crc_ok: true,
        data_crc_ok: data_ok,
        source: source.to_path_buf(),
        rev,
        codec: codec.to_string(),
        check,
        mark,
        flux: None,
    });
}

pub fn decode_c64_track(
    raw: &PllTrack,
    cyl: usize,
    head: usize,
    nsec: usize,
    source: &Path,
    info: &mut SourceInfo,
) -> Vec<Candidate> {
    let bits = &raw.bits;
    let bounds = raw.rev_bounds();
    let expected_tracknr = (head * 35 + cyl + 1) as u8;
    let sec_sync = c64_sector_sync();
    let dat_sync = c64_data_sync();
    let mut out = Vec::new();

    for hdr_offs in bits.search(&sec_sync) {
        let offs = hdr_offs + 10;
        if offs + 80 > bits.len() {
            continue;
        }
        let raw_hdr = bits.slice_to_bytes(offs, 80);
        let (hdr, hdr_valid) = decode_c64_gcr_checked(&raw_hdr, Some(6));
        if !hdr_valid || hdr[0] != 0x08 || c64_xor_checksum(&hdr[1..6]) != 0 {
            continue;
        }
        let sec_id = hdr[2] as usize;
        let trk_nr = hdr[3];
        if trk_nr != expected_tracknr || sec_id >= nsec {
            info.unexpected.push((trk_nr as usize, head, sec_id));
            continue;
        }
        let Some(dat_pos) = find_data_sync(bits, offs + 8 * 8, 100 * 8, &dat_sync, &sec_sync)
        else {
            continue;
        };
        let data_start = dat_pos + 10;
        if data_start + 2600 > bits.len() {
            continue;
        }
        let raw_dat = bits.slice_to_bytes(data_start, 2600);
        let (sec, dat_valid) = decode_c64_gcr_checked(&raw_dat, Some(258));
        let payload = sec[1..257].to_vec();
        let check = vec![sec[257]];
        let data_ok = dat_valid && sec[0] == 0x07 && c64_xor_checksum(&payload) == check[0];
        push_gcr_candidate(
            &mut out,
            info,
            (cyl, head, sec_id),
            payload,
            data_ok,
            source,
            revolution_index(&bounds, hdr_offs),
            C64_GCR,
            check,
            0x07,
        );
    }
    out
}

pub fn decode_apple2_track(
    raw: &PllTrack,
    cyl: usize,
    head: usize,
    nsec: usize,
    source: &Path,
    info: &mut SourceInfo,
) -> Vec<Candidate> {
    let bits = &raw.bits;
    let bounds = raw.rev_bounds();
    let addr_sync = apple2_addr_sync();
    let dat_sync = apple2_data_sync();
    let mut out = Vec::new();

    for hdr_offs in bits.search(&addr_sync) {
        let offs = hdr_offs + 3 * 8;
        if offs + 64 > bits.len() {
            continue;
        }
        let raw_hdr = bits.slice_to_bytes(offs, 64);
        if raw_hdr.iter().any(|&b| (b & 0xaa) != 0xaa) {
            continue;
        }
        let (vol_id, trk_id, sec_id_u8, hdr_csum) = decode_apple2_4a4(&raw_hdr);
        if hdr_csum != (vol_id ^ trk_id ^ sec_id_u8) {
            continue;
        }
        let sec_id = sec_id_u8 as usize;
        if (trk_id as usize) != cyl || sec_id >= nsec {
            info.unexpected.push((trk_id as usize, head, sec_id));
            continue;
        }
        let Some(dat_pos) = find_data_sync(bits, offs + 8 * 8, 100 * 8, &dat_sync, &addr_sync)
        else {
            continue;
        };
        let raw_dat = bits.slice_to_bytes(dat_pos + 3 * 8, (400 - 3) * 8);
        let Some(nibbles) = extract_apple2_nibbles(&raw_dat, APPLE2_NIBBLE_LEN) else {
            continue;
        };
        let (payload, status) = decode_apple2_nibbles(&nibbles);
        push_gcr_candidate(
            &mut out,
            info,
            (cyl, head, sec_id),
            payload,
            status == 0,
            source,
            revolution_index(&bounds, hdr_offs),
            APPLE2_GCR,
            nibbles,
            0xad,
        );
    }
    out
}

pub fn encode_c64_master_track(
    cyl: usize,
    head: usize,
    sectors: &[Option<&[u8]>],
    clock: f64,
    disk_id: u16,
) -> MasterTrack {
    let tracknr = (head * 35 + cyl + 1) as u8;
    let bad = make_filler(SECTOR_SIZE);
    let mut out = vec![0x55u8; 10];
    for (sec_id, sector) in sectors.iter().enumerate() {
        let data: &[u8] = sector.unwrap_or(&bad);
        assert_eq!(data.len(), SECTOR_SIZE);
        let id_bytes = disk_id.to_be_bytes();
        let hdr_body = [sec_id as u8, tracknr, id_bytes[0], id_bytes[1]];
        let hdr = [
            0x08,
            c64_xor_checksum(&hdr_body),
            hdr_body[0],
            hdr_body[1],
            hdr_body[2],
            hdr_body[3],
            0x0f,
            0x0f,
        ];
        out.extend_from_slice(&[0xff; 5]);
        out.extend_from_slice(&encode_c64_gcr(&hdr));
        out.extend_from_slice(&[0x55; 9]);

        let mut dat = Vec::with_capacity(260);
        dat.push(0x07);
        dat.extend_from_slice(data);
        dat.push(c64_xor_checksum(data));
        dat.push(0x0f);
        dat.push(0x0f);
        out.extend_from_slice(&[0xff; 5]);
        out.extend_from_slice(&encode_c64_gcr(&dat));
        out.extend_from_slice(&[0x55; 9]);
    }
    let tlen = ((C64_TIME_PER_REV / clock) as usize) & !31;
    let pad = (tlen / 8).saturating_sub(out.len());
    out.resize(out.len() + pad, 0x55);
    MasterTrack::new(BitVec::from_bytes(&out), C64_TIME_PER_REV)
}

pub fn encode_apple2_master_track(
    cyl: usize,
    sectors: &[Option<&[u8]>],
    clock: f64,
    vol_id: u8,
) -> MasterTrack {
    let bad = make_filler(SECTOR_SIZE);
    let gap4 = BitVec::from_bit_str("1");
    let ff40 = BitVec::from_bit_str("1111111100");
    let ff32 = BitVec::from_bit_str("11111111");
    let addr_sync = apple2_addr_sync();
    let dat_sync = apple2_data_sync();
    let trailer = apple2_trailer();

    let mut bits = BitVec::new();
    bits.extend_repeat(&gap4, 300);
    for (sec_id, sector) in sectors.iter().enumerate() {
        let data: &[u8] = sector.unwrap_or(&bad);
        assert_eq!(data.len(), SECTOR_SIZE);
        bits.extend_repeat(&ff40, 18);
        bits.extend_from_bitvec(&ff32);
        bits.extend_from_bitvec(&addr_sync);
        bits.extend_from_bytes(&encode_apple2_4a4(&[
            vol_id,
            cyl as u8,
            sec_id as u8,
            vol_id ^ (cyl as u8) ^ (sec_id as u8),
        ]));
        bits.extend_from_bitvec(&trailer);
        bits.extend_repeat(&ff40, 6);
        bits.extend_from_bitvec(&dat_sync);
        bits.extend_from_bytes(&encode_apple2_sector(data));
        bits.extend_from_bitvec(&trailer);
    }
    let tlen = (APPLE2_TIME_PER_REV / clock) as usize;
    if tlen > bits.len() {
        bits.extend_repeat(&gap4, tlen - bits.len());
    }
    MasterTrack::new(bits, APPLE2_TIME_PER_REV)
}
