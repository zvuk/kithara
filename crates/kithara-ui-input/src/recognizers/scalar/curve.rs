use std::{cmp::Ordering, f64::consts::TAU};

use kithara_ui_draw::Pt;
use num_traits::{AsPrimitive, float::FloatCore};
use thiserror::Error;

use self::{
    ExactFraction::{Angular, Vertical},
    Semi::{Backward, Forward, Opposite, Same},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Projection {
    Vertical,
    Angular,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Direction {
    Clockwise,
    Counterclockwise,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Detent {
    pub value: f64,
    pub low: f64,
    pub high: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum CurveError {
    #[error("Curve parameters must be finite")]
    NonFinite,
    #[error("Radius must be positive")]
    Radius,
    #[error("Sweep must be between zero and one turn, exclusive")]
    Sweep,
    #[error("Height must be positive")]
    Height,
    #[error("Range must have a finite positive span")]
    Range,
    #[error("Detent bounds must enclose the value and fit the range")]
    Detent,
    #[error("Curve or projection exceeds the coordinate limits")]
    Extent,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Curve {
    center: Pt,
    radius: f32,
    start: f64,
    sweep: f64,
    sign: f64,
}

fn require(ok: bool, error: CurveError) -> Result<(), CurveError> {
    ok.then_some(()).ok_or(error)
}

impl Curve {
    /// # Errors
    /// Rejects invalid angles, radius or coordinate limits.
    pub fn new(
        center: Pt,
        radius: f32,
        start_turns: f64,
        sweep_turns: f64,
        direction: Direction,
    ) -> Result<Self, CurveError> {
        let finite = [center.x, center.y, radius].into_iter().all(f32::is_finite);
        let angles = start_turns.is_finite() && sweep_turns.is_finite();
        require(finite && angles, CurveError::NonFinite)?;
        require(radius > 0., CurveError::Radius)?;
        require(sweep_turns > 0. && sweep_turns < 1., CurveError::Sweep)?;
        let extent = center.x.abs().max(center.y.abs()) + radius;
        require(extent.is_finite(), CurveError::Extent)?;
        let clockwise = direction == Direction::Clockwise;
        let sign = if clockwise { 1. } else { -1. };
        Ok(Self {
            center,
            radius,
            start: start_turns.fract(),
            sweep: sweep_turns,
            sign,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CurvedScalar {
    curve: Curve,
    projection: Projection,
    top: f32,
    height: f32,
    range: [f64; 2],
    detent: Option<Detent>,
}

#[derive(Clone, Copy)]
pub(super) enum ExactFraction {
    Vertical([f64; 3], f64),
    Angular(Pt, Curve),
}

type Sample = (f64, Option<ExactFraction>);

impl CurvedScalar {
    /// # Errors
    /// Rejects invalid projection bounds, range or detent.
    pub fn new(
        curve: Curve,
        projection: Projection,
        top: f32,
        height: f32,
        range: [f64; 2],
        detent: Option<Detent>,
    ) -> Result<Self, CurveError> {
        let [min, max] = range;
        let finite = top.is_finite() && height.is_finite() && range.into_iter().all(f64::is_finite);
        let valid = |d: Detent| [d.low, d.value, d.high].into_iter().all(f64::is_finite);
        require(finite && detent.is_none_or(valid), CurveError::NonFinite)?;
        require(height > 0., CurveError::Height)?;
        require((top + height).is_finite(), CurveError::Extent)?;
        require(min < max && (max - min).is_finite(), CurveError::Range)?;
        if let Some(d) = detent {
            let ordered = [min, d.low, d.value, d.high, max].is_sorted();
            require(ordered, CurveError::Detent)?;
        }
        Ok(Self {
            curve,
            projection,
            top,
            height,
            range,
            detent,
        })
    }

    #[must_use]
    pub fn apply_detent(&self, raw_fraction: f64) -> f64 {
        let f = raw_fraction.clamp(0., 1.);
        let [l, h] = self.range;
        self.snap(f, |b| exact_dot_sign(&[(f, h), (f, -l), (1., l), (1., -b)]))
    }

    fn classify(&self, p: Pt, (previous, ratio): Sample) -> Option<Sample> {
        if !p.x.is_finite() || !p.y.is_finite() {
            return None;
        }
        if self.projection == Projection::Vertical {
            let [h, y, t] = [self.height, p.y, self.top].map(f64::from);
            return Some(if exact_dot_sign(&[(h, 1.), (-y, 1.), (t, 1.)]).is_le() {
                (0., None)
            } else if t >= y {
                (1., None)
            } else {
                let [s, e] = two_sum(h, -y);
                let [n, r] = two_sum(s, t);
                let raw = ((n + (r + e)) / h).clamp(0., 1.);
                (raw, Some(Vertical([h, -y, t], h)))
            });
        }
        let c = self.curve;
        if p == c.center {
            return previous
                .is_finite()
                .then_some((previous.clamp(0., 1.), ratio));
        }
        let start = c.at(p, 0., 0.);
        let end = c.at(p, 1., 0.);
        let f = match (start, end) {
            (Same, _) => 0.,
            (_, Same) => 1.,
            _ if in_open_arc(start, end, c.sweep.total_cmp(&0.5)) => {
                return Some((c.raw(p), Some(Angular(p, c))));
            }
            _ => f64::from(c.at(p, 0.5, 0.5) == Backward),
        };
        Some((f, None))
    }

    pub(super) fn drag(&self, p: Pt, last: Sample) -> Option<(Sample, f64)> {
        let (raw, ratio) = self.classify(p, last)?;
        let [l, h] = self.range;
        let value = match ratio {
            Some(Vertical([a, b, c], d)) => self.snap(raw, |v| {
                let terms = [(a, h), (d, -v), (b, h), (b, -l), (c, h), (c, -l)];
                exact_dot_sign(&terms)
            }),
            Some(Angular(at, c)) if c == self.curve => self.snap(raw, |v| c.cmp_bound(at, l, h, v)),
            _ => self.apply_detent(raw),
        };
        Some(((raw, ratio), value))
    }

    #[must_use]
    pub fn handle(&self, fraction: f64) -> Pt {
        let c = self.curve;
        let (sin, cos) = ((c.start + c.sign * c.sweep * fraction.clamp(0., 1.)) * TAU).sin_cos();
        let offset = |center: f32, v: f64| (f64::from(center) + f64::from(c.radius) * v).as_();
        Pt {
            x: offset(c.center.x, cos),
            y: offset(c.center.y, sin),
        }
    }

    /// Returns the raw fraction in control-local coordinates.
    #[must_use]
    pub fn project(&self, local: Pt, previous: f64) -> Option<f64> {
        Some(self.classify(local, (previous, None))?.0)
    }

    fn snap(&self, raw: f64, compare: impl Fn(f64) -> Ordering) -> f64 {
        match self.detent {
            Some(d) if !raw.is_nan() && compare(d.low).is_ge() && compare(d.high).is_le() => {
                let [min, max] = self.range;
                ((d.value - min) / (max - min)).clamp(0., 1.)
            }
            _ => raw,
        }
    }
}

fn two_sum(a: f64, b: f64) -> [f64; 2] {
    let sum = a + b;
    let virtual_b = sum - a;
    [sum, (a - (sum - virtual_b)) + (b - virtual_b)]
}

fn split(x: f64) -> (i128, i32) {
    let (m, e, s) = x.integer_decode();
    (i128::from(m) * i128::from(s), i32::from(e))
}

#[derive(Clone, Default)]
struct Uint(Vec<u64>);

impl Uint {
    fn add(&self, b: &Self) -> Self {
        self.combine(b, false)
    }

    fn cmp_u(&self, b: &Self) -> Ordering {
        let len = self.0.len().cmp(&b.0.len());
        len.then_with(|| self.0.iter().rev().cmp(b.0.iter().rev()))
    }

    fn combine(&self, b: &Self, sub: bool) -> Self {
        let mut v = self.0.clone();
        v.resize(v.len().max(b.0.len()) + 1, 0);
        let op = [u64::carrying_add, u64::borrowing_sub][usize::from(sub)];
        let mut carry = false;
        for (i, x) in v.iter_mut().enumerate() {
            let y = b.0.get(i).copied().unwrap_or_default();
            (*x, carry) = op(*x, y, carry);
        }
        Self::trimmed(v)
    }

    fn div_floor(&self, d: &Self) -> (Self, Self) {
        let mut r = self.clone();
        let mut q = vec![0; self.0.len()];
        for i in (0..64 * ((self.0.len() + 1).saturating_sub(d.0.len()))).rev() {
            let b = d.shl(i);
            if r.cmp_u(&b).is_ge() {
                r = r.sub(&b);
                q[i / 64] |= 1 << (i % 64);
            }
        }
        (Self::trimmed(q), r)
    }

    fn div_u64(&self, d: u64) -> Self {
        let mut v = self.0.clone();
        let mut r = 0_u128;
        for a in v.iter_mut().rev() {
            r = (r << 64) | u128::from(*a);
            *a = (r / u128::from(d)).as_();
            r %= u128::from(d);
        }
        Self::trimmed(v)
    }

    fn is_zero(&self) -> bool {
        self.0.is_empty()
    }

    fn limbs(n: u128) -> Self {
        Self::trimmed(vec![n.as_(), (n >> 64).as_()])
    }

    fn mul(&self, b: &Self) -> Self {
        let mut v = vec![0_u64; self.0.len() + b.0.len()];
        for (i, &a) in self.0.iter().enumerate() {
            let mut carry = 0;
            for (j, &x) in b.0.iter().enumerate() {
                (v[i + j], carry) = a.carrying_mul_add(x, carry, v[i + j]);
            }
            v[i + b.0.len()] = carry;
        }
        Self::trimmed(v)
    }

    fn shl(&self, n: usize) -> Self {
        let mut factor = vec![0; n / 64 + 1];
        factor[n / 64] = 1 << (n % 64);
        self.mul(&Self(factor))
    }

    fn shr(&self, n: usize) -> Self {
        debug_assert!(n.is_multiple_of(64));
        Self(self.0.iter().skip(n / 64).copied().collect())
    }

    fn sub(&self, b: &Self) -> Self {
        self.combine(b, true)
    }

    fn trimmed(mut v: Vec<u64>) -> Self {
        while v.last() == Some(&0) {
            v.pop();
        }
        Self(v)
    }
}

fn exact_dot(pairs: &[(f64, f64)]) -> (bool, Uint, i32) {
    let product = |&(x, y): &(f64, f64)| {
        let (a, e) = split(x);
        let (b, f) = split(y);
        (a * b, e + f)
    };
    let products = pairs.iter().map(product).filter(|p| p.0 != 0);
    let min = products.clone().map(|p| p.1).min().unwrap_or_default();
    let mut sums = [Uint::default(), Uint::default()];
    for (m, e) in products {
        let v = &mut sums[usize::from(m < 0)];
        *v = v.add(&Uint::limbs(m.unsigned_abs()).shl(e.abs_diff(min).as_()));
    }
    let neg = sums[0].cmp_u(&sums[1]).is_lt();
    let i = usize::from(neg);
    (neg, sums[i].sub(&sums[1 - i]), min)
}

fn exact_dot_sign(pairs: &[(f64, f64)]) -> Ordering {
    let (neg, m, _) = exact_dot(pairs);
    (!m.is_zero() && !neg).cmp(&neg)
}

fn align(a: Uint, e: i32, b: Uint, f: i32) -> (Uint, Uint) {
    let n: usize = e.abs_diff(f).as_();
    if e > f { (a.shl(n), b) } else { (a, b.shl(n)) }
}

struct Rational {
    neg: bool,
    num: Uint,
    den: Uint,
}

impl Rational {
    fn new(pairs: &[(f64, f64)], den: (bool, Uint, i32)) -> Self {
        let (neg, m, e) = exact_dot(pairs);
        let (num, den) = align(m, e, den.1, den.2);
        Self { neg, num, den }
    }

    fn octant_rem(&self) -> (usize, Uint) {
        let (q, r) = self.num.shl(3).div_floor(&self.den);
        let oct: usize = (q.0.first().copied().unwrap_or_default() & 7).as_();
        match (self.neg, r.is_zero()) {
            (false, _) => (oct, r),
            (true, true) => ((8 - oct) % 8, r),
            (true, false) => (7 - oct, self.den.sub(&r)),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Semi {
    Same,
    Opposite,
    Forward,
    Backward,
}

fn in_open_arc(a: Semi, b: Semi, half: Ordering) -> bool {
    match half {
        Ordering::Less => a == Forward && b == Backward,
        Ordering::Equal => a == Forward,
        Ordering::Greater => !(b == Forward && a == Backward),
    }
}

impl Curve {
    fn at(self, p: Pt, f: f64, offset: f64) -> Semi {
        let (a, s, o) = (self.start, self.sign * self.sweep, self.sign * offset);
        let terms = [(a, 1.), (s, f), (o, 1.)];
        semi(self, p, a + s * f + o, || {
            Rational::new(&terms, (false, Uint::limbs(1), 0))
        })
    }

    fn cmp_bound(self, p: Pt, l: f64, h: f64, b: f64) -> Ordering {
        if b == l || b == h {
            return (b == l).cmp(&(b == h));
        }
        let (a, s) = (self.start, self.sign * self.sweep);
        let terms = [(a, h), (a, -l), (s, b), (s, -l)];
        let exact = || Rational::new(&terms, exact_dot(&[(h, 1.), (-l, 1.)]));
        let end = semi(self, p, a + s * ((b - l) / (h - l)), exact);
        let t = 2. * self.sweep;
        let half = exact_dot_sign(&[(t, b), (t, -l), (-1., h), (1., l)]);
        match end {
            Same => Ordering::Equal,
            _ if in_open_arc(self.at(p, 0., 0.), end, half) => Ordering::Less,
            _ => Ordering::Greater,
        }
    }

    fn raw(self, p: Pt) -> f64 {
        let d = (self.sign * (angle(p, self.center) - self.start)).rem_euclid(1.);
        if d < 0.01 * self.sweep || d > 0.99 * self.sweep {
            let mid = self.at(p, 0.5, 0.);
            if d > 0.5 * self.sweep && mid == Backward {
                return 0.;
            }
            if d < 0.5 * self.sweep && mid == Forward {
                return 1.;
            }
        }
        (d / self.sweep).clamp(0., 1.)
    }
}

fn angle(p: Pt, center: Pt) -> f64 {
    let [x, y, h, k] = [p.x, p.y, center.x, center.y].map(f64::from);
    (y - k).atan2(x - h) / TAU
}

fn semi(c: Curve, p: Pt, approx: f64, target: impl FnOnce() -> Rational) -> Semi {
    let d = (angle(p, c.center) - approx).rem_euclid(1.);
    let gap = d.rem_euclid(0.5);
    let cw = if gap > 1e-9 && gap < 0.5 - 1e-9 {
        d < 0.5
    } else {
        let target = target();
        let (i, r) = target.octant_rem();
        let cos = [1., 1., 0., -1., -1., -1., 0., 1.];
        let (a, b) = (cos[i], cos[(i + 6) % 8]);
        let [x, y, h, k] = [p.x, p.y, c.center.x, c.center.y].map(f64::from);
        let axis = |u, v| exact_dot(&[(x, u), (y, v), (-h, u), (-k, v)]);
        let (nx, x, e) = axis(a, b);
        let (ny, y, f) = axis(-b, a);
        if r.is_zero() && y.is_zero() {
            return if nx { Opposite } else { Same };
        }
        let (x, y) = align(x, e, y, f);
        if r.is_zero() || nx != ny && !y.is_zero() || y.cmp_u(&x).is_ge() {
            !ny
        } else if y.is_zero() {
            nx
        } else {
            cross_positive(&x, &y, &r, &target.den) != nx
        }
    };
    [Backward, Forward][usize::from(cw == (c.sign > 0.))]
}

fn atan_recip(q: u64, bits: usize) -> Uint {
    let mut power = Uint::limbs(1).shl(bits).div_u64(q);
    let mut sum = Uint::default();
    let mut n = 1;
    while !power.is_zero() {
        let term = power.div_u64(n);
        sum = sum.combine(&term, n % 4 != 1);
        power = power.div_u64(q * q);
        n += 2;
    }
    sum
}

/// Niven's theorem excludes rational slopes inside the open octant.
fn cross_positive(x: &Uint, y: &Uint, r: &Uint, q: &Uint) -> bool {
    let mut bits = 128;
    loop {
        let pi4 = atan_recip(5, bits).shl(2).sub(&atan_recip(239, bits));
        let theta = pi4.mul(r).div_floor(q).0;
        let mut term = Uint::limbs(1).shl(bits);
        let mut trig = [term.clone(), Uint::default()];
        let mut n = 1_u64;
        while !term.is_zero() {
            term = term.mul(&theta).shr(bits).div_u64(n);
            let t = &mut trig[usize::from(!n.is_multiple_of(2))];
            *t = t.combine(&term, n % 4 >= 2);
            n += 1;
        }
        let lhs = y.mul(&trig[0]);
        let rhs = x.mul(&trig[1]);
        let margin = x.add(y).mul(&Uint::limbs((16 * bits).as_()));
        let greater = lhs.cmp_u(&rhs).is_gt();
        let (hi, lo) = if greater { (lhs, rhs) } else { (rhs, lhs) };
        if hi.cmp_u(&lo.add(&margin)).is_gt() {
            return greater;
        }
        bits *= 2;
    }
}
