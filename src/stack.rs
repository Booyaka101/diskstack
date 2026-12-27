use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use crate::candidates::{verify_sector, Candidate, SectorKey, APPLE2_GCR, C64_GCR};
use crate::codecs::gcr::{decode_apple2_nibbles, is_gcr_codec, APPLE2_NIBBLE_LEN};
use crate::filler::make_filler;
use crate::soft_flux::{
    soft_stack_sector, ConfidenceReport, MAX_ERASURE_BITS, MIN_REVOLUTIONS, SOFT_FLUX,
    SOFT_FLUX_ERASURE,
};

pub const CLEAN: &str = "clean";
pub const VOTED: &str = "recovered_by_vote";
pub const UNRESOLVED: &str = "unresolved";
pub const MISSING: &str = "missing";

pub const STATUSES: [&str; 4] = [CLEAN, VOTED, UNRESOLVED, MISSING];
pub const METHODS: [&str; 5] = [
    "majority",
    "per_source_majority",
    "cross_check",
    SOFT_FLUX,
    SOFT_FLUX_ERASURE,
];

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Contribution {
    pub source: PathBuf,
    pub rev: usize,
}

#[derive(Debug, Clone)]
pub struct Resolution {
    pub cyl: usize,
    pub head: usize,
    pub sec_id: usize,
    pub size: usize,
    pub data: Vec<u8>,
    pub status: &'static str,
    pub attempts: usize,
    pub good: usize,
    pub agreement: usize,
    pub sources: Vec<Contribution>,
    pub discarded: usize,
    pub unstable: bool,
    pub method: String,
    pub verified: bool,
    pub contested: bool,
    pub confidence: Option<ConfidenceReport>,
}

impl Resolution {
    pub fn key(&self) -> SectorKey {
        (self.cyl, self.head, self.sec_id)
    }

    pub fn resolved(&self) -> bool {
        self.status == CLEAN || self.status == VOTED
    }
}

#[derive(Debug, Clone)]
pub struct StackResult {
    pub resolutions: Vec<Resolution>,
    pub ranking: Vec<PathBuf>,
    pub supplied: HashMap<PathBuf, usize>,
    pub sole_source: HashMap<PathBuf, usize>,
}

impl StackResult {
    pub fn counts(&self) -> HashMap<&'static str, usize> {
        let mut counts: HashMap<&'static str, usize> = STATUSES.iter().map(|&s| (s, 0)).collect();
        for res in &self.resolutions {
            *counts.entry(res.status).or_insert(0) += 1;
        }
        counts
    }

    pub fn by_track(&self) -> BTreeMap<(usize, usize), Vec<&Resolution>> {
        let mut tracks: BTreeMap<(usize, usize), Vec<&Resolution>> = BTreeMap::new();
        for res in &self.resolutions {
            tracks.entry((res.cyl, res.head)).or_default().push(res);
        }
        tracks
    }

    pub fn sector_data(&self) -> HashMap<(usize, usize), HashMap<usize, Vec<u8>>> {
        let mut out: HashMap<(usize, usize), HashMap<usize, Vec<u8>>> = HashMap::new();
        for res in &self.resolutions {
            out.entry((res.cyl, res.head))
                .or_default()
                .insert(res.sec_id, res.data.clone());
        }
        out
    }

    pub fn bad_sectors(&self) -> HashMap<(usize, usize), Vec<usize>> {
        let mut out: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
        for res in &self.resolutions {
            if !res.resolved() {
                out.entry((res.cyl, res.head)).or_default().push(res.sec_id);
            }
        }
        out
    }
}

pub fn rank_sources(candidates: &[Candidate], order: &[PathBuf]) -> Vec<PathBuf> {
    let mut good: HashMap<PathBuf, HashSet<SectorKey>> =
        order.iter().map(|p| (p.clone(), HashSet::new())).collect();
    for cand in candidates {
        if cand.data_crc_ok {
            good.entry(cand.source.clone())
                .or_default()
                .insert(cand.key());
        }
    }
    let position: HashMap<&PathBuf, usize> =
        order.iter().enumerate().map(|(i, p)| (p, i)).collect();
    let mut keys: Vec<PathBuf> = good.keys().cloned().collect();
    keys.sort_by(|a, b| {
        let ga = good.get(a).map_or(0, HashSet::len);
        let gb = good.get(b).map_or(0, HashSet::len);
        gb.cmp(&ga).then_with(|| {
            position
                .get(a)
                .copied()
                .unwrap_or(0)
                .cmp(&position.get(b).copied().unwrap_or(0))
        })
    });
    keys
}

