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
    use std::{
        ffi::OsString,
        fs,
        path::Path,
        thread,
        time::{Duration, Instant},
    };

    use tempfile::tempdir;

    use crate::{
        callback_tail::{
            collector::{
                CallbackTailCollector, dtrace_script, evaluate_verdict, parse_dtrace_drops,
                parse_dtrace_line, run_control_batch, run_verdict_controls, verify_event_log,
            },
            model::{
                CallbackTailReport, CollectionLoss, CollectionMethod as M, CollectionProvenance,
                ExecutionScope as S, PcmCheckStatus, RawProbeEvent, StreamErrorCode,
                TailDistribution, VerdictReason as R, VerdictStatus,
            },
            profile::{
                CollectorStatus, ProbeReceipt, SupervisedRunner, apply_collector_outcome,
                parse_probe_executable, persist_report, remaining_budget,
            },
            rtsan::{
                Backend, EnabledRecords, aborted_on_allocation, allocation_violation,
                dtrace_command, dtrace_word, executed_pass, parse_lib_test_executable,
                read_event_log, recorder_error, staged_library_name, verify_enabled_records,
            },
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

    #[test]
    fn collector_timeout_and_unexpected_exit_fail_even_with_valid_samples() {
        let ok = run_control_batch(consts::CONTROL_FAST_NS, false, 0, true);
        let ok_receipt = Some(ProbeReceipt {
            device_available: true,
            pcm_ok: true,
        });

        for status in [CollectorStatus::TimedOut, CollectorStatus::NonZero(Some(1))] {
            let (mut prov, mut diags) = (CollectionProvenance::control(), Vec::new());
            apply_collector_outcome(status, ok_receipt, &mut prov, &mut diags);
            assert!(prov.collector_error.is_some());
            assert!(!diags.is_empty());
            let v = evaluate_verdict(
                &prov,
                &ok.distribution,
                &ok.device_errors,
                &CollectionLoss::default(),
            );
            assert_eq!(
                (v.status, v.reason),
                (VerdictStatus::Fail, R::CollectorExecutionFailed)
            );
        }

        let (mut unavail_p, mut diags) = (CollectionProvenance::control(), Vec::new());
        unavail_p.device_available = false;
        unavail_p.pcm_check = PcmCheckStatus::NotRun;
        apply_collector_outcome(
            CollectorStatus::NonZero(Some(consts::PROBE_EXIT_UNAVAILABLE)),
            Some(ProbeReceipt {
                device_available: false,
                pcm_ok: false,
            }),
            &mut unavail_p,
            &mut diags,
        );
        assert!(unavail_p.collector_error.is_none());
        let uv = evaluate_verdict(
            &unavail_p,
            &TailDistribution::default(),
            &ok.device_errors,
            &CollectionLoss::default(),
        );
        assert_eq!(
            (uv.status, uv.reason),
            (VerdictStatus::Unavailable, R::HardwareDeviceUnavailable)
        );

        let (mut clean_p, mut clean_diags) = (CollectionProvenance::control(), Vec::new());
        apply_collector_outcome(
            CollectorStatus::Clean,
            ok_receipt,
            &mut clean_p,
            &mut clean_diags,
        );
        assert!(clean_p.collector_error.is_none());
        assert_eq!(
            evaluate_verdict(
                &clean_p,
                &ok.distribution,
                &ok.device_errors,
                &CollectionLoss::default(),
            )
            .reason,
            R::Passed
        );
    }

    #[test]
    fn parse_probe_executable_reads_custom_target_artifact_and_rejects_invalid() {
        let artifact = |name: &str, kind: &str, test: bool, exe: Option<&str>| {
            serde_json::json!({
                "reason": "compiler-artifact",
                "package_id": "path+file:///repo/tests#kithara-integration-tests@0.1.0",
                "manifest_path": "/repo/tests/Cargo.toml",
                "features": ["all", "usdt"],
                "fresh": true,
                "filenames": [],
                "executable": exe,
                "target": {
                    "kind": [kind],
                    "crate_types": ["bin"],
                    "name": name,
                    "src_path": "/repo/tests/bin/callback_tail_probe.rs",
                    "edition": "2024",
                    "doc": false,
                    "doctest": false,
                    "test": test
                },
                "profile": {
                    "opt_level": "3",
                    "debuginfo": 0,
                    "debug_assertions": false,
                    "overflow_checks": false,
                    "test": test
                }
            })
        };
        let lib = artifact("kithara_host", "lib", false, None);
        let test_bin = artifact(
            consts::PROBE_BIN_NAME,
            "bin",
            true,
            Some("/target/debug/test_probe"),
        );
        let custom_exe = "/custom/target/aarch64-apple-darwin/release/callback_tail_probe";
        let release_bin = artifact(consts::PROBE_BIN_NAME, "bin", false, Some(custom_exe));
        let jsonl = format!("{lib}\n{test_bin}\n{release_bin}\n");
        let parsed = parse_probe_executable(jsonl.as_bytes()).expect("probe executable");
        assert_eq!(parsed.to_string_lossy(), custom_exe);

        assert!(parse_probe_executable(format!("{lib}\n{test_bin}\n").as_bytes()).is_err());
        assert!(
            parse_probe_executable(format!("{release_bin}\n{release_bin}\n").as_bytes()).is_err()
        );
    }

    #[test]
    fn supervised_runner_enforces_remaining_deadline() {
        assert!(remaining_budget(Instant::now(), "step").is_err());

        #[cfg(unix)]
        {
            let dir = tempdir().expect("tempdir");
            let runner = SupervisedRunner {
                root: dir.path(),
                log_dir: dir.path(),
                deadline: Instant::now() + Duration::from_millis(40),
            };
            let started = Instant::now();
            let err = runner
                .run_checked("sleep", "sh", &["-c", "sleep 5"])
                .expect_err("sleeping subprocess must time out");
            assert!(err.to_string().contains("timed out"), "{err:#}");
            assert!(started.elapsed() < Duration::from_secs(2));
        }
    }

    #[test]
    fn persist_report_serializes_concurrent_writes_and_rejects_symlinks() {
        let dir = tempdir().expect("tempdir");
        let out = dir.path().join("out");
        fs::create_dir(&out).expect("create out");
        let ok = run_control_batch(consts::CONTROL_FAST_NS, false, 0, true);
        let cp = CollectionProvenance::control();

        let handles: Vec<_> = (1_u64..=6)
            .map(|idx| {
                let out = out.clone();
                let ok = ok.clone();
                let cp = cp.clone();
                thread::spawn(move || {
                    let id = format!("attempt-{idx}");
                    let attempt_dir = out.join(&id);
                    fs::create_dir_all(&attempt_dir).expect("attempt dir");
                    let report = CallbackTailReport {
                        attempt_id: id,
                        started_unix_ms: idx,
                        finished_unix_ms: idx + 1,
                        provenance: cp,
                        collector_diagnostics: vec![],
                        observation: ok,
                    };
                    persist_report(&out, &attempt_dir, &report).expect("persist");
                })
            })
            .collect();
        for h in handles {
            h.join().expect("join");
        }

        let ledger = fs::read_to_string(out.join("attempts.jsonl")).expect("ledger");
        let mut ids: Vec<String> = ledger
            .lines()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line).expect("valid json line")["attempt_id"]
                    .as_str()
                    .expect("attempt_id str")
                    .to_owned()
            })
            .collect();
        ids.sort();
        assert_eq!(
            ids,
            vec![
                "attempt-1",
                "attempt-2",
                "attempt-3",
                "attempt-4",
                "attempt-5",
                "attempt-6",
            ]
        );
        let latest_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(out.join("report.json")).expect("json"))
                .expect("parse latest");
        let latest_id = latest_json["attempt_id"].as_str().expect("latest id");
        let latest_md = fs::read_to_string(out.join("report.md")).expect("md");
        assert!(latest_md.contains(latest_id));
        for entry in fs::read_dir(&out).expect("read_dir") {
            let name = entry.expect("entry").file_name();
            assert!(!name.to_string_lossy().starts_with(".tmp"));
        }

        #[cfg(unix)]
        {
            let victim = dir.path().join("victim.json");
            fs::write(&victim, "keep").expect("victim");
            let sym_out = dir.path().join("sym-out");
            fs::create_dir(&sym_out).expect("sym_out");
            let attempt = sym_out.join("attempt-1");
            fs::create_dir(&attempt).expect("attempt");
            std::os::unix::fs::symlink(&victim, sym_out.join("report.json")).expect("symlink");
            let r = CallbackTailReport {
                attempt_id: "attempt-1".into(),
                started_unix_ms: 1,
                finished_unix_ms: 2,
                provenance: cp,
                collector_diagnostics: vec![],
                observation: ok,
            };
            assert!(persist_report(&sym_out, &attempt, &r).is_err());
            assert_eq!(fs::read_to_string(&victim).expect("victim read"), "keep");
        }
    }

    fn log_line(ts: u64, op: u64, args: [u64; 5]) -> String {
        let [a1, a2, a3, a4, a5] = args;
        format!(
            "{} {ts} {op} {a1} {a2} {a3} {a4} {a5}\n",
            consts::DTRACE_PREFIX
        )
    }

    #[test]
    fn enabled_record_log_requires_exact_complete_intervals() {
        let (b, e) = (
            consts::OP_OUTPUT_CALLBACK_BEGIN,
            consts::OP_OUTPUT_CALLBACK_END,
        );
        let (sub, g) = (1_u64 << consts::CALLBACK_END_SUBCHUNKS_SHIFT, geom(2, 1));
        let mut complete = String::new();
        for seq in 1..=3_u64 {
            let ts = seq * 1_000_000;
            complete += &log_line(ts, b, [7, seq, 512, 48_000, g]);
            complete += &log_line(ts + 100_000, e, [7, seq, 512, sub, 0]);
        }
        assert!(verify_event_log(&complete, "", 3).is_ok());
        assert!(verify_event_log(&complete, "", 4).is_err());
        assert!(verify_event_log("", "", 3).is_err());
        let missing_end = complete.lines().take(5).collect::<Vec<_>>().join("\n");
        assert!(verify_event_log(&missing_end, "", 3).is_err());
        assert!(verify_event_log("KTH_CB 1 2", "", 1).is_err());
        let drops = "dtrace: 4 drops on CPU 0\n";
        assert_eq!(parse_dtrace_drops(drops), 4);
        assert!(verify_event_log(&complete, drops, 3).is_err());
    }

    #[test]
    fn lib_test_executable_is_read_from_cargo_json() {
        let artifact = |name: &str, kind: &str, test: bool, exe: Option<&str>| {
            serde_json::json!({
                "reason": "compiler-artifact",
                "package_id": "path+file:///repo/crates/kithara-host#kithara-host@0.1.0",
                "manifest_path": "/repo/crates/kithara-host/Cargo.toml",
                "features": ["usdt"],
                "fresh": true,
                "filenames": [],
                "executable": exe,
                "target": {
                    "kind": [kind],
                    "crate_types": [kind],
                    "name": name,
                    "src_path": "/repo/crates/kithara-host/src/lib.rs",
                    "edition": "2024",
                    "doc": true,
                    "doctest": true,
                    "test": test
                },
                "profile": {
                    "opt_level": "0",
                    "debuginfo": 2,
                    "debug_assertions": true,
                    "overflow_checks": true,
                    "test": test
                }
            })
        };
        let lib = artifact("kithara_host", "lib", false, None);
        let other = artifact("kithara_other", "lib", true, Some("/target/debug/other"));
        let bin = artifact("kithara_host", "bin", true, Some("/target/debug/bin"));
        let test_bin = artifact(
            "kithara_host",
            "lib",
            true,
            Some("/target/debug/kithara_host-abc"),
        );
        let jsonl = format!("{lib}\n{other}\n{bin}\n{test_bin}\n");
        assert_eq!(
            parse_lib_test_executable(jsonl.as_bytes(), "kithara_host")
                .expect("test executable")
                .to_string_lossy(),
            "/target/debug/kithara_host-abc"
        );
        assert!(
            parse_lib_test_executable(
                format!("{lib}\n{other}\n{bin}\n").as_bytes(),
                "kithara_host"
            )
            .is_err()
        );
        assert!(
            parse_lib_test_executable(
                format!("{test_bin}\n{test_bin}\n").as_bytes(),
                "kithara_host"
            )
            .is_err()
        );
        assert!(parse_lib_test_executable(b"not json\n".as_slice(), "kithara_host").is_err());
    }

    #[test]
    fn a_dtrace_command_escapes_its_words_instead_of_quoting_them() {
        assert_eq!(dtrace_word("/tmp/plain"), "/tmp/plain");
        assert_eq!(dtrace_word("/tmp/a b/c"), "/tmp/a\\ b/c");
        assert_eq!(dtrace_word("back\\slash"), "back\\\\slash");
        assert_eq!(dtrace_word("tab\there"), "tab\\\there");
        assert_eq!(
            dtrace_command(
                Path::new("/tmp/dir with space/kithara_host"),
                "--exact x --nocapture"
            ),
            "/tmp/dir\\ with\\ space/kithara_host --exact x --nocapture"
        );
    }

    #[test]
    fn a_passing_case_is_found_on_either_stream() {
        let name = "session::native_engine::cpal::tests::case";
        let line = format!("        PASS [   0.004s] kithara-host::lib {name}");
        assert!(executed_pass(&line, name));
        assert!(!executed_pass(
            &line,
            "session::native_engine::cpal::tests::other"
        ));
        assert!(!executed_pass(
            "        FAIL [   0.004s] kithara-host::lib",
            name
        ));
    }

    #[test]
    fn staged_runtime_names_follow_the_host_triple() {
        assert_eq!(
            staged_library_name("x86_64-unknown-linux-gnu").expect("x86"),
            "libclang_rt.rtsan_linux_x86_64.a"
        );
        assert_eq!(
            staged_library_name("aarch64-unknown-linux-gnu").expect("arm"),
            "libclang_rt.rtsan_linux_aarch64.a"
        );
        assert_eq!(
            staged_library_name("aarch64-apple-darwin").expect("apple"),
            "libclang_rt.rtsan_osx_dynamic.dylib"
        );
        assert!(staged_library_name("x86_64-pc-windows-msvc").is_err());
    }

    #[test]
    fn the_standalone_backend_carries_its_staging_into_every_child() {
        let value = |env: &[(String, OsString)], name: &str| {
            env.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.to_string_lossy().into_owned())
        };
        let standalone = Backend {
            toolchain: None,
            flags: "--cfg rtsan --cfg rtsan_standalone".to_owned(),
            symbolizer: None,
            standalone: true,
            lib_path: Some("/staged/libclang_rt.rtsan_osx_dynamic.dylib".to_owned()),
        };
        let build = standalone.build_env();
        let run = standalone.run_env("symbolize=1");
        for env in [&build, &run] {
            assert_eq!(
                value(env, "RUSTFLAGS").as_deref(),
                Some("--cfg rtsan --cfg rtsan_standalone")
            );
            assert_eq!(
                value(env, "RUSTDOCFLAGS").as_deref(),
                Some("--cfg rtsan --cfg rtsan_standalone")
            );
            assert_eq!(value(env, "RTSAN_ENABLE").as_deref(), Some("1"));
            assert_eq!(
                value(env, "RTSAN_LIB_PATH").as_deref(),
                Some("/staged/libclang_rt.rtsan_osx_dynamic.dylib")
            );
        }
        assert!(value(&build, "RTSAN_OPTIONS").is_none());
        assert_eq!(value(&run, "RTSAN_OPTIONS").as_deref(), Some("symbolize=1"));
        assert_eq!(value(&run, "RUST_BACKTRACE").as_deref(), Some("0"));

        let instrumented = Backend {
            toolchain: Some("+nightly".to_owned()),
            flags: "-Zsanitizer=realtime --cfg rtsan".to_owned(),
            symbolizer: None,
            standalone: false,
            lib_path: None,
        };
        assert!(value(&instrumented.build_env(), "RTSAN_ENABLE").is_none());
        assert!(value(&instrumented.build_env(), "RTSAN_LIB_PATH").is_none());
    }

    #[test]
    fn enabled_records_require_declared_geometry_and_ordering() {
        let (b, e, err) = (
            consts::OP_OUTPUT_CALLBACK_BEGIN,
            consts::OP_OUTPUT_CALLBACK_END,
            consts::OP_OUTPUT_STREAM_ERROR,
        );
        let shift = consts::CALLBACK_END_SUBCHUNKS_SHIFT;
        let g = geom(2, 3);
        let expect = EnabledRecords {
            format_code: 3,
            begin_frames: &[128, 500],
            end_subchunks: &[1, 4],
        };
        let mut log = String::new();
        log += &log_line(1_000, b, [7, 1, 128, 48_000, g]);
        log += &log_line(1_100, e, [7, 1, 128, 1 << shift, 0]);
        log += &log_line(2_000, b, [7, 2, 500, 48_000, g]);
        log += &log_line(2_100, e, [7, 2, 500, 4 << shift, 0]);
        assert!(verify_enabled_records(&log, &expect).is_ok());

        let variant = |format_code, begin_frames, end_subchunks| EnabledRecords {
            format_code,
            begin_frames,
            end_subchunks,
        };
        assert!(verify_enabled_records("", &expect).is_err());
        assert!(verify_enabled_records(&log, &variant(3, &[128], &[1])).is_err());
        assert!(verify_enabled_records(&log, &variant(3, &[128, 512], &[1, 4])).is_err());
        assert!(verify_enabled_records(&log, &variant(3, &[128, 500], &[1, 3])).is_err());
        assert!(verify_enabled_records(&log, &variant(1, &[128, 500], &[1, 4])).is_err());

        // An end record that closes before its begin, an interleaved interval, a
        // mismatched pair, a pair from another stream, an out-of-order sequence
        // or a device error must all be rejected.
        let mut inverted = log_line(2_000, b, [7, 1, 128, 48_000, g]);
        inverted += &log_line(1_000, e, [7, 1, 128, 1 << shift, 0]);
        assert!(verify_enabled_records(&inverted, &variant(3, &[128], &[1])).is_err());

        let mut interleaved = log_line(1_000, b, [7, 1, 128, 48_000, g]);
        interleaved += &log_line(1_500, b, [7, 2, 500, 48_000, g]);
        interleaved += &log_line(2_000, e, [7, 1, 128, 1 << shift, 0]);
        interleaved += &log_line(2_500, e, [7, 2, 500, 4 << shift, 0]);
        assert!(verify_enabled_records(&interleaved, &expect).is_err());

        let mut mismatched = log_line(1_000, b, [7, 1, 128, 48_000, g]);
        mismatched += &log_line(1_100, e, [7, 2, 128, 1 << shift, 0]);
        assert!(verify_enabled_records(&mismatched, &variant(3, &[128], &[1])).is_err());

        let mut other_stream = log_line(1_000, b, [9, 1, 128, 48_000, g]);
        other_stream += &log_line(1_100, e, [7, 1, 128, 1 << shift, 0]);
        assert!(verify_enabled_records(&other_stream, &variant(3, &[128], &[1])).is_err());

        let mut out_of_order = log_line(1_000, b, [7, 2, 128, 48_000, g]);
        out_of_order += &log_line(1_100, e, [7, 2, 128, 1 << shift, 0]);
        assert!(verify_enabled_records(&out_of_order, &variant(3, &[128], &[1])).is_err());

        let mut with_error = log.clone();
        with_error += &log_line(3_000, err, [7, 3, 0, 0, 0]);
        assert!(verify_enabled_records(&with_error, &expect).is_err());
    }

    #[test]
    fn enabled_records_reject_a_complete_interval_from_another_stream() {
        let (b, e) = (
            consts::OP_OUTPUT_CALLBACK_BEGIN,
            consts::OP_OUTPUT_CALLBACK_END,
        );
        let (shift, g) = (consts::CALLBACK_END_SUBCHUNKS_SHIFT, geom(2, 3));
        let expect = EnabledRecords {
            format_code: 3,
            begin_frames: &[128, 500],
            end_subchunks: &[1, 4],
        };
        let mut log = String::new();
        log += &log_line(1_000, b, [7, 1, 128, 48_000, g]);
        log += &log_line(1_100, e, [7, 1, 128, 1 << shift, 0]);
        log += &log_line(2_000, b, [9, 2, 500, 48_000, g]);
        log += &log_line(2_100, e, [9, 2, 500, 4 << shift, 0]);
        assert!(verify_enabled_records(&log, &expect).is_err());
    }

    #[test]
    fn an_empty_collection_with_recorder_drops_is_not_an_empty_observation() {
        let drops = "dtrace: 4 drops on CPU 0\n";
        assert!(verify_event_log("", "", 0).is_ok());
        assert!(verify_event_log("", drops, 0).is_err());
    }

    #[test]
    fn a_recorder_error_is_not_a_silent_collection() {
        let error = "dtrace: error on enabled probe ID 4 (ID 4): invalid operation\n";
        let benign =
            "dtrace: system integrity protection is on, some features will not be available\n";
        let drops = "dtrace: 4 drops on CPU 0\n";
        let rtsan = "==1234==ERROR: RealtimeSanitizer: blocking call detected\n";
        assert!(recorder_error(error));
        assert!(recorder_error("dtrace: processing aborted\n"));
        assert!(!recorder_error(benign));
        assert!(!recorder_error(drops));
        assert!(!recorder_error(rtsan));
        assert!(!recorder_error(""));
    }

    #[test]
    fn a_missing_event_log_is_not_an_empty_collection() {
        let dir = tempdir().expect("dir");
        let missing = dir.path().join("absent.events.log");
        assert!(read_event_log(&missing).is_err());
        let empty = dir.path().join("empty.events.log");
        fs::write(&empty, "").expect("write");
        assert!(read_event_log(&empty).expect("read").is_empty());
    }

    #[test]
    fn only_an_attributed_allocation_call_is_the_negative_control() {
        let attributed = "==2534==ERROR: RealtimeSanitizer: unsafe-library-call\nIntercepted call to real-time unsafe function `malloc` in real-time context!\n    #0 0x1 in malloc (/opt/bin/kithara_host+0x1)\n    #1 0x2 in kithara_host::session::native_engine::cpal::tests::forbidden_allocation_fixture crates/kithara-host/src/session/native_engine/cpal.rs:665:5\n";
        let mutex = "==2534==ERROR: RealtimeSanitizer: blocking-call\nCall to blocking function `pthread_mutex_lock` in real-time context!\n    #0 0x1 in pthread_mutex_lock\n    #1 0x2 in malloc\n    #2 0x3 in forbidden_allocation_fixture\n";
        let wrapper = "==2534==ERROR: RealtimeSanitizer: unsafe-library-call\nIntercepted call to real-time unsafe function `my_malloc_wrapper` in real-time context!\n    #0 0x1 in my_malloc_wrapper\n    #1 0x2 in forbidden_allocation_fixture\n";
        let path = "==2534==ERROR: RealtimeSanitizer: unsafe-library-call\nIntercepted call to real-time unsafe function `malloc` in real-time context!\n    #0 0x1 in malloc\n    #1 0x2 in unrelated /src/forbidden_allocation_fixture.rs:42\n";
        let substring = "==2534==ERROR: RealtimeSanitizer: unsafe-library-call\nIntercepted call to real-time unsafe function `malloc` in real-time context!\n    #0 0x1 in malloc\n    #1 0x2 in my_forbidden_allocation_fixture_helper\n";
        let segv = "==1234==ERROR: RealtimeSanitizer: SEGV on unknown address\n    #0 0x1 in malloc\n    #1 0x2 in forbidden_allocation_fixture\n";
        let abrt = "==1234==ERROR: RealtimeSanitizer: ABRT\n    #0 0x1 in abort\n    #1 0x2 in forbidden_allocation_fixture\n";
        let detached = "==2534==ERROR: RealtimeSanitizer: unsafe-library-call\nIntercepted call to real-time unsafe function `malloc` in real-time context!\n    #0 0x1 in malloc\n    #1 0x2 in some_other_function\n\n    #2 0x3 in forbidden_allocation_fixture\n";
        let unrelated = "==2534==ERROR: RealtimeSanitizer: unsafe-library-call\nIntercepted call to real-time unsafe function `malloc` in real-time context!\n    #0 0x1 in malloc\n    #1 0x2 in some_other_function\n\ntest forbidden_allocation_fixture ... ok\n";
        let module = "==2534==ERROR: RealtimeSanitizer: unsafe-library-call\nIntercepted call to real-time unsafe function `malloc` in real-time context!\n    #0 0x1 in malloc\n    #1 0x2 in unrelated::forbidden_allocation_fixture::helper\n";
        let unaddressed = "==2534==ERROR: RealtimeSanitizer: unsafe-library-call\nIntercepted call to real-time unsafe function `malloc` in real-time context!\n    #0 0x1 in malloc\n    #1 arbitrary in forbidden_allocation_fixture\n";
        let hashed = "==2534==ERROR: RealtimeSanitizer: unsafe-library-call\nIntercepted call to real-time unsafe function `malloc` in real-time context!\n    #0 0x1 in malloc\n    #1 0x2 in kithara_host::tests::forbidden_allocation_fixture::h1a2b3c4d5e6f7a8b\n";
        let junk_address = "==2534==ERROR: RealtimeSanitizer: unsafe-library-call\nIntercepted call to real-time unsafe function `malloc` in real-time context!\n    #0 0x1 in malloc\n    #1 0xjunk in forbidden_allocation_fixture\n";
        let short_hash = "==2534==ERROR: RealtimeSanitizer: unsafe-library-call\nIntercepted call to real-time unsafe function `malloc` in real-time context!\n    #0 0x1 in malloc\n    #1 0x2 in unrelated::forbidden_allocation_fixture::hbad\n";
        let mixed = "==2534==ERROR: RealtimeSanitizer: unsafe-library-call\nIntercepted call to real-time unsafe function `malloc` in real-time context!\n    #0 0x574f04be26bc  (/cache/debug/deps/kithara_host+0xd3e6bc) (BuildId: 159d3193)\n    #1 0x2 in forbidden_allocation_fixture\n";
        let call_after_stack = "==1==ERROR: RealtimeSanitizer: SEGV on unknown address\n    #0 0x1 in forbidden_allocation_fixture\nIntercepted call to real-time unsafe function `malloc` in real-time context!\n";
        let stack_before_call = "==2534==ERROR: RealtimeSanitizer: unsafe-library-call\n    #0 0x1 in forbidden_allocation_fixture\nIntercepted call to real-time unsafe function `malloc` in real-time context!\n";
        let detached_stack = "==2534==ERROR: RealtimeSanitizer: unsafe-library-call\nIntercepted call to real-time unsafe function `malloc` in real-time context!\n\n    #0 0x1 in forbidden_allocation_fixture\n";
        let suffix_kind = "==2534==ERROR: RealtimeSanitizer: unsafe-library-call-extra\nIntercepted call to real-time unsafe function `malloc` in real-time context!\n    #0 0x1 in malloc\n    #1 0x2 in forbidden_allocation_fixture\n";
        let blocking_allocation = "==2534==ERROR: RealtimeSanitizer: blocking-call\nCall to blocking function `malloc` in real-time context!\n    #0 0x1 in malloc\n    #1 0x2 in forbidden_allocation_fixture\n";
        assert!(allocation_violation(attributed));
        assert!(allocation_violation(hashed));
        assert!(allocation_violation(mixed));
        assert!(!allocation_violation(mutex));
        assert!(!allocation_violation(wrapper));
        assert!(!allocation_violation(path));
        assert!(!allocation_violation(substring));
        assert!(!allocation_violation(module));
        assert!(!allocation_violation(unaddressed));
        assert!(!allocation_violation(junk_address));
        assert!(!allocation_violation(short_hash));
        assert!(!allocation_violation(call_after_stack));
        assert!(!allocation_violation(stack_before_call));
        assert!(!allocation_violation(detached_stack));
        assert!(!allocation_violation(suffix_kind));
        assert!(!allocation_violation(blocking_allocation));
        assert!(!allocation_violation(segv));
        assert!(!allocation_violation(abrt));
        assert!(!allocation_violation(detached));
        assert!(!allocation_violation(unrelated));
        assert!(!allocation_violation("test result: FAILED. 1 failed\n"));
        assert!(!allocation_violation(""));
    }

    #[test]
    fn a_completed_summary_is_not_a_sanitizer_abort() {
        let report = "==2534==ERROR: RealtimeSanitizer: unsafe-library-call\nIntercepted call to real-time unsafe function `malloc` in real-time context!\n    #0 0x1 in malloc\n    #1 0x2 in forbidden_allocation_fixture\n";
        let summary = "test result: FAILED. 0 passed; 1 failed\n";
        assert!(aborted_on_allocation(report, ""));
        assert!(!aborted_on_allocation(report, summary));
        assert!(!aborted_on_allocation("", summary));
        assert!(!aborted_on_allocation("", ""));
    }
}
