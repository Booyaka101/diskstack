use std::collections::HashMap;
use std::path::Path;

use crate::containers::FluxReader;
use crate::error::{DiskStackError, Result};
use crate::flux::{cue_flux, Flux};

pub const A2R2_MAGIC: &[u8; 8] = b"A2R2\xff\x0a\x0d\x0a";
pub const A2R3_MAGIC: &[u8; 8] = b"A2R3\xff\x0a\x0d\x0a";
pub const A2R2_SAMPLE_FREQ: f64 = 8_000_000.0; // 125 ns ticks
pub const A2R3_DEFAULT_RESOLUTION_PS: u32 = 62_500; // 62.5 ns ticks = 16 MHz

const A2R_CAP_TIMING: u8 = 1;
const A2R_CAP_XTIMING: u8 = 3;
const A2R2_STRM_END: u8 = 0xff;
const A2R3_RWCP_CAP: u8 = 0x43; // 'C'
const A2R3_RWCP_END: u8 = 0x58; // 'X'
const INFO_MIN_SIZE: usize = 34;
const INFO_DISK_TYPE_OFFSET: usize = 33;
const RWCP_HEADER_SIZE: usize = 16;

fn take_slice<'a>(data: &'a [u8], pos: &mut usize, len: usize, msg: &str) -> Result<&'a [u8]> {
    let end = pos
        .checked_add(len)
        .filter(|&e| e <= data.len())
        .ok_or_else(|| DiskStackError::new(msg))?;
    let slice = &data[*pos..end];
    *pos = end;
    Ok(slice)
}

fn read_u16_le(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[0], bytes[1]])
}

fn read_u32_le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn map_location(location: usize, disk_type: u8) -> Option<(usize, usize)> {
    // Drive type 1 (5.25" SS) addresses quarter-tracks on head 0; whole tracks sit at multiples of 4.
    if disk_type == 1 {
        if location % 4 != 0 {
            return None;
        }
        Some((location / 4, 0))
    } else {
        Some((location >> 1, location & 1))
    }
}

fn decode_flux_ticks(data: &[u8]) -> (Vec<f64>, f64) {
    let mut flux_list = Vec::with_capacity(data.len());
    let mut acc = 0u64;
    let mut total = 0u64;
    for &b in data {
        acc += u64::from(b);
        if b != 0xff {
            if acc > 0 {
                flux_list.push(acc as f64);
                total += acc;
            }
            acc = 0;
        }
    }
    if acc > 0 {
        flux_list.push(acc as f64);
        total += acc;
    }
    (flux_list, total as f64)
}

fn trim_past_index(flux: &mut Flux) {
    let mut to_index: f64 = flux.index_list.iter().sum();
    for (i, &val) in flux.list.iter().enumerate() {
        to_index -= val;
        if to_index < 0.0 {
            flux.list.truncate(i);
            break;
        }
    }
}

fn is_timing_capture(cap_type: u8) -> bool {
    cap_type == A2R_CAP_TIMING || cap_type == A2R_CAP_XTIMING
}

fn finalize_tracks(raw_caps: HashMap<(usize, usize), Vec<Flux>>) -> HashMap<(usize, usize), Flux> {
    let mut to_track = HashMap::with_capacity(raw_caps.len());
    for (key, caps) in raw_caps {
        let multi = caps.len() > 1;
        let mut iter = caps.into_iter();
        let Some(mut combined) = iter.next() else {
            continue;
        };
        if multi {
            trim_past_index(&mut combined);
        }
        for mut cap in iter {
            trim_past_index(&mut cap);
            if !cap.list.is_empty() {
                combined.append(&cap);
            }
        }
        to_track.insert(key, combined);
    }
    to_track
}

fn record_capture(
    captures: &mut HashMap<(usize, usize), Vec<Flux>>,
    location: usize,
    disk_type: u8,
    mut flux: Flux,
) -> Result<()> {
    let Some(key) = map_location(location, disk_type) else {
        return Ok(());
    };
    if !flux.index_cued {
        flux.cue_at_index()?;
    }
    if flux.index_list.is_empty() || flux.list.is_empty() {
        return Ok(());
    }
    captures.entry(key).or_default().push(flux);
    Ok(())
}

fn parse_info(chunk: &[u8]) -> Result<u8> {
    if chunk.len() < INFO_MIN_SIZE {
        return Err(DiskStackError::new("A2R: Truncated INFO chunk"));
    }
    Ok(chunk[INFO_DISK_TYPE_OFFSET])
}

