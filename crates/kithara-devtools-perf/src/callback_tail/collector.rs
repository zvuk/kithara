use std::{collections::BTreeMap, fmt::Write as _, fs::File, io::Read as _, path::Path};

use anyhow::{Context, Result, bail, ensure};

use super::model::{
    CallbackGeometry, CallbackTailObservation, CallbackTailReport, CollectionLoss,
    CollectionMethod as M, CollectionProvenance, DeviceCounterState, DeviceErrorSummary,
    ExecutionScope as S, GeometryStratum, HeadroomVerdict, InferredSchedulingEvidence,
    PcmCheckStatus, RawProbeEvent, StreamErrorCode, TailDistribution, TailMetrics,
    VerdictReason as R,
};
use crate::consts;

#[derive(Clone, Debug, Default)]
struct StreamState {
    pending: Option<(u64, u64, CallbackGeometry)>,
    last_seq: u64,
    prev_begin: Option<u64>,
    prev_period: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
struct Interval {
    geometry: CallbackGeometry,
    dur: u64,
    period: f64,
    ratio: f64,
    miss: bool,
    subchunks: u64,
}

pub(super) struct CallbackTailCollector {
    max_intervals: usize,
    max_open_streams: usize,
    streams: BTreeMap<u64, StreamState>,
    intervals: Vec<Interval>,
    last_ts: Option<u64>,
    sched: InferredSchedulingEvidence,
    errs: DeviceErrorSummary,
    loss: CollectionLoss,
}

impl CallbackTailCollector {
    pub(super) fn new(max_intervals: usize, max_open_streams: usize) -> Self {
        Self {
            max_intervals,
            max_open_streams,
            streams: BTreeMap::new(),
            intervals: Vec::new(),
            last_ts: None,
            sched: InferredSchedulingEvidence::default(),
            errs: DeviceErrorSummary::default(),
            loss: CollectionLoss::default(),
        }
    }

    pub(super) fn into_observation(
        mut self,
        drops: u64,
        prov: &CollectionProvenance,
    ) -> CallbackTailObservation {
        let open = self
            .streams
            .values()
            .filter(|s| s.pending.is_some())
            .count();
        self.loss.unmatched_begins += u64::try_from(open).unwrap_or(u64::MAX);
        self.loss.recorder_drops = drops;
        let dist = summarize(&self.intervals);
        let verdict = evaluate_verdict(prov, &dist, &self.errs, &self.loss);
        let xrun = "CoreAudio HAL overload alerts only; no xrun counter";
        CallbackTailObservation {
            schema_version: consts::REPORT_SCHEMA_VERSION,
            execution_scope: prov.execution_scope,
            collection_method: prov.collection_method,
            distribution: dist,
            inferred_scheduling: self.sched,
            device_errors: self.errs,
            device_xrun_counter: DeviceCounterState::Unavailable {
                reason: xrun.into(),
            },
            loss: self.loss,
            verdict,
        }
    }

    fn on_begin(&mut self, ts: u64, [id, seq, frames, rate, packed]: [u64; 5]) {
        let sh = consts::CALLBACK_GEOMETRY_CHANNELS_SHIFT;
        let mask = consts::CALLBACK_GEOMETRY_FORMAT_MASK;
        let sr = u32::try_from(rate).unwrap_or(0);
        let ch = u16::try_from((packed >> sh) & mask).unwrap_or(0);
        let fmt = u16::try_from(packed & mask).unwrap_or(0);
        if frames == 0 || sr == 0 || ch == 0 {
            self.loss.geometry_mismatches += 1;
            return;
        }
        if !self.streams.contains_key(&id) && self.streams.len() >= self.max_open_streams {
            self.loss.stream_table_overflows += 1;
            return;
        }
        let s = self.streams.entry(id).or_default();
        if s.pending.is_some() {
            self.loss.unmatched_begins += 1;
        }
        if s.last_seq != 0 && seq != s.last_seq.saturating_add(1) {
            self.loss.sequence_gaps += 1;
        }
        s.last_seq = seq;
        if let (Some(prev), Some(period)) = (s.prev_begin, s.prev_period) {
            self.sched.arrival_samples += 1;
            let delta = ts.saturating_sub(prev);
            if delta > period {
                self.sched.late_arrivals += 1;
                let max = self.sched.max_arrival_lateness_ns;
                self.sched.max_arrival_lateness_ns = max.max(delta - period);
            }
        }
        s.prev_begin = Some(ts);
        let g = CallbackGeometry {
            frames,
            sample_rate: sr,
            channels: ch,
            format_code: fmt,
        };
        s.pending = Some((seq, ts, g));
    }

