//! A small QR code encoder for Phone Drop's link (ISO/IEC 18004): byte mode, error correction level M, versions 1 to 10 (up to 213
//! bytes, far more than a link needs). Written here so that showing a link as a code adds no dependency.

/// A finished code: `size` × `size` modules, row by row, `true` dark.
pub struct Qr {
    pub size: usize,
    modules: Vec<bool>,
}

impl Qr {
    pub fn dark(&self, x: usize, y: usize) -> bool {
        self.modules[y * self.size + x]
    }
}

/// Level M per version 1..=10: (error correction codewords per block, blocks in group 1, data codewords each, blocks in group 2,
/// data codewords each). Group 2's blocks are one codeword longer than group 1's.
const BLOCKS_M: [(usize, usize, usize, usize, usize); 10] = [
    (10, 1, 16, 0, 0),
    (16, 1, 28, 0, 0),
    (26, 1, 44, 0, 0),
    (18, 2, 32, 0, 0),
    (24, 2, 43, 0, 0),
    (16, 4, 27, 0, 0),
    (18, 4, 31, 0, 0),
    (22, 2, 38, 2, 39),
    (22, 3, 36, 2, 37),
    (26, 4, 43, 1, 44),
];

/// The centres of the alignment patterns per version (version 1 has none).
const ALIGN: [&[usize]; 10] = [&[], &[6, 18], &[6, 22], &[6, 26], &[6, 30], &[6, 34], &[6, 22, 38], &[6, 24, 42], &[6, 26, 46], &[6, 28, 50]];

fn data_capacity(version: usize) -> usize {
    let (_, n1, d1, n2, d2) = BLOCKS_M[version - 1];
    n1 * d1 + n2 * d2
}

/// Encodes `data` in the smallest version that holds it; `None` when it is longer than version 10 takes.
pub fn encode(data: &[u8]) -> Option<Qr> {
    let version = (1..=10).find(|&v| {
        let count_bits = if v < 10 { 8 } else { 16 };
        4 + count_bits + data.len() * 8 <= data_capacity(v) * 8
    })?;
    let codewords = with_error_correction(version, &data_codewords(version, data));
    let mut best: Option<(u32, Qr)> = None;
    for mask in 0..8 {
        let qr = build(version, &codewords, mask);
        let score = penalty(&qr);
        if best.as_ref().is_none_or(|(s, _)| score < *s) {
            best = Some((score, qr));
        }
    }
    best.map(|(_, qr)| qr)
}

/// Mode, length, the bytes, the terminator and the padding, as codewords.
fn data_codewords(version: usize, data: &[u8]) -> Vec<u8> {
    let capacity = data_capacity(version) * 8;
    let mut bits: Vec<bool> = Vec::with_capacity(capacity);
    let put = |value: usize, n: usize, bits: &mut Vec<bool>| {
        for i in (0..n).rev() {
            bits.push((value >> i) & 1 == 1);
        }
    };
    put(0b0100, 4, &mut bits);
    put(data.len(), if version < 10 { 8 } else { 16 }, &mut bits);
    for &b in data {
        put(b as usize, 8, &mut bits);
    }
    let terminator = (capacity - bits.len()).min(4);
    put(0, terminator, &mut bits);
    while bits.len() % 8 != 0 {
        bits.push(false);
    }
    let mut out: Vec<u8> = bits.chunks(8).map(|c| c.iter().fold(0u8, |acc, &b| (acc << 1) | b as u8)).collect();
    let mut pad = [0xEC, 0x11].into_iter().cycle();
    while out.len() < data_capacity(version) {
        out.push(pad.next().unwrap_or(0xEC));
    }
    out
}

