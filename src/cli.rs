use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use clap::{Parser, ValueEnum};

use crate::cache;
use crate::candidates::{self, Candidate, SourceInfo};
use crate::error::{DiskStackError, Result};
use crate::filler::make_filler;
use crate::flux::Pll;
use crate::formats::{self, is_flat_kind, is_flux, is_flux_kind, DiskFormat};
use crate::report;
use crate::stack::{self, StackResult, MISSING, UNRESOLVED};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FillChoice {
    Best,
    Filler,
    Zero,
}

#[derive(Debug, Parser)]
#[command(
    name = "diskstack",
    version = crate::VERSION,
    disable_version_flag = true,
    about = "Merge several dumps of one floppy disk into the best possible image.",
    long_about = "Merge several dumps of one floppy disk into the best possible image.\n\n\
INPUTS are two or more files of the same disk, any mix of flux captures\n\
(.scp, .raw, .hfe, .a2r) and decoded sector images (.img, .ima, .st, .adf,\n\
.imd, .d64, .d71, .do, .po, .dsk):\n\n    \
diskstack disk_a.scp disk_b.scp disk_c.img -o merged.img"
)]
pub struct Cli {
    /// Two or more dump files of the same disk.
    #[arg(value_name = "INPUTS")]
    pub inputs: Vec<PathBuf>,

    /// Merged sector image to write (.img, .ima, .st, .adf, .imd, .d64, .d71, .do, .po, .dsk).
    #[arg(short = 'o', long = "output", value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// JSON report path [default: diskstack-report.json beside the output].
    #[arg(short = 'r', long = "report", value_name = "PATH")]
    pub report: Option<PathBuf>,

    /// Do not write the JSON report.
    #[arg(long = "no-report")]
    pub no_report: bool,

    /// Disk format, e.g. ibm.720, amiga.amigados, commodore.1541, or apple2.appledos.140.
    /// Detected from the inputs when not given.
    #[arg(short = 'f', long = "format", value_name = "TEXT")]
    pub format: Option<String>,

    /// Print the disk formats diskstack understands and exit.
    #[arg(long = "list-formats")]
    pub list_formats: bool,

    /// Flux PLL settings, e.g. period=5:phase=60:lowpass=1.5. Repeat to decode each capture
    /// several ways and let the results compete.
    #[arg(long = "pll", value_name = "SPEC")]
    pub pll: Vec<String>,

    /// Use only the first N revolutions of each flux capture [default: all of them].
    #[arg(long = "revs", value_name = "N", value_parser = parse_positive_usize)]
    pub revs: Option<usize>,

    /// Trust sectors written as '-=[BAD SECTOR]=-' filler instead of treating them as failed reads.
    #[arg(long = "keep-filler")]
    pub keep_filler: bool,

    /// What to write for a sector no input confirmed: its best guess, bad-sector filler, or zeroes.
    #[arg(long = "fill-unresolved", value_enum, default_value_t = FillChoice::Best)]
    pub fill_unresolved: FillChoice,

    /// Skip the byte-wise majority vote; keep only sectors whose own CRC passes.
    #[arg(long = "no-vote")]
    pub no_vote: bool,

    /// Append the VICE 1541/1571 error-byte table to .d64 or .d71 output images
    /// (0x01 OK, 0x05 unresolved, 0x02 missing).
    #[arg(long = "d64-errors")]
    pub d64_errors: bool,

    /// Worker threads for decoding flux [default: one per core, up to 8].
    #[arg(short = 'j', long = "jobs", value_name = "N", default_value_t = 0)]
    pub jobs: usize,

    /// Where to keep decoded flux between runs [default: .diskstack-cache beside the output].
    #[arg(long = "cache", value_name = "DIR")]
    pub cache: Option<PathBuf>,

    /// Decode every flux capture again instead of reusing the decode a previous run stored.
    #[arg(long = "no-cache")]
    pub no_cache: bool,

    /// Filename used in the printed gw read command.
    #[arg(long = "retry-name", value_name = "NAME", default_value = "retry.scp")]
    pub retry_name: String,

    /// Print the summary and the re-read command, no tables.
    #[arg(short = 'q', long = "quiet")]
    pub quiet: bool,

    /// Show the version and exit.
    #[arg(short = 'V', long = "version")]
    pub version: bool,
}

fn parse_positive_usize(s: &str) -> std::result::Result<usize, String> {
    let n: usize = s
        .parse()
        .map_err(|_| format!("'{s}' is not a valid integer"))?;
    if n < 1 {
        return Err(format!("{n} is not in the range x>=1."));
    }
    Ok(n)
}

struct DecodeOpts<'a> {
    fmt: &'a DiskFormat,
    fmt_name: &'a str,
    plls: Vec<Option<Pll>>,
    revs: Option<usize>,
    detect_filler: bool,
    jobs: usize,
    cache_dir: Option<PathBuf>,
}

fn output_ext(path: &Path) -> String {
    path.extension()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if let (Some(parent), Some(name)) = (out.parent(), out.file_name()) {
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            return canon_parent.join(name);
        }
    }
    out
}

