use num_traits::cast::AsPrimitive;

use super::{
    Axis, Band, Change, Edit, Error, Frame, Handle, Region,
    model::{Motion, SnapTarget, cmp_limbs, find_max_ticks, next_tick},
    phase::{Endpoint, phase_jump},
};
use crate::{
    atoms::pivot::range::Range,
    draw::{DrawListBuilder, Pt, Rect, Transform},
    interact::{
        Hit, Input, Key, MOUSE, Outcome, PointerButton, PointerId, PointerInput, PointerOwnership,
        PointerPhase,
    },
    render::{Skin, custom::TextMeasurer},
};

struct Capture {
    handle: Handle,
    preview: Option<Change>,
    pointer: PointerId,
    button: Option<PointerButton>,
    linked: bool,
    exact: bool,
    press_x: f32,
    press_bounds: Rect,
    press_axis: Axis,
}

impl Capture {
    fn motion(&self, axis: Axis, bounds: Rect, x: f32, region: Region) -> (Motion, SnapTarget) {
        let origin = region.pair(self.handle.band)[self.handle.index()];
        let (before, old) = (self.press_axis.viewport, self.press_bounds);
        let same = axis.viewport == before && bounds.x == old.x && bounds.w == old.w;
        let motion = if same && x == self.press_x {
            Motion::Fixed(0.)
        } else if self.exact {
            Motion::ExactDrag(axis, bounds, x, origin)
        } else {
            Motion::OffsetDrag(axis, bounds, x, self.press_axis, old, self.press_x)
        };
        let target = if self.exact {
            SnapTarget::Point(x)
        } else {
            SnapTarget::Offset {
                origin,
                at_x: x,
                press_x: self.press_x,
                press_bounds: old,
                press_viewport: before,
            }
        };
        (motion, target)
    }
}