/// Splits the data into blocks, adds each block's Reed-Solomon codewords, and interleaves them as the symbol wants.
fn with_error_correction(version: usize, data: &[u8]) -> Vec<u8> {
    let (ec, n1, d1, n2, d2) = BLOCKS_M[version - 1];
    let generator = rs_generator(ec);
    let mut blocks: Vec<(&[u8], Vec<u8>)> = Vec::new();
    let mut at = 0;
    for len in std::iter::repeat_n(d1, n1).chain(std::iter::repeat_n(d2, n2)) {
        let block = &data[at..at + len];
        at += len;
        blocks.push((block, rs_remainder(block, &generator)));
    }
    let mut out = Vec::new();
    for i in 0..d1.max(d2) {
        for (block, _) in &blocks {
            if let Some(&b) = block.get(i) {
                out.push(b);
            }
        }
    }
    for i in 0..ec {
        for (_, ecc) in &blocks {
            out.push(ecc[i]);
        }
    }
    out
}

/// Multiplication in GF(256) with the QR code's polynomial x⁸ + x⁴ + x³ + x² + 1.
fn gf_mul(a: u8, b: u8) -> u8 {
    let (mut a, mut b, mut r) = (a as u16, b, 0u16);
    while b != 0 {
        if b & 1 == 1 {
            r ^= a;
        }
        a <<= 1;
        if a & 0x100 != 0 {
            a ^= 0x11D;
        }
        b >>= 1;
    }
    r as u8
}

/// The generator polynomial (x - α⁰)(x - α¹)…(x - αⁿ⁻¹), highest term first, its leading 1 left out.
fn rs_generator(degree: usize) -> Vec<u8> {
    let mut g = vec![0u8; degree];
    g[degree - 1] = 1;
    let mut root = 1u8;
    for _ in 0..degree {
        for j in 0..degree {
            g[j] = gf_mul(g[j], root);
            if j + 1 < degree {
                g[j] ^= g[j + 1];
            }
        }
        root = gf_mul(root, 2);
    }
    g
}

fn rs_remainder(data: &[u8], generator: &[u8]) -> Vec<u8> {
    let mut r = vec![0u8; generator.len()];
    for &b in data {
        let factor = b ^ r[0];
        r.rotate_left(1);
        let last = r.len() - 1;
        r[last] = 0;
        for (x, &g) in r.iter_mut().zip(generator) {
            *x ^= gf_mul(g, factor);
        }
    }
    r
}

struct Grid {
    size: usize,
    dark: Vec<bool>,
    function: Vec<bool>,
}

impl Grid {
    fn set(&mut self, x: usize, y: usize, dark: bool) {
        let i = y * self.size + x;
        self.dark[i] = dark;
        self.function[i] = true;
    }
}

fn build(version: usize, codewords: &[u8], mask: u8) -> Qr {
    let size = 17 + 4 * version;
    let mut g = Grid { size, dark: vec![false; size * size], function: vec![false; size * size] };
    // timing patterns
    for i in 0..size {
        g.set(6, i, i % 2 == 0);
        g.set(i, 6, i % 2 == 0);
    }
    // finder patterns with their separators
    for (cx, cy) in [(3, 3), (size - 4, 3), (3, size - 4)] {
        for dy in -4i32..=4 {
            for dx in -4i32..=4 {
                let (x, y) = (cx as i32 + dx, cy as i32 + dy);
                if (0..size as i32).contains(&x) && (0..size as i32).contains(&y) {
                    let d = dx.abs().max(dy.abs());
                    g.set(x as usize, y as usize, d != 2 && d != 4);
                }
            }
        }
    }
    // alignment patterns, except where a finder is
    let centres = ALIGN[version - 1];
    let last = centres.len().saturating_sub(1);
    for (i, &cy) in centres.iter().enumerate() {
        for (j, &cx) in centres.iter().enumerate() {
            if (i == 0 && j == 0) || (i == 0 && j == last) || (i == last && j == 0) {
                continue;
            }
            for dy in -2i32..=2 {
                for dx in -2i32..=2 {
                    g.set((cx as i32 + dx) as usize, (cy as i32 + dy) as usize, dx.abs().max(dy.abs()) != 1);
                }
            }
        }
    }
    // the format and version areas are reserved now and written after the data
    draw_format(&mut g, mask);
    if version >= 7 {
        draw_version(&mut g, version);
    }
    // the data, in the two-column zigzag from the bottom right
    let total_bits = codewords.len() * 8;
    let mut bit = 0;
    let mut right = size as i32 - 1;
    while right >= 1 {
        if right == 6 {
            right = 5;
        }
        for vert in 0..size {
            for j in 0..2 {
                let x = (right - j) as usize;
                let upward = (right + 1) & 2 == 0;
                let y = if upward { size - 1 - vert } else { vert };
                let i = y * size + x;
                if !g.function[i] && bit < total_bits {
                    g.dark[i] = (codewords[bit >> 3] >> (7 - (bit & 7))) & 1 == 1;
                    bit += 1;
                }
            }
        }
        right -= 2;
    }
    // the mask, on data modules only
    for y in 0..size {
        for x in 0..size {
            let i = y * size + x;
            if !g.function[i] && masked(mask, x, y) {
                g.dark[i] = !g.dark[i];
            }
        }
    }
    Qr { size, modules: g.dark }
}

