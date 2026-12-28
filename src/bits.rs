/// MSB-first packed bit vector matching Python `bitarray(endian='big')`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BitVec {
    data: Vec<u8>,
    len: usize,
}

impl BitVec {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(bits: usize) -> Self {
        Self {
            data: Vec::with_capacity(bits.div_ceil(8)),
            len: 0,
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self {
            data: bytes.to_vec(),
            len: bytes.len() * 8,
        }
    }

    pub fn from_bytes_truncated(bytes: &[u8], bit_len: usize) -> Self {
        let mut bv = Self::from_bytes(bytes);
        bv.truncate(bit_len);
        bv
    }

    pub fn from_bit_str(s: &str) -> Self {
        let mut bv = Self::with_capacity(s.len());
        for b in s.bytes() {
            match b {
                b'0' => bv.push(false),
                b'1' => bv.push(true),
                _ => {}
            }
        }
        bv
    }

    pub fn zeros(bit_len: usize) -> Self {
        Self {
            data: vec![0u8; bit_len.div_ceil(8)],
            len: bit_len,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn push(&mut self, bit: bool) {
        let rem = self.len & 7;
        if rem == 0 {
            self.data.push(if bit { 0x80 } else { 0 });
        } else if bit {
            let idx = self.len >> 3;
            self.data[idx] |= 1u8 << (7 - rem);
        }
        self.len += 1;
    }

    #[inline]
    pub fn get(&self, idx: usize) -> bool {
        debug_assert!(idx < self.len);
        ((self.data[idx >> 3] >> (7 - (idx & 7))) & 1) != 0
    }

    #[inline]
    pub fn set(&mut self, idx: usize, val: bool) {
        debug_assert!(idx < self.len);
        let mask = 1u8 << (7 - (idx & 7));
        if val {
            self.data[idx >> 3] |= mask;
        } else {
            self.data[idx >> 3] &= !mask;
        }
    }

    #[inline]
    pub fn toggle(&mut self, idx: usize) {
        debug_assert!(idx < self.len);
        self.data[idx >> 3] ^= 1u8 << (7 - (idx & 7));
    }

    pub fn truncate(&mut self, new_len: usize) {
        if new_len >= self.len {
            return;
        }
        self.len = new_len;
        let bytes = new_len.div_ceil(8);
        self.data.truncate(bytes);
        let rem = new_len & 7;
        if rem != 0 {
            let mask = !((1u8 << (8 - rem)) - 1);
            if let Some(last) = self.data.last_mut() {
                *last &= mask;
            }
        }
    }

    pub fn extend_from_bytes(&mut self, bytes: &[u8]) {
        if self.len & 7 == 0 {
            self.data.extend_from_slice(bytes);
            self.len += bytes.len() * 8;
        } else {
            let shift = self.len & 7;
            let inv = 8 - shift;
            self.data.reserve(bytes.len());
            for &b in bytes {
                if let Some(last) = self.data.last_mut() {
                    *last |= b >> shift;
                }
                self.data.push(b << inv);
            }
            self.len += bytes.len() * 8;
        }
    }

    pub fn extend_from_bitvec(&mut self, other: &BitVec) {
        let full_bytes = other.len >> 3;
        if full_bytes > 0 {
            self.extend_from_bytes(&other.data[..full_bytes]);
        }
        let rem_start = full_bytes * 8;
        for i in rem_start..other.len {
            self.push(other.get(i));
        }
    }

    pub fn extend_repeat(&mut self, pattern: &BitVec, times: usize) {
        for _ in 0..times {
            self.extend_from_bitvec(pattern);
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = self.data.clone();
        let rem = self.len & 7;
        if rem != 0 {
            if let Some(last) = out.last_mut() {
                *last &= !((1u8 << (8 - rem)) - 1);
            }
        }
        out
    }

    /// Extract `bit_len` bits starting at `start` into MSB-first bytes (zero-padded at the tail),
    /// matching Python's `bitarray[start:start + bit_len].tobytes()`.
    pub fn slice_to_bytes(&self, start: usize, bit_len: usize) -> Vec<u8> {
        if start >= self.len || bit_len == 0 {
            return Vec::new();
        }
        let n = bit_len.min(self.len - start);
        let out_bytes = n.div_ceil(8);
        let byte_start = start >> 3;
        let shift = start & 7;
        let mut out = vec![0u8; out_bytes];
        if shift == 0 {
            out.copy_from_slice(&self.data[byte_start..byte_start + out_bytes]);
        } else {
            let inv = 8 - shift;
            let data_len = self.data.len();
            for (i, dst) in out.iter_mut().enumerate() {
                let hi = self.data[byte_start + i] << shift;
                let lo = if byte_start + i + 1 < data_len {
                    self.data[byte_start + i + 1] >> inv
                } else {
                    0
                };
                *dst = hi | lo;
            }
        }
        let rem = n & 7;
        if rem != 0 {
            let mask = !((1u8 << (8 - rem)) - 1);
            if let Some(last) = out.last_mut() {
                *last &= mask;
            }
        }
        out
    }

    #[must_use]
    pub fn slice(&self, start: usize, bit_len: usize) -> BitVec {
        if start >= self.len || bit_len == 0 {
            return BitVec::new();
        }
        let n = bit_len.min(self.len - start);
        let bytes = self.slice_to_bytes(start, n);
        BitVec {
            data: bytes,
            len: n,
        }
    }

    pub fn byte_reverse(&mut self) {
        for b in &mut self.data {
            *b = b.reverse_bits();
        }
    }

    #[must_use]
    pub fn rotate_left(&self, shift: usize) -> BitVec {
        if self.len == 0 {
            return BitVec::new();
        }
        let s = shift % self.len;
        if s == 0 {
            return self.clone();
        }
        let mut out = self.slice(s, self.len - s);
        out.extend_from_bitvec(&self.slice(0, s));
        out
    }

    /// Return all bit offsets where `pattern` occurs within `[range_start, range_end)`.
    /// Overlapping matches are returned in ascending order, matching Python `bitarray.search()`.
    pub fn search_range(
        &self,
        pattern: &BitVec,
        range_start: usize,
        range_end: usize,
    ) -> Vec<usize> {
        let plen = pattern.len();
        let end = range_end.min(self.len);
        if plen == 0 || end <= range_start || end - range_start < plen {
            return Vec::new();
        }
        if plen <= 64 {
            let mask = if plen == 64 {
                u64::MAX
            } else {
                (1u64 << plen) - 1
            };
            let mut target = 0u64;
            for i in 0..plen {
                target = (target << 1) | u64::from(pattern.get(i));
            }
            let mut matches = Vec::new();
            let mut acc = 0u64;
            let mut filled = 0usize;
            let mut pos = range_start;

            // Align to byte boundary first.
            while pos < end && (pos & 7) != 0 {
                acc = ((acc << 1) | u64::from(self.get(pos))) & mask;
                filled += 1;
                pos += 1;
                if filled >= plen && acc == target {
                    matches.push(pos - plen);
                }
            }

            // Fast byte-at-a-time loop in the aligned middle.
            let full_byte_end = end & !7;
            let mut byte_idx = pos >> 3;
            let end_byte_idx = full_byte_end >> 3;
            while byte_idx < end_byte_idx {
                let b = self.data[byte_idx];
                let base_pos = byte_idx << 3;
                for bit_i in 0..8 {
                    let bit = u64::from((b >> (7 - bit_i)) & 1);
                    acc = ((acc << 1) | bit) & mask;
                    filled += 1;
                    if filled >= plen && acc == target {
                        matches.push(base_pos + bit_i + 1 - plen);
                    }
                }
                byte_idx += 1;
            }
            pos = full_byte_end;

            // Remaining tail bits.
            while pos < end {
                acc = ((acc << 1) | u64::from(self.get(pos))) & mask;
                filled += 1;
                pos += 1;
                if filled >= plen && acc == target {
                    matches.push(pos - plen);
                }
            }
            matches
        } else {
            let mut matches = Vec::new();
            for start in range_start..=(end - plen) {
                if (0..plen).all(|i| self.get(start + i) == pattern.get(i)) {
                    matches.push(start);
                }
            }
            matches
        }
    }

    pub fn search(&self, pattern: &BitVec) -> Vec<usize> {
        self.search_range(pattern, 0, self.len)
    }
}

const fn build_crc16_table() -> [u16; 256] {
    let mut table = [0u16; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = (i as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

const CRC16_TABLE: [u16; 256] = build_crc16_table();

/// CRC-16/CCITT-FALSE (poly 0x1021, init 0xFFFF, no reflect, no final XOR).
pub fn crc16_ccitt(data: &[u8]) -> u16 {
    crc16_ccitt_update(0xFFFF, data)
}

pub fn crc16_ccitt_update(mut crc: u16, data: &[u8]) -> u16 {
    for &b in data {
        crc = (crc << 8) ^ CRC16_TABLE[((crc >> 8) as u8 ^ b) as usize];
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitvec_slice_and_search() {
        let mut bv = BitVec::from_bytes(&[0x44, 0x89, 0x44, 0x89, 0x44, 0x89]);
        bv.extend_from_bytes(&[0x55, 0xAA]);
        let pat = BitVec::from_bytes(&[0x44, 0x89, 0x44, 0x89]);
        assert_eq!(bv.search(&pat), vec![0, 16]);
        assert_eq!(bv.slice_to_bytes(8, 16), vec![0x89, 0x44]);
        assert_eq!(bv.slice_to_bytes(1, 8), vec![0x89]);
    }

    #[test]
    fn crc16_ccitt_check_vector() {
        assert_eq!(crc16_ccitt(b"123456789"), 0x29B1);
        let mut msg = b"123456789".to_vec();
        msg.extend_from_slice(&0x29B1u16.to_be_bytes());
        assert_eq!(crc16_ccitt(&msg), 0);
    }
}
