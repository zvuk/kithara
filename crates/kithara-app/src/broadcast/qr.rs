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
        x < self.size
            && y < self.size
            && self
                .modules
                .get(y * self.size + x)
                .copied()
                .unwrap_or(false)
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
    let index = VERSIONS
        .iter()
        .position(|row| bytes.len() <= row.3)
        .unwrap_or(3);
    let (size, data_cw, ecc_cw, _) = VERSIONS[index];
    paint(index + 1, size, &codewords(bytes, data_cw, ecc_cw))
}

fn codewords(bytes: &[u8], data_cw: usize, ecc_cw: usize) -> Vec<u8> {
    let mut bits = Vec::new();
    push_bits(&mut bits, 0b0100, 4);
    push_bits(&mut bits, u8::try_from(bytes.len()).unwrap_or(u8::MAX), 8);
    for &byte in bytes {
        push_bits(&mut bits, byte, 8);
    }
    bits.extend(std::iter::repeat_n(
        false,
        4.min((data_cw * 8).saturating_sub(bits.len())),
    ));
    while bits.len() % 8 != 0 {
        bits.push(false);
    }
    let mut data: Vec<u8> = bits
        .chunks(8)
        .map(|c| {
            c.iter()
                .enumerate()
                .fold(0, |b, (i, &s)| b | (u8::from(s) << (7 - i)))
        })
        .collect();
    let mut pad = 0xec_u8;
    while data.len() < data_cw {
        data.push(pad);
        pad ^= 0xfd;
    }
    data.truncate(data_cw);
    let ecc = rs(&data, ecc_cw);
    data.extend(ecc);
    data
}

fn paint(version: usize, size: usize, words: &[u8]) -> QrMatrix {
    let mut modules = vec![false; size * size];
    let mut reserved = vec![false; size * size];
    let mut put = |x: usize, y: usize, dark: bool| {
        modules[y * size + x] = dark;
        reserved[y * size + x] = true;
    };
    for (ox, oy) in [(0, 0), (size - 7, 0), (0, size - 7)] {
        for dy in -1_isize..=7 {
            for dx in -1_isize..=7 {
                let (x, y) = (ox.cast_signed() + dx, oy.cast_signed() + dy);
                if (0..size.cast_signed()).contains(&x) && (0..size.cast_signed()).contains(&y) {
                    let dark = (0..=6).contains(&dx)
                        && (0..=6).contains(&dy)
                        && (dx == 0
                            || dx == 6
                            || dy == 0
                            || dy == 6
                            || ((2..=4).contains(&dx) && (2..=4).contains(&dy)));
                    put(x.cast_unsigned(), y.cast_unsigned(), dark);
                }
            }
        }
    }
    for i in 8..size - 8 {
        put(i, 6, i % 2 == 0);
        put(6, i, i % 2 == 0);
    }
    if let Some(&c) = [0, 18, 22, 26].get(version - 1)
        && c != 0
    {
        for dy in 0..5 {
            for dx in 0..5 {
                put(
                    c + dx - 2,
                    c + dy - 2,
                    dx == 0 || dx == 4 || dy == 0 || dy == 4 || (dx == 2 && dy == 2),
                );
            }
        }
    }
    put(8, size - 8, true);
    for i in 0..9 {
        reserved[i * size + 8] = true;
        reserved[8 * size + i] = true;
    }
    for i in 0..8 {
        reserved[8 * size + size - 1 - i] = true;
        reserved[(size - 1 - i) * size + 8] = true;
    }
    let mut bits = Vec::new();
    for &byte in words {
        push_bits(&mut bits, byte, 8);
    }
    let (mut index, mut col, mut upward) = (0, size - 1, true);
    while col > 0 {
        if col == 6 {
            col -= 1;
        }
        for step in 0..size {
            let y = if upward { size - 1 - step } else { step };
            for x in [col, col - 1] {
                if !reserved[y * size + x] {
                    let dark = bits.get(index).copied().unwrap_or(false) ^ ((x + y) % 2 == 0);
                    index += 1;
                    modules[y * size + x] = dark;
                }
            }
        }
        upward = !upward;
        col = col.saturating_sub(2);
    }
    for i in 0..15 {
        let bit = (FORMAT_MASK0_L >> (14 - i)) & 1 == 1;
        let (x, y) = if i < 6 {
            (8, i)
        } else if i == 6 {
            (8, 7)
        } else if i == 7 {
            (8, 8)
        } else if i == 8 {
            (7, 8)
        } else {
            (14 - i, 8)
        };
        modules[y * size + x] = bit;
        if i < 8 {
            modules[8 * size + size - 1 - i] = bit;
        } else {
            modules[(size - 15 + i) * size + 8] = bit;
        }
    }
    QrMatrix { size, modules }
}

fn rs(data: &[u8], degree: usize) -> Vec<u8> {
    let mut generator = vec![1_u8];
    for power in 0..degree {
        let mut next = vec![0_u8; generator.len() + 1];
        let root = (0..power).fold(1_u8, |v, _| gf_mul(v, 2));
        for (j, &coef) in generator.iter().enumerate() {
            next[j] ^= coef;
            next[j + 1] ^= gf_mul(coef, root);
        }
        generator = next;
    }
    let mut work = data.to_vec();
    work.resize(data.len() + degree, 0);
    for i in 0..data.len() {
        let factor = work[i];
        if factor != 0 {
            for (j, &coef) in generator.iter().enumerate() {
                work[i + j] ^= gf_mul(coef, factor);
            }
        }
    }
    work.split_off(data.len())
}

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0_u8;
    for _ in 0..8 {
        if b & 1 != 0 {
            product ^= a;
        }
        a = (a << 1) ^ if a & 0x80 != 0 { 0x1d } else { 0 };
        b >>= 1;
    }
    product
}

fn push_bits(bits: &mut Vec<bool>, value: u8, width: usize) {
    for shift in (0..width).rev() {
        bits.push((value >> shift) & 1 == 1);
    }
}

#[cfg(test)]
mod tests {
    use super::encode;

    #[kithara::test]
    fn a_lan_playlist_url_encodes_to_a_square_matrix_with_finders() {
        let matrix = encode("http://192.168.1.10:8080/master.m3u8");
        assert_eq!(matrix.modules.len(), matrix.size * matrix.size);
        assert!(matrix.get(0, 0) && matrix.get(3, 3) && !matrix.get(1, 1));
        assert!(!matrix.to_ascii().is_empty());
    }
}
