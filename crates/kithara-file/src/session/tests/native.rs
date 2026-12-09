use std::{sync::Barrier, thread};

use kithara_assets::{ReadSide, WriteSide};
use kithara_events::EventBus;
use kithara_platform::{CancelScope, sync::Arc, time::Duration};
use kithara_storage::{StorageError, WaitOutcome};
use kithara_stream::{
    AudioCodec, MediaInfo, Source, SourceError as StreamSourceError, SourcePhase, StreamError,
};
use kithara_test_utils::kithara;

use super::portable::{create_active_resource, local_config, make_coord, make_source, nz_bytes};
use crate::session::source::{FileLocalConfig, FileSource};

#[kithara::test(native, timeout(Duration::from_secs(2)))]
fn file_source_blocking_wait_clamps_a_late_tail_at_known_eof() {
    let (reader, writer) = create_active_resource(b"head");
    let coord = make_coord();
    coord.set_total_bytes(Some(1024));
    let mut source = make_source(reader, coord, EventBus::new(16));
    let control = kithara_stream::ReaderControl::new(None);
    let waiting = control.clone();
    let landing = kithara_platform::thread::spawn(move || {
        kithara_test_utils::wait_until_blocking(Duration::from_secs(1), "tail wait", || {
            waiting.pending_reason().is_some()
        })
        .expect("reader enters the blocking wait");
        writer.write_at(1000, &[1; 24]).expect("tail bytes land");
        writer
    });
    assert_eq!(
        source
            .wait_range(1000..66536, None, Some(&control))
            .expect("tail ready without prefix commit"),
        WaitOutcome::Ready
    );
    let _writer = landing.join().expect("landing thread");
}

#[kithara::test(native, timeout(Duration::from_secs(2)))]
fn file_source_blocking_wait_releases_when_only_the_cursor_byte_arrives() {
    let (reader, writer) = create_active_resource(b"head");
    let coord = make_coord();
    coord.set_total_bytes(Some(4096));
    let mut source = make_source(reader, coord, EventBus::new(16));
    let control = kithara_stream::ReaderControl::new(None);
    let waiting = control.clone();
    let landing = kithara_platform::thread::spawn(move || {
        kithara_test_utils::wait_until_blocking(Duration::from_secs(1), "cursor wait", || {
            waiting.pending_reason().is_some()
        })
        .expect("reader enters the blocking wait");
        writer.write_at(1000, b"x").expect("cursor byte lands");
        writer
    });

    assert_eq!(
        source
            .wait_range(1000..4096, None, Some(&control))
            .expect("cursor ready"),
        WaitOutcome::Ready
    );
    let _writer = landing.join().expect("landing thread");
    assert_eq!(source.phase_at(1000..4096), SourcePhase::Waiting);
    assert_eq!(
        Source::read_at(&mut source, 1000, &mut [0; 3096]).expect("cursor read"),
        nz_bytes(1)
    );
}

#[kithara::test(native, timeout(Duration::from_secs(2)))]
fn source_cancel_interrupts_blocked_wait_without_poisoning_asset() {
    let (reader, writer) = create_active_resource(b"");
    let coord = make_coord();
    coord.set_total_bytes(Some(4));
    let scope = CancelScope::new(None);
    let mut source = FileSource::local(
        FileLocalConfig::builder()
            .reader(reader)
            .coord(coord)
            .bus(EventBus::new(16))
            .cancel(scope.token())
            .cached_media_info(MediaInfo::from(AudioCodec::Mp3))
            .build(),
        local_config(),
    );
    let entering_wait = Arc::new(Barrier::new(2));

    let handle = thread::spawn({
        let entering_wait = Arc::clone(&entering_wait);
        move || {
            entering_wait.wait();
            Source::wait_range(&mut source, 0..4, None, None)
        }
    });

    entering_wait.wait();
    scope.cancel();

    assert!(matches!(
        handle.join().expect("source waiter must not panic"),
        Err(StreamError::Source(StreamSourceError::Storage(
            StorageError::Cancelled
        )))
    ));

    writer.write_at(0, b"done").unwrap();
    let committed = writer.commit(Some(4)).unwrap();
    let mut bytes = [0; 4];
    assert_eq!(committed.read_at(0, &mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"done");
}
