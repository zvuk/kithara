use super::*;

fn distinct_failure() -> FfiSourceFailure {
    source_failure(FfiSourceFailureKind::Forbidden, "blocked")
}

fn distinct_track_metadata() -> FfiTrackMetadata {
    FfiTrackMetadata::from(&kithara::decode::TrackMetadata {
        album: Some("Album".into()),
        album_artist: Some("Album artist".into()),
        artist: Some("Artist".into()),
        artwork: Some(Arc::new(vec![0x89, b'P', b'N', b'G'])),
        artwork_mime: Some("image/png".into()),
        bpm: Some(127.5),
        initial_key: Some("Am".into()),
        replaygain_album_gain_db: Some(-3.5),
        replaygain_track_gain_db: Some(1.25),
        title: Some("Title".into()),
        track_number: Some(7),
    })
}

pub(super) fn item_timeline_event_cases() -> Vec<(FfiItemEvent, &'static [&'static str])> {
    vec![
        (
            FfiItemEvent::TrackMetadataChanged {
                metadata: distinct_track_metadata(),
            },
            &["kind", "metadata"],
        ),
        (
            FfiItemEvent::DurationChanged { seconds: 321.5 },
            &["kind", "seconds"],
        ),
        (
            FfiItemEvent::LoadedRangesChanged {
                ranges: vec![FfiTimeRange {
                    start_seconds: 1.5,
                    duration_seconds: 8.25,
                }],
            },
            &[
                "kind",
                "ranges",
                "ranges.0.start_seconds",
                "ranges.0.duration_seconds",
            ],
        ),
        (
            FfiItemEvent::StatusChanged {
                status: FfiItemStatus::ReadyToPlay,
            },
            &["kind", "status"],
        ),
        (
            FfiItemEvent::VariantsDiscovered {
                variants: vec![FfiVariant {
                    name: Some("high".to_owned()),
                    index: 2,
                    bandwidth_bps: MAX_SAFE_INTEGER,
                }],
            },
            &[
                "kind",
                "variants",
                "variants.0.index",
                "variants.0.bandwidth_bps",
            ],
        ),
        (
            FfiItemEvent::VariantSelected {
                variant: FfiVariant {
                    name: Some("mid".to_owned()),
                    index: 1,
                    bandwidth_bps: MAX_SAFE_INTEGER - 1,
                },
            },
            &["kind", "variant", "variant.index", "variant.bandwidth_bps"],
        ),
        (
            FfiItemEvent::VariantApplied {
                variant: FfiVariant {
                    name: Some("low".to_owned()),
                    index: 3,
                    bandwidth_bps: MAX_SAFE_INTEGER - 2,
                },
            },
            &["kind", "variant", "variant.index", "variant.bandwidth_bps"],
        ),
        (FfiItemEvent::DidReachEnd, &["kind"]),
        (FfiItemEvent::DidFail, &["kind"]),
        (FfiItemEvent::DidStall, &["kind"]),
        (
            FfiItemEvent::Error {
                failure: distinct_failure(),
            },
            &["kind", "failure", "failure.kind"],
        ),
        (
            FfiItemEvent::SeekComplete {
                position_seconds: 42.5,
            },
            &["kind", "position_seconds"],
        ),
        (
            FfiItemEvent::SeekRejected {
                target_seconds: 99.25,
            },
            &["kind", "target_seconds"],
        ),
        (
            FfiItemEvent::HlsCacheComplete {
                total_bytes: Some(MAX_SAFE_INTEGER),
            },
            &["kind"],
        ),
    ]
}

