use std::collections::HashMap;
use std::path::Path;

use crate::bits::BitVec;
use crate::containers::FluxReader;
use crate::error::{DiskStackError, Result};
use crate::flux::{Flux, MasterTrack};

const HFEV3_NOP: u8 = 0xf0;
const HFEV3_INDEX: u8 = 0xf1;
const HFEV3_BITRATE: u8 = 0xf2;
const HFEV3_SKIPBITS: u8 = 0xf3;
const HFEV3_RAND: u8 = 0xf4;

#[derive(Debug, Clone)]
pub struct HfeImage {
    pub to_track: HashMap<(usize, usize), MasterTrack>,
}

impl HfeImage {
    pub fn from_file(path: &Path) -> Result<Self> {
        let dat = std::fs::read(path)
            .map_err(|e| DiskStackError::new(format!("{}: {e}", path.display())))?;
        Self::from_bytes(&dat).map_err(|e| DiskStackError::new(format!("{}: {e}", path.display())))
    }

    pub fn from_bytes(dat: &[u8]) -> Result<Self> {
        if dat.len() < 20 {
            return Err(DiskStackError::new("truncated or corrupt hfe file"));
        }
        let sig = &dat[0..8];
        let version = if sig == b"HXCHFEV3" {
            3u8
        } else if sig == b"HXCPICFE" {
            1u8
        } else {
            return Err(DiskStackError::new("Not a valid HFE file"));
        };
        let f_rev = dat[8];
        let n_cyl = dat[9] as usize;
        let n_side = dat[10] as usize;
        let bitrate = u16::from_le_bytes([dat[12], dat[13]]) as usize;
        let tlut_base = u16::from_le_bytes([dat[18], dat[19]]) as usize;

        if f_rev > 1 {
            return Err(DiskStackError::new("Not a valid HFE file"));
        }
        if n_cyl == 0 {
            return Err(DiskStackError::new("HFE: Invalid #cyls"));
        }
        if n_side == 0 || n_side >= 3 {
            return Err(DiskStackError::new("HFE: Invalid #sides"));
        }
        if bitrate == 0 {
            return Err(DiskStackError::new("HFE: Invalid bitrate"));
        }

        let tlut_start = tlut_base
            .checked_mul(512)
            .ok_or_else(|| DiskStackError::new("truncated or corrupt hfe file"))?;
        let tlut_end = tlut_start
            .checked_add(n_cyl * 4)
            .ok_or_else(|| DiskStackError::new("truncated or corrupt hfe file"))?;
        if tlut_end > dat.len() {
            return Err(DiskStackError::new("truncated or corrupt hfe file"));
        }
        let tlut = &dat[tlut_start..tlut_end];

        let mut to_track = HashMap::new();
        for cyl in 0..n_cyl {
            let base_offset = u16::from_le_bytes([tlut[cyl * 4], tlut[cyl * 4 + 1]]) as usize;
            let length = u16::from_le_bytes([tlut[cyl * 4 + 2], tlut[cyl * 4 + 3]]) as usize;
            for side in 0..n_side {
                let mut offset = base_offset;
                let mut todo = length / 2;
                let mut tdat = Vec::with_capacity(todo);
                while todo > 0 {
                    let d_off = offset
                        .checked_mul(512)
                        .and_then(|v| v.checked_add(side * 256))
                        .ok_or_else(|| DiskStackError::new("truncated or corrupt hfe file"))?;
                    let d_nr = todo.min(256);
                    let d_end = d_off
                        .checked_add(d_nr)
                        .ok_or_else(|| DiskStackError::new("truncated or corrupt hfe file"))?;
                    if d_end > dat.len() {
                        return Err(DiskStackError::new("truncated or corrupt hfe file"));
                    }
                    tdat.extend_from_slice(&dat[d_off..d_end]);
                    todo -= d_nr;
                    offset += 1;
                }
                let mut bits = BitVec::from_bytes(&tdat);
                bits.byte_reverse();
                let time_per_rev = (bits.len() as f64) / (2000.0 * (bitrate as f64));
                let track = if version == 1 {
                    MasterTrack::new(bits, time_per_rev)
                } else {
                    hfev3_mk_track(cyl, side, &bits.to_bytes())?
                };
                to_track.insert((cyl, side), track);
            }
        }
        Ok(Self { to_track })
    }
}

fn add_weak(weak: &mut Vec<(usize, usize)>, pos: usize, nr: usize) {
    if let Some(last) = weak.last_mut() {
        if last.0 + last.1 == pos {
            last.1 += nr;
            return;
        }
    }
    weak.push((pos, nr));
}

