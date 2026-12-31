use num_traits::{Float, ToPrimitive};

/// Divide the two limbs of m*y + l without truncating the product.
fn mul_div_ceil_u128(m: u128, y: u128, l: u128, a: u128) -> Option<u128> {
    let (low, mut rem) = m.carrying_mul_add(y, l, 0);
    if rem >= a {
        return None;
    }
    if rem == 0 {
        return Some(low.div_ceil(a));
    }
    let mut quotient = 0_u128;
    for bit in (0..128).rev() {
        let carry = rem >> 127;
        rem = (rem << 1) | ((low >> bit) & 1);
        quotient <<= 1;
        if carry != 0 || rem >= a {
            rem = rem.wrapping_sub(a);
            quotient |= 1;
        }
    }
    quotient.checked_add(u128::from(rem != 0))
}

/// Each wrap reduces the modulus to at most half its previous value.
/// Undo the reductions to recover the first tick in the original interval.
fn first_hit(mut a: u128, mut m: u128, mut l: u128, mut r: u128) -> Option<u128> {
    let mut stack = [(0, 0, 0); 117];
    let mut depth = 0;
    let mut y = loop {
        if l == 0 {
            break 0;
        }
        if a == 0 {
            return None;
        }
        if a > m / 2 {
            (a, l, r) = (m - a, m - r, m - l);
        }
        let n = l.div_ceil(a);
        if n <= r / a {
            break n;
        }
        *stack.get_mut(depth)? = (m, l, a);
        depth += 1;
        (a, m, l, r) = ((a - m % a) % a, a, l % a, r % a);
    };
    for &(modulus, left, stride) in stack[..depth].iter().rev() {
        y = mul_div_ceil_u128(modulus, y, left, stride)?;
    }
    Some(y)
}

fn first_mod_hit_shifted(s: u128, a: u128, m: u128, l: u128, r: u128) -> Option<u128> {
    let shift = (s + a) % m;
    let (l, r) = ((l + m - shift) % m, (r + m - shift) % m);
    if l > r {
        return Some(1);
    }
    first_hit(a, m, l, r)?.checked_add(1)
}

fn lsb(x: f64) -> i16 {
    let (mantissa, exp, _) = x.integer_decode();
    exp + i16::try_from(mantissa.trailing_zeros()).unwrap_or_default()
}

fn exact_f64_to_scaled_int(x: f64, scale: i16) -> Option<i128> {
    if !x.is_finite() {
        return None;
    }
    let (mantissa, exp, sign) = x.integer_decode();
    let shift = i32::from(exp) - i32::from(scale);
    let magnitude = if shift < 0 {
        mantissa
            .checked_shr(shift.unsigned_abs())
            .unwrap_or_default()
            .into()
    } else {
        u128::from(mantissa).checked_mul(1_u128.checked_shl(shift.unsigned_abs())?)?
    };
    Some(i128::try_from(magnitude).ok()? * i128::from(sign))
}

pub(super) type Endpoint = (f64, bool);

pub(super) fn phase_jump(
    unit: f64,
    stride: f64,
    phase: f64,
    lo: Endpoint,
    hi: Endpoint,
) -> Option<f64> {
    const GRID_BITS: i16 = 116;

    let values = [unit, stride, phase, lo.0, hi.0];
    let finest = values.into_iter().filter(|x| *x != 0.).map(lsb).min()?;
    let scale = finest.max(lsb(unit) - GRID_BITS);
    let [Some(m), Some(a), Some(s), Some(l), Some(r)] =
        values.map(|x| exact_f64_to_scaled_int(x, scale))
    else {
        return Some(1.);
    };
    let (l, r) = if scale > finest {
        (l - 2, r + 2)
    } else {
        (l + i128::from(lo.1), r - i128::from(hi.1))
    };
    if l > r {
        return None;
    }
    if r - l + 1 >= m {
        return Some(1.);
    }
    let [s, a, l, r] = [s, a, l, r].map(|x| x.rem_euclid(m).unsigned_abs());
    first_mod_hit_shifted(s, a, m.unsigned_abs(), l, r)?.to_f64()
}
