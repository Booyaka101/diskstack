use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::candidates::SourceInfo;
use crate::codecs::amiga::{self, AMIGA_DD_CLOCK, AMIGA_HD_CLOCK};
use crate::codecs::gcr::{
    self, APPLE2_GCR, APPLE2_LOWPASS_THRESH, APPLE2_TIME_PER_REV, C64_GCR, C64_LOWPASS_THRESH,
    C64_TIME_PER_REV, SECTOR_SIZE as GCR_SECTOR_SIZE,
};
use crate::codecs::ibm::{scan_ibm_track, IbmMode, IbmTrackSpec};
use crate::containers::a2r::A2rImage;
use crate::containers::hfe::HfeImage;
use crate::containers::imd::{write_imd, ImdImage};
use crate::containers::kryoflux::KryoFluxImage;
use crate::containers::scp::ScpImage;
use crate::containers::FluxReader;
use crate::error::{DiskStackError, Result};
use crate::filler::make_filler;
use crate::flux::{cue_flux, Pll, PllTrack};

pub const SCAN_CYLS: usize = 5;
pub const PROBE_CYLS: usize = 84;

pub const D64_35_SIZE: usize = 174_848;
pub const D64_35_ERR_SIZE: usize = 174_848 + 683;
pub const D64_40_SIZE: usize = 196_608;
pub const D64_40_ERR_SIZE: usize = 196_608 + 768;
pub const D71_SIZE: usize = 349_696;
pub const D71_ERR_SIZE: usize = 349_696 + 1366;
pub const APPLE2_140_SIZE: usize = 143_360;

pub const READER_EXTS: &[&str] = &[
    ".a2r", ".adf", ".d64", ".d71", ".do", ".dsk", ".hfe", ".ima", ".imd", ".img", ".po", ".raw",
    ".scp", ".st",
];
pub const WRITER_EXTS: &[&str] = &[
    ".adf", ".d64", ".d71", ".do", ".dsk", ".ima", ".imd", ".img", ".po", ".st",
];

const APPLE2_NOFS_ORDER: &[usize] = &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
const APPLE2_DOS_ORDER: &[usize] = &[0, 13, 11, 9, 7, 5, 3, 1, 14, 12, 10, 8, 6, 4, 2, 15];
const APPLE2_PRODOS_ORDER: &[usize] = &[0, 2, 4, 6, 8, 10, 12, 14, 1, 3, 5, 7, 9, 11, 13, 15];

#[derive(Debug, Clone)]
pub enum TrackDef {
    Ibm(IbmTrackSpec),
    Amiga {
        secs: usize,
        clock: f64,
    },
    C64Gcr {
        secs: usize,
        clock: f64,
    },
    Apple2Gcr {
        clock: f64,
        sec_order: &'static [usize],
    },
}

#[derive(Debug, Clone)]
pub struct DiskFormat {
    pub name: &'static str,
    pub cyls: usize,
    pub heads: usize,
    pub kind: FormatFamily,
}

#[derive(Debug, Clone)]
pub enum FormatFamily {
    Ibm(IbmTrackSpec),
    Amiga { secs: usize, clock: f64 },
    C64Gcr,
    Apple2Gcr { sec_order: &'static [usize] },
}

impl DiskFormat {
    pub fn is_gcr(&self) -> bool {
        matches!(
            self.kind,
            FormatFamily::C64Gcr | FormatFamily::Apple2Gcr { .. }
        )
    }

    pub fn is_c64(&self) -> bool {
        matches!(self.kind, FormatFamily::C64Gcr)
    }

    pub fn is_apple2(&self) -> bool {
        matches!(self.kind, FormatFamily::Apple2Gcr { .. })
    }

    pub fn is_amiga(&self) -> bool {
        matches!(self.kind, FormatFamily::Amiga { .. })
    }

    pub fn track_def(&self, cyl: usize, head: usize) -> Option<TrackDef> {
        if cyl >= self.cyls || head >= self.heads {
            return None;
        }
        Some(match self.kind {
            FormatFamily::Ibm(spec) => TrackDef::Ibm(spec),
            FormatFamily::Amiga { secs, clock } => TrackDef::Amiga { secs, clock },
            FormatFamily::C64Gcr => {
                let (secs, clock) = match cyl {
                    0..=16 => (21, 3.25e-6),
                    17..=23 => (19, 3.50e-6),
                    24..=29 => (18, 3.75e-6),
                    _ => (17, 4.00e-6),
                };
                TrackDef::C64Gcr { secs, clock }
            }
            FormatFamily::Apple2Gcr { sec_order } => TrackDef::Apple2Gcr {
                clock: 3.92e-6,
                sec_order,
            },
        })
    }

