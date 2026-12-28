use std::fmt;

use crate::bits::BitVec;
use crate::error::{DiskStackError, Result};

#[derive(Debug, Clone)]
pub struct Flux {
    pub index_list: Vec<f64>,
    pub list: Vec<f64>,
    pub sample_freq: f64,
    pub index_cued: bool,
    pub splice: Option<f64>,
}

impl Flux {
    pub fn new(index_list: Vec<f64>, list: Vec<f64>, sample_freq: f64, index_cued: bool) -> Self {
        Self {
            index_list,
            list,
            sample_freq,
            index_cued,
            splice: None,
        }
    }

    pub fn cue_at_index(&mut self) -> Result<()> {
        if self.index_cued {
            return Ok(());
        }
        if self.index_list.len() < 2 {
            return Err(DiskStackError::new(
                "Not enough revolutions of flux data to cue at index.\n\
                 Try dumping more revolutions (larger --revs value).",
            ));
        }
        let mut to_index = self.index_list[0];
        let mut split_idx = None;
        for (i, &val) in self.list.iter().enumerate() {
            to_index -= val;
            if to_index < 0.0 {
                split_idx = Some(i);
                break;
            }
        }
        if let Some(i) = split_idx {
            let mut next_list = Vec::with_capacity(self.list.len() - i);
            next_list.push(-to_index);
            next_list.extend_from_slice(&self.list[i + 1..]);
            self.list = next_list;
        } else {
            self.list.clear();
        }
        self.index_list.remove(0);
        self.index_cued = true;
        Ok(())
    }

    pub fn set_nr_revs(&mut self, revs: usize) -> Result<()> {
        self.cue_at_index()?;
        if self.index_list.is_empty() {
            return Err(DiskStackError::new(
                "Need at least one revolution to adjust # revolutions",
            ));
        }
        if self.index_list.len() > revs {
            self.index_list.truncate(revs);
            let mut to_index: f64 = self.index_list.iter().sum();
            for (i, &val) in self.list.iter().enumerate() {
                to_index -= val;
                if to_index < 0.0 {
                    self.list.truncate(i);
                    break;
                }
            }
        }
        while self.index_list.len() < revs {
            let nr = (revs - self.index_list.len()).min(self.index_list.len());
            let mut to_index: f64 = self.index_list[..nr].iter().sum();
            let mut cut = self.list.len();
            for (i, &val) in self.list.iter().enumerate() {
                to_index -= val;
                if to_index < 0.0 {
                    to_index += val;
                    cut = i;
                    break;
                }
            }
            if !self.list.is_empty() {
                let mut next_list = Vec::with_capacity(cut + self.list.len());
                next_list.extend_from_slice(&self.list[..cut]);
                next_list.push(to_index + self.list[0]);
                next_list.extend_from_slice(&self.list[1..]);
                self.list = next_list;
            }
            let prefix: Vec<f64> = self.index_list[..nr].to_vec();
            let mut next_idx = Vec::with_capacity(nr + self.index_list.len());
            next_idx.extend_from_slice(&prefix);
            next_idx.extend_from_slice(&self.index_list);
            self.index_list = next_idx;
        }
        Ok(())
    }

    pub fn append(&mut self, other: &Flux) {
        let (f_list, i_list): (Vec<f64>, Vec<f64>) = if self.sample_freq == other.sample_freq {
            (other.list.clone(), other.index_list.clone())
        } else {
            let factor = self.sample_freq / other.sample_freq;
            (
                other.list.iter().map(|&x| x * factor).collect(),
                other.index_list.iter().map(|&x| x * factor).collect(),
            )
        };
        if i_list.is_empty() {
            return;
        }
        let sum_f: f64 = self.list.iter().sum();
        let sum_i: f64 = self.index_list.iter().sum();
        let rev0 = i_list[0] + sum_f - sum_i;
        self.index_list.push(rev0);
        self.index_list.extend_from_slice(&i_list[1..]);
        self.list.extend_from_slice(&f_list);
    }

    pub fn ticks_per_rev(&self) -> f64 {
        let slice = if self.index_cued {
            &self.index_list[..]
        } else if self.index_list.len() > 1 {
            &self.index_list[1..]
        } else {
            &self.index_list[..]
        };
        if slice.is_empty() {
            return 0.0;
        }
        let sum: f64 = slice.iter().sum();
        sum / (slice.len() as f64)
    }

