use super::types::{FfiItemEvent, FfiVariant};

pub(super) fn item_equal(actual: &FfiItemEvent, expected: &FfiItemEvent) {
    match expected {
        FfiItemEvent::TrackMetadataChanged { .. }
        | FfiItemEvent::DurationChanged { .. }
        | FfiItemEvent::LoadedRangesChanged { .. }
        | FfiItemEvent::StatusChanged { .. }
        | FfiItemEvent::VariantsDiscovered { .. }
        | FfiItemEvent::VariantSelected { .. }
        | FfiItemEvent::VariantApplied { .. }
        | FfiItemEvent::DidReachEnd
        | FfiItemEvent::DidFail
        | FfiItemEvent::DidStall
        | FfiItemEvent::Error { .. }
        | FfiItemEvent::SeekComplete { .. }
        | FfiItemEvent::SeekRejected { .. }
        | FfiItemEvent::HlsCacheComplete { .. } => {
            timeline_equal(actual, expected);
        }
        FfiItemEvent::DecoderChanged { .. }
        | FfiItemEvent::DecodeError { .. }
        | FfiItemEvent::GaplessResolved { .. }
        | FfiItemEvent::DecoderReady { .. } => {
            decoder_equal(actual, expected);
        }
        FfiItemEvent::AudioFormatDetected { .. }
        | FfiItemEvent::AudioFormatChanged { .. }
        | FfiItemEvent::ResamplerConfigured { .. }
        | FfiItemEvent::PlaybackResamplerConfigured { .. } => {
            audio_format_equal(actual, expected);
        }
        FfiItemEvent::UnderrunStarted { .. }
        | FfiItemEvent::UnderrunEnded { .. }
        | FfiItemEvent::BufferHealth { .. }
        | FfiItemEvent::EngineLoad { .. } => {
            health_equal(actual, expected);
        }
        FfiItemEvent::DownloadStarted { .. }
        | FfiItemEvent::DownloadSlow { .. }
        | FfiItemEvent::DownloadFirstByte { .. }
        | FfiItemEvent::DownloadCompleted { .. }
        | FfiItemEvent::DownloadBodyStalled { .. }
        | FfiItemEvent::DownloadBodyResumed { .. } => {
            download_equal(actual, expected);
        }
        FfiItemEvent::DownloadRetrying { .. }
        | FfiItemEvent::DownloadRetryExhausted { .. }
        | FfiItemEvent::DownloadCancelled { .. } => {
            download_retry_equal(actual, expected);
        }
        FfiItemEvent::FileOpened { .. }
        | FfiItemEvent::FileTotalBytesResolved { .. }
        | FfiItemEvent::FileCacheComplete { .. }
        | FfiItemEvent::DrmKeyFetchFailed { .. }
        | FfiItemEvent::DrmKeyAcquired { .. }
        | FfiItemEvent::DrmSegmentDecryptFailed { .. }
        | FfiItemEvent::TrackFailed { .. } => {
            file_drm_equal(actual, expected);
        }
    }
}

