use std::{cmp::Ordering, ops::RangeInclusive};

use kithara_bufpool::HasPool;
use kithara_drm::DecryptContext;
use kithara_platform::{sync::Arc, time::Duration};
use kithara_stream::needs_exact_byte_sizes;
use time::OffsetDateTime;

use crate::{
    HlsError, HlsResult,
    playlist::{MediaPlaylist, SegmentState, VariantStream, parse::MediaSegment},
    segment::{Segment, SegmentContent},
    variant::{HlsVariant, PlanCtx},
};

fn same_resource(left: &MediaSegment, right: &MediaSegment) -> bool {
    left.uri == right.uri && left.byte_range == right.byte_range
}

fn program_starts(playlist: &MediaPlaylist) -> HlsResult<Option<RangeInclusive<OffsetDateTime>>> {
    let total = playlist
        .segments
        .iter()
        .take(playlist.segments.len().saturating_sub(1))
        .try_fold(Duration::ZERO, |total, segment| {
            total
                .checked_add(segment.duration)
                .ok_or_else(|| HlsError::PlaylistParse("live playlist duration overflow".into()))
        })?;
    let mut before = Duration::ZERO;
    for segment in &playlist.segments {
        if let Some(date) = segment.program_date_time {
            let start = time::Duration::try_from(before)
                .ok()
                .and_then(|offset| date.checked_sub(offset))
                .ok_or_else(|| HlsError::PlaylistParse("live program time underflow".into()))?;
            let end = time::Duration::try_from(total)
                .ok()
                .and_then(|span| start.checked_add(span))
                .ok_or_else(|| HlsError::PlaylistParse("live program time overflow".into()))?;
            return Ok(Some(start..=end));
        }
        before = before
            .checked_add(segment.duration)
            .ok_or_else(|| HlsError::PlaylistParse("live playlist duration overflow".into()))?;
    }
    Ok(None)
}

fn window_order(previous: &MediaPlaylist, playlist: &MediaPlaylist) -> HlsResult<Ordering> {
    if let (Some(previous), Some(current)) = (program_starts(previous)?, program_starts(playlist)?)
    {
        if current.start() > previous.end() {
            return Ok(Ordering::Greater);
        }
        if current.end() < previous.start() {
            return Ok(Ordering::Less);
        }
    } else if let (Some(old_first), Some(old_last), Some(first), Some(last)) = (
        previous.segments.first(),
        previous.segments.last(),
        playlist.segments.first(),
        playlist.segments.last(),
    ) {
        if first.sequence > old_last.sequence {
            return Ok(Ordering::Greater);
        }
        if last.sequence < old_first.sequence {
            return Ok(Ordering::Less);
        }
    }
    Ok(Ordering::Equal)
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
    match window_order(previous, playlist)? {
        Ordering::Greater => Ok(Some(0)),
        Ordering::Less => Ok(None),
        Ordering::Equal => Err(HlsError::SegmentNotFound(
            "live playlist has no chronological relationship to the retained timeline".into(),
        )),
    }
}

impl<S> HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) fn is_open_live(&self) -> bool {
        self.segments().live_playlist().is_some()
    }

    pub(crate) fn announces_live_media(&self, segment: u32) -> bool {
        let catalogue = self.segments();
        catalogue.live_playlist().is_some_and(|playlist| {
            let end = catalogue.segment_end() as usize;
            (end.saturating_sub(playlist.segments.len())..end).contains(&(segment as usize))
        })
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
        if let Some(window) =
            self.layout
                .append_live(entries, playlist, reader, limit, forward_alias, || {
                    self.init_route_size()
                })?
        {
            self.flow.queue.advance_window(window);
        }
        let advertised = advertised_first as usize..self.segments().segment_end() as usize;
        let mut rearmed = false;
        for (index, segment) in self.segments().entries() {
            rearmed |= segment
                .state()
                .apply_publication(!playlist.has_end_list && advertised.contains(&index));
        }
        if rearmed {
            self.rebuild(ctx, reader);
        }
        ctx.signal.fire();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{Duration, MediaPlaylist, append_start};
    use crate::{
        parse_media_playlist,
        variant::tests::{live_manifest, live_manifest_body},
    };

    fn windows(fixed_sequence: bool) -> (MediaPlaylist, MediaPlaylist) {
        if !fixed_sequence {
            return (live_manifest(0, 2, false), live_manifest(70, 2, false));
        }
        let parse = |first, date| {
            let text = live_manifest_body(first, 2, false).replacen(
                "#EXTINF:",
                &format!("#EXT-X-PROGRAM-DATE-TIME:{date}\n#EXTINF:"),
                1,
            );
            let mut playlist =
                parse_media_playlist(live_manifest(0, 2, false).url, text.as_bytes())
                    .expect("dated window");
            for (index, segment) in playlist.segments.iter_mut().enumerate() {
                segment.sequence = u64::try_from(index).expect("short window");
            }
            playlist
        };
        (
            parse(0, "2026-12-06T00:00:00Z"),
            parse(70, "2026-12-06T00:01:10Z"),
        )
    }

    #[kithara::test]
    #[case::sequence(false)]
    #[case::program_date_time(true)]
    fn a_new_window_can_advance_past_the_entire_previous_window(#[case] fixed_sequence: bool) {
        let (previous, next) = windows(fixed_sequence);
        assert_eq!(
            append_start(&previous, &next).expect("chronologically newer window"),
            Some(0)
        );
    }

    #[kithara::test]
    #[case::sequence(false)]
    #[case::program_date_time(true)]
    fn a_stale_disjoint_window_does_not_append_older_media(#[case] fixed_sequence: bool) {
        let (previous, next) = windows(fixed_sequence);
        assert_eq!(append_start(&next, &previous).expect("stale window"), None);
    }

    #[kithara::test]
    fn an_unordered_window_does_not_invent_a_timeline() {
        let previous = live_manifest(0, 2, false);
        let mut next = live_manifest(70, 2, false);
        for (index, segment) in next.segments.iter_mut().enumerate() {
            segment.sequence = u64::try_from(index).expect("short window");
        }
        assert!(append_start(&previous, &next).is_err());
    }

    #[kithara::test]
    fn adjacent_windows_with_rounded_program_dates_keep_their_order() {
        let (mut previous, mut next) = windows(true);
        for segment in &mut previous.segments {
            segment.duration += Duration::from_micros(100);
        }
        next.segments[0].program_date_time = previous.segments[0]
            .program_date_time
            .map(|date| date + Duration::from_secs(2));
        assert_eq!(
            append_start(&previous, &next).expect("newer segment starts"),
            Some(0)
        );
        assert_eq!(
            append_start(&next, &previous).expect("older segment starts"),
            None
        );
    }
}
