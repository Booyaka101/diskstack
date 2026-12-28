use std::collections::HashMap;
use std::path::Path;

use crate::containers::FluxReader;
use crate::error::{DiskStackError, Result};
use crate::flux::{cue_flux, Flux};

pub const SCP_SAMPLE_FREQ: f64 = 40_000_000.0;

#[derive(Debug, Clone)]
pub struct ScpTrack {
    pub tdh: Vec<u8>,
    pub dat: Vec<u8>,
    pub splice: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct ScpImage {
    pub to_track: HashMap<usize, ScpTrack>,
}

impl ScpImage {
    pub fn from_file(path: &Path) -> Result<Self> {
        let dat = std::fs::read(path)
            .map_err(|e| DiskStackError::new(format!("{}: {e}", path.display())))?;
        Self::from_bytes(&dat).map_err(|e| DiskStackError::new(format!("{}: {e}", path.display())))
    }

    pub fn from_bytes(dat: &[u8]) -> Result<Self> {
        if dat.len() < 0x2b0 {
            return Err(DiskStackError::new("truncated or corrupt scp file"));
        }
        if &dat[0..3] != b"SCP" {
            return Err(DiskStackError::new("SCP: Bad signature"));
        }
        let disk_type = dat[4];
        let nr_revs = dat[5] as usize;
        let flags = dat[8];
        let mut single_sided = dat[10];
        let index_cued = (flags & 1) == 1 || nr_revs == 1;

        let mut trk_offs: Vec<u32> = (0..168)
            .map(|i| {
                let o = 16 + i * 4;
                u32::from_le_bytes([dat[o], dat[o + 1], dat[o + 2], dat[o + 3]])
            })
            .collect();

        for i in 0..168 {
            if i >= trk_offs.len() {
                break;
            }
            let off = trk_offs[i];
            if off == 0 || off >= 0x2b0 {
                continue;
            }
            let cut = (off / 4)
                .checked_sub(4)
                .ok_or_else(|| DiskStackError::new("SCP: Bad Track Table"))?
                as usize;
            trk_offs.truncate(cut);
        }

        let mut splices: Option<Vec<u32>> = None;
        if dat.len() >= 0x2b8 {
            let ext_sig = &dat[0x2b0..0x2b4];
            let ext_len =
                u32::from_le_bytes([dat[0x2b4], dat[0x2b5], dat[0x2b6], dat[0x2b7]]) as usize;
            let min_tdh = trk_offs
                .iter()
                .copied()
                .filter(|&x| x != 0)
                .min()
                .unwrap_or(0) as usize;
            if ext_sig == b"EXTS"
                && 0x2b8usize.saturating_add(ext_len) <= min_tdh
                && 0x2b8 + ext_len <= dat.len()
            {
                let mut pos = 0x2b8;
                let end = 0x2b8 + ext_len;
                while end - pos >= 8 {
                    let chk_sig = &dat[pos..pos + 4];
                    let chk_len = u32::from_le_bytes([
                        dat[pos + 4],
                        dat[pos + 5],
                        dat[pos + 6],
                        dat[pos + 7],
                    ]) as usize;
                    pos += 8;
                    if pos.saturating_add(chk_len) > end {
                        break;
                    }
                    if chk_sig == b"WRSP" && chk_len >= 169 * 4 {
                        let mut sp = Vec::with_capacity(168);
                        for j in 0..168 {
                            let o = pos + 4 + j * 4;
                            sp.push(u32::from_le_bytes([
                                dat[o],
                                dat[o + 1],
                                dat[o + 2],
                                dat[o + 3],
                            ]));
                        }
                        splices = Some(sp);
                    }
                    pos += chk_len;
                }
            }
        }

        let mut to_track = HashMap::new();
        for (trknr, &trk_off_u32) in trk_offs.iter().enumerate() {
            let trk_off = trk_off_u32 as usize;
            if trk_off == 0 {
                continue;
            }
            let hdr_end = trk_off.saturating_add(4 + 12 * nr_revs);
            if hdr_end > dat.len() {
                return Err(DiskStackError::new("truncated or corrupt scp file"));
            }
            let thdr_full = &dat[trk_off..hdr_end];
            if &thdr_full[0..3] != b"TRK" {
                return Err(DiskStackError::new("SCP: Missing track signature"));
            }
            if thdr_full[3] as usize != trknr {
                return Err(DiskStackError::new("SCP: Wrong track number in header"));
            }
            let mut thdr = &thdr_full[4..];

            let mut e_nr = 0usize;
            let mut e_off = 0usize;
            while thdr.len() >= 12 {
                let tail = &thdr[thdr.len() - 12..];
                let e_ticks = u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]);
                let nr = u32::from_le_bytes([tail[4], tail[5], tail[6], tail[7]]) as usize;
                let off = u32::from_le_bytes([tail[8], tail[9], tail[10], tail[11]]) as usize;
                if nr != 0 && e_ticks != 0 {
                    e_nr = nr;
                    e_off = off;
                    break;
                }
                thdr = &thdr[..thdr.len() - 12];
            }
            if thdr.is_empty() {
                continue;
            }
            if !index_cued && thdr.len() > 12 {
                thdr = &thdr[12..];
            }
            let s_off = u32::from_le_bytes([thdr[8], thdr[9], thdr[10], thdr[11]]) as usize;
            let end_off = e_off.saturating_add(e_nr.saturating_mul(2));
            if s_off == end_off {
                continue;
            }
            let slice_start = trk_off.saturating_add(s_off);
            let slice_end = trk_off.saturating_add(end_off);
            if slice_start > slice_end || slice_end > dat.len() {
                return Err(DiskStackError::new("truncated or corrupt scp file"));
            }
            let splice = splices.as_ref().and_then(|sp| sp.get(trknr).copied());
            to_track.insert(
                trknr,
                ScpTrack {
                    tdh: thdr.to_vec(),
                    dat: dat[slice_start..slice_end].to_vec(),
                    splice,
                },
            );
        }