fn valid_pointer(bounds: Rect, at: Pt) -> bool {
    bounds.x.is_finite() && bounds.w.is_finite() && bounds.w > 0. && at.x.is_finite()
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct Editor {
    axis: Axis,
    capture: Option<Capture>,
    #[field(get(copy,name=focused))]
    focus: Option<Handle>,
    #[field(get(copy))]
    accepted: Region,
    grid: Vec<f64>,
    linked: [bool; 2],
    radius: f32,
}

impl Editor {
    const RELATIVE_STEP_TOL: f64 = 1e-6;

    /// # Errors
    /// Reject invalid bounds, projections, steps and axes.
    pub fn new(accepted: Region, axis: Axis) -> Result<Self, Error> {
        accepted.check(axis)?;
        Ok(Self {
            accepted,
            axis,
            linked: [false; 2],
            grid: Vec::new(),
            radius: 0.,
            focus: None,
            capture: None,
        })
    }

    fn begin(
        &mut self,
        bounds: Rect,
        at: Pt,
        pointer: PointerId,
        button: Option<PointerButton>,
    ) -> bool {
        if self.capture.is_some() {
            return false;
        }
        let Some(handle) = self.hit(bounds, at) else {
            return false;
        };
        self.focus = Some(handle);
        let origin = self.accepted.pair(handle.band)[handle.index()];
        self.capture = Some(Capture {
            pointer,
            button,
            handle,
            linked: self.linked[handle.band as usize],
            exact: self.axis.x(bounds, origin) == at.x,
            press_x: at.x,
            press_bounds: bounds,
            press_axis: self.axis,
            preview: None,
        });
        true
    }

    /// Explicitly select a source and install its projection.
    /// # Errors
    /// Reject invalid projections and older revisions of the current source.
    pub fn bind(&mut self, next: Region, axis: Axis) -> Result<Option<Edit>, Error> {
        let old = self.accepted.source;
        if old.key == next.source.key && old.revision > next.source.revision {
            return Err(Error::Stale);
        }
        next.check(axis)?;
        let cancel = if next == self.accepted {
            None
        } else {
            self.cancel()
        };
        if old != next.source {
            self.grid.clear();
        }
        self.accepted = next;
        self.axis = axis;
        Ok(cancel)
    }

    pub fn cancel(&mut self) -> Option<Edit> {
        self.capture
            .take()
            .map(|held| Edit::Cancel(self.accepted.source, held.handle))
    }

    fn change(
        &self,
        handle: Handle,
        linked: bool,
        motion: Motion,
        target: SnapTarget,
        area: Rect,
    ) -> Change {
        let region = self.accepted;
        let mut pair = region.pair(handle.band);
        let [lo, hi] = match handle.band {
            Band::Fade => region.trim,
            Band::Trim => region.extent,
        };
        let index = handle.index();
        let origin = pair[index];
        let opposite = pair[1 - index];
        let step = region.step;
        let (min, max) = tick_limits(region, handle, linked, [lo, hi]);
        let snapped = self
            .grid
            .iter()
            .filter_map(|&candidate| {
                let inside = match (linked, handle.band, index) {
                    (true, _, _) => (lo..=hi).contains(&candidate),
                    (_, Band::Fade, 0) => (lo..=opposite).contains(&candidate),
                    (_, Band::Fade, _) => (opposite..=hi).contains(&candidate),
                    (_, Band::Trim, 0) => (lo..opposite).contains(&candidate),
                    (_, Band::Trim, _) => opposite < candidate && candidate <= hi,
                };
                inside.then_some(())?;
                let rounded = exact_ticks(candidate, origin, step)?;
                if !(min..=max).contains(&rounded)
                    || (linked && apply_linked(pair, lo, hi, rounded, step, handle.band).is_none())
                {
                    return None;
                }
                Some((
                    target.distance(self.axis, area, candidate, self.radius)?,
                    rounded,
                ))
            })
            .min_by(|a, b| cmp_limbs(&a.0, &b.0));
        let ticks = match snapped {
            Some((_, ticks)) => ticks,
            None if min > max => 0.,
            None => motion.round(min, max, step),
        };
        if linked {
            pair = resolve_linked(pair, lo, hi, ticks, step, handle.band);
        } else {
            let raw = ticks.mul_add(step, origin);
            let mut value = if raw.is_finite() {
                raw.clamp(lo, hi)
            } else {
                origin
            };
            if (index == 0 && value >= opposite) || (index == 1 && value <= opposite) {
                value = match handle.band {
                    Band::Fade => opposite,
                    Band::Trim => origin,
                };
            }
            pair[index] = value;
        }
        Change {
            source: region.source,
            handle,
            pair,
        }
    }

    #[must_use]
    pub fn display(&self, band: Band) -> [f64; 2] {
        self.capture
            .as_ref()
            .and_then(|c| c.preview)
            .filter(|c| c.handle.band == band)
            .map_or_else(|| self.accepted.pair(band), |c| c.pair)
    }

    pub fn drag(&mut self, bounds: Rect, at: Pt) -> Option<Edit> {
        if !valid_pointer(bounds, at) {
            return None;
        }
        let held = self.capture.as_ref()?;
        let (motion, target) = held.motion(self.axis, bounds, at.x, self.accepted);
        let change = self.change(held.handle, held.linked, motion, target, bounds);
        let held = self.capture.as_mut()?;
        if held.preview == Some(change)
            || (held.preview.is_none() && change.pair == self.accepted.pair(change.handle.band))
        {
            return None;
        }
        held.preview = Some(change);
        Some(Edit::Preview(change))
    }

    pub fn focus(&mut self, handle: Handle) {
        if self.capture.is_none() {
            self.focus = Some(handle);
        }
    }

    #[must_use]
    pub const fn frame(&self, bounds: Rect) -> Frame {
        Frame {
            bounds,
            axis: self.axis,
            source: self.accepted.source,
            extent: self.accepted.extent,
        }
    }

    /// # Errors
    /// Reject nonfinite points or a negative or nonfinite logical radius.
    pub fn grid(&mut self, mut points: Vec<f64>, radius: f32) -> Result<(), Error> {
        if !radius.is_finite() || radius < 0. || points.iter().any(|p| !p.is_finite()) {
            return Err(Error::Grid);
        }
        points.sort_by(f64::total_cmp);
        points.dedup();
        self.grid = points;
        self.radius = radius;
        Ok(())
    }

    #[must_use]
    pub fn hit(&self, bounds: Rect, at: Pt) -> Option<Handle> {
        if !valid_pointer(bounds, at) {
            return None;
        }
        let right_edge = at.x == bounds.x + bounds.w && bounds.contains(Pt { x: bounds.x, ..at });
        if !bounds.contains(at) && !right_edge {
            return None;
        }
        let band = if at.y < bounds.y + bounds.h / 2. {
            Band::Fade
        } else {
            Band::Trim
        };
        let focused = self.focus.filter(|h| h.band == band).map(|h| h.edge);
        Some(Handle {
            band,
            edge: self
                .axis
                .nearest_edge(bounds, at.x, self.display(band), focused),
        })
    }

    /// Forward the host hit in logical coordinates, including cancellation.
    pub fn input(&mut self, input: Input<'_>, hit: Hit) -> Outcome<Edit> {
        match input {
            Input::Pointer(p)
                if p.presses_primary()
                    && hit
                        .inside()
                        .is_some_and(|at| self.begin(hit.area(), at, p.id, p.button)) =>
            {
                Outcome::captured().with_ownership(PointerOwnership::Claim)
            }
            Input::Pointer(p)
                if self
                    .capture
                    .as_ref()
                    .is_some_and(|c| c.pointer == p.id || p == PointerInput::cancel_every()) =>
            {
                match p.phase {
                    _ if self.capture.as_ref().is_some_and(|c| p.releases(c.button)) => {
                        terminal(self.release())
                    }
                    PointerPhase::Leave | PointerPhase::Cancel => terminal(self.cancel()),
                    PointerPhase::Move | PointerPhase::MoveLongPress => hit
                        .at()
                        .and_then(|at| self.drag(hit.area(), at))
                        .map_or_else(Outcome::captured, Outcome::set),
                    _ => Outcome::captured(),
                }
            }
            Input::KeyPressed {
                key: Key::Escape, ..
            } if self.capture.is_some() => terminal(self.cancel()),
            Input::KeyPressed { key, .. } if self.capture.is_none() => self.key(key, hit.area()),
            _ => Outcome::IGNORED,
        }
    }

    fn key(&mut self, key: Key<'_>, bounds: Rect) -> Outcome<Edit> {
        match key {
            Key::ArrowUp | Key::ArrowDown => {
                let order = Handle::ORDER;
                let current = order.iter().position(|&h| Some(h) == self.focus);
                let next = if key == Key::ArrowDown {
                    current.map_or(0, |i| i + 1)
                } else {
                    current.unwrap_or(0) + order.len() - 1
                };
                self.focus = Some(order[next % order.len()]);
                Outcome::captured()
            }
            Key::ArrowLeft | Key::ArrowRight => {
                let Some(handle) = self.focus else {
                    return Outcome::IGNORED;
                };
                let pair = self.accepted.pair(handle.band);
                let direction = if key == Key::ArrowRight { 1. } else { -1. };
                let [a, b] = self.axis.viewport;
                let origin = pair[handle.index()];
                let delta = direction * self.accepted.step;
                let frac = ((origin - a) + delta) / (b - a);
                let target_x = bounds.x + AsPrimitive::<f32>::as_(frac * f64::from(bounds.w));
                let linked = self.linked[handle.band as usize];
                let change = self.change(
                    handle,
                    linked,
                    Motion::Fixed(direction),
                    SnapTarget::Point(target_x),
                    bounds,
                );
                if change.pair == pair {
                    Outcome::captured()
                } else {
                    Outcome::set(Edit::Commit(change))
                }
            }
            _ => Outcome::IGNORED,
        }
    }

    pub fn link(&mut self, band: Band, linked: bool) {
        self.linked[band as usize] = linked;
    }

    /// Paint the supplied backdrop and markers atomically in one clip.
    /// # Errors
    /// Return the backdrop error without publishing a partial frame.
    pub fn paint<F>(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextMeasurer<'_>,
        bounds: Rect,
        skin: &Skin,
        backdrop: F,
    ) -> Result<(), Error>
    where
        F: FnOnce(&mut DrawListBuilder, Frame) -> Result<(), Error>,
    {
        let mut layer = list.child();
        let frame = self.frame(bounds);
        backdrop(&mut layer, frame)?;
        let [a, b] = self.axis.viewport;
        let first = self.grid.partition_point(|p| *p < a);
        let last = self.grid.partition_point(|p| *p <= b);
        for &point in &self.grid[first..last] {
            frame.rule(
                &mut layer,
                self.axis.x(bounds, point),
                skin.wave.grid_width,
                skin.rgba(skin.wave.grid_color),
            );
        }
        frame.paint_cursor(&mut layer, skin);
        let painter = Range::new(skin);
        let h = bounds.h / 2.;
        for (band, y) in [(Band::Fade, bounds.y), (Band::Trim, bounds.y + h)] {
            let pair = self.display(band).map(|p| self.axis.x(bounds, p));
            painter.paint_at(&mut layer, Rect { h, y, ..bounds }, pair);
        }
        if let Some(handle) = self.focus {
            let label = handle.name();
            let run = text.shape(label, skin.text.section, Some(bounds.w));
            layer.text(
                &run,
                label,
                Transform::translate(Pt {
                    x: bounds.x,
                    y: bounds.y,
                }),
                skin.rgba(skin.range.thumb_color),
            );
        }
        list.clip(bounds, layer.finish());
        Ok(())
    }

    pub fn press(&mut self, bounds: Rect, at: Pt) -> bool {
        self.begin(bounds, at, MOUSE, Some(PointerButton::Primary))
    }

    pub fn release(&mut self) -> Option<Edit> {
        let held = self.capture.take()?;
        Some(held.preview.map_or(
            Edit::Cancel(self.accepted.source, held.handle),
            Edit::Commit,
        ))
    }

    /// Apply an update to the bound source. View changes retain capture.
    /// # Errors
    /// Reject invalid projections and older revisions of the current source.
    pub fn replace(&mut self, next: Region, axis: Axis) -> Result<Option<Edit>, Error> {
        if next.source.key != self.accepted.source.key {
            return Err(Error::Stale);
        }
        self.bind(next, axis)
    }
}

fn tick_limits(region: Region, handle: Handle, linked: bool, [lo, hi]: [f64; 2]) -> (f64, f64) {
    let pair = region.pair(handle.band);
    let step = region.step;
    let index = handle.index();
    let mut min = -max_ticks(-pair[0], -lo, step);
    let mut max = max_ticks(pair[1], hi, step);
    if !linked {
        let (start, end) = if index == 0 {
            (pair[0], pair[1])
        } else {
            (-pair[1], -pair[0])
        };
        let room = match handle.band {
            Band::Fade => max_ticks(start, end, step),
            Band::Trim => find_max_ticks(f64::MAX, |k| {
                let next = k.mul_add(step, start);
                next.is_finite() && next < end
            }),
        };
        if index == 0 {
            max = room;
        } else {
            min = -room;
        }
    }
    (min, max)
}

fn apply_linked(
    pair: [f64; 2],
    lo: f64,
    hi: f64,
    ticks: f64,
    step: f64,
    band: Band,
) -> Option<[f64; 2]> {
    let mut next = pair.map(|p| ticks.mul_add(step, p));
    if !next.iter().all(|p| p.is_finite()) {
        return None;
    }
    let shifted = next;
    if next[0] < lo && lo - next[0] <= bound_tol(pair[0], lo, ticks, step) {
        next[0] = lo;
    }
    if next[1] > hi && next[1] - hi <= bound_tol(pair[1], hi, ticks, step) {
        next[1] = hi;
    }
    if !next.iter().all(|p| (lo..=hi).contains(p)) {
        return None;
    }
    let orig_width = pair[1] - pair[0];
    let next_width = next[1] - next[0];
    if next_width <= 0. && (band == Band::Trim || orig_width > 0. || next_width < 0.) {
        return None;
    }
    if (next_width - orig_width).abs() <= width_tol(orig_width) {
        return Some(next);
    }
    (shifted[1] - shifted[0] == orig_width
        && (shifted[0] == lo.next_down() || shifted[1] == hi.next_up())
        && same_tick_count(pair, next, step))
    .then_some(next)
}

fn same_tick_count(pair: [f64; 2], next: [f64; 2], step: f64) -> bool {
    exact_ticks(pair[1], pair[0], step)
        .is_some_and(|count| count >= 1. && exact_ticks(next[1], next[0], step) == Some(count))
}

/// Allow two ULPs of width error. An exact shift can snap to a decimal bound.
fn width_tol(orig_width: f64) -> f64 {
    if orig_width > 0. {
        2. * ulp_at(orig_width)
    } else {
        0.
    }
}

fn bound_tol(origin: f64, bound: f64, ticks: f64, step: f64) -> f64 {
    let scale = origin.abs().max(bound.abs());
    let step_tol = (ticks.abs() + 1.) * f64::EPSILON * step.abs();
    (2. * ulp_at(scale) + step_tol).min(Editor::RELATIVE_STEP_TOL * step.abs())
}

fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let s = a + b;
    let v = s - a;
    let err = (a - (s - v)) + (b - v);
    (s, err)
}