fn parse_strm(
    chunk: &[u8],
    disk_type: u8,
    captures: &mut HashMap<(usize, usize), Vec<Flux>>,
) -> Result<()> {
    let mut pos = 0usize;
    loop {
        if pos >= chunk.len() {
            return Err(DiskStackError::new("A2R: Missing STRM terminator"));
        }
        let location = chunk[pos];
        if location == A2R2_STRM_END {
            return Ok(());
        }
        let hdr = take_slice(chunk, &mut pos, 10, "A2R: Truncated STRM capture header")?;
        let cap_type = hdr[1];
        let data_len = read_u32_le(&hdr[2..6]) as usize;
        let loop_ticks = f64::from(read_u32_le(&hdr[6..10]));
        let data = take_slice(
            chunk,
            &mut pos,
            data_len,
            "A2R: Truncated STRM capture data",
        )?;

        if !is_timing_capture(cap_type) {
            continue;
        }
        let (flux_list, total_ticks) = decode_flux_ticks(data);
        if flux_list.is_empty() {
            continue;
        }
        let index_list = if loop_ticks > 0.0 && loop_ticks <= total_ticks * 10.0 {
            let revs = (total_ticks / loop_ticks + 0.01).floor().max(1.0) as usize;
            vec![loop_ticks; revs]
        } else {
            vec![total_ticks]
        };
        let flux = Flux::new(index_list, flux_list, A2R2_SAMPLE_FREQ, true);
        record_capture(captures, usize::from(location), disk_type, flux)?;
    }
}

fn parse_rwcp_index(signals: &[u32], total_ticks: f64) -> Result<(Vec<f64>, bool)> {
    match signals {
        [] => Ok((vec![total_ticks], true)),
        [t0] => {
            let t0_f = f64::from(*t0);
            let ticks = if t0_f > 0.0 && t0_f >= total_ticks * 0.5 {
                t0_f
            } else {
                total_ticks
            };
            Ok((vec![ticks], true))
        }
        _ => {
            let mut intervals = Vec::with_capacity(signals.len());
            intervals.push(f64::from(signals[0]));
            for pair in signals.windows(2) {
                if pair[1] <= pair[0] {
                    return Err(DiskStackError::new("A2R: Invalid index signal timestamps"));
                }
                intervals.push(f64::from(pair[1] - pair[0]));
            }
            Ok((intervals, false))
        }
    }
}

fn parse_rwcp(
    chunk: &[u8],
    disk_type: u8,
    captures: &mut HashMap<(usize, usize), Vec<Flux>>,
) -> Result<()> {
    let mut pos = 0usize;
    let hdr = take_slice(
        chunk,
        &mut pos,
        RWCP_HEADER_SIZE,
        "A2R: Truncated RWCP header",
    )?;
    let raw_res = read_u32_le(&hdr[1..5]);
    let resolution_ps = if raw_res == 0 {
        A2R3_DEFAULT_RESOLUTION_PS
    } else {
        raw_res
    };
    let sample_freq = 1e12 / f64::from(resolution_ps);

    loop {
        if pos >= chunk.len() {
            return Err(DiskStackError::new("A2R: Missing RWCP end marker"));
        }
        let mark = chunk[pos];
        pos += 1;
        if mark == A2R3_RWCP_END {
            return Ok(());
        }
        if mark != A2R3_RWCP_CAP {
            return Err(DiskStackError::new(format!(
                "A2R: Unexpected RWCP mark 0x{mark:02x}"
            )));
        }
        let cap_hdr = take_slice(chunk, &mut pos, 4, "A2R: Truncated RWCP capture header")?;
        let cap_type = cap_hdr[0];
        let location = usize::from(read_u16_le(&cap_hdr[1..3]));
        let index_count = usize::from(cap_hdr[3]);
        let idx_bytes = take_slice(
            chunk,
            &mut pos,
            index_count
                .checked_mul(4)
                .ok_or_else(|| DiskStackError::new("A2R: RWCP index table overflow"))?,
            "A2R: Truncated RWCP index signals",
        )?;
        let len_bytes = take_slice(chunk, &mut pos, 4, "A2R: Truncated RWCP data length")?;
        let data_len = read_u32_le(len_bytes) as usize;
        let data = take_slice(
            chunk,
            &mut pos,
            data_len,
            "A2R: Truncated RWCP capture data",
        )?;

        if !is_timing_capture(cap_type) {
            continue;
        }
        let (flux_list, total_ticks) = decode_flux_ticks(data);
        if flux_list.is_empty() {
            continue;
        }
        let mut signals = Vec::with_capacity(index_count);
        for chunk4 in idx_bytes.chunks_exact(4) {
            signals.push(read_u32_le(chunk4));
        }
        let (index_list, index_cued) = parse_rwcp_index(&signals, total_ticks)?;
        let flux = Flux::new(index_list, flux_list, sample_freq, index_cued);
        record_capture(captures, location, disk_type, flux)?;
    }
}