    /// Physical (cyl, head) order for track walks (cyl-major).
    pub fn track_list(&self) -> Vec<(usize, usize)> {
        (0..self.cyls)
            .flat_map(|c| (0..self.heads).map(move |h| (c, h)))
            .collect()
    }

    /// Track order inside a flat GCR image: head-major for 1571, cyl-major otherwise.
    pub fn gcr_track_order(&self) -> Vec<(usize, usize)> {
        if self.is_c64() && self.heads == 2 {
            (0..self.heads)
                .flat_map(|h| (0..self.cyls).map(move |c| (c, h)))
                .collect()
        } else {
            self.track_list()
        }
    }

    pub fn geometry(&self) -> Geometry {
        match self.kind {
            FormatFamily::Ibm(spec) => Geometry {
                cyls: self.cyls,
                heads: self.heads,
                nsec: spec.secs,
                secsz: spec.bps,
                codec: "",
            },
            FormatFamily::Amiga { secs, .. } => Geometry {
                cyls: self.cyls,
                heads: self.heads,
                nsec: secs,
                secsz: 512,
                codec: "amiga",
            },
            FormatFamily::C64Gcr => Geometry {
                cyls: self.cyls,
                heads: self.heads,
                nsec: 21,
                secsz: GCR_SECTOR_SIZE,
                codec: C64_GCR,
            },
            FormatFamily::Apple2Gcr { sec_order } => Geometry {
                cyls: self.cyls,
                heads: self.heads,
                nsec: sec_order.len(),
                secsz: GCR_SECTOR_SIZE,
                codec: APPLE2_GCR,
            },
        }
    }
}

fn ibm_spec(
    secs: usize,
    gap3: Option<usize>,
    gap2: Option<usize>,
    cskew: usize,
    interleave: usize,
    rate: usize,
    rpm: usize,
) -> FormatFamily {
    FormatFamily::Ibm(IbmTrackSpec {
        mode: IbmMode::Mfm,
        secs,
        bps: 512,
        id0: 1,
        interleave,
        cskew,
        hskew: 0,
        rpm,
        rate,
        gap1: None,
        gap2,
        gap3,
        gap4a: None,
        iam: true,
    })
}

pub const SUPPORTED_FORMAT_NAMES: &[&str] = &[
    "amiga.amigados",
    "amiga.amigados_hd",
    "apple2.appledos.140",
    "apple2.nofs.140",
    "apple2.prodos.140",
    "commodore.1541",
    "commodore.1571",
    "ibm.1200",
    "ibm.1440",
    "ibm.160",
    "ibm.1680",
    "ibm.180",
    "ibm.2880",
    "ibm.320",
    "ibm.360",
    "ibm.720",
    "ibm.800",
    "ibm.dmf",
];

pub fn supported_formats() -> &'static [&'static str] {
    SUPPORTED_FORMAT_NAMES
}