pub fn largest_cluster<'a>(values: &[&'a [u8]]) -> (&'a [u8], usize) {
    let mut counts: HashMap<&'a [u8], usize> = HashMap::new();
    for &v in values {
        *counts.entry(v).or_insert(0) += 1;
    }
    let best = counts.values().copied().max().unwrap_or(0);
    for &v in values {
        if counts.get(v).copied() == Some(best) {
            return (v, best);
        }
    }
    (values[0], best)
}

pub fn majority_bytes(values: &[&[u8]]) -> Vec<u8> {
    let len = values[0].len();
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let first = values[0][i];
        if values.iter().all(|v| v[i] == first) {
            out.push(first);
            continue;
        }
        let mut counts = [0usize; 256];
        let mut best = 0usize;
        for v in values {
            let b = v[i] as usize;
            counts[b] += 1;
            if counts[b] > best {
                best = counts[b];
            }
        }
        for v in values {
            let b = v[i];
            if counts[b as usize] == best {
                out.push(b);
                break;
            }
        }
    }
    out
}

fn check_trials(group: &[&Candidate]) -> Vec<(u8, Vec<u8>)> {
    let mut trials: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut seen: HashSet<(u8, Vec<u8>)> = HashSet::new();
    for &cand in group {
        if !cand.check.is_empty() {
            let pair = (cand.mark, cand.check.clone());
            if seen.insert(pair.clone()) {
                trials.push(pair);
            }
        }
    }
    let with_check: Vec<&Candidate> = group
        .iter()
        .copied()
        .filter(|c| !c.check.is_empty())
        .collect();
    if with_check.len() > 1 {
        let mut len_counts: Vec<(usize, usize)> = Vec::new();
        for &c in &with_check {
            if let Some(entry) = len_counts.iter_mut().find(|(l, _)| *l == c.check.len()) {
                entry.1 += 1;
            } else {
                len_counts.push((c.check.len(), 1));
            }
        }
        let best_len = len_counts
            .iter()
            .max_by(|a, b| a.1.cmp(&b.1))
            .map(|&(l, _)| l)
            .unwrap();
        // Match Python Counter.most_common(1): ties keep first seen length.
        let best_count = len_counts.iter().map(|&(_, c)| c).max().unwrap_or(0);
        let size = len_counts
            .iter()
            .find(|&&(_, c)| c == best_count)
            .map_or(best_len, |&(l, _)| l);

        let same: Vec<&Candidate> = with_check
            .into_iter()
            .filter(|c| c.check.len() == size)
            .collect();
        let mut mark_counts: Vec<(u8, usize)> = Vec::new();
        for &c in &same {
            if let Some(e) = mark_counts.iter_mut().find(|(m, _)| *m == c.mark) {
                e.1 += 1;
            } else {
                mark_counts.push((c.mark, 1));
            }
        }
        let max_m = mark_counts.iter().map(|&(_, c)| c).max().unwrap_or(0);
        let voted_mark = mark_counts
            .iter()
            .find(|&&(_, c)| c == max_m)
            .map(|&(m, _)| m)
            .unwrap();
        let slices: Vec<&[u8]> = same.iter().map(|c| c.check.as_slice()).collect();
        let voted = (voted_mark, majority_bytes(&slices));
        if seen.insert(voted.clone()) {
            trials.push(voted);
        }
    }
    trials
}

fn per_source_values<'a>(pairs: &[(&'a Candidate, &'a [u8])]) -> Vec<Vec<u8>> {
    let mut order: Vec<&PathBuf> = Vec::new();
    let mut by_source: HashMap<&PathBuf, Vec<&'a [u8]>> = HashMap::new();
    for &(cand, seq) in pairs {
        if !by_source.contains_key(&cand.source) {
            order.push(&cand.source);
        }
        by_source.entry(&cand.source).or_default().push(seq);
    }
    order
        .into_iter()
        .map(|src| majority_bytes(&by_source[src]))
        .collect()
}

fn distinct_read_count<'a>(cands: impl Iterator<Item = &'a Candidate>) -> usize {
    let set: HashSet<(&PathBuf, usize)> = cands.map(|c| (&c.source, c.rev)).collect();
    set.len()
}

fn all_positions_confirmed(voted: &[u8], pairs: &[(&Candidate, &[u8])], min_agree: usize) -> bool {
    if distinct_read_count(pairs.iter().map(|&(c, _)| c)) < min_agree {
        return false;
    }
    for (i, &byte) in voted.iter().enumerate() {
        let agreeing = distinct_read_count(
            pairs
                .iter()
                .filter(|&&(_, seq)| seq[i] == byte)
                .map(|&(c, _)| c),
        );
        if agreeing < min_agree {
            return false;
        }
    }
    true
}