        let mut side_counts = [0usize; 2];
        for &tnr in to_track.keys() {
            side_counts[tnr & 1] += 1;
        }
        if single_sided == 0
            && disk_type == 0
            && side_counts[1] > 0
            && side_counts[0] == side_counts[1] + 1
            && side_counts[0] < 42
        {
            single_sided = 1;
        }
        if single_sided != 0 && side_counts[0] > 0 && side_counts[1] > 0 {
            let mut remapped = HashMap::with_capacity(to_track.len());
            for (tnr, trk) in to_track {
                remapped.insert(tnr * 2 + (single_sided as usize) - 1, trk);
            }
            to_track = remapped;
        }

        Ok(Self { to_track })
    }
}

impl FluxReader for ScpImage {
    fn get_track(&self, cyl: usize, head: usize) -> Result<Option<Flux>> {
        let tracknr = cyl * 2 + head;
        let Some(track) = self.to_track.get(&tracknr) else {
            return Ok(None);
        };
        let mut index_list = Vec::with_capacity(track.tdh.len() / 12);
        for chunk in track.tdh.chunks_exact(12) {
            let ticks = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            index_list.push(f64::from(ticks));
        }

        let mut flux_list = Vec::with_capacity(track.dat.len() / 2);
        let mut val = 0u64;
        for pair in track.dat.chunks_exact(2) {
            let x = u64::from(u16::from_be_bytes([pair[0], pair[1]]));
            if x == 0 {
                val += 65536;
                continue;
            }
            flux_list.push((val + x) as f64);
            val = 0;
        }

        let mut flux = Flux::new(index_list, flux_list, SCP_SAMPLE_FREQ, true);
        flux.splice = track.splice.map(f64::from);
        Ok(Some(flux))
    }
}

/// Minimal SCP writer used by tests to generate genuine SCP flux fixtures.
#[derive(Default)]
pub struct ScpWriter {
    nr_revs: Option<usize>,
    to_track: HashMap<usize, ScpTrack>,
}

impl ScpWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn emit_track(&mut self, cyl: usize, side: usize, flux: &Flux) -> Result<()> {
        let flux = cue_flux(flux, None)?;
        let nr_revs = flux.index_list.len();
        self.nr_revs = Some(match self.nr_revs {
            None => nr_revs,
            Some(prev) => prev.min(nr_revs),
        });
        let factor = SCP_SAMPLE_FREQ / flux.sample_freq;
        let splice = flux.splice.map(|s| (s * factor).round() as u32);
        let mut tdh = Vec::new();
        let mut dat = Vec::new();
        let mut len_at_index = 0usize;
        let mut rev = 0usize;
        let mut to_index = flux.index_list[0];
        let mut rem = 0.0f64;

