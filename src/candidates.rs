use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use crate::bits::{crc16_ccitt, crc16_ccitt_update};
use crate::codecs::{amiga, gcr, ibm};
use crate::containers::imd::ImdImage;
use crate::containers::FluxReader;
use crate::error::{DiskStackError, Result};
use crate::filler::is_filler;
use crate::flux::{cue_flux, revolution_index, Flux, Pll, PllTrack};
use crate::formats::{
    self, is_flat_kind, is_flux_kind, split_gcr_error_tail, validate_gcr_extension, DiskFormat,
    TrackDef,
};
use crate::soft_flux::{build_timing_index, extract_sector_flux, SectorFlux};

pub const IBM_FM: &str = "ibm.fm";
pub const IBM_MFM: &str = "ibm.mfm";
pub const AMIGA: &str = "amiga";
pub const C64_GCR: &str = gcr::C64_GCR;
pub const APPLE2_GCR: &str = gcr::APPLE2_GCR;
pub const MAX_JOBS: usize = 8;

pub type SectorKey = (usize, usize, usize);

pub fn default_jobs() -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    cpus.clamp(1, MAX_JOBS)
}

pub fn verify_sector(codec: &str, mark: u8, data: &[u8], check: &[u8]) -> bool {
    if check.is_empty() {
        return false;
    }
    if codec == C64_GCR {
        return check.len() == 1
            && data.len() == gcr::SECTOR_SIZE
            && gcr::c64_xor_checksum(data) == check[0];
    }
    if codec == APPLE2_GCR {
        if check.len() == gcr::APPLE2_NIBBLE_LEN {
            let (decoded, status) = gcr::decode_apple2_nibbles(check);
            if status != 0 {
                return false;
            }
            if data.len() == gcr::SECTOR_SIZE {
                return decoded == data;
            }
            return data.is_empty() || data == check;
        }
        if data.len() == gcr::APPLE2_NIBBLE_LEN && check.len() == 1 {
            if check[0] != data[gcr::APPLE2_NIBBLE_LEN - 1] {
                return false;
            }
            let (_, status) = gcr::decode_apple2_nibbles(data);
            return status == 0;
        }
        return false;
    }
    if codec == AMIGA {
        return check == amiga::checksum(data).to_be_bytes();
    }
    let crc = if codec == IBM_MFM {
        crc16_ccitt(&[0xa1, 0xa1, 0xa1, mark])
    } else {
        crc16_ccitt(&[mark])
    };
    let crc = crc16_ccitt_update(crc, data);
    crc16_ccitt_update(crc, check) == 0
}

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub cyl: usize,
    pub head: usize,
    pub sec_id: usize,
    pub data: Vec<u8>,
    pub id_crc_ok: bool,
    pub data_crc_ok: bool,
    pub source: PathBuf,
    pub rev: usize,
    pub codec: String,
    pub check: Vec<u8>,
    pub mark: u8,
    pub flux: Option<SectorFlux>,
}

impl Candidate {
    pub fn key(&self) -> SectorKey {
        (self.cyl, self.head, self.sec_id)
    }

