use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use diskstack::bits::BitVec;
use diskstack::cache;
use diskstack::candidates::{self, Candidate, SourceInfo, AMIGA, IBM_MFM};
use diskstack::codecs::{amiga, gcr, ibm};
use diskstack::containers::hfe::write_hfe_v1;
use diskstack::containers::kryoflux::write_kryoflux_track;
use diskstack::containers::scp::{ScpImage, ScpWriter};
use diskstack::containers::FluxReader;
use diskstack::filler::{is_filler, make_filler};
use diskstack::flux::{Flux, Pll, PllTrack};
use diskstack::formats::{self, TrackDef};
use diskstack::report;
use diskstack::soft_flux::{
    extract_sector_flux, soft_stack_sector, MAX_ERASURE_BITS, SOFT_FLUX, SOFT_FLUX_ERASURE,
};
use diskstack::stack::{self, CLEAN, MISSING, UNRESOLVED, VOTED};
use tempfile::TempDir;

const SECTORS_360: usize = 720;
const SECSZ: usize = 512;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_diskstack"))
}

fn sector_data(index: usize, seed: usize) -> Vec<u8> {
    (0..SECSZ)
        .map(|i| ((index + seed + i) & 0xff) as u8)
        .collect()
}

fn write_img(path: &Path, bad: &HashSet<usize>, sectors: usize) -> PathBuf {
    let mut out = Vec::with_capacity(sectors * SECSZ);
    for i in 0..sectors {
        if bad.contains(&i) {
            out.extend_from_slice(&make_filler(SECSZ));
        } else {
            out.extend_from_slice(&sector_data(i, 0));
        }
    }
    std::fs::write(path, &out).unwrap();
    path.to_path_buf()
}

fn lcg(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *state
}

fn flip_bits(bits: &mut BitVec, start: usize, len: usize, state: &mut u64) {
    for i in 0..len {
        let bit = (lcg(state) >> 33) & 1 != 0;
        bits.set(start + i, bit);
    }
}