fn lookup_format(name: &str) -> Option<DiskFormat> {
    let f = match name {
        "amiga.amigados" => DiskFormat {
            name: "amiga.amigados",
            cyls: 80,
            heads: 2,
            kind: FormatFamily::Amiga {
                secs: 11,
                clock: AMIGA_DD_CLOCK,
            },
        },
        "amiga.amigados_hd" => DiskFormat {
            name: "amiga.amigados_hd",
            cyls: 80,
            heads: 2,
            kind: FormatFamily::Amiga {
                secs: 22,
                clock: AMIGA_HD_CLOCK,
            },
        },
        "apple2.nofs.140" => DiskFormat {
            name: "apple2.nofs.140",
            cyls: 35,
            heads: 1,
            kind: FormatFamily::Apple2Gcr {
                sec_order: APPLE2_NOFS_ORDER,
            },
        },
        "apple2.appledos.140" => DiskFormat {
            name: "apple2.appledos.140",
            cyls: 35,
            heads: 1,
            kind: FormatFamily::Apple2Gcr {
                sec_order: APPLE2_DOS_ORDER,
            },
        },
        "apple2.prodos.140" => DiskFormat {
            name: "apple2.prodos.140",
            cyls: 35,
            heads: 1,
            kind: FormatFamily::Apple2Gcr {
                sec_order: APPLE2_PRODOS_ORDER,
            },
        },
        "commodore.1541" => DiskFormat {
            name: "commodore.1541",
            cyls: 40,
            heads: 1,
            kind: FormatFamily::C64Gcr,
        },
        "commodore.1571" => DiskFormat {
            name: "commodore.1571",
            cyls: 35,
            heads: 2,
            kind: FormatFamily::C64Gcr,
        },
        "ibm.160" => DiskFormat {
            name: "ibm.160",
            cyls: 40,
            heads: 1,
            kind: ibm_spec(8, Some(84), None, 0, 1, 250, 300),
        },
        "ibm.180" => DiskFormat {
            name: "ibm.180",
            cyls: 40,
            heads: 1,
            kind: ibm_spec(9, Some(84), None, 0, 1, 250, 300),
        },
        "ibm.320" => DiskFormat {
            name: "ibm.320",
            cyls: 40,
            heads: 2,
            kind: ibm_spec(8, Some(84), None, 0, 1, 250, 300),
        },
        "ibm.360" => DiskFormat {
            name: "ibm.360",
            cyls: 40,
            heads: 2,
            kind: ibm_spec(9, Some(84), None, 0, 1, 250, 300),
        },
        "ibm.720" => DiskFormat {
            name: "ibm.720",
            cyls: 80,
            heads: 2,
            kind: ibm_spec(9, Some(84), None, 0, 1, 250, 300),
        },
        "ibm.800" => DiskFormat {
            name: "ibm.800",
            cyls: 80,
            heads: 2,
            kind: ibm_spec(10, Some(30), None, 0, 1, 250, 300),
        },
        "ibm.1200" => DiskFormat {
            name: "ibm.1200",
            cyls: 80,
            heads: 2,
            kind: ibm_spec(15, Some(84), None, 0, 1, 500, 360),
        },
        "ibm.1440" => DiskFormat {
            name: "ibm.1440",
            cyls: 80,
            heads: 2,
            kind: ibm_spec(18, Some(108), None, 0, 1, 500, 300),
        },
        "ibm.1680" => DiskFormat {
            name: "ibm.1680",
            cyls: 80,
            heads: 2,
            kind: ibm_spec(21, Some(12), None, 3, 2, 500, 300),
        },
        "ibm.dmf" => DiskFormat {
            name: "ibm.dmf",
            cyls: 80,
            heads: 2,
            kind: ibm_spec(21, Some(12), None, 3, 2, 500, 300),
        },
        "ibm.2880" => DiskFormat {
            name: "ibm.2880",
            cyls: 80,
            heads: 2,
            kind: ibm_spec(36, None, Some(41), 0, 1, 1000, 300),
        },
        _ => return None,
    };
    Some(f)
}

pub fn get_format(name: &str) -> Result<DiskFormat> {
    if let Some(fmt) = lookup_format(name) {
        return Ok(fmt);
    }
    let supported = SUPPORTED_FORMAT_NAMES.join(", ");
    if name == "ibm.scan" || (!name.starts_with("ibm.") && !name.starts_with("amiga.")) {
        return Err(DiskStackError::new(format!(
            "Unsupported format '{name}'. diskstack handles IBM FM/MFM, \
             AmigaDOS MFM, Commodore 1541/1571 GCR, and Apple II 16-sector \
             GCR.\nSupported: {supported}"
        )));
    }
    Err(DiskStackError::new(format!(
        "Unknown format '{name}'.\nSupported: {supported}"
    )))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Geometry {
    pub cyls: usize,
    pub heads: usize,
    pub nsec: usize,
    pub secsz: usize,
    pub codec: &'static str,
}

impl fmt::Display for Geometry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.codec {
            C64_GCR => "Commodore GCR",
            APPLE2_GCR => "Apple II GCR",
            "amiga" => "AmigaDOS",
            _ => "IBM",
        };
        write!(
            f,
            "{kind} {} cyls, {} heads, {} sectors of {} bytes",
            self.cyls, self.heads, self.nsec, self.secsz
        )
    }
}

pub fn match_geometry(geom: &Geometry) -> Option<&'static str> {
    if geom.codec == C64_GCR {
        return match geom.heads {
            2 => Some("commodore.1571"),
            1 => Some("commodore.1541"),
            _ => None,
        };
    }
    if geom.codec == APPLE2_GCR {
        return if geom.heads == 1 && geom.nsec == 16 {
            Some("apple2.appledos.140")
        } else {
            None
        };
    }
    for &name in SUPPORTED_FORMAT_NAMES {
        if let Some(fmt) = lookup_format(name) {
            if fmt.geometry() == *geom {
                return Some(name);
            }
        }
    }
    None
}

