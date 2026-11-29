#![forbid(unsafe_code)]

mod analyze;
#[path = "../../flac.rs"]
mod mp4_flac;
mod zvuk;

use std::{
    collections::HashSet,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::ExitCode,
};

use serde_json::{Value, json};

use crate::{
    analyze::{TrackAnalysisReport, analyze_encoded},
    mp4_flac::{resample_to_flac, unwrap_mp4_to_flac},
    zvuk::{
        CandidateMeta, LadderTopology, fetch_or_cache, fetch_playlist_candidates,
        fetch_track_candidates, http_client, inspect_hls_topology, load_candidates_from_files,
        sha256_hex,
    },
};

struct Args {
    playlist_id: Option<String>,
    track_ids: Vec<String>,
    streams_json: Option<PathBuf>,
    playlist_json: Option<PathBuf>,
    local_files: Vec<PathBuf>,
    filter_ids: HashSet<String>,
    cache_dir: PathBuf,
    check_48k: bool,
    check_mp3: bool,
    check_hls: bool,
    json_out: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        playlist_id: None,
        track_ids: Vec::new(),
        streams_json: None,
        playlist_json: None,
        local_files: Vec::new(),
        filter_ids: HashSet::new(),
        cache_dir: PathBuf::from("/tmp/zvuk-cand-cache"),
        check_48k: false,
        check_mp3: false,
        check_hls: false,
        json_out: None,
    };
    let mut iter = std::env::args().skip(1);
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--playlist" => args.playlist_id = Some(next_val(&mut iter, "--playlist")?),
            "--tracks" => {
                let raw = next_val(&mut iter, "--tracks")?;
                args.track_ids
                    .extend(raw.split(',').filter(|s| !s.is_empty()).map(str::to_owned));
            }
            "--streams-json" => {
                args.streams_json = Some(PathBuf::from(next_val(&mut iter, "--streams-json")?));
            }
            "--playlist-json" => {
                args.playlist_json = Some(PathBuf::from(next_val(&mut iter, "--playlist-json")?));
            }
            "--local" => args
                .local_files
                .push(PathBuf::from(next_val(&mut iter, "--local")?)),
            "--ids" => {
                let raw = next_val(&mut iter, "--ids")?;
                args.filter_ids
                    .extend(raw.split(',').filter(|s| !s.is_empty()).map(str::to_owned));
            }
            "--cache-dir" => {
                args.cache_dir = PathBuf::from(next_val(&mut iter, "--cache-dir")?);
            }
            "--check-48k" => args.check_48k = true,
            "--check-mp3" => args.check_mp3 = true,
            "--hls" => args.check_hls = true,
            "--json-out" => {
                args.json_out = Some(PathBuf::from(next_val(&mut iter, "--json-out")?));
            }
            "--help" | "-h" => {
                return Err(usage());
            }
            other => return Err(format!("unknown argument `{other}`\n\n{}", usage())),
        }
    }
    Ok(args)
}

fn next_val(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    iter.next()
        .ok_or_else(|| format!("expected value after {flag}"))
}