fn masked(mask: u8, x: usize, y: usize) -> bool {
    match mask {
        0 => (x + y) % 2 == 0,
        1 => y % 2 == 0,
        2 => x % 3 == 0,
        3 => (x + y) % 3 == 0,
        4 => (x / 3 + y / 2) % 2 == 0,
        5 => (x * y) % 2 + (x * y) % 3 == 0,
        6 => ((x * y) % 2 + (x * y) % 3) % 2 == 0,
        _ => ((x + y) % 2 + (x * y) % 3) % 2 == 0,
    }
}

/// The 15 format bits (level M is 00, then the mask), BCH-protected and XOR-ed, written twice.
fn draw_format(g: &mut Grid, mask: u8) {
    let data = mask as u32;
    let mut rem = data;
    for _ in 0..10 {
        rem = (rem << 1) ^ ((rem >> 9) * 0x537);
    }
    let bits = ((data << 10) | rem) ^ 0x5412;
    let bit = |i: u32| (bits >> i) & 1 == 1;
    let size = g.size;
    for i in 0..=5 {
        g.set(8, i, bit(i as u32));
    }
    g.set(8, 7, bit(6));
    g.set(8, 8, bit(7));
    g.set(7, 8, bit(8));
    for i in 9..15 {
        g.set(14 - i, 8, bit(i as u32));
    }
    for i in 0..8 {
        g.set(size - 1 - i, 8, bit(i as u32));
    }
    for i in 8..15 {
        g.set(8, size - 15 + i, bit(i as u32));
    }
    g.set(8, size - 8, true);
}

/// The 18 version bits (versions 7 and up), BCH-protected, in the two 6 × 3 blocks.
fn draw_version(g: &mut Grid, version: usize) {
    let mut rem = version as u32;
    for _ in 0..12 {
        rem = (rem << 1) ^ ((rem >> 11) * 0x1F25);
    }
    let bits = ((version as u32) << 12) | rem;
    for i in 0..18 {
        let dark = (bits >> i) & 1 == 1;
        let a = g.size - 11 + i % 3;
        let b = i / 3;
        g.set(a, b, dark);
        g.set(b, a, dark);
    }
}