fn timeline_equal(actual: &FfiItemEvent, expected: &FfiItemEvent) {
    match expected {
        FfiItemEvent::TrackMetadataChanged { metadata } => {
            let FfiItemEvent::TrackMetadataChanged {
                metadata: actual_metadata,
            } = actual
            else {
                panic!("expected TrackMetadataChanged, got {actual:?}");
            };
            assert_eq!(actual_metadata, metadata, "TrackMetadataChanged.metadata");
        }
        FfiItemEvent::DurationChanged { seconds } => {
            let FfiItemEvent::DurationChanged {
                seconds: actual_seconds,
            } = actual
            else {
                panic!("expected DurationChanged, got {actual:?}");
            };
            assert_eq!(actual_seconds, seconds, "DurationChanged.seconds");
        }
        FfiItemEvent::LoadedRangesChanged { ranges } => {
            let FfiItemEvent::LoadedRangesChanged {
                ranges: actual_ranges,
            } = actual
            else {
                panic!("expected LoadedRangesChanged, got {actual:?}");
            };
            assert_eq!(actual_ranges, ranges, "LoadedRangesChanged.ranges");
        }
        FfiItemEvent::StatusChanged { status } => {
            let FfiItemEvent::StatusChanged {
                status: actual_status,
            } = actual
            else {
                panic!("expected StatusChanged, got {actual:?}");
            };
            assert_eq!(actual_status, status, "StatusChanged.status");
        }
        FfiItemEvent::VariantsDiscovered { variants } => {
            let FfiItemEvent::VariantsDiscovered {
                variants: actual_variants,
            } = actual
            else {
                panic!("expected VariantsDiscovered, got {actual:?}");
            };
            assert_eq!(actual_variants.len(), variants.len());
            for (actual, expected) in actual_variants.iter().zip(variants) {
                variant_equal(actual, expected);
            }
        }
        FfiItemEvent::VariantSelected { variant } => {
            let FfiItemEvent::VariantSelected {
                variant: actual_variant,
            } = actual
            else {
                panic!("expected VariantSelected, got {actual:?}");
            };
            variant_equal(actual_variant, variant);
        }
        FfiItemEvent::VariantApplied { variant } => {
            let FfiItemEvent::VariantApplied {
                variant: actual_variant,
            } = actual
            else {
                panic!("expected VariantApplied, got {actual:?}");
            };
            variant_equal(actual_variant, variant);
        }
        FfiItemEvent::DidReachEnd => assert!(matches!(actual, FfiItemEvent::DidReachEnd)),
        FfiItemEvent::DidFail => assert!(matches!(actual, FfiItemEvent::DidFail)),
        FfiItemEvent::DidStall => assert!(matches!(actual, FfiItemEvent::DidStall)),
        FfiItemEvent::Error { failure } => {
            let FfiItemEvent::Error {
                failure: actual_failure,
            } = actual
            else {
                panic!("expected Error, got {actual:?}");
            };
            assert_eq!(actual_failure, failure, "Error.failure");
        }
        FfiItemEvent::SeekComplete { position_seconds } => {
            let FfiItemEvent::SeekComplete {
                position_seconds: actual_position_seconds,
            } = actual
            else {
                panic!("expected SeekComplete, got {actual:?}");
            };
            assert_eq!(
                actual_position_seconds, position_seconds,
                "SeekComplete.position_seconds"
            );
        }
        FfiItemEvent::SeekRejected { target_seconds } => {
            let FfiItemEvent::SeekRejected {
                target_seconds: actual_target_seconds,
            } = actual
            else {
                panic!("expected SeekRejected, got {actual:?}");
            };
            assert_eq!(
                actual_target_seconds, target_seconds,
                "SeekRejected.target_seconds"
            );
        }
        FfiItemEvent::HlsCacheComplete { total_bytes } => {
            let FfiItemEvent::HlsCacheComplete {
                total_bytes: actual_total_bytes,
            } = actual
            else {
                panic!("expected HlsCacheComplete, got {actual:?}");
            };
            assert_eq!(
                actual_total_bytes, total_bytes,
                "HlsCacheComplete.total_bytes"
            );
        }
        _ => panic!("expected timeline event, got {expected:?}"),
    }
}