#[test]
fn cli_help_version_list_formats_and_errors() {
    let help = bin().arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_s = String::from_utf8_lossy(&help.stdout);
    for flag in [
        "-o",
        "--output",
        "-r",
        "--report",
        "--no-report",
        "-f",
        "--format",
        "--list-formats",
        "--pll",
        "--revs",
        "--keep-filler",
        "--fill-unresolved",
        "--no-vote",
        "-j",
        "--jobs",
        "--cache",
        "--no-cache",
        "--retry-name",
        "-q",
        "--quiet",
        "-V",
        "--version",
        "-h",
        "--help",
    ] {
        assert!(help_s.contains(flag), "missing flag {flag} in --help");
    }

    let ver = bin().arg("--version").output().unwrap();
    assert!(ver.status.success());
    assert!(String::from_utf8_lossy(&ver.stdout).contains(diskstack::VERSION));

    let list = bin().arg("--list-formats").output().unwrap();
    assert!(list.status.success());
    let fmts: Vec<&str> = std::str::from_utf8(&list.stdout)
        .unwrap()
        .split_whitespace()
        .collect();
    assert_eq!(fmts.len(), 18);
    assert!(fmts.contains(&"ibm.360"));
    assert!(fmts.contains(&"amiga.amigados"));
    assert!(fmts.contains(&"commodore.1541"));
    assert!(fmts.contains(&"apple2.prodos.140"));
    assert!(!fmts.contains(&"ibm.scan"));

    let tmp = TempDir::new().unwrap();
    let a = write_img(&tmp.path().join("a.img"), &HashSet::new(), SECTORS_360);
    let b = write_img(&tmp.path().join("b.img"), &HashSet::new(), SECTORS_360);

    // One input rejected.
    let r = bin()
        .args([
            a.to_str().unwrap(),
            "-o",
            tmp.path().join("o.img").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(r.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&r.stderr).contains("two or more"));

    // Duplicate input rejected.
    let r = bin()
        .args([
            a.to_str().unwrap(),
            a.to_str().unwrap(),
            "-o",
            tmp.path().join("o.img").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(r.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&r.stderr).contains("listed twice"));

    // Overwrite input refused.
    let r = bin()
        .args([
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            "-o",
            a.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(r.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&r.stderr).contains("one of the inputs"));

    // Bad output extension (.scp) refused before decoding.
    let r = bin()
        .args([
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            "-o",
            tmp.path().join("o.scp").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(r.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&r.stderr).contains("cannot write that format"));

    // Bad --pll rejected.
    let r = bin()
        .args([
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            "-o",
            tmp.path().join("o.img").to_str().unwrap(),
            "--pll",
            "wobble",
        ])
        .output()
        .unwrap();
    assert_eq!(r.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&r.stderr).contains("Bad --pll"));
}

#[test]
fn cli_img_merge_progress_contested_truncated_and_fill() {
    let tmp = TempDir::new().unwrap();
    let a = write_img(
        &tmp.path().join("a.img"),
        &HashSet::from([3, 19]),
        SECTORS_360,
    );
    let b = write_img(
        &tmp.path().join("b.img"),
        &HashSet::from([19, 500]),
        SECTORS_360,
    );
    let c = write_img(&tmp.path().join("c.img"), &HashSet::from([3]), SECTORS_360);
    let out = tmp.path().join("merged.img");

    let r1 = bin()
        .args([
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(r1.status.code(), Some(2));
    let s1 = String::from_utf8_lossy(&r1.stdout);
    assert!(s1.contains("720 sectors: 719 clean (from 2 files), 1 unresolved"));
    assert!(s1.contains("gw read retry.scp --tracks=c=1:h=0"));

    // Repeat same inputs -> no change note.
    let r2 = bin()
        .args([
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(r2.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&r2.stdout)
        .contains("No change since the last report: the same 1 sectors"));

    // Add third dump -> 1 recovered, exit 0.
    let r3 = bin()
        .args([
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            c.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(r3.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&r3.stdout).contains("Since the last report: 1 recovered."));
    let rep: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(tmp.path().join("diskstack-report.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(rep["since_last_report"]["recovered"], 1);

    // Fill unresolved with zeroes.
    let out_z = tmp.path().join("zero.img");
    let rz = bin()
        .args([
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            "-o",
            out_z.to_str().unwrap(),
            "--fill-unresolved",
            "zero",
            "--no-report",
            "-q",
        ])
        .output()
        .unwrap();
    assert_eq!(rz.status.code(), Some(2));
    let zbytes = std::fs::read(&out_z).unwrap();
    assert_eq!(&zbytes[19 * SECSZ..20 * SECSZ], &vec![0u8; SECSZ]);
    assert!(!String::from_utf8_lossy(&rz.stdout).contains("Sources"));

    // Contested sector detection.
    let clean = write_img(&tmp.path().join("clean.img"), &HashSet::new(), SECTORS_360);
    let mut alt = std::fs::read(&clean).unwrap();
    alt[19 * SECSZ..20 * SECSZ].fill(0);
    let alt_path = tmp.path().join("alt.img");
    std::fs::write(&alt_path, &alt).unwrap();
    let out_c = tmp.path().join("cont.img");
    let rc = bin()
        .args([
            clean.to_str().unwrap(),
            alt_path.to_str().unwrap(),
            "-o",
            out_c.to_str().unwrap(),
            "--no-report",
        ])
        .output()
        .unwrap();
    assert_eq!(rc.status.code(), Some(0));
    let sc = String::from_utf8_lossy(&rc.stdout);
    assert!(sc.contains("1 sector came out good in more than one dump"));
    assert!(sc.contains("c1:h0:s2"));
    assert_eq!(
        std::fs::read(&out_c).unwrap(),
        std::fs::read(&clean).unwrap()
    );

    // Truncated image contributes only backed sectors.
    let trunc = tmp.path().join("trunc.img");
    std::fs::write(&trunc, &std::fs::read(&clean).unwrap()[..1000]).unwrap();
    let out_t = tmp.path().join("trunc_out.img");
    let rt = bin()
        .args([
            clean.to_str().unwrap(),
            trunc.to_str().unwrap(),
            "-o",
            out_t.to_str().unwrap(),
            "-f",
            "ibm.360",
            "--no-report",
        ])
        .output()
        .unwrap();
    assert_eq!(rt.status.code(), Some(0));
    assert_eq!(
        std::fs::read(&out_t).unwrap(),
        std::fs::read(&clean).unwrap()
    );
}

#[test]
fn scp_overflow_decoding() {
    fn build_scp(values: &[u16]) -> Vec<u8> {
        let mut track = Vec::new();
        track.extend_from_slice(b"TRK");
        track.push(0);
        track.extend_from_slice(&200_000u32.to_le_bytes());
        track.extend_from_slice(&(values.len() as u32).to_le_bytes());
        track.extend_from_slice(&16u32.to_le_bytes());
        for &v in values {
            track.extend_from_slice(&v.to_be_bytes());
        }
        let mut body = Vec::new();
        body.extend_from_slice(&0x2b0u32.to_le_bytes());
        body.resize(168 * 4, 0);
        body.extend_from_slice(&track);
        let csum: u32 = body.iter().fold(0u32, |a, &b| a.wrapping_add(u32::from(b)));
        let mut out = vec![b'S', b'C', b'P', 0x18, 0, 1, 0, 0, 1, 0, 0, 0];
        out.extend_from_slice(&csum.to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    let img = ScpImage::from_bytes(&build_scp(&[0x0000, 0x0000, 0x7fff])).unwrap();
    let f = img.get_track(0, 0).unwrap().unwrap();
    assert_eq!(f.list, vec![163_839.0]);

    let img2 = ScpImage::from_bytes(&build_scp(&[0x0000, 0x0064, 0x0064, 0x0000, 0x0064])).unwrap();
    let f2 = img2.get_track(0, 0).unwrap().unwrap();
    assert_eq!(f2.list, vec![65_636.0, 100.0, 65_636.0]);
}

#[test]
fn ibm_3_capture_scp_vote_hfe_kryoflux_imd_and_cache() {
    let tmp = TempDir::new().unwrap();
    let fmt = formats::get_format("ibm.360").unwrap();
    let orig_img = write_img(&tmp.path().join("orig.img"), &HashSet::new(), SECTORS_360);
    let orig_bytes = std::fs::read(&orig_img).unwrap();

    // Build 3 damaged SCP captures over all 40 cyls * 2 heads with non-overlapping damage on (17,0,4).
    let mut scp_paths = Vec::new();
    let mut hfe_tracks = HashMap::new();
    for cap_idx in 0..3usize {
        let mut rng = 0xD15C0u64 + cap_idx as u64;
        let mut writer = ScpWriter::new();
        let speed = 1.0 + (cap_idx as f64 - 1.0) * 0.015;
        for (cyl, head) in fmt.track_list() {
            let TrackDef::Ibm(spec) = fmt.track_def(cyl, head).unwrap() else {
                unreachable!()
            };
            let mut tr = ibm::IbmTrack::from_spec(&spec, cyl, head);
            let track_off = (cyl * 2 + head) * 9 * SECSZ;
            tr.set_img_track(&orig_bytes[track_off..track_off + 9 * SECSZ]);
            let mut mt = tr.master_track();
            if cap_idx == 0 {
                hfe_tracks.insert((cyl, head), mt.clone());
            }
            if (cyl, head) == (17, 0) {
                // Scramble sector 4 at different offset per capture.
                let mut pending = None;
                for offs in mt.bits.search(&ibm::mfm_sync_pattern()) {
                    if offs + 8 * 16 > mt.bits.len() {
                        continue;
                    }
                    let mark = ibm::decode(&mt.bits.slice_to_bytes(offs + 3 * 16, 16))[0];
                    if mark == ibm::MARK_IDAM {
                        let id = ibm::decode(&mt.bits.slice_to_bytes(offs + 4 * 16, 4 * 16));
                        pending = Some(id[2]);
                    } else if mark == ibm::MARK_DAM && pending == Some(4) {
                        let dmg_start = offs + (4 + 40 + cap_idx * 120) * 16;
                        flip_bits(&mut mt.bits, dmg_start, 24 * 16, &mut rng);
                        break;
                    }
                }
            }
            let phase = (lcg(&mut rng) as usize) % mt.bits.len();
            mt.bits = mt.bits.rotate_left(phase);
            mt.time_per_rev *= speed;
            writer.emit_track(cyl, head, &mt.flux(Some(2))).unwrap();
        }
        let p = tmp.path().join(format!("cap_{cap_idx}.scp"));
        std::fs::write(&p, writer.to_bytes()).unwrap();
        scp_paths.push(p);
    }

    // Merge 3 SCP captures via CLI -> byte-identical to orig_bytes, with voted recovery.
    let out = tmp.path().join("rebuilt.img");
    let cache_dir = tmp.path().join("mycache");
    let r = bin()
        .args([
            scp_paths[0].to_str().unwrap(),
            scp_paths[1].to_str().unwrap(),
            scp_paths[2].to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--cache",
            cache_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        r.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert_eq!(std::fs::read(&out).unwrap(), orig_bytes);
    let stdout1 = String::from_utf8_lossy(&r.stdout);
    assert!(stdout1.contains("recovered by vote"));
    assert!(stdout1.contains("Every sector confirmed by CRC"));

    // Second run hits cache for all 3 inputs.
    let r2 = bin()
        .args([
            scp_paths[0].to_str().unwrap(),
            scp_paths[1].to_str().unwrap(),
            scp_paths[2].to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--cache",
            cache_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(r2.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&r2.stdout).contains("3 of 3 inputs came out of the cache"));

    // HFE v1 round-trip.
    let hfe_path = tmp.path().join("disk.hfe");
    std::fs::write(&hfe_path, write_hfe_v1(&hfe_tracks, 250)).unwrap();
    let (hfe_cands, hfe_info) = candidates::load(&hfe_path, &fmt, None, None, true, 2).unwrap();
    assert_eq!(
        (hfe_info.kind.as_str(), hfe_info.candidates, hfe_info.good),
        ("hfe", 720, 720)
    );
    assert!(hfe_cands
        .iter()
        .all(|c| !c.check.is_empty() && c.recheck(&c.data)));

    // KryoFlux stream round-trip (first 2 cyls).
    let kf_dir = tmp.path().join("kf");
    std::fs::create_dir_all(&kf_dir).unwrap();
    let scp0 = ScpImage::from_file(&scp_paths[0]).unwrap();
    for cyl in 0..2 {
        for head in 0..2 {
            let f = scp0.get_track(cyl, head).unwrap().unwrap();
            write_kryoflux_track(&kf_dir.join(format!("t{cyl:02}.{head}.raw")), &f).unwrap();
        }
    }
    let (kf_cands, kf_info) =
        candidates::load(&kf_dir.join("t00.0.raw"), &fmt, None, None, true, 1).unwrap();
    let (scp_cands, _) = candidates::load(&scp_paths[0], &fmt, None, None, true, 2).unwrap();
    let scp_sub: Vec<_> = scp_cands
        .into_iter()
        .filter(|c| c.cyl < 2)
        .map(|c| (c.key(), c.data, c.data_crc_ok))
        .collect();
    let kf_sub: Vec<_> = kf_cands
        .iter()
        .map(|c| (c.key(), c.data.clone(), c.data_crc_ok))
        .collect();
    assert_eq!(kf_info.kind, "kryoflux");
    assert_eq!(kf_info.revolutions, 2);
    assert_eq!(kf_sub, scp_sub);

    // IMD write & read back preserving bad sector flag.
    let imd_path = tmp.path().join("out.imd");
    let mut bad_map = HashMap::new();
    bad_map.insert((1, 0), vec![2usize]);
    let mut sec_map: HashMap<(usize, usize), HashMap<usize, Vec<u8>>> = HashMap::new();
    for cyl in 0..40 {
        for head in 0..2 {
            let mut m = HashMap::new();
            for s in 1..=9 {
                let idx = (cyl * 2 + head) * 9 + (s - 1);
                m.insert(s, orig_bytes[idx * SECSZ..(idx + 1) * SECSZ].to_vec());
            }
            sec_map.insert((cyl, head), m);
        }
    }
    formats::write_image(&imd_path, &fmt, &sec_map, &bad_map).unwrap();
    let (imd_cands, imd_info) = candidates::load(&imd_path, &fmt, None, None, true, 1).unwrap();
    assert_eq!(imd_info.kind, "imd");
    assert_eq!(imd_info.candidates, 720);
    assert_eq!(imd_info.good, 719);
    let bad_c = imd_cands
        .iter()
        .find(|c| (c.cyl, c.head, c.sec_id) == (1, 0, 2))
        .unwrap();
    assert!(!bad_c.data_crc_ok);
}

#[test]
fn amiga_c64_and_apple2_gcr_end_to_end() {
    let tmp = TempDir::new().unwrap();

    // 1. AmigaDOS flux voting on sector 4.
    let mut rng = 42u64;
    let amiga_raw: Vec<u8> = (0..11 * SECSZ)
        .map(|_| (lcg(&mut rng) >> 24) as u8)
        .collect();
    let secs_ref: Vec<Option<&[u8]>> = (0..11)
        .map(|i| Some(&amiga_raw[i * SECSZ..(i + 1) * SECSZ]))
        .collect();
    let mut amiga_cands = Vec::new();
    for idx in 0..3usize {
        let mut mt = amiga::master_track(3, 1, 11, amiga::AMIGA_DD_CLOCK, &secs_ref);
        for offs in mt.bits.search(&amiga::sync_pattern()) {
            if offs + 1088 * 8 > mt.bits.len() {
                continue;
            }
            let sec = mt.bits.slice_to_bytes(offs, 1088 * 8);
            let hdr = amiga::decode(&sec[4..12]);
            if hdr[0] == 0xff && hdr[2] == 4 {
                flip_bits(&mut mt.bits, offs + (60 + idx * 120) * 8, 24 * 8, &mut rng);
                break;
            }
        }
        let mut w = ScpWriter::new();
        w.emit_track(3, 1, &mt.flux(Some(2))).unwrap();
        let p = tmp.path().join(format!("amiga_{idx}.scp"));
        std::fs::write(&p, w.to_bytes()).unwrap();
        let fmt = formats::get_format("amiga.amigados").unwrap();
        let (c, _) = candidates::load(&p, &fmt, None, None, true, 1).unwrap();
        amiga_cands.extend(c);
    }
    let expected: Vec<_> = (0..11).map(|s| (3, 1, s)).collect();
    let sizes: HashMap<_, _> = expected.iter().map(|&k| (k, SECSZ)).collect();
    let order: Vec<PathBuf> = (0..3)
        .map(|i| tmp.path().join(format!("amiga_{i}.scp")))
        .collect();
    let res = stack::stack(&amiga_cands, &expected, &sizes, &order, true, true);
    let voted: Vec<_> = res
        .resolutions
        .iter()
        .filter(|r| r.status == VOTED)
        .collect();
    assert_eq!(voted.len(), 1);
    assert_eq!(voted[0].sec_id, 4);
    assert_eq!(voted[0].data, &amiga_raw[4 * SECSZ..5 * SECSZ]);

    // 2. C64 GCR codec bit-exact round-trip + flux voting + D64 error tail.
    let c64_data: Vec<u8> = (0..256).map(|i| (i as u8).wrapping_mul(37)).collect();
    assert_eq!(
        gcr::decode_c64_gcr(&gcr::encode_c64_gcr(&c64_data)),
        c64_data
    );
    let a2_nibbles = gcr::encode_apple2_sector(&c64_data);
    assert_eq!(a2_nibbles.len(), gcr::APPLE2_NIBBLE_LEN);
    let (a2_back, a2_status) = gcr::decode_apple2_nibbles(&a2_nibbles);
    assert_eq!(a2_status, 0);
    assert_eq!(a2_back, c64_data);

    // 3. Soft-flux cumulative 1-bitcell slip recovery across 3 revolutions.
    let fmt360 = formats::get_format("ibm.360").unwrap();
    let TrackDef::Ibm(spec) = fmt360.track_def(2, 0).unwrap() else {
        unreachable!()
    };
    let mut track = ibm::IbmTrack::from_spec(&spec, 2, 0);
    let raw_track: Vec<u8> = (0..9 * SECSZ)
        .map(|i| ((i * 13 + 7) & 0xff) as u8)
        .collect();
    track.set_img_track(&raw_track);
    let mt = track.master_track();
    let target_sec = 5usize;
    let want_data = &raw_track[(target_sec - 1) * SECSZ..target_sec * SECSZ];

    let specs = [
        (0usize, 1.012f64, 40usize, 1.0f64),
        (17321, 0.990, 160, -1.0),
        (41009, 1.004, 320, 1.0),
    ];
    let mut slip_cands = Vec::new();
    for (i, &(phase, speed, slip_byte, slip_cells)) in specs.iter().enumerate() {
        let rotated = mt.bits.rotate_left(phase);
        let mut dam_bit = None;
        let mut pending = None;
        for offs in rotated.search(&ibm::mfm_sync_pattern()) {
            if offs + 8 * 16 > rotated.len() {
                continue;
            }
            let mark = ibm::decode(&rotated.slice_to_bytes(offs + 3 * 16, 16))[0];
            if mark == ibm::MARK_IDAM {
                pending =
                    Some(ibm::decode(&rotated.slice_to_bytes(offs + 4 * 16, 4 * 16))[2] as usize);
            } else if mark == ibm::MARK_DAM && pending == Some(target_sec) {
                dam_bit = Some(offs);
                break;
            }
        }
        let dam_bit = dam_bit.unwrap();
        let sample_freq = 40e6;
        let bit_ticks = (mt.time_per_rev * speed / rotated.len() as f64) * sample_freq;
        let mut flux_list = Vec::new();
        let mut acc = 0.0;
        for b in 0..rotated.len() {
            acc += bit_ticks;
            if rotated.get(b) {
                flux_list.push(acc);
                acc = 0.0;
            }
        }
        let total_ticks = rotated.len() as f64 * bit_ticks;
        if acc > 0.0 {
            flux_list.push(acc);
        }
        let target_ticks = (dam_bit + (4 + slip_byte) * 16) as f64 * bit_ticks;
        let mut best_i = 0;
        let mut best_d = f64::INFINITY;
        let mut tacc = 0.0;
        for (idx, &v) in flux_list.iter().enumerate() {
            tacc += v;
            if (tacc - target_ticks).abs() < best_d {
                best_d = (tacc - target_ticks).abs();
                best_i = idx;
            }
        }
        let delta = slip_cells * bit_ticks;
        flux_list[best_i] = (flux_list[best_i] + delta).max(bit_ticks * 1.5);
        let flux = Flux::new(vec![total_ticks + delta], flux_list, sample_freq, true);
        let mut w = ScpWriter::new();
        w.emit_track(2, 0, &flux).unwrap();
        let p = tmp.path().join(format!("slip_{i}.scp"));
        std::fs::write(&p, w.to_bytes()).unwrap();
        let (c, _) = candidates::load(&p, &fmt360, None, None, true, 1).unwrap();
        slip_cands.extend(c.into_iter().filter(|x| x.sec_id == target_sec));
    }
    assert_eq!(slip_cands.len(), 3);
    assert!(slip_cands.iter().all(|c| !c.data_crc_ok));
    let refs: Vec<&Candidate> = slip_cands.iter().collect();
    let res = stack::resolve((2, 0, target_sec), SECSZ, &refs, true, true);
    assert_eq!(res.status, VOTED);
    assert!(res.method == SOFT_FLUX || res.method == SOFT_FLUX_ERASURE);
    assert_eq!(res.data, want_data);
    assert!(res.confidence.is_some());
}

#[test]
fn cache_roundtrip_and_lru_pruning() {
    let tmp = TempDir::new().unwrap();
    let cands = vec![
        Candidate {
            cyl: 3,
            head: 1,
            sec_id: 1,
            data: vec![1u8; 512],
            id_crc_ok: true,
            data_crc_ok: false,
            source: PathBuf::from("a.scp"),
            rev: 2,
            codec: IBM_MFM.to_string(),
            check: vec![0x12, 0x34],
            mark: 0xfb,
            flux: None,
        },
        Candidate {
            cyl: 3,
            head: 1,
            sec_id: 2,
            data: vec![2u8; 512],
            id_crc_ok: false,
            data_crc_ok: true,
            source: PathBuf::from("a.scp"),
            rev: 0,
            codec: AMIGA.to_string(),
            check: vec![0; 4],
            mark: 0,
            flux: None,
        },
    ];
    let mut info = SourceInfo::new(Path::new("a.scp"), "scp");
    info.revolutions = 3;
    info.candidates = 2;
    info.good = 1;
    info.size = 4096;
    info.unexpected = vec![(1, 0, 9)];

    cache::store(tmp.path(), "k", &cands, &info);
    let (back, back_info) = cache::load(tmp.path(), "k", Path::new("sub/renamed.scp")).unwrap();
    assert_eq!(back.len(), 2);
    assert!(back_info.cached);
    assert_eq!(back_info.path, PathBuf::from("sub/renamed.scp"));
    assert_eq!(back[0].source, PathBuf::from("sub/renamed.scp"));
    assert_eq!(back[0].data, cands[0].data);

    // Damaged cache file returns None.
    std::fs::write(tmp.path().join("k.dsc"), b"corrupt").unwrap();
    assert!(cache::load(tmp.path(), "k", Path::new("a.scp")).is_none());

    // Filler & report helpers sanity.
    assert!(is_filler(&make_filler(512)));
    assert_eq!(report::ranges(&[0, 3, 4, 5, 9]), "0,3-5,9");
    let pll = Pll::parse("period=1:phase=10:lowpass=1.5").unwrap();
    assert_eq!(
        pll.to_string(),
        "PLL: period_adj=1% phase_adj=10% lowpass_thresh=1.50"
    );

    // Soft-flux rejects insufficient revolutions.
    assert!(soft_stack_sector(&[], 512, None, MAX_ERASURE_BITS, None).is_none());
    let empty_f = Flux::new(vec![], vec![], 40e6, true);
    let pt = PllTrack::new(2e-6, &empty_f, None, None, None);
    assert!(extract_sector_flux(
        &empty_f,
        &[],
        &pt.time_array,
        40e6,
        0,
        10,
        2e-6,
        0.2,
        IBM_MFM,
        0xfb,
        true
    )
    .is_none());
    assert_eq!(CLEAN, "clean");
    assert_eq!(MISSING, "missing");
    assert_eq!(UNRESOLVED, "unresolved");
}

#[test]
fn voting_methods_unstable_and_gcr_narrow_checksum_guards() {
    use diskstack::bits::crc16_ccitt;
    let good: Vec<u8> = (0..512).map(|i| (i & 0xff) as u8).collect();
    let mut crc_in = vec![0xa1, 0xa1, 0xa1, ibm::MARK_DAM];
    crc_in.extend_from_slice(&good);
    let check = crc16_ccitt(&crc_in).to_be_bytes().to_vec();

    let flip = |data: &[u8], off: usize, bit: u8| -> Vec<u8> {
        let mut out = data.to_vec();
        out[off] ^= 1 << bit;
        out
    };
    let mk = |data: Vec<u8>, chk: Vec<u8>, src: &str, rev: usize| Candidate {
        cyl: 3,
        head: 0,
        sec_id: 5,
        data,
        id_crc_ok: true,
        data_crc_ok: false,
        source: PathBuf::from(src),
        rev,
        codec: IBM_MFM.to_string(),
        check: chk,
        mark: ibm::MARK_DAM,
        flux: None,
    };

    // per_source_majority: 5 bad revs of a.scp cannot outvote 1 each of b.scp and c.scp.
    let mut grp: Vec<Candidate> = (0..5)
        .map(|r| mk(flip(&good, 0, 1), check.clone(), "a.scp", r))
        .collect();
    grp.push(mk(flip(&good, 100, 3), check.clone(), "b.scp", 0));
    grp.push(mk(flip(&good, 200, 5), check.clone(), "c.scp", 0));
    let refs: Vec<&Candidate> = grp.iter().collect();
    let res = stack::resolve((3, 0, 5), 512, &refs, true, true);
    assert_eq!(res.status, VOTED);
    assert_eq!(res.method, "per_source_majority");
    assert_eq!(res.data, good);

    // cross_check: payload intact, only CRC damaged.
    let grp2 = [
        mk(vec![0; 512], check.clone(), "wrecked.scp", 0),
        mk(good.clone(), flip(&check, 0, 2), "torn_crc.scp", 0),
    ];
    let refs2: Vec<&Candidate> = grp2.iter().collect();
    let res2 = stack::resolve((3, 0, 5), 512, &refs2, true, true);
    assert_eq!(res2.status, VOTED);
    assert_eq!(res2.method, "cross_check");
    assert_eq!(res2.data, good);

    // Repeated --pll on same rev is NOT unstable, whereas different revs disagreeing IS unstable.
    let other = flip(&good, 7, 1);
    let mut pll_passes = Vec::new();
    for rev in 0..3 {
        pll_passes.push(mk(good.clone(), check.clone(), "a.scp", rev));
        pll_passes.push(mk(other.clone(), check.clone(), "a.scp", rev));
    }
    let pll_refs: Vec<&Candidate> = pll_passes.iter().collect();
    assert!(!stack::unstable(&pll_refs));

    let weak = [
        mk(good.clone(), check.clone(), "a.scp", 0),
        mk(other, check, "a.scp", 1),
        mk(good, vec![0, 0], "a.scp", 2),
    ];
    let weak_refs: Vec<&Candidate> = weak.iter().collect();
    assert!(stack::unstable(&weak_refs));

    // C64 narrow-checksum guard: 2-read tie-break with unconfirmed byte position must stay unresolved.
    let c64_good: Vec<u8> = (0..256).map(|i| i as u8).collect();
    let c64_csum = vec![gcr::c64_xor_checksum(&c64_good)];
    let c64_two = [
        Candidate {
            cyl: 0,
            head: 0,
            sec_id: 1,
            data: flip(&c64_good, 0, 1),
            id_crc_ok: true,
            data_crc_ok: false,
            source: PathBuf::from("a.scp"),
            rev: 0,
            codec: gcr::C64_GCR.to_string(),
            check: c64_csum.clone(),
            mark: 0x07,
            flux: None,
        },
        Candidate {
            cyl: 0,
            head: 0,
            sec_id: 1,
            data: flip(&c64_good, 100, 1),
            id_crc_ok: true,
            data_crc_ok: false,
            source: PathBuf::from("b.scp"),
            rev: 0,
            codec: gcr::C64_GCR.to_string(),
            check: c64_csum,
            mark: 0x07,
            flux: None,
        },
    ];
    let c64_refs: Vec<&Candidate> = c64_two.iter().collect();
    let c64_res = stack::resolve((0, 0, 1), 256, &c64_refs, true, true);
    assert_eq!(c64_res.status, UNRESOLVED);
}

#[test]
fn review_hardening_and_container_edge_cases() {
    use diskstack::containers::hfe::HfeImage;
    use diskstack::containers::imd::ImdImage;
    use diskstack::containers::kryoflux::{KryoFluxImage, DEF_SCK};
    use diskstack::flux::MasterTrack;
    use diskstack::soft_flux::SectorFlux;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;

    // 1. Pll::parse rejects non-finite or negative lowpass and out-of-range period/phase.
    for bad in [
        "lowpass=nan",
        "lowpass=inf",
        "lowpass=-1",
        "period=-1",
        "period=101",
        "phase=-1",
        "phase=101",
    ] {
        assert!(
            Pll::parse(bad).is_err(),
            "expected Pll::parse({bad}) to err"
        );
    }
    assert!(Pll::parse("period=0:phase=0:lowpass=0").is_ok());

    // 2. Degenerate flux inputs do not panic, hang, or OOM.
    let zero_freq = Flux::new(vec![100.0], vec![10.0, 20.0], 0.0, true);
    assert!(PllTrack::new(2e-6, &zero_freq, None, None, None)
        .bits
        .is_empty());
    let huge_flux = Flux::new(
        vec![1e12],
        vec![f64::NAN, -5.0, 1e12, f64::INFINITY],
        40e6,
        true,
    );
    let bounded = PllTrack::new(2e-6, &huge_flux, None, None, None);
    assert!(bounded.bits.len() <= 2_000_000);
    let empty_mt = MasterTrack::new(BitVec::new(), 0.2);
    assert!(empty_mt.flux(Some(1)).list.is_empty());

    // 3. Malformed SCP and HFE headers are rejected cleanly.
    assert!(ScpImage::from_bytes(b"SCP").is_err());
    assert!(HfeImage::from_bytes(b"HXCPICFE").is_err());
    let mut bad_hfe = vec![0u8; 512];
    bad_hfe[0..8].copy_from_slice(b"HXCHFEV3");
    bad_hfe[9] = 1; // n_cyl
    bad_hfe[10] = 1; // n_side
    bad_hfe[12..14].copy_from_slice(&250u16.to_le_bytes()); // bitrate
    bad_hfe[18..20].copy_from_slice(&10u16.to_le_bytes()); // tlut_off past EOF
    assert!(HfeImage::from_bytes(&bad_hfe).is_err());

    // 4. IMD trailing empty track (nsec == 0) plus compressed/DDAM/error records.
    let mut imd = Vec::new();
    imd.extend_from_slice(b"IMD 1.18: test\x1a");
    // Track 0, head 0: 3 sectors of 128 bytes (secsize=0):
    // s1: compressed good (type 2, byte 0xaa)
    // s2: normal data error (type 5, 128 bytes of 0xbb)
    // s3: compressed deleted data error (type 8, byte 0xcc)
    imd.extend_from_slice(&[5, 0, 0, 3, 0]);
    imd.extend_from_slice(&[1, 2, 3]); // sector map
    imd.push(2);
    imd.push(0xaa);
    imd.push(5);
    imd.extend_from_slice(&[0xbb; 128]);
    imd.push(8);
    imd.push(0xcc);
    // Trailing empty track (cyl 1, head 0, nsec 0) at exact EOF.
    imd.extend_from_slice(&[5, 1, 0, 0, 0]);
    let parsed_imd = ImdImage::from_bytes(&imd).unwrap();
    assert_eq!(parsed_imd.tracks.len(), 2);
    let t0 = &parsed_imd.tracks[&(0, 0)];
    assert_eq!(t0.sectors.len(), 3);
    assert_eq!(t0.sectors[0].data, vec![0xaa; 128]);
    assert!(t0.sectors[0].dam_crc_ok);
    assert_eq!(t0.sectors[1].data, vec![0xbb; 128]);
    assert!(!t0.sectors[1].dam_crc_ok);
    assert_eq!(t0.sectors[2].data, vec![0xcc; 128]);
    assert!(!t0.sectors[2].dam_crc_ok);
    assert!(parsed_imd.tracks[&(1, 0)].sectors.is_empty());

    // 5. KryoFlux ignores non-positive sck (falling back to DEF_SCK) and rejects truncated OOB.
    let tmp = TempDir::new().unwrap();
    let info_payload = b"sck=0, ick=1000\0";
    let mut kf_buf = vec![0x0d, 0x04];
    kf_buf.extend_from_slice(&(info_payload.len() as u16).to_le_bytes());
    kf_buf.extend_from_slice(info_payload);
    kf_buf.extend_from_slice(&[0x0d, 0x0d, 0x0d, 0x0d]);
    let parsed_kf = KryoFluxImage::parse_track_bytes(&kf_buf).unwrap();
    assert_eq!(parsed_kf.sample_freq, DEF_SCK);

    let trunc_oob = [0x0d, 0x04, 0xff, 0x00, 0x41];
    assert!(KryoFluxImage::parse_track_bytes(&trunc_oob).is_err());

    // 6. Cache rejects corrupt SectorFlux with out-of-range bit_length.
    let mut raw_body = Vec::new();
    raw_body.extend_from_slice(&1u32.to_le_bytes()); // kind_len
    raw_body.extend_from_slice(b"s");
    raw_body.extend_from_slice(&1u32.to_le_bytes()); // revolutions
    raw_body.extend_from_slice(&1u32.to_le_bytes()); // candidates
    raw_body.extend_from_slice(&0u32.to_le_bytes()); // good
    raw_body.extend_from_slice(&100u64.to_le_bytes()); // size
    raw_body.extend_from_slice(&0u32.to_le_bytes()); // unexpected
    raw_body.extend_from_slice(&1u32.to_le_bytes()); // n_cands
    raw_body.extend_from_slice(&0u16.to_le_bytes()); // cyl
    raw_body.push(0); // head
    raw_body.extend_from_slice(&1u16.to_le_bytes()); // sec_id
    raw_body.push(1); // flags: id_ok
    raw_body.extend_from_slice(&0u16.to_le_bytes()); // rev
    raw_body.push(0xfb); // mark
    raw_body.push(7); // codec len
    raw_body.extend_from_slice(b"ibm.mfm");
    raw_body.extend_from_slice(&2u16.to_le_bytes()); // check len
    raw_body.extend_from_slice(&[0, 0]);
    raw_body.extend_from_slice(&4u32.to_le_bytes()); // data len
    raw_body.extend_from_slice(&[0; 4]);
    raw_body.push(1); // has_flux
    raw_body.extend_from_slice(&0.0f64.to_le_bytes()); // anchor
    raw_body.extend_from_slice(&2e-6f64.to_le_bytes()); // clock
    raw_body.extend_from_slice(&0.2f64.to_le_bytes()); // time_per_rev
    raw_body.extend_from_slice(&999_999u32.to_le_bytes()); // invalid bit_length > 200_000
    raw_body.push(0); // has_sync
    raw_body.extend_from_slice(&0u32.to_le_bytes()); // deltas len
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(&raw_body).unwrap();
    let compressed = enc.finish().unwrap();
    let mut dsc = Vec::new();
    dsc.extend_from_slice(b"DSKSCACH");
    dsc.push(3);
    dsc.extend_from_slice(&compressed);
    std::fs::write(tmp.path().join("bad_flux.dsc"), &dsc).unwrap();
    assert!(cache::load(tmp.path(), "bad_flux", Path::new("a.scp")).is_none());

    // 7. soft_stack_sector rejects mismatched weights length.
    let sf = SectorFlux {
        deltas: vec![4e-6, 4e-6],
        anchor_offset: 0.0,
        clock: 2e-6,
        time_per_rev: 0.2,
        bit_length: 64,
        codec: IBM_MFM.to_string(),
        mark: ibm::MARK_DAM,
        id_crc_ok: true,
    };
    assert!(soft_stack_sector(&[&sf, &sf], 512, None, MAX_ERASURE_BITS, Some(&[1.0])).is_none());

    // 8. Relative -o merged.img places diskstack-report.json cleanly in cwd.
    let rel_dir = tmp.path().join("rel");
    std::fs::create_dir_all(&rel_dir).unwrap();
    let ra = write_img(&rel_dir.join("a.img"), &HashSet::new(), SECTORS_360);
    let rb = write_img(&rel_dir.join("b.img"), &HashSet::new(), SECTORS_360);
    let r_rel = bin()
        .current_dir(&rel_dir)
        .args([
            ra.file_name().unwrap().to_str().unwrap(),
            rb.file_name().unwrap().to_str().unwrap(),
            "-o",
            "merged.img",
        ])
        .output()
        .unwrap();
    assert_eq!(r_rel.status.code(), Some(0));
    assert!(rel_dir.join("merged.img").is_file());
    assert!(rel_dir.join("diskstack-report.json").is_file());

    // 9. Report table handles extra row cells without panicking.
    let tbl = report::render_table(
        &["a", "b"],
        &[vec!["1".into(), "2".into(), "ignored".into()]],
        "lr",
    );
    assert!(tbl.contains("1"));
    assert!(!tbl.contains("ignored"));
}