pub fn kind_of(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_string_lossy().to_ascii_lowercase();
    match ext.as_str() {
        "a2r" => Some("a2r"),
        "scp" => Some("scp"),
        "img" | "ima" | "st" => Some("img"),
        "adf" => Some("adf"),
        "imd" => Some("imd"),
        "raw" => Some("kryoflux"),
        "hfe" => Some("hfe"),
        "d64" => Some("d64"),
        "d71" => Some("d71"),
        "do" => Some("do"),
        "po" => Some("po"),
        "dsk" => Some("dsk"),
        _ => None,
    }
}

pub fn is_flux_kind(kind: &str) -> bool {
    matches!(kind, "a2r" | "scp" | "kryoflux" | "hfe")
}

pub fn is_flat_kind(kind: &str) -> bool {
    matches!(kind, "img" | "adf" | "d64" | "d71" | "do" | "po" | "dsk")
}

pub fn is_gcr_kind(kind: &str) -> bool {
    matches!(kind, "d64" | "d71" | "do" | "po" | "dsk")
}

pub fn is_flux(path: &Path) -> bool {
    kind_of(path).is_some_and(is_flux_kind)
}

pub fn expected_image_size(
    kind: &str,
    actual_size: u64,
    sector_bytes: usize,
    sector_count: usize,
) -> u64 {
    let sb = sector_bytes as u64;
    let sc = sector_count as u64;
    if (kind == "d64" || kind == "d71") && actual_size == sb + sc {
        return actual_size;
    }
    sb
}

pub fn split_gcr_error_tail<'a>(raw: &'a [u8], kind: &str) -> (&'a [u8], Option<&'a [u8]>) {
    let n = raw.len();
    if kind == "d64" {
        if n == D64_35_ERR_SIZE {
            return (&raw[..D64_35_SIZE], Some(&raw[D64_35_SIZE..]));
        }
        if n == D64_40_ERR_SIZE {
            return (&raw[..D64_40_SIZE], Some(&raw[D64_40_SIZE..]));
        }
    } else if kind == "d71" && n == D71_ERR_SIZE {
        return (&raw[..D71_SIZE], Some(&raw[D71_SIZE..]));
    }
    (raw, None)
}

pub fn validate_gcr_extension(path: &Path, kind: &str, fmt: &DiskFormat) -> Result<()> {
    if !fmt.is_gcr() {
        return Err(DiskStackError::new(format!(
            "{}: .{kind} is a GCR image and does not match this format",
            path.display()
        )));
    }
    if kind == "d64" && !(fmt.is_c64() && fmt.heads == 1) {
        return Err(DiskStackError::new(format!(
            "{}: .d64 requires commodore.1541 format",
            path.display()
        )));
    }
    if kind == "d71" && !(fmt.is_c64() && fmt.heads == 2) {
        return Err(DiskStackError::new(format!(
            "{}: .d71 requires commodore.1571 format",
            path.display()
        )));
    }
    if matches!(kind, "do" | "po" | "dsk") && !fmt.is_apple2() {
        return Err(DiskStackError::new(format!(
            "{}: .{kind} requires an Apple II GCR format",
            path.display()
        )));
    }
    Ok(())
}

pub fn size_format(size: u64) -> Option<&'static str> {
    match size {
        163_840 => Some("ibm.160"),
        184_320 => Some("ibm.180"),
        327_680 => Some("ibm.320"),
        368_640 => Some("ibm.360"),
        737_280 => Some("ibm.720"),
        819_200 => Some("ibm.800"),
        901_120 => Some("amiga.amigados"),
        1_228_800 => Some("ibm.1200"),
        1_474_560 => Some("ibm.1440"),
        1_720_320 => Some("ibm.1680"),
        1_802_240 => Some("amiga.amigados_hd"),
        2_949_120 => Some("ibm.2880"),
        _ => None,
    }
}