fn two_prod(a: f64, b: f64) -> (f64, f64) {
    let p = a * b;
    let err = a.mul_add(b, -p);
    (p, if err.is_finite() { err } else { 0. })
}

fn prev_tick(k: f64) -> f64 {
    (k - 1.).min(k.next_down())
}

fn max_ticks(origin: f64, bound: f64, step: f64) -> f64 {
    find_max_ticks(f64::MAX, |k| {
        let next = k.mul_add(step, origin);
        bound > origin && next.is_finite() && next - bound <= bound_tol(origin, bound, k, step)
    })
}

/// Use biased exponents. Subnormal widths share the minimum normal exponent.
fn max_width_coord(width: f64, tol: f64) -> f64 {
    const FRACTION_BITS: u32 = f64::MANTISSA_DIGITS - 1;
    const INF_EXP: u64 = f64::INFINITY.to_bits() >> FRACTION_BITS;

    let lo = (width - tol).max(f64::from_bits(1)).to_bits();
    let hi = width + tol;
    if !hi.is_finite() {
        return f64::INFINITY;
    }
    let hi = hi.to_bits();
    let hi_exp = hi >> FRACTION_BITS;
    let (exp, zeros) = if hi_exp > lo >> FRACTION_BITS {
        (hi_exp, FRACTION_BITS)
    } else {
        let orig_z = (width.to_bits() | (1 << FRACTION_BITS)).trailing_zeros();
        let diff = lo ^ hi;
        let span_z = if diff == 0 {
            0
        } else {
            63 - diff.leading_zeros()
        };
        (hi_exp.max(1), orig_z.max(span_z))
    };
    let limit = exp + u64::from(zeros) + 1;
    if limit >= INF_EXP {
        f64::INFINITY
    } else {
        f64::from_bits(limit << FRACTION_BITS)
    }
}

