use std::num::NonZeroU32;

#[cfg(feature = "backend-cpal")]
use super::cpal::CpalStream;
use super::paced::PacedStream;
use crate::session::{activity::StreamControl, context::SessionGraph};

/// Owns the active realtime output stream, whose processor settles before returning to its context.
pub(crate) struct NativeStream {
    kind: StreamKind,
}

enum StreamKind {
    #[cfg(feature = "backend-cpal")]
    Cpal(CpalStream),
    Paced {
        _stream: PacedStream,
    },
}

impl NativeStream {
    pub(in crate::session::native_engine) fn start_paced(
        ctx: &mut SessionGraph,
        sample_rate: u32,
        output_block_frames: Option<NonZeroU32>,
    ) -> Result<Self, String> {
        let stream = PacedStream::start(ctx, sample_rate, output_block_frames)?;
        Ok(Self {
            kind: StreamKind::Paced { _stream: stream },
        })
    }
}

#[cfg(feature = "backend-cpal")]
impl From<CpalStream> for NativeStream {
    fn from(stream: CpalStream) -> Self {
        Self {
            kind: StreamKind::Cpal(stream),
        }
    }
}

impl StreamControl for NativeStream {
    fn take_route_change(&mut self) -> Option<kithara_play::RouteChangeReason> {
        match &mut self.kind {
            #[cfg(feature = "backend-cpal")]
            StreamKind::Cpal(stream) => stream.take_route_change(),
            StreamKind::Paced { .. } => None,
        }
    }

    fn suspend(&mut self) -> Result<bool, String> {
        match &mut self.kind {
            #[cfg(feature = "backend-cpal")]
            StreamKind::Cpal(stream) => stream.suspend(),
            StreamKind::Paced { .. } => Ok(false),
        }
    }
}
