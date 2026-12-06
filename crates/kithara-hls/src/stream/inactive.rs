use std::io;

use arc_swap::ArcSwapOption;
use kithara_bufpool::HasPool;
use kithara_download::FetchCmd;
use kithara_platform::{
    CancelToken,
    sync::{Arc, Mutex, Retired},
};
use kithara_stream::{OpenedReader, ReaderControl, SourceError, StreamError, StreamResult};

use super::{
    coord::HlsCoord,
    session::{HlsSession, HlsSessionReader},
};
use crate::variant::PlanCtx;

pub(super) struct InactiveSlot<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    published: ArcSwapOption<HlsSession<S>>,
    retired: Mutex<Retired<HlsSession<S>>>,
}

impl<S> Default for InactiveSlot<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn default() -> Self {
        Self {
            published: ArcSwapOption::empty(),
            retired: Mutex::default(),
        }
    }
}

impl<S> InactiveSlot<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) fn current(&self) -> Option<Arc<HlsSession<S>>> {
        self.published
            .load_full()
            .filter(|session| !session.is_retired())
    }

    fn install(&self, session: Arc<HlsSession<S>>) -> StreamResult<()> {
        let mut retired = self.retired.lock();
        if self.current().is_some() {
            return Err(StreamError::Source(SourceError::Io(io::Error::other(
                "inactive reader still owned by another decoder",
            ))));
        }
        if let Some(displaced) = self.published.swap(Some(session)) {
            retired.retire(displaced);
        }
        drop(retired);
        Ok(())
    }
}

impl<S> HlsCoord<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) fn open_delay_reader(
        &self,
        index: usize,
        cancel: CancelToken,
        head_end: Option<kithara_platform::time::Duration>,
    ) -> StreamResult<Option<OpenedReader>> {
        if self.cancel.is_cancelled() || cancel.is_cancelled() {
            return Err(StreamError::Source(SourceError::Cancelled));
        }
        let Some(variant) = self.variants.get(index) else {
            return Ok(None);
        };
        let ctx = PlanCtx {
            scope: self.scope.clone(),
            bus: variant.event_bus(),
            config: Arc::clone(&self.config),
            look_ahead_segments: self.look_ahead_segments,
            signal: self.signal(),
            lane: self.lane.clone(),
        };
        let Some(projection) = variant.inactive_projection(&ctx) else {
            return Ok(None);
        };
        let control = ReaderControl::new(Some(cancel));
        let session = Arc::new(HlsSession::inactive(
            control.cancel_token(),
            self.signal(),
            index,
            projection,
            head_end,
        ));
        self.inactive.install(Arc::clone(&session))?;
        let reader = HlsSessionReader::open_inactive(session, control);
        self.dispatch_inputs_changed();
        self.signal().wake_peer();
        Ok(Some(reader))
    }

    pub(crate) fn dispatch_inactive(
        &self,
        ctx: &PlanCtx<S>,
        budget: usize,
    ) -> Option<Vec<FetchCmd>> {
        let session = self.inactive.current()?;
        Some(session.dispatch_head(ctx, budget))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Seek, SeekFrom};

    use kithara_stream::VariantControl;
    use kithara_test_utils::kithara;

    #[kithara::test(tokio)]
    async fn encoder_delay_reader_is_retired_with_its_caller_only() {
        let (coord, _, ctx, _) = crate::stream::coord::tests::switch_coord();
        let caller = kithara_stream::ReaderControl::new(None);
        let first = coord
            .open_inactive_reader(1, caller.cancel_token(), None)
            .expect("open")
            .expect("reader");
        let first_control = first.control();
        assert!(!first_control.is_cancelled());
        caller.cancel();
        assert!(first_control.is_cancelled());
        assert!(coord.dispatch_inactive(&ctx, 1).is_none());
        assert!(!coord.active_session().is_retired());
        let next_caller = kithara_stream::ReaderControl::new(None);
        let next = coord
            .open_inactive_reader(1, next_caller.cancel_token(), None)
            .expect("replacement")
            .expect("reader");
        drop(first);
        assert!(!next.control().is_cancelled());
        assert!(!coord.active_session().is_retired());
    }

    #[kithara::test(tokio)]
    async fn encoder_delay_reader_keeps_active_cursor_and_abr_intent() {
        let (coord, _, ctx, _) = crate::stream::coord::tests::switch_coord();
        let active = coord.active_session();
        active.set_position(123);
        let variant = coord.variant_index();
        let mut reader = coord
            .open_inactive_reader(
                1,
                kithara_stream::ReaderControl::new(None).cancel_token(),
                None,
            )
            .expect("inactive open")
            .expect("complete metadata")
            .into_inner();
        assert!(
            !coord
                .dispatch_inactive(&ctx, 1)
                .expect("inactive dispatch")
                .is_empty(),
            "the inactive reader owns a fetch plan"
        );
        reader.seek(SeekFrom::Start(17)).expect("inactive seek");
        assert_eq!(active.position(), 123);
        assert_eq!(coord.variant_index(), variant);
        drop(reader);
        assert!(coord.dispatch_inactive(&ctx, 1).is_none());
        assert_eq!(active.position(), 123);
    }
}
