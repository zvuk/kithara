pub(crate) fn sample_observation_json() -> serde_json::Value {
    serde_json::to_value(super::collector::run_control_batch(
        crate::consts::CONTROL_FAST_NS,
        false,
        0,
        false,
    ))
    .expect("sample")
}

mod callback_tail_verdict_controls {
    use std::fs;

    use tempfile::tempdir;

    use crate::{
        callback_tail::{
            collector::{
                CallbackTailCollector, dtrace_script, evaluate_verdict, parse_dtrace_drops,
                parse_dtrace_line, run_control_batch, run_verdict_controls,
            },
            model::{
                CallbackTailReport, CollectionLoss, CollectionMethod as M, CollectionProvenance,
                ExecutionScope as S, PcmCheckStatus, RawProbeEvent, StreamErrorCode,
                TailDistribution, VerdictReason as R, VerdictStatus,
            },
            profile::persist_report,
        },
        consts,
    };

    fn geom(ch: u64, fmt: u16) -> u64 {
        (ch << consts::CALLBACK_GEOMETRY_CHANNELS_SHIFT) | u64::from(fmt)
    }
    fn ev(ts: u64, op: u64, args: [u64; 5]) -> RawProbeEvent {
        RawProbeEvent { ts, op, args }
    }

    #[test]
    fn headroom_integrity_scheduling_and_gate_controls() {
        let ok = run_control_batch(consts::CONTROL_FAST_NS, false, 0, true);
        let s0 = &ok.distribution.strata[0];
        assert_eq!(ok.verdict.status, VerdictStatus::Pass);
        assert_eq!(
            (
                ok.distribution.strata.len(),
                s0.format.as_str(),
                s0.max_subchunks
            ),
            (3, "i16", 4)
        );
        let late = run_control_batch(consts::CONTROL_LATE_NS, false, 0, false);
        assert_eq!(late.verdict.reason, R::P99HeadroomExceeded);
        let miss = run_control_batch(200_000, true, 0, false);
        assert_eq!(miss.verdict.reason, R::HardDeadlineMiss);
        assert_eq!(
            miss.distribution.metrics.as_ref().expect("m").hard_misses,
            1
        );
        assert_eq!(run_verdict_controls().expect("CLI controls pass"), 6);

        let (d, empty) = (&ok.distribution, TailDistribution::default());
        let check = |p: &CollectionProvenance, dist: &TailDistribution, exp: R| {
            let v = evaluate_verdict(p, dist, &ok.device_errors, &CollectionLoss::default());
            assert_eq!((v.status, v.reason), (exp.status(), exp));
        };
        let mut p = CollectionProvenance::control();
        p.collection_method = M::TracingFallback;
        check(&p, d, R::TracingFallbackForbidden);
        for sc in [S::Offline, S::PacedNull] {
            let mut o = CollectionProvenance::control();
            o.execution_scope = sc;
            check(&o, d, R::OfflineScopeCannotQualifyHardware);
        }
        for (m, exp) in [
            (M::UnsupportedPlatform, R::UnsupportedPlatform),
            (M::Disabled, R::NativeCollectionUnavailable),
        ] {
            let mut u = CollectionProvenance::control();
            u.collection_method = m;
            check(&u, &empty, exp);
        }
        p = CollectionProvenance::control();
        p.device_available = false;
        check(&p, &empty, R::HardwareDeviceUnavailable);
        check(
            &CollectionProvenance::control(),
            &empty,
            R::NoEnabledCallbackRecords,
        );
        p = CollectionProvenance::control();
        p.pcm_check = PcmCheckStatus::Failed;
        check(&p, d, R::PcmCheckFailed);

        let mut c = CallbackTailCollector::new(2, 1);
        let (b, e, err) = (
            consts::OP_OUTPUT_CALLBACK_BEGIN,
            consts::OP_OUTPUT_CALLBACK_END,
            consts::OP_OUTPUT_STREAM_ERROR,
        );
        let (sub, g) = (1_u64 << consts::CALLBACK_END_SUBCHUNKS_SHIFT, geom(2, 1));
        for &(ts, op, args) in &[
            (1_000_000, b, [1, 1, 512, 48_000, g]),
            (1_100_000, e, [1, 1, 512, sub, 0]),
            (25_000_000, b, [1, 3, 512, 48_000, g]),
            (25_100_000, e, [1, 3, 512, sub | 1, 9]),
            (35_000_000, b, [1, 4, 512, 48_000, g]),
            (35_100_000, e, [1, 4, 512, sub, 0]),
            (20_000_000, b, [1, 5, 512, 48_000, g]),
            (41_000_000, b, [2, 1, 512, 48_000, g]),
            (42_000_000, e, [99, 1, 512, 0, 0]),
            (43_000_000, b, [1, 6, 0, 48_000, g]),
            (44_000_000, err, [1, StreamErrorCode::Xrun as u64, 0, 0, 0]),
        ] {
            c.push(ev(ts, op, args));
        }
        let cp = CollectionProvenance::control();
        let s = c.into_observation(3, &cp);
        let (l, sc) = (&s.loss, &s.inferred_scheduling);
        assert_eq!((l.total(), l.recorder_drops, sc.late_arrivals), (9, 3, 1));
        assert_eq!(
            (sc.inferred_underflow_count, sc.inferred_dropped_frames),
            (1, 9)
        );
        assert_eq!(
            (l.sequence_gaps, l.capacity_dropped, l.clock_regressions),
            (1, 1, 1)
        );
        assert_eq!(
            (
                l.stream_table_overflows,
                l.unmatched_ends,
                l.geometry_mismatches
            ),
            (1, 1, 1)
        );
        assert_eq!(s.device_errors.xrun_notifications, 1);
        let dev = evaluate_verdict(
            &cp,
            &s.distribution,
            &s.device_errors,
            &CollectionLoss::default(),
        );
        assert_eq!(
            (s.verdict.reason, dev.reason),
            (R::ObservationIntegrityLoss, R::DeviceReportedErrors)
        );
        assert_eq!(
            serde_json::to_value(&s.device_xrun_counter).expect("json")["state"],
            "unavailable"
        );

        let mut open = CallbackTailCollector::new(8, 2);
        open.push(ev(1_000, b, [1, 1, 512, 48_000, g]));
        assert_eq!(open.into_observation(0, &cp).loss.unmatched_begins, 1);

        assert!(dtrace_script().contains("kithara$target:::probe_5"));
        let line = format!("{} 1000 {b} 1 2 512 48000 131073", consts::DTRACE_PREFIX);
        assert_eq!(
            parse_dtrace_line(&line).expect("ok").expect("ev").args[2],
            512
        );
        assert!(
            parse_dtrace_line("ignore").expect("ok").is_none()
                && parse_dtrace_line("KTH_CB 1").is_err()
        );
        assert_eq!(
            parse_dtrace_drops("dtrace: 4 drops on CPU 0\ndtrace: 2 dynamic drops\n"),
            6
        );

        let dir = tempdir().expect("tempdir");
        for idx in 1..=2 {
            let r = CallbackTailReport {
                attempt_id: format!("attempt-{idx}"),
                started_unix_ms: idx,
                finished_unix_ms: idx + 1,
                provenance: cp.clone(),
                collector_diagnostics: vec![],
                observation: ok.clone(),
            };
            persist_report(dir.path(), &dir.path().join(format!("attempt-{idx}")), &r).expect("ok");
        }
        assert!(
            dir.path().join("attempt-1/report.json").is_file()
                && dir.path().join("attempt-2/report.md").is_file()
        );
        let ledger = fs::read_to_string(dir.path().join("attempts.jsonl")).expect("l");
        assert_eq!(ledger.lines().count(), 2);
    }
}
