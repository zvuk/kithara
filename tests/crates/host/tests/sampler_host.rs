use std::num::NonZeroU32;

use kithara::{
    host::{Host, HostConfig, HostSettings, SamplerError},
    output::{OfflineRenderRequest, OfflineRenderer, RenderSink, RenderSinkError},
    platform::{
        CancelScope,
        sync::Arc,
        time::{Duration, Instant},
    },
    sampler::{Clip, Command, Outcome, Sampler, SamplerConfig, SlotId, Start},
    signal::{AudioSpec, FrameCount, PlanarBuffer, SessionFrame},
};
use kithara_test_utils::bufpool::pools;

#[derive(Default)]
struct Capture(Vec<f32>);

impl RenderSink for Capture {
    fn write(&mut self, pcm: &[f32]) -> Result<(), RenderSinkError> {
        self.0.extend_from_slice(pcm);
        Ok(())
    }
}

#[kithara::test(native)]
fn resident_commands_cross_the_real_session_callback() {
    let rate = NonZeroU32::new(48_000).expect("sample rate");
    let pools = pools();
    let mut pcm =
        PlanarBuffer::new(&pools, AudioSpec::mono(rate), FrameCount::new(64)).expect("PCM");
    pcm.channel_mut(0).expect("mono").fill(0.25);
    let clip = Clip::try_new(Arc::new(pcm)).expect("bank");
    let sampler = Sampler::new(
        SamplerConfig::builder()
            .initial_slots(vec![Some(clip.into())])
            .build(),
    )
    .expect("sampler");
    let mut host = Host::new(
        HostConfig::offline(pools)
            .settings(HostSettings::builder().sample_rate(rate).build())
            .max_block_frames(NonZeroU32::new(64).expect("block"))
            .build(),
    )
    .expect("session");
    let mut control = host.insert_sampler(sampler).expect("attach");
    let mut capture = Capture::default();
    let request = |frames| {
        OfflineRenderRequest::builder()
            .spec(AudioSpec::stereo(rate))
            .frames(frames)
            .build()
    };
    let scope = CancelScope::new(None);
    host.render(&request(0..64), &scope.token(), &mut capture)
        .expect("prime");
    let plan = control.snapshot().expect("clock");
    let mut start = control.batch();
    let voice = start.start(Start::new(SlotId(0))).expect("voice");
    let target = start
        .submit_at(&plan, SessionFrame::new(129))
        .expect("attack");
    let mut stop = control.batch();
    stop.push(Command::Stop(voice)).expect("stop voice");
    stop.submit_at(&plan, SessionFrame::new(137)).expect("stop");
    host.render(&request(64..192), &scope.token(), &mut capture)
        .expect("render");
    let mut expected = [0.0; 384];
    expected[258..274].fill(0.25);
    assert_eq!(capture.0, expected);
    let applied = control.receipts().next().expect("attack receipt");
    assert_eq!(applied.seq(), target.seq());
    assert!(
        matches!(applied.outcome(), Outcome::Applied { at, .. } if *at == SessionFrame::new(129))
    );
    let closing = host.remove_sampler(&control).expect("release");
    assert!(matches!(
        closing.wait_until(Instant::now() + Duration::from_secs(2)),
        Ok(Ok(None))
    ));
    assert!(matches!(control.resume(), Err(SamplerError::Retired)));
}
