use std::num::NonZeroU32;

use kithara_decode::{DecoderBackend, GaplessMode};
use kithara_events::DeferredBus;

use super::DecoderGeneration;
use crate::{
    AudioLaneEvent, DecoderChangeCause, FrameDomain,
    audio::event::{
        DecoderChangedEventData, decoder_changed_event, decoder_gapless_event, resampler_events,
    },
};

pub(crate) struct GenerationInstalled<'a> {
    pub(crate) generation: &'a DecoderGeneration,
    pub(crate) gapless_mode: GaplessMode,
    pub(crate) playback_resampler_backend: &'static str,
    pub(crate) backend: DecoderBackend,
    pub(crate) cause: DecoderChangeCause,
    pub(crate) recreates_on_route: bool,
    pub(crate) host_sample_rate: u32,
}

pub(crate) fn enqueue_generation_installed(
    emit: &DeferredBus<AudioLaneEvent>,
    installed: &GenerationInstalled<'_>,
) {
    let &GenerationInstalled {
        backend,
        cause,
        generation,
        gapless_mode,
        host_sample_rate,
        playback_resampler_backend,
        recreates_on_route,
    } = installed;
    let decoder = generation.decoder();
    let duration = generation.visible_duration(gapless_mode);
    let media_info = generation.media_info();
    let spec = decoder.spec();
    let track_info = decoder.track_info();
    let codec = decoder
        .codec()
        .or_else(|| media_info.and_then(|info| info.codec));
    emit.enqueue(decoder_changed_event(DecoderChangedEventData {
        backend,
        codec,
        media_info,
        spec,
        cause,
        duration,
        track_info: &track_info,
        base_offset: generation.base_offset(),
    }));
    if let Some(event) = decoder_gapless_event(codec, spec, &track_info, FrameDomain::Output) {
        emit.enqueue(event);
    }
    if let Some(host_rate) = NonZeroU32::new(host_sample_rate) {
        let (conversion, playback) = resampler_events(
            decoder.native_sample_rate(),
            spec,
            host_rate,
            playback_resampler_backend,
        );
        if recreates_on_route {
            emit.enqueue(conversion);
        }
        emit.enqueue(playback);
    }
}