fn decoder_equal(actual: &FfiItemEvent, expected: &FfiItemEvent) {
    match expected {
        FfiItemEvent::DecoderChanged {
            backend,
            codec,
            container,
            sample_rate,
            channels,
            bit_depth,
            bitrate,
            cause,
            variant,
            base_offset,
            duration_seconds,
            gapless_leading,
            gapless_trailing,
            has_gapless,
        } => {
            let FfiItemEvent::DecoderChanged {
                backend: actual_backend,
                codec: actual_codec,
                container: actual_container,
                sample_rate: actual_sample_rate,
                channels: actual_channels,
                bit_depth: actual_bit_depth,
                bitrate: actual_bitrate,
                cause: actual_cause,
                variant: actual_variant,
                base_offset: actual_base_offset,
                duration_seconds: actual_duration_seconds,
                gapless_leading: actual_gapless_leading,
                gapless_trailing: actual_gapless_trailing,
                has_gapless: actual_has_gapless,
            } = actual
            else {
                panic!("expected DecoderChanged, got {actual:?}");
            };
            assert_eq!(actual_backend, backend, "DecoderChanged.backend");
            assert_eq!(actual_codec, codec, "DecoderChanged.codec");
            assert_eq!(actual_container, container, "DecoderChanged.container");
            assert_eq!(
                actual_sample_rate, sample_rate,
                "DecoderChanged.sample_rate"
            );
            assert_eq!(actual_channels, channels, "DecoderChanged.channels");
            assert_eq!(actual_bit_depth, bit_depth, "DecoderChanged.bit_depth");
            assert_eq!(actual_bitrate, bitrate, "DecoderChanged.bitrate");
            assert_eq!(actual_cause, cause, "DecoderChanged.cause");
            assert_eq!(actual_variant, variant, "DecoderChanged.variant");
            assert_eq!(
                actual_base_offset, base_offset,
                "DecoderChanged.base_offset"
            );
            assert_eq!(
                actual_duration_seconds, duration_seconds,
                "DecoderChanged.duration_seconds",
            );
            assert_eq!(
                actual_gapless_leading, gapless_leading,
                "DecoderChanged.gapless_leading"
            );
            assert_eq!(
                actual_gapless_trailing, gapless_trailing,
                "DecoderChanged.gapless_trailing",
            );
            assert_eq!(
                actual_has_gapless, has_gapless,
                "DecoderChanged.has_gapless"
            );
        }
        FfiItemEvent::DecodeError {
            class,
            kind,
            codec,
            detail,
        } => {
            let FfiItemEvent::DecodeError {
                class: actual_class,
                kind: actual_kind,
                codec: actual_codec,
                detail: actual_detail,
            } = actual
            else {
                panic!("expected DecodeError, got {actual:?}");
            };
            assert_eq!(actual_class, class, "DecodeError.class");
            assert_eq!(actual_kind, kind, "DecodeError.kind");
            assert_eq!(actual_codec, codec, "DecodeError.codec");
            assert_eq!(actual_detail, detail, "DecodeError.detail");
        }
        FfiItemEvent::GaplessResolved {
            leading_frames,
            trailing_frames,
            domain,
            codec,
            sample_rate,
        } => {
            let FfiItemEvent::GaplessResolved {
                leading_frames: actual_leading_frames,
                trailing_frames: actual_trailing_frames,
                domain: actual_domain,
                codec: actual_codec,
                sample_rate: actual_sample_rate,
            } = actual
            else {
                panic!("expected GaplessResolved, got {actual:?}");
            };
            assert_eq!(
                actual_leading_frames, leading_frames,
                "GaplessResolved.leading_frames"
            );
            assert_eq!(
                actual_trailing_frames, trailing_frames,
                "GaplessResolved.trailing_frames"
            );
            assert_eq!(actual_domain, domain, "GaplessResolved.domain");
            assert_eq!(actual_codec, codec, "GaplessResolved.codec");
            assert_eq!(
                actual_sample_rate, sample_rate,
                "GaplessResolved.sample_rate"
            );
        }
        FfiItemEvent::DecoderReady {
            base_offset,
            variant,
        } => {
            let FfiItemEvent::DecoderReady {
                base_offset: actual_base_offset,
                variant: actual_variant,
            } = actual
            else {
                panic!("expected DecoderReady, got {actual:?}");
            };
            assert_eq!(actual_base_offset, base_offset, "DecoderReady.base_offset");
            assert_eq!(actual_variant, variant, "DecoderReady.variant");
        }
        _ => panic!("expected decoder event, got {expected:?}"),
    }
}