fn binade_info(n: f64, e: f64, sign: f64) -> (f64, f64) {
    let magnitude = n.abs();
    let toward_zero = n * sign > 0. || (n == 0. && e * sign > 0.);
    let mut base = f64::from_bits(magnitude.to_bits() & (0x7ff << 52));
    let residual = e * n.signum();
    if magnitude == base && (residual < 0. || (residual == 0. && toward_zero)) {
        base *= 0.5;
    }
    let boundary = if toward_zero {
        if base <= f64::MIN_POSITIVE { 0. } else { base }
    } else {
        -2. * base.max(f64::MIN_POSITIVE)
    };
    (ulp_at(base), sign * boundary)
}

fn rem_mod(x: f64, period: f64) -> f64 {
    if x.abs() >= period * 2_f64.powi(53) {
        0.
    } else {
        (-(x / period).round()).mul_add(period, x)
    }
}

fn fma_residual(p: f64, k: f64, stride: f64, n: f64) -> (f64, f64, bool) {
    let (delta, delta_err) = two_prod(k, stride);
    let (p, delta, delta_err, n, scale) = if delta.is_finite() && (p + delta).is_finite() {
        (p, delta, delta_err, n, 1.)
    } else {
        let (dh, de) = two_prod(0.5 * k, stride);
        if n.abs() >= 2. * f64::MIN_POSITIVE {
            (0.5 * p, dh, de, 0.5 * n, 2.)
        } else {
            let (sh, eh) = two_sum(0.5 * p, dh);
            (2. * sh, 2. * eh, 2. * de, n, 1.)
        }
    };
    let (s, e) = two_sum(p, delta);
    let (d0, d1) = two_sum(s, -n);
    let (a, b) = two_sum(d0, delta_err);
    let (c, d) = two_sum(a, e);
    let (f, g) = two_sum(c, d1);
    let (hi, lo) = two_sum(f, b + d + g);
    (scale * hi, scale * lo, b == 0. && d == 0. && g == 0.)
}

