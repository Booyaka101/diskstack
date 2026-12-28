use std::path::{Path, PathBuf};

use crate::containers::FluxReader;
use crate::error::{DiskStackError, Result};
use crate::flux::{cue_flux, Flux};

pub const DEF_MCK: f64 = 18_432_000.0 * 73.0 / 14.0 / 2.0;
pub const DEF_SCK: f64 = DEF_MCK / 2.0;

const OP_NOP2: u8 = 9;
const OP_NOP3: u8 = 10;
const OP_OVL16: u8 = 11;
const OP_FLUX3: u8 = 12;
const OP_OOB: u8 = 13;

const OOB_STREAM_INFO: u8 = 1;
const OOB_INDEX: u8 = 2;
const OOB_STREAM_END: u8 = 3;
const OOB_KF_INFO: u8 = 4;
const OOB_EOF: u8 = 13;

#[derive(Debug, Clone)]
pub struct KryoFluxImage {
    pub basename: String,
}

impl KryoFluxImage {
    pub fn parse_basename(path: &Path) -> Result<String> {
        let s = path.to_string_lossy();
        let bytes = s.as_bytes();
        if bytes.len() >= 8 {
            let tail = &bytes[bytes.len() - 8..];
            let valid = tail[0].is_ascii_digit()
                && tail[1].is_ascii_digit()
                && tail[2] == b'.'
                && (tail[3] == b'0' || tail[3] == b'1')
                && tail[4] == b'.'
                && tail[5].eq_ignore_ascii_case(&b'r')
                && tail[6].eq_ignore_ascii_case(&b'a')
                && tail[7].eq_ignore_ascii_case(&b'w');
            if valid {
                return Ok(s[..bytes.len() - 8].to_string());
            }
        }
        Err(DiskStackError::new(format!(
            "{}: a KryoFlux input is named for one track of a set, \
             like track00.0.raw. Name any one of them and diskstack \
             reads the rest of the set from the same directory.",
            path.display()
        )))
    }