fn audio_format_equal(actual: &FfiItemEvent, expected: &FfiItemEvent) {
    match expected {
        FfiItemEvent::AudioFormatDetected {
            channels,
            sample_rate,
        } => {
            let FfiItemEvent::AudioFormatDetected {
                channels: actual_channels,
                sample_rate: actual_sample_rate,
            } = actual
            else {
                panic!("expected AudioFormatDetected, got {actual:?}");
            };
            assert_eq!(actual_channels, channels, "AudioFormatDetected.channels");
            assert_eq!(
                actual_sample_rate, sample_rate,
                "AudioFormatDetected.sample_rate"
            );
        }
        FfiItemEvent::AudioFormatChanged {
            old_channels,
            old_sample_rate,
            new_channels,
            new_sample_rate,
        } => {
            let FfiItemEvent::AudioFormatChanged {
                old_channels: actual_old_channels,
                old_sample_rate: actual_old_sample_rate,
                new_channels: actual_new_channels,
                new_sample_rate: actual_new_sample_rate,
            } = actual
            else {
                panic!("expected AudioFormatChanged, got {actual:?}");
            };
            assert_eq!(
                actual_old_channels, old_channels,
                "AudioFormatChanged.old_channels"
            );
            assert_eq!(
                actual_old_sample_rate, old_sample_rate,
                "AudioFormatChanged.old_sample_rate",
            );
            assert_eq!(
                actual_new_channels, new_channels,
                "AudioFormatChanged.new_channels"
            );
            assert_eq!(
                actual_new_sample_rate, new_sample_rate,
                "AudioFormatChanged.new_sample_rate",
            );
        }
        FfiItemEvent::ResamplerConfigured {
            backend,
            input_rate,
            output_rate,
            channels,
            bypassed,
        } => {
            let FfiItemEvent::ResamplerConfigured {
                backend: actual_backend,
                input_rate: actual_input_rate,
                output_rate: actual_output_rate,
                channels: actual_channels,
                bypassed: actual_bypassed,
            } = actual
            else {
                panic!("expected ResamplerConfigured, got {actual:?}");
            };
            assert_eq!(actual_backend, backend, "ResamplerConfigured.backend");
            assert_eq!(
                actual_input_rate, input_rate,
                "ResamplerConfigured.input_rate"
            );
            assert_eq!(
                actual_output_rate, output_rate,
                "ResamplerConfigured.output_rate"
            );
            assert_eq!(actual_channels, channels, "ResamplerConfigured.channels");
            assert_eq!(actual_bypassed, bypassed, "ResamplerConfigured.bypassed");
        }
        FfiItemEvent::PlaybackResamplerConfigured {
            backend,
            host_sample_rate,
            source_sample_rate,
            active,
        } => {
            let FfiItemEvent::PlaybackResamplerConfigured {
                backend: actual_backend,
                host_sample_rate: actual_host_sample_rate,
                source_sample_rate: actual_source_sample_rate,
                active: actual_active,
            } = actual
            else {
                panic!("expected PlaybackResamplerConfigured, got {actual:?}");
            };
            assert_eq!(
                actual_backend, backend,
                "PlaybackResamplerConfigured.backend"
            );
            assert_eq!(
                actual_host_sample_rate, host_sample_rate,
                "PlaybackResamplerConfigured.host_sample_rate",
            );
            assert_eq!(
                actual_source_sample_rate, source_sample_rate,
                "PlaybackResamplerConfigured.source_sample_rate",
            );
            assert_eq!(actual_active, active, "PlaybackResamplerConfigured.active");
        }
        _ => panic!("expected audio_format event, got {expected:?}"),
    }
}

fn health_equal(actual: &FfiItemEvent, expected: &FfiItemEvent) {
    match expected {
        FfiItemEvent::UnderrunStarted { position_ms } => {
            let FfiItemEvent::UnderrunStarted {
                position_ms: actual_position_ms,
            } = actual
            else {
                panic!("expected UnderrunStarted, got {actual:?}");
            };
            assert_eq!(
                actual_position_ms, position_ms,
                "UnderrunStarted.position_ms"
            );
        }
        FfiItemEvent::UnderrunEnded { position_ms } => {
            let FfiItemEvent::UnderrunEnded {
                position_ms: actual_position_ms,
            } = actual
            else {
                panic!("expected UnderrunEnded, got {actual:?}");
            };
            assert_eq!(actual_position_ms, position_ms, "UnderrunEnded.position_ms");
        }
        FfiItemEvent::BufferHealth {
            buffered_ms,
            decoded_frontier_ms,
        } => {
            let FfiItemEvent::BufferHealth {
                buffered_ms: actual_buffered_ms,
                decoded_frontier_ms: actual_decoded_frontier_ms,
            } = actual
            else {
                panic!("expected BufferHealth, got {actual:?}");
            };
            assert_eq!(actual_buffered_ms, buffered_ms, "BufferHealth.buffered_ms");
            assert_eq!(
                actual_decoded_frontier_ms, decoded_frontier_ms,
                "BufferHealth.decoded_frontier_ms",
            );
        }
        FfiItemEvent::EngineLoad {
            load,
            ms_per_chunk,
            realtime_factor,
        } => {
            let FfiItemEvent::EngineLoad {
                load: actual_load,
                ms_per_chunk: actual_ms_per_chunk,
                realtime_factor: actual_realtime_factor,
            } = actual
            else {
                panic!("expected EngineLoad, got {actual:?}");
            };
            assert_eq!(actual_load, load, "EngineLoad.load");
            assert_eq!(actual_ms_per_chunk, ms_per_chunk, "EngineLoad.ms_per_chunk");
            assert_eq!(
                actual_realtime_factor, realtime_factor,
                "EngineLoad.realtime_factor"
            );
        }
        _ => panic!("expected health event, got {expected:?}"),
    }
}

