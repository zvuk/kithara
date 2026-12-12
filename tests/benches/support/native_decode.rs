use std::{
    fs::{self, File},
    io::{Cursor, Read as _},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use kithara::{
    decode::{Decoder, DecoderBackend, DecoderChunkOutcome, DecoderConfig, DecoderFactory},
    platform::time::Instant,
    resampler::NoResamplerBackend,
};
use kithara_integration_tests::bufpool_ext::{TestPools, pools};
use nix::sys::{
    resource::{UsageWho, getrusage},
    time::TimeValLike as _,
};
use num_traits::AsPrimitive as _;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use symphonia::core::{
    codecs::audio::AudioDecoderOptions,
    formats::{FormatOptions, TrackType, probe::Hint},
    io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions},
    meta::MetadataOptions,
};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Workload {
    FactoryFile,
    FactoryMemory,
    DirectFile,
    DirectMemory,
    Apple,
    Yuby,
}

impl Workload {
    pub(crate) const ALL: [Self; 6] = [
        Self::FactoryFile,
        Self::FactoryMemory,
        Self::DirectFile,
        Self::DirectMemory,
        Self::Apple,
        Self::Yuby,
    ];

    pub(crate) fn available(self) -> bool {
        matches!(
            self,
            Self::FactoryFile | Self::FactoryMemory | Self::DirectFile | Self::DirectMemory
        ) || (matches!(self, Self::Apple) && cfg!(any(target_os = "macos", target_os = "ios")))
    }

    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::FactoryFile => "native_decode/case/factory_file",
            Self::FactoryMemory => "native_decode/case/factory_memory",
            Self::DirectFile => "native_decode/case/direct_file",
            Self::DirectMemory => "native_decode/case/direct_memory",
            Self::Apple => "native_decode/case/apple",
            Self::Yuby => "native_decode/case/yuby",
        }
    }

    pub(crate) fn inventory(self) -> Value {
        let factory = matches!(self, Self::FactoryFile | Self::FactoryMemory);
        json!({"id":self.id(),"status":if self.available(){"available"}else{"unavailable"},"precision":if matches!(self,Self::Yuby){"s16"}else{"f32"},
            "stages":if factory {vec!["factory-probe","composed-gapless","input-selected-demux","symphonia-registry","f32-interleave"]}else if matches!(self,Self::Apple){vec!["kithara-adts","apple-native","composed-gapless","f32-interleave"]}else{vec!["published-demux","published-codec","native-interleave"]},
            "topology":if factory {"input-selected: ADTS caller; native formats caller plus kithara-native-parser; no network/resampler/player"}else{"caller; no network/resampler/player"},
            "reason":if matches!(self,Self::Yuby){"external Yuby SDK adapter/feature not installed; no SDK download or decoder substitute"}else if !self.available(){"Apple backend not built on this platform"}else{""}})
    }
}

struct Output {
    frames: u64,
    rate: u32,
    channels: u32,
    calls: u64,
    first: Option<f64>,
    pcm: Option<Vec<u8>>,
}

impl Output {
    fn add(&mut self, samples: &[f32], rate: u32, channels: u32, start: Instant) -> Result<()> {
        ensure!(
            channels > 0 && samples.len().is_multiple_of(usize::try_from(channels)?),
            "invalid output geometry"
        );
        ensure!(
            self.rate == 0 || (self.rate, self.channels) == (rate, channels),
            "output geometry changed"
        );
        self.rate = rate;
        self.channels = channels;
        if !samples.is_empty() {
            self.first
                .get_or_insert_with(|| start.elapsed().as_secs_f64());
            self.frames += u64::try_from(samples.len())? / u64::from(channels);
            if let Some(pcm) = &mut self.pcm {
                for sample in samples {
                    pcm.extend_from_slice(&sample.to_le_bytes());
                }
            }
            std::hint::black_box(samples);
        }
        Ok(())
    }
}

fn cpu() -> Result<(f64, f64)> {
    let usage = getrusage(UsageWho::RUSAGE_SELF)?;
    let user: f64 = usage.user_time().num_microseconds().as_();
    let system: f64 = usage.system_time().num_microseconds().as_();
    Ok((user / 1_000_000.0, system / 1_000_000.0))
}

