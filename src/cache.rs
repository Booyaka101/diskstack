use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use blake2::digest::consts::U16;
use blake2::{Blake2b, Digest};
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};

use crate::candidates::{Candidate, SectorKey, SourceInfo};
use crate::flux::Pll;
use crate::soft_flux::SectorFlux;

pub const DIR_NAME: &str = ".diskstack-cache";
pub const SUFFIX: &str = ".dsc";
pub const NOTE_SUFFIX: &str = ".dsn";
pub const MAGIC: &[u8; 4] = b"DSKC";
pub const FORMAT_VERSION: u16 = 3;
pub const MAX_BYTES: u64 = 512 * 1024 * 1024;

const HEADER_SIZE: usize = 10;
const RECORD_SIZE: usize = 14;
const FLUX_HEADER_SIZE: usize = 32;
const BLOCK_SIZE: usize = 1 << 20;

type Blake2b128 = Blake2b<U16>;

#[derive(Debug, Serialize, Deserialize)]
struct CacheMeta {
    path: String,
    kind: String,
    revolutions: usize,
    candidates: usize,
    good: usize,
    unexpected: Vec<[usize; 3]>,
    size: u64,
    codecs: Vec<String>,
}

pub fn settings(
    fmt_name: &str,
    pll: Option<&Pll>,
    revs: Option<usize>,
    detect_filler: bool,
) -> String {
    let pll_str = match pll {
        None => "default".to_string(),
        Some(p) => p.to_string(),
    };
    let revs_str = match revs {
        None => "all".to_string(),
        Some(r) => r.to_string(),
    };
    let filler_str = if detect_filler { "True" } else { "False" };
    format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        crate::VERSION,
        FORMAT_VERSION,
        fmt_name,
        pll_str,
        revs_str,
        filler_str
    )
}

