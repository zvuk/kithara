pub(crate) fn sample_observation_json() -> serde_json::Value {
    serde_json::to_value(super::collector::run_control_batch(
        crate::consts::CONTROL_FAST_NS,
        super::collector::ControlCase::FixedFrames,
    ))
    .expect("sample")
}

mod callback_tail_verdict_controls {
    use std::{
        ffi::OsString,
        fs,
        path::Path,
        process::ExitStatus,
        thread,
        time::{Duration, Instant},
    };

    use tempfile::tempdir;

    use crate::{
        callback_tail::{
            collector::{
                CallbackTailCollector, ControlCase, dtrace_recorder_error, dtrace_script,
                dtrace_word, evaluate_verdict, parse_dtrace_drops, parse_dtrace_line,
                read_event_log_bounded, render_markdown, run_control_batch, run_verdict_controls,
                verify_event_log,
            },
            model::{
                CallbackTailReport, CollectionLoss, CollectionMethod as M, CollectionProvenance,
                ExecutionScope as S, PcmCheckStatus, PcmEvidence, RawProbeEvent, StreamErrorCode,
                TailDistribution, VerdictReason as R, VerdictStatus,
            },
            profile::{
                CollectorStatus, EventLogBounds, ProbeReceipt, SupervisedRunner,
                apply_collector_outcome, feed_dtrace_events, feed_dtrace_events_with_bounds,
                native_build_args, native_probe_command, parse_probe_executable,
                parse_probe_receipt, persist_report, read_dtrace_stderr, remaining_budget,
            },
            rtsan::{
                Backend, ExpectedInterval, attributed_allocation, check_recorder, dtrace_command,
                executed_pass, parse_lib_test_executable, read_event_log, staged_library_name,
                verify_enabled_records,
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
        let ok = run_control_batch(consts::CONTROL_FAST_NS, ControlCase::VariableFrames);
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
        let late = run_control_batch(consts::CONTROL_LATE_NS, ControlCase::FixedFrames);
        assert_eq!(late.verdict.reason, R::P99HeadroomExceeded);
        let miss = run_control_batch(200_000, ControlCase::FirstDeadlineMiss);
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
                pcm_evidence: None,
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
        let ok = run_control_batch(consts::CONTROL_FAST_NS, ControlCase::VariableFrames);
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
        let ok = run_control_batch(consts::CONTROL_FAST_NS, ControlCase::VariableFrames);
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
                        pcm_evidence: None,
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
                pcm_evidence: None,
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
        assert!(!executed_pass(&format!("{line}_other"), name));
        assert!(!executed_pass(&format!("FAIL [0.002s] PASS {name}"), name));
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
        let row = |format_code, frames, seq, subchunks, stream_group| ExpectedInterval {
            format_code,
            frames,
            seq,
            subchunks,
            stream_group,
        };
        let expect = [row(3, 128, 1, 1, 0), row(3, 500, 2, 4, 0)];
        let mut log = String::new();
        log += &log_line(1_000, b, [7, 1, 128, 48_000, g]);
        log += &log_line(1_100, e, [7, 1, 128, 1 << shift, 0]);
        log += &log_line(2_000, b, [7, 2, 500, 48_000, g]);
        log += &log_line(2_100, e, [7, 2, 500, 4 << shift, 0]);
        assert!(verify_enabled_records(&log, &expect).is_ok());
        assert!(verify_enabled_records(&format!("{log}unexpected data"), &expect).is_err());
        let stray = log_line(3_000, 0, [0; 5]);
        assert!(verify_enabled_records(&format!("{log}{stray}"), &expect).is_err());

        assert!(verify_enabled_records("", &expect).is_err());
        assert!(verify_enabled_records(&log, &[row(3, 128, 1, 1, 0)]).is_err());
        assert!(
            verify_enabled_records(&log, &[row(3, 128, 1, 1, 0), row(3, 512, 2, 4, 0)]).is_err()
        );
        assert!(
            verify_enabled_records(&log, &[row(3, 128, 1, 1, 0), row(3, 500, 2, 3, 0)]).is_err()
        );
        assert!(
            verify_enabled_records(&log, &[row(1, 128, 1, 1, 0), row(1, 500, 2, 4, 0)]).is_err()
        );

        let mut inverted = log_line(2_000, b, [7, 1, 128, 48_000, g]);
        inverted += &log_line(1_000, e, [7, 1, 128, 1 << shift, 0]);
        assert!(verify_enabled_records(&inverted, &[row(3, 128, 1, 1, 0)]).is_err());

        let mut interleaved = log_line(1_000, b, [7, 1, 128, 48_000, g]);
        interleaved += &log_line(1_500, b, [7, 2, 500, 48_000, g]);
        interleaved += &log_line(2_000, e, [7, 1, 128, 1 << shift, 0]);
        interleaved += &log_line(2_500, e, [7, 2, 500, 4 << shift, 0]);
        assert!(verify_enabled_records(&interleaved, &expect).is_err());

        let mut mismatched = log_line(1_000, b, [7, 1, 128, 48_000, g]);
        mismatched += &log_line(1_100, e, [7, 2, 128, 1 << shift, 0]);
        assert!(verify_enabled_records(&mismatched, &[row(3, 128, 1, 1, 0)]).is_err());

        let mut other_stream = log_line(1_000, b, [9, 1, 128, 48_000, g]);
        other_stream += &log_line(1_100, e, [7, 1, 128, 1 << shift, 0]);
        assert!(verify_enabled_records(&other_stream, &[row(3, 128, 1, 1, 0)]).is_err());

        let mut out_of_order = log_line(1_000, b, [7, 2, 128, 48_000, g]);
        out_of_order += &log_line(1_100, e, [7, 2, 128, 1 << shift, 0]);
        assert!(verify_enabled_records(&out_of_order, &[row(3, 128, 1, 1, 0)]).is_err());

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
        let expect = [
            ExpectedInterval {
                format_code: 3,
                frames: 128,
                seq: 1,
                subchunks: 1,
                stream_group: 0,
            },
            ExpectedInterval {
                format_code: 3,
                frames: 500,
                seq: 2,
                subchunks: 4,
                stream_group: 0,
            },
        ];
        let mut log = String::new();
        log += &log_line(1_000, b, [7, 1, 128, 48_000, g]);
        log += &log_line(1_100, e, [7, 1, 128, 1 << shift, 0]);
        log += &log_line(2_000, b, [9, 2, 500, 48_000, g]);
        log += &log_line(2_100, e, [9, 2, 500, 4 << shift, 0]);
        assert!(verify_enabled_records(&log, &expect).is_err());
    }

    #[test]
    fn enabled_records_require_distinct_streams_for_distinct_groups() {
        let (b, e) = (
            consts::OP_OUTPUT_CALLBACK_BEGIN,
            consts::OP_OUTPUT_CALLBACK_END,
        );
        let shift = consts::CALLBACK_END_SUBCHUNKS_SHIFT;
        let (g_f32, g_i16) = (geom(2, 1), geom(2, 3));
        let expect = [
            ExpectedInterval {
                format_code: 1,
                frames: 256,
                seq: 1,
                subchunks: 1,
                stream_group: 0,
            },
            ExpectedInterval {
                format_code: 3,
                frames: 500,
                seq: 1,
                subchunks: 4,
                stream_group: 1,
            },
        ];
        let mut valid = String::new();
        valid += &log_line(1_000, b, [7, 1, 256, 48_000, g_f32]);
        valid += &log_line(1_100, e, [7, 1, 256, 1 << shift, 0]);
        valid += &log_line(2_000, b, [8, 1, 500, 48_000, g_i16]);
        valid += &log_line(2_200, e, [8, 1, 500, 4 << shift, 0]);
        assert!(verify_enabled_records(&valid, &expect).is_ok());

        let mut same_stream = String::new();
        same_stream += &log_line(1_000, b, [7, 1, 256, 48_000, g_f32]);
        same_stream += &log_line(1_100, e, [7, 1, 256, 1 << shift, 0]);
        same_stream += &log_line(2_000, b, [7, 1, 500, 48_000, g_i16]);
        same_stream += &log_line(2_200, e, [7, 1, 500, 4 << shift, 0]);
        assert!(verify_enabled_records(&same_stream, &expect).is_err());
    }

    #[test]
    fn an_empty_collection_with_recorder_drops_is_not_an_empty_observation() {
        let drops = "dtrace: 4 drops on CPU 0\n";
        assert!(verify_event_log("", "", 0).is_ok());
        assert!(verify_event_log("", drops, 0).is_err());
        let error = log_line(1, consts::OP_OUTPUT_STREAM_ERROR, [7, 1, 0, 0, 0]);
        assert!(verify_event_log(&error, "", 0).is_err());
        assert!(verify_event_log("unreadable event", "", 0).is_err());
    }

    #[test]
    fn a_recorder_error_is_not_a_silent_collection() {
        let error = "dtrace: error on enabled probe ID 4 (ID 4): invalid operation\n";
        let benign =
            "dtrace: system integrity protection is on, some features will not be available\n";
        let drops = "dtrace: 4 drops on CPU 0\n";
        let rtsan = "==1234==ERROR: RealtimeSanitizer: blocking call detected\n";
        let success = ExitStatus::default();
        assert!(check_recorder(success, error).is_err());
        assert!(check_recorder(success, "dtrace: processing aborted\n").is_err());
        assert!(check_recorder(success, drops).is_err());
        assert!(check_recorder(success, benign).is_ok());
        assert!(check_recorder(success, rtsan).is_ok());
        assert!(check_recorder(success, "").is_ok());
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;

            assert!(check_recorder(ExitStatus::from_raw(1 << 8), "").is_err());
        }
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

    fn allocation_report(stack: &str) -> String {
        format!(
            "==2534==ERROR: RealtimeSanitizer: unsafe-library-call\n\
             Intercepted call to real-time unsafe function `malloc` in real-time context!\n{stack}"
        )
    }

    #[test]
    fn allocation_requires_a_symbolized_fixture_in_one_stack() {
        let fixture =
            "kithara_host::session::native_engine::cpal::tests::forbidden_allocation_fixture";
        let stack = format!(
            "    #0 0x1 in malloc (/opt/bin/kithara_host+0x1)\n    #1 0x2 in {fixture} cpal.rs:665:5\n"
        );
        let report = allocation_report(&stack);
        assert!(attributed_allocation(&report, ""));
        assert!(attributed_allocation("", &report));
        let hashed = allocation_report(&format!(
            "    #0 0x1 (/cache/kithara_host+0xd3e6bc) (BuildId: 159d3193)\n    #1 0x2 in {fixture}::h1a2b3c4d5e6f7a8b\n"
        ));
        assert!(attributed_allocation(&hashed, ""));
        let indented = format!("  {}", report.replace('\n', "\n  "));
        assert!(attributed_allocation("", &indented));
        for symbol in [
            "unrelated /src/forbidden_allocation_fixture.rs:42",
            "my_forbidden_allocation_fixture_helper",
            "unrelated::forbidden_allocation_fixture::helper",
            "unrelated::forbidden_allocation_fixture",
            "forbidden_allocation_fixture::hbad",
        ] {
            let other = allocation_report(&format!("#0 0x1 in malloc\n#1 0x2 in {symbol}"));
            assert!(!attributed_allocation(&other, ""), "{symbol}");
        }
    }

    #[test]
    fn detached_or_malformed_frames_cannot_supply_attribution() {
        let frame = "#0 0x1 in forbidden_allocation_fixture";
        assert!(attributed_allocation(&allocation_report(frame), ""));
        for stack in [
            "\n#0 0x1 in forbidden_allocation_fixture",
            "  \t\n#0 0x1 in forbidden_allocation_fixture",
            "#0 0x1 in malloc\n#1 0x2 in other\n\n#2 0x3 in forbidden_allocation_fixture",
            "#0 0x1 in malloc\n#0 0x2 in forbidden_allocation_fixture",
            "#0 0x1 in malloc\n#2 0x2 in forbidden_allocation_fixture",
            "#0 0x1 in malloc\n#1 arbitrary in forbidden_allocation_fixture",
            "#0 0x1 in malloc\n#1 0xjunk in forbidden_allocation_fixture",
            "#0 0x1 in malloc\n#1 0x in forbidden_allocation_fixture",
            "#0 0x1 in malloc\n\ntest forbidden_allocation_fixture ... ok",
            "#0 0x1 (/cache/kithara_host+0xd3e6bc)",
            "#0 0x1 in malloc\nother output\n#1 0x2 in forbidden_allocation_fixture",
        ] {
            assert!(
                !attributed_allocation(&allocation_report(stack), ""),
                "{stack}"
            );
        }
        let reversed = format!(
            "==1==ERROR: RealtimeSanitizer: unsafe-library-call\n{frame}\n\
             Intercepted call to real-time unsafe function `malloc` in real-time context!"
        );
        assert!(!attributed_allocation(&reversed, ""));
    }

    #[test]
    fn only_the_intercepted_allocation_counts() {
        let report = allocation_report("#0 0x1 in malloc\n#1 0x2 in forbidden_allocation_fixture");
        for kind in [
            "SEGV on unknown address",
            "ABRT",
            "blocking-call",
            "unsafe-library-call-extra",
        ] {
            let wrong_kind = report.replace("unsafe-library-call", kind);
            assert!(!attributed_allocation(&wrong_kind, ""), "{kind}");
        }
        for call in [
            "Call to blocking function `pthread_mutex_lock` in real-time context!",
            "Call to blocking function `malloc` in real-time context!",
            "Intercepted call to real-time unsafe function `my_malloc_wrapper` in real-time context!",
            "Intercepted call to real-time unsafe function `free` in real-time context!",
            "Intercepted call to real-time unsafe function `pthread_mutex_lock` in real-time context!",
            "unrelated function `malloc` in real-time context!",
            "Intercepted call to real-time unsafe function `malloc` outside the guard",
        ] {
            let other = report.replace(
                "Intercepted call to real-time unsafe function `malloc` in real-time context!",
                call,
            );
            assert!(!attributed_allocation(&other, ""), "{call}");
        }
    }

    #[test]
    fn the_negative_control_requires_one_report_and_no_libtest_summary() {
        let report = allocation_report("#0 0x1 in malloc\n#1 0x2 in forbidden_allocation_fixture");
        let fault = "==1234==ERROR: RealtimeSanitizer: SEGV on unknown address\n";
        let (start, stack) = report.split_once("#0").expect("first frame");
        assert!(!attributed_allocation(start, &format!("#0{stack}")));
        assert!(!attributed_allocation(&report, fault));
        assert!(!attributed_allocation(&format!("{fault}{report}"), ""));
        assert!(!attributed_allocation(&format!("{report}\n{fault}"), ""));
        for summary in [
            "test result: FAILED. 0 passed; 1 failed",
            "test result: ok. 1 passed",
        ] {
            assert!(!attributed_allocation(&report, summary));
            assert!(!attributed_allocation(summary, &report));
            assert!(!attributed_allocation("", summary));
        }
        assert!(!attributed_allocation("", ""));
    }

    #[test]
    fn provenance_declares_workload_build_topology_overhead_and_renders_markdown() {
        let mut prov = CollectionProvenance::native("abc123", false, "macos/aarch64/ci".into());
        prov.device = Some("Built-in Output".into());
        prov.device_available = true;
        prov.pcm_check = PcmCheckStatus::Passed;
        assert_eq!(prov.workload.profile, consts::PROFILE_WORKLOAD_NAME);
        assert_eq!(prov.build.profile, consts::PROFILE_BUILD_PROFILE);
        assert_eq!(prov.build.features, consts::PROFILE_BUILD_FEATURES);
        assert_eq!(
            prov.topology.session_thread,
            consts::PROFILE_TOPOLOGY_SESSION_THREAD
        );
        assert!(prov.topology.separate_scopes.contains(&"source_wait"));
        assert!(prov.topology.separate_scopes.contains(&"worker_busy"));
        assert!(
            prov.topology
                .separate_scopes
                .contains(&"process_thread_budget")
        );
        assert!(
            prov.topology
                .separate_scopes
                .contains(&"mobile_runtime_inventory")
        );
        assert!(prov.instrumentation_overhead.includes_probe_trap_cost);
        assert!(prov.instrumentation_overhead.off_rt_registration);
        assert!(!prov.instrumentation_overhead.tracing_fallback);
        assert!(!prov.instrumentation_overhead.rtsan_permit_masking);

        let ok = run_control_batch(consts::CONTROL_FAST_NS, ControlCase::VariableFrames);
        let report = CallbackTailReport {
            attempt_id: "attempt-42".into(),
            started_unix_ms: 10,
            finished_unix_ms: 20,
            provenance: prov,
            pcm_evidence: Some(PcmEvidence {
                peak: 0.25,
                sample_rate: 48_000,
                clipped: 0,
                frames: 72_000,
                non_finite: 0,
            }),
            collector_diagnostics: vec![],
            observation: ok,
        };
        let md = render_markdown(&report);
        for needle in [
            "# Audio Callback Tails (attempt-42)",
            "- Device: `Built-in Output`",
            "- Workload: `audio-callback-tails`",
            "- Build: `release` `kithara-integration-tests` features=`all,usdt`",
            "- Topology:",
            "source_wait, worker_busy, process_thread_budget",
            "- Overhead: `macos-dtrace-usdt-raw-fire_5`",
            "- Scheduling:",
            "- Device Xrun Counter: unavailable",
            "- PCM: rate=48000, frames=72000, peak=0.250000, non_finite=0, clipped=0",
            "- Strata:",
        ] {
            assert!(md.contains(needle), "missing `{needle}` in:\n{md}");
        }
    }

    #[test]
    fn clean_exit_without_probe_receipt_fails_as_collector_execution_error() {
        let ok = run_control_batch(consts::CONTROL_FAST_NS, ControlCase::VariableFrames);
        let (mut prov, mut diags) = (CollectionProvenance::control(), Vec::new());
        prov.device_available = false;
        apply_collector_outcome(CollectorStatus::Clean, None, &mut prov, &mut diags);
        assert!(prov.collector_error.is_some());
        let verdict = evaluate_verdict(
            &prov,
            &ok.distribution,
            &ok.device_errors,
            &CollectionLoss::default(),
        );
        assert_eq!(
            (verdict.status, verdict.reason),
            (VerdictStatus::Fail, R::CollectorExecutionFailed)
        );
    }

    #[test]
    fn probe_receipt_extracts_pcm_evidence_and_normalizes_device_name() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("probe.stdout.json");
        fs::write(
            &path,
            r#"{"device_available":true,"device_name":"  Mac Studio Speakers  ","sample_rate":48000,"frames":72000,"non_finite":0,"clipped":0,"peak":0.25,"pcm_ok":true,"error":null}"#,
        )
        .expect("write receipt");
        let (mut prov, mut diags) = (CollectionProvenance::control(), Vec::new());
        let (receipt, pcm) = parse_probe_receipt(&path, &mut prov, &mut diags).expect("receipt");
        assert_eq!(
            receipt,
            ProbeReceipt {
                device_available: true,
                pcm_ok: true,
            }
        );
        assert_eq!(prov.device.as_deref(), Some("Mac Studio Speakers"));
        assert_eq!(prov.pcm_check, PcmCheckStatus::Passed);
        let pcm = pcm.expect("pcm evidence");
        assert_eq!(
            (pcm.sample_rate, pcm.frames, pcm.non_finite, pcm.clipped),
            (48_000, 72_000, 0, 0)
        );

        fs::write(
            &path,
            r#"{"device_available":true,"device_name":"   ","pcm_ok":true,"error":null}"#,
        )
        .expect("write blank device receipt");
        let (_receipt, pcm) = parse_probe_receipt(&path, &mut prov, &mut diags).expect("receipt");
        assert!(prov.device.is_none());
        assert!(pcm.is_none());
        assert_eq!(prov.pcm_check, PcmCheckStatus::Failed);
    }

    #[test]
    fn missing_or_blank_device_identity_remains_unavailable_even_with_passing_samples() {
        let ok = run_control_batch(consts::CONTROL_FAST_NS, ControlCase::VariableFrames);
        for device in [None, Some(String::new()), Some("   ".to_owned())] {
            let mut prov = CollectionProvenance::control();
            prov.device = device;
            let verdict = evaluate_verdict(
                &prov,
                &ok.distribution,
                &ok.device_errors,
                &CollectionLoss::default(),
            );
            assert_eq!(
                (verdict.status, verdict.reason),
                (VerdictStatus::Unavailable, R::HardwareDeviceUnavailable)
            );
        }
    }

    #[test]
    fn missing_or_contradictory_pcm_evidence_cannot_pass_verdict() {
        let ok = run_control_batch(consts::CONTROL_FAST_NS, ControlCase::VariableFrames);
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("probe.stdout.json");
        for payload in [
            r#"{"device_available":true,"device_name":"Built-in Output","pcm_ok":true,"error":null}"#,
            r#"{"device_available":true,"device_name":"Built-in Output","sample_rate":0,"frames":72000,"non_finite":0,"clipped":0,"peak":0.25,"pcm_ok":true,"error":null}"#,
            r#"{"device_available":true,"device_name":"Built-in Output","sample_rate":48000,"frames":0,"non_finite":0,"clipped":0,"peak":0.25,"pcm_ok":true,"error":null}"#,
            r#"{"device_available":true,"device_name":"Built-in Output","sample_rate":48000,"frames":72000,"non_finite":1,"clipped":0,"peak":0.25,"pcm_ok":true,"error":null}"#,
            r#"{"device_available":true,"device_name":"Built-in Output","sample_rate":48000,"frames":72000,"non_finite":0,"clipped":1,"peak":0.25,"pcm_ok":true,"error":null}"#,
            r#"{"device_available":true,"device_name":"Built-in Output","sample_rate":48000,"frames":72000,"non_finite":0,"clipped":0,"peak":0.0,"pcm_ok":true,"error":null}"#,
            r#"{"device_available":true,"device_name":"Built-in Output","sample_rate":48000,"frames":72000,"non_finite":0,"clipped":0,"peak":1.02,"pcm_ok":true,"error":null}"#,
            r#"{"device_available":true,"device_name":"Built-in Output","sample_rate":48000,"frames":72000,"non_finite":0,"clipped":0,"peak":1.5,"pcm_ok":true,"error":null}"#,
        ] {
            fs::write(&path, payload).expect("write receipt");
            let (mut prov, mut diags) = (CollectionProvenance::control(), Vec::new());
            let _ = parse_probe_receipt(&path, &mut prov, &mut diags).expect("receipt");
            assert_eq!(prov.pcm_check, PcmCheckStatus::Failed, "{payload}");
            let verdict = evaluate_verdict(
                &prov,
                &ok.distribution,
                &ok.device_errors,
                &CollectionLoss::default(),
            );
            assert_eq!(
                (verdict.status, verdict.reason),
                (VerdictStatus::Fail, R::PcmCheckFailed),
                "{payload}"
            );
        }
    }

    #[test]
    fn bounded_event_ingestion_rejects_byte_and_record_overflow_with_integrity_loss() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("dtrace.events.log");
        let (b, e) = (
            consts::OP_OUTPUT_CALLBACK_BEGIN,
            consts::OP_OUTPUT_CALLBACK_END,
        );
        let (sub, g) = (1_u64 << consts::CALLBACK_END_SUBCHUNKS_SHIFT, geom(2, 1));
        let mut log = String::new();
        for seq in 1..=3_u64 {
            let ts = seq * 1_000_000;
            log += &log_line(ts, b, [7, seq, 512, 48_000, g]);
            log += &log_line(ts + 100_000, e, [7, seq, 512, sub, 0]);
        }
        fs::write(&path, &log).expect("write events");

        let (mut prov, mut diags) = (CollectionProvenance::control(), Vec::new());
        let mut collector = CallbackTailCollector::new(8, 2);
        feed_dtrace_events_with_bounds(
            &path,
            EventLogBounds {
                max_bytes: 16,
                max_events: 16,
            },
            &mut collector,
            &mut prov,
            &mut diags,
        );
        let obs = collector.into_observation(0, &prov);
        assert_eq!(obs.loss.capacity_dropped, 1);
        assert_eq!(obs.verdict.reason, R::ObservationIntegrityLoss);

        let (mut prov, mut diags) = (CollectionProvenance::control(), Vec::new());
        let mut collector = CallbackTailCollector::new(8, 2);
        feed_dtrace_events_with_bounds(
            &path,
            EventLogBounds {
                max_bytes: 4_096,
                max_events: 4,
            },
            &mut collector,
            &mut prov,
            &mut diags,
        );
        let obs = collector.into_observation(0, &prov);
        assert_eq!(obs.distribution.observation_count, 2);
        assert_eq!(obs.loss.capacity_dropped, 2);
        assert_eq!(obs.verdict.reason, R::ObservationIntegrityLoss);

        assert!(read_event_log_bounded(&path, 16).is_err());
        assert_eq!(
            read_event_log_bounded(&path, 4_096).expect("within bound"),
            log
        );
    }