        for &x in &flux.list {
            while to_index < x {
                let ticks = (flux.index_list[rev] * factor).round() as u32;
                let nr = ((dat.len() - len_at_index) / 2) as u32;
                let off = (4 + nr_revs * 12 + len_at_index) as u32;
                tdh.extend_from_slice(&ticks.to_le_bytes());
                tdh.extend_from_slice(&nr.to_le_bytes());
                tdh.extend_from_slice(&off.to_le_bytes());
                len_at_index = dat.len();
                rev += 1;
                if rev >= nr_revs {
                    self.to_track
                        .insert(cyl * 2 + side, ScpTrack { tdh, dat, splice });
                    return Ok(());
                }
                to_index += flux.index_list[rev];
            }
            to_index -= x;
            let y = x * factor + rem;
            let mut val = y.round() as i64;
            if val <= 0 {
                continue;
            }
            if (val & 65535) == 0 {
                val += 1;
            }
            rem = y - (val as f64);
            while val >= 65536 {
                dat.push(0);
                dat.push(0);
                val -= 65536;
            }
            dat.push((val >> 8) as u8);
            dat.push((val & 0xff) as u8);
        }

        while rev < nr_revs {
            let ticks = (flux.index_list[rev] * factor).round() as u32;
            let nr = ((dat.len() - len_at_index) / 2) as u32;
            let off = (4 + nr_revs * 12 + len_at_index) as u32;
            tdh.extend_from_slice(&ticks.to_le_bytes());
            tdh.extend_from_slice(&nr.to_le_bytes());
            tdh.extend_from_slice(&off.to_le_bytes());
            len_at_index = dat.len();
            rev += 1;
        }
        self.to_track
            .insert(cyl * 2 + side, ScpTrack { tdh, dat, splice });
        Ok(())
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut s = [0usize; 2];
        for &tnr in self.to_track.keys() {
            s[tnr & 1] += 1;
        }
        let single_sided = if s[0] > 0 && s[1] > 0 {
            0u8
        } else if s[0] > 0 {
            1u8
        } else {
            2u8
        };
        let ntracks = self.to_track.keys().copied().max().unwrap_or(0) + 1;

        let mut trk_offs = Vec::with_capacity(0x2a0);
        let mut trk_dat = Vec::new();
        let trk_start = 0x10 + 0x2a0;
        for tnr in 0..ntracks {
            if let Some(track) = self.to_track.get(&tnr) {
                let off = (trk_start + trk_dat.len()) as u32;
                trk_offs.extend_from_slice(&off.to_le_bytes());
                trk_dat.extend_from_slice(b"TRK");
                trk_dat.push(tnr as u8);
                trk_dat.extend_from_slice(&track.tdh);
                trk_dat.extend_from_slice(&track.dat);
            } else {
                trk_offs.extend_from_slice(&0u32.to_le_bytes());
            }
        }
        trk_offs.resize(0x2a0, 0);

        let mut data = Vec::with_capacity(trk_offs.len() + trk_dat.len());
        data.extend_from_slice(&trk_offs);
        data.extend_from_slice(&trk_dat);
        let checksum: u32 = data
            .iter()
            .fold(0u32, |acc, &b| acc.wrapping_add(u32::from(b)));

        let flags = (1u8 << 0) | (1u8 << 1); // INDEXED | TPI_96
        let nr_revs = self.nr_revs.unwrap_or(0) as u8;
        let mut out = Vec::with_capacity(16 + data.len());
        out.extend_from_slice(b"SCP");
        out.push(0);
        out.push(0x80);
        out.push(nr_revs);
        out.push(0);
        out.push((ntracks - 1) as u8);
        out.push(flags);
        out.push(0);
        out.push(single_sided);
        out.push(0);
        out.extend_from_slice(&checksum.to_le_bytes());
        out.extend_from_slice(&data);
        out
    }
}