fn detect_gcr_flat(kind: &str, size: u64) -> Option<&'static str> {
    let Ok(sz) = usize::try_from(size) else {
        return None;
    };
    if kind == "d64"
        && matches!(
            sz,
            D64_35_SIZE | D64_35_ERR_SIZE | D64_40_SIZE | D64_40_ERR_SIZE
        )
    {
        return Some("commodore.1541");
    }
    if kind == "d71" && matches!(sz, D71_SIZE | D71_ERR_SIZE) {
        return Some("commodore.1571");
    }
    if (kind == "do" || kind == "dsk") && sz == APPLE2_140_SIZE {
        return Some("apple2.appledos.140");
    }
    if kind == "po" && sz == APPLE2_140_SIZE {
        return Some("apple2.prodos.140");
    }
    None
}

fn bpb_geometry(dat: &[u8], file_size: u64) -> Option<Geometry> {
    if dat.len() < 512 {
        return None;
    }
    let bps = u16::from_le_bytes([dat[11], dat[12]]) as usize;
    let total = u16::from_le_bytes([dat[19], dat[20]]) as usize;
    let spt = u16::from_le_bytes([dat[24], dat[25]]) as usize;
    let heads = u16::from_le_bytes([dat[26], dat[27]]) as usize;
    if !matches!(bps, 128 | 256 | 512 | 1024) || spt == 0 || !matches!(heads, 1 | 2) {
        return None;
    }
    if total == 0 || (total as u64) * (bps as u64) != file_size || total % (spt * heads) != 0 {
        return None;
    }
    Some(Geometry {
        cyls: total / (spt * heads),
        heads,
        nsec: spt,
        secsz: bps,
        codec: "",
    })
}

pub fn flux_extent(reader: &dyn FluxReader) -> Result<Option<(usize, usize)>> {
    let mut top = None;
    for cyl in (0..PROBE_CYLS).rev() {
        if reader.get_track(cyl, 0)?.is_some() || reader.get_track(cyl, 1)?.is_some() {
            top = Some(cyl);
            break;
        }
    }
    let Some(t) = top else {
        return Ok(None);
    };
    let heads = if reader.get_track(0, 1)?.is_some() {
        2
    } else {
        1
    };
    Ok(Some((t + 1, heads)))
}

fn probe_gcr_flux(
    reader: &dyn FluxReader,
    path: &Path,
    cyls: usize,
    heads: usize,
    pll: Option<&Pll>,
) -> Result<Option<Geometry>> {
    let limit = SCAN_CYLS.min(cyls);
    for cyl in 0..limit {
        let Some(flux) = reader.get_track(cyl, 0)? else {
            continue;
        };
        let cued = cue_flux(&flux, Some(1))?;
        let raw = PllTrack::new(
            3.25e-6,
            &cued,
            Some(C64_TIME_PER_REV),
            pll,
            Some(C64_LOWPASS_THRESH),
        );
        let mut info = SourceInfo::new(path, "probe");
        if !gcr::decode_c64_track(&raw, cyl, 0, 21, path, &mut info).is_empty() {
            let mut actual_heads = 1;
            if heads == 2 {
                for h1_cyl in 0..limit {
                    let Some(h1_flux) = reader.get_track(h1_cyl, 1)? else {
                        continue;
                    };
                    let h1_cued = cue_flux(&h1_flux, Some(1))?;
                    let h1_raw = PllTrack::new(
                        3.25e-6,
                        &h1_cued,
                        Some(C64_TIME_PER_REV),
                        pll,
                        Some(C64_LOWPASS_THRESH),
                    );
                    let mut h1_info = SourceInfo::new(path, "probe");
                    if !gcr::decode_c64_track(&h1_raw, h1_cyl, 1, 21, path, &mut h1_info).is_empty()
                    {
                        actual_heads = 2;
                        break;
                    }
                }
            }
            return Ok(Some(Geometry {
                cyls,
                heads: actual_heads,
                nsec: 21,
                secsz: GCR_SECTOR_SIZE,
                codec: C64_GCR,
            }));
        }
    }

    for cyl in 0..limit {
        let Some(flux) = reader.get_track(cyl, 0)? else {
            continue;
        };
        let cued = cue_flux(&flux, Some(1))?;
        let raw = PllTrack::new(
            3.92e-6,
            &cued,
            Some(APPLE2_TIME_PER_REV),
            pll,
            Some(APPLE2_LOWPASS_THRESH),
        );
        let mut info = SourceInfo::new(path, "probe");
        if !gcr::decode_apple2_track(&raw, cyl, 0, 16, path, &mut info).is_empty() {
            return Ok(Some(Geometry {
                cyls,
                heads: 1,
                nsec: 16,
                secsz: GCR_SECTOR_SIZE,
                codec: APPLE2_GCR,
            }));
        }
    }

    Ok(None)
}