fn mark_voted(
    mut res: Resolution,
    data: Vec<u8>,
    method: &str,
    matched: &[&Candidate],
    fallback: &[&Candidate],
) -> Resolution {
    res.data = data;
    res.status = VOTED;
    res.method = method.to_string();
    res.verified = true;
    res.agreement = matched.len();
    let list = if matched.is_empty() {
        fallback
    } else {
        matched
    };
    res.sources = list
        .iter()
        .map(|c| Contribution {
            source: c.source.clone(),
            rev: c.rev,
        })
        .collect();
    res
}

fn reconstructions(group: &[&Candidate]) -> Vec<(&'static str, Vec<u8>)> {
    let payloads: Vec<&[u8]> = group.iter().map(|c| c.data.as_slice()).collect();
    let pairs: Vec<(&Candidate, &[u8])> = group.iter().map(|&c| (c, c.data.as_slice())).collect();
    let per_src_owned = per_source_values(&pairs);
    let per_src_refs: Vec<&[u8]> = per_src_owned.iter().map(Vec::as_slice).collect();

    let mut out = Vec::new();
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    for (method, data) in [
        (METHODS[0], majority_bytes(&payloads)),
        (METHODS[1], majority_bytes(&per_src_refs)),
    ] {
        if seen.insert(data.clone()) {
            out.push((method, data));
        }
    }
    for &c in group {
        if seen.insert(c.data.clone()) {
            out.push((METHODS[2], c.data.clone()));
        }
    }
    out
}

fn vote_c64(usable: &[&Candidate], res: Resolution) -> Option<Resolution> {
    let pairs: Vec<(&Candidate, &[u8])> = usable.iter().map(|&c| (c, c.data.as_slice())).collect();
    let confirmed_trials: Vec<(u8, Vec<u8>)> = check_trials(usable)
        .into_iter()
        .filter(|(_, check)| {
            distinct_read_count(usable.iter().copied().filter(|c| c.check == *check)) >= 2
        })
        .collect();
    if confirmed_trials.is_empty() {
        return None;
    }
    for (method, data) in reconstructions(usable) {
        if method == METHODS[0] || method == METHODS[1] {
            if !all_positions_confirmed(&data, &pairs, 2) {
                continue;
            }
        } else if distinct_read_count(usable.iter().copied().filter(|c| c.data == data)) < 2 {
            continue;
        }
        if confirmed_trials
            .iter()
            .any(|(mark, check)| verify_sector(C64_GCR, *mark, &data, check))
        {
            let matched: Vec<&Candidate> =
                usable.iter().copied().filter(|c| c.data == data).collect();
            return Some(mark_voted(res, data, method, &matched, usable));
        }
    }
    None
}