/// The standard's mask score: runs, 2 × 2 blocks, finder-like patterns and the balance of dark and light.
fn penalty(qr: &Qr) -> u32 {
    let n = qr.size;
    let mut score = 0u32;
    let line = |k: usize, i: usize, rows: bool| if rows { qr.dark(i, k) } else { qr.dark(k, i) };
    for rows in [true, false] {
        for k in 0..n {
            let mut run = 1;
            for i in 1..n {
                if line(k, i, rows) == line(k, i - 1, rows) {
                    run += 1;
                    if run == 5 {
                        score += 3;
                    } else if run > 5 {
                        score += 1;
                    }
                } else {
                    run = 1;
                }
            }
            const A: [bool; 11] = [true, false, true, true, true, false, true, false, false, false, false];
            for i in 0..n.saturating_sub(10) {
                let fwd = (0..11).all(|j| line(k, i + j, rows) == A[j]);
                let back = (0..11).all(|j| line(k, i + j, rows) == A[10 - j]);
                score += 40 * (fwd as u32 + back as u32);
            }
        }
    }
    for y in 0..n - 1 {
        for x in 0..n - 1 {
            let c = qr.dark(x, y);
            if c == qr.dark(x + 1, y) && c == qr.dark(x, y + 1) && c == qr.dark(x + 1, y + 1) {
                score += 3;
            }
        }
    }
    let dark = qr.modules.iter().filter(|&&d| d).count();
    let total = n * n;
    let deviation = (dark * 20).abs_diff(total * 10) / total;
    score + deviation as u32 * 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_with_its_error_correction_is_zero_at_every_root() {
        for degree in [10, 16, 18, 22, 24, 26] {
            let data: Vec<u8> = (0..40u8).map(|i| i.wrapping_mul(37).wrapping_add(degree as u8)).collect();
            let mut word = data.clone();
            word.extend(rs_remainder(&data, &rs_generator(degree)));
            let mut root = 1u8;
            for _ in 0..degree {
                // Horner's rule, highest term first
                let value = word.iter().fold(0u8, |acc, &c| gf_mul(acc, root) ^ c);
                assert_eq!(value, 0, "degree {degree}");
                root = gf_mul(root, 2);
            }
        }
    }

    #[test]
    fn the_smallest_version_that_fits_is_chosen() {
        assert_eq!(encode(b"hi").unwrap().size, 21);
        assert_eq!(encode(&[b'a'; 14]).unwrap().size, 21);
        assert_eq!(encode(&[b'a'; 15]).unwrap().size, 25);
        assert_eq!(encode(&[b'a'; 213]).unwrap().size, 57);
        assert!(encode(&[b'a'; 214]).is_none());
    }

    /// With RF_QR_DUMP set to a folder, writes codes of every version as rows of 0 and 1, for checking with a real decoder.
    #[test]
    fn dump_codes_for_a_decoder() {
        let Ok(dir) = std::env::var("RF_QR_DUMP") else { return };
        let payloads: Vec<String> = [1usize, 14, 20, 40, 60, 80, 100, 120, 150, 180, 213]
            .iter()
            .map(|&n| (0..n).map(|i| (b"http://192.168.1.20:5/0123456789abcdef"[i % 38]) as char).collect())
            .chain(["http://192.168.100.200:54321/0123456789abcdef0123456789abcdef/".to_string()])
            .collect();
        for (i, text) in payloads.iter().enumerate() {
            let qr = encode(text.as_bytes()).unwrap();
            let rows: Vec<String> = (0..qr.size).map(|y| (0..qr.size).map(|x| if qr.dark(x, y) { '1' } else { '0' }).collect()).collect();
            std::fs::write(format!("{dir}/{i}.txt"), format!("{text}\n{}", rows.join("\n"))).unwrap();
        }
    }

    #[test]
    fn the_finders_and_the_dark_module_are_in_place() {
        let qr = encode(b"http://192.168.1.20:50123/abcdefghijklmnopqrstuv/").unwrap();
        let n = qr.size;
        for (x, y) in [(0, 0), (6, 6), (n - 1, 0), (0, n - 1), (3, 3)] {
            assert!(qr.dark(x, y), "{x},{y}");
        }
        for (x, y) in [(1, 1), (7, 7), (n - 8, 0)] {
            assert!(!qr.dark(x, y), "{x},{y}");
        }
        assert!(qr.dark(8, n - 8));
    }
}
