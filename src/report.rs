use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use chrono::Utc;
use serde::Serialize;

use crate::candidates::{SectorKey, SourceInfo};
use crate::error::{DiskStackError, Result};
use crate::soft_flux::ConfidenceReport;
use crate::stack::{StackResult, CLEAN, MISSING, UNRESOLVED, VOTED};

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub recovered: usize,
    pub lost: usize,
    pub still_bad: usize,
}

#[derive(Debug, Serialize)]
pub struct ReportDocument {
    pub schema: u32,
    pub tool: &'static str,
    pub version: &'static str,
    pub generated: String,
    pub format: String,
    pub format_detail: String,
    pub output: String,
    pub inputs: Vec<ReportInput>,
    pub totals: ReportTotals,
    pub sectors: Vec<ReportSector>,
    pub reread: ReportReread,
    pub since_last_report: Option<Progress>,
}

#[derive(Debug, Serialize)]
pub struct ReportInput {
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub revolutions: usize,
    pub attempts: usize,
    pub good: usize,
    pub supplied: usize,
    pub sole_source: usize,
    pub unexpected_sectors: usize,
    pub bytes: u64,
    pub expected_bytes: Option<u64>,
    pub cached: bool,
}

#[derive(Debug, Serialize)]
pub struct ReportTotals {
    pub sectors: usize,
    pub clean: usize,
    pub recovered_by_vote: usize,
    pub unresolved: usize,
    pub missing: usize,
    pub verified: usize,
    pub contested: usize,
}

#[derive(Debug, Serialize)]
pub struct ReportSectorSource {
    pub path: String,
    pub rev: usize,
}

#[derive(Debug, Serialize)]
pub struct ReportSector {
    pub cyl: usize,
    pub head: usize,
    pub sec_id: usize,
    pub size: usize,
    pub status: &'static str,
    pub attempts: usize,
    pub good: usize,
    pub agreement: usize,
    pub discarded: usize,
    pub unstable: bool,
    pub contested: bool,
    pub verified: bool,
    pub method: Option<String>,
    pub confidence: Option<ConfidenceReport>,
    pub sources: Vec<ReportSectorSource>,
}

#[derive(Debug, Serialize)]
pub struct ReportReread {
    pub tracks: Vec<String>,
    pub commands: Vec<String>,
}

pub fn read_previous(path: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&text).ok()?;
    if val.is_object() {
        Some(val)
    } else {
        None
    }
}

pub fn compare(previous: &serde_json::Value, result: &StackResult) -> Option<Progress> {
    if previous.get("schema")?.as_u64()? != u64::from(SCHEMA_VERSION) {
        return None;
    }
    let sectors = previous.get("sectors")?.as_array()?;
    let mut was: HashMap<SectorKey, bool> = HashMap::with_capacity(sectors.len());
    for s in sectors {
        let cyl = usize::try_from(s.get("cyl")?.as_u64()?).ok()?;
        let head = usize::try_from(s.get("head")?.as_u64()?).ok()?;
        let sec_id = usize::try_from(s.get("sec_id")?.as_u64()?).ok()?;
        let status = s.get("status")?.as_str()?;
        was.insert((cyl, head, sec_id), status == CLEAN || status == VOTED);
    }
    let now: HashMap<SectorKey, bool> = result
        .resolutions
        .iter()
        .map(|r| (r.key(), r.resolved()))
        .collect();
    if was.len() != now.len() || !now.keys().all(|k| was.contains_key(k)) {
        return None;
    }
    let recovered = now.iter().filter(|&(k, &ok)| ok && !was[k]).count();
    let lost = now.iter().filter(|&(k, &ok)| !ok && was[k]).count();
    let still_bad = now.iter().filter(|&(k, &ok)| !ok && !was[k]).count();
    Some(Progress {
        recovered,
        lost,
        still_bad,
    })
}

pub fn progress_note(progress: Option<&Progress>) -> Vec<String> {
    let Some(p) = progress else {
        return Vec::new();
    };
    if p.recovered > 0 || p.lost > 0 {
        let mut parts = vec![format!("{} recovered", p.recovered)];
        if p.lost > 0 {
            parts.push(format!("{} lost", p.lost));
        }
        return vec![format!("Since the last report: {}.", parts.join(", "))];
    }
    if p.still_bad > 0 {
        return vec![format!(
            "No change since the last report: the same {} sectors are still bad. \
             Another pass at the same settings may not do better; --pll is the \
             other thing to vary.",
            p.still_bad
        )];
    }
    Vec::new()
}