fn parse_plls(specs: &[String]) -> Result<Vec<Option<Pll>>> {
    if specs.is_empty() {
        return Ok(vec![None]);
    }
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        out.push(Some(Pll::parse(spec)?));
    }
    Ok(out)
}

fn cache_name(path: &Path, opts: &DecodeOpts<'_>, pll: Option<&Pll>) -> Option<String> {
    let dir = opts.cache_dir.as_ref()?;
    let _ = dir;
    if !is_flux(path) {
        return None;
    }
    let kind = formats::kind_of(path)?;
    let files = formats::input_files(path, kind).ok()?;
    let spec = cache::settings(opts.fmt_name, pll, opts.revs, opts.detect_filler);
    cache::key(&files, &spec).ok()
}

fn read_one(
    path: &Path,
    opts: &DecodeOpts<'_>,
    pll: Option<&Pll>,
) -> Result<(Vec<Candidate>, SourceInfo)> {
    let name = cache_name(path, opts, pll);
    if let (Some(ref dir), Some(ref key_name)) = (&opts.cache_dir, &name) {
        if let Some(hit) = cache::load(dir, key_name, path) {
            return Ok(hit);
        }
    }
    let (cands, info) = candidates::load(
        path,
        opts.fmt,
        pll,
        opts.revs,
        opts.detect_filler,
        opts.jobs,
    )?;
    if let (Some(ref dir), Some(ref key_name)) = (&opts.cache_dir, &name) {
        cache::store(dir, key_name, &cands, &info);
    }
    Ok((cands, info))
}

fn load_source(path: &Path, opts: &DecodeOpts<'_>) -> Result<(Vec<Candidate>, SourceInfo)> {
    let (mut cands, mut info) = read_one(path, opts, opts.plls[0].as_ref())?;
    if !is_flux_kind(&info.kind) {
        return Ok((cands, info));
    }
    for pll in &opts.plls[1..] {
        let (mut more, extra) = read_one(path, opts, pll.as_ref())?;
        cands.append(&mut more);
        info.merge_from(&extra);
        info.cached = info.cached && extra.cached;
    }
    Ok((cands, info))
}

fn disk_format(
    paths: &[PathBuf],
    pll: Option<&Pll>,
    cache_dir: Option<&Path>,
) -> Result<(String, String)> {
    let name = if cache_dir.is_some() {
        let mut files = Vec::new();
        let mut ok = true;
        for p in paths {
            if let Some(kind) = formats::kind_of(p) {
                match formats::input_files(p, kind) {
                    Ok(mut list) => files.append(&mut list),
                    Err(_) => {
                        ok = false;
                        break;
                    }
                }
            }
        }
        if ok {
            let spec = cache::settings("detect", pll, None, true);
            cache::key(&files, &spec).ok()
        } else {
            None
        }
    } else {
        None
    };

    if let (Some(dir), Some(ref key_name)) = (cache_dir, &name) {
        if let Some(known) = cache::recall(dir, key_name) {
            if let (Some(fmt), Some(detail)) = (
                known.get("format").and_then(|v| v.as_str()),
                known.get("detail").and_then(|v| v.as_str()),
            ) {
                return Ok((fmt.to_string(), detail.to_string()));
            }
        }
    }

    let (fmt_name, detail) = formats::detect_format(paths, pll)?;
    if let (Some(dir), Some(ref key_name)) = (cache_dir, &name) {
        let val = serde_json::json!({ "format": fmt_name, "detail": detail });
        cache::note(dir, key_name, &val);
    }
    Ok((fmt_name, detail))
}

pub fn apply_fill(result: &mut StackResult, how: FillChoice) {
    if how == FillChoice::Best {
        return;
    }
    for res in &mut result.resolutions {
        if res.resolved() {
            continue;
        }
        res.data = match how {
            FillChoice::Zero => vec![0u8; res.size],
            FillChoice::Filler => make_filler(res.size),
            FillChoice::Best => unreachable!(),
        };
    }
}

