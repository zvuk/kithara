use std::num::NonZeroU32;

use kithara::{
    effects::{Ceiling, LimiterConfig},
    host::{HostConfig, HostSettings},
    platform::time::{Duration, WallInstant},
    play::ResourceConfig,
    signal::AudioSpec,
};
use kithara_integration_tests::{
    bufpool_ext::{TestPools, pools},
    offline::{LOCAL_LOAD_DEADLINE, OfflinePlayer, OfflinePlayerOptions},
    output_continuity::{CONTINUITY_BLOCK_FRAMES, CONTINUITY_SAMPLE_RATE},
    waits::render_until_position,
};
use kithara_test_fixtures::signal::rms;
use kithara_test_utils::pcm_oracle::{ContinuityOracle, OracleProfile};

pub(crate) struct PcmCapture {
    pub(crate) player: OfflinePlayer,
    pub(crate) spec: AudioSpec,
    pcm: Vec<f32>,
    start: u64,
}

impl PcmCapture {
    pub(crate) async fn open(
        config: ResourceConfig<TestPools>,
        options: OfflinePlayerOptions,
        warmup: f64,
    ) -> Self {
        let rate = NonZeroU32::new(CONTINUITY_SAMPLE_RATE).expect("sample rate");
        let host = HostConfig::offline(pools())
            .settings(HostSettings::builder().sample_rate(rate).build())
            .limiter(LimiterConfig::builder().ceiling(Ceiling::MAX).build())
            .build();
        let mut player = OfflinePlayer::with_options(options, host).await;
        player.set_volume(0.9).await.expect("volume");
        let id = player.load_config(config).await;
        let deadline = WallInstant::now() + LOCAL_LOAD_DEADLINE;
        player
            .render_until_current(id, CONTINUITY_BLOCK_FRAMES, deadline)
            .await;
        render_until_position(&mut player, 16, warmup, CONTINUITY_BLOCK_FRAMES, 5_000).await;
        let spec = player.host().spec().await;
        let start = player.host().position();
        Self {
            player,
            spec,
            pcm: Vec::new(),
            start,
        }
    }

    pub(crate) async fn block(&mut self) {
        let block = self.player.render(CONTINUITY_BLOCK_FRAMES).await;
        assert_eq!(
            block.len(),
            CONTINUITY_BLOCK_FRAMES * usize::from(self.spec.channels())
        );
        self.pcm.extend(block);
    }

    pub(crate) fn assert_active_tail(&self, label: &str) {
        const ACTIVE_RMS: f32 = 0.017_782_8;
        let channels = usize::from(self.spec.channels());
        let frames = self
            .spec
            .frames_for(Duration::from_millis(30))
            .expect("context");
        let tail = &self.pcm[self.pcm.len() - frames.get() * channels..];
        for channel in 0..channels {
            let samples: Vec<_> = tail[channel..].iter().step_by(channels).copied().collect();
            let level = rms(&samples);
            assert!(
                level > ACTIVE_RMS,
                "{label}: channel {channel} context RMS {level} is not above -35 dBFS"
            );
        }
    }

    pub(crate) async fn finish(self, label: &str) {
        let channels = self.spec.channels();
        let frames = self.pcm.len() / usize::from(channels);
        assert_eq!(
            u64::try_from(frames).unwrap(),
            self.player.host().position() - self.start
        );
        assert_eq!(self.player.host().spec().await, self.spec);
        self.player.close().await;
        ContinuityOracle::check(
            OracleProfile::StreamingRealworld,
            &self.pcm,
            channels,
            self.spec.sample_rate.get(),
        )
        .assert_clean(label);
    }
}