pub(super) fn item_decoder_event_cases() -> Vec<(FfiItemEvent, &'static [&'static str])> {
    vec![
        (
            FfiItemEvent::DecoderChanged {
                backend: FfiDecoderBackend::Apple,
                codec: Some(FfiAudioCodecKind::Flac),
                container: Some(FfiContainerKind::Wav),
                sample_rate: 48_000,
                channels: 2,
                bit_depth: Some(24),
                bitrate: Some(1_411_200),
                cause: FfiDecoderChangeCause::VariantSwitch,
                variant: Some(3),
                base_offset: MAX_SAFE_INTEGER,
                duration_seconds: Some(183.5),
                gapless_leading: MAX_SAFE_INTEGER - 1,
                gapless_trailing: MAX_SAFE_INTEGER - 2,
                has_gapless: true,
            },
            &[
                "kind",
                "sample_rate",
                "channels",
                "base_offset",
                "gapless_leading",
                "gapless_trailing",
                "has_gapless",
            ],
        ),
        (
            FfiItemEvent::DecoderChanged {
                backend: FfiDecoderBackend::Symphonia,
                codec: None,
                container: None,
                sample_rate: 44_100,
                channels: 1,
                bit_depth: None,
                bitrate: None,
                cause: FfiDecoderChangeCause::Initial,
                variant: None,
                base_offset: MAX_SAFE_INTEGER,
                duration_seconds: None,
                gapless_leading: MAX_SAFE_INTEGER - 3,
                gapless_trailing: MAX_SAFE_INTEGER - 4,
                has_gapless: true,
            },
            &[
                "kind",
                "sample_rate",
                "channels",
                "base_offset",
                "gapless_leading",
                "gapless_trailing",
                "has_gapless",
            ],
        ),
        (
            FfiItemEvent::DecodeError {
                class: FfiDecodeErrorClass::VariantChange,
                kind: FfiDecodeErrorKind::Refused {
                    status: 429,
                    retry_after_secs: Some(12),
                },
                codec: Some(FfiAudioCodecKind::Opus),
                detail: "packet truncated".to_owned(),
            },
            &["kind", "decode_status"],
        ),
        (
            FfiItemEvent::GaplessResolved {
                leading_frames: MAX_SAFE_INTEGER,
                trailing_frames: MAX_SAFE_INTEGER - 1,
                domain: FfiFrameDomain::Output,
                codec: Some(FfiAudioCodecKind::AacLc),
                sample_rate: 44_100,
            },
            &["kind", "leading_frames", "trailing_frames", "sample_rate"],
        ),
        (
            FfiItemEvent::DecoderReady {
                base_offset: MAX_SAFE_INTEGER,
                variant: Some(2),
            },
            &["kind", "base_offset"],
        ),
        (
            FfiItemEvent::AudioFormatDetected {
                channels: 6,
                sample_rate: 96_000,
            },
            &["kind", "channels", "sample_rate"],
        ),
        (
            FfiItemEvent::AudioFormatChanged {
                old_channels: 2,
                old_sample_rate: 44_100,
                new_channels: 6,
                new_sample_rate: 48_000,
            },
            &[
                "kind",
                "old_channels",
                "old_sample_rate",
                "new_channels",
                "new_sample_rate",
            ],
        ),
        (
            FfiItemEvent::ResamplerConfigured {
                backend: FfiResamplerKind::Glide,
                input_rate: 44_100,
                output_rate: 48_000,
                channels: 2,
                bypassed: true,
            },
            &["kind", "input_rate", "output_rate", "channels", "bypassed"],
        ),
        (
            FfiItemEvent::PlaybackResamplerConfigured {
                backend: FfiPlaybackResamplerKind::Rubato,
                host_sample_rate: 48_000,
                source_sample_rate: 44_100,
                active: true,
            },
            &["kind", "host_sample_rate", "source_sample_rate", "active"],
        ),
    ]
}

pub(super) fn item_health_download_event_cases() -> Vec<(FfiItemEvent, &'static [&'static str])> {
    vec![
        (
            FfiItemEvent::UnderrunStarted {
                position_ms: MAX_SAFE_INTEGER,
            },
            &["kind", "position_ms"],
        ),
        (
            FfiItemEvent::UnderrunEnded {
                position_ms: MAX_SAFE_INTEGER,
            },
            &["kind", "position_ms"],
        ),
        (
            FfiItemEvent::BufferHealth {
                buffered_ms: MAX_SAFE_INTEGER,
                decoded_frontier_ms: MAX_SAFE_INTEGER - 1,
            },
            &["kind", "buffered_ms", "decoded_frontier_ms"],
        ),
        (
            FfiItemEvent::EngineLoad {
                load: 0.25,
                ms_per_chunk: 1.5,
                realtime_factor: 0.75,
            },
            &["kind", "load", "ms_per_chunk", "realtime_factor"],
        ),
        (
            FfiItemEvent::DownloadStarted {
                request_id: MAX_SAFE_INTEGER,
                wait_in_queue_seconds: 0.125,
            },
            &["kind", "request_id", "wait_in_queue_seconds"],
        ),
        (
            FfiItemEvent::DownloadSlow {
                request_id: MAX_SAFE_INTEGER,
                elapsed_seconds: 2.5,
            },
            &["kind", "request_id", "elapsed_seconds"],
        ),
        (
            FfiItemEvent::DownloadFirstByte {
                request_id: MAX_SAFE_INTEGER,
                ttfb_seconds: 0.05,
                status: 206,
                partial: true,
            },
            &["kind", "request_id", "ttfb_seconds", "status", "partial"],
        ),
        (
            FfiItemEvent::DownloadCompleted {
                request_id: MAX_SAFE_INTEGER,
                bytes_transferred: MAX_SAFE_INTEGER - 1,
                duration_seconds: 3.25,
                bandwidth_bps: MAX_SAFE_INTEGER - 2,
            },
            &[
                "kind",
                "request_id",
                "bytes_transferred",
                "duration_seconds",
                "bandwidth_bps",
            ],
        ),
        (
            FfiItemEvent::DownloadBodyStalled {
                request_id: MAX_SAFE_INTEGER,
                consumed: MAX_SAFE_INTEGER - 1,
                expected: Some(MAX_SAFE_INTEGER - 2),
                stall_seconds: 4.5,
            },
            &["kind", "request_id", "consumed", "stall_seconds"],
        ),
        (
            FfiItemEvent::DownloadBodyResumed {
                request_id: MAX_SAFE_INTEGER,
                resume_number: 3,
                from_offset: MAX_SAFE_INTEGER - 1,
                honoured_range: true,
            },
            &[
                "kind",
                "request_id",
                "resume_number",
                "from_offset",
                "honoured_range",
            ],
        ),
        (
            FfiItemEvent::DownloadRetrying {
                request_id: MAX_SAFE_INTEGER,
                attempt: 2,
                max_retries: 5,
                error: "timeout".to_owned(),
                backoff_seconds: 1.5,
            },
            &[
                "kind",
                "request_id",
                "attempt",
                "max_retries",
                "backoff_seconds",
            ],
        ),
        (
            FfiItemEvent::DownloadRetryExhausted {
                request_id: MAX_SAFE_INTEGER,
                max_retries: 4,
                consumed: MAX_SAFE_INTEGER - 1,
                error: "gone".to_owned(),
            },
            &["kind", "request_id", "max_retries", "consumed"],
        ),
        (
            FfiItemEvent::DownloadCancelled {
                request_id: MAX_SAFE_INTEGER,
                reason: FfiCancelReason::PeerCancel,
                bytes_transferred: MAX_SAFE_INTEGER - 1,
            },
            &["kind", "request_id", "reason", "bytes_transferred"],
        ),
    ]
}