    fn on_end(&mut self, ts: u64, [id, seq, frames, flags, dropped]: [u64; 5]) {
        let Some(Some((pseq, bts, geom))) = self.streams.get_mut(&id).map(|s| s.pending.take())
        else {
            self.loss.unmatched_ends += 1;
            return;
        };
        if pseq != seq || geom.frames != frames {
            self.loss.geometry_mismatches += 1;
            return;
        }
        let dur = ts.saturating_sub(bts);
        let period = (u64_to_f64(frames) * consts::NANOS_PER_SECOND) / f64::from(geom.sample_rate);
        if let Some(s) = self.streams.get_mut(&id) {
            let ns = u128::from(frames) * consts::NANOS_PER_SECOND_U128;
            s.prev_period =
                Some(u64::try_from(ns / u128::from(geom.sample_rate)).unwrap_or(u64::MAX));
        }
        if (flags & consts::CALLBACK_FLAG_INFERRED_UNDERFLOW) != 0 {
            self.sched.inferred_underflow_count += 1;
        }
        self.sched.inferred_dropped_frames =
            self.sched.inferred_dropped_frames.saturating_add(dropped);
        if self.intervals.len() >= self.max_intervals {
            self.loss.capacity_dropped += 1;
            return;
        }
        let dur_f = u64_to_f64(dur);
        let subchunks = (flags >> consts::CALLBACK_END_SUBCHUNKS_SHIFT).max(1);
        self.intervals.push(Interval {
            geometry: geom,
            dur,
            period,
            ratio: dur_f / period,
            miss: dur_f > period,
            subchunks,
        });
    }

    fn on_error(&mut self, code: u64) {
        self.errs.total += 1;
        let slot = match code {
            x if x == StreamErrorCode::Xrun as u64 => &mut self.errs.xrun_notifications,
            x if x == StreamErrorCode::DeviceNotAvailable as u64 => {
                &mut self.errs.device_not_available
            }
            x if x == StreamErrorCode::StreamInvalidated as u64 => {
                &mut self.errs.stream_invalidated
            }
            x if x == StreamErrorCode::BackendError as u64 => &mut self.errs.backend_error,
            _ => &mut self.errs.other,
        };
        *slot += 1;
    }

    pub(super) fn push(&mut self, ev: RawProbeEvent) {
        if self.last_ts.is_some_and(|p| ev.ts < p) {
            self.loss.clock_regressions += 1;
            return;
        }
        self.last_ts = Some(ev.ts);
        match ev.op {
            consts::OP_OUTPUT_CALLBACK_BEGIN => self.on_begin(ev.ts, ev.args),
            consts::OP_OUTPUT_CALLBACK_END => self.on_end(ev.ts, ev.args),
            consts::OP_OUTPUT_STREAM_ERROR => self.on_error(ev.args[1]),
            _ => {}
        }
    }

