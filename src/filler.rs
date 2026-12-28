pub const FILLER: &[u8; 16] = b"-=[BAD SECTOR]=-";

pub fn is_filler(data: &[u8]) -> bool {
    let n = data.len();
    if n < FILLER.len() || n % FILLER.len() != 0 {
        return false;
    }
    data.chunks_exact(FILLER.len()).all(|c| c == FILLER)
}

pub fn make_filler(size: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(size);
    let reps = size / FILLER.len();
    for _ in 0..reps {
        out.extend_from_slice(FILLER);
    }
    out.resize(size, 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filler_detection_and_generation() {
        assert!(is_filler(FILLER));
        assert!(is_filler(&make_filler(512)));
        let mut extended = make_filler(512);
        extended.push(0);
        assert!(!is_filler(&extended));
        assert!(!is_filler(&[]));
        assert!(!is_filler(&vec![0u8; 512]));
        let short = make_filler(20);
        assert_eq!(short.len(), 20);
        assert_eq!(&short[..16], FILLER);
        assert_eq!(&short[16..], &[0, 0, 0, 0]);
    }
}
