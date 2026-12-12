use std::num::{NonZeroU16, NonZeroU32};

use kithara::{
    beat::BeatGridModel,
    platform::time::Duration,
    signal::{SessionFrame, SourceSpan},
    warp::{
        AssetAxis, AssetExtent, AssetFrame, Beat, BeatGridId, BeatGridQuery, BeatGridRevision,
        BeatGridSnapshot, MapPoint, MapPosition,
    },
};
use kithara_render::bridge::{SlotMark, SlotSnapshot, SlotState};
use num_traits::{AsPrimitive, ToPrimitive};

/// Independent projection of one actual consumed source mark onto the published Host grid.
#[derive(Debug)]
pub struct GridProjection {
    mark: SlotMark,
    media_origin: Duration,
    source_beat: f64,
    host_beat: f64,
    expected_frame: SessionFrame,
    local_speed: f32,
    source_grid: BeatGridSnapshot,
}

impl GridProjection {
    /// The actual consumed native mark's session coordinate.
    pub const fn consumed_frame(&self) -> SessionFrame {
        self.mark.session
    }

    /// Raw projection facts retained with the diagnostic result.
    pub fn evidence(&self) -> serde_json::Value {
        serde_json::json!({"source_beat": self.source_beat, "host_beat": self.host_beat, "expected_frame": i64::from(self.expected_frame), "consumed_session_frame": i64::from(self.mark.session), "consumed_lane": format!("{:?}", self.mark.lane), "consumed_raw_ns": self.mark.position.as_nanos().to_string(), "media_origin_ns": self.media_origin.as_nanos().to_string()})
    }

    /// Differences between the source's musical phase and the actual consumed session frame.
    pub fn failures(&self) -> Vec<String> {
        let mut failures = Vec::new();
        if self.expected_frame != self.mark.session {
            failures.push(format!(
                "source grid beat {:.12} binds to Host beat {:.12} at {:?}, consumed at {:?}",
                self.source_beat, self.host_beat, self.expected_frame, self.mark.session
            ));
        }
        failures
    }

    delegate::delegate! {
        to self {
            /// The same immutable supplied source grid used by this projection.
            #[field(&source_grid)]
            pub const fn source_grid(&self) -> &BeatGridSnapshot;
            /// Instantaneous source/Host tempo ratio at the actual consumed mark.
            #[field(local_speed)]
            pub const fn local_speed(&self) -> f32;
        }
    }
}

/// Translate exact native source geometry to media time without losing its rational origin.
pub fn consumed_media_seconds(
    span: SourceSpan,
    output_frame: u64,
    media_origin: Duration,
) -> Option<f64> {
    let (numerator, denominator) = span.source_ratio_at(output_frame)?;
    let denominator = denominator
        .get()
        .checked_mul(u128::from(span.sample_rate().get()))?;
    let numerator = numerator
        .checked_mul(1_000_000_000)?
        .checked_sub(media_origin.as_nanos().checked_mul(denominator)?)?;
    let denominator = denominator.checked_mul(1_000_000_000)?;
    let mut divisor = numerator;
    let mut remainder = denominator;
    while remainder != 0 {
        (divisor, remainder) = (remainder, divisor % remainder);
    }
    Some((numerator / divisor).to_f64()? / (denominator / divisor).to_f64()?)
}

/// Construct the independently supplied source grid without inventing a finite extent.
pub fn declared_source_grid(
    model: &BeatGridModel,
    source_rate: NonZeroU32,
) -> Result<BeatGridSnapshot, String> {
    BeatGridSnapshot::model(
        BeatGridId::allocate().map_err(|error| error.to_string())?,
        BeatGridRevision::first(),
        model,
        AssetAxis::new(source_rate, AssetExtent::Unknown),
    )
    .map_err(|error| error.to_string())
}

