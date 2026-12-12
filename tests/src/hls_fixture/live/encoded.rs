use std::{fs, io, path::Path, process::Command};

use axum::{Router, body::Body, http::header, response::IntoResponse, routing::get};
use futures::stream;
use kithara::{
    platform::{
        sync::{Arc, Mutex},
        time::{Duration, WallInstant, sleep},
        tokio::task::spawn_sync,
    },
    stream::{AudioCodec, ContainerFormat},
};
use kithara_test_utils::{TestHttpServer, TestTempDir};
use tower_http::services::ServeDir;
use url::Url;

use super::{
    LiveRadio,
    publisher::{RadioMedia, RadioState},
};

struct Segment {
    uri: String,
    duration: Duration,
    date: Option<String>,
}

struct Station {
    segments: Vec<Segment>,
    init: Option<String>,
}

pub(super) struct EncodedRadio {
    _directory: TestTempDir,
    starts: Vec<Duration>,
}

impl LiveRadio {
    /// Advance the publisher's clock without sleeping through a long live-window expiry.
    pub fn advance_elapsed(&self, elapsed: Duration) {
        let RadioMedia::Encoded(encoded) = &self.media else {
            panic!("encoded radio timeline");
        };
        let first = encoded
            .starts
            .partition_point(|start| *start <= elapsed)
            .saturating_sub(1);
        self.advance(first);
    }

