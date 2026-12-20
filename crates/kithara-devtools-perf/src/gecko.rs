use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Profile {
    meta: Meta,
    threads: Vec<Thread>,
}

#[derive(Debug, Deserialize)]
struct Meta {
    interval: f64,
}

#[derive(Debug, Deserialize)]
struct Thread {
    #[serde(rename = "frameTable")]
    frame_table: FrameTable,
    #[serde(rename = "funcTable")]
    func_table: FuncTable,
    samples: Samples,
    #[serde(rename = "stackTable")]
    stack_table: StackTable,
    #[serde(rename = "stringArray")]
    string_array: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Samples {
    #[serde(default)]
    length: Option<usize>,
    stack: Vec<Option<usize>>,
    #[serde(rename = "threadCPUDelta", default)]
    thread_cpu_delta: Vec<Option<f64>>,
}

#[derive(Debug, Deserialize)]
struct StackTable {
    frame: Vec<usize>,
    prefix: Vec<Option<usize>>,
}

#[derive(Debug, Deserialize)]
struct FrameTable {
    func: Vec<usize>,
}

#[derive(Debug, Deserialize)]
struct FuncTable {
    name: Vec<usize>,
}

#[derive(Debug)]
pub(crate) struct WaitBucket {
    pub(crate) attributed: String,
    pub(crate) class: String,
    pub(crate) ms: f64,
}

#[derive(Debug)]
pub(crate) struct FrameBucket {
    pub(crate) frame: String,
    pub(crate) ms: f64,
}

#[derive(Debug)]
pub(crate) struct ProfileSummary {
    pub(crate) cpu: Vec<FrameBucket>,
    pub(crate) waits: Vec<WaitBucket>,
    pub(crate) off_cpu_ms: f64,
    pub(crate) on_cpu_ms: f64,
}

fn wait_class(leaf: &str) -> &'static str {
    const WAIT_CLASSES: [(&str, &[&str]); 7] = [
        ("condvar", &["psynch_cvwait", "pthread_cond"]),
        ("lock", &["ulock_wait", "psynch_mutexwait", "pthread_mutex"]),
        ("sleep", &["nanosleep", "semwait_signal", "usleep", "sleep"]),
        ("kevent", &["kevent", "kqueue"]),
        ("mach", &["mach_msg"]),
        ("park", &["park"]),
        ("channel", &["recv"]),
    ];

    for (class, needles) in WAIT_CLASSES {
        if needles.iter().any(|needle| leaf.contains(needle)) {
            return class;
        }
    }
    "other-wait"
}

fn func_name(thread: &Thread, stack_idx: usize) -> Result<&str> {
    let frame = thread
        .stack_table
        .frame
        .get(stack_idx)
        .context("sample stack index")?;
    let func = thread
        .frame_table
        .func
        .get(*frame)
        .context("sample frame index")?;
    let name = thread
        .func_table
        .name
        .get(*func)
        .context("sample function index")?;
    let name = thread
        .string_array
        .get(*name)
        .context("sample name index")?;
    ensure!(!name.is_empty(), "sample frame has no name");
    Ok(name)
}

fn owned_frame<'a>(
    thread: &'a Thread,
    mut stack: Option<usize>,
    frame_prefix: &str,
) -> Result<Option<&'a str>> {
    let mut remaining = thread.stack_table.frame.len();
    let mut owned = None;
    while let Some(idx) = stack {
        ensure!(remaining > 0, "sample stack has a cyclic prefix");
        remaining -= 1;
        let name = func_name(thread, idx)?;
        if owned.is_none() && name.contains(frame_prefix) {
            owned = Some(name);
        }
        stack = *thread
            .stack_table
            .prefix
            .get(idx)
            .context("sample prefix index")?;
    }
    Ok(owned)
}

fn validate_sample_columns(samples: &Samples) -> Result<()> {
    ensure!(
        samples.stack.len() == samples.thread_cpu_delta.len(),
        "sample columns have mismatched lengths"
    );
    if let Some(length) = samples.length {
        ensure!(
            length == samples.stack.len(),
            "sample length does not match columns"
        );
    }
    Ok(())
}

fn sample_cpu_delta(samples: &Samples, sample_index: usize) -> Result<f64> {
    let delta = samples
        .thread_cpu_delta
        .get(sample_index)
        .copied()
        .flatten()
        .context("usable sample missing CPU measurement")?;
    ensure!(
        delta.is_finite() && delta >= 0.0,
        "invalid sample CPU measurement"
    );
    Ok(delta)
}

