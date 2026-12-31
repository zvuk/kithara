use std::{
    fs,
    io::{self, Cursor, Write},
    num::NonZeroU32,
    path::Path,
    process::{Command, Stdio},
};

use kithara::{
    decode::{
        DecoderBackend, DecoderChunkOutcome, DecoderConfig, DecoderFactory, DecoderResamplerConfig,
    },
    platform::sync::Arc,
    resampler::rubato::RubatoBackend,
    sampler::Clip,
    signal::{AudioSpec, FrameCount, PlanarBuffer},
    stream::ReaderControl,
};
use kithara_test_utils::bufpool::pools;

use super::sampler_host::ClipPcm;

#[cfg(target_os = "macos")]
const SHA256_TOOL: (&str, [&str; 2]) = ("shasum", ["-a", "256"]);
#[cfg(target_os = "linux")]
const SHA256_TOOL: (&str, [&str; 0]) = ("sha256sum", []);

pub(super) struct LoadedSample {
    pub(super) pcm: ClipPcm,
    pub(super) sha256: String,
    pub(super) source_channels: u16,
    pub(super) source_rate: u32,
}

pub(super) fn sha256(bytes: &[u8]) -> io::Result<String> {
    let (tool, args) = SHA256_TOOL;
    let mut child = Command::new(tool)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("sha256 stdin missing"))?
        .write_all(bytes)?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(io::Error::other("sha256 tool failed"));
    }
    let stdout = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    let digest = stdout
        .split_whitespace()
        .next()
        .ok_or_else(|| io::Error::other("sha256 digest missing"))?
        .to_ascii_lowercase();
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(io::Error::other("sha256 digest invalid"));
    }
    Ok(digest)
}

pub(super) fn implementation_revision() -> io::Result<String> {
    let output = Command::new("git")
        .args([
            "-C",
            env!("CARGO_MANIFEST_DIR"),
            "rev-parse",
            "--verify",
            "HEAD",
        ])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("git rev-parse failed"));
    }
    let revision = String::from_utf8(output.stdout)
        .map_err(io::Error::other)?
        .trim()
        .to_owned();
    if revision.len() != 40 || !revision.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(io::Error::other("git revision invalid"));
    }
    Ok(revision)
}

pub(super) fn load_sample(path: &Path, rate: NonZeroU32) -> io::Result<LoadedSample> {
    let bytes = fs::read(path)?;
    let sha256 = sha256(&bytes)?;
    let region = pools();
    let config = DecoderConfig::<RubatoBackend, _>::builder()
        .pools(region)
        .backend(DecoderBackend::Symphonia)
        .reader_control(ReaderControl::new(None))
        .resampler(
            DecoderResamplerConfig::builder()
                .backend(RubatoBackend::default())
                .target_sample_rate(rate)
                .build(),
        )
        .build();
    let mut decoder = DecoderFactory::create_with_probe(Cursor::new(bytes), None, config)
        .map_err(io::Error::other)?;
    let source_rate = decoder.native_sample_rate().get();
    let mut left = Vec::new();
    let mut right = Vec::new();
    let mut source_channels = None;
    loop {
        match decoder.next_chunk().map_err(io::Error::other)? {
            DecoderChunkOutcome::Chunk(chunk) => {
                let spec = chunk.spec();
                source_channels = Some(spec.channels());
                assert_eq!(spec.sample_rate, rate, "decoder output rate");
                let channels = usize::from(spec.channels());
                let frames = chunk.frames();
                let samples = &chunk.samples[..frames * channels];
                match channels {
                    1 => {
                        for &sample in samples {
                            left.push(sample);
                            right.push(sample);
                        }
                    }
                    2 => {
                        for pair in samples.as_chunks::<2>().0 {
                            left.push(pair[0]);
                            right.push(pair[1]);
                        }
                    }
                    other => {
                        return Err(io::Error::other(format!(
                            "unsupported channel count: {other}"
                        )));
                    }
                }
            }
            DecoderChunkOutcome::Advanced => continue,
            DecoderChunkOutcome::Pending(reason) => {
                return Err(io::Error::other(format!(
                    "decoder stayed pending: {reason}"
                )));
            }
            DecoderChunkOutcome::Eof => break,
        }
    }
    if left.is_empty() {
        return Err(io::Error::other("sample decoded no frames"));
    }
    let pools = pools();
    let mut pcm = PlanarBuffer::new(&pools, AudioSpec::stereo(rate), FrameCount::new(left.len()))
        .expect("PCM");
    pcm.channel_mut(0).expect("left").copy_from_slice(&left);
    pcm.channel_mut(1).expect("right").copy_from_slice(&right);
    let clip = Clip::try_new(Arc::new(pcm)).expect("clip");
    Ok(LoadedSample {
        sha256,
        source_rate,
        pcm: ClipPcm { clip, left, right },
        source_channels: source_channels.expect("source channels"),
    })
}