#[derive(Debug, Clone)]
pub struct A2rImage {
    pub version: u8,
    pub disk_type: u8,
    pub to_track: HashMap<(usize, usize), Flux>,
}

impl A2rImage {
    pub fn from_file(path: &Path) -> Result<Self> {
        let dat = std::fs::read(path)
            .map_err(|e| DiskStackError::new(format!("{}: {e}", path.display())))?;
        Self::from_bytes(&dat).map_err(|e| DiskStackError::new(format!("{}: {e}", path.display())))
    }

    pub fn from_bytes(dat: &[u8]) -> Result<Self> {
        if dat.len() < 8 {
            return Err(DiskStackError::new("truncated or corrupt a2r file"));
        }
        let version = if &dat[0..8] == A2R2_MAGIC {
            2u8
        } else if &dat[0..8] == A2R3_MAGIC {
            3u8
        } else {
            return Err(DiskStackError::new("A2R: Invalid signature"));
        };

        let mut pos = 8usize;
        let mut disk_type = if version == 2 { 1u8 } else { 0u8 };
        let mut chunks: Vec<([u8; 4], &[u8])> = Vec::new();
        while pos < dat.len() {
            let hdr = take_slice(dat, &mut pos, 8, "truncated or corrupt a2r file")?;
            let id: [u8; 4] = hdr[0..4].try_into().unwrap();
            let size = read_u32_le(&hdr[4..8]) as usize;
            let body = take_slice(dat, &mut pos, size, "truncated or corrupt a2r file")?;
            if &id == b"INFO" {
                disk_type = parse_info(body)?;
            } else {
                chunks.push((id, body));
            }
        }

        let mut captures: HashMap<(usize, usize), Vec<Flux>> = HashMap::new();
        for (id, body) in chunks {
            if version == 2 && &id == b"STRM" {
                parse_strm(body, disk_type, &mut captures)?;
            } else if version == 3 && &id == b"RWCP" {
                parse_rwcp(body, disk_type, &mut captures)?;
            }
        }

        Ok(Self {
            version,
            disk_type,
            to_track: finalize_tracks(captures),
        })
    }
}

impl FluxReader for A2rImage {
    fn get_track(&self, cyl: usize, head: usize) -> Result<Option<Flux>> {
        Ok(self.to_track.get(&(cyl, head)).cloned())
    }
}

fn push_chunk(out: &mut Vec<u8>, id: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(id);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
}

fn encode_info_chunk(disk_type: u8) -> Vec<u8> {
    let mut info = vec![0u8; 36];
    info[0] = 1;
    let creator = b"diskstack test writer";
    info[1..33].fill(b' ');
    info[1..1 + creator.len()].copy_from_slice(creator);
    info[INFO_DISK_TYPE_OFFSET] = disk_type;
    info
}

fn encode_flux_ticks(flux: &Flux, target_freq: f64) -> (Vec<u8>, Vec<u32>) {
    let factor = target_freq / flux.sample_freq;
    let mut out = Vec::with_capacity(flux.list.len());
    let mut rem = 0.0f64;
    let mut total = 0u64;
    for &x in &flux.list {
        let y = x * factor + rem;
        let mut val = y.round() as i64;
        if val <= 0 {
            continue;
        }
        rem = y - (val as f64);
        total += val as u64;
        while val >= 255 {
            out.push(0xff);
            val -= 255;
        }
        out.push(val as u8);
    }

    let mut signals = Vec::with_capacity(flux.index_list.len() + 1);
    let mut acc = 0.0f64;
    signals.push(0u32);
    for &rev_ticks in &flux.index_list {
        acc += rev_ticks * factor;
        let mark = (acc.round() as u64).min(total);
        if mark > u64::from(*signals.last().unwrap_or(&0)) {
            signals.push(mark as u32);
        }
    }
    (out, signals)
}

fn encode_location(cyl: usize, head: usize, disk_type: u8) -> usize {
    if disk_type == 1 {
        cyl * 4
    } else {
        (cyl << 1) | head
    }
}

/// Minimal A2R v2/v3 writer used by tests to generate synthetic Applesauce captures.
pub struct A2rWriter {
    disk_type: u8,
    resolution_ps: u32,
    captures: Vec<(u8, usize, Flux)>,
    extra_chunks: Vec<([u8; 4], Vec<u8>)>,
    raw_caps_v2: Vec<(u8, u8, Vec<u8>, u32)>,
    raw_caps_v3: Vec<(u8, u16, Vec<u32>, Vec<u8>)>,
}

impl A2rWriter {
    pub fn new(disk_type: u8) -> Self {
        Self {
            disk_type,
            resolution_ps: A2R3_DEFAULT_RESOLUTION_PS,
            captures: Vec::new(),
            extra_chunks: Vec::new(),
            raw_caps_v2: Vec::new(),
            raw_caps_v3: Vec::new(),
        }
    }

