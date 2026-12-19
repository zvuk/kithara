use std::fmt::{self, Write as _};

use crate::consts::{QR_FORMAT_MASK0_L, QR_MAX_BYTES, QR_MAX_CODEWORDS, QR_MAX_ECC, QR_VERSIONS};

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
}

impl fmt::Display for QrMatrix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for y in 0..self.size {
            if y > 0 {
                f.write_char('\n')?;
            }
            for x in 0..self.size {
                f.write_char(if self.get(x, y) { '#' } else { ' ' })?;
            }
        }
        Ok(())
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
    let bytes = &payload.as_bytes()[..payload.len().min(QR_MAX_BYTES)];
    let idx = QR_VERSIONS
        .iter()
        .position(|r| bytes.len() <= r.3)
        .unwrap_or(3);
    let (s, data_cw, ecc_cw, _) = QR_VERSIONS[idx];
    let (mut m, mut r) = (vec![false; s * s], vec![false; s * s]);
    paint_finders(s, &mut m, &mut r);
    paint_fixed(idx + 1, s, &mut m, &mut r);
    let (words, word_len) = codewords(bytes, data_cw, ecc_cw);
    let total_bits = word_len * 8;
    for (i, (x, y)) in data_coords(s, &r).into_iter().enumerate() {
        let bit = i < total_bits && ((words[i / 8] >> (7 - (i % 8))) & 1 == 1);
        m[y * s + x] = bit ^ ((x + y) % 2 == 0);
    }
    for i in 0..15 {
        let bit = (QR_FORMAT_MASK0_L >> i) & 1 == 1;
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

fn push_bits(buf: &mut [u8], bit_pos: &mut usize, val: u8, width: usize) {
    for k in (0..width).rev() {
        if (val >> k) & 1 == 1 {
            buf[*bit_pos / 8] |= 1 << (7 - (*bit_pos % 8));
        }
        *bit_pos += 1;
    }
}

fn codewords(bytes: &[u8], data_cw: usize, ecc_cw: usize) -> ([u8; QR_MAX_CODEWORDS], usize) {
    let mut data = [0_u8; QR_MAX_CODEWORDS];
    let mut bit_pos = 0;
    push_bits(&mut data, &mut bit_pos, 0b0100, 4);
    push_bits(
        &mut data,
        &mut bit_pos,
        u8::try_from(bytes.len()).unwrap_or(u8::MAX),
        8,
    );
    for &b in bytes {
        push_bits(&mut data, &mut bit_pos, b, 8);
    }
    let padded_bits = (bit_pos + 4).min(data_cw * 8).next_multiple_of(8);
    let mut pad = 0xec_u8;
    for slot in &mut data[padded_bits / 8..data_cw] {
        *slot = pad;
        pad ^= 0xfd;
    }
    let (payload, ecc) = data.split_at_mut(data_cw);
    rs(payload, ecc_cw, &mut ecc[..ecc_cw]);
    (data, data_cw + ecc_cw)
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

fn rs(data: &[u8], degree: usize, out: &mut [u8]) {
    let mut g = [0_u8; QR_MAX_ECC + 1];
    g[0] = 1;
    for p in 0..degree {
        let mut next = [0_u8; QR_MAX_ECC + 1];
        let root = (0..p).fold(1_u8, |v, _| gf_mul(v, 2));
        for j in 0..=p {
            let c = g[j];
            next[j] ^= c;
            next[j + 1] ^= gf_mul(c, root);
        }
        g = next;
    }
    let mut w = [0_u8; QR_MAX_CODEWORDS];
    w[..data.len()].copy_from_slice(data);
    for i in 0..data.len() {
        let f = w[i];
        if f != 0 {
            for (j, &c) in g[..=degree].iter().enumerate() {
                w[i + j] ^= gf_mul(c, f);
            }
        }
    }
    out[..degree].copy_from_slice(&w[data.len()..data.len() + degree]);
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
        assert!(!m.to_string().is_empty());
    }
}
