use std::{
    ffi::{CStr, CString, OsStr, c_char, c_void},
    fs::{self, File},
    io::{self, Cursor, Read as _},
    mem::MaybeUninit,
    os::{
        fd::AsRawFd as _,
        unix::{
            ffi::OsStrExt as _,
            fs::{MetadataExt as _, PermissionsExt as _},
        },
    },
    path::Path,
    ptr::NonNull,
};

use anyhow::{Context, Result, bail, ensure};
use kithara::{
    decode::{Decoder, DecoderBackend, DecoderChunkOutcome, DecoderConfig, DecoderFactory},
    platform::time::Instant,
    resampler::NoResamplerBackend,
};
use kithara_integration_tests::bufpool_ext::{TestPools, pools};
use nix::{
    libc,
    sys::{
        resource::{UsageWho, getrusage},
        time::TimeValLike as _,
    },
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
use tempfile::Builder;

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

    fn factory_config(self) -> Option<DecoderConfig<NoResamplerBackend, TestPools>> {
        if !matches!(self, Self::FactoryFile | Self::FactoryMemory | Self::Apple) {
            return None;
        }
        let backend = match self {
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            Self::Apple => DecoderBackend::Apple,
            _ => DecoderBackend::Symphonia,
        };
        Some(
            DecoderConfig::builder()
                .pools(pools())
                .backend(backend)
                .build(),
        )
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
        if matches!(self, Self::Yuby) {
            let sdk = std::env::var_os("KITHARA_YUBY_LIBRARY").and_then(|path| {
                let digest = std::env::var("KITHARA_YUBY_SHA256").ok()?;
                Yuby::load(Path::new(&path), &digest).ok()
            });
            return json!({
                "id":self.id(), "precision":"s16",
                "status":if sdk.is_some() {"available"} else {"unavailable"},
                "sdk_sha256":sdk.as_ref().map(|s| &s.digest),
                "stages":["Yuby Open flags=0","Process stereo s16","Delete"],
                "topology":"caller plus external SDK",
                "reason":if sdk.is_some() {""} else {"authorized Yuby library unavailable"}
            });
        }
        let factory = matches!(self, Self::FactoryFile | Self::FactoryMemory);
        json!({"id":self.id(),"status":if self.available(){"available"}else{"unavailable"},"precision":"f32",
            "stages":if factory {vec!["factory-probe","composed-gapless","input-selected-demux","symphonia-registry","f32-interleave"]}else if matches!(self,Self::Apple){vec!["kithara-adts","apple-native","composed-gapless","f32-interleave"]}else{vec!["published-demux","published-codec","native-interleave"]},
            "topology":if factory {"input-selected: ADTS caller; native formats caller plus kithara-native-parser; no network/resampler/player"}else{"caller; no network/resampler/player"},
            "reason":if !self.available(){"Apple backend not built on this platform"}else{""}})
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

    fn decode_direct(
        &mut self,
        path: &Path,
        memory: Option<Vec<u8>>,
        start: Instant,
    ) -> Result<(f64, Owner<'static>)> {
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
            self.calls += 1;
            let Some(packet) = format.next_packet()? else {
                break;
            };
            if packet.track_id != track_id {
                continue;
            }
            let decoded = codec.decode(&packet)?;
            samples.resize(decoded.samples_interleaved(), 0.0);
            decoded.copy_to_slice_interleaved(&mut samples);
            self.add(
                &samples,
                decoded.spec().rate(),
                u32::try_from(decoded.spec().channels().count())?,
                start,
            )?;
        }
        Ok((
            open,
            Owner::Direct {
                _format: format,
                _codec: codec,
            },
        ))
    }
}

fn cpu() -> Result<(f64, f64)> {
    let usage = getrusage(UsageWho::RUSAGE_SELF)?;
    let user: f64 = usage.user_time().num_microseconds().as_();
    let system: f64 = usage.system_time().num_microseconds().as_();
    Ok((user / 1_000_000.0, system / 1_000_000.0))
}

pub(crate) fn execute(work: Workload, path: &Path, capture: Option<&Path>) -> Result<Value> {
    execute_admitted(work, path, capture, None)
}

