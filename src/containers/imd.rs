use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use chrono::Local;

use crate::codecs::ibm::{IbmMode, MARK_DAM, MARK_DDAM};
use crate::error::{DiskStackError, Result};
use crate::filler::make_filler;
use crate::formats::{DiskFormat, TrackDef};

const IMD_FM_500: u8 = 0;
const IMD_FM_300: u8 = 1;
const IMD_FM_250: u8 = 2;
const IMD_MFM_500: u8 = 3;
const IMD_MFM_300: u8 = 4;
const IMD_MFM_250: u8 = 5;

#[derive(Debug, Clone)]
pub struct ImdSector {
    pub c: u8,
    pub h: u8,
    pub r: u8,
    pub n: u8,
    pub mark: u8,
    pub data: Vec<u8>,
    pub dam_crc_ok: bool,
}

#[derive(Debug, Clone)]
pub struct ImdTrack {
    pub cyl: usize,
    pub head: usize,
    pub mode: IbmMode,
    pub sectors: Vec<ImdSector>,
}

#[derive(Debug, Clone)]
pub struct ImdImage {
    pub tracks: BTreeMap<(usize, usize), ImdTrack>,
}

impl ImdImage {
    pub fn from_file(path: &Path) -> Result<Self> {
        let dat = std::fs::read(path)
            .map_err(|e| DiskStackError::new(format!("{}: {e}", path.display())))?;
        Self::from_bytes(&dat).map_err(|e| DiskStackError::new(format!("{}: {e}", path.display())))
    }

    pub fn from_bytes(dat: &[u8]) -> Result<Self> {
        if dat.len() < 4 || &dat[0..4] != b"IMD " {
            return Err(DiskStackError::new("Unrecognised IMD file: bad signature"));
        }
        let Some(term) = dat.iter().position(|&b| b == 0x1a) else {
            return Err(DiskStackError::new("IMD: No comment terminator found"));
        };
        let mut i = term + 1;
        let mut tracks = BTreeMap::new();

        while i + 5 <= dat.len() {
            let mode_byte = dat[i];
            let cyl = dat[i + 1] as usize;
            let raw_head = dat[i + 2];
            let nsec = dat[i + 3] as usize;
            let sec_n = dat[i + 4];
            i += 5;

            if sec_n > 6 {
                return Err(DiskStackError::new(format!(
                    "IMD: Bad sector size {:x}",
                    sec_n
                )));
            }
            let secsz = 128usize << sec_n;
            let has_cyl_map = (raw_head & 0x80) != 0;
            let has_head_map = (raw_head & 0x40) != 0;
            let head = (raw_head & 0x3f) as usize;
            if head > 1 {
                return Err(DiskStackError::new(format!(
                    "IMD: Bad head value {:x}",
                    head
                )));
            }
            let mode = match mode_byte {
                IMD_FM_500 | IMD_FM_300 | IMD_FM_250 => IbmMode::Fm,
                IMD_MFM_500 | IMD_MFM_300 | IMD_MFM_250 => IbmMode::Mfm,
                _ => {
                    return Err(DiskStackError::new(format!(
                        "IMD: Unrecognised track mode {:x}",
                        mode_byte
                    )))
                }
            };

            if i + nsec > dat.len() {
                return Err(DiskStackError::new("truncated or corrupt imd file"));
            }
            let rmap = &dat[i..i + nsec];
            i += nsec;
            let cmap = if has_cyl_map {
                if i + nsec > dat.len() {
                    return Err(DiskStackError::new("truncated or corrupt imd file"));
                }
                let s = &dat[i..i + nsec];
                i += nsec;
                Some(s)
            } else {
                None
            };
            let hmap = if has_head_map {
                if i + nsec > dat.len() {
                    return Err(DiskStackError::new("truncated or corrupt imd file"));
                }
                let s = &dat[i..i + nsec];
                i += nsec;
                Some(s)
            } else {
                None
            };

            let mut sectors = Vec::with_capacity(nsec);
            for nr in 0..nsec {
                if i >= dat.len() {
                    return Err(DiskStackError::new("truncated or corrupt imd file"));
                }
                let rec = dat[i];
                i += 1;
                if rec > 8 {
                    return Err(DiskStackError::new(format!(
                        "IMD: Unexpected sector code {:x}",
                        rec
                    )));
                }
                let c = cmap.map_or(cyl as u8, |m| m[nr]);
                let h = hmap.map_or(head as u8, |m| m[nr]);
                let r = rmap[nr];
                if rec == 0 {
                    sectors.push(ImdSector {
                        c,
                        h,
                        r,
                        n: sec_n,
                        mark: MARK_DAM,
                        data: make_filler(secsz),
                        dam_crc_ok: false,
                    });
                    continue;
                }
                let flags = rec - 1;
                let data = if (flags & 1) != 0 {
                    if i >= dat.len() {
                        return Err(DiskStackError::new("truncated or corrupt imd file"));
                    }
                    let fill = dat[i];
                    i += 1;
                    vec![fill; secsz]
                } else {
                    if i + secsz > dat.len() {
                        return Err(DiskStackError::new("truncated or corrupt imd file"));
                    }
                    let slice = dat[i..i + secsz].to_vec();
                    i += secsz;
                    slice
                };
                let mark = if (flags & 2) != 0 {
                    MARK_DDAM
                } else {
                    MARK_DAM
                };
                let dam_crc_ok = (flags & 4) == 0;
                sectors.push(ImdSector {
                    c,
                    h,
                    r,
                    n: sec_n,
                    mark,
                    data,
                    dam_crc_ok,
                });
            }

            tracks.insert(
                (cyl, head),
                ImdTrack {
                    cyl,
                    head,
                    mode,
                    sectors,
                },
            );
        }

        Ok(Self { tracks })
    }
}