/// Project an actually consumed native slot onto independently supplied source and Host grids.
pub fn project(
    model: &BeatGridModel,
    source_rate: NonZeroU32,
    host_grid: &BeatGridSnapshot,
    consumed: SlotSnapshot,
    host_beats_per_bar: u16,
) -> Result<GridProjection, String> {
    if consumed.state != SlotState::Playing {
        return Err(format!(
            "binding has no consumed playing slot: {:?}",
            consumed.state
        ));
    }
    let mark = consumed
        .mark
        .ok_or_else(|| "binding has no consumed PCM mark".to_owned())?;
    let source = consumed
        .source
        .filter(|info| info.segment == mark.lane.segment)
        .ok_or_else(|| "binding has no current consumed source geometry".to_owned())?;
    let media_origin = source
        .media_origin
        .ok_or_else(|| "binding has no known media origin".to_owned())?;
    let span = source
        .source_span
        .ok_or_else(|| "binding has no exact consumed SourceSpan".to_owned())?;
    let offset = mark
        .lane
        .frame
        .checked_sub(source.lane_frame)
        .ok_or_else(|| "consumed mark precedes its source geometry".to_owned())?;
    if span.position_at(offset) != Some(mark.position) {
        return Err("consumed mark disagrees with its exact source geometry".to_owned());
    }
    let media = consumed_media_seconds(span, offset, media_origin)
        .ok_or_else(|| "consumed source coordinate cannot translate to media time".to_owned())?;
    let source_grid = declared_source_grid(model, source_rate)?;
    let source_frame =
        AssetFrame::new(media * f64::from(source_rate.get())).map_err(|error| error.to_string())?;
    let source_position = MapPoint::new(source_grid.stamp(), MapPosition::Asset(source_frame));
    let source_query = source_grid.beat_at(source_position);
    let BeatGridQuery::Resolved(source_beat) = source_query else {
        return Err(format!(
            "consumed source position has no resolved supplied-grid beat: {source_query:?}; \
             mark={mark:?}; source={source:?}; offset={offset}; \
             exact_source_ratio={:?}; media_seconds={media:.17}; \
             source_frame={source_frame:?}; source_rate={source_rate}; \
             grid_axis={:?}; grid_state={:?}; model_duration={:?}; \
             model_bpm={}; first_beat={:?}; last_beat={:?}",
            span.source_ratio_at(offset),
            source_grid.axis(),
            source_grid.state(),
            model.as_raw().duration,
            model.as_raw().bpm,
            model.as_raw().beats.first(),
            model.as_raw().beats.last(),
        ));
    };
    let source_beat = f64::from(*source_beat.value().value());
    let host_position = MapPoint::new(host_grid.stamp(), MapPosition::Session(mark.session));
    let BeatGridQuery::Resolved(observed_host_beat) = host_grid.beat_at(host_position) else {
        return Err("consumed session frame has no published Host beat".to_owned());
    };
    let observed_host_beat = f64::from(*observed_host_beat.value().value());
    let (origin, source_stride, host_stride) = phase_axes(model, host_beats_per_bar)?;
    let phase = (source_beat - origin).rem_euclid(source_stride);
    let host_beat = ((observed_host_beat - phase) / host_stride).round() * host_stride + phase;
    let host_target = MapPoint::new(
        host_grid.stamp(),
        Beat::new(host_beat).map_err(|error| error.to_string())?,
    );
    let BeatGridQuery::Resolved(expected_position) = host_grid.position_at(host_target) else {
        return Err("source-grid phase has no Host target frame".to_owned());
    };
    let MapPosition::Session(expected_frame) = *expected_position.value().value() else {
        return Err("published Host grid has a different coordinate axis".to_owned());
    };
    let BeatGridQuery::Resolved(source_tempo) = source_grid.tempo_at(source_position) else {
        return Err("consumed source grid has no local tempo".to_owned());
    };
    let BeatGridQuery::Resolved(host_tempo) = host_grid.tempo_at(host_position) else {
        return Err("consumed Host grid has no local tempo".to_owned());
    };
    let local_speed: f32 =
        (f64::from(*host_tempo.value()) / f64::from(*source_tempo.value())).as_();
    Ok(GridProjection {
        mark,
        media_origin,
        source_beat,
        host_beat,
        expected_frame,
        local_speed,
        source_grid,
    })
}

/// Musical phase origin and strides stated by the source and Host meters.
pub fn phase_axes(
    model: &BeatGridModel,
    host_beats_per_bar: u16,
) -> Result<(f64, f64, f64), String> {
    let host_stride = NonZeroU16::new(host_beats_per_bar)
        .ok_or_else(|| "Host meter must be non-zero".to_owned())?;
    Ok(model.as_raw().meter.map_or((0.0, 1.0, 1.0), |meter| {
        (
            meter.origin_beat_ordinal.as_(),
            f64::from(meter.beats_per_bar.get()),
            f64::from(host_stride.get()),
        )
    }))
}