    #[test]
    fn native_execution_parameters_match_declared_provenance() {
        let prov = CollectionProvenance::native("abc123", false, "macos/aarch64/ci".into());
        let cmd = native_probe_command(Path::new("/tmp/dir with space/callback_tail_probe"));
        assert_eq!(
            cmd,
            format!(
                "/tmp/dir\\ with\\ space/callback_tail_probe --duration-ms {}",
                prov.workload.duration_ms
            )
        );
        let args = native_build_args();
        assert_eq!(
            args,
            vec![
                "build",
                "--profile",
                prov.build.profile,
                "-p",
                prov.build.package,
                "--bin",
                prov.build.binary,
                "--features",
                &prov.build.features.join(","),
                "--message-format=json",
                "--quiet",
            ]
        );
    }

    #[test]
    fn profile_collector_rejects_dtrace_stderr_errors_missing_log_and_unexpected_lines() {
        let dir = tempdir().expect("tempdir");
        let err_log = dir.path().join("dtrace.stderr.log");
        fs::write(
            &err_log,
            "dtrace: error on enabled probe ID 4: invalid operation\ndtrace: 2 drops on CPU 0\n",
        )
        .expect("write stderr");
        let (mut prov, mut diags) = (CollectionProvenance::control(), Vec::new());
        assert_eq!(read_dtrace_stderr(&err_log, &mut prov, &mut diags), 2);
        assert!(prov.collector_error.is_some());
        assert_eq!(
            dtrace_recorder_error("dtrace: processing aborted\n"),
            Some("processing aborted")
        );
        assert!(
            dtrace_recorder_error(
                "dtrace: system integrity protection is on, some features will not be available\n"
            )
            .is_none()
        );

        let missing_err = dir.path().join("missing.stderr.log");
        let (mut prov, mut diags) = (CollectionProvenance::control(), Vec::new());
        assert_eq!(read_dtrace_stderr(&missing_err, &mut prov, &mut diags), 0);
        assert!(prov.collector_error.is_some());

        let missing_ev = dir.path().join("missing.events.log");
        let (mut prov, mut diags) = (CollectionProvenance::control(), Vec::new());
        let mut collector = CallbackTailCollector::new(8, 2);
        feed_dtrace_events(&missing_ev, &mut collector, &mut prov, &mut diags);
        assert!(prov.collector_error.is_some());

        let (mut unavail, mut diags) = (CollectionProvenance::control(), Vec::new());
        unavail.device_available = false;
        feed_dtrace_events(&missing_ev, &mut collector, &mut unavail, &mut diags);
        assert!(unavail.collector_error.is_none());

        let corrupt_ev = dir.path().join("corrupt.events.log");
        fs::write(&corrupt_ev, "unexpected non-probe line\n").expect("write corrupt");
        let (mut prov, mut diags) = (CollectionProvenance::control(), Vec::new());
        feed_dtrace_events(&corrupt_ev, &mut collector, &mut prov, &mut diags);
        assert!(prov.collector_error.is_some());
    }