fn empty_window(lo: Endpoint, hi: Endpoint) -> bool {
    lo.0 > hi.0 || (lo.0 == hi.0 && (lo.1 || hi.1))
}

fn in_window(x: f64, lo: Endpoint, hi: Endpoint) -> bool {
    (x > lo.0 || (!lo.1 && x == lo.0)) && (x < hi.0 || (!hi.1 && x == hi.0))
}

fn window_edge(
    center: (f64, f64),
    offset: f64,
    res: (f64, bool),
    limit: f64,
    odd_open: bool,
    upper: bool,
) -> Endpoint {
    let (s, e) = two_sum(center.0, offset);
    let (t1, t2) = two_sum(e, center.1);
    let (t3, t4) = two_sum(t1, -res.0);
    let (val, rem) = two_sum(s, t3 + (t2 + t4));
    let (lim, lim_r) = two_sum(limit, -res.0);
    let past = if upper {
        (val, rem) >= (lim, lim_r)
    } else {
        (val, rem) <= (lim, lim_r)
    };
    let (base, rem, exact, open_zero) = if past {
        (lim, lim_r, res.1, false)
    } else {
        (val, rem, res.1 && t2 == 0. && t4 == 0., odd_open)
    };
    let inward = if upper { -rem } else { rem };
    if exact && rem == 0. {
        (base, open_zero)
    } else if exact && inward > 0. {
        (base, true)
    } else {
        let out = if upper {
            base.next_up()
        } else {
            base.next_down()
        };
        (out, exact && (out - base).abs() > rem.abs())
    }
}

