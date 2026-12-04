use kithara_bufpool::HasPool;
use kithara_drm::DecryptContext;
use kithara_platform::{sync::Arc, time::Duration};
use kithara_stream::needs_exact_byte_sizes;

use crate::{
    HlsError, HlsResult,
    playlist::{MediaPlaylist, SegmentState, VariantStream, parse::MediaSegment},
    segment::{PlannedFetch, Segment, SegmentContent},
    variant::{HlsVariant, PlanCtx},
};

fn same_resource(left: &MediaSegment, right: &MediaSegment) -> bool {
    left.uri == right.uri && left.byte_range == right.byte_range
}

fn append_start(previous: &MediaPlaylist, playlist: &MediaPlaylist) -> HlsResult<Option<usize>> {
    let Some(last) = previous.segments.last() else {
        return Ok(Some(0));
    };
    let sequence = previous.segments.first().map(|segment| segment.sequence)
        != playlist.segments.first().map(|segment| segment.sequence)
        || playlist
            .segments
            .iter()
            .filter(|segment| same_resource(segment, last))
            .nth(1)
            .is_some();
    let matches = |segment: &MediaSegment, old: &MediaSegment| {
        same_resource(segment, old) && (!sequence || segment.sequence == old.sequence)
    };
    if let Some(index) = playlist
        .segments
        .iter()
        .rposition(|segment| matches(segment, last))
    {
        return Ok(Some(index + 1));
    }
    if playlist.segments.last().is_some_and(|last| {
        previous
            .segments
            .iter()
            .any(|segment| matches(last, segment))
    }) {
        return Ok(None);
    }
    Err(HlsError::SegmentNotFound(
        "live playlist no longer overlaps the retained timeline".into(),
    ))
}

impl<S> HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) fn is_open_live(&self) -> bool {
        self.segments().live_playlist().is_some()
    }

    pub(crate) fn fail_live(&self, ctx: &PlanCtx<S>) {
        self.layout.fail_live(|| self.init_route_size());
        ctx.signal.fire();
    }

    pub(crate) fn duration_if_complete(&self) -> Option<Duration> {
        if !self.layout.is_complete() {
            return None;
        }
        self.segments()
            .last()
            .and_then(|segment| segment.as_media())
            .map(|segment| segment.decode_time().saturating_add(segment.duration()))
    }

    pub(crate) fn refresh_playlist(
        &self,
        playlist: &MediaPlaylist,
        variant: &VariantStream,
        decrypt: &[Option<DecryptContext>],
        ctx: &PlanCtx<S>,
        reader: Option<u32>,
    ) -> HlsResult<()> {
        let catalogue = self.segments();
        let Some(previous) = catalogue.live_playlist() else {
            return Ok(());
        };
        let Some(append_from) = append_start(previous, playlist)? else {
            return Ok(());
        };
        if append_from == playlist.segments.len() && !playlist.has_end_list {
            return Ok(());
        }
        let advertised_first =
            catalogue
                .segment_end()
                .saturating_sub(u32::try_from(append_from).map_err(|_| {
                    HlsError::PlaylistParse("live window exceeds segment indices".into())
                })?);
        let reader = reader.unwrap_or(advertised_first);
        let mut decode_time = catalogue
            .last()
            .and_then(|segment| segment.as_media())
            .map_or(Duration::ZERO, |segment| {
                segment.decode_time().saturating_add(segment.duration())
            });
        let mut entries: Vec<Arc<Segment>> =
            Vec::with_capacity(playlist.segments.len() - append_from);
        for (index, segment) in playlist.segments.iter().enumerate().skip(append_from) {
            let url = playlist
                .url
                .join(&segment.uri)
                .map_err(|error| HlsError::InvalidUrl(error.to_string()))?;
            let state = SegmentState {
                url,
                duration: segment.duration,
                byte_range_len: segment
                    .byte_range
                    .as_ref()
                    .map(|range| range.end - range.start),
            };
            entries.push(Arc::new(Self::build_media_entry(
                state,
                SegmentContent::from(decrypt.get(index).cloned().flatten()),
                decode_time,
                variant.bandwidth,
                ctx,
            )?));
            decode_time = decode_time.saturating_add(segment.duration);
        }
        drop(catalogue);
        let limit = ctx
            .config
            .ephemeral_cache_max_media_window
            .max(playlist.segments.len())
            .max(2);
        let forward_alias = (!needs_exact_byte_sizes(self.profile.codec, self.profile.container))
            .then_some(&self.seek.alias);
        let window =
            self.layout
                .append_live(entries, playlist, reader, limit, forward_alias, || {
                    self.init_route_size()
                })?;
        self.flow.queue.set_window(window.clone());
        let mut from = reader.saturating_sub(1);
        for fetch in self.flow.queue.lock().iter() {
            if let PlannedFetch::Segment(index) = fetch {
                from = from.min(*index);
            }
        }
        self.rebuild(ctx, from.max(window.start));
        ctx.signal.fire();
        Ok(())
    }
}