pub fn run(cli: Cli) -> Result<i32> {
    if cli.version {
        println!("diskstack, version {}", crate::VERSION);
        return Ok(0);
    }
    if cli.list_formats {
        println!("{}", formats::supported_formats().join("\n"));
        return Ok(0);
    }
    let output = cli
        .output
        .ok_or_else(|| DiskStackError::new("Missing option '-o' / '--output'."))?;
    if cli.inputs.len() < 2 {
        return Err(DiskStackError::new(format!(
            "diskstack needs two or more dumps of the same disk; got {}.\n\
             With one dump there is nothing to stack.",
            cli.inputs.len()
        )));
    }

    let mut seen: HashSet<PathBuf> = HashSet::new();
    for path in &cli.inputs {
        let resolved = normalize_path(path);
        if !seen.insert(resolved) {
            return Err(DiskStackError::new(format!(
                "{}: listed twice. Each dump can only count once towards the vote.",
                path.display()
            )));
        }
        formats::check_readable(path)?;
    }

    let resolved_out = normalize_path(&output);
    if seen.contains(&resolved_out) {
        return Err(DiskStackError::new(format!(
            "{}: that is one of the inputs. Writing the merge over a dump would destroy it.",
            output.display()
        )));
    }
    if let Some(ref rp) = cli.report {
        let resolved_rp = normalize_path(rp);
        if seen.contains(&resolved_rp) {
            return Err(DiskStackError::new(format!(
                "{}: that is one of the inputs.",
                rp.display()
            )));
        }
        if resolved_rp == resolved_out {
            return Err(DiskStackError::new(format!(
                "{}: that is the merged image. The report would be written over it.",
                rp.display()
            )));
        }
    }
    if let Some(ref cdir) = cli.cache {
        if cdir.exists() && !cdir.is_dir() {
            return Err(DiskStackError::new(format!(
                "{}: --cache wants a directory to keep decoded flux in.",
                cdir.display()
            )));
        }
    }
    formats::check_writable(&output)?;
    formats::check_d64_errors(&output, cli.d64_errors)?;

    let plls = parse_plls(&cli.pll)?;
    let out_parent = output.parent().unwrap_or_else(|| Path::new(""));
    let cache_dir = if cli.no_cache {
        None
    } else {
        Some(
            cli.cache
                .unwrap_or_else(|| out_parent.join(cache::DIR_NAME)),
        )
    };

    let (fmt_name, detail, fmt) = if let Some(ref name) = cli.format {
        let f = formats::get_format(name)?;
        (name.clone(), "given with --format".to_string(), f)
    } else {
        let (mut name, mut det) = disk_format(&cli.inputs, plls[0].as_ref(), cache_dir.as_deref())?;
        let out_ext = output_ext(&output);
        if name == "apple2.appledos.140" && out_ext == "po" && cli.inputs.iter().all(|p| is_flux(p))
        {
            name = "apple2.prodos.140".to_string();
            det = format!("{det}, .po ProDOS order");
        }
        let f = formats::get_format(&name)?;
        (name, det, f)
    };
    formats::check_output_format(&output, &fmt)?;

    let jobs = if cli.jobs == 0 {
        candidates::default_jobs()
    } else {
        cli.jobs
    };
    let opts = DecodeOpts {
        fmt: &fmt,
        fmt_name: &fmt_name,
        plls,
        revs: cli.revs,
        detect_filler: !cli.keep_filler,
        jobs,
        cache_dir,
    };

    let mut all_cands = Vec::new();
    let mut sources = Vec::with_capacity(cli.inputs.len());
    for path in &cli.inputs {
        let (mut cands, info) = load_source(path, &opts)?;
        all_cands.append(&mut cands);
        sources.push(info);
    }

    if all_cands.is_empty() {
        return Err(DiskStackError::new(format!(
            "No sectors could be read from any input. Either these are not \
             {fmt_name} disks or every track failed to decode.\n\
             Try --format, or --pll lowpass=1.5 for a weak capture."
        )));
    }

    let expected = candidates::expected_sectors(&fmt, Some(&all_cands));
    let sizes: HashMap<_, _> = expected
        .iter()
        .map(|&(c, h, s)| ((c, h, s), candidates::sector_size(&fmt, c, h, s)))
        .collect();
    let sector_bytes: usize = sizes.values().sum();
    for info in &mut sources {
        if is_flat_kind(&info.kind) {
            info.expected_size =
                formats::expected_image_size(&info.kind, info.size, sector_bytes, expected.len());
        }
    }

    let order: Vec<PathBuf> = sources.iter().map(|s| s.path.clone()).collect();
    let mut result = stack::stack(&all_cands, &expected, &sizes, &order, !cli.no_vote, true);
    apply_fill(&mut result, cli.fill_unresolved);

    formats::write_image(
        &output,
        &fmt,
        &result.sector_data(),
        &result.bad_sectors(),
        &result.missing_sectors(),
        cli.d64_errors,
    )?;

    let mut progress = None;
    let target = cli
        .report
        .unwrap_or_else(|| out_parent.join("diskstack-report.json"));
    if !cli.no_report {
        if let Some(prev) = report::read_previous(&target) {
            progress = report::compare(&prev, &result);
        }
        let doc = report::build(
            &result,
            &sources,
            &fmt_name,
            &detail,
            &output,
            &cli.retry_name,
            progress.clone(),
        );
        report::write(&doc, &target)?;
    }

    println!(
        "{}",
        report::render(
            &result,
            &sources,
            &fmt_name,
            &detail,
            &cli.retry_name,
            !cli.quiet,
            progress.as_ref(),
        )
    );
    println!();
    let out_bytes = std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
    let mut written = vec![format!("{} ({out_bytes} bytes)", output.display())];
    if !cli.no_report {
        written.push(target.display().to_string());
    }
    println!("Wrote {}", written.join(" and "));

    let counts = result.counts();
    if counts[UNRESOLVED] > 0 || counts[MISSING] > 0 {
        return Ok(2);
    }
    Ok(0)
}