fn vote_apple2(usable: &[&Candidate], res: Resolution) -> Option<Resolution> {
    let nibbled: Vec<&Candidate> = usable
        .iter()
        .copied()
        .filter(|c| c.check.len() == APPLE2_NIBBLE_LEN)
        .collect();
    if distinct_read_count(nibbled.iter().copied()) < 2 {
        return None;
    }
    let pairs: Vec<(&Candidate, &[u8])> =
        nibbled.iter().map(|&c| (c, c.check.as_slice())).collect();
    let mark = nibbled[0].mark;
    let check_refs: Vec<&[u8]> = nibbled.iter().map(|c| c.check.as_slice()).collect();
    let per_src_owned = per_source_values(&pairs);
    let per_src_refs: Vec<&[u8]> = per_src_owned.iter().map(Vec::as_slice).collect();

    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    for (method, nibbles) in [
        (METHODS[0], majority_bytes(&check_refs)),
        (METHODS[1], majority_bytes(&per_src_refs)),
    ] {
        if !seen.insert(nibbles.clone()) {
            continue;
        }
        if !all_positions_confirmed(&nibbles, &pairs, 2) {
            continue;
        }
        let (decoded, status) = decode_apple2_nibbles(&nibbles);
        if status == 0 && verify_sector(APPLE2_GCR, mark, &decoded, &nibbles) {
            let matched: Vec<&Candidate> = nibbled
                .iter()
                .copied()
                .filter(|c| c.check == nibbles)
                .collect();
            return Some(mark_voted(res, decoded, method, &matched, &nibbled));
        }
    }

    let body_len = APPLE2_NIBBLE_LEN - 1;
    let mut bodies: Vec<&[u8]> = Vec::new();
    let mut tails: Vec<u8> = Vec::new();
    let mut seen_b: HashSet<&[u8]> = HashSet::new();
    let mut seen_t: HashSet<u8> = HashSet::new();
    for &cand in &nibbled {
        let b = &cand.check[..body_len];
        let t = cand.check[body_len];
        if seen_b.insert(b)
            && distinct_read_count(
                nibbled
                    .iter()
                    .copied()
                    .filter(|c| &c.check[..body_len] == b),
            ) >= 2
        {
            bodies.push(b);
        }
        if seen_t.insert(t)
            && distinct_read_count(nibbled.iter().copied().filter(|c| c.check[body_len] == t)) >= 2
        {
            tails.push(t);
        }
    }
    for b in bodies {
        for &t in &tails {
            let mut nibbles = Vec::with_capacity(APPLE2_NIBBLE_LEN);
            nibbles.extend_from_slice(b);
            nibbles.push(t);
            if !seen.insert(nibbles.clone()) {
                continue;
            }
            let (decoded, status) = decode_apple2_nibbles(&nibbles);
            if status == 0 && verify_sector(APPLE2_GCR, mark, &decoded, &nibbles) {
                let matched: Vec<&Candidate> = nibbled
                    .iter()
                    .copied()
                    .filter(|c| &c.check[..body_len] == b)
                    .collect();
                return Some(mark_voted(res, decoded, METHODS[2], &matched, &nibbled));
            }
        }
    }
    None
}

pub fn unstable(group: &[&Candidate]) -> bool {
    let mut per_source: HashMap<&PathBuf, HashMap<usize, HashSet<&[u8]>>> = HashMap::new();
    for &cand in group {
        per_source
            .entry(&cand.source)
            .or_default()
            .entry(cand.rev)
            .or_default()
            .insert(cand.data.as_slice());
    }
    for by_rev in per_source.values() {
        if by_rev.len() <= 1 {
            continue;
        }
        let revs: Vec<&HashSet<&[u8]>> = by_rev.values().collect();
        let mut union: HashSet<&[u8]> = HashSet::new();
        for s in &revs {
            union.extend(s.iter().copied());
        }
        let mut inter: HashSet<&[u8]> = revs[0].clone();
        for s in &revs[1..] {
            inter.retain(|v| s.contains(v));
        }
        if union != inter {
            return true;
        }
    }
    false
}