pub(crate) fn execute_admitted(
    work: Workload,
    path: &Path,
    capture: Option<&Path>,
    admission: Option<(&Yuby, u64)>,
) -> Result<Value> {
    let (sdk, expected) = admission.unzip();
    ensure!(
        sdk.is_none() || matches!(work, Workload::Yuby),
        "unexpected SDK"
    );
    if matches!(work, Workload::Yuby) && sdk.is_none() {
        let mut entry = work.inventory();
        entry["status"] = json!("unavailable");
        entry["reason"] = json!("explicit --sdk admission required");
        return Ok(entry);
    }
    if !work.available() && sdk.is_none() {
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
    let config = work.factory_config();
    let mut output = Output {
        frames: 0,
        rate: 0,
        channels: 0,
        calls: 0,
        first: None,
        pcm: capture.map(|_| Vec::new()),
    };
    let mut created = Vec::new();
    let local = sdk
        .map(|_| CString::new(path.as_os_str().as_encoded_bytes()))
        .transpose()?;
    let mut stereo = sdk.map(|_| vec![0_u32; 8192]);
    let before = cpu()?;
    let start = Instant::now();
    let (open, owner) = if let Some(sdk) = sdk {
        let session = sdk.session()?;
        let expected = expected.context("Yuby frame extent")?;
        let local = local.as_ref().context("Yuby local input")?;
        let decoder = session.decoder.as_ptr();
        // SAFETY: The session and local path remain live through the synchronous open.
        output.rate = unsafe { (session.api.open)(decoder, local.as_ptr()) };
        ensure!(output.rate > 0, "Yuby open failed");
        output.channels = 2;
        let open = start.elapsed().as_secs_f64();
        let stereo = stereo.as_mut().context("Yuby stereo buffer")?;
        loop {
            output.calls += 1;
            // SAFETY: The v2 adapter requires 8192 aligned stereo s16 frames.
            let frames = unsafe { (session.api.process)(decoder, stereo.as_mut_ptr().cast()) };
            created.push(frames);
            if frames == -1 {
                break;
            }
            ensure!(frames > 0, "Yuby process failed or stalled");
            let useful = stereo
                .get(..usize::try_from(frames)?)
                .context("Yuby overrun")?;
            output
                .first
                .get_or_insert_with(|| start.elapsed().as_secs_f64());
            output.frames = output
                .frames
                .checked_add(u64::try_from(frames)?)
                .context("Yuby frame overflow")?;
            ensure!(output.frames <= expected, "Yuby exceeded declared work");
            if let Some(pcm) = &mut output.pcm {
                for pair in useful {
                    pcm.extend_from_slice(&pair.to_ne_bytes());
                }
            }
            std::hint::black_box(useful);
        }
        ensure!(output.frames == expected, "early Yuby EOF");
        (open, Owner::Yuby { _session: session })
    } else if matches!(work, Workload::DirectFile | Workload::DirectMemory) {
        output.decode_direct(path, memory, start)?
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
    let mut record = json!({"id":work.id(),"status":"available","precision":"f32","frames":output.frames,"sample_rate":output.rate,"channels":output.channels,
        "eof":true,"pcm_sha256":digest,"phase":{"user_seconds":after.0-before.0,"system_seconds":after.1-before.1,"wall_seconds":wall,
        "open_seconds":open,"ttfa_seconds":output.first.context("no first PCM")?},"teardown":true,"calls":output.calls,"capture":capture.is_some(),
        "topology":if matches!(work,Workload::FactoryFile|Workload::FactoryMemory) && !adts {"caller plus native-parser; process-exit observed, cooperative exit not established"}else{"caller"},
        "stages":if matches!(work,Workload::FactoryFile|Workload::FactoryMemory) && adts {"factory probe / ADTS demux / Symphonia codec registry / composed gapless / f32"}else if matches!(work,Workload::FactoryFile|Workload::FactoryMemory){"factory probe / native demux parser / Symphonia codec registry / composed gapless / f32"}else if matches!(work,Workload::Apple){"factory probe / ADTS demux / Apple codec / composed gapless / f32"}else{"published Symphonia probe / demux / codec / f32"}});
    if let Some(sdk) = sdk {
        record["precision"] = json!("s16");
        record["sdk_sha256"] = json!(sdk.digest);
        record["frames_created"] = json!(created);
        record["topology"] = json!("caller plus external SDK");
        record["stages"] = json!("Yuby Open flags=0 / Process 4096 / stereo s16 / Delete");
    }
    Ok(record)
}

enum Owner<'a> {
    Yuby {
        _session: Session<'a>,
    },
    Factory {
        _decoder: Box<dyn Decoder>,
    },
    Direct {
        _format: Box<dyn symphonia::core::formats::FormatReader>,
        _codec: Box<dyn symphonia::core::codecs::audio::AudioDecoder>,
    },
}

#[repr(C)]
struct DecoderApi {
    linked: unsafe extern "C" fn() -> bool,
    create: unsafe extern "C" fn() -> *mut c_void,
    open: unsafe extern "C" fn(*mut c_void, *const c_char) -> u32,
    process: unsafe extern "C" fn(*mut c_void, *mut i16) -> i32,
    destroy: unsafe extern "C" fn(*mut c_void),
}

struct Library(NonNull<c_void>);

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: Each successful dlopen transfers one handle to this owner.
        unsafe { libc::dlclose(self.0.as_ptr()) };
    }
}