pub fn ranges(values: &[usize]) -> String {
    let mut parts = Vec::new();
    let mut start: Option<usize> = None;
    let mut prev: usize = 0;
    for &value in values {
        match start {
            None => {
                start = Some(value);
                prev = value;
            }
            Some(s) if prev.checked_add(1) == Some(value) => {
                prev = value;
                start = Some(s);
            }
            Some(s) => {
                parts.push(if s == prev {
                    s.to_string()
                } else {
                    format!("{s}-{prev}")
                });
                start = Some(value);
                prev = value;
            }
        }
    }
    if let Some(s) = start {
        parts.push(if s == prev {
            s.to_string()
        } else {
            format!("{s}-{prev}")
        });
    }
    parts.join(",")
}

pub fn reread_trackspecs(result: &StackResult) -> Vec<String> {
    let mut per_head: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for res in &result.resolutions {
        if !res.resolved() {
            per_head.entry(res.head).or_default().insert(res.cyl);
        }
    }
    let mut grouped: BTreeMap<Vec<usize>, Vec<usize>> = BTreeMap::new();
    for (head, cyls) in per_head {
        let key: Vec<usize> = cyls.into_iter().collect();
        grouped.entry(key).or_default().push(head);
    }
    let mut items: Vec<(Vec<usize>, Vec<usize>)> = grouped
        .into_iter()
        .map(|(cyls, mut heads)| {
            heads.sort_unstable();
            (heads, cyls)
        })
        .collect();
    items.sort();
    items
        .into_iter()
        .map(|(heads, cyls)| format!("c={}:h={}", ranges(&cyls), ranges(&heads)))
        .collect()
}

pub fn reread_commands(result: &StackResult, name: &str) -> Vec<String> {
    let specs = reread_trackspecs(result);
    if specs.is_empty() {
        return Vec::new();
    }
    if specs.len() == 1 {
        return vec![format!("gw read {name} --tracks={}", specs[0])];
    }
    let (stem, suffix) = match name.rsplit_once('.') {
        Some((s, ext)) => (s, ext),
        None => (name, "scp"),
    };
    specs
        .iter()
        .enumerate()
        .map(|(i, spec)| format!("gw read {stem}{}.{suffix} --tracks={spec}", i + 1))
        .collect()
}

pub fn summary_line(result: &StackResult) -> String {
    let counts = result.counts();
    let total = result.resolutions.len();
    let files: HashSet<_> = result
        .supplied
        .iter()
        .filter(|&(_, &n)| n > 0)
        .map(|(p, _)| p)
        .collect();
    let n_files = files.len();
    let mut parts = vec![format!(
        "{} clean (from {} file{})",
        counts[CLEAN],
        n_files,
        if n_files != 1 { "s" } else { "" }
    )];
    if counts[VOTED] > 0 {
        parts.push(format!("{} recovered by vote", counts[VOTED]));
    }
    if counts[UNRESOLVED] > 0 {
        parts.push(format!("{} unresolved", counts[UNRESOLVED]));
    }
    if counts[MISSING] > 0 {
        parts.push(format!("{} missing", counts[MISSING]));
    }
    format!("{total} sectors: {}", parts.join(", "))
}

pub fn render_table(headers: &[&str], rows: &[Vec<String>], align: &str) -> String {
    let ncols = headers.len();
    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for r in rows {
        for (i, cell) in r.iter().enumerate() {
            if i < ncols && cell.len() > widths[i] {
                widths[i] = cell.len();
            }
        }
    }
    let align_bytes = align.as_bytes();
    let fmt_line = |vals: &[&str]| -> String {
        let mut parts = Vec::with_capacity(ncols);
        for (i, &val) in vals.iter().take(ncols).enumerate() {
            let w = widths[i];
            let right = align_bytes.get(i).copied() == Some(b'r');
            if right {
                parts.push(format!("{val:>w$}"));
            } else {
                parts.push(format!("{val:<w$}"));
            }
        }
        format!("  {}", parts.join("  ").trim_end())
    };

    let mut lines = Vec::with_capacity(1 + rows.len());
    lines.push(fmt_line(headers));
    for r in rows {
        let refs: Vec<&str> = r.iter().map(String::as_str).collect();
        lines.push(fmt_line(&refs));
    }
    lines.join("\n")
}