pub fn open_flux_reader(path: &Path) -> Result<(Box<dyn FluxReader>, &'static str)> {
    let kind = check_readable(path)?;
    match kind {
        "a2r" => Ok((Box::new(A2rImage::from_file(path)?), "a2r")),
        "scp" => Ok((Box::new(ScpImage::from_file(path)?), "scp")),
        "kryoflux" => Ok((Box::new(KryoFluxImage::from_file(path)?), "kryoflux")),
        "hfe" => Ok((Box::new(HfeImage::from_file(path)?), "hfe")),
        _ => Err(DiskStackError::new(format!(
            "{}: not a flux container",
            path.display()
        ))),
    }
}

fn scan_flux_geometry(path: &Path, pll: Option<&Pll>) -> Result<Option<Geometry>> {
    let (reader, _) = open_flux_reader(path)?;
    let Some((cyls, heads)) = flux_extent(reader.as_ref())? else {
        return Ok(None);
    };

    let mut best: Option<Geometry> = None;
    for cyl in 0..SCAN_CYLS.min(cyls) {
        for head in 0..heads {
            let Some(flux) = reader.get_track(cyl, head)? else {
                continue;
            };
            let secs = scan_ibm_track(&flux, pll);
            let sizes: HashSet<usize> = secs.iter().map(|s| s.dam.data.len()).collect();
            if !secs.is_empty() && sizes.len() == 1 {
                let secsz = *sizes.iter().next().unwrap();
                let geom = Geometry {
                    cyls,
                    heads,
                    nsec: secs.len(),
                    secsz,
                    codec: "",
                };
                if best.as_ref().is_none_or(|b| geom.nsec > b.nsec) {
                    best = Some(geom);
                }
            } else if best.is_none() {
                for &(nsec, clock) in &[(11usize, AMIGA_DD_CLOCK), (22, AMIGA_HD_CLOCK)] {
                    if amiga::probe_flux(&flux, cyl, head, nsec, clock, pll) > 0 {
                        return Ok(Some(Geometry {
                            cyls,
                            heads,
                            nsec,
                            secsz: 512,
                            codec: "amiga",
                        }));
                    }
                }
            }
        }
    }
    if best.is_some() {
        return Ok(best);
    }
    probe_gcr_flux(reader.as_ref(), path, cyls, heads, pll)
}

fn imd_geometry(path: &Path) -> Result<Option<Geometry>> {
    let img = ImdImage::from_file(path)?;
    if img.tracks.is_empty() {
        return Ok(None);
    }
    let cyls = img.tracks.keys().map(|&(c, _)| c).max().unwrap() + 1;
    let heads = img.tracks.keys().map(|&(_, h)| h).max().unwrap() + 1;
    let first = img.tracks.values().next().unwrap();
    let sizes: HashSet<usize> = first.sectors.iter().map(|s| s.data.len()).collect();
    if sizes.len() != 1 {
        return Ok(None);
    }
    Ok(Some(Geometry {
        cyls,
        heads,
        nsec: first.sectors.len(),
        secsz: *sizes.iter().next().unwrap(),
        codec: "",
    }))
}