fn usage() -> String {
    "Usage: measure-candidates [OPTIONS]\n\
     \n\
     Sources:\n\
       --playlist <id>          Fetch playlist + mediaContents from Zvuk GraphQL\n\
       --tracks <id1,id2,...>   Fetch specific track ids from Zvuk GraphQL\n\
       --streams-json <path>    Load pre-fetched mediaContents GraphQL JSON\n\
       --playlist-json <path>   Optional playlist metadata JSON paired with --streams-json\n\
       --local <path>           Measure a local audio file (repeatable)\n\
     \n\
     Options:\n\
       --ids <id1,id2,...>      Filter candidates by track id\n\
       --cache-dir <dir>        Download cache directory (default: /tmp/zvuk-cand-cache)\n\
       --check-48k              Also resample FLAC to 48 kHz and analyze\n\
       --check-mp3              Also download and analyze stream.high MP3\n\
       --hls                    Also inspect streamV3.hls segment topology\n\
       --json-out <path>        Write structured JSON results"
        .to_owned()
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(std::io::stderr().lock(), "{error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    let mut records = Vec::new();

    if !args.local_files.is_empty() {
        for path in &args.local_files {
            records.push(measure_local_file(path)?);
        }
    }

    let client = http_client()?;
    let candidates = load_candidates(&client, &args)?;
    for candidate in &candidates {
        if !args.filter_ids.is_empty() && !args.filter_ids.contains(&candidate.id) {
            continue;
        }
        records.push(measure_remote_candidate(&client, candidate, &args)?);
    }

    if let Some(json_path) = &args.json_out {
        let rendered = serde_json::to_string_pretty(&records)
            .map_err(|error| format!("serialize JSON: {error}"))?;
        fs::write(json_path, rendered)
            .map_err(|error| format!("write {}: {error}", json_path.display()))?;
    }
    Ok(())
}

fn load_candidates(
    client: &reqwest::blocking::Client,
    args: &Args,
) -> Result<Vec<CandidateMeta>, String> {
    if let Some(path) = &args.streams_json {
        return load_candidates_from_files(path, args.playlist_json.as_deref());
    }
    if let Some(playlist_id) = &args.playlist_id {
        return fetch_playlist_candidates(client, playlist_id);
    }
    if !args.track_ids.is_empty() {
        return fetch_track_candidates(client, &args.track_ids);
    }
    Ok(Vec::new())
}

fn measure_local_file(path: &Path) -> Result<Value, String> {
    let bytes = fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    let hint = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("flac");
    let sha = sha256_hex(&bytes);
    let report = analyze_encoded(&bytes, hint)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("local");
    let _ = writeln!(
        std::io::stdout().lock(),
        "LOCAL {:<22} {}Hz {}ch {:>6.1}s len={:<9} sha={} {}",
        name,
        report.sample_rate,
        report.channels,
        report.duration_secs,
        bytes.len(),
        &sha[..12],
        format_grid(&report)
    );
    Ok(json!({
        "kind": "local",
        "path": path.display().to_string(),
        "name": name,
        "len": bytes.len(),
        "sha256": sha,
        "analysis": report_to_json(&report),
    }))
}

fn measure_remote_candidate(
    client: &reqwest::blocking::Client,
    candidate: &CandidateMeta,
    args: &Args,
) -> Result<Value, String> {
    let mut record = json!({
        "kind": "zvuk",
        "id": candidate.id,
        "label": candidate.label,
        "declared_duration_secs": candidate.declared_duration_secs,
        "has_flac": candidate.flac_url.is_some(),
        "has_high_mp3": candidate.high_url.is_some(),
        "has_mid_mp3": candidate.mid_url.is_some(),
        "has_hls": candidate.hls_url.is_some(),
    });

    match &candidate.flac_url {
        None => {
            let _ = writeln!(
                std::io::stdout().lock(),
                "{:>10}  INADMISSIBLE(stream.flac=null)  {}",
                candidate.id,
                candidate.label
            );
            record["flac_status"] = json!("inadmissible: stream.flac is null");
        }
        Some(flac_url) => {
            let mp4_path = args.cache_dir.join(format!("{}.mp4", candidate.id));
            let mp4_bytes = fetch_or_cache(client, flac_url, &mp4_path)?;
            let mp4_sha = sha256_hex(&mp4_bytes);
            let flac_bytes = unwrap_mp4_to_flac(&mp4_bytes)?;
            let flac_sha = sha256_hex(&flac_bytes);
            let report = analyze_encoded(&flac_bytes, "flac")?;
            let _ = writeln!(
                std::io::stdout().lock(),
                "{:>10}  FLAC {}Hz {}ch {:>6.1}s  mp4={} flac={}  {}  | {}",
                candidate.id,
                report.sample_rate,
                report.channels,
                report.duration_secs,
                &mp4_sha[..10],
                &flac_sha[..10],
                format_grid(&report),
                candidate.label
            );
            record["flac"] = json!({
                "mp4_len": mp4_bytes.len(),
                "mp4_sha256": mp4_sha,
                "flac_len": flac_bytes.len(),
                "flac_sha256": flac_sha,
                "analysis": report_to_json(&report),
            });

            if args.check_48k {
                let flac_48k = resample_to_flac(&flac_bytes, "flac", 48_000)?;
                let sha_48k = sha256_hex(&flac_48k);
                let report_48k = analyze_encoded(&flac_48k, "flac")?;
                let _ = writeln!(
                    std::io::stdout().lock(),
                    "{:>10}  48kH {}Hz {}ch {:>6.1}s  flac48={} len={}  {}",
                    candidate.id,
                    report_48k.sample_rate,
                    report_48k.channels,
                    report_48k.duration_secs,
                    &sha_48k[..10],
                    flac_48k.len(),
                    format_grid(&report_48k),
                );
                record["flac_48k"] = json!({
                    "flac_len": flac_48k.len(),
                    "flac_sha256": sha_48k,
                    "analysis": report_to_json(&report_48k),
                });
            }
        }
    }

    if args.check_mp3
        && let Some(mp3_url) = &candidate.high_url
    {
        let mp3_path = args.cache_dir.join(format!("{}.mp3", candidate.id));
        let mp3_bytes = fetch_or_cache(client, mp3_url, &mp3_path)?;
        let mp3_sha = sha256_hex(&mp3_bytes);
        let report = analyze_encoded(&mp3_bytes, "mp3")?;
        let _ = writeln!(
            std::io::stdout().lock(),
            "{:>10}  MP3  {}Hz {}ch {:>6.1}s  len={} sha={}  {}",
            candidate.id,
            report.sample_rate,
            report.channels,
            report.duration_secs,
            mp3_bytes.len(),
            &mp3_sha[..10],
            format_grid(&report),
        );
        record["mp3_high"] = json!({
            "len": mp3_bytes.len(),
            "sha256": mp3_sha,
            "analysis": report_to_json(&report),
        });
    }

    if args.check_hls
        && let Some(hls_url) = &candidate.hls_url
    {
        match inspect_hls_topology(client, hls_url) {
            Ok(topology) => {
                print_hls_topology(&candidate.id, &topology);
                record["hls"] = topology_to_json(&topology);
            }
            Err(error) => {
                let _ = writeln!(
                    std::io::stdout().lock(),
                    "{:>10}  HLS  ERROR: {error}",
                    candidate.id
                );
                record["hls_error"] = json!(error);
            }
        }
    }

    Ok(record)
}

fn format_grid(report: &TrackAnalysisReport) -> String {
    let Some(grid) = &report.grid else {
        return "NO_GRID".to_owned();
    };
    let meter = match grid.meter {
        Some((bpb, origin)) => format!("{bpb}/4@{origin}"),
        None => "no-meter".to_owned(),
    };
    let steady = if grid.steady { "STEADY" } else { "UNSTEADY" };
    let b64 = grid
        .beat_64_secs
        .map_or_else(|| "-".to_owned(), |s| format!("{s:.3}s"));
    format!(
        "{:<8} bpm={:>7.3} (reg={:>7.3}) beats={:<4} meter={:<9} strays={:<3} off={:.4}s b64={}",
        steady,
        grid.bpm,
        grid.regressed_bpm,
        grid.beats,
        meter,
        grid.stray_intervals,
        grid.max_off_line_secs,
        b64
    )
}

fn report_to_json(report: &TrackAnalysisReport) -> Value {
    let grid = report.grid.as_ref().map(|g| {
        json!({
            "bpm": g.bpm,
            "regressed_bpm": g.regressed_bpm,
            "beats": g.beats,
            "downbeats": g.downbeats,
            "meter": g.meter.map(|(bpb, origin)| json!({"beats_per_bar": bpb, "origin": origin})),
            "stray_intervals": g.stray_intervals,
            "max_off_line_secs": g.max_off_line_secs,
            "steady": g.steady,
            "beat_64_secs": g.beat_64_secs,
            "beat_96_secs": g.beat_96_secs,
            "beat_128_secs": g.beat_128_secs,
        })
    });
    json!({
        "sample_rate": report.sample_rate,
        "channels": report.channels,
        "duration_secs": report.duration_secs,
        "grid": grid,
    })
}

fn print_hls_topology(id: &str, topology: &LadderTopology) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(
        out,
        "{id:>10}  HLS  {} ({} variants)",
        topology.master_url,
        topology.variants.len()
    );
    for v in &topology.variants {
        let _ = writeln!(
            out,
            "              var {:<24} bw={:<8} codecs={:<16} segs={:<3} target={}s dur={:.2}s tail={:.2}s vod={} map={} keys={}",
            v.uri,
            v.bandwidth,
            v.codecs,
            v.segments,
            v.target_duration_secs,
            v.total_duration_secs,
            v.tail_duration_secs,
            v.has_end_list,
            v.has_map,
            v.key_count
        );
    }
}

fn topology_to_json(topology: &LadderTopology) -> Value {
    let variants: Vec<Value> = topology
        .variants
        .iter()
        .map(|v| {
            json!({
                "uri": v.uri,
                "bandwidth": v.bandwidth,
                "codecs": v.codecs,
                "segments": v.segments,
                "target_duration_secs": v.target_duration_secs,
                "total_duration_secs": v.total_duration_secs,
                "tail_duration_secs": v.tail_duration_secs,
                "has_end_list": v.has_end_list,
                "has_map": v.has_map,
                "key_count": v.key_count,
            })
        })
        .collect();
    json!({
        "master_url": topology.master_url,
        "variants": variants,
    })
}
