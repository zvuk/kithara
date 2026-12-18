const MAX_BYTES: usize = 78;
const FORMAT_MASK0_L: u16 = 0x77c4;
const VERSIONS: [(usize, usize, usize, usize); 4] = [
    (21, 19, 7, 17),
    (25, 34, 10, 32),
    (29, 55, 15, 53),
    (33, 80, 20, 78),
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct QrMatrix {
    pub(crate) size: usize,
    pub(crate) modules: Vec<bool>,
}

impl QrMatrix {
    #[must_use]
    pub(crate) fn get(&self, x: usize, y: usize) -> bool {
        x < self.size && y < self.size && self.modules[y * self.size + x]
    }

    #[must_use]
    pub(crate) fn to_ascii(&self) -> String {
        (0..self.size)
            .map(|y| {
                (0..self.size)
                    .map(|x| if self.get(x, y) { '#' } else { ' ' })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[must_use]
pub(crate) fn encode(payload: &str) -> QrMatrix {
    if payload.is_empty() {
        return QrMatrix {
            size: 0,
            modules: Vec::new(),
        };
    }
    let bytes = &payload.as_bytes()[..payload.len().min(MAX_BYTES)];
    let idx = VERSIONS
        .iter()
        .position(|r| bytes.len() <= r.3)
        .unwrap_or(3);
    let (s, data_cw, ecc_cw, _) = VERSIONS[idx];
    let (mut m, mut r) = (vec![false; s * s], vec![false; s * s]);
    paint_finders(s, &mut m, &mut r);
    paint_fixed(idx + 1, s, &mut m, &mut r);
    let words = codewords(bytes, data_cw, ecc_cw);
    let bits: Vec<bool> = words
        .iter()
        .flat_map(|&b| (0..8).rev().map(move |k| (b >> k) & 1 == 1))
        .collect();
    for (i, (x, y)) in data_coords(s, &r).into_iter().enumerate() {
        m[y * s + x] = bits.get(i).copied().unwrap_or(false) ^ ((x + y) % 2 == 0);
    }
    for i in 0..15 {
        let bit = (FORMAT_MASK0_L >> i) & 1 == 1;
        let (x1, y1) = match i {
            0..=5 => (8, i),
            6 => (8, 7),
            7 => (8, 8),
            8 => (7, 8),
            _ => (14 - i, 8),
        };
        let (x2, y2) = if i < 8 {
            (s - 1 - i, 8)
        } else {
            (8, s - 15 + i)
        };
        (m[y1 * s + x1], m[y2 * s + x2]) = (bit, bit);
    }
    QrMatrix {
        size: s,
        modules: m,
    }
}

fn codewords(bytes: &[u8], data_cw: usize, ecc_cw: usize) -> Vec<u8> {
    let mut bits = Vec::with_capacity(data_cw * 8);
    for (v, w) in [
        (0b0100_u8, 4),
        (u8::try_from(bytes.len()).unwrap_or(u8::MAX), 8),
    ] {
        bits.extend((0..w).rev().map(|k| (v >> k) & 1 == 1));
    }
    bits.extend(
        bytes
            .iter()
            .flat_map(|&b| (0..8).rev().map(move |k| (b >> k) & 1 == 1)),
    );
    bits.resize((bits.len() + 4).min(data_cw * 8).next_multiple_of(8), false);
    let mut data: Vec<u8> = bits
        .chunks(8)
        .map(|c| {
            c.iter()
                .enumerate()
                .fold(0, |v, (i, &s)| v | (u8::from(s) << (7 - i)))
        })
        .collect();
    let mut pad = 0xec_u8;
    while data.len() < data_cw {
        data.push(pad);
        pad ^= 0xfd;
    }
    data.truncate(data_cw);
    data.extend(rs(&data, ecc_cw));
    data
}

fn paint_finders(s: usize, m: &mut [bool], r: &mut [bool]) {
    let b = s.cast_signed();
    for (ox, oy) in [(0, 0), (s - 7, 0), (0, s - 7)] {
        for dy in -1_isize..=7 {
            for dx in -1_isize..=7 {
                let (x, y) = (ox.cast_signed() + dx, oy.cast_signed() + dy);
                if (0..b).contains(&x) && (0..b).contains(&y) {
                    let i = y.cast_unsigned() * s + x.cast_unsigned();
                    let ring = dx == 0 || dx == 6 || dy == 0 || dy == 6;
                    let core = (2..=4).contains(&dx) && (2..=4).contains(&dy);
                    let dark = (0..=6).contains(&dx) && (0..=6).contains(&dy) && (ring || core);
                    (m[i], r[i]) = (dark, true);
                }
            }
        }
    }
}

fn paint_fixed(ver: usize, s: usize, m: &mut [bool], r: &mut [bool]) {
    for i in 8..s - 8 {
        (m[6 * s + i], r[6 * s + i], m[i * s + 6], r[i * s + 6]) =
            (i % 2 == 0, true, i % 2 == 0, true);
    }
    if let Some(&c) = [0, 18, 22, 26].get(ver - 1)
        && c != 0
    {
        for dy in 0..5 {
            for dx in 0..5 {
                let i = (c + dy - 2) * s + (c + dx - 2);
                (m[i], r[i]) = (
                    dx == 0 || dx == 4 || dy == 0 || dy == 4 || (dx == 2 && dy == 2),
                    true,
                );
            }
        }
    }
    (m[(s - 8) * s + 8], r[(s - 8) * s + 8]) = (true, true);
    for i in 0..9 {
        (r[i * s + 8], r[8 * s + i]) = (true, true);
        if i < 8 {
            (r[8 * s + s - 1 - i], r[(s - 1 - i) * s + 8]) = (true, true);
        }
    }
}

fn data_coords(s: usize, r: &[bool]) -> Vec<(usize, usize)> {
    let (mut out, mut col, mut up) = (Vec::new(), s - 1, true);
    while col > 0 {
        col -= usize::from(col == 6);
        for step in 0..s {
            let y = if up { s - 1 - step } else { step };
            for x in [col, col - 1] {
                if !r[y * s + x] {
                    out.push((x, y));
                }
            }
        }
        (up, col) = (!up, col.saturating_sub(2));
    }
    out
}

fn rs(data: &[u8], degree: usize) -> Vec<u8> {
    let mut g = vec![1_u8];
    for p in 0..degree {
        let (mut next, root) = (
            vec![0_u8; g.len() + 1],
            (0..p).fold(1_u8, |v, _| gf_mul(v, 2)),
        );
        for (j, &c) in g.iter().enumerate() {
            (next[j], next[j + 1]) = (next[j] ^ c, next[j + 1] ^ gf_mul(c, root));
        }
        g = next;
    }
    let mut w = data.to_vec();
    w.resize(data.len() + degree, 0);
    for i in 0..data.len() {
        let f = w[i];
        if f != 0 {
            g.iter()
                .enumerate()
                .for_each(|(j, &c)| w[i + j] ^= gf_mul(c, f));
        }
    }
    w.split_off(data.len())
}

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    (0..8).fold(0_u8, |mut p, _| {
        if b & 1 != 0 {
            p ^= a;
        }
        (a, b) = ((a << 1) ^ if a & 0x80 != 0 { 0x1d } else { 0 }, b >> 1);
        p
    })
}

#[cfg(test)]
mod tests {
    use super::encode;

    #[kithara::test]
    fn lan_url_encodes_valid_format_info_and_roundtrips_payload() {
        let url = "http://192.168.1.10:8080/master.m3u8";
        let m = encode(url);
        let s = m.size;
        let (f1, f2) = (0..15).fold((0_u16, 0_u16), |(a, b), i| {
            let (x1, y1) = match i {
                0..=5 => (8, i),
                6 => (8, 7),
                7 => (8, 8),
                8 => (7, 8),
                _ => (14 - i, 8),
            };
            let (x2, y2) = if i < 8 {
                (s - 1 - i, 8)
            } else {
                (8, s - 15 + i)
            };
            (
                a | (u16::from(m.get(x1, y1)) << i),
                b | (u16::from(m.get(x2, y2)) << i),
            )
        });
        assert_eq!((f1, f2), (0x77c4, 0x77c4));

        let is_func = |x: usize, y: usize| {
            (x < 9 && y < 9)
                || (x >= s - 8 && y < 9)
                || (x < 9 && y >= s - 8)
                || x == 6
                || y == 6
                || (s > 21 && x.abs_diff(s - 7) <= 2 && y.abs_diff(s - 7) <= 2)
        };
        let (mut bits, mut col, mut up) = (Vec::new(), s - 1, true);
        while col > 0 {
            col -= usize::from(col == 6);
            for step in 0..s {
                let y = if up { s - 1 - step } else { step };
                for x in [col, col - 1] {
                    if !is_func(x, y) {
                        bits.push(m.get(x, y) ^ ((x + y) % 2 == 0));
                    }
                }
            }
            (up, col) = (!up, col.saturating_sub(2));
        }
        let read = |o: usize, n: usize| (0..n).fold(0_u8, |v, i| (v << 1) | u8::from(bits[o + i]));
        assert_eq!(read(0, 4), 0b0100);
        let len = usize::from(read(4, 8));
        assert_eq!(
            (0..len).map(|i| read(12 + i * 8, 8)).collect::<Vec<_>>(),
            url.as_bytes()
        );
        assert!(!m.to_ascii().is_empty());
    }
}
