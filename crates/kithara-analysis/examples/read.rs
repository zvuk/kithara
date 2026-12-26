use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write},
    ops::Range,
};

use anyhow::{Context, Result, bail};
use kithara_analysis::{LocalPeakRms, TrackAnalysis, WeightedPower};

fn main() -> Result<()> {
    let args: Vec<OsString> = env::args_os().collect();
    let [_, path, start, end] = args.as_slice() else {
        bail!("usage: read <analysis-document> <source-start-seconds> <source-end-seconds>");
    };
    let seconds = range(start, end)?;
    let bytes = fs::read(path)?;
    let analysis = TrackAnalysis::try_from(bytes.as_slice())?;
    report(&analysis, seconds)?;
    Ok(())
}

fn range(start: &OsStr, end: &OsStr) -> Result<Range<f64>> {
    let start = start
        .to_str()
        .context("start is not UTF-8")?
        .parse::<f64>()?;
    let end = end.to_str().context("end is not UTF-8")?.parse::<f64>()?;
    if !start.is_finite() || !end.is_finite() || start < 0.0 || start >= end {
        bail!("source seconds must form a finite, nonnegative, increasing range");
    }
    Ok(start..end)
}

fn report(analysis: &TrackAnalysis, seconds: Range<f64>) -> io::Result<()> {
    let mut out = io::stdout().lock();
    if let Some(local) = analysis.local_peak_rms() {
        report_local(&mut out, local)?;
    }
    if let Some(weighted) = analysis.weighted_loudness() {
        for prepared in weighted.bars() {
            writeln!(
                out,
                "prepared K bar {:?}: {:?}",
                prepared.range(),
                weighted
                    .bar(prepared.range(), weighted.revision())
                    .and_then(WeightedPower::power)
            )?;
        }
    }
    let Some(energy) = analysis.energy() else {
        return writeln!(out, "document has no energy map");
    };
    writeln!(
        out,
        "covered source-range profile seconds={seconds:?} dbfs={:?}",
        energy.mean_db_in_range(seconds.clone())
    )?;
    match (analysis.grid(), analysis.media_origin()) {
        (Some(grid), Some(origin)) => {
            for (bar, dbfs) in energy.energy_per_bar(grid, origin).iter().enumerate() {
                writeln!(
                    out,
                    "listed media-time bar profile listed_bar_index={bar} dbfs={dbfs:?}"
                )?;
            }
        }
        (None, _) => writeln!(out, "bar profiles unavailable: document has no grid")?,
        (_, None) => writeln!(
            out,
            "bar profiles unavailable: document has no media origin"
        )?,
    }
    Ok(())
}

fn report_local<W: Write>(out: &mut W, local: &LocalPeakRms) -> io::Result<()> {
    writeln!(
        out,
        "local profile={} rate={} measured_processed_frames={}/{}",
        local.profile(),
        local.processed_sample_rate(),
        local.measured_frames(),
        local.processed_frames()
    )?;
    for block in local.blocks() {
        writeln!(
            out,
            "local processed={:?} source={:?} peak_dbfs={:?} rms_dbfs={:?}",
            block.range(),
            local.source_range(block.range()),
            block.peak_dbfs(),
            block.rms_dbfs()
        )?;
    }
    Ok(())
}