fn boundary_tick(b: f64, p: f64, stride: f64, prev: f64) -> f64 {
    if !b.is_finite() {
        return 0.;
    }
    let (diff, diff_err) = two_sum(b, -p);
    if !diff.is_finite() {
        let (dh, de) = two_sum(0.5 * b, -0.5 * p);
        let jb = (2. * (dh / stride + de / stride)).floor();
        return if jb < 0. {
            0.
        } else {
            next_tick(next_tick(jb)).min(prev)
        };
    }
    let jb = (diff / stride + diff_err / stride).floor();
    if jb < 0. { 0. } else { next_tick(jb).min(prev) }
}

type Binade = (f64, f64, f64);

fn next_linked_tick(pair: [f64; 2], k: f64, stride: f64, tried: &mut Option<Binade>) -> f64 {
    let prev = prev_tick(k);
    let tk = k - prev;
    let k_bin = if tk > 1. { tk * 2_f64.powi(52) } else { 0. };
    let eff_stride = tk * stride;
    let [n0, n1] = pair.map(|p| k.mul_add(stride, p));
    if ![eff_stride, n0, n1].into_iter().all(f64::is_finite) {
        return prev;
    }
    let a @ (r0, _, _) = fma_residual(pair[0], k, stride, n0);
    let b @ (r1, _, _) = fma_residual(pair[1], k, stride, n1);
    let [(u0, b0), (u1, b1)] =
        [(n0, r0), (n1, r1)].map(|(n, r)| binade_info(n, r, stride.signum()));
    let units = Some((u0, u1, tk));
    if *tried != units {
        *tried = None;
    }
    let boundary = |b, p| boundary_tick(b, p, stride, prev);
    let boundary = boundary(b0, pair[0]).max(boundary(b1, pair[1])).max(k_bin);
    let m_cap = ((k - boundary) / tk).max(1.);
    let retreat = |m: f64| (k - m * tk).max(boundary).min(prev);
    let (width, width_err) = two_sum(pair[1], -pair[0]);
    let (unit, fine) = (u0.max(u1), u0.min(u1));
    let m_count = (width / fine).round();
    let err = width - m_count * fine;
    let tol = width_tol(width);
    if err.abs() > tol {
        return boundary;
    }
    let r = rem_mod(eff_stride, unit);
    if r == 0. {
        if (r0.abs() == 0.5 * u0 || r1.abs() == 0.5 * u1) && tried.is_none() {
            *tried = units;
            return prev;
        }
        return boundary;
    }
    let (sign, (phase, low, exact)) = if u0 > u1 { (-1., a) } else { (1., b) };
    let center = two_sum(sign * err, sign * width_err);
    let edge = |side: f64| {
        let count = ((tol - side * sign * err) / fine).floor().max(0.);
        let odd = u0 != u1 && (m_count - side * sign * count) % 2. != 0.;
        let offset = side * (count + 0.5) * fine;
        let limit = side * 0.5 * unit;
        window_edge(center, offset, (low, exact), limit, odd, side > 0.)
    };
    let (lo, hi) = (edge(-1.), edge(1.));
    if (hi.0 - lo.0 >= unit && !(lo.1 || hi.1)) || in_window(phase, lo, hi) {
        return prev;
    }
    if empty_window(lo, hi) {
        return boundary;
    }
    retreat(linked_phase_distance(m_cap, unit, r, phase, lo, hi))
}