pub(crate) fn execute(work: Workload, path: &Path, capture: Option<&Path>) -> Result<Value> {
    if !work.available() {
        return Ok(work.inventory());
    }
    let mut header = [0; 12];
    File::open(path)?.read_exact(&mut header)?;
    let adts = header[0] == 0xff && header[1] & 0xf6 == 0xf0;
    ensure!(
        !matches!(work, Workload::Apple) || (adts && header[2] >> 6 == 1),
        "Apple native arm supports AAC-LC ADTS only; other inputs are unavailable"
    );
    let memory = if matches!(work, Workload::FactoryMemory | Workload::DirectMemory) {
        Some(fs::read(path)?)
    } else {
        None
    };
    let config: Option<DecoderConfig<NoResamplerBackend, TestPools>> = if matches!(
        work,
        Workload::FactoryFile | Workload::FactoryMemory | Workload::Apple
    ) {
        let backend = match work {
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            Workload::Apple => DecoderBackend::Apple,
            _ => DecoderBackend::Symphonia,
        };
        Some(
            DecoderConfig::builder()
                .pools(pools())
                .backend(backend)
                .build(),
        )
    } else {
        None
    };
    let mut output = Output {
        frames: 0,
        rate: 0,
        channels: 0,
        calls: 0,
        first: None,
        pcm: capture.map(|_| Vec::new()),
    };
    let before = cpu()?;
    let start = Instant::now();
    let (open, owner) = if matches!(work, Workload::DirectFile | Workload::DirectMemory) {
        let source: Box<dyn MediaSource> = if let Some(memory) = memory {
            Box::new(Cursor::new(memory))
        } else {
            Box::new(File::open(path)?)
        };
        let mut format = symphonia::default::get_probe().probe(
            &Hint::new(),
            MediaSourceStream::new(source, MediaSourceStreamOptions::default()),
            FormatOptions::default(),
            MetadataOptions::default(),
        )?;
        let track = format
            .default_track(TrackType::Audio)
            .context("no direct audio track")?;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .context("no direct audio parameters")?;
        let mut codec = symphonia::default::get_codecs()
            .make_audio_decoder(params, &AudioDecoderOptions::default())?;
        let track_id = track.id;
        let open = start.elapsed().as_secs_f64();
        let mut samples = Vec::<f32>::new();
        loop {
            output.calls += 1;
            let Some(packet) = format.next_packet()? else {
                break;
            };
            if packet.track_id != track_id {
                continue;
            }
            let decoded = codec.decode(&packet)?;
            samples.resize(decoded.samples_interleaved(), 0.0);
            decoded.copy_to_slice_interleaved(&mut samples);
            output.add(
                &samples,
                decoded.spec().rate(),
                u32::try_from(decoded.spec().channels().count())?,
                start,
            )?;
        }
        (
            open,
            Owner::Direct {
                _format: format,
                _codec: codec,
            },
        )
    } else {
        let config = config.context("factory configuration")?;
        let mut decoder = if let Some(memory) = memory {
            DecoderFactory::create_with_probe(Cursor::new(memory), None, config)?
        } else {
            DecoderFactory::create_with_probe(File::open(path)?, None, config)?
        };
        let open = start.elapsed().as_secs_f64();
        loop {
            output.calls += 1;
            match decoder.next_chunk()? {
                DecoderChunkOutcome::Chunk(chunk) => output.add(
                    &chunk.samples,
                    chunk.spec().sample_rate.get(),
                    u32::from(chunk.spec().channels()),
                    start,
                )?,
                DecoderChunkOutcome::Advanced => continue,
                DecoderChunkOutcome::Eof => break,
                DecoderChunkOutcome::Pending(reason) => {
                    bail!("local native input unexpectedly pending: {reason:?}")
                }
            }
        }
        (open, Owner::Factory { _decoder: decoder })
    };
    let wall = start.elapsed().as_secs_f64();
    let after = cpu()?;
    drop(owner);
    ensure!(
        output.frames > 0,
        "native decoder produced no complete work"
    );
    let digest = if let (Some(path), Some(pcm)) = (capture, output.pcm) {
        fs::write(path, &pcm)?;
        Some(hex::encode(Sha256::digest(&pcm)))
    } else {
        None
    };
    Ok(
        json!({"id":work.id(),"status":"available","precision":"f32","frames":output.frames,"sample_rate":output.rate,"channels":output.channels,
        "eof":true,"pcm_sha256":digest,"phase":{"user_seconds":after.0-before.0,"system_seconds":after.1-before.1,"wall_seconds":wall,
        "open_seconds":open,"ttfa_seconds":output.first.context("no first PCM")?},"teardown":true,"calls":output.calls,"capture":capture.is_some(),
        "topology":if matches!(work,Workload::FactoryFile|Workload::FactoryMemory) && !adts {"caller plus native-parser; process-exit observed, cooperative exit not established"}else{"caller"},
        "stages":if matches!(work,Workload::FactoryFile|Workload::FactoryMemory) && adts {"factory probe / ADTS demux / Symphonia codec registry / composed gapless / f32"}else if matches!(work,Workload::FactoryFile|Workload::FactoryMemory){"factory probe / native demux parser / Symphonia codec registry / composed gapless / f32"}else if matches!(work,Workload::Apple){"factory probe / ADTS demux / Apple codec / composed gapless / f32"}else{"published Symphonia probe / demux / codec / f32"}}),
    )
}

enum Owner {
    Factory {
        _decoder: Box<dyn Decoder>,
    },
    Direct {
        _format: Box<dyn symphonia::core::formats::FormatReader>,
        _codec: Box<dyn symphonia::core::codecs::audio::AudioDecoder>,
    },
}