fn download_equal(actual: &FfiItemEvent, expected: &FfiItemEvent) {
    match expected {
        FfiItemEvent::DownloadStarted {
            request_id,
            wait_in_queue_seconds,
        } => {
            let FfiItemEvent::DownloadStarted {
                request_id: actual_request_id,
                wait_in_queue_seconds: actual_wait_in_queue_seconds,
            } = actual
            else {
                panic!("expected DownloadStarted, got {actual:?}");
            };
            assert_eq!(actual_request_id, request_id, "DownloadStarted.request_id");
            assert_eq!(
                actual_wait_in_queue_seconds, wait_in_queue_seconds,
                "DownloadStarted.wait_in_queue_seconds",
            );
        }
        FfiItemEvent::DownloadSlow {
            request_id,
            elapsed_seconds,
        } => {
            let FfiItemEvent::DownloadSlow {
                request_id: actual_request_id,
                elapsed_seconds: actual_elapsed_seconds,
            } = actual
            else {
                panic!("expected DownloadSlow, got {actual:?}");
            };
            assert_eq!(actual_request_id, request_id, "DownloadSlow.request_id");
            assert_eq!(
                actual_elapsed_seconds, elapsed_seconds,
                "DownloadSlow.elapsed_seconds"
            );
        }
        FfiItemEvent::DownloadFirstByte {
            request_id,
            ttfb_seconds,
            status,
            partial,
        } => {
            let FfiItemEvent::DownloadFirstByte {
                request_id: actual_request_id,
                ttfb_seconds: actual_ttfb_seconds,
                status: actual_status,
                partial: actual_partial,
            } = actual
            else {
                panic!("expected DownloadFirstByte, got {actual:?}");
            };
            assert_eq!(
                actual_request_id, request_id,
                "DownloadFirstByte.request_id"
            );
            assert_eq!(
                actual_ttfb_seconds, ttfb_seconds,
                "DownloadFirstByte.ttfb_seconds"
            );
            assert_eq!(actual_status, status, "DownloadFirstByte.status");
            assert_eq!(actual_partial, partial, "DownloadFirstByte.partial");
        }
        FfiItemEvent::DownloadCompleted {
            request_id,
            bytes_transferred,
            duration_seconds,
            bandwidth_bps,
        } => {
            let FfiItemEvent::DownloadCompleted {
                request_id: actual_request_id,
                bytes_transferred: actual_bytes_transferred,
                duration_seconds: actual_duration_seconds,
                bandwidth_bps: actual_bandwidth_bps,
            } = actual
            else {
                panic!("expected DownloadCompleted, got {actual:?}");
            };
            assert_eq!(
                actual_request_id, request_id,
                "DownloadCompleted.request_id"
            );
            assert_eq!(
                actual_bytes_transferred, bytes_transferred,
                "DownloadCompleted.bytes_transferred",
            );
            assert_eq!(
                actual_duration_seconds, duration_seconds,
                "DownloadCompleted.duration_seconds",
            );
            assert_eq!(
                actual_bandwidth_bps, bandwidth_bps,
                "DownloadCompleted.bandwidth_bps"
            );
        }
        FfiItemEvent::DownloadBodyStalled {
            request_id,
            consumed,
            expected,
            stall_seconds,
        } => {
            let FfiItemEvent::DownloadBodyStalled {
                request_id: actual_request_id,
                consumed: actual_consumed,
                expected: actual_expected,
                stall_seconds: actual_stall_seconds,
            } = actual
            else {
                panic!("expected DownloadBodyStalled, got {actual:?}");
            };
            assert_eq!(
                actual_request_id, request_id,
                "DownloadBodyStalled.request_id"
            );
            assert_eq!(actual_consumed, consumed, "DownloadBodyStalled.consumed");
            assert_eq!(actual_expected, expected, "DownloadBodyStalled.expected");
            assert_eq!(
                actual_stall_seconds, stall_seconds,
                "DownloadBodyStalled.stall_seconds"
            );
        }
        FfiItemEvent::DownloadBodyResumed {
            request_id,
            resume_number,
            from_offset,
            honoured_range,
        } => {
            let FfiItemEvent::DownloadBodyResumed {
                request_id: actual_request_id,
                resume_number: actual_resume_number,
                from_offset: actual_from_offset,
                honoured_range: actual_honoured_range,
            } = actual
            else {
                panic!("expected DownloadBodyResumed, got {actual:?}");
            };
            assert_eq!(
                actual_request_id, request_id,
                "DownloadBodyResumed.request_id"
            );
            assert_eq!(
                actual_resume_number, resume_number,
                "DownloadBodyResumed.resume_number"
            );
            assert_eq!(
                actual_from_offset, from_offset,
                "DownloadBodyResumed.from_offset"
            );
            assert_eq!(
                actual_honoured_range, honoured_range,
                "DownloadBodyResumed.honoured_range"
            );
        }
        _ => panic!("expected download event, got {expected:?}"),
    }
}

