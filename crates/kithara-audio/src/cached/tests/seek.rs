use kithara_audio_cache::TrackScope;
use kithara_platform::{CancelScope, time::Duration};
use kithara_test_utils::kithara;

use super::fixtures::{Chunked, PAGE, cache, deferred, drain, setup, time};
use crate::{
    AudioCacheExt, AudioControl, AudioRead, ChunkOutcome, DecoderBackend, DecoderChangeCause,
    DecoderEvent, ReadOutcome, SeekOutcome,
};

#[kithara::test]
#[case::buffer(false)]
#[case::chunk(true)]
fn coarse_seek_trims_the_resident_predecessor(#[case] chunks: bool) {
    let scope = CancelScope::new(None);
    let (source, abr) = deferred(&scope, true, 1, 0);
    let mut reader = cache(&scope)
        .wrap_reader(source, TrackScope::new(1))
        .expect("reader");
    drain(&mut reader, 1);
    let target = time(reader.spec(), PAGE);
    let landed_at = time(reader.spec(), PAGE - 1);
    assert_eq!(
        reader.seek(target).expect("seek"),
        SeekOutcome::Landed { target, landed_at }
    );
    assert_eq!(reader.position(), landed_at);
    assert!(abr.is_locked());
    if chunks {
        let ChunkOutcome::Chunk(chunk) = reader.next_chunk().expect("chunk") else {
            panic!("missing post-seek chunk");
        };
        assert_eq!(chunk.meta.timestamp, target);
        assert_eq!(&chunk.samples[..2], &[64., -64.]);
    } else {
        let mut out = [0.; 6];
        let read = reader.read(&mut out).expect("trimmed read");
        assert!(
            matches!(read, ReadOutcome::Frames { source_span: Some(span), .. } if span.start() == 64)
        );
        assert_eq!(&out[..2], &[64., -64.]);
    }
    assert!(!abr.is_locked());
}

#[kithara::test]
fn cached_seek_supersedes_a_pending_resume_at_the_same_position() {
    let scope = CancelScope::new(None);
    let mut reader = cache(&scope)
        .wrap_reader(Chunked::default(), TrackScope::new(1))
        .expect("reader");
    drain(&mut reader, 1);
    let page_two = time(reader.spec(), 2 * PAGE);
    reader.seek(page_two).expect("uncached seek");
    drain(&mut reader, 1);
    reader.seek(Duration::ZERO).expect("first page");
    drain(&mut reader, 1);
    reader.inner.decoder.pending = true;
    let mut out = [0.; 2];
    assert!(matches!(
        reader.read(&mut out),
        Ok(ReadOutcome::Pending { .. })
    ));
    assert_eq!(reader.inner.decoder.landing, Some(PAGE));
    reader.seek(page_two).expect("second cached seek");
    drain(&mut reader, 1);
    assert_eq!(reader.position(), reader.inner.position());
    let read = reader.read(&mut out).expect("resume at frontier");
    assert!(
        matches!(read, ReadOutcome::Frames { source_span: Some(span), .. } if span.start() == 192)
    );
    assert_eq!(out, [192., -192.]);
    assert_eq!(reader.inner.decoder.seeks, 3);
}

#[kithara::test]
fn decoder_variant_switch_invalidates_a_resident_page_before_seek() {
    let (_scope, mut reader) = setup();
    drain(&mut reader, 1);
    let key = reader.key().clone();
    reader.inner.bus.publish(DecoderEvent::DecoderChanged {
        backend: DecoderBackend::Symphonia,
        codec: None,
        container: None,
        sample_rate: reader.spec().sample_rate.get(),
        channels: reader.spec().channels(),
        bit_depth: None,
        bitrate: None,
        cause: DecoderChangeCause::VariantSwitch,
        variant: Some(7),
        base_offset: 0,
        duration: None,
        gapless: None,
    });
    reader.inner.offset = 1_000.;
    reader.seek(Duration::ZERO).expect("new variant");
    assert_ne!(reader.key().params_hash(), key.params_hash());
    assert!(reader.open_rt_reader().page(0).is_err());
    let mut out = [0.; 2];
    reader.read(&mut out).expect("new samples");
    assert_eq!(out, [1_000., -1_000.]);
    assert_eq!((reader.inner.calls, reader.inner.seeks), (2, 1));
}