    /// Two live stations with left-only and right-only PCM, using real encoded media.
    pub async fn encoded(
        container: ContainerFormat,
        codec: AudioCodec,
        fixed_sequence: bool,
        scenario_seconds: u64,
    ) -> Self {
        let (directory, left, right) = spawn_sync(move || {
            let directory = TestTempDir::new();
            let root = directory.path();
            let (left, right) = std::thread::scope(|scope| {
                let left = scope.spawn(|| encode(root, "left", container, codec, scenario_seconds));
                let right =
                    scope.spawn(|| encode(root, "right", container, codec, scenario_seconds));
                (
                    left.join().expect("encode left station"),
                    right.join().expect("encode right station"),
                )
            });
            (directory, left, right)
        })
        .await
        .expect("encode live radio fixture");
        let mut elapsed = Duration::ZERO;
        let starts = left
            .segments
            .iter()
            .map(|segment| {
                let start = elapsed;
                elapsed += segment.duration;
                start
            })
            .collect();
        let state = Arc::new(Mutex::new(RadioState::default()));
        let mut app = Router::new();
        for (name, station) in [("left", left), ("right", right)] {
            let station = Arc::new(station);
            let root = directory.path().join(name);
            if container == ContainerFormat::MpegAudio {
                app = app.route(
                    &format!("/{name}/radio.mp3"),
                    get(move || {
                        let root = root.clone();
                        let chunks = station
                            .segments
                            .iter()
                            .map(|segment| (root.join(&segment.uri), segment.duration))
                            .collect::<Vec<_>>();
                        async move {
                            let body = stream::try_unfold(
                                (chunks.into_iter(), Duration::ZERO, WallInstant::now()),
                                |(mut chunks, emitted, started)| async move {
                                    let Some((path, duration)) = chunks.next() else {
                                        return Ok::<_, io::Error>(None);
                                    };
                                    let bytes = spawn_sync(move || fs::read(path))
                                        .await
                                        .map_err(io::Error::other)??;
                                    let deadline = started + emitted;
                                    sleep(deadline.saturating_duration_since(WallInstant::now()))
                                        .await;
                                    Ok(Some((bytes, (chunks, emitted + duration, started))))
                                },
                            );
                            (
                                [(header::CONTENT_TYPE, "audio/mpeg")],
                                Body::from_stream(body),
                            )
                                .into_response()
                        }
                    }),
                );
            } else {
                let state = Arc::clone(&state);
                app = app
                    .route(
                        &format!("/{name}/radio.m3u8"),
                        get(move || {
                            let index = {
                                let mut state = state.lock();
                                state.served = state.first;
                                state.first
                            };
                            let body = live_playlist(&station, index, fixed_sequence);
                            async move {
                                (
                                    [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                                    body,
                                )
                            }
                        }),
                    )
                    .nest_service(&format!("/{name}/media"), ServeDir::new(root));
            }
        }
        Self {
            server: TestHttpServer::new(app).await,
            state,
            media: RadioMedia::Encoded(EncodedRadio {
                _directory: directory,
                starts,
            }),
        }
    }

    pub fn station_url(&self, right: bool, container: ContainerFormat) -> Url {
        let name = if right { "right" } else { "left" };
        let ext = if container == ContainerFormat::MpegAudio {
            "mp3"
        } else {
            "m3u8"
        };
        self.server.url(&format!("/{name}/radio.{ext}"))
    }
}

fn encode(
    directory: &Path,
    name: &str,
    container: ContainerFormat,
    codec: AudioCodec,
    scenario_seconds: u64,
) -> Station {
    let root = directory.join(name);
    fs::create_dir(&root).expect("create station directory");
    let right = name == "right";
    let pan = if right {
        "pan=stereo|c0=0*c0|c1=c0"
    } else {
        "pan=stereo|c0=c0|c1=0*c0"
    };
    let padding = if scenario_seconds > 30 {
        100
    } else if container == ContainerFormat::MpegAudio {
        15
    } else {
        30
    };
    let seconds = scenario_seconds + padding;
    // At 48 kHz, 0.96 seconds contains 45 AAC frames or 40 MP3 frames.
    let segment_time = if scenario_seconds > 30 {
        "0.96"
    } else {
        "0.25"
    };
    let mut command = Command::new("ffmpeg");
    command
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg(format!(
            "sine=frequency=440:sample_rate=48000:duration={seconds}"
        ))
        .args([
            "-af",
            pan,
            "-c:a",
            match codec {
                AudioCodec::Mp3 => "libmp3lame",
                AudioCodec::AacLc => "aac",
                other => panic!("unsupported radio fixture codec {other:?}"),
            },
            "-threads",
            "1",
            "-b:a",
            "128k",
        ]);
    let extension = match container {
        ContainerFormat::MpegTs => "ts",
        ContainerFormat::Adts => "aac",
        ContainerFormat::Fmp4 => "m4s",
        ContainerFormat::MpegAudio => "mp3",
        other => panic!("unsupported radio fixture container {other:?}"),
    };
    if matches!(
        container,
        ContainerFormat::Adts | ContainerFormat::MpegAudio
    ) {
        command
            .args([
                "-f",
                "segment",
                "-segment_time",
                segment_time,
                "-segment_list_type",
                "m3u8",
                "-segment_list",
            ])
            .arg(root.join("source.m3u8"));
        if container == ContainerFormat::MpegAudio {
            command.args(["-segment_format_options", "write_xing=0:id3v2_version=0"]);
        }
        command.arg(root.join(format!("s%06d.{extension}")));
    } else {
        command
            .args([
                "-f",
                "hls",
                "-hls_time",
                segment_time,
                "-hls_list_size",
                "0",
                "-hls_flags",
                "program_date_time",
                "-hls_segment_type",
            ])
            .arg(if container == ContainerFormat::Fmp4 {
                "fmp4"
            } else {
                "mpegts"
            })
            .arg("-hls_segment_filename")
            .arg(root.join(format!("s%06d.{extension}")))
            .arg(root.join("source.m3u8"));
    }
    let output = command.output().expect("run the fixture encoder");
    assert!(
        output.status.success(),
        "encode {container:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    parse_station(&fs::read_to_string(root.join("source.m3u8")).expect("generated playlist"))
}

fn parse_station(text: &str) -> Station {
    let mut segments = Vec::new();
    let mut duration = None;
    let mut date = None;
    let mut init = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("#EXTINF:") {
            let value = value
                .split(',')
                .next()
                .expect("EXTINF duration")
                .parse::<f64>()
                .expect("numeric EXTINF");
            assert!(value > 0.0 && value <= 1.0, "short encoded fixture segment");
            duration = Some(Duration::from_secs_f64(value));
        } else if line.starts_with("#EXT-X-PROGRAM-DATE-TIME:") {
            date = Some(line.to_owned());
        } else if line.starts_with("#EXT-X-MAP:") {
            init = Some(line.replace("URI=\"", "URI=\"media/"));
        } else if !line.is_empty() && !line.starts_with('#') {
            let uri = Path::new(line)
                .file_name()
                .expect("segment filename")
                .to_str()
                .expect("UTF-8 segment filename")
                .to_owned();
            segments.push(Segment {
                uri,
                duration: duration.take().expect("segment duration"),
                date: date.take(),
            });
        }
    }
    assert!(
        segments.len() > 8,
        "live fixture must outlast its first window"
    );
    Station { segments, init }
}

fn live_playlist(station: &Station, first: usize, fixed_sequence: bool) -> String {
    let sequence = if fixed_sequence { 0 } else { first };
    let mut body = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{sequence}\n"
    );
    if let Some(init) = &station.init {
        body.push_str(init);
        body.push('\n');
    }
    let window = station
        .segments
        .get(first..first + 8)
        .expect("publisher fixture coverage");
    for segment in window {
        if let Some(date) = &segment.date {
            body.push_str(date);
            body.push('\n');
        }
        body.push_str(&format!(
            "#EXTINF:{:.6},\nmedia/{}\n",
            segment.duration.as_secs_f64(),
            segment.uri
        ));
    }
    body
}