    pub fn from_file(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Err(DiskStackError::new(format!(
                "{}: no such file",
                path.display()
            )));
        }
        let basename = Self::parse_basename(path)?;
        Ok(Self { basename })
    }

    pub fn track_path(&self, cyl: usize, head: usize) -> PathBuf {
        PathBuf::from(format!("{}{:02}.{}.raw", self.basename, cyl, head))
    }

    pub fn parse_track_bytes(dat: &[u8]) -> Result<Flux> {
        let mut index_positions = Vec::new();
        let mut sck = DEF_SCK;
        let mut idx = 0usize;

        while idx < dat.len() {
            let op = dat[idx];
            if op == OP_OOB {
                if idx + 4 > dat.len() {
                    return Err(DiskStackError::new("truncated or corrupt kryoflux file"));
                }
                let oob_op = dat[idx + 1];
                let oob_sz = u16::from_le_bytes([dat[idx + 2], dat[idx + 3]]) as usize;
                idx += 4;
                if oob_op == OOB_EOF {
                    break;
                }
                if idx.checked_add(oob_sz).is_none_or(|end| end > dat.len()) {
                    return Err(DiskStackError::new("truncated or corrupt kryoflux file"));
                }
                if oob_op == OOB_INDEX && oob_sz >= 4 {
                    let pos =
                        u32::from_le_bytes([dat[idx], dat[idx + 1], dat[idx + 2], dat[idx + 3]])
                            as usize;
                    index_positions.push(pos);
                } else if oob_op == OOB_KF_INFO && oob_sz >= 1 {
                    let info = String::from_utf8_lossy(&dat[idx..idx + oob_sz - 1]);
                    if let Some(val) = extract_kv(&info, "sck=") {
                        if let Ok(parsed) = val.parse::<f64>() {
                            if parsed.is_finite() && parsed > 0.0 {
                                sck = parsed;
                            }
                        }
                    }
                }
                idx += oob_sz;
            } else if op == OP_NOP3 || op == OP_FLUX3 {
                idx += 3;
            } else if op <= 7 || op == OP_NOP2 {
                idx += 2;
            } else {
                idx += 1;
            }
        }

        let mut flux: Vec<f64> = Vec::new();
        let mut flux_list: Vec<f64> = Vec::new();
        let mut index_list: Vec<f64> = Vec::new();
        let mut val = 0u64;
        let mut index_idx = 0usize;
        let mut stream_idx = 0usize;
        idx = 0;

        while idx < dat.len() {
            if index_idx < index_positions.len() && stream_idx >= index_positions[index_idx] {
                index_list.push(flux.iter().sum());
                flux_list.append(&mut flux);
                index_idx += 1;
            }
            let op = dat[idx];
            if op <= 7 {
                if idx + 1 >= dat.len() {
                    return Err(DiskStackError::new("truncated or corrupt kryoflux file"));
                }
                val += (u64::from(op) << 8) + u64::from(dat[idx + 1]);
                flux.push(val as f64);
                val = 0;
                stream_idx += 2;
                idx += 2;
            } else if op <= 10 {
                let nr = (op - 7) as usize;
                stream_idx += nr;
                idx += nr;
            } else if op == OP_OVL16 {
                val += 0x10000;
                stream_idx += 1;
                idx += 1;
            } else if op == OP_FLUX3 {
                if idx + 2 >= dat.len() {
                    return Err(DiskStackError::new("truncated or corrupt kryoflux file"));
                }
                val += (u64::from(dat[idx + 1]) << 8) + u64::from(dat[idx + 2]);
                flux.push(val as f64);
                val = 0;
                stream_idx += 3;
                idx += 3;
            } else if op == OP_OOB {
                if idx + 4 > dat.len() {
                    return Err(DiskStackError::new("truncated or corrupt kryoflux file"));
                }
                let oob_op = dat[idx + 1];
                let oob_sz = u16::from_le_bytes([dat[idx + 2], dat[idx + 3]]) as usize;
                idx += 4;
                if oob_op == OOB_EOF {
                    break;
                }
                if idx.checked_add(oob_sz).is_none_or(|end| end > dat.len()) {
                    return Err(DiskStackError::new("truncated or corrupt kryoflux file"));
                }
                if (oob_op == OOB_STREAM_INFO || oob_op == OOB_STREAM_END) && oob_sz >= 4 {
                    let pos =
                        u32::from_le_bytes([dat[idx], dat[idx + 1], dat[idx + 2], dat[idx + 3]])
                            as usize;
                    if pos != stream_idx {
                        return Err(DiskStackError::new(
                            "Out-of-sync during KryoFlux stream read",
                        ));
                    }
                }
                idx += oob_sz;
            } else {
                val += u64::from(op);
                flux.push(val as f64);
                val = 0;
                stream_idx += 1;
                idx += 1;
            }
        }
        flux_list.append(&mut flux);

        if index_list.len() > 1 {
            let short_index = index_list.remove(0);
            let mut acc = 0.0f64;
            let mut cut = flux_list.len();
            for (i, &f) in flux_list.iter().enumerate() {
                if acc >= short_index {
                    cut = i;
                    break;
                }
                acc += f;
            }
            flux_list = flux_list[cut..].to_vec();
        }

        Ok(Flux::new(index_list, flux_list, sck, true))
    }
}

fn extract_kv<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let start = text.find(key)? + key.len();
    let rest = &text[start..];
    let end = rest.find(',').unwrap_or(rest.len());
    Some(rest[..end].trim())
}

impl FluxReader for KryoFluxImage {
    fn get_track(&self, cyl: usize, head: usize) -> Result<Option<Flux>> {
        let p = self.track_path(cyl, head);
        let dat = match std::fs::read(&p) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(DiskStackError::new(format!("{}: {e}", p.display()))),
        };
        Self::parse_track_bytes(&dat)
            .map(Some)
            .map_err(|e| DiskStackError::new(format!("{}: {e}", p.display())))
    }
}