pub fn key(paths: &[PathBuf], spec: &str) -> std::io::Result<String> {
    let mut hasher = Blake2b128::new();
    hasher.update(spec.as_bytes());
    let mut buf = vec![0u8; BLOCK_SIZE];
    for path in paths {
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        hasher.update(format!("\n{name}\n").as_bytes());
        let mut f = File::open(path)?;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    Ok(hex)
}

fn parse_records(blob: &[u8], path: &Path, codecs: &[String]) -> Option<Vec<Candidate>> {
    let mut pos = 0usize;
    let end = blob.len();
    let mut out = Vec::new();

    while pos < end {
        if pos + RECORD_SIZE > end {
            return None;
        }
        let cyl = u16::from_le_bytes([blob[pos], blob[pos + 1]]) as usize;
        let head = blob[pos + 2] as usize;
        let sec_id = u16::from_le_bytes([blob[pos + 3], blob[pos + 4]]) as usize;
        let rev = u16::from_le_bytes([blob[pos + 5], blob[pos + 6]]) as usize;
        let flags = blob[pos + 7];
        let codec_idx = blob[pos + 8] as usize;
        let mark = blob[pos + 9];
        let n_data = u16::from_le_bytes([blob[pos + 10], blob[pos + 11]]) as usize;
        let n_check = u16::from_le_bytes([blob[pos + 12], blob[pos + 13]]) as usize;
        pos += RECORD_SIZE;

        let codec = codecs.get(codec_idx)?;
        if pos + n_data + n_check > end {
            return None;
        }
        let data = blob[pos..pos + n_data].to_vec();
        pos += n_data;
        let check = blob[pos..pos + n_check].to_vec();
        pos += n_check;

        let sec_flux = if (flags & 4) != 0 {
            if pos + FLUX_HEADER_SIZE > end {
                return None;
            }
            let anchor_offset = f64::from_le_bytes(blob[pos..pos + 8].try_into().ok()?);
            let bit_length = u32::from_le_bytes(blob[pos + 8..pos + 12].try_into().ok()?) as usize;
            let clock = f64::from_le_bytes(blob[pos + 12..pos + 20].try_into().ok()?);
            let time_per_rev = f64::from_le_bytes(blob[pos + 20..pos + 28].try_into().ok()?);
            let n_deltas = u32::from_le_bytes(blob[pos + 28..pos + 32].try_into().ok()?) as usize;
            pos += FLUX_HEADER_SIZE;
            let deltas_bytes = n_deltas.checked_mul(8)?;
            if pos + deltas_bytes > end {
                return None;
            }
            let mut deltas = Vec::with_capacity(n_deltas);
            for chunk in blob[pos..pos + deltas_bytes].chunks_exact(8) {
                deltas.push(f64::from_le_bytes(chunk.try_into().ok()?));
            }
            pos += deltas_bytes;
            Some(SectorFlux {
                deltas,
                anchor_offset,
                bit_length,
                clock,
                time_per_rev,
                codec: codec.clone(),
                mark,
                id_crc_ok: (flags & 8) != 0,
            })
        } else {
            None
        };

        out.push(Candidate {
            cyl,
            head,
            sec_id,
            data,
            id_crc_ok: (flags & 1) != 0,
            data_crc_ok: (flags & 2) != 0,
            source: path.to_path_buf(),
            rev,
            codec: codec.clone(),
            check,
            mark,
            flux: sec_flux,
        });
    }

    Some(out)
}

fn parse_entry(raw: &[u8], path: &Path) -> Option<(Vec<Candidate>, SourceInfo)> {
    if raw.len() < HEADER_SIZE {
        return None;
    }
    if &raw[0..4] != MAGIC {
        return None;
    }
    let version = u16::from_le_bytes([raw[4], raw[5]]);
    if version != FORMAT_VERSION {
        return None;
    }
    let meta_len = u32::from_le_bytes([raw[6], raw[7], raw[8], raw[9]]) as usize;
    let start = HEADER_SIZE.checked_add(meta_len)?;
    if start > raw.len() {
        return None;
    }
    let meta: CacheMeta = serde_json::from_slice(&raw[HEADER_SIZE..start]).ok()?;
    let mut decoder = ZlibDecoder::new(&raw[start..]);
    let mut body = Vec::new();
    decoder.read_to_end(&mut body).ok()?;
    let cands = parse_records(&body, path, &meta.codecs)?;
    let unexpected: Vec<SectorKey> = meta
        .unexpected
        .into_iter()
        .map(|u| (u[0], u[1], u[2]))
        .collect();
    let info = SourceInfo {
        path: path.to_path_buf(),
        kind: meta.kind,
        revolutions: meta.revolutions,
        candidates: meta.candidates,
        good: meta.good,
        unexpected,
        size: meta.size,
        expected_size: 0,
        cached: true,
    };
    Some((cands, info))
}

pub fn load(directory: &Path, name: &str, path: &Path) -> Option<(Vec<Candidate>, SourceInfo)> {
    let entry = directory.join(format!("{name}{SUFFIX}"));
    let raw = fs::read(&entry).ok()?;
    let parsed = parse_entry(&raw, path)?;
    if let Ok(f) = fs::OpenOptions::new().write(true).open(&entry) {
        let _ = f.set_modified(SystemTime::now());
    }
    Some(parsed)
}

fn put(directory: &Path, filename: &str, blob: &[u8]) -> bool {
    let tmp = directory.join(format!("{filename}.{}.tmp", std::process::id()));
    let target = directory.join(filename);
    let write_res = (|| -> std::io::Result<()> {
        fs::create_dir_all(directory)?;
        fs::write(&tmp, blob)?;
        fs::rename(&tmp, &target)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    true
}

pub fn note(directory: &Path, name: &str, value: &serde_json::Value) {
    if let Ok(bytes) = serde_json::to_vec(value) {
        put(directory, &format!("{name}{NOTE_SUFFIX}"), &bytes);
    }
}

pub fn recall(directory: &Path, name: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    let text = fs::read_to_string(directory.join(format!("{name}{NOTE_SUFFIX}"))).ok()?;
    let val: serde_json::Value = serde_json::from_str(&text).ok()?;
    val.as_object().cloned()
}

pub fn store(directory: &Path, name: &str, cands: &[Candidate], info: &SourceInfo) {
    let codecs_set: BTreeSet<String> = cands.iter().map(|c| c.codec.clone()).collect();
    let codecs: Vec<String> = codecs_set.into_iter().collect();

    let mut body = Vec::new();
    for c in cands {
        let codec_idx = codecs.iter().position(|x| x == &c.codec).unwrap_or(0) as u8;
        let mut flags = u8::from(c.id_crc_ok) | (u8::from(c.data_crc_ok) << 1);
        if let Some(sf) = c.flux.as_ref() {
            flags |= 4 | (u8::from(sf.id_crc_ok) << 3);
        }
        body.extend_from_slice(&(c.cyl as u16).to_le_bytes());
        body.push(c.head as u8);
        body.extend_from_slice(&(c.sec_id as u16).to_le_bytes());
        body.extend_from_slice(&(c.rev as u16).to_le_bytes());
        body.push(flags);
        body.push(codec_idx);
        body.push(c.mark);
        body.extend_from_slice(&(c.data.len() as u16).to_le_bytes());
        body.extend_from_slice(&(c.check.len() as u16).to_le_bytes());
        body.extend_from_slice(&c.data);
        body.extend_from_slice(&c.check);
        if let Some(sf) = c.flux.as_ref() {
            body.extend_from_slice(&sf.anchor_offset.to_le_bytes());
            body.extend_from_slice(&(sf.bit_length as u32).to_le_bytes());
            body.extend_from_slice(&sf.clock.to_le_bytes());
            body.extend_from_slice(&sf.time_per_rev.to_le_bytes());
            body.extend_from_slice(&(sf.deltas.len() as u32).to_le_bytes());
            for &d in &sf.deltas {
                body.extend_from_slice(&d.to_le_bytes());
            }
        }
    }

    let meta = CacheMeta {
        path: info
            .path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        kind: info.kind.clone(),
        revolutions: info.revolutions,
        candidates: info.candidates,
        good: info.good,
        unexpected: info.unexpected.iter().map(|&(c, h, s)| [c, h, s]).collect(),
        size: info.size,
        codecs,
    };
    let Ok(meta_bytes) = serde_json::to_vec(&meta) else {
        return;
    };

    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    if enc.write_all(&body).is_err() {
        return;
    }
    let Ok(compressed) = enc.finish() else {
        return;
    };

    let mut blob = Vec::with_capacity(HEADER_SIZE + meta_bytes.len() + compressed.len());
    blob.extend_from_slice(MAGIC);
    blob.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    blob.extend_from_slice(&(meta_bytes.len() as u32).to_le_bytes());
    blob.extend_from_slice(&meta_bytes);
    blob.extend_from_slice(&compressed);

    if put(directory, &format!("{name}{SUFFIX}"), &blob) {
        prune(directory, MAX_BYTES);
    }
}

pub fn prune(directory: &Path, max_bytes: u64) {
    let Ok(read_dir) = fs::read_dir(directory) else {
        return;
    };
    let mut entries = Vec::new();
    let mut total = 0u64;
    for entry in read_dir.flatten() {
        let p = entry.path();
        let name = p
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !name.ends_with(SUFFIX) && !name.ends_with(NOTE_SUFFIX) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let size = meta.len();
        entries.push((mtime, size, p));
        total += size;
    }
    entries.sort_by_key(|&(mtime, _, _)| mtime);
    for (_, size, p) in entries {
        if total <= max_bytes {
            return;
        }
        if fs::remove_file(&p).is_ok() {
            total = total.saturating_sub(size);
        }
    }
}
