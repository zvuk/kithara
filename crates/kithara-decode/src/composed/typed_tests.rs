use std::io::Cursor;

use kithara_stream::ReaderControl;
use kithara_test_utils::kithara;

use super::{Prefill, TypedStream};
use crate::{
    Admission, DecodeError, DecoderChunkOutcome as Output, PrepareWait, mock::typed_pools,
};

#[kithara::test(native)]
#[kithara::hang_watchdog]
fn cancellation_retires_prepared_and_retained_pcm() {
    let bytes = kithara_test_fixtures::assets::fixed_constant_wav_cd_half_1024().bytes();
    for mode in 0..3 {
        let control = ReaderControl::new(None);
        let mut stream = TypedStream::<f32, _>::open(
            Cursor::new(bytes),
            typed_pools(),
            Admission::Exact,
            None,
            0,
            control.clone(),
        )
        .unwrap();
        for _ in 0..16 {
            hang_tick!();
            stream.inner.prepare_next_chunk_with_wait(PrepareWait::Wait);
            if matches!(
                stream.inner.prefill,
                Prefill::Buffered(Ok(Output::Chunk(_)))
            ) {
                break;
            }
            let _ = stream.inner.next_chunk_prepared().unwrap();
        }
        assert!(matches!(
            stream.inner.prefill,
            Prefill::Buffered(Ok(Output::Chunk(_)))
        ));
        if mode > 0 {
            let Output::Chunk(packet) = stream.inner.next_chunk_prepared().unwrap() else {
                panic!("prepared PCM");
            };
            stream.tail.push(*packet);
            if mode == 1 {
                stream.ready = stream.tail.release(0);
                assert!(!stream.ready.is_empty());
            }
        }
        control.cancel();
        for _ in 0..2 {
            assert!(matches!(
                stream.next_chunk(None, None),
                Err(DecodeError::Interrupted)
            ));
        }
        assert!(stream.ready.is_empty());
        assert!(stream.tail.release(0).is_empty());
        assert!(matches!(stream.inner.prefill, Prefill::Complete));
        assert!(stream.inner.output.is_none());
    }
}