fn download_retry_equal(actual: &FfiItemEvent, expected: &FfiItemEvent) {
    match expected {
        FfiItemEvent::DownloadRetrying {
            request_id,
            attempt,
            max_retries,
            error,
            backoff_seconds,
        } => {
            let FfiItemEvent::DownloadRetrying {
                request_id: actual_request_id,
                attempt: actual_attempt,
                max_retries: actual_max_retries,
                error: actual_error,
                backoff_seconds: actual_backoff_seconds,
            } = actual
            else {
                panic!("expected DownloadRetrying, got {actual:?}");
            };
            assert_eq!(actual_request_id, request_id, "DownloadRetrying.request_id");
            assert_eq!(actual_attempt, attempt, "DownloadRetrying.attempt");
            assert_eq!(
                actual_max_retries, max_retries,
                "DownloadRetrying.max_retries"
            );
            assert_eq!(actual_error, error, "DownloadRetrying.error");
            assert_eq!(
                actual_backoff_seconds, backoff_seconds,
                "DownloadRetrying.backoff_seconds"
            );
        }
        FfiItemEvent::DownloadRetryExhausted {
            request_id,
            max_retries,
            consumed,
            error,
        } => {
            let FfiItemEvent::DownloadRetryExhausted {
                request_id: actual_request_id,
                max_retries: actual_max_retries,
                consumed: actual_consumed,
                error: actual_error,
            } = actual
            else {
                panic!("expected DownloadRetryExhausted, got {actual:?}");
            };
            assert_eq!(
                actual_request_id, request_id,
                "DownloadRetryExhausted.request_id"
            );
            assert_eq!(
                actual_max_retries, max_retries,
                "DownloadRetryExhausted.max_retries"
            );
            assert_eq!(actual_consumed, consumed, "DownloadRetryExhausted.consumed");
            assert_eq!(actual_error, error, "DownloadRetryExhausted.error");
        }
        FfiItemEvent::DownloadCancelled {
            request_id,
            reason,
            bytes_transferred,
        } => {
            let FfiItemEvent::DownloadCancelled {
                request_id: actual_request_id,
                reason: actual_reason,
                bytes_transferred: actual_bytes_transferred,
            } = actual
            else {
                panic!("expected DownloadCancelled, got {actual:?}");
            };
            assert_eq!(
                actual_request_id, request_id,
                "DownloadCancelled.request_id"
            );
            assert_eq!(actual_reason, reason, "DownloadCancelled.reason");
            assert_eq!(
                actual_bytes_transferred, bytes_transferred,
                "DownloadCancelled.bytes_transferred",
            );
        }
        _ => panic!("expected download_retry event, got {expected:?}"),
    }
}