    pub fn time_per_rev(&self) -> f64 {
        self.ticks_per_rev() / self.sample_freq
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pll {
    pub period_adj_pct: i32,
    pub phase_adj_pct: i32,
    pub lowpass_thresh: Option<f64>,
}

impl Default for Pll {
    fn default() -> Self {
        Self {
            period_adj_pct: 5,
            phase_adj_pct: 60,
            lowpass_thresh: None,
        }
    }
}

impl Pll {
    pub fn parse(spec: &str) -> Result<Self> {
        let mut pll = Self::default();
        for part in spec.split(':') {
            let Some((k, v)) = part.split_once('=') else {
                return Err(Self::bad_spec(spec));
            };
            if v.contains('=') {
                return Err(Self::bad_spec(spec));
            }
            match k {
                "period" => {
                    let pct = v.parse::<i32>().map_err(|_| Self::bad_spec(spec))?;
                    if !(0..=100).contains(&pct) {
                        return Err(Self::bad_spec(spec));
                    }
                    pll.period_adj_pct = pct;
                }
                "phase" => {
                    let pct = v.parse::<i32>().map_err(|_| Self::bad_spec(spec))?;
                    if !(0..=100).contains(&pct) {
                        return Err(Self::bad_spec(spec));
                    }
                    pll.phase_adj_pct = pct;
                }
                "lowpass" => {
                    let us = v.parse::<f64>().map_err(|_| Self::bad_spec(spec))?;
                    if !us.is_finite() || us < 0.0 {
                        return Err(Self::bad_spec(spec));
                    }
                    pll.lowpass_thresh = Some(us / 1e6);
                }
                _ => return Err(Self::bad_spec(spec)),
            }
        }
        Ok(pll)
    }

    fn bad_spec(spec: &str) -> DiskStackError {
        DiskStackError::new(format!(
            "Bad --pll '{spec}'. Expected key=value pairs joined by ':', \
             from period=<pct>, phase=<pct>, lowpass=<us>, \
             e.g. --pll period=5:phase=60"
        ))
    }
}

impl fmt::Display for Pll {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "PLL: period_adj={}% phase_adj={}%",
            self.period_adj_pct, self.phase_adj_pct
        )?;
        if let Some(lp) = self.lowpass_thresh {
            write!(f, " lowpass_thresh={:.2}", lp * 1e6)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct MasterTrack {
    pub bits: BitVec,
    pub time_per_rev: f64,
    pub bit_ticks: Option<Vec<f64>>,
    pub splice: usize,
    pub weak: Vec<(usize, usize)>,
}

impl MasterTrack {
    pub fn new(bits: BitVec, time_per_rev: f64) -> Self {
        Self {
            bits,
            time_per_rev,
            bit_ticks: None,
            splice: 0,
            weak: Vec::new(),
        }
    }

    pub fn flux(&self, revs: Option<usize>) -> Flux {
        let mut bits = self.bits.clone();
        let bitlen = bits.len();
        if bitlen == 0 {
            return Flux::new(vec![1.0], Vec::new(), 1.0 / self.time_per_rev, true);
        }
        let mut bit_ticks = self.bit_ticks.clone().unwrap_or_else(|| vec![1.0; bitlen]);
        let ticks_to_index: f64 = bit_ticks.iter().sum();
        if !ticks_to_index.is_finite()
            || ticks_to_index <= 0.0
            || !self.time_per_rev.is_finite()
            || self.time_per_rev <= 0.0
        {
            return Flux::new(Vec::new(), Vec::new(), 40e6, true);
        }

        // Weak regions: insert a flux transition every 32 bitcells.
        for &(s, n) in &self.weak {
            if n < 2 || s + n > bitlen {
                continue;
            }
            let e = s + n;
            for i in 0..n {
                bits.set(s + i, (i & 31) == 0);
            }
            let prev = if s == 0 { bitlen - 1 } else { s - 1 };
            bits.set(s, !bits.get(prev));
            bits.set(e - 1, !(bits.get(e - 2) || bits.get(e % bitlen)));
        }

        let index = (bitlen - (self.splice % bitlen)) % bitlen;
        if index != 0 {
            bits = bits.rotate_left(index);
            bit_ticks.rotate_left(index);
        }
        let splice_at_index = index < 4 || bitlen - index < 4;

        let mut flux_list = Vec::with_capacity(bitlen / 2);
        let mut flux_ticks = 0.0f64;
        for (i, &bt) in bit_ticks.iter().enumerate() {
            flux_ticks += bt;
            if bits.get(i) {
                flux_list.push(flux_ticks);
                flux_ticks = 0.0;
            }
        }

        let nr_revs = revs.unwrap_or(if splice_at_index { 1 } else { 2 }).max(1);
        let base_list = flux_list.clone();
        for _ in 1..nr_revs {
            if !flux_list.is_empty() {
                let mut next = Vec::with_capacity(base_list.len() + flux_list.len());
                next.extend_from_slice(&base_list);
                next.push(flux_ticks + flux_list[0]);
                next.extend_from_slice(&flux_list[1..]);
                flux_list = next;
            }
        }
        let index_list = vec![ticks_to_index; nr_revs];
        let mut f = Flux::new(
            index_list,
            flux_list,
            ticks_to_index / self.time_per_rev,
            true,
        );
        f.splice = Some(bit_ticks[..self.splice.min(bitlen)].iter().sum());
        f
    }
}

#[derive(Debug, Clone)]
pub struct PllTrack {
    pub clock: f64,
    pub time_per_rev: Option<f64>,
    pub bits: BitVec,
    pub time_array: Vec<f64>,
    pub revolutions: Vec<usize>,
}

impl PllTrack {
    pub fn new(
        clock: f64,
        flux: &Flux,
        time_per_rev: Option<f64>,
        pll: Option<&Pll>,
        lowpass_thresh: Option<f64>,
    ) -> Self {
        let default_pll = Pll::default();
        let pll = pll.unwrap_or(&default_pll);
        let clock_max_adj = 0.10;
        let pll_period_adj = f64::from(pll.period_adj_pct) / 100.0;
        let pll_phase_adj = f64::from(pll.phase_adj_pct) / 100.0;
        let effective_lowpass = pll.lowpass_thresh.or(lowpass_thresh);

        let mut freq = flux.sample_freq;
        if let Some(tpr) = time_per_rev {
            freq *= flux.time_per_rev() / tpr;
        }
        if !freq.is_finite() || freq <= 0.0 || !clock.is_finite() || clock <= 0.0 {
            return Self {
                clock,
                time_per_rev,
                bits: BitVec::new(),
                time_array: Vec::new(),
                revolutions: Vec::new(),
            };
        }

        let clock_min = clock * (1.0 - clock_max_adj);
        let clock_max = clock * (1.0 + clock_max_adj);

        let filtered: Vec<f64>;
        let flux_slice: &[f64] = if let Some(thresh) = effective_lowpass {
            let mut out = Vec::with_capacity(flux.list.len() + 1);
            out.push(0.0);
            let mut i = 0usize;
            while i < flux.list.len() {
                let x = flux.list[i];
                i += 1;
                if x / freq <= thresh {
                    let y = if i < flux.list.len() {
                        let v = flux.list[i];
                        i += 1;
                        v
                    } else {
                        0.0
                    };
                    if y <= x {
                        let z = if i < flux.list.len() {
                            let v = flux.list[i];
                            i += 1;
                            v
                        } else {
                            0.0
                        };
                        out.push(x + y + z);
                    } else if let Some(last) = out.last_mut() {
                        *last += x + y;
                    }
                } else {
                    out.push(x);
                }
            }
            filtered = out;
            &filtered
        } else {
            &flux.list
        };

        const MAX_TRACK_BITS: usize = 2_000_000;
        let sum_idx: f64 = flux.index_list.iter().sum();
        let sum_flux: f64 = flux_slice.iter().sum();
        let tail = (sum_idx - sum_flux + clock * freq * 2.0).max(0.0);

        let est_bits = (((sum_idx / freq) / clock).clamp(0.0, 1_000_000.0) as usize) + 128;
        let mut bits = BitVec::with_capacity(est_bits);
        let mut time_array = Vec::with_capacity(est_bits);
        let mut revolutions = Vec::with_capacity(flux.index_list.len());

        let mut idx_pos = 0usize;
        let mut next_index = || -> f64 {
            if idx_pos < flux.index_list.len() {
                let v = flux.index_list[idx_pos] / freq;
                idx_pos += 1;
                v
            } else {
                f64::INFINITY
            }
        };

        let mut nbits = 0usize;
        let mut ticks = 0.0f64;
        let mut cur_clock = clock;
        let mut to_index = next_index();

        for &x in flux_slice.iter().chain(std::iter::once(&tail)) {
            if !x.is_finite() || x < 0.0 {
                continue;
            }
            ticks += x / freq;
            if !ticks.is_finite() {
                break;
            }
            if ticks < cur_clock * 0.5 {
                continue;
            }
            let mut zeros = 0usize;
            loop {
                ticks -= cur_clock;
                if ticks < cur_clock * 0.5 {
                    break;
                }
                if bits.len() >= MAX_TRACK_BITS {
                    break;
                }
                zeros += 1;
                bits.push(false);
            }
            if bits.len() >= MAX_TRACK_BITS {
                break;
            }
            bits.push(true);

            let new_ticks = ticks * (1.0 - pll_phase_adj);
            let adj_clock = cur_clock + (ticks - new_ticks) / ((zeros + 1) as f64);
            for _ in 0..=zeros {
                to_index -= adj_clock;
                if to_index < 0.0 {
                    revolutions.push(nbits);
                    nbits = 0;
                    to_index += next_index();
                }
                nbits += 1;
                time_array.push(adj_clock);
            }

            if zeros <= 3 {
                cur_clock += ticks * pll_period_adj;
            } else {
                cur_clock += (clock - cur_clock) * pll_period_adj;
            }
            cur_clock = cur_clock.clamp(clock_min, clock_max);
            ticks = new_ticks;
        }

        Self {
            clock,
            time_per_rev,
            bits,
            time_array,
            revolutions,
        }
    }

    pub fn rev_bounds(&self) -> Vec<usize> {
        let mut bounds = Vec::with_capacity(self.revolutions.len());
        let mut acc = 0usize;
        for &r in &self.revolutions {
            acc += r;
            bounds.push(acc);
        }
        bounds
    }
}

pub fn revolution_index(bounds: &[usize], offset: usize) -> usize {
    // Matches Python bisect.bisect_right(bounds, offset)
    bounds.partition_point(|&b| b <= offset)
}

pub fn cue_flux(flux: &Flux, revs: Option<usize>) -> Result<Flux> {
    let mut f = flux.clone();
    f.cue_at_index()?;
    if let Some(r) = revs {
        if f.index_list.len() > r {
            f.set_nr_revs(r)?;
        }
    }
    Ok(f)
}