pub(crate) struct Yuby {
    _library: Library,
    api: NonNull<DecoderApi>,
    digest: String,
}

struct Session<'a> {
    api: &'a DecoderApi,
    decoder: NonNull<c_void>,
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        // SAFETY: The decoder belongs to this session and its library is live.
        unsafe { (self.api.destroy)(self.decoder.as_ptr()) };
    }
}

impl Yuby {
    fn snapshot(path: &Path) -> Result<File> {
        let mut source = File::open(path)?;
        ensure!(source.metadata()?.is_file(), "expected a Yuby library");
        let mut copy = Builder::new()
            .permissions(fs::Permissions::from_mode(0o400))
            .tempfile()?;
        io::copy(&mut source, copy.as_file_mut())?;
        let snapshot = File::open(copy.path())?;
        copy.close()?;
        ensure!(snapshot.metadata()?.nlink() == 0, "linked Yuby snapshot");
        Ok(snapshot)
    }

    pub(crate) fn load(path: &Path, expected: &str) -> Result<Self> {
        ensure!(cfg!(target_endian = "little"), "Yuby requires s16le");
        let mut file = Self::snapshot(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let digest = hex::encode(Sha256::digest(&bytes));
        ensure!(digest == expected, "Yuby SDK hash mismatch");
        let descriptor = CString::new(format!("/dev/fd/{}", file.as_raw_fd()))?;
        // SAFETY: Load the authorized image through the same open file used for hashing.
        let handle =
            unsafe { libc::dlopen(descriptor.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        let library = Library(NonNull::new(handle).context("cannot load Yuby SDK")?);
        // SAFETY: The handle is live and the versioned symbol is NUL-terminated.
        let symbol = unsafe { libc::dlsym(handle, c"kithara_yuby_v2".as_ptr()) };
        let api = NonNull::new(symbol.cast::<DecoderApi>()).context("missing Yuby adapter v2")?;
        let mut info = MaybeUninit::uninit();
        // SAFETY: The symbol is live and dladdr initializes info on success.
        let found = unsafe { libc::dladdr(symbol, info.as_mut_ptr()) };
        ensure!(found != 0, "unknown Yuby image");
        // SAFETY: dladdr succeeded and the image remains loaded.
        let name = unsafe { info.assume_init() }.dli_fname;
        ensure!(!name.is_null(), "missing Yuby image path");
        // SAFETY: The loader owns this NUL-terminated name until dlclose.
        let image = unsafe { CStr::from_ptr(name) };
        let loaded = fs::metadata(OsStr::from_bytes(image.to_bytes()))?;
        let pinned = file.metadata()?;
        ensure!(
            (loaded.dev(), loaded.ino()) == (pinned.dev(), pinned.ino()),
            "Yuby adapter resolved outside the admitted image"
        );
        // SAFETY: The pinned v2 table is live and linked takes no arguments.
        let linked = unsafe { (api.as_ref().linked)() };
        ensure!(
            linked,
            "Yuby SDK must be statically linked into the adapter"
        );
        Ok(Self {
            _library: library,
            api,
            digest,
        })
    }

    fn session(&self) -> Result<Session<'_>> {
        // SAFETY: The pinned v2 adapter exports a DecoderApi for the library lifetime.
        let api = unsafe { self.api.as_ref() };
        // SAFETY: Create takes no arguments and returns a decoder or null.
        let decoder = unsafe { (api.create)() };
        Ok(Session {
            api,
            decoder: NonNull::new(decoder).context("Yuby decoder creation failed")?,
        })
    }
}