pub fn source_table(sources: &[SourceInfo], result: &StackResult) -> String {
    let rows: Vec<Vec<String>> = sources
        .iter()
        .map(|info| {
            let fname = info
                .path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| info.path.display().to_string());
            vec![
                fname,
                info.kind.clone(),
                info.revolutions.to_string(),
                info.candidates.to_string(),
                info.good.to_string(),
                result
                    .supplied
                    .get(&info.path)
                    .copied()
                    .unwrap_or(0)
                    .to_string(),
                result
                    .sole_source
                    .get(&info.path)
                    .copied()
                    .unwrap_or(0)
                    .to_string(),
            ]
        })
        .collect();
    render_table(
        &[
            "file", "type", "revs", "attempts", "good", "supplied", "sole",
        ],
        &rows,
        "llrrrrr",
    )
}

fn track_rows(result: &StackResult) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for ((cyl, head), sectors) in result.by_track() {
        let mut clean = 0usize;
        let mut voted = 0usize;
        let mut unres = 0usize;
        let mut miss = 0usize;
        let mut bad = Vec::new();
        for res in &sectors {
            match res.status {
                CLEAN => clean += 1,
                VOTED => voted += 1,
                UNRESOLVED => {
                    unres += 1;
                    bad.push(res.sec_id);
                }
                MISSING => {
                    miss += 1;
                    bad.push(res.sec_id);
                }
                _ => {}
            }
        }
        if unres == 0 && miss == 0 {
            continue;
        }
        bad.sort_unstable();
        let bad_str = bad
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(",");
        rows.push(vec![
            cyl.to_string(),
            head.to_string(),
            clean.to_string(),
            voted.to_string(),
            unres.to_string(),
            miss.to_string(),
            bad_str,
        ]);
    }
    rows
}

pub fn track_table(result: &StackResult) -> String {
    render_table(
        &[
            "cyl",
            "head",
            "clean",
            "voted",
            "unresolved",
            "missing",
            "sector ids still bad",
        ],
        &track_rows(result),
        "rrrrrrl",
    )
}

pub fn build(
    result: &StackResult,
    sources: &[SourceInfo],
    fmt_name: &str,
    fmt_detail: &str,
    output: &Path,
    retry_name: &str,
    progress: Option<Progress>,
) -> ReportDocument {
    let counts = result.counts();
    ReportDocument {
        schema: SCHEMA_VERSION,
        tool: "diskstack",
        version: crate::VERSION,
        generated: Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string(),
        format: fmt_name.to_string(),
        format_detail: fmt_detail.to_string(),
        output: output.display().to_string(),
        inputs: sources
            .iter()
            .map(|info| ReportInput {
                path: info.path.display().to_string(),
                kind: info.kind.clone(),
                revolutions: info.revolutions,
                attempts: info.candidates,
                good: info.good,
                supplied: result.supplied.get(&info.path).copied().unwrap_or(0),
                sole_source: result.sole_source.get(&info.path).copied().unwrap_or(0),
                unexpected_sectors: info.unexpected.len(),
                bytes: info.size,
                expected_bytes: if info.expected_size > 0 {
                    Some(info.expected_size)
                } else {
                    None
                },
                cached: info.cached,
            })
            .collect(),
        totals: ReportTotals {
            sectors: result.resolutions.len(),
            clean: counts[CLEAN],
            recovered_by_vote: counts[VOTED],
            unresolved: counts[UNRESOLVED],
            missing: counts[MISSING],
            verified: result.resolutions.iter().filter(|r| r.verified).count(),
            contested: result.resolutions.iter().filter(|r| r.contested).count(),
        },
        sectors: result
            .resolutions
            .iter()
            .map(|res| ReportSector {
                cyl: res.cyl,
                head: res.head,
                sec_id: res.sec_id,
                size: res.size,
                status: res.status,
                attempts: res.attempts,
                good: res.good,
                agreement: res.agreement,
                discarded: res.discarded,
                unstable: res.unstable,
                contested: res.contested,
                verified: res.verified,
                method: if res.method.is_empty() {
                    None
                } else {
                    Some(res.method.clone())
                },
                confidence: res.confidence.clone(),
                sources: res
                    .sources
                    .iter()
                    .map(|c| ReportSectorSource {
                        path: c.source.display().to_string(),
                        rev: c.rev,
                    })
                    .collect(),
            })
            .collect(),
        reread: ReportReread {
            tracks: reread_trackspecs(result),
            commands: reread_commands(result, retry_name),
        },
        since_last_report: progress,
    }
}