    pub(super) fn record_capacity_drop(&mut self, count: u64) {
        self.loss.capacity_dropped = self.loss.capacity_dropped.saturating_add(count);
    }
}

pub(super) fn evaluate_verdict(
    prov: &CollectionProvenance,
    dist: &TailDistribution,
    errs: &DeviceErrorSummary,
    loss: &CollectionLoss,
) -> HeadroomVerdict {
    let empty_ev = prov.producer_enabled && dist.observation_count == 0 && loss.total() == 0;
    let (reason, detail) = if matches!(prov.execution_scope, S::Offline | S::PacedNull) {
        (R::OfflineScopeCannotQualifyHardware, "offline scope".into())
    } else {
        match prov.collection_method {
            M::TracingFallback => (R::TracingFallbackForbidden, "tracing forbidden".into()),
            M::UnsupportedPlatform => (R::UnsupportedPlatform, "needs macOS USDT".into()),
            M::Disabled => (R::NativeCollectionUnavailable, "DTrace unavailable".into()),
            M::NativeUsdtDtrace => evaluate_native(prov, dist, errs, loss, empty_ev),
        }
    };
    HeadroomVerdict {
        status: reason.status(),
        reason,
        detail,
        max_p99_cost_ratio: consts::DEFAULT_MAX_P99_COST_RATIO,
        max_hard_misses: consts::DEFAULT_MAX_HARD_MISSES,
        min_observations: consts::DEFAULT_MIN_OBSERVATIONS,
    }
}

fn evaluate_native(
    prov: &CollectionProvenance,
    dist: &TailDistribution,
    errs: &DeviceErrorSummary,
    loss: &CollectionLoss,
    empty_ev: bool,
) -> (R, String) {
    if let Some(err) = &prov.collector_error {
        return (R::CollectorExecutionFailed, err.clone());
    }
    if !prov.device_available || prov.device.as_deref().is_none_or(|d| d.trim().is_empty()) {
        let detail = if prov.device_available {
            "missing device identity"
        } else {
            "no device"
        };
        return (R::HardwareDeviceUnavailable, detail.into());
    }
    if empty_ev {
        return (R::NoEnabledCallbackRecords, "zero records".into());
    }
    check_limits(prov, dist, errs, loss)
}

fn check_limits(
    prov: &CollectionProvenance,
    dist: &TailDistribution,
    errs: &DeviceErrorSummary,
    loss: &CollectionLoss,
) -> (R, String) {
    let min_obs = consts::DEFAULT_MIN_OBSERVATIONS;
    let total_loss = loss.total();
    let misses = dist.metrics.as_ref().map_or(0, |m| m.hard_misses);
    let p99 = dist.metrics.as_ref().map(|m| m.p99_cost_ratio);
    if total_loss > 0 {
        (R::ObservationIntegrityLoss, format!("loss={total_loss}"))
    } else if prov.pcm_check != PcmCheckStatus::Passed {
        (R::PcmCheckFailed, "PCM check failed".into())
    } else if errs.total > 0 {
        (R::DeviceReportedErrors, format!("errors={}", errs.total))
    } else if misses > consts::DEFAULT_MAX_HARD_MISSES {
        (R::HardDeadlineMiss, format!("hard_misses={misses}"))
    } else if dist.observation_count < min_obs {
        (
            R::InsufficientObservations,
            format!("n={} < {min_obs}", dist.observation_count),
        )
    } else if let Some(r) = p99
        && r.is_finite()
        && r <= consts::DEFAULT_MAX_P99_COST_RATIO
    {
        (
            R::Passed,
            format!("p99={r:.4}, n={}", dist.observation_count),
        )
    } else {
        (R::P99HeadroomExceeded, format!("p99={p99:?}"))
    }
}

fn u64_to_f64(v: u64) -> f64 {
    let [a, b, c, d, e, f, g, h] = v.to_be_bytes();
    let hi = f64::from(u32::from_be_bytes([a, b, c, d])) * consts::TWO_POW_32;
    hi + f64::from(u32::from_be_bytes([e, f, g, h]))
}

fn quantiles<'sample, I>(entries: I) -> TailMetrics
where
    I: Iterator<Item = &'sample Interval> + Clone,
{
    let mut ratios: Vec<f64> = entries.clone().map(|e| e.ratio).collect();
    let mut durs: Vec<u64> = entries.clone().map(|e| e.dur).collect();
    ratios.sort_by(f64::total_cmp);
    durs.sort_unstable();
    let len = ratios.len();
    let idx = |(n, d)| {
        len.saturating_mul(n)
            .div_ceil(d)
            .saturating_sub(1)
            .min(len - 1)
    };
    let (i50, i95, i99) = (
        idx(consts::PERCENTILE_P50),
        idx(consts::PERCENTILE_P95),
        idx(consts::PERCENTILE_P99),
    );
    TailMetrics {
        p50_cost_ratio: ratios[i50],
        p95_cost_ratio: ratios[i95],
        p99_cost_ratio: ratios[i99],
        max_cost_ratio: ratios[len - 1],
        p99_duration_ns: durs[i99],
        max_duration_ns: durs[len - 1],
        hard_misses: u64::try_from(entries.filter(|e| e.miss).count()).unwrap_or(u64::MAX),
    }
}

fn summarize(intervals: &[Interval]) -> TailDistribution {
    if intervals.is_empty() {
        return TailDistribution::default();
    }
    let miss = intervals
        .iter()
        .filter(|e| e.miss)
        .max_by(|l, r| l.ratio.total_cmp(&r.ratio));
    let mut by_geom: BTreeMap<CallbackGeometry, Vec<&Interval>> = BTreeMap::new();
    for e in intervals {
        by_geom.entry(e.geometry).or_default().push(e);
    }
    let strata = by_geom
        .into_iter()
        .map(|(g, grp)| {
            let name = *consts::FORMAT_NAMES
                .get(usize::from(g.format_code))
                .unwrap_or(&"unknown");
            GeometryStratum {
                geometry: g,
                format: name.into(),
                count: u64::try_from(grp.len()).unwrap_or(u64::MAX),
                period_ns: grp[0].period,
                max_subchunks: grp.iter().map(|e| e.subchunks).max().unwrap_or(1),
                metrics: quantiles(grp.iter().copied()),
            }
        })
        .collect();
    TailDistribution {
        observation_count: u64::try_from(intervals.len()).unwrap_or(u64::MAX),
        metrics: Some(quantiles(intervals.iter())),
        max_missed_callback_ns: miss.map(|e| e.dur),
        max_missed_period_ns: miss.map(|e| e.period),
        strata,
    }
}

pub(super) fn render_markdown(r: &CallbackTailReport) -> String {
    let (p, o) = (&r.provenance, &r.observation);
    let m = &o.distribution.metrics;
    let p99 = m.as_ref().map(|x| x.p99_cost_ratio);
    let hm = m.as_ref().map_or(0, |x| x.hard_misses);
    let (v, n, loss, errs) = (
        &o.verdict,
        o.distribution.observation_count,
        o.loss.total(),
        o.device_errors.total,
    );
    let device = p.device.as_deref().unwrap_or("unknown");
    let DeviceCounterState::Unavailable { reason: xrun } = &o.device_xrun_counter;
    let s = &o.inferred_scheduling;
    let mut out = format!(
        "# Audio Callback Tails ({})\n\
         - Verdict: `{:?}` (`{:?}`): {}\n\
         - Target: `{}` (dirty={}) `{}` | {:?} | {:?} | PCM={:?}\n\
         - Device: `{device}` (available={}, backend=`{}`)\n\
         - Workload: `{}` ({}, {}ms, bin=`{}`)\n\
         - Build: `{}` `{}` features=`{}`\n\
         - Topology: {}; session=`{}`; separate={}\n\
         - Overhead: `{}` (trap_cost={}, off_rt_registration={}, tracing_fallback={}, rtsan_permit={})\n\
         - Tail: n={n}, p99={p99:?}, hard_misses={hm}, loss={loss}, errs={errs}\n\
         - Scheduling: arrivals={}, late={}, max_lateness_ns={}, inferred_underflow={}, inferred_dropped_frames={}\n\
         - Device Xrun Counter: unavailable ({xrun})\n",
        r.attempt_id,
        v.status,
        v.reason,
        v.detail,
        p.commit,
        p.dirty,
        p.host_target,
        p.execution_scope,
        p.collection_method,
        p.pcm_check,
        p.device_available,
        p.backend,
        p.workload.profile,
        p.workload.scenario,
        p.workload.duration_ms,
        p.workload.probe_binary,
        p.build.profile,
        p.build.package,
        p.build.features.join(","),
        p.topology.callback_scope,
        p.topology.session_thread,
        p.topology.separate_scopes.join(", "),
        p.instrumentation_overhead.mechanism,
        p.instrumentation_overhead.includes_probe_trap_cost,
        p.instrumentation_overhead.off_rt_registration,
        p.instrumentation_overhead.tracing_fallback,
        p.instrumentation_overhead.rtsan_permit_masking,
        s.arrival_samples,
        s.late_arrivals,
        s.max_arrival_lateness_ns,
        s.inferred_underflow_count,
        s.inferred_dropped_frames,
    );
    if let Some(pcm) = r.pcm_evidence {
        let _ = writeln!(
            out,
            "- PCM: rate={}, frames={}, peak={:.6}, non_finite={}, clipped={}",
            pcm.sample_rate, pcm.frames, pcm.peak, pcm.non_finite, pcm.clipped
        );
    }
    if !o.distribution.strata.is_empty() {
        let summary: Vec<String> = o
            .distribution
            .strata
            .iter()
            .map(|st| {
                format!(
                    "{}f/{}Hz/{}ch/{}:n={},p99={:.4},subchunks={}",
                    st.geometry.frames,
                    st.geometry.sample_rate,
                    st.geometry.channels,
                    st.format,
                    st.count,
                    st.metrics.p99_cost_ratio,
                    st.max_subchunks
                )
            })
            .collect();
        let _ = writeln!(out, "- Strata: {}", summary.join("; "));
    }
    let _ = write!(
        out,
        "- Scope: {}\n- Unqualified: {}\n",
        p.scope_note,
        p.unqualified_scopes.join(", ")
    );
    out
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ControlCase {
    FixedFrames,
    VariableFrames,
    FirstDeadlineMiss,
    RecorderLoss,
}

pub(super) fn run_control_batch(dur: u64, case: ControlCase) -> CallbackTailObservation {
    let var = case == ControlCase::VariableFrames;
    let mut c = CallbackTailCollector::new(
        consts::DEFAULT_MAX_INTERVALS,
        consts::DEFAULT_MAX_OPEN_STREAMS,
    );
    let g = (consts::CONTROL_CHANNELS << consts::CALLBACK_GEOMETRY_CHANNELS_SHIFT)
        | consts::CONTROL_FORMAT_CODE;
    let sub = consts::CONTROL_SUBCHUNKS << consts::CALLBACK_END_SUBCHUNKS_SHIFT;
    let (b, e) = (
        consts::OP_OUTPUT_CALLBACK_BEGIN,
        consts::OP_OUTPUT_CALLBACK_END,
    );
    for seq in 1..=consts::DEFAULT_MIN_OBSERVATIONS {
        let ts = seq * consts::CONTROL_STEP_NS;
        let frames = if var && seq % consts::CONTROL_SMALL_STRIDE == 0 {
            consts::CONTROL_SMALL_FRAMES
        } else if var && seq % consts::CONTROL_VAR_STRIDE == 0 {
            consts::CONTROL_VAR_FRAMES
        } else {
            consts::CONTROL_FRAMES
        };
        let end_ts = ts
            + if case == ControlCase::FirstDeadlineMiss && seq == 1 {
                consts::CONTROL_MISS_NS
            } else {
                dur
            };
        c.push(RawProbeEvent {
            ts,
            op: b,
            args: [1, seq, frames, consts::CONTROL_RATE, g],
        });
        c.push(RawProbeEvent {
            ts: end_ts,
            op: e,
            args: [1, seq, frames, sub, 0],
        });
    }
    let drops = if case == ControlCase::RecorderLoss {
        consts::CONTROL_RECORDER_DROPS
    } else {
        0
    };
    c.into_observation(drops, &CollectionProvenance::control())
}

pub(super) fn run_verdict_controls() -> Result<usize> {
    for (dur, case, exp) in [
        (
            consts::CONTROL_FAST_NS,
            ControlCase::VariableFrames,
            R::Passed,
        ),
        (
            consts::CONTROL_LATE_NS,
            ControlCase::FixedFrames,
            R::P99HeadroomExceeded,
        ),
        (
            consts::CONTROL_FAST_NS,
            ControlCase::FirstDeadlineMiss,
            R::HardDeadlineMiss,
        ),
        (
            consts::CONTROL_FAST_NS,
            ControlCase::RecorderLoss,
            R::ObservationIntegrityLoss,
        ),
    ] {
        let got = run_control_batch(dur, case).verdict.reason;
        ensure!(got == exp, "expected {exp:?}, got {got:?}");
    }
    let ok = run_control_batch(consts::CONTROL_FAST_NS, ControlCase::VariableFrames);
    let (mut tp, mut op) = (
        CollectionProvenance::control(),
        CollectionProvenance::control(),
    );
    tp.collection_method = M::TracingFallback;
    op.execution_scope = S::Offline;
    for (pr, exp) in [
        (tp, R::TracingFallbackForbidden),
        (op, R::OfflineScopeCannotQualifyHardware),
    ] {
        let got = evaluate_verdict(&pr, &ok.distribution, &ok.device_errors, &ok.loss).reason;
        ensure!(got == exp, "expected {exp:?}, got {got:?}");
    }
    Ok(consts::CONTROL_VERDICT_COUNT)
}

pub(super) fn dtrace_script() -> String {
    let (b, e, err, pfx) = (
        consts::OP_OUTPUT_CALLBACK_BEGIN,
        consts::OP_OUTPUT_CALLBACK_END,
        consts::OP_OUTPUT_STREAM_ERROR,
        consts::DTRACE_PREFIX,
    );
    let f = "(unsigned long long)";
    format!(
        "kithara$target:::probe_5 /arg0 == {b} || arg0 == {e} || arg0 == {err}/ {{ printf(\"{pfx} %llu %llu %llu %llu %llu %llu %llu\\n\", {f}timestamp, {f}arg0, {f}arg1, {f}arg2, {f}arg3, {f}arg4, {f}arg5); }}"
    )
}

/// Escapes one `dtrace -c` word (`dtrace` splits without a shell).
pub(super) fn dtrace_word(word: &str) -> String {
    let mut escaped = String::with_capacity(word.len());
    for ch in word.chars() {
        if matches!(ch, '\\' | ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

pub(super) fn dtrace_recorder_error(diagnostics: &str) -> Option<&'static str> {
    diagnostics.lines().find_map(|line| {
        if line.split_whitespace().next() != Some("dtrace:") {
            return None;
        }
        consts::DTRACE_RECORDER_ERRORS
            .iter()
            .copied()
            .find(|marker| line.contains(*marker))
    })
}

pub(super) fn read_bounded_event_log(path: &Path, max_bytes: u64) -> Result<(String, bool)> {
    let file = File::open(path)?;
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > max_bytes {
        return Ok((String::new(), true));
    }
    let text = String::from_utf8(buf).context("decode dtrace event log as UTF-8")?;
    Ok((text, false))
}

pub(super) fn read_event_log_bounded(path: &Path, max_bytes: u64) -> Result<String> {
    let (text, overflow) = read_bounded_event_log(path, max_bytes)
        .with_context(|| format!("read event log {}", path.display()))?;
    ensure!(
        !overflow,
        "event log {} exceeded {max_bytes}-byte bound",
        path.display()
    );
    Ok(text)
}

pub(super) fn parse_dtrace_events_bounded(
    log: &str,
    max_events: usize,
) -> Result<(Vec<RawProbeEvent>, u64)> {
    let mut rows = Vec::new();
    let mut overflow: u64 = 0;
    for line in log.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let event = parse_dtrace_line(line)?.context("unexpected line in the event log")?;
        if rows.len() < max_events {
            rows.push(event);
        } else {
            overflow = overflow.saturating_add(1);
        }
    }
    rows.sort_by_key(|event| event.ts);
    Ok((rows, overflow))
}

pub(super) fn parse_dtrace_events(log: &str) -> Result<Vec<RawProbeEvent>> {
    let (rows, overflow) = parse_dtrace_events_bounded(log, consts::MAX_PARSED_EVENTS)?;
    ensure!(
        overflow == 0,
        "event log exceeded capacity limit of {} events ({overflow} dropped)",
        consts::MAX_PARSED_EVENTS
    );
    Ok(rows)
}

/// Require the expected count of complete intervals without loss.
/// Only a zero-count control accepts an empty log.
pub(super) fn verify_event_log(log: &str, diagnostics: &str, expected: u64) -> Result<()> {
    if let Some(marker) = dtrace_recorder_error(diagnostics) {
        bail!("dtrace reported a recorder error: {marker}");
    }
    if expected == 0 {
        ensure!(log.trim().is_empty(), "expected an empty event log");
    }
    let mut collector = CallbackTailCollector::new(
        consts::DEFAULT_MAX_INTERVALS,
        consts::DEFAULT_MAX_OPEN_STREAMS,
    );
    for event in parse_dtrace_events(log)? {
        collector.push(event);
    }
    let observation = collector.into_observation(
        parse_dtrace_drops(diagnostics),
        &CollectionProvenance::control(),
    );
    let (count, loss) = (
        observation.distribution.observation_count,
        observation.loss.total(),
    );
    ensure!(
        count == expected && loss == 0,
        "expected {expected} complete callback intervals with no loss, got {count} (loss={loss})"
    );
    Ok(())
}

pub(super) fn parse_dtrace_line(line: &str) -> Result<Option<RawProbeEvent>> {
    let Some(rest) = line.trim().strip_prefix(consts::DTRACE_PREFIX) else {
        return Ok(None);
    };
    let parsed: Result<Vec<u64>> = rest
        .split_whitespace()
        .map(|t| t.parse().with_context(|| format!("parse `{t}`")))
        .collect();
    let vals = parsed?;
    let [ts, op, a0, a1, a2, a3, a4] = vals.as_slice() else {
        bail!(
            "expected {} fields, got {}",
            consts::DTRACE_FIELD_COUNT,
            vals.len()
        );
    };
    Ok(Some(RawProbeEvent {
        ts: *ts,
        op: *op,
        args: [*a0, *a1, *a2, *a3, *a4],
    }))
}

pub(super) fn parse_dtrace_drops(log: &str) -> u64 {
    log.lines()
        .filter_map(|l| {
            let mut tok = l.split_whitespace();
            let has_drop = tok.next() == Some("dtrace:")
                && l.split_whitespace().any(|w| matches!(w, "drop" | "drops"));
            has_drop.then_some(())?;
            let count: u64 = tok.next()?.parse().ok()?;
            Some(count)
        })
        .sum()
}