pub fn detect_format(paths: &[PathBuf], pll: Option<&Pll>) -> Result<(String, String)> {
    let mut ordered: Vec<&PathBuf> = paths.iter().collect();
    ordered.sort_by_key(|p| is_flux(p));

    let mut tried = Vec::new();
    for path in ordered {
        let Some(kind) = kind_of(path) else {
            continue;
        };
        let fname = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());

        if is_flat_kind(kind) {
            let meta = match std::fs::metadata(path) {
                Ok(m) => m,
                Err(e) => {
                    tried.push(format!("{fname}: {e}"));
                    continue;
                }
            };
            let size = meta.len();
            if is_gcr_kind(kind) {
                if let Some(name) = detect_gcr_flat(kind, size) {
                    return Ok((name.to_string(), format!("{fname} size ({size} bytes)")));
                }
                tried.push(format!("{fname}: {size} bytes matches no format"));
                continue;
            }
            if kind != "adf" && size >= 512 {
                let mut boot = [0u8; 512];
                if let Ok(mut f) = std::fs::File::open(path) {
                    if f.read_exact(&mut boot).is_ok() {
                        if let Some(geom) = bpb_geometry(&boot, size) {
                            if let Some(name) = match_geometry(&geom) {
                                return Ok((
                                    name.to_string(),
                                    format!("{fname} boot sector ({geom})"),
                                ));
                            }
                        }
                    }
                }
            }
            if let Some(name) = size_format(size) {
                return Ok((name.to_string(), format!("{fname} size ({size} bytes)")));
            }
            tried.push(format!("{fname}: {size} bytes matches no format"));
            continue;
        }

        let geom_res = if kind == "imd" {
            imd_geometry(path)
        } else if is_flux_kind(kind) {
            scan_flux_geometry(path, pll)
        } else {
            continue;
        };

        let geom = match geom_res {
            Ok(Some(g)) => g,
            Ok(None) => {
                tried.push(format!(
                    "{fname}: no sectors decoded on its first cylinders"
                ));
                continue;
            }
            Err(e) => {
                tried.push(format!("{fname}: {e}"));
                continue;
            }
        };
        if let Some(name) = match_geometry(&geom) {
            return Ok((name.to_string(), format!("{fname} ({geom})")));
        }
        tried.push(format!("{fname}: {geom} matches no supported format"));
    }

    let detail = if tried.is_empty() {
        "no usable inputs".to_string()
    } else {
        tried.join("\n  ")
    };
    Err(DiskStackError::new(format!(
        "Could not work out the disk format automatically:\n  {detail}\n\
         Pass --format explicitly, e.g. --format ibm.720.\n\
         Supported: {}",
        SUPPORTED_FORMAT_NAMES.join(", ")
    )))
}

pub fn input_files(path: &Path, kind: &str) -> Result<Vec<PathBuf>> {
    if kind != "kryoflux" {
        return Ok(vec![path.to_path_buf()]);
    }
    let kf = KryoFluxImage::from_file(path)?;
    let mut out = Vec::new();
    for cyl in 0..PROBE_CYLS {
        for head in 0..2 {
            let f = kf.track_path(cyl, head);
            if f.exists() {
                out.push(f);
            }
        }
    }
    Ok(out)
}

pub fn input_size(path: &Path, kind: &str) -> Result<u64> {
    let files = input_files(path, kind)?;
    let mut total = 0u64;
    for f in files {
        total += std::fs::metadata(&f)
            .map_err(|e| DiskStackError::new(format!("{}: {e}", f.display())))?
            .len();
    }
    Ok(total)
}

pub fn check_readable(path: &Path) -> Result<&'static str> {
    if !path.exists() {
        return Err(DiskStackError::new(format!(
            "{}: no such file",
            path.display()
        )));
    }
    if path.is_dir() {
        return Err(DiskStackError::new(format!(
            "{}: is a directory, not a disk image",
            path.display()
        )));
    }
    let Some(kind) = kind_of(path) else {
        return Err(DiskStackError::new(format!(
            "{}: unrecognised extension. diskstack reads {}",
            path.display(),
            READER_EXTS.join(", ")
        )));
    };
    if kind == "kryoflux" {
        KryoFluxImage::parse_basename(path)?;
    }
    Ok(kind)
}

pub fn check_writable(path: &Path) -> Result<()> {
    let ext = path
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy().to_ascii_lowercase()))
        .unwrap_or_default();
    if !WRITER_EXTS.contains(&ext.as_str()) {
        return Err(DiskStackError::new(format!(
            "{}: cannot write that format. diskstack writes {}",
            path.display(),
            WRITER_EXTS.join(", ")
        )));
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            return Err(DiskStackError::new(format!(
                "{}: output directory does not exist",
                parent.display()
            )));
        }
    }
    Ok(())
}

pub fn check_output_format(path: &Path, fmt: &DiskFormat) -> Result<()> {
    let kind = path
        .extension()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if is_gcr_kind(&kind) {
        validate_gcr_extension(path, &kind, fmt)?;
    } else if fmt.is_gcr() && (kind == "adf" || kind == "imd") {
        return Err(DiskStackError::new(format!(
            "{}: cannot write a GCR format to .{kind}",
            path.display()
        )));
    }
    Ok(())
}

pub fn check_d64_errors(path: &Path, d64_errors: bool) -> Result<()> {
    if !d64_errors {
        return Ok(());
    }
    let kind = path
        .extension()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if kind != "d64" && kind != "d71" {
        return Err(DiskStackError::new(format!(
            "{}: --d64-errors is only supported for .d64 and .d71 outputs.",
            path.display()
        )));
    }
    Ok(())
}

