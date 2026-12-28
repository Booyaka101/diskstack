use crate::bits::{crc16_ccitt, BitVec};
use crate::filler::make_filler;
use crate::flux::{cue_flux, Flux, MasterTrack, Pll, PllTrack};

pub const MARK_IAM: u8 = 0xfc;
pub const MARK_IDAM: u8 = 0xfe;
pub const MARK_DAM: u8 = 0xfb;
pub const MARK_DDAM: u8 = 0xf8;
pub const MARK_DAM_TRS80_DIR: u8 = 0xfa;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IbmMode {
    Fm,
    Mfm,
}

impl IbmMode {
    pub fn codec_name(self) -> &'static str {
        match self {
            Self::Fm => "ibm.fm",
            Self::Mfm => "ibm.mfm",
        }
    }
}

pub fn sync_bytes(dat: u8, clk: u8) -> [u8; 2] {
    let mut x = 0u16;
    for i in 0..8 {
        x <<= 1;
        x |= u16::from((clk >> (7 - i)) & 1);
        x <<= 1;
        x |= u16::from((dat >> (7 - i)) & 1);
    }
    x.to_be_bytes()
}

pub fn mfm_sync_pattern() -> BitVec {
    BitVec::from_bytes(&[0x44, 0x89, 0x44, 0x89, 0x44, 0x89])
}

pub fn fm_sync_prefix_pattern() -> BitVec {
    let s = sync_bytes(0xf8, 0xc7);
    BitVec::from_bytes_truncated(&[0xaa, 0xaa, s[0], s[1]], 16 + 10)
}

#[inline]
pub fn decode_pair(x: u8, y: u8) -> u8 {
    let mut v = ((u16::from(x) << 8) | u16::from(y)) & 0x5555;
    v = (v | (v >> 1)) & 0x3333;
    v = (v | (v >> 2)) & 0x0F0F;
    ((v | (v >> 4)) & 0x00FF) as u8
}

pub fn decode(dat: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(dat.len() / 2);
    for pair in dat.chunks_exact(2) {
        out.push(decode_pair(pair[0], pair[1]));
    }
    out
}

pub fn encode(dat: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(dat.len() * 2);
    for &b in dat {
        let mut y = 0u16;
        for i in 0..8 {
            y <<= 2;
            y |= u16::from((b >> (7 - i)) & 1);
        }
        out.extend_from_slice(&y.to_be_bytes());
    }
    out
}

pub fn fm_encode(dat: &[u8]) -> Vec<u8> {
    dat.iter()
        .map(|&x| if (x & 0xaa) == 0 { x | 0xaa } else { x })
        .collect()
}

pub fn mfm_encode(dat: &[u8]) -> Vec<u8> {
    let mut y = 0u32;
    let mut out = Vec::with_capacity(dat.len());
    for &x in dat {
        y = (y << 8) | u32::from(x);
        if (x & 0xaa) == 0 {
            y |= !((y >> 1) | (y << 1)) & 0xaaaa;
        }
        y &= 0xff;
        out.push(y as u8);
    }
    out
}

pub fn sec_sz(n: u8) -> usize {
    if n <= 7 {
        128usize << n
    } else {
        128usize << 8
    }
}

pub fn sec_map(
    nsec: usize,
    interleave: usize,
    cskew: usize,
    hskew: usize,
    cyl: usize,
    head: usize,
) -> Vec<usize> {
    let mut map = vec![usize::MAX; nsec];
    if nsec == 0 {
        return map;
    }
    let mut pos = (cyl * cskew + head * hskew) % nsec;
    for i in 0..nsec {
        while map[pos] != usize::MAX {
            pos = (pos + 1) % nsec;
        }
        map[pos] = i;
        pos = (pos + interleave) % nsec;
    }
    map
}

#[derive(Debug, Clone)]
pub struct Idam {
    pub start: usize,
    pub end: usize,
    pub crc: u16,
    pub c: u8,
    pub h: u8,
    pub r: u8,
    pub n: u8,
}

#[derive(Debug, Clone)]
pub struct Dam {
    pub start: usize,
    pub end: usize,
    pub crc: u16,
    pub mark: u8,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct IbmSector {
    pub idam: Idam,
    pub dam: Dam,
}

impl IbmSector {
    pub fn start(&self) -> usize {
        self.idam.start
    }

