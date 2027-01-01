use kithara_platform::{sync::Arc, time::Duration};
use kithara_ui_input::{
    Curve, CurvedScalar, Detent,
    Direction::{Clockwise, Counterclockwise},
    PressPolicy,
    Projection::{Angular, Vertical},
    RepeatPolicy, RepeatStage,
};
use serde::{Deserialize, Serialize};

use super::module::{ControlNode, HitRegion};
#[cfg(feature = "render")]
use crate::{compile::CompiledUi, ids::InternId};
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

/// The allocation identifies one binding in one compiled document.
pub(crate) type BoundPress = Arc<PressPolicy>;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Behavior {
    Curved(CurvedScalar, Arc<HitRegion>),
    Press { policy: BoundPress, choice: bool },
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
                    clockwise: cw,
                    angular,
                    top,
                    height,
                    range,
                    detent,
                    region,
                },
                ControlNode::Fader { .. },
            ) => {
                let direction = if *cw { Clockwise } else { Counterclockwise };
                let projection = if *angular { Angular } else { Vertical };
                let detent =
                    detent.map(|DetentSpec { value, low, high }| Detent { value, low, high });
                let center = Pt { x: *x, y: *y };
                let arc = Curve::new(center, *radius, *start_turns, *sweep_turns, direction);
                let spec = arc
                    .and_then(|c| CurvedScalar::new(c, projection, *top, *height, *range, detent))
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
                Ok(Behavior::Curved(spec, Arc::new(region.clone())))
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
                let (hold, window) = (hold_ms.map(ms), double_ms.map(ms));
                let stage = |s: &StageSpec| RepeatStage {
                    start: ms(s.start_ms),
                    interval: ms(s.interval_ms),
                };
                stages
                    .as_ref()
                    .map(|list| RepeatPolicy::new(list.iter().map(stage).collect()))
                    .transpose()
                    .and_then(|repeat| PressPolicy::new(hold, repeat, window, *tolerance))
                    .map(|policy| Behavior::Press {
                        policy: Arc::new(policy),
                        choice: false,
                    })
                    .map_err(|source| UiDocError::Press {
                        origin: origin.clone(),
                        path: path.to_owned(),
                        source,
                    })
            }
            _ => Err(UiDocError::interaction_target(origin, path.to_owned())),
        }
    }
}

#[cfg(feature = "render")]
impl CompiledUi {
    #[cfg(any(feature = "iced", feature = "masonry"))]
    pub(crate) fn curve(&self, path: &str) -> Option<(CurvedScalar, &Arc<HitRegion>)> {
        match self.interactions.get(path)? {
            Behavior::Curved(spec, region) => Some((*spec, region)),
            Behavior::Press { .. } => None,
        }
    }

    /// Plain choices share the popover engine for keyboard navigation.
    pub(crate) fn delegates_input(&self, path: InternId) -> bool {
        matches!(
            self.interactions.get(self.route(path)),
            Some(Behavior::Curved(..) | Behavior::Press { choice: false, .. })
        )
    }

    #[cfg(any(feature = "iced", feature = "masonry"))]
    pub(crate) fn press_policy(&self, path: &str) -> Option<BoundPress> {
        match self.interactions.get(path)? {
            Behavior::Press { policy, .. } => Some(Arc::clone(policy)),
            Behavior::Curved(..) => None,
        }
    }
}