    pub fn with_resolution_ps(mut self, resolution_ps: u32) -> Self {
        self.resolution_ps = resolution_ps;
        self
    }

    pub fn add_unknown_chunk(&mut self, id: [u8; 4], body: Vec<u8>) {
        self.extra_chunks.push((id, body));
    }

    pub fn emit_track(&mut self, cyl: usize, head: usize, flux: &Flux) -> Result<()> {
        let cued = cue_flux(flux, None)?;
        let loc = encode_location(cyl, head, self.disk_type);
        self.captures.push((A2R_CAP_TIMING, loc, cued));
        Ok(())
    }

    pub fn emit_raw_v2(&mut self, location: u8, cap_type: u8, data: Vec<u8>, loop_ticks: u32) {
        self.raw_caps_v2
            .push((location, cap_type, data, loop_ticks));
    }

    pub fn emit_raw_v3(
        &mut self,
        location: u16,
        cap_type: u8,
        index_signals: Vec<u32>,
        data: Vec<u8>,
    ) {
        self.raw_caps_v3
            .push((cap_type, location, index_signals, data));
    }

    pub fn to_v2_bytes(&self) -> Vec<u8> {
        let mut strm = Vec::new();
        for (cap_type, loc, flux) in &self.captures {
            let (data, _) = encode_flux_ticks(flux, A2R2_SAMPLE_FREQ);
            let loop_ticks =
                (flux.ticks_per_rev() * (A2R2_SAMPLE_FREQ / flux.sample_freq)).round() as u32;
            strm.push(*loc as u8);
            strm.push(*cap_type);
            strm.extend_from_slice(&(data.len() as u32).to_le_bytes());
            strm.extend_from_slice(&loop_ticks.to_le_bytes());
            strm.extend_from_slice(&data);
        }
        for (loc, cap_type, data, loop_ticks) in &self.raw_caps_v2 {
            strm.push(*loc);
            strm.push(*cap_type);
            strm.extend_from_slice(&(data.len() as u32).to_le_bytes());
            strm.extend_from_slice(&loop_ticks.to_le_bytes());
            strm.extend_from_slice(data);
        }
        strm.push(A2R2_STRM_END);

        let mut out = Vec::new();
        out.extend_from_slice(A2R2_MAGIC);
        push_chunk(&mut out, b"INFO", &encode_info_chunk(self.disk_type));
        for (id, body) in &self.extra_chunks {
            push_chunk(&mut out, id, body);
        }
        push_chunk(&mut out, b"STRM", &strm);
        out
    }

    pub fn to_v3_bytes(&self) -> Vec<u8> {
        let eff_res = if self.resolution_ps == 0 {
            A2R3_DEFAULT_RESOLUTION_PS
        } else {
            self.resolution_ps
        };
        let freq = 1e12 / f64::from(eff_res);
        let mut rwcp = Vec::new();
        rwcp.push(1u8); // RWCP version
        rwcp.extend_from_slice(&self.resolution_ps.to_le_bytes());
        rwcp.extend_from_slice(&[0u8; 11]); // 11 reserved bytes

        for (cap_type, loc, flux) in &self.captures {
            let (data, signals) = encode_flux_ticks(flux, freq);
            rwcp.push(A2R3_RWCP_CAP);
            rwcp.push(*cap_type);
            rwcp.extend_from_slice(&(*loc as u16).to_le_bytes());
            rwcp.push(signals.len() as u8);
            for s in signals {
                rwcp.extend_from_slice(&s.to_le_bytes());
            }
            rwcp.extend_from_slice(&(data.len() as u32).to_le_bytes());
            rwcp.extend_from_slice(&data);
        }
        for (cap_type, loc, signals, data) in &self.raw_caps_v3 {
            rwcp.push(A2R3_RWCP_CAP);
            rwcp.push(*cap_type);
            rwcp.extend_from_slice(&loc.to_le_bytes());
            rwcp.push(signals.len() as u8);
            for s in signals {
                rwcp.extend_from_slice(&s.to_le_bytes());
            }
            rwcp.extend_from_slice(&(data.len() as u32).to_le_bytes());
            rwcp.extend_from_slice(data);
        }
        rwcp.push(A2R3_RWCP_END);

        let mut out = Vec::new();
        out.extend_from_slice(A2R3_MAGIC);
        push_chunk(&mut out, b"INFO", &encode_info_chunk(self.disk_type));
        for (id, body) in &self.extra_chunks {
            push_chunk(&mut out, id, body);
        }
        push_chunk(&mut out, b"RWCP", &rwcp);
        out
    }
}