    pub fn crc(&self) -> u16 {
        self.idam.crc | self.dam.crc
    }

    fn shift_left(&mut self, delta: usize) {
        self.idam.start = self.idam.start.saturating_sub(delta);
        self.idam.end = self.idam.end.saturating_sub(delta);
        self.dam.start = self.dam.start.saturating_sub(delta);
        self.dam.end = self.dam.end.saturating_sub(delta);
    }
}

#[derive(Debug, Clone, Copy)]
pub struct IbmTrackSpec {
    pub mode: IbmMode,
    pub secs: usize,
    pub bps: usize,
    pub id0: u8,
    pub interleave: usize,
    pub cskew: usize,
    pub hskew: usize,
    pub rpm: usize,
    pub rate: usize,
    pub gap1: Option<usize>,
    pub gap2: Option<usize>,
    pub gap3: Option<usize>,
    pub gap4a: Option<usize>,
    pub iam: bool,
}

impl IbmTrackSpec {
    pub fn sec_n(&self) -> u8 {
        let mut s = 0u8;
        while (128usize << s) < self.bps && s < 6 {
            s += 1;
        }
        s
    }
}

#[derive(Debug, Clone)]
pub struct IbmTrack {
    pub cyl: usize,
    pub head: usize,
    pub mode: IbmMode,
    pub time_per_rev: f64,
    pub clock: f64,
    pub gap_presync: usize,
    pub gapbyte: u8,
    pub iam_pos: Option<usize>,
    pub sectors: Vec<IbmSector>,
}

impl IbmTrack {
    pub fn from_spec(spec: &IbmTrackSpec, cyl: usize, head: usize) -> Self {
        let (gap_presync, gapbyte, def_g1, def_g2, def_g3_tbl, def_g4a, synclen) = match spec.mode {
            IbmMode::Fm => (
                6,
                0xff,
                26,
                11,
                [27, 42, 58, 138, 255, 255, 255, 255],
                40,
                1,
            ),
            IbmMode::Mfm => (
                12,
                0x4e,
                50,
                22,
                [32, 54, 84, 116, 255, 255, 255, 255],
                80,
                4,
            ),
        };
        let nsec = spec.secs;
        let sec_n = spec.sec_n();
        let gap1 = if spec.iam {
            Some(spec.gap1.unwrap_or(def_g1))
        } else {
            None
        };
        let mut gap2 = spec.gap2.unwrap_or(def_g2);
        let mut gap3 = spec.gap3.unwrap_or(0);
        let mut gap4a = spec.gap4a.unwrap_or(def_g4a);

        let mut idx_sz = gap4a;
        if let Some(g1) = gap1 {
            idx_sz += gap_presync + synclen + g1;
        }
        let idam_sz = gap_presync + synclen + 4 + 2 + gap2;
        let dam_sz_pre = gap_presync + synclen;
        let dam_sz_post = 2 + gap3;

        let mut tracklen = idx_sz + (idam_sz + dam_sz_pre + dam_sz_post) * nsec;
        tracklen += nsec * (128usize << sec_n);
        tracklen *= 16;

        let rpm = spec.rpm;
        let mut rate = spec.rate;
        if rate == 0 {
            let range = if spec.mode == IbmMode::Mfm {
                1..4
            } else {
                0..2
            };
            let mut chosen = range.end - 1;
            for i in range {
                let mut maxlen = (50000 * 300 / rpm) << i;
                maxlen += maxlen * 3 / 100;
                if tracklen < maxlen {
                    chosen = i;
                    break;
                }
            }
            rate = 125 << chosen;
        }

        if spec.mode == IbmMode::Mfm && spec.gap2.is_none() && rate >= 1000 {
            gap2 = 41;
            tracklen += 16 * nsec * (gap2 - def_g2);
        }

        let mut tracklen_bc = rate * 400 * 300 / rpm;

        if nsec != 0 && spec.gap3.is_none() {
            let space = tracklen_bc.saturating_sub(tracklen);
            gap3 = (space / (16 * nsec)).min(def_g3_tbl[sec_n as usize]);
            tracklen += 16 * nsec * gap3;
        }

        let mut pre_index_sz = tracklen_bc / 100;
        if nsec != 0 {
            pre_index_sz = pre_index_sz.saturating_sub(gap3 * 16);
        }
        tracklen += pre_index_sz;

        if tracklen > tracklen_bc && spec.gap4a.is_none() {
            let new_gap4a = gap4a / 2;
            tracklen -= gap4a - new_gap4a;
            gap4a = new_gap4a;
        }
        tracklen_bc = tracklen_bc.max(tracklen);

        let time_per_rev = 60.0 / (rpm as f64);
        let clock = time_per_rev / (tracklen_bc as f64);

        let mut pos = gap4a;
        let iam_pos = if let Some(g1) = gap1 {
            pos += gap_presync;
            let p = pos * 16;
            pos += synclen + g1;
            Some(p)
        } else {
            None
        };

        let mut sectors = Vec::with_capacity(nsec);
        let size = 128usize << sec_n;
        let filler = make_filler(size);
        for sec in sec_map(nsec, spec.interleave, spec.cskew, spec.hskew, cyl, head) {
            pos += gap_presync;
            let idam = Idam {
                start: pos * 16,
                end: (pos + synclen + 4 + 2) * 16,
                crc: 0xffff,
                c: cyl as u8,
                h: head as u8,
                r: spec.id0 + (sec as u8),
                n: sec_n,
            };
            pos += synclen + 4 + 2 + gap2 + gap_presync;
            let dam = Dam {
                start: pos * 16,
                end: (pos + synclen + size + 2) * 16,
                crc: 0xffff,
                mark: MARK_DAM,
                data: filler.clone(),
            };
            sectors.push(IbmSector { idam, dam });
            pos += synclen + size + 2 + gap3;
        }

        Self {
            cyl,
            head,
            mode: spec.mode,
            time_per_rev,
            clock,
            gap_presync,
            gapbyte,
            iam_pos,
            sectors,
        }
    }

