use crate::bits::BitVec;
use crate::codecs::ibm;
use crate::filler::make_filler;
use crate::flux::{Flux, MasterTrack, Pll, PllTrack};

pub const AMIGA_SYNC_BYTES: [u8; 4] = [0x44, 0x89, 0x44, 0x89];
pub const AMIGA_TIME_PER_REV: f64 = 0.2;
pub const AMIGA_DD_CLOCK: f64 = 14.0 / 7_093_790.0;
pub const AMIGA_HD_CLOCK: f64 = AMIGA_DD_CLOCK / 2.0;

pub fn sync_pattern() -> BitVec {
    BitVec::from_bytes(&AMIGA_SYNC_BYTES)
}

pub fn encode(dat: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(dat.len() * 2);
    for &b in dat {
        out.push((b >> 1) & 0x55);
    }
    for &b in dat {
        out.push(b & 0x55);
    }
    out
}

pub fn decode(dat: &[u8]) -> Vec<u8> {
    let len = dat.len() / 2;
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        out.push(((dat[i] << 1) & 0xaa) | (dat[len + i] & 0x55));
    }
    out
}

pub fn checksum(dat: &[u8]) -> u32 {
    let mut csum = 0u32;
    for chunk in dat.chunks_exact(4) {
        let word = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        csum ^= word;
    }
    (csum ^ (csum >> 1)) & 0x5555_5555
}

/// Probe a flux track for valid AmigaDOS sectors, returning count of unique valid sectors found.
pub fn probe_flux(
    flux: &Flux,
    cyl: usize,
    head: usize,
    nsec: usize,
    clock: f64,
    pll: Option<&Pll>,
) -> usize {
    let raw = PllTrack::new(clock, flux, Some(AMIGA_TIME_PER_REV), pll, None);
    let tracknr = (cyl * 2 + head) as u8;
    let mut found = vec![false; nsec];
    let mut mapped = vec![false; nsec];

    for offs in raw.bits.search(&sync_pattern()) {
        if offs + 544 * 16 > raw.bits.len() {
            continue;
        }
        let sec = raw.bits.slice_to_bytes(offs, 544 * 16);
        if sec.len() != 1088 {
            continue;
        }
        let header = decode(&sec[4..12]);
        let (fmt_byte, trk, sec_id, togo) =
            (header[0], header[1], header[2] as usize, header[3] as usize);
        if fmt_byte != 0xff || trk != tracknr || sec_id >= nsec || togo == 0 || togo > nsec {
            continue;
        }
        if found[sec_id] || mapped[nsec - togo] {
            continue;
        }
        let label = decode(&sec[12..44]);
        let hsum_bytes = decode(&sec[44..52]);
        let hsum = u32::from_be_bytes([hsum_bytes[0], hsum_bytes[1], hsum_bytes[2], hsum_bytes[3]]);
        let mut hdr_label = Vec::with_capacity(20);
        hdr_label.extend_from_slice(&header);
        hdr_label.extend_from_slice(&label);
        if hsum != checksum(&hdr_label) {
            continue;
        }
        let dsum_bytes = decode(&sec[52..60]);
        let dsum = u32::from_be_bytes([dsum_bytes[0], dsum_bytes[1], dsum_bytes[2], dsum_bytes[3]]);
        let data = decode(&sec[60..1084]);
        if dsum != checksum(&data) {
            continue;
        }
        found[sec_id] = true;
        mapped[nsec - togo] = true;
        if found.iter().all(|&f| f) {
            break;
        }
    }
    found.into_iter().filter(|&f| f).count()
}

pub fn master_track(
    cyl: usize,
    head: usize,
    nsec: usize,
    clock: f64,
    sectors: &[Option<&[u8]>],
) -> MasterTrack {
    let tracknr = (cyl * 2 + head) as u8;
    let bad = make_filler(512);
    let mut t = encode(&vec![0u8; 128 * (nsec / 11)]);
    for (nr, sec_id) in (0..nsec).enumerate() {
        let data: &[u8] = sectors.get(sec_id).and_then(|s| *s).unwrap_or(&bad);
        let label = [0u8; 16];
        let header = [0xff, tracknr, sec_id as u8, (nsec - nr) as u8];
        let mut hdr_label = Vec::with_capacity(20);
        hdr_label.extend_from_slice(&header);
        hdr_label.extend_from_slice(&label);
        t.extend_from_slice(&AMIGA_SYNC_BYTES);
        t.extend_from_slice(&encode(&header));
        t.extend_from_slice(&encode(&label));
        t.extend_from_slice(&encode(&checksum(&hdr_label).to_be_bytes()));
        t.extend_from_slice(&encode(&checksum(data).to_be_bytes()));
        t.extend_from_slice(&encode(data));
        t.extend_from_slice(&encode(&[0u8; 2]));
    }
    let tlen = (((AMIGA_TIME_PER_REV / clock) as usize) + 31) & !31;
    let pad = (tlen / 8).saturating_sub(t.len());
    t.resize(t.len() + pad, 0);
    MasterTrack::new(BitVec::from_bytes(&ibm::mfm_encode(&t)), AMIGA_TIME_PER_REV)
}