    pub fn recheck(&self, data: &[u8]) -> bool {
        verify_sector(&self.codec, self.mark, data, &self.check)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceInfo {
    pub path: PathBuf,
    pub kind: String,
    pub revolutions: usize,
    pub candidates: usize,
    pub good: usize,
    pub unexpected: Vec<SectorKey>,
    pub size: u64,
    pub expected_size: u64,
    pub cached: bool,
}

impl SourceInfo {
    pub fn new(path: &Path, kind: &str) -> Self {
        Self {
            path: path.to_path_buf(),
            kind: kind.to_string(),
            revolutions: 0,
            candidates: 0,
            good: 0,
            unexpected: Vec::new(),
            size: 0,
            expected_size: 0,
            cached: false,
        }
    }

    pub fn wrong_size(&self) -> bool {
        self.expected_size != 0 && self.size != self.expected_size
    }

    pub fn merge_from(&mut self, part: &SourceInfo) {
        self.revolutions = self.revolutions.max(part.revolutions);
        self.candidates += part.candidates;
        self.good += part.good;
        self.unexpected.extend_from_slice(&part.unexpected);
    }
}

fn ibm_flux_candidates(
    raw: &PllTrack,
    mode: ibm::IbmMode,
    (cyl, head): (usize, usize),
    source: &Path,
    expected: &HashMap<u8, (u8, u8, u8)>,
    info: &mut SourceInfo,
    flux: Option<&Flux>,
) -> Vec<Candidate> {
    let codec_name = mode.codec_name();
    let bounds = raw.rev_bounds();
    let areas = match mode {
        ibm::IbmMode::Fm => ibm::fm_decode_raw(raw, false),
        ibm::IbmMode::Mfm => ibm::mfm_decode_raw(raw, false),
    };
    let mut timing: Option<(Vec<f64>, Vec<f64>, f64)> = None;
    let mut out = Vec::new();

    for area in areas {
        let (idam, dam) = (area.idam, area.dam);
        let want = expected.get(&idam.r);
        if want != Some(&(idam.c, idam.h, idam.n)) {
            info.unexpected
                .push((idam.c as usize, idam.h as usize, idam.r as usize));
            continue;
        }
        let check = dam
            .end
            .checked_sub(32)
            .map(|start| ibm::decode(&raw.bits.slice_to_bytes(start, 32)))
            .unwrap_or_default();
        let data_ok = dam.crc == 0;
        let id_ok = idam.crc == 0;
        info.candidates += 1;
        if data_ok {
            info.good += 1;
        }
        let mut sec_flux = None;
        if !data_ok && id_ok {
            if let Some(f) = flux {
                let (flux_times, bit_times, freq) =
                    timing.get_or_insert_with(|| build_timing_index(f, raw, raw.time_per_rev));
                sec_flux = extract_sector_flux(
                    f,
                    flux_times,
                    bit_times,
                    *freq,
                    dam.start,
                    dam.end,
                    raw.clock,
                    raw.time_per_rev.unwrap_or(0.2),
                    codec_name,
                    dam.mark,
                    id_ok,
                );
            }
        }
        out.push(Candidate {
            cyl,
            head,
            sec_id: idam.r as usize,
            data: dam.data,
            id_crc_ok: id_ok,
            data_crc_ok: data_ok,
            source: source.to_path_buf(),
            rev: revolution_index(&bounds, idam.start),
            codec: codec_name.to_string(),
            check,
            mark: dam.mark,
            flux: sec_flux,
        });
    }
    out
}

fn amiga_flux_candidates(
    raw: &PllTrack,
    nsec: usize,
    cyl: usize,
    head: usize,
    source: &Path,
    info: &mut SourceInfo,
    flux: Option<&Flux>,
) -> Vec<Candidate> {
    let bounds = raw.rev_bounds();
    let tracknr = (cyl * 2 + head) as u8;
    let mut timing: Option<(Vec<f64>, Vec<f64>, f64)> = None;
    let mut out = Vec::new();

    for offs in raw.bits.search(&amiga::sync_pattern()) {
        if offs + 544 * 16 > raw.bits.len() {
            continue;
        }
        let sec = raw.bits.slice_to_bytes(offs, 544 * 16);
        if sec.len() != 1088 {
            continue;
        }
        let header = amiga::decode(&sec[4..12]);
        let (fmt_byte, sec_tracknr, sec_id, togo) =
            (header[0], header[1], header[2] as usize, header[3] as usize);
        if fmt_byte != 0xff || sec_tracknr != tracknr {
            continue;
        }
        if !(sec_id < nsec && togo > 0 && togo <= nsec) {
            info.unexpected.push((cyl, head, sec_id));
            continue;
        }
        let label = amiga::decode(&sec[12..44]);
        let hsum_b = amiga::decode(&sec[44..52]);
        let hsum = u32::from_be_bytes([hsum_b[0], hsum_b[1], hsum_b[2], hsum_b[3]]);
        let check = amiga::decode(&sec[52..60]);
        let data = amiga::decode(&sec[60..1084]);
        let mut hdr_label = Vec::with_capacity(20);
        hdr_label.extend_from_slice(&header);
        hdr_label.extend_from_slice(&label);
        let id_ok = hsum == amiga::checksum(&hdr_label);
        let data_ok = check == amiga::checksum(&data).to_be_bytes();
        info.candidates += 1;
        if data_ok {
            info.good += 1;
        }
        let mut sec_flux = None;
        if !data_ok && id_ok {
            if let Some(f) = flux {
                let (flux_times, bit_times, freq) =
                    timing.get_or_insert_with(|| build_timing_index(f, raw, raw.time_per_rev));
                sec_flux = extract_sector_flux(
                    f,
                    flux_times,
                    bit_times,
                    *freq,
                    offs,
                    offs + 544 * 16,
                    raw.clock,
                    raw.time_per_rev.unwrap_or(amiga::AMIGA_TIME_PER_REV),
                    AMIGA,
                    0,
                    id_ok,
                );
            }
        }
        out.push(Candidate {
            cyl,
            head,
            sec_id,
            data,
            id_crc_ok: id_ok,
            data_crc_ok: data_ok,
            source: source.to_path_buf(),
            rev: revolution_index(&bounds, offs),
            codec: AMIGA.to_string(),
            check,
            mark: 0,
            flux: sec_flux,
        });
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn track_candidates(
    reader: &dyn FluxReader,
    fmt: &DiskFormat,
    cyl: usize,
    head: usize,
    source: &Path,
    info: &mut SourceInfo,
    pll: Option<&Pll>,
    revs: Option<usize>,
) -> Result<Vec<Candidate>> {
    let Some(flux) = reader.get_track(cyl, head)? else {
        return Ok(Vec::new());
    };
    let Some(tdef) = fmt.track_def(cyl, head) else {
        return Ok(Vec::new());
    };
    let cued = cue_flux(&flux, revs)?;
    match tdef {
        TrackDef::C64Gcr { secs, clock } => {
            let raw = PllTrack::new(
                clock,
                &cued,
                Some(gcr::C64_TIME_PER_REV),
                pll,
                Some(gcr::C64_LOWPASS_THRESH),
            );
            info.revolutions = info.revolutions.max(raw.revolutions.len());
            Ok(gcr::decode_c64_track(&raw, cyl, head, secs, source, info))
        }
        TrackDef::Apple2Gcr { clock, sec_order } => {
            let raw = PllTrack::new(
                clock,
                &cued,
                Some(gcr::APPLE2_TIME_PER_REV),
                pll,
                Some(gcr::APPLE2_LOWPASS_THRESH),
            );
            info.revolutions = info.revolutions.max(raw.revolutions.len());
            Ok(gcr::decode_apple2_track(
                &raw,
                cyl,
                head,
                sec_order.len(),
                source,
                info,
            ))
        }
        TrackDef::Amiga { secs, clock } => {
            let raw = PllTrack::new(clock, &cued, Some(amiga::AMIGA_TIME_PER_REV), pll, None);
            info.revolutions = info.revolutions.max(raw.revolutions.len());
            Ok(amiga_flux_candidates(
                &raw,
                secs,
                cyl,
                head,
                source,
                info,
                Some(&cued),
            ))
        }
        TrackDef::Ibm(spec) => {
            let proto = ibm::IbmTrack::from_spec(&spec, cyl, head);
            let raw = PllTrack::new(proto.clock, &cued, Some(proto.time_per_rev), pll, None);
            info.revolutions = info.revolutions.max(raw.revolutions.len());
            let expected: HashMap<u8, (u8, u8, u8)> = proto
                .sectors
                .iter()
                .map(|s| (s.idam.r, (s.idam.c, s.idam.h, s.idam.n)))
                .collect();
            Ok(ibm_flux_candidates(
                &raw,
                proto.mode,
                (cyl, head),
                source,
                &expected,
                info,
                Some(&cued),
            ))
        }
    }
}

fn load_flat_gcr_candidates(
    path: &Path,
    kind: &str,
    fmt: &DiskFormat,
    detect_filler: bool,
    info: &mut SourceInfo,
) -> Result<Vec<Candidate>> {
    validate_gcr_extension(path, kind, fmt)?;
    let raw =
        std::fs::read(path).map_err(|e| DiskStackError::new(format!("{}: {e}", path.display())))?;
    let (data_bytes, err_tail) = split_gcr_error_tail(&raw, kind);
    info.revolutions = 1;

    let mut pos = 0usize;
    let mut sec_idx = 0usize;
    let mut out = Vec::new();
    for (cyl, head) in fmt.gcr_track_order() {
        let Some(tdef) = fmt.track_def(cyl, head) else {
            continue;
        };
        let (codec, mark, order): (&str, u8, Vec<usize>) = match tdef {
            TrackDef::C64Gcr { secs, .. } => (C64_GCR, 0x07, (0..secs).collect()),
            TrackDef::Apple2Gcr { sec_order, .. } => (APPLE2_GCR, 0xad, sec_order.to_vec()),
            _ => continue,
        };
        for sec_id in order {
            if pos + gcr::SECTOR_SIZE <= data_bytes.len() {
                let data = data_bytes[pos..pos + gcr::SECTOR_SIZE].to_vec();
                let err = err_tail.and_then(|t| t.get(sec_idx).copied());
                let err_ok = err.is_none_or(|e| e == 0x00 || e == 0x01);
                let ok = err_ok && !(detect_filler && is_filler(&data));
                info.candidates += 1;
                if ok {
                    info.good += 1;
                }
                out.push(Candidate {
                    cyl,
                    head,
                    sec_id,
                    data,
                    id_crc_ok: err_ok,
                    data_crc_ok: ok,
                    source: path.to_path_buf(),
                    rev: 0,
                    codec: codec.to_string(),
                    check: Vec::new(),
                    mark,
                    flux: None,
                });
            }
            pos += gcr::SECTOR_SIZE;
            sec_idx += 1;
        }
    }
    Ok(out)
}

fn load_flat_image_candidates(
    path: &Path,
    kind: &str,
    fmt: &DiskFormat,
    detect_filler: bool,
    info: &mut SourceInfo,
) -> Result<Vec<Candidate>> {
    if fmt.is_gcr() {
        if kind == "adf" || kind == "imd" {
            return Err(DiskStackError::new(format!(
                "{}: .{kind} cannot be opened with a GCR disk format",
                path.display()
            )));
        }
        return load_flat_gcr_candidates(path, kind, fmt, detect_filler, info);
    }
    if formats::is_gcr_kind(kind) {
        return Err(DiskStackError::new(format!(
            "{}: .{kind} is a GCR image and does not match this format",
            path.display()
        )));
    }
    let raw =
        std::fs::read(path).map_err(|e| DiskStackError::new(format!("{}: {e}", path.display())))?;
    info.revolutions = 1;
    let mut pos = 0usize;
    let mut out = Vec::new();
    for (cyl, head) in fmt.track_list() {
        let Some(tdef) = fmt.track_def(cyl, head) else {
            continue;
        };
        match tdef {
            TrackDef::Amiga { secs, .. } => {
                for sec_id in 0..secs {
                    if pos + 512 <= raw.len() {
                        let data = raw[pos..pos + 512].to_vec();
                        let ok = !(detect_filler && is_filler(&data));
                        info.candidates += 1;
                        if ok {
                            info.good += 1;
                        }
                        out.push(Candidate {
                            cyl,
                            head,
                            sec_id,
                            data,
                            id_crc_ok: true,
                            data_crc_ok: ok,
                            source: path.to_path_buf(),
                            rev: 0,
                            codec: AMIGA.to_string(),
                            check: Vec::new(),
                            mark: ibm::MARK_DAM,
                            flux: None,
                        });
                    }
                    pos += 512;
                }
            }
            TrackDef::Ibm(spec) => {
                let codec = spec.mode.codec_name();
                let proto = ibm::IbmTrack::from_spec(&spec, cyl, head);
                // Flat images store sectors in ascending sector-id order; preserve exact
                // `track.sectors` emission order from Greaseweazle (rotational order) while
                // reading bytes from the file in sorted id order.
                let mut by_id: HashMap<u8, Vec<u8>> = HashMap::with_capacity(spec.secs);
                let mut sorted_ids: Vec<u8> = proto.sectors.iter().map(|s| s.idam.r).collect();
                sorted_ids.sort_unstable();
                let mut backed: HashSet<u8> = HashSet::new();
                for r in sorted_ids {
                    if pos + spec.bps <= raw.len() {
                        by_id.insert(r, raw[pos..pos + spec.bps].to_vec());
                        backed.insert(r);
                    }
                    pos += spec.bps;
                }
                for sec in &proto.sectors {
                    if !backed.contains(&sec.idam.r) {
                        continue;
                    }
                    let data = by_id.remove(&sec.idam.r).unwrap();
                    let ok = !(detect_filler && is_filler(&data));
                    info.candidates += 1;
                    if ok {
                        info.good += 1;
                    }
                    out.push(Candidate {
                        cyl,
                        head,
                        sec_id: sec.idam.r as usize,
                        data,
                        id_crc_ok: true,
                        data_crc_ok: ok,
                        source: path.to_path_buf(),
                        rev: 0,
                        codec: codec.to_string(),
                        check: Vec::new(),
                        mark: sec.dam.mark,
                        flux: None,
                    });
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

fn load_imd_candidates(
    path: &Path,
    fmt: &DiskFormat,
    detect_filler: bool,
    info: &mut SourceInfo,
) -> Result<Vec<Candidate>> {
    if fmt.is_gcr() {
        return Err(DiskStackError::new(format!(
            "{}: .imd cannot be opened with a GCR disk format",
            path.display()
        )));
    }
    let img = ImdImage::from_file(path)?;
    info.revolutions = 1;
    let mut out = Vec::new();
    for (cyl, head) in fmt.track_list() {
        let Some(track) = img.tracks.get(&(cyl, head)) else {
            continue;
        };
        let codec = track.mode.codec_name();
        for sec in &track.sectors {
            let ok = sec.dam_crc_ok && !(detect_filler && is_filler(&sec.data));
            info.candidates += 1;
            if ok {
                info.good += 1;
            }
            out.push(Candidate {
                cyl,
                head,
                sec_id: sec.r as usize,
                data: sec.data.clone(),
                id_crc_ok: true,
                data_crc_ok: ok,
                source: path.to_path_buf(),
                rev: 0,
                codec: codec.to_string(),
                check: Vec::new(),
                mark: sec.mark,
                flux: None,
            });
        }
    }
    Ok(out)
}

pub fn load(
    path: &Path,
    fmt: &DiskFormat,
    pll: Option<&Pll>,
    revs: Option<usize>,
    detect_filler: bool,
    jobs: usize,
) -> Result<(Vec<Candidate>, SourceInfo)> {
    let kind = formats::check_readable(path)?;
    let mut info = SourceInfo::new(path, kind);
    info.size = formats::input_size(path, kind)?;

    if !is_flux_kind(kind) {
        let cands = if is_flat_kind(kind) {
            load_flat_image_candidates(path, kind, fmt, detect_filler, &mut info)?
        } else {
            load_imd_candidates(path, fmt, detect_filler, &mut info)?
        };
        return Ok((cands, info));
    }

    let (reader, _) = formats::open_flux_reader(path)?;
    let tracks = fmt.track_list();
    let workers = jobs.max(1).min(tracks.len().max(1));

    if workers <= 1 {
        let mut all = Vec::new();
        for (cyl, head) in tracks {
            let mut cands =
                track_candidates(reader.as_ref(), fmt, cyl, head, path, &mut info, pll, revs)?;
            all.append(&mut cands);
        }
        return Ok((all, info));
    }

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .map_err(|e| DiskStackError::new(format!("failed to create thread pool: {e}")))?;

    let per_track: Result<Vec<(Vec<Candidate>, SourceInfo)>> = pool.install(|| {
        tracks
            .par_iter()
            .map(|&(cyl, head)| {
                let mut part = SourceInfo::new(path, kind);
                let cands =
                    track_candidates(reader.as_ref(), fmt, cyl, head, path, &mut part, pll, revs)?;
                Ok((cands, part))
            })
            .collect()
    });

    let mut all = Vec::new();
    for (mut cands, part) in per_track? {
        info.merge_from(&part);
        all.append(&mut cands);
    }
    Ok((all, info))
}

pub fn expected_sectors(fmt: &DiskFormat, cands: Option<&[Candidate]>) -> Vec<SectorKey> {
    let mut tracks = fmt.track_list();
    if let Some(cs) = cands {
        if fmt.is_c64() && fmt.heads == 1 && fmt.cyls > 35 && !cs.iter().any(|c| c.cyl >= 35) {
            tracks.retain(|&(c, _)| c < 35);
        }
    }
    let mut out = Vec::new();
    for (cyl, head) in tracks {
        let Some(tdef) = fmt.track_def(cyl, head) else {
            continue;
        };
        match tdef {
            TrackDef::C64Gcr { secs, .. } => {
                for i in 0..secs {
                    out.push((cyl, head, i));
                }
            }
            TrackDef::Apple2Gcr { sec_order, .. } => {
                for i in 0..sec_order.len() {
                    out.push((cyl, head, i));
                }
            }
            TrackDef::Amiga { secs, .. } => {
                for i in 0..secs {
                    out.push((cyl, head, i));
                }
            }
            TrackDef::Ibm(spec) => {
                let proto = ibm::IbmTrack::from_spec(&spec, cyl, head);
                for s in &proto.sectors {
                    out.push((cyl, head, s.idam.r as usize));
                }
            }
        }
    }
    out
}

pub fn sector_size(fmt: &DiskFormat, cyl: usize, head: usize, _sec_id: usize) -> usize {
    match fmt.track_def(cyl, head) {
        Some(TrackDef::C64Gcr { .. } | TrackDef::Apple2Gcr { .. }) => gcr::SECTOR_SIZE,
        Some(TrackDef::Amiga { .. }) => 512,
        Some(TrackDef::Ibm(spec)) => spec.bps,
        None => 512,
    }
}