    pub fn set_img_track(&mut self, tdat: &[u8]) -> usize {
        self.sectors.sort_by_key(|s| s.idam.r);
        let totsize: usize = self.sectors.iter().map(|s| s.dam.data.len()).sum();
        let mut pos = 0usize;
        for s in &mut self.sectors {
            s.idam.crc = 0;
            s.dam.crc = 0;
            let sz = s.dam.data.len();
            let mut buf = vec![0u8; sz];
            if pos < tdat.len() {
                let avail = (tdat.len() - pos).min(sz);
                buf[..avail].copy_from_slice(&tdat[pos..pos + avail]);
            }
            s.dam.data = buf;
            pos += sz;
        }
        self.sectors.sort_by_key(|s| s.start());
        totsize
    }

    pub fn get_img_track(&self) -> Vec<u8> {
        let mut secs: Vec<&IbmSector> = self.sectors.iter().collect();
        secs.sort_by_key(|s| s.idam.r);
        let mut out = Vec::new();
        for s in secs {
            out.extend_from_slice(&s.dam.data);
        }
        out
    }

    pub fn master_track(&self) -> MasterTrack {
        let mut t: Vec<u8> = Vec::new();
        let emit_gap = |buf: &mut Vec<u8>, target_start: usize, presync: usize, gbyte: u8| {
            let start = (target_start / 16).saturating_sub(presync);
            let gap = start.saturating_sub(buf.len() / 2);
            buf.extend_from_slice(&encode(&vec![gbyte; gap]));
            buf.extend_from_slice(&encode(&vec![0u8; presync]));
        };

        // Emit IAM if present and before sectors.
        let mut iam_emitted = self.iam_pos.is_none();
        let mut secs = self.sectors.clone();
        secs.sort_by_key(|s| s.start());

        for s in &secs {
            if let Some(ip) = self.iam_pos {
                if !iam_emitted && ip <= s.start() {
                    emit_gap(&mut t, ip, self.gap_presync, self.gapbyte);
                    match self.mode {
                        IbmMode::Mfm => {
                            t.extend_from_slice(&[0x52, 0x24, 0x52, 0x24, 0x52, 0x24]);
                            t.extend_from_slice(&encode(&[MARK_IAM]));
                        }
                        IbmMode::Fm => {
                            t.extend_from_slice(&sync_bytes(MARK_IAM, 0xd7));
                        }
                    }
                    iam_emitted = true;
                }
            }
            emit_gap(&mut t, s.idam.start, self.gap_presync, self.gapbyte);
            match self.mode {
                IbmMode::Mfm => {
                    t.extend_from_slice(&[0x44, 0x89, 0x44, 0x89, 0x44, 0x89]);
                    let mut idam = vec![
                        0xa1, 0xa1, 0xa1, MARK_IDAM, s.idam.c, s.idam.h, s.idam.r, s.idam.n,
                    ];
                    let crc = crc16_ccitt(&idam);
                    idam.extend_from_slice(&crc.to_be_bytes());
                    t.extend_from_slice(&encode(&idam[3..]));

                    emit_gap(&mut t, s.dam.start, self.gap_presync, self.gapbyte);
                    t.extend_from_slice(&[0x44, 0x89, 0x44, 0x89, 0x44, 0x89]);
                    let mut dam = Vec::with_capacity(6 + s.dam.data.len());
                    dam.extend_from_slice(&[0xa1, 0xa1, 0xa1, s.dam.mark]);
                    dam.extend_from_slice(&s.dam.data);
                    let crc = crc16_ccitt(&dam);
                    dam.extend_from_slice(&crc.to_be_bytes());
                    t.extend_from_slice(&encode(&dam[3..]));
                }
                IbmMode::Fm => {
                    let mut idam = vec![MARK_IDAM, s.idam.c, s.idam.h, s.idam.r, s.idam.n];
                    let crc = crc16_ccitt(&idam);
                    idam.extend_from_slice(&crc.to_be_bytes());
                    t.extend_from_slice(&sync_bytes(idam[0], 0xc7));
                    t.extend_from_slice(&encode(&idam[1..]));

                    emit_gap(&mut t, s.dam.start, self.gap_presync, self.gapbyte);
                    let mut dam = Vec::with_capacity(3 + s.dam.data.len());
                    dam.push(s.dam.mark);
                    dam.extend_from_slice(&s.dam.data);
                    let crc = crc16_ccitt(&dam);
                    dam.extend_from_slice(&crc.to_be_bytes());
                    t.extend_from_slice(&sync_bytes(dam[0], 0xc7));
                    t.extend_from_slice(&encode(&dam[1..]));
                }
            }
        }

        let tlen = ((self.time_per_rev / self.clock) as usize) / 16;
        let gap = tlen.saturating_sub(t.len() / 2);
        t.extend_from_slice(&encode(&vec![self.gapbyte; gap]));

        let encoded = match self.mode {
            IbmMode::Fm => fm_encode(&t),
            IbmMode::Mfm => mfm_encode(&t),
        };
        MasterTrack::new(BitVec::from_bytes(&encoded), self.time_per_rev)
    }
}

fn rebase_sectors(sectors: &mut [IbmSector], revolutions: &[usize]) {
    sectors.sort_by_key(|s| s.start());
    let mut rev_iter = revolutions.iter().copied();
    let mut p = 0usize;
    let mut n = rev_iter.next().unwrap_or(usize::MAX);
    for s in sectors.iter_mut() {
        while s.start() >= n {
            p = n;
            n = match rev_iter.next() {
                Some(v) => n.saturating_add(v),
                None => usize::MAX,
            };
        }
        s.shift_left(p);
    }
    sectors.sort_by_key(|s| s.start());
}

fn decode_ibm_raw(raw: &PllTrack, mode: IbmMode, rebase: bool) -> Vec<IbmSector> {
    let bits = &raw.bits;
    let is_mfm = mode == IbmMode::Mfm;
    let prefix_bytes: usize = if is_mfm { 4 } else { 1 };
    let idam_bytes: usize = if is_mfm { 10 } else { 7 };
    let sync_pat = if is_mfm {
        mfm_sync_pattern()
    } else {
        fm_sync_prefix_pattern()
    };

    let mut sectors = Vec::new();
    let mut idam: Option<Idam> = None;

    for raw_offs in bits.search(&sync_pat) {
        let offs = if is_mfm { raw_offs } else { raw_offs + 16 };
        let mark_off = if is_mfm { offs + 3 * 16 } else { offs };
        if bits.len() < mark_off + 16 {
            continue;
        }
        let mark = decode(&bits.slice_to_bytes(mark_off, 16))[0];
        if !is_mfm {
            let clock = decode(&bits.slice_to_bytes(offs - 1, 16))[0];
            if clock != 0xc7 {
                continue;
            }
        }
        if mark == MARK_IDAM {
            let (s, e) = (offs, offs + idam_bytes * 16);
            if bits.len() < e {
                continue;
            }
            let b = decode(&bits.slice_to_bytes(s, idam_bytes * 16));
            let crc = crc16_ccitt(&b);
            idam = Some(Idam {
                start: s,
                end: e,
                crc,
                c: b[prefix_bytes],
                h: b[prefix_bytes + 1],
                r: b[prefix_bytes + 2],
                n: b[prefix_bytes + 3],
            });
        } else if mark == MARK_DAM || mark == MARK_DDAM || (!is_mfm && mark == MARK_DAM_TRS80_DIR) {
            if let Some(id) = idam.as_ref() {
                if (offs as isize) - (id.end as isize) > 1000 {
                    if is_mfm {
                        idam = None;
                    }
                    continue;
                }
                if id.n > 10 {
                    continue;
                }
                let sz = 128usize << id.n;
                let (s, e) = (offs, offs + (prefix_bytes + sz + 2) * 16);
                if bits.len() < e {
                    continue;
                }
                let b = decode(&bits.slice_to_bytes(s, (prefix_bytes + sz + 2) * 16));
                let crc = crc16_ccitt(&b);
                let dam = Dam {
                    start: s,
                    end: e,
                    crc,
                    mark,
                    data: b[prefix_bytes..prefix_bytes + sz].to_vec(),
                };
                sectors.push(IbmSector {
                    idam: id.clone(),
                    dam,
                });
                idam = None;
            }
        }
    }

    if rebase {
        rebase_sectors(&mut sectors, &raw.revolutions);
    } else {
        sectors.sort_by_key(|s| s.start());
    }
    sectors
}

pub fn mfm_decode_raw(raw: &PllTrack, rebase: bool) -> Vec<IbmSector> {
    decode_ibm_raw(raw, IbmMode::Mfm, rebase)
}

pub fn fm_decode_raw(raw: &PllTrack, rebase: bool) -> Vec<IbmSector> {
    decode_ibm_raw(raw, IbmMode::Fm, rebase)
}

fn dedupe_sectors(areas: Vec<IbmSector>) -> Vec<IbmSector> {
    let mut out: Vec<IbmSector> = Vec::new();
    for a in areas {
        let mut dupe = false;
        for sec in &mut out {
            if sec.start().abs_diff(a.start()) < 1000 {
                if sec.crc() != 0 && a.crc() == 0 {
                    *sec = a.clone();
                }
                dupe = true;
                break;
            }
        }
        if !dupe {
            out.push(a);
        }
    }
    out.sort_by_key(|s| s.start());
    out
}

/// Port of Greaseweazle `IBMTrack_Scan.decode_flux`, returning deduped sectors from the best mode/rate/rpm.
pub fn scan_ibm_track(flux: &Flux, pll: Option<&Pll>) -> Vec<IbmSector> {
    let Ok(cued) = cue_flux(flux, None) else {
        return Vec::new();
    };
    let mut best: Vec<IbmSector> = Vec::new();
    let mut best_good = 0usize;

    for &rpm in &[300usize, 360] {
        let time_per_rev = 60.0 / (rpm as f64);
        for &rate in &[125usize, 250, 500] {
            let clock = 5e-4 / (rate as f64);
            let raw = PllTrack::new(clock, &cued, Some(time_per_rev), pll, None);
            for mode in [IbmMode::Mfm, IbmMode::Fm] {
                let decoded = match mode {
                    IbmMode::Mfm => mfm_decode_raw(&raw, true),
                    IbmMode::Fm => fm_decode_raw(&raw, true),
                };
                let deduped = dedupe_sectors(decoded);
                let good = deduped.iter().filter(|s| s.crc() == 0).count();
                if good > best_good {
                    best_good = good;
                    best = deduped;
                }
            }
        }
    }
    best
}