fn hfev3_mk_track(cyl: usize, head: usize, tdat: &[u8]) -> Result<MasterTrack> {
    let mut bits = BitVec::new();
    let mut ticks: Vec<u8> = Vec::new();
    let mut weak: Vec<(usize, usize)> = Vec::new();

    let mut i = 0usize;
    let mut rate = 0u8;
    while i < tdat.len() {
        let x = tdat[i];
        i += 1;
        match x {
            HFEV3_NOP | HFEV3_INDEX => {}
            HFEV3_BITRATE => {
                if i >= tdat.len() {
                    break;
                }
                rate = tdat[i];
                i += 1;
            }
            HFEV3_SKIPBITS => {
                if i + 2 > tdat.len() {
                    return Err(DiskStackError::new(format!(
                        "T{cyl}.{head}: HFEv3: Truncated skipbits opcode"
                    )));
                }
                let nr = tdat[i] as usize;
                let mut val = tdat[i + 1];
                i += 2;
                if nr == 0 || nr >= 8 {
                    return Err(DiskStackError::new(format!(
                        "T{cyl}.{head}: HFEv3: Bad skipbits value: {nr}"
                    )));
                }
                if val == HFEV3_RAND {
                    add_weak(&mut weak, bits.len(), 8 - nr);
                    val = 0;
                }
                let shifted = u16::from(val) << nr;
                if shifted > 0xff {
                    return Err(DiskStackError::new(format!(
                        "T{cyl}.{head}: HFEv3: Bad skipbits: 0x{val:02x}<<{nr} = 0x{shifted:04x}"
                    )));
                }
                let b = shifted as u8;
                for bit_i in 0..(8 - nr) {
                    bits.push(((b >> (7 - bit_i)) & 1) != 0);
                }
                for _ in 0..(8 - nr) {
                    ticks.push(rate);
                }
            }
            HFEV3_RAND => {
                add_weak(&mut weak, bits.len(), 8);
                bits.extend_from_bytes(&[0]);
                for _ in 0..8 {
                    ticks.push(rate);
                }
            }
            _ => {
                if (x & 0xf0) == 0xf0 {
                    return Err(DiskStackError::new(format!(
                        "T{cyl}.{head}: HFEv3: unrecognised opcode {x:02x}"
                    )));
                }
                bits.extend_from_bytes(&[x]);
                for _ in 0..8 {
                    ticks.push(rate);
                }
            }
        }
    }

    if rate == 0 {
        return Err(DiskStackError::new("HFEv3: Bitrate was never set in track"));
    }
    for t in &mut ticks {
        if *t != 0 {
            break;
        }
        *t = rate;
    }

    let bit_ticks: Vec<f64> = ticks.into_iter().map(f64::from).collect();
    let total_ticks: f64 = bit_ticks.iter().sum();
    if bits.is_empty() || total_ticks <= 0.0 {
        return Err(DiskStackError::new(format!(
            "T{cyl}.{head}: HFEv3: Empty track"
        )));
    }
    let mut mt = MasterTrack::new(bits, total_ticks / 36e6);
    mt.bit_ticks = Some(bit_ticks);
    mt.weak = weak;
    Ok(mt)
}

impl FluxReader for HfeImage {
    fn get_track(&self, cyl: usize, head: usize) -> Result<Option<Flux>> {
        Ok(self.to_track.get(&(cyl, head)).map(|mt| mt.flux(None)))
    }
}

/// Write a HFEv1 image from MasterTracks (used by tests).
pub fn write_hfe_v1(tracks: &HashMap<(usize, usize), MasterTrack>, bitrate: u16) -> Vec<u8> {
    let n_cyl = tracks.keys().map(|&(c, _)| c).max().unwrap_or(0) + 1;
    let n_side = if tracks.keys().any(|&(_, h)| h == 1) {
        2u8
    } else {
        1u8
    };
    let mut tlut = Vec::new();
    let mut tdat = Vec::new();

    for c in 0..n_cyl {
        let s0 = tracks.get(&(c, 0)).map(|mt| {
            let mut b = BitVec::from_bytes(&mt.bits.to_bytes());
            b.byte_reverse();
            b.to_bytes()
        });
        let s1 = tracks.get(&(c, 1)).map(|mt| {
            let mut b = BitVec::from_bytes(&mt.bits.to_bytes());
            b.byte_reverse();
            b.to_bytes()
        });
        let b0 = s0.unwrap_or_default();
        let b1 = s1.unwrap_or_default();
        let nr_bytes = b0.len().max(b1.len());
        let nr_blocks = nr_bytes.div_ceil(256);
        let blk_off = (tdat.len() / 512 + 2) as u16;
        tlut.extend_from_slice(&blk_off.to_le_bytes());
        tlut.extend_from_slice(&((2 * nr_bytes) as u16).to_le_bytes());
        for blk in 0..nr_blocks {
            for side_buf in [&b0, &b1] {
                let start = blk * 256;
                let end = (start + 256).min(side_buf.len());
                let slice = if start < side_buf.len() {
                    &side_buf[start..end]
                } else {
                    &[]
                };
                tdat.extend_from_slice(slice);
                tdat.resize(tdat.len() + (256 - slice.len()), 0x88);
            }
        }
    }

    let mut header = Vec::with_capacity(512);
    header.extend_from_slice(b"HXCPICFE");
    header.push(0); // f_rev
    header.push(n_cyl as u8);
    header.push(n_side);
    header.push(0xff); // encoding
    header.extend_from_slice(&bitrate.to_le_bytes());
    header.extend_from_slice(&0u16.to_le_bytes()); // rpm
    header.push(0xff); // interface
    header.push(1); // rsvd
    header.extend_from_slice(&1u16.to_le_bytes()); // tlut offset
    header.push(0xff); // write_allowed
    header.push(0xff); // single_step
    header.resize(512, 0xff);
    tlut.resize(512, 0xff);

    let mut out = Vec::with_capacity(header.len() + tlut.len() + tdat.len());
    out.extend_from_slice(&header);
    out.extend_from_slice(&tlut);
    out.extend_from_slice(&tdat);
    out
}