fn file_drm_equal(actual: &FfiItemEvent, expected: &FfiItemEvent) {
    match expected {
        FfiItemEvent::FileOpened {
            codec,
            container,
            total_bytes,
            cached,
        } => {
            let FfiItemEvent::FileOpened {
                codec: actual_codec,
                container: actual_container,
                total_bytes: actual_total_bytes,
                cached: actual_cached,
            } = actual
            else {
                panic!("expected FileOpened, got {actual:?}");
            };
            assert_eq!(actual_codec, codec, "FileOpened.codec");
            assert_eq!(actual_container, container, "FileOpened.container");
            assert_eq!(actual_total_bytes, total_bytes, "FileOpened.total_bytes");
            assert_eq!(actual_cached, cached, "FileOpened.cached");
        }
        FfiItemEvent::FileTotalBytesResolved {
            total_bytes,
            source,
        } => {
            let FfiItemEvent::FileTotalBytesResolved {
                total_bytes: actual_total_bytes,
                source: actual_source,
            } = actual
            else {
                panic!("expected FileTotalBytesResolved, got {actual:?}");
            };
            assert_eq!(
                actual_total_bytes, total_bytes,
                "FileTotalBytesResolved.total_bytes"
            );
            assert_eq!(actual_source, source, "FileTotalBytesResolved.source");
        }
        FfiItemEvent::FileCacheComplete { total_bytes } => {
            let FfiItemEvent::FileCacheComplete {
                total_bytes: actual_total_bytes,
            } = actual
            else {
                panic!("expected FileCacheComplete, got {actual:?}");
            };
            assert_eq!(
                actual_total_bytes, total_bytes,
                "FileCacheComplete.total_bytes"
            );
        }
        FfiItemEvent::DrmKeyFetchFailed {
            key_host,
            stage,
            detail,
        } => {
            let FfiItemEvent::DrmKeyFetchFailed {
                key_host: actual_key_host,
                stage: actual_stage,
                detail: actual_detail,
            } = actual
            else {
                panic!("expected DrmKeyFetchFailed, got {actual:?}");
            };
            assert_eq!(actual_key_host, key_host, "DrmKeyFetchFailed.key_host");
            assert_eq!(actual_stage, stage, "DrmKeyFetchFailed.stage");
            assert_eq!(actual_detail, detail, "DrmKeyFetchFailed.detail");
        }
        FfiItemEvent::DrmKeyAcquired {
            key_host,
            source,
            bytes,
            latency_ms,
        } => {
            let FfiItemEvent::DrmKeyAcquired {
                key_host: actual_key_host,
                source: actual_source,
                bytes: actual_bytes,
                latency_ms: actual_latency_ms,
            } = actual
            else {
                panic!("expected DrmKeyAcquired, got {actual:?}");
            };
            assert_eq!(actual_key_host, key_host, "DrmKeyAcquired.key_host");
            assert_eq!(actual_source, source, "DrmKeyAcquired.source");
            assert_eq!(actual_bytes, bytes, "DrmKeyAcquired.bytes");
            assert_eq!(actual_latency_ms, latency_ms, "DrmKeyAcquired.latency_ms");
        }
        FfiItemEvent::DrmSegmentDecryptFailed {
            variant,
            segment_index,
            detail,
        } => {
            let FfiItemEvent::DrmSegmentDecryptFailed {
                variant: actual_variant,
                segment_index: actual_segment_index,
                detail: actual_detail,
            } = actual
            else {
                panic!("expected DrmSegmentDecryptFailed, got {actual:?}");
            };
            assert_eq!(actual_variant, variant, "DrmSegmentDecryptFailed.variant");
            assert_eq!(
                actual_segment_index, segment_index,
                "DrmSegmentDecryptFailed.segment_index",
            );
            assert_eq!(actual_detail, detail, "DrmSegmentDecryptFailed.detail");
        }
        FfiItemEvent::TrackFailed { reason } => {
            let FfiItemEvent::TrackFailed {
                reason: actual_reason,
            } = actual
            else {
                panic!("expected TrackFailed, got {actual:?}");
            };
            assert_eq!(actual_reason, reason, "TrackFailed.reason");
        }
        _ => panic!("expected file_drm event, got {expected:?}"),
    }
}

fn variant_equal(actual: &FfiVariant, expected: &FfiVariant) {
    assert_eq!(actual.name, expected.name);
    assert_eq!(actual.index, expected.index);
    assert_eq!(actual.bandwidth_bps, expected.bandwidth_bps);
}