fn write_gcr_image(
    path: &Path,
    fmt: &DiskFormat,
    data: &HashMap<(usize, usize), HashMap<usize, Vec<u8>>>,
    bad: &HashMap<(usize, usize), Vec<usize>>,
    missing: &HashMap<(usize, usize), Vec<usize>>,
    d64_errors: bool,
) -> Result<()> {
    check_output_format(path, fmt)?;
    check_d64_errors(path, d64_errors)?;
    let mut order = fmt.gcr_track_order();
    if fmt.is_c64() && fmt.heads == 1 && fmt.cyls > 35 {
        let has_ext = data
            .iter()
            .any(|(&(c, _), secs)| c >= 35 && !secs.is_empty());
        if !has_ext {
            order.retain(|&(c, _)| c < 35);
        }
    }
    let filler = make_filler(GCR_SECTOR_SIZE);
    let mut out = Vec::new();
    let mut err_bytes = Vec::new();
    for (cyl, head) in order {
        let Some(tdef) = fmt.track_def(cyl, head) else {
            continue;
        };
        let sec_order: Vec<usize> = match tdef {
            TrackDef::C64Gcr { secs, .. } => (0..secs).collect(),
            TrackDef::Apple2Gcr { sec_order, .. } => sec_order.to_vec(),
            _ => continue,
        };
        let t_data = data.get(&(cyl, head));
        let t_bad = bad.get(&(cyl, head));
        let t_missing = missing.get(&(cyl, head));
        for sec_id in sec_order {
            let payload = t_data.and_then(|m| m.get(&sec_id));
            if let Some(bytes) = payload {
                out.extend_from_slice(bytes);
            } else {
                out.extend_from_slice(&filler);
            }
            if d64_errors {
                // VICE 1541/1571 error codes: 0x01 OK, 0x02 missing header, 0x05 checksum error.
                let code = if t_missing.is_some_and(|v| v.contains(&sec_id)) || payload.is_none() {
                    0x02
                } else if t_bad.is_some_and(|v| v.contains(&sec_id)) {
                    0x05
                } else {
                    0x01
                };
                err_bytes.push(code);
            }
        }
    }
    if d64_errors {
        out.extend_from_slice(&err_bytes);
    }
    std::fs::write(path, &out).map_err(|e| DiskStackError::new(format!("{}: {e}", path.display())))
}

pub fn write_image(
    path: &Path,
    fmt: &DiskFormat,
    data: &HashMap<(usize, usize), HashMap<usize, Vec<u8>>>,
    bad: &HashMap<(usize, usize), Vec<usize>>,
    missing: &HashMap<(usize, usize), Vec<usize>>,
    d64_errors: bool,
) -> Result<()> {
    check_writable(path)?;
    check_d64_errors(path, d64_errors)?;
    let kind = path
        .extension()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if is_gcr_kind(&kind) || fmt.is_gcr() {
        return write_gcr_image(path, fmt, data, bad, missing, d64_errors);
    }
    if kind == "imd" {
        return write_imd(path, fmt, data, bad);
    }
    // Flat .img/.ima/.st/.adf writer: cyl-major, head-minor, sectors sorted by sec_id.
    let mut out = Vec::new();
    for (cyl, head) in fmt.track_list() {
        let Some(tdef) = fmt.track_def(cyl, head) else {
            continue;
        };
        let t_data = data.get(&(cyl, head));
        match tdef {
            TrackDef::Ibm(spec) => {
                let filler = make_filler(spec.bps);
                for sec_id in (spec.id0 as usize)..(spec.id0 as usize + spec.secs) {
                    if let Some(payload) = t_data.and_then(|m| m.get(&sec_id)) {
                        out.extend_from_slice(payload);
                    } else {
                        out.extend_from_slice(&filler);
                    }
                }
            }
            TrackDef::Amiga { secs, .. } => {
                let filler = make_filler(512);
                for sec_id in 0..secs {
                    if let Some(payload) = t_data.and_then(|m| m.get(&sec_id)) {
                        out.extend_from_slice(payload);
                    } else {
                        out.extend_from_slice(&filler);
                    }
                }
            }
            _ => {}
        }
    }
    std::fs::write(path, &out).map_err(|e| DiskStackError::new(format!("{}: {e}", path.display())))
}
