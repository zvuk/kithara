use kithara_bufpool::HasPool;
use kithara_drm::DecryptContext;
use kithara_platform::{sync::Arc, time::Duration};
use kithara_stream::needs_exact_byte_sizes;

use crate::{
    HlsError, HlsResult,
    playlist::{MediaPlaylist, SegmentState, VariantStream},
    segment::{Segment, SegmentContent},
    variant::{HlsVariant, PlanCtx},
};

impl<S> HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) fn fail_live(&self, ctx: &PlanCtx<S>) {
        self.layout.fail_live(|| self.init_route_size());
        ctx.signal.fire();
    }

    pub(crate) fn duration_if_complete(&self) -> Option<Duration> {
        if !self.layout.is_complete() {
            return None;
        }
        self.catalogue()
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
        reader: u32,
    ) -> HlsResult<()> {
        let catalogue = self.catalogue();
        let Some(previous) = catalogue.live_playlist() else {
            return Ok(());
        };
        let append_from = if let Some(last) = previous.segments.last() {
            if let Some(index) = playlist
                .segments
                .iter()
                .position(|segment| segment.uri == last.uri)
            {
                index + 1
            } else if playlist.segments.last().is_some_and(|last| {
                previous
                    .segments
                    .iter()
                    .any(|segment| segment.uri == last.uri)
            }) {
                return Ok(());
            } else {
                return Err(HlsError::SegmentNotFound(
                    "live playlist no longer overlaps the retained timeline".into(),
                ));
            }
        } else {
            0
        };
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
                byte_range_len: segment.byte_range_len,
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
        self.rebuild(ctx, reader.max(window.start));
        ctx.signal.fire();
        Ok(())
    }
}