pub(super) fn item_file_drm_event_cases() -> Vec<(FfiItemEvent, &'static [&'static str])> {
    vec![
        (
            FfiItemEvent::FileOpened {
                codec: Some(FfiAudioCodecKind::Mp3),
                container: Some(FfiContainerKind::MpegAudio),
                total_bytes: Some(MAX_SAFE_INTEGER),
                cached: true,
            },
            &["kind", "cached"],
        ),
        (
            FfiItemEvent::FileTotalBytesResolved {
                total_bytes: MAX_SAFE_INTEGER,
                source: FfiTotalBytesSource::ContentLength,
            },
            &["kind", "total_bytes"],
        ),
        (
            FfiItemEvent::FileCacheComplete {
                total_bytes: MAX_SAFE_INTEGER,
            },
            &["kind", "total_bytes"],
        ),
        (
            FfiItemEvent::DrmKeyFetchFailed {
                key_host: Some("keys.example".to_owned()),
                stage: FfiKeyFailureStage::Processor,
                detail: "denied".to_owned(),
            },
            &["kind"],
        ),
        (
            FfiItemEvent::DrmKeyAcquired {
                key_host: Some("keys.example".to_owned()),
                source: FfiKeySource::Network,
                bytes: MAX_SAFE_INTEGER,
                latency_ms: Some(MAX_SAFE_INTEGER - 1),
            },
            &["kind", "bytes"],
        ),
        (
            FfiItemEvent::DrmKeyAcquired {
                key_host: None,
                source: FfiKeySource::DiskCache,
                bytes: MAX_SAFE_INTEGER,
                latency_ms: None,
            },
            &["kind", "bytes"],
        ),
        (
            FfiItemEvent::DrmSegmentDecryptFailed {
                variant: 2,
                segment_index: 17,
                detail: "bad mac".to_owned(),
            },
            &["kind", "variant", "segment_index"],
        ),
        (
            FfiItemEvent::TrackFailed {
                reason: FfiTrackFailureKind::Decode {
                    kind: FfiDecodeErrorKind::Io,
                },
            },
            &["kind"],
        ),
        (
            FfiItemEvent::TrackFailed {
                reason: FfiTrackFailureKind::Decode {
                    kind: FfiDecodeErrorKind::InvalidData,
                },
            },
            &["kind"],
        ),
        (
            FfiItemEvent::TrackFailed {
                reason: FfiTrackFailureKind::RecreateFailed {
                    offset: MAX_SAFE_INTEGER,
                },
            },
            &["kind", "offset"],
        ),
        (
            FfiItemEvent::TrackFailed {
                reason: FfiTrackFailureKind::Decode {
                    kind: FfiDecodeErrorKind::Refused {
                        status: 401,
                        retry_after_secs: None,
                    },
                },
            },
            &["kind", "decode_status"],
        ),
        (
            FfiItemEvent::TrackFailed {
                reason: FfiTrackFailureKind::Decode {
                    kind: FfiDecodeErrorKind::Refused {
                        status: 429,
                        retry_after_secs: Some(u64::MAX),
                    },
                },
            },
            &["kind", "decode_status"],
        ),
        (
            FfiItemEvent::TrackFailed {
                reason: FfiTrackFailureKind::SourceCancelled,
            },
            &["kind"],
        ),
        (
            FfiItemEvent::TrackFailed {
                reason: FfiTrackFailureKind::ChannelClosed,
            },
            &["kind"],
        ),
        (
            FfiItemEvent::TrackFailed {
                reason: FfiTrackFailureKind::Render,
            },
            &["kind"],
        ),
    ]
}