/// Write a single KryoFlux `.raw` stream file (used by tests).
pub fn write_kryoflux_track(path: &Path, flux: &Flux) -> Result<()> {
    let flux = cue_flux(flux, None)?;
    let sck = DEF_SCK;
    let factor = sck / flux.sample_freq;
    let mut dat = Vec::new();
    let info = format!("name=diskstack, sck={:.7}, ick={:.7}", sck, sck / 8.0);
    dat.push(OP_OOB);
    dat.push(OOB_KF_INFO);
    dat.extend_from_slice(&((info.len() + 1) as u16).to_le_bytes());
    dat.extend_from_slice(info.as_bytes());
    dat.push(0);

    if flux.index_cued {
        dat.push(OP_OOB);
        dat.push(OOB_INDEX);
        dat.extend_from_slice(&12u16.to_le_bytes());
        dat.extend_from_slice(&0u32.to_le_bytes());
        dat.extend_from_slice(&0u32.to_le_bytes());
        dat.extend_from_slice(&0u32.to_le_bytes());
    }

    let mut index = Vec::with_capacity(flux.index_list.len());
    let mut acc = 0.0f64;
    for &x in &flux.index_list {
        acc += x * factor;
        index.push(acc);
    }

    struct KfEncoder<'a> {
        dat: Vec<u8>,
        index: &'a [f64],
        index_idx: usize,
        stream_idx: u32,
        total: f64,
    }
    impl KfEncoder<'_> {
        fn check_index(&mut self, prev_flux: f64) {
            if self.index_idx < self.index.len() && self.total >= self.index[self.index_idx] {
                self.dat.push(OP_OOB);
                self.dat.push(OOB_INDEX);
                self.dat.extend_from_slice(&12u16.to_le_bytes());
                self.dat.extend_from_slice(&self.stream_idx.to_le_bytes());
                let sample = (self.index[self.index_idx] - self.total + prev_flux)
                    .round()
                    .max(0.0) as u32;
                let idx_cnt = (self.index[self.index_idx] / 8.0).round().max(0.0) as u32;
                self.dat.extend_from_slice(&sample.to_le_bytes());
                self.dat.extend_from_slice(&idx_cnt.to_le_bytes());
                self.index_idx += 1;
            }
        }
        fn emit(&mut self, mut f: u64) {
            while f >= 0x10000 {
                self.stream_idx += 1;
                self.dat.push(OP_OVL16);
                f -= 0x10000;
                self.total += 65536.0;
                self.check_index(65536.0);
            }
            if f >= 0x800 {
                self.stream_idx += 3;
                self.dat.push(OP_FLUX3);
                self.dat.extend_from_slice(&(f as u16).to_be_bytes());
            } else if f > u64::from(OP_OOB) && f < 0x100 {
                self.stream_idx += 1;
                self.dat.push(f as u8);
            } else {
                self.stream_idx += 2;
                self.dat.extend_from_slice(&(f as u16).to_be_bytes());
            }
            self.total += f as f64;
            self.check_index(f as f64);
        }
    }

    let mut enc = KfEncoder {
        dat,
        index: &index,
        index_idx: 0,
        stream_idx: 0,
        total: 0.0,
    };
    let mut rem = 0.0f64;
    for &x in &flux.list {
        let y = x * factor + rem;
        let f = y.round().max(0.0) as u64;
        rem = y - (f as f64);
        enc.emit(f);
    }
    if enc.index_idx < enc.index.len() {
        let gap = (enc.index[enc.index_idx] - enc.total).ceil().max(0.0) as u64 + 1;
        enc.emit(gap);
    }
    enc.emit((sck * 12e-6).round() as u64);

    let mut dat = enc.dat;
    let stream_idx = enc.stream_idx;

    dat.push(OP_OOB);
    dat.push(OOB_STREAM_END);
    dat.extend_from_slice(&8u16.to_le_bytes());
    dat.extend_from_slice(&stream_idx.to_le_bytes());
    dat.extend_from_slice(&0u32.to_le_bytes());

    dat.push(OP_OOB);
    dat.push(OOB_EOF);
    dat.extend_from_slice(&0x0d0du16.to_le_bytes());

    std::fs::write(path, &dat).map_err(|e| DiskStackError::new(format!("{}: {e}", path.display())))
}
