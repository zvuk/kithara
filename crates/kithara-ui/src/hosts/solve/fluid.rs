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
                pool -= f64::from(extent);
                pinned_any = true;
            }
        }
        if !pinned_any {
            break;
        }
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
    let last = items
        .iter()
        .zip(&*allocations)
        .rposition(|(item, allocation)| item.main_weight(axis) != 0.0 && !allocation.is_pinned);
    let mut exact = 0.0;
    let mut placed = 0.0;
    for (index, (item, allocation)) in items.iter().zip(&mut *allocations).enumerate() {
        let weight = item.main_weight(axis);
        if weight != 0.0 && !allocation.is_pinned {
            exact += pool * f64::from(weight) / weight_sum;
            let edge = if Some(index) == last {
                exact
            } else {
                exact.round()
            };
            allocation.extent = (edge - placed).as_();
            placed = edge;
        }
    }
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