fn linked_phase_distance(k: f64, unit: f64, r: f64, phase: f64, lo: Endpoint, hi: Endpoint) -> f64 {
    if r.abs() < unit * 2_f64.powi(-60) {
        let dist = if in_window(phase, lo, hi) {
            0.
        } else if r > 0. {
            (phase - hi.0).rem_euclid(unit)
        } else {
            (lo.0 - phase).rem_euclid(unit)
        };
        (dist / r.abs()).floor().max(1.)
    } else {
        phase_jump(unit, -r, phase, lo, hi).unwrap_or(k)
    }
}

fn resolve_linked(pair: [f64; 2], lo: f64, hi: f64, ticks: f64, step: f64, band: Band) -> [f64; 2] {
    const MAX_LINKED_STEPS: usize = 512;

    let width = pair[1] - pair[0];
    let sign = ticks.signum();
    let near = if sign > 0. { pair[0] } else { -pair[1] };
    let mut k = ticks.abs();
    if width > 0. {
        let cap = max_width_coord(width, width_tol(width));
        if cap.is_finite() {
            k = k.min(max_ticks(near, cap, step));
        }
    }
    let mut state = None;
    for _ in 0..MAX_LINKED_STEPS {
        if k < 1. {
            break;
        }
        if let Some(next) = apply_linked(pair, lo, hi, sign * k, step, band) {
            return next;
        }
        let shifted = pair.map(|p| (sign * k).mul_add(step, p));
        k = if !shifted[0].is_finite()
            || !shifted[1].is_finite()
            || shifted[0] < lo
            || shifted[1] > hi
        {
            prev_tick(k)
        } else {
            next_linked_tick(pair, k, sign * step, &mut state)
        };
    }
    pair
}

fn terminal(edit: Option<Edit>) -> Outcome<Edit> {
    edit.map_or(Outcome::IGNORED, Outcome::set)
        .with_ownership(PointerOwnership::Release)
}

fn exact_ticks(value: f64, origin: f64, step: f64) -> Option<f64> {
    let delta = value - origin;
    let raw = if delta.is_finite() {
        delta / step
    } else {
        value / step - origin / step
    };
    let nearest = raw.round();
    if !nearest.is_finite() {
        return None;
    }
    let fits = |k: f64| {
        let reconstructed = k.mul_add(step, origin);
        reconstructed.is_finite()
            && (reconstructed - value).abs() <= bound_tol(origin, value, k, step)
    };
    if fits(nearest) {
        return Some(nearest);
    }
    let neighbor = if nearest.mul_add(step, origin) < value {
        next_tick(nearest)
    } else {
        prev_tick(nearest)
    };
    fits(neighbor).then_some(neighbor)
}

fn ulp_at(x: f64) -> f64 {
    let a = x.abs();
    if a == f64::MAX {
        a - a.next_down()
    } else {
        a.next_up() - a
    }
}