pub(crate) fn summarize(
    profile_json: &str,
    top: usize,
    frame_prefix: &str,
) -> Result<ProfileSummary> {
    let profile: Profile = serde_json::from_str(profile_json).context("parse gecko profile")?;
    let interval = profile.meta.interval;
    ensure!(
        interval.is_finite() && interval > 0.0,
        "invalid sampling interval"
    );
    let mut sampled = false;
    let mut on_cpu_ms = 0.0;
    let mut off_cpu_ms = 0.0;
    let mut waits: BTreeMap<(String, String), f64> = BTreeMap::new();
    let mut cpu: BTreeMap<String, f64> = BTreeMap::new();
    for thread in &profile.threads {
        validate_sample_columns(&thread.samples)?;
        for (i, stack) in thread.samples.stack.iter().enumerate() {
            let Some(stack_idx) = *stack else { continue };
            let cpu_delta = sample_cpu_delta(&thread.samples, i)?;
            let leaf = func_name(thread, stack_idx)?;
            let attributed = owned_frame(thread, Some(stack_idx), frame_prefix)?
                .unwrap_or("(no matching frame)")
                .to_owned();
            sampled = true;
            if cpu_delta > 0.0 {
                on_cpu_ms += interval;
                *cpu.entry(attributed).or_default() += interval;
            } else {
                off_cpu_ms += interval;
                let class = wait_class(leaf).to_owned();
                *waits.entry((class, attributed)).or_default() += interval;
            }
        }
    }
    ensure!(sampled, "profile contains no usable sampled stacks");
    let mut waits: Vec<WaitBucket> = waits
        .into_iter()
        .map(|((class, attributed), ms)| WaitBucket {
            attributed,
            class,
            ms,
        })
        .collect();
    waits.sort_by(|a, b| b.ms.total_cmp(&a.ms));
    waits.truncate(top);
    let mut cpu: Vec<FrameBucket> = cpu
        .into_iter()
        .map(|(frame, ms)| FrameBucket { frame, ms })
        .collect();
    cpu.sort_by(|a, b| b.ms.total_cmp(&a.ms));
    cpu.truncate(top);
    Ok(ProfileSummary {
        cpu,
        waits,
        off_cpu_ms,
        on_cpu_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_require_a_usable_sampled_stack() {
        for stacks in [vec![], vec![serde_json::Value::Null]] {
            let profile = serde_json::json!({
                "meta": {"interval": 1.0},
                "threads": [{
                    "samples": {"stack": stacks},
                    "stackTable": {"frame": [], "prefix": []},
                    "frameTable": {"func": []},
                    "funcTable": {"name": []},
                    "stringArray": []
                }]
            });
            assert!(summarize(&profile.to_string(), 10, "worker").is_err());
        }
        assert!(summarize(r#"{"meta":{"interval":1.0},"threads":[]}"#, 10, "worker").is_err());
    }

    #[test]
    fn malformed_sampled_stacks_are_errors() {
        let valid = serde_json::json!({
            "meta": {"interval": 1.0},
            "threads": [{
                "samples": {"stack": [0], "threadCPUDelta": [0]},
                "stackTable": {"frame": [0], "prefix": [null]},
                "frameTable": {"func": [0]},
                "funcTable": {"name": [0]},
                "stringArray": ["worker"]
            }]
        });
        summarize(&valid.to_string(), 0, "worker").expect("valid off-CPU stack");
        for (pointer, value) in [
            ("/meta/interval", serde_json::json!(0.0)),
            ("/threads/0/samples/stack/0", serde_json::json!(1)),
            ("/threads/0/stackTable/prefix/0", serde_json::json!(0)),
            ("/threads/0/frameTable/func/0", serde_json::json!(1)),
            ("/threads/0/funcTable/name/0", serde_json::json!(1)),
            ("/threads/0/stringArray/0", serde_json::json!("")),
        ] {
            let mut profile = valid.clone();
            *profile.pointer_mut(pointer).expect("profile field") = value;
            assert!(
                summarize(&profile.to_string(), 10, "worker").is_err(),
                "{pointer}"
            );
        }
    }

    #[test]
    fn classifies_on_and_off_cpu() {
        const PROFILE: &str = r#"{
      "meta": { "interval": 1.0 },
      "threads": [{
        "name": "worker",
        "samples": {
          "length": 3,
          "stack": [1, 2, 2],
          "threadCPUDelta": [900, 0, 0]
        },
        "stackTable": { "length": 3, "prefix": [null, 0, 0], "frame": [0, 1, 2] },
        "frameTable": { "length": 3, "func": [0, 1, 2] },
        "funcTable": { "length": 3, "name": [0, 1, 2] },
        "stringArray": [
          "demo_hls::loading::fetch_segment",
          "core::hash::sip",
          "__psynch_cvwait"
        ]
      }]
    }"#;

        let summary = summarize(PROFILE, 10, "demo").expect("summarize gecko");

        assert!((summary.on_cpu_ms - 1.0).abs() < 1e-9);
        assert!((summary.off_cpu_ms - 2.0).abs() < 1e-9);
        assert_eq!(summary.waits.len(), 1);
        assert_eq!(summary.waits[0].class, "condvar");
        assert_eq!(
            summary.waits[0].attributed,
            "demo_hls::loading::fetch_segment"
        );
        assert!((summary.waits[0].ms - 2.0).abs() < 1e-9);
        assert_eq!(summary.cpu[0].frame, "demo_hls::loading::fetch_segment");
    }

    fn one_stack_profile(cpu_delta: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "meta": {"interval": 1.0},
            "threads": [{
                "samples": {"stack": [0], "threadCPUDelta": cpu_delta},
                "stackTable": {"frame": [0], "prefix": [null]},
                "frameTable": {"func": [0]},
                "funcTable": {"name": [0]},
                "stringArray": ["worker"]
            }]
        })
    }

    #[test]
    fn usable_stacks_require_complete_cpu_measurements() {
        let mut omitted = one_stack_profile(serde_json::json!([0]));
        omitted["threads"][0]["samples"]
            .as_object_mut()
            .expect("samples")
            .remove("threadCPUDelta");
        assert!(summarize(&omitted.to_string(), 10, "worker").is_err());

        let truncated = one_stack_profile(serde_json::json!([]));
        assert!(summarize(&truncated.to_string(), 10, "worker").is_err());

        let null_delta = one_stack_profile(serde_json::json!([null]));
        assert!(summarize(&null_delta.to_string(), 10, "worker").is_err());

        for invalid in [serde_json::json!([-1]), serde_json::json!([-0.5])] {
            assert!(summarize(&one_stack_profile(invalid).to_string(), 10, "worker").is_err());
        }
    }

    #[test]
    fn zero_cpu_delta_is_off_cpu_and_nonzero_is_on_cpu() {
        let off_cpu = summarize(
            &one_stack_profile(serde_json::json!([0])).to_string(),
            10,
            "worker",
        )
        .expect("zero CPU delta");
        assert!((off_cpu.off_cpu_ms - 1.0).abs() < 1e-9);
        assert!((off_cpu.on_cpu_ms - 0.0).abs() < 1e-9);
        assert_eq!(off_cpu.waits.len(), 1);
        assert!(off_cpu.cpu.is_empty());

        let on_cpu = summarize(
            &one_stack_profile(serde_json::json!([900])).to_string(),
            10,
            "worker",
        )
        .expect("nonzero CPU delta");
        assert!((on_cpu.on_cpu_ms - 1.0).abs() < 1e-9);
        assert!((on_cpu.off_cpu_ms - 0.0).abs() < 1e-9);
        assert!(on_cpu.waits.is_empty());
        assert_eq!(on_cpu.cpu[0].frame, "worker");
    }

    fn samples_profile(
        stack: serde_json::Value,
        cpu: serde_json::Value,
        length: Option<usize>,
    ) -> serde_json::Value {
        let mut samples = serde_json::json!({
            "stack": stack,
            "threadCPUDelta": cpu,
        });
        if let Some(length) = length {
            samples["length"] = serde_json::json!(length);
        }
        serde_json::json!({
            "meta": {"interval": 1.0},
            "threads": [{
                "samples": samples,
                "stackTable": {"frame": [0], "prefix": [null]},
                "frameTable": {"func": [0]},
                "funcTable": {"name": [0]},
                "stringArray": ["worker"]
            }]
        })
    }

    #[test]
    fn sample_columns_must_share_length_before_iteration() {
        for profile in [
            samples_profile(serde_json::json!([0]), serde_json::json!([900, 0]), Some(2)),
            samples_profile(serde_json::json!([0]), serde_json::json!([900, 0]), None),
            samples_profile(serde_json::json!([0, 0]), serde_json::json!([900]), None),
            samples_profile(serde_json::json!([null]), serde_json::json!([900, 0]), None),
            samples_profile(serde_json::json!([null, 0]), serde_json::json!([900]), None),
            samples_profile(serde_json::json!([0]), serde_json::json!([900]), Some(2)),
        ] {
            assert!(summarize(&profile.to_string(), 10, "worker").is_err());
        }

        let compact_off = summarize(
            &samples_profile(serde_json::json!([0, 0]), serde_json::json!([0, 0]), None)
                .to_string(),
            10,
            "worker",
        )
        .expect("compact zero CPU columns");
        assert!((compact_off.off_cpu_ms - 2.0).abs() < 1e-9);
        assert!((compact_off.on_cpu_ms - 0.0).abs() < 1e-9);

        let declared_mixed = summarize(
            &samples_profile(
                serde_json::json!([0, 0]),
                serde_json::json!([0, 900]),
                Some(2),
            )
            .to_string(),
            10,
            "worker",
        )
        .expect("declared length matches columns");
        assert!((declared_mixed.off_cpu_ms - 1.0).abs() < 1e-9);
        assert!((declared_mixed.on_cpu_ms - 1.0).abs() < 1e-9);
    }
}
