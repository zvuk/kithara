use std::collections::BTreeMap;

use kithara_platform::time::Duration;
use kithara_ui_input::{
    Curve, CurvedScalar, Detent, Direction, PressPolicy, Projection, RepeatPolicy, RepeatStage,
};
use serde::{Deserialize, Serialize};

use super::{ControlNode, HitRegion};
#[cfg(any(feature = "iced", feature = "masonry"))]
use crate::compile::CompiledUi;
use crate::{error::UiDocError, geom::Pt, ids::SourceUri};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DetentSpec {
    pub value: f64,
    pub low: f64,
    pub high: f64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StageSpec {
    pub start_ms: u64,
    pub interval_ms: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub enum Interaction {
    Curved {
        center: (f32, f32),
        radius: f32,
        start_turns: f64,
        sweep_turns: f64,
        clockwise: bool,
        angular: bool,
        top: f32,
        height: f32,
        range: [f64; 2],
        detent: Option<DetentSpec>,
        region: HitRegion,
    },
    Press {
        hold_ms: Option<u64>,
        stages: Option<Vec<StageSpec>>,
        double_ms: Option<u64>,
        tolerance: f32,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Behavior {
    Curved(CurvedScalar, HitRegion),
    Press(PressPolicy),
}

impl Interaction {
    pub(crate) fn bind(
        &self,
        node: &ControlNode,
        origin: &SourceUri,
        path: &str,
    ) -> Result<Behavior, UiDocError> {
        match (self, node) {
            (
                Self::Curved {
                    center: (x, y),
                    radius,
                    start_turns,
                    sweep_turns,
                    clockwise,
                    angular,
                    top,
                    height,
                    range,
                    detent,
                    region,
                },
                ControlNode::Fader { .. },
            ) => {
                let direction = if *clockwise {
                    Direction::Clockwise
                } else {
                    Direction::Counterclockwise
                };
                let projection = if *angular {
                    Projection::Angular
                } else {
                    Projection::Vertical
                };
                let detent = detent.map(|d| Detent {
                    value: d.value,
                    low: d.low,
                    high: d.high,
                });
                let spec = Curve::new(
                    Pt { x: *x, y: *y },
                    *radius,
                    *start_turns,
                    *sweep_turns,
                    direction,
                )
                .and_then(|curve| {
                    CurvedScalar::new(curve, projection, *top, *height, *range, detent)
                })
                .map_err(|source| UiDocError::Curve {
                    origin: origin.clone(),
                    path: path.to_owned(),
                    source,
                })?;
                region.validate().map_err(|source| UiDocError::Geometry {
                    origin: origin.clone(),
                    path: path.to_owned(),
                    source,
                })?;
                Ok(Behavior::Curved(spec, region.clone()))
            }
            (
                Self::Press {
                    hold_ms,
                    stages,
                    double_ms,
                    tolerance,
                },
                ControlNode::Pressable { double, .. },
            ) if double.is_some() == double_ms.is_some() => {
                let ms = Duration::from_millis;
                stages
                    .as_ref()
                    .map(|list| {
                        RepeatPolicy::new(
                            list.iter()
                                .map(|stage| RepeatStage {
                                    start: ms(stage.start_ms),
                                    interval: ms(stage.interval_ms),
                                })
                                .collect(),
                        )
                    })
                    .transpose()
                    .and_then(|repeat| {
                        PressPolicy::new(hold_ms.map(ms), repeat, double_ms.map(ms), *tolerance)
                    })
                    .map(Behavior::Press)
                    .map_err(|source| UiDocError::Press {
                        origin: origin.clone(),
                        path: path.to_owned(),
                        source,
                    })
            }
            _ => Err(UiDocError::InteractionTarget {
                origin: origin.clone(),
                path: path.to_owned(),
            }),
        }
    }
}

pub(crate) fn merge_interactions(
    all: &mut BTreeMap<String, Behavior>,
    incoming: BTreeMap<String, Behavior>,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    for (path, behavior) in incoming {
        if all.insert(path.clone(), behavior).is_some() {
            return Err(UiDocError::InteractionTarget {
                origin: origin.clone(),
                path,
            });
        }
    }
    Ok(())
}

#[cfg(any(feature = "iced", feature = "masonry"))]
impl CompiledUi {
    pub(crate) fn curve(&self, path: &str) -> Option<(CurvedScalar, &HitRegion)> {
        match self.interactions.get(path)? {
            Behavior::Curved(spec, region) => Some((*spec, region)),
            Behavior::Press(_) => None,
        }
    }

    pub(crate) fn press_policy(&self, path: &str) -> Option<PressPolicy> {
        match self.interactions.get(path)? {
            Behavior::Press(policy) => Some(policy.clone()),
            Behavior::Curved(..) => None,
        }
    }
}