pub fn write_imd(
    path: &Path,
    fmt: &DiskFormat,
    data: &HashMap<(usize, usize), HashMap<usize, Vec<u8>>>,
    bad: &HashMap<(usize, usize), Vec<usize>>,
) -> Result<()> {
    let mut tdat = Vec::new();
    let now = Local::now().format("%d/%m/%Y %H:%M:%S");
    let header = format!("IMD 1.17: {now}\r\ndiskstack {}\r\n\x1a", crate::VERSION);
    tdat.extend_from_slice(header.as_bytes());

    for (cyl, head) in fmt.track_list() {
        let Some(tdef) = fmt.track_def(cyl, head) else {
            continue;
        };
        let TrackDef::Ibm(spec) = tdef else {
            return Err(DiskStackError::new(format!(
                "{}: IMD: Cannot create T{cyl}.{head}: Not IBM.FM nor IBM.MFM",
                path.display()
            )));
        };
        let track = crate::codecs::ibm::IbmTrack::from_spec(&spec, cyl, head);
        let mode = match track.mode {
            IbmMode::Fm => {
                if track.clock < 3.0e-6 {
                    IMD_FM_500
                } else {
                    IMD_FM_250
                }
            }
            IbmMode::Mfm => {
                if track.clock < 1.5e-6 {
                    IMD_MFM_500
                } else {
                    IMD_MFM_250
                }
            }
        };

        let t_data = data.get(&(cyl, head));
        let bad_set: HashSet<usize> = bad
            .get(&(cyl, head))
            .map(|v| v.iter().copied().collect())
            .unwrap_or_default();

        let nsec = track.sectors.len();
        let sec_n = track.sectors.first().map_or(0, |s| s.idam.n);
        let secsz = 128usize << sec_n;
        let mut head_byte = head as u8;
        let mut rmap = Vec::with_capacity(nsec);
        let mut cmap = Vec::with_capacity(nsec);
        let mut hmap = Vec::with_capacity(nsec);
        for s in &track.sectors {
            rmap.push(s.idam.r);
            cmap.push(s.idam.c);
            hmap.push(s.idam.h);
            if s.idam.c as usize != cyl {
                head_byte |= 0x80;
            }
            if s.idam.h as usize != head {
                head_byte |= 0x40;
            }
        }
        tdat.extend_from_slice(&[mode, cyl as u8, head_byte, nsec as u8, sec_n]);
        tdat.extend_from_slice(&rmap);
        if (head_byte & 0x80) != 0 {
            tdat.extend_from_slice(&cmap);
        }
        if (head_byte & 0x40) != 0 {
            tdat.extend_from_slice(&hmap);
        }
        for s in &track.sectors {
            let sec_id = s.idam.r as usize;
            let payload: &[u8] = t_data
                .and_then(|m| m.get(&sec_id))
                .map(Vec::as_slice)
                .unwrap_or(&s.dam.data);
            let mut rec = 0u8;
            if payload.len() == secsz
                && !payload.is_empty()
                && payload.iter().all(|&b| b == payload[0])
            {
                rec |= 1;
            }
            if s.dam.mark == MARK_DDAM {
                rec |= 2;
            }
            if bad_set.contains(&sec_id) {
                rec |= 4;
            }
            tdat.push(rec + 1);
            if (rec & 1) != 0 {
                tdat.push(payload[0]);
            } else {
                tdat.extend_from_slice(payload);
            }
        }
    }

    std::fs::write(path, &tdat).map_err(|e| DiskStackError::new(format!("{}: {e}", path.display())))
}
