use std::ops::Add;

use fearless_simd::{Simd, prelude::*};
use num_traits::AsPrimitive;

use crate::backend::route::{route, table};

pub(crate) fn sums(input: &[f32], half: usize, first: usize, output: &mut [f32]) -> usize {
    route!(table::centred_sums => (input, half, first, output))
}

pub(crate) fn maxima(input: &[f32], half: usize, first: usize, output: &mut [f32]) -> usize {
    route!(table::centred_maxima => (input, half, first, output))
}

/// Centres `first..` that fit both the input and the output.
fn span(input: usize, first: usize, output: usize) -> usize {
    output.min(input.saturating_sub(first))
}

/// Ordered sum of one centre: the in-range samples left to right, then the
/// replicated head and tail products, zero counts included.
fn sum_at(input: &[f32], head: f32, tail: f32, half: usize, centre: usize) -> f32 {
    let last = input.len().saturating_sub(1);
    let reach = centre.saturating_add(half);
    let missing_left: f32 = half.saturating_sub(centre).as_();
    let missing_right: f32 = reach.saturating_sub(last).as_();
    input
        .get(centre.saturating_sub(half)..=reach.min(last))
        .unwrap_or_default()
        .iter()
        .sum::<f32>()
        + head * missing_left
        + tail * missing_right
}

/// Largest sample of one clipped neighbourhood; a `NaN` never wins.
fn max_at(input: &[f32], half: usize, centre: usize) -> f32 {
    let last = input.len().saturating_sub(1);
    input
        .get(centre.saturating_sub(half)..=centre.saturating_add(half).min(last))
        .unwrap_or_default()
        .iter()
        .fold(f32::NEG_INFINITY, |largest, &value| {
            if value > largest { value } else { largest }
        })
}

fn fill(output: &mut [f32], first: usize, from: usize, to: usize, at: &impl Fn(usize) -> f32) {
    let slots = output.get_mut(from..to).unwrap_or_default();
    for (slot, centre) in slots.iter_mut().zip(first.saturating_add(from)..) {
        *slot = at(centre);
    }
}

/// The slice, half-width and first centre every output position derives from.
#[derive(Clone, Copy)]
struct Centres<'a> {
    input: &'a [f32],
    half: usize,
    first: usize,
}

/// Lanes carry consecutive centres; each lane folds its window left to right,
/// so the order of operations is the scalar order. Centres whose window is
/// clipped, and the partial tail, use the scalar form.
#[inline(always)]
fn windowed<S: Simd>(
    simd: S,
    centres: Centres<'_>,
    output: &mut [f32],
    start: f32,
    fold: impl Fn(S::f32s, S::f32s) -> S::f32s,
    finish: impl Fn(S::f32s) -> S::f32s,
    at: impl Fn(usize) -> f32,
) -> usize {
    let Centres { input, half, first } = centres;
    let count = span(input.len(), first, output.len());
    let width = S::f32s::LEN;
    let last = input.len().saturating_sub(1);
    let lead = half.saturating_sub(first).min(count);
    fill(output, first, 0, lead, &at);
    let mut done = lead;
    'blocks: while let Some(end) = done.checked_add(width).filter(|&end| end <= count) {
        let centre = first.saturating_add(done);
        let Some(base) = centre.checked_sub(half) else {
            break;
        };
        if centre
            .saturating_add(width.saturating_sub(1))
            .saturating_add(half)
            > last
        {
            break;
        }
        let mut accumulator = S::f32s::splat(simd, start);
        for offset in 0..=half.saturating_mul(2) {
            let from = base.saturating_add(offset);
            let Some(window) = input.get(from..from.saturating_add(width)) else {
                break 'blocks;
            };
            accumulator = fold(accumulator, S::f32s::from_slice(simd, window));
        }
        let Some(slots) = output.get_mut(done..end) else {
            break;
        };
        finish(accumulator).store_slice(slots);
        done = end;
    }
    fill(output, first, done, count, &at);
    count
}

#[inline(always)]
pub(crate) fn sums_kernel<S: Simd>(
    simd: S,
    input: &[f32],
    half: usize,
    first: usize,
    output: &mut [f32],
) -> usize {
    let (Some(&head), Some(&tail)) = (input.first(), input.last()) else {
        return 0;
    };
    let no_head = S::f32s::splat(simd, head * 0.0);
    let no_tail = S::f32s::splat(simd, tail * 0.0);
    windowed(
        simd,
        Centres { input, half, first },
        output,
        -0.0,
        |sum, window| sum.add(window),
        |sum| sum.add(no_head).add(no_tail),
        |centre| sum_at(input, head, tail, half, centre),
    )
}

#[inline(always)]
pub(crate) fn maxima_kernel<S: Simd>(
    simd: S,
    input: &[f32],
    half: usize,
    first: usize,
    output: &mut [f32],
) -> usize {
    windowed(
        simd,
        Centres { input, half, first },
        output,
        f32::NEG_INFINITY,
        |largest, window| window.simd_gt(largest).select(window, largest),
        |largest| largest,
        |centre| max_at(input, half, centre),
    )
}
