use num_traits::cast::AsPrimitive;

use super::flex::Item;
use crate::layout::Axis;

#[derive(Clone, Copy, Default)]
pub(super) struct Allocation {
    is_pinned: bool,
    extent: f32,
}

impl Allocation {
    pub(super) const fn extent(self) -> f32 {
        self.extent
    }
}

pub(super) fn allocate(items: &[Item], axis: Axis, remaining: f32) -> Vec<Allocation> {
    let minimum_sum = items
        .iter()
        .filter(|item| item.main_weight(axis) != 0.0)
        .map(|item| f64::from(minimum(item)))
        .sum::<f64>();
    let mut allocations = vec![Allocation::default(); items.len()];

    if minimum_sum > f64::from(remaining) {
        let scale = if minimum_sum > 0.0 {
            f64::from(remaining) / minimum_sum
        } else {
            0.0
        };

        for (item, allocation) in items.iter().zip(&mut allocations) {
            if item.main_weight(axis) != 0.0 {
                allocation.extent = (f64::from(minimum(item)) * scale).as_();
            }
        }
        return allocations;
    }

    let pool = pin_bounded(items, &mut allocations, axis, f64::from(remaining));
    distribute_unpinned(items, &mut allocations, axis, pool);
    allocations
}

fn pin_bounded(items: &[Item], allocations: &mut [Allocation], axis: Axis, mut pool: f64) -> f64 {
    loop {
        let weight_sum = remaining_weight(items, allocations, axis);
        if weight_sum == 0.0 {
            break;
        }

        let Some(total_violation) = measure_violation(items, allocations, axis, pool, weight_sum)
        else {
            break;
        };

        let mut pinned_any = false;
        let mut pinned_extent = 0.0;
        for (item, allocation) in items.iter().zip(&mut *allocations) {
            if allocation.is_pinned {
                continue;
            }
            let weight = item.main_weight(axis);
            if weight == 0.0 {
                continue;
            }
            let share = pool * f64::from(weight) / weight_sum;
            let item_min = minimum(item);
            let item_max = maximum(item);
            let pin = if total_violation > 0.0 {
                (share < f64::from(item_min)).then_some(item_min)
            } else if total_violation < 0.0 {
                item_max.filter(|max| share > f64::from(*max))
            } else if share < f64::from(item_min) {
                Some(item_min)
            } else {
                item_max.filter(|max| share > f64::from(*max))
            };
            if let Some(extent) = pin {
                *allocation = Allocation {
                    is_pinned: true,
                    extent,
                };
                pinned_extent += f64::from(extent);
                pinned_any = true;
            }
        }
        if !pinned_any {
            break;
        }
        pool = (pool - pinned_extent).max(0.0);
    }

    pool
}

fn measure_violation(
    items: &[Item],
    allocations: &[Allocation],
    axis: Axis,
    pool: f64,
    weight_sum: f64,
) -> Option<f64> {
    let mut total_violation = 0.0;
    let mut any_violation = false;
    for (item, allocation) in items.iter().zip(allocations) {
        if allocation.is_pinned {
            continue;
        }
        let weight = item.main_weight(axis);
        if weight == 0.0 {
            continue;
        }
        let share = pool * f64::from(weight) / weight_sum;
        let item_min = f64::from(minimum(item));
        if share < item_min {
            any_violation = true;
            total_violation += item_min - share;
        } else if let Some(max) = maximum(item).map(f64::from).filter(|max| share > *max) {
            any_violation = true;
            total_violation += max - share;
        }
    }
    any_violation.then_some(total_violation)
}

fn distribute_unpinned(items: &[Item], allocations: &mut [Allocation], axis: Axis, pool: f64) {
    let weight_sum = remaining_weight(items, allocations, axis);
    if weight_sum == 0.0 {
        return;
    }
    let Some(last) = items
        .iter()
        .zip(&*allocations)
        .rposition(|(item, allocation)| item.main_weight(axis) != 0.0 && !allocation.is_pinned)
    else {
        return;
    };
    let mut exact = 0.0;
    let mut placed = 0.0;
    for (index, (item, allocation)) in items.iter().zip(&mut *allocations).enumerate() {
        let weight = item.main_weight(axis);
        if weight != 0.0 && !allocation.is_pinned {
            exact += pool * f64::from(weight) / weight_sum;
            let edge = if index == last {
                exact
            } else {
                let rounded = exact.round();
                rounded_max_cap(item).map_or(rounded, |cap| rounded.min(placed + cap))
            };
            allocation.extent = (edge - placed).as_();
            placed = edge;
        }
    }
    rebalance_last_overflow(items, allocations, axis, last);
}

fn rebalance_last_overflow(
    items: &[Item],
    allocations: &mut [Allocation],
    axis: Axis,
    last: usize,
) {
    let Some(exact_max) = maximum(&items[last]).map(f64::from) else {
        return;
    };
    let Some(integer_cap) = rounded_max_cap(&items[last]) else {
        return;
    };
    let mut last_extent = f64::from(allocations[last].extent);
    if last_extent <= integer_cap {
        return;
    }
    let remaining = shed_excess(
        items,
        allocations,
        axis,
        last,
        last_extent - integer_cap,
        rounded_max_cap,
    );
    last_extent = integer_cap + remaining;
    if last_extent > exact_max {
        let _undistributed = shed_excess(
            items,
            allocations,
            axis,
            last,
            last_extent - exact_max,
            |item| maximum(item).map(f64::from),
        );
        last_extent = exact_max;
    }
    allocations[last].extent = last_extent.min(exact_max).as_();
}

fn shed_excess(
    items: &[Item],
    allocations: &mut [Allocation],
    axis: Axis,
    skip: usize,
    mut excess: f64,
    cap_of: fn(&Item) -> Option<f64>,
) -> f64 {
    for (index, (item, allocation)) in items.iter().zip(allocations).enumerate() {
        if excess <= 0.0 {
            break;
        }
        if index == skip || allocation.is_pinned || item.main_weight(axis) == 0.0 {
            continue;
        }
        let current = f64::from(allocation.extent);
        let give = cap_of(item).map_or(excess, |cap| excess.min((cap - current).max(0.0)));
        if give > 0.0 {
            allocation.extent = (current + give).as_();
            excess -= give;
        }
    }
    excess
}

fn rounded_max_cap(item: &Item) -> Option<f64> {
    maximum(item).map(|max| {
        let max = f64::from(max);
        let floored = max.floor();
        if floored >= f64::from(minimum(item)) {
            floored
        } else {
            max
        }
    })
}

fn remaining_weight(items: &[Item], allocations: &[Allocation], axis: Axis) -> f64 {
    items
        .iter()
        .zip(allocations)
        .filter(|(_, allocation)| !allocation.is_pinned)
        .map(|(item, _)| f64::from(item.main_weight(axis)))
        .sum()
}

fn minimum(item: &Item) -> f32 {
    item.main_minimum.unwrap_or(0.0).max(0.0)
}

fn maximum(item: &Item) -> Option<f32> {
    item.main_maximum.map(|max| max.max(minimum(item)))
}