    #[test]
    fn event_log_normalizes_multi_cpu_flushes_and_rejects_recorder_errors() {
        let (b, e) = (
            consts::OP_OUTPUT_CALLBACK_BEGIN,
            consts::OP_OUTPUT_CALLBACK_END,
        );
        let (sub, g) = (1_u64 << consts::CALLBACK_END_SUBCHUNKS_SHIFT, geom(2, 1));
        let mut multi_cpu = String::new();
        multi_cpu += &log_line(2_000_000, b, [7, 2, 512, 48_000, g]);
        multi_cpu += &log_line(2_100_000, e, [7, 2, 512, sub, 0]);
        multi_cpu += &log_line(1_000_000, b, [7, 1, 512, 48_000, g]);
        multi_cpu += &log_line(1_100_000, e, [7, 1, 512, sub, 0]);
        assert!(verify_event_log(&multi_cpu, "", 2).is_ok());
        assert!(
            verify_event_log(
                &multi_cpu,
                "dtrace: error on enabled probe ID 4: invalid operation\n",
                2
            )
            .is_err()
        );
        assert!(verify_event_log(&format!("{multi_cpu}noise\n"), "", 2).is_err());

        let mut inverted = String::new();
        inverted += &log_line(2_000_000, b, [7, 1, 512, 48_000, g]);
        inverted += &log_line(1_000_000, e, [7, 1, 512, sub, 0]);
        assert!(verify_event_log(&inverted, "", 1).is_err());
    }
}