pub fn resolve(
    key: SectorKey,
    size: usize,
    group: &[&Candidate],
    vote: bool,
    soft_flux_enabled: bool,
) -> Resolution {
    let (cyl, head, sec_id) = key;
    let usable: Vec<&Candidate> = group
        .iter()
        .copied()
        .filter(|c| c.data.len() == size)
        .collect();
    let mut res = Resolution {
        cyl,
        head,
        sec_id,
        size,
        data: make_filler(size),
        status: MISSING,
        attempts: group.len(),
        good: 0,
        agreement: 0,
        sources: Vec::new(),
        discarded: group.len() - usable.len(),
        unstable: false,
        method: String::new(),
        verified: false,
        contested: false,
        confidence: None,
    };
    if usable.is_empty() {
        return res;
    }
    res.good = usable.iter().filter(|c| c.data_crc_ok).count();
    res.unstable = unstable(&usable);

    let clean: Vec<&Candidate> = usable.iter().copied().filter(|c| c.data_crc_ok).collect();
    if !clean.is_empty() {
        let verified: Vec<&Candidate> = clean
            .iter()
            .copied()
            .filter(|c| !c.check.is_empty())
            .collect();
        let pool = if verified.is_empty() {
            &clean
        } else {
            &verified
        };
        let vals: Vec<&[u8]> = pool.iter().map(|c| c.data.as_slice()).collect();
        let (data_slice, _) = largest_cluster(&vals);
        let data = data_slice.to_vec();
        let matched: Vec<&Candidate> = clean.iter().copied().filter(|c| c.data == data).collect();
        res.data = data;
        res.status = CLEAN;
        res.agreement = matched.len();
        res.verified = matched.iter().any(|c| !c.check.is_empty());
        res.contested = matched.len() < clean.len();
        res.sources = matched
            .iter()
            .map(|c| Contribution {
                source: c.source.clone(),
                rev: c.rev,
            })
            .collect();
        return res;
    }

    if vote && usable.len() > 1 {
        let codec = usable[0].codec.as_str();
        if codec == C64_GCR {
            if let Some(rec) = vote_c64(&usable, res.clone()) {
                return rec;
            }
        } else if codec == APPLE2_GCR {
            if let Some(rec) = vote_apple2(&usable, res.clone()) {
                return rec;
            }
        } else {
            let trials = check_trials(&usable);
            for (method, data) in reconstructions(&usable) {
                if trials
                    .iter()
                    .any(|(mark, check)| verify_sector(codec, *mark, &data, check))
                {
                    let matched: Vec<&Candidate> =
                        usable.iter().copied().filter(|c| c.data == data).collect();
                    return mark_voted(res, data, method, &matched, &usable);
                }
            }
        }

        if soft_flux_enabled && !is_gcr_codec(codec) {
            let mut anchored: Vec<&Candidate> = Vec::new();
            let mut seen_revs: HashSet<(&PathBuf, usize)> = HashSet::new();
            for &cand in &usable {
                let rev_id = (&cand.source, cand.rev);
                if let Some(sf) = cand.flux.as_ref() {
                    if sf.id_crc_ok && seen_revs.insert(rev_id) {
                        anchored.push(cand);
                    }
                }
            }
            if anchored.len() >= MIN_REVOLUTIONS {
                let obs: Vec<_> = anchored.iter().filter_map(|c| c.flux.as_ref()).collect();
                if let Some(soft) = soft_stack_sector(&obs, size, None, MAX_ERASURE_BITS, None) {
                    res.confidence = Some(soft.confidence_report());
                    res.data = soft.data;
                    res.status = VOTED;
                    res.method = soft.method.to_string();
                    res.verified = true;
                    let matched: Vec<&Candidate> = usable
                        .iter()
                        .copied()
                        .filter(|c| c.data == res.data)
                        .collect();
                    res.agreement = matched.len();
                    let srcs = if matched.is_empty() {
                        &anchored
                    } else {
                        &matched
                    };
                    res.sources = srcs
                        .iter()
                        .map(|c| Contribution {
                            source: c.source.clone(),
                            rev: c.rev,
                        })
                        .collect();
                    return res;
                }
            }
        }
    }

    let vals: Vec<&[u8]> = usable.iter().map(|c| c.data.as_slice()).collect();
    let (data_slice, agree) = largest_cluster(&vals);
    let data = data_slice.to_vec();
    res.sources = usable
        .iter()
        .filter(|c| c.data == data)
        .map(|c| Contribution {
            source: c.source.clone(),
            rev: c.rev,
        })
        .collect();
    res.data = data;
    res.status = UNRESOLVED;
    res.agreement = agree;
    res
}

pub fn stack(
    candidates: &[Candidate],
    expected: &[SectorKey],
    sizes: &HashMap<SectorKey, usize>,
    order: &[PathBuf],
    vote: bool,
    soft_flux_enabled: bool,
) -> StackResult {
    let ranking = rank_sources(candidates, order);
    let rank: HashMap<&PathBuf, usize> = ranking.iter().enumerate().map(|(i, p)| (p, i)).collect();
    let fallback_rank = ranking.len();

    let mut groups: HashMap<SectorKey, Vec<&Candidate>> = HashMap::new();
    for cand in candidates {
        groups.entry(cand.key()).or_default().push(cand);
    }
    for group in groups.values_mut() {
        group.sort_by_key(|c| (rank.get(&c.source).copied().unwrap_or(fallback_rank), c.rev));
    }

    let resolutions: Vec<Resolution> = expected
        .iter()
        .map(|&key| {
            let sz = sizes[&key];
            let grp = groups.get(&key).map(Vec::as_slice).unwrap_or(&[]);
            resolve(key, sz, grp, vote, soft_flux_enabled)
        })
        .collect();

    let mut supplied: HashMap<PathBuf, usize> = order.iter().map(|p| (p.clone(), 0)).collect();
    let mut sole_source: HashMap<PathBuf, usize> = order.iter().map(|p| (p.clone(), 0)).collect();
    for res in &resolutions {
        if !res.resolved() {
            continue;
        }
        let paths: HashSet<&PathBuf> = res.sources.iter().map(|c| &c.source).collect();
        for &p in &paths {
            *supplied.entry(p.clone()).or_insert(0) += 1;
        }
        if paths.len() == 1 {
            let p = *paths.iter().next().unwrap();
            *sole_source.entry(p.clone()).or_insert(0) += 1;
        }
    }

    StackResult {
        resolutions,
        ranking,
        supplied,
        sole_source,
    }
}