pub fn write(doc: &ReportDocument, path: &Path) -> Result<()> {
    let mut json = serde_json::to_string_pretty(doc)
        .map_err(|e| DiskStackError::new(format!("{}: {e}", path.display())))?;
    json.push('\n');
    std::fs::write(path, json).map_err(|e| DiskStackError::new(format!("{}: {e}", path.display())))
}

pub fn warnings(sources: &[SourceInfo], fmt_name: &str) -> Vec<String> {
    let mut out = Vec::new();
    for info in sources {
        let fname = info
            .path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| info.path.display().to_string());
        let n = info.unexpected.len();
        if n > 0 {
            out.push(format!(
                "{fname}: ignored {n} sector{} the format does not expect",
                if n != 1 { "s" } else { "" }
            ));
        }
        if info.wrong_size() {
            let tail = if info.size > info.expected_size {
                "the extra sectors were ignored"
            } else {
                "the missing tail counts as unread"
            };
            out.push(format!(
                "{fname}: {} bytes where {fmt_name} is {}, so {tail}. \
                 Pass --format if that is the wrong disk format.",
                info.size, info.expected_size
            ));
        }
    }
    out
}

pub fn cache_note(sources: &[SourceInfo]) -> Vec<String> {
    let reused = sources.iter().filter(|i| i.cached).count();
    if reused == 0 {
        return Vec::new();
    }
    vec![format!(
        "{reused} of {} inputs came out of the cache instead of being decoded again. \
         --no-cache turns that off.",
        sources.len()
    )]
}

pub fn contested_note(result: &StackResult) -> Vec<String> {
    let bad: Vec<_> = result.resolutions.iter().filter(|r| r.contested).collect();
    if bad.is_empty() {
        return Vec::new();
    }
    let mut where_str = bad
        .iter()
        .take(4)
        .map(|r| format!("c{}:h{}:s{}", r.cyl, r.head, r.sec_id))
        .collect::<Vec<_>>()
        .join(", ");
    if bad.len() > 4 {
        where_str.push_str(&format!(", and {} more", bad.len() - 4));
    }
    vec![format!(
        "{} sector{} came out good in more than one dump but with different bytes ({where_str}). \
         diskstack kept the best-ranked dump's copy and flagged them contested in the report.",
        bad.len(),
        if bad.len() != 1 { "s" } else { "" }
    )]
}

pub fn render(
    result: &StackResult,
    sources: &[SourceInfo],
    fmt_name: &str,
    fmt_detail: &str,
    retry_name: &str,
    tables: bool,
    progress: Option<&Progress>,
) -> String {
    let mut out = vec![
        format!("Format: {fmt_name} ({fmt_detail})"),
        String::new(),
        summary_line(result),
    ];
    out.extend(progress_note(progress));
    if tables {
        out.push(String::new());
        out.push("Sources".to_string());
        out.push(source_table(sources, result));
        let rows = track_rows(result);
        if !rows.is_empty() {
            out.push(String::new());
            out.push("Tracks needing attention".to_string());
            out.push(track_table(result));
        }
    }
    let mut notes = warnings(sources, fmt_name);
    notes.extend(cache_note(sources));
    notes.extend(contested_note(result));
    if !notes.is_empty() {
        out.push(String::new());
        out.extend(notes);
    }
    let commands = reread_commands(result, retry_name);
    if !commands.is_empty() {
        out.push(String::new());
        out.push(
            "Re-read just these tracks, then run diskstack again with the new capture added:"
                .to_string(),
        );
        for c in commands {
            out.push(format!("  {c}"));
        }
        let shaky = result
            .resolutions
            .iter()
            .filter(|r| !r.resolved() && r.unstable)
            .count();
        if shaky > 0 {
            out.push(format!(
                "{shaky} of those sectors read differently on every pass of the same capture, \
                 which is what weak bits look like. More reads may not settle them."
            ));
        }
    } else {
        let unchecked = result.resolutions.iter().filter(|r| !r.verified).count();
        if unchecked > 0 {
            out.push(String::new());
            out.push(format!(
                "Nothing left to re-read, but {unchecked} of these sectors came from inputs \
                 that carry no check value, so nothing confirmed them."
            ));
        } else {
            out.push(String::new());
            out.push("Every sector confirmed by CRC. Nothing left to re-read.".to_string());
        }
    }
    out.join("\n")
}
