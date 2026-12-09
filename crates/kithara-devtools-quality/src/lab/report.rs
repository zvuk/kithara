use std::{fs, path::Path};

use anyhow::{Context, Result};
use kithara_devtools_context::io;
use serde::Serialize;

use super::manifest::{Profile, Status, ToolManifest};
use crate::consts;

#[derive(Serialize)]
struct Summary<'a> {
    tools: &'a [ToolManifest],
    revision: &'a str,
    profile: Profile,
    schema_version: u32,
}

pub(super) struct SummaryPaths {
    pub(super) json: std::path::PathBuf,
    pub(super) markdown: std::path::PathBuf,
}

pub(super) fn write(
    directory: &Path,
    revision: &str,
    profile: Profile,
    manifests: &[ToolManifest],
) -> Result<SummaryPaths> {
    fs::create_dir_all(directory)
        .with_context(|| format!("create Quality Lab output: {}", directory.display()))?;
    let stem = format!("{profile}-summary");
    let json_path = directory.join(format!("{stem}.json"));
    let markdown_path = directory.join(format!("{stem}.md"));
    let summary = Summary {
        revision,
        profile,
        schema_version: 1,
        tools: manifests,
    };
    let json = serde_json::to_string_pretty(&summary).context("serialize Quality Lab summary")?;
    fs::write(&json_path, format!("{json}\n"))
        .with_context(|| format!("write Quality Lab summary: {}", json_path.display()))?;
    fs::write(
        &markdown_path,
        render_markdown(revision, profile, manifests),
    )
    .with_context(|| {
        format!(
            "write Quality Lab Markdown summary: {}",
            markdown_path.display()
        )
    })?;
    Ok(SummaryPaths {
        json: json_path,
        markdown: markdown_path,
    })
}

pub(super) struct CallbackTailSummary<'a> {
    pub(super) revision: &'a str,
    pub(super) attempt_id: &'a str,
    pub(super) status: Status,
    pub(super) duration_ms: u64,
    pub(super) note: Option<&'a str>,
}

pub(super) fn validate_callback_tail_targets(directory: &Path) -> Result<()> {
    let stem = format!("{}-summary", Profile::AudioCallbackTails);
    io::reject_symlink(&directory.join(consts::CALLBACK_TAIL_SUMMARY_LOCK))?;
    io::reject_symlink(&directory.join(format!("{stem}.json")))?;
    io::reject_symlink(&directory.join(format!("{stem}.md")))?;
    Ok(())
}

pub(super) fn write_callback_tail(
    directory: &Path,
    summary: &CallbackTailSummary<'_>,
) -> Result<SummaryPaths> {
    io::reject_symlink(directory)?;
    if !directory.exists() {
        fs::create_dir_all(directory).context("create Quality Lab output")?;
    }
    let _lock = io::lock_publication(
        directory,
        consts::CALLBACK_TAIL_SUMMARY_LOCK,
        "Quality Lab callback-tail summary",
    )?;
    validate_callback_tail_targets(directory)?;
    let stem = format!("{}-summary", Profile::AudioCallbackTails);
    let (json, markdown) = (
        directory.join(format!("{stem}.json")),
        directory.join(format!("{stem}.md")),
    );
    let (revision, attempt_id, status, duration_ms) = (
        summary.revision,
        summary.attempt_id,
        summary.status,
        summary.duration_ms,
    );
    let mut payload = serde_json::json!({
        "schema_version": 1,
        "revision": revision,
        "attempt_id": attempt_id,
        "profile": Profile::AudioCallbackTails,
        "collector": "native_usdt_dtrace",
        "status": status,
        "duration_ms": duration_ms,
    });
    if let Some(note) = summary.note {
        payload["note"] = note.into();
    }
    let body = serde_json::to_string_pretty(&payload).context("serialize callback-tail summary")?;
    let clean = summary
        .note
        .unwrap_or("")
        .replace('|', "\\|")
        .replace('\n', " ");
    let md = format!(
        "# Quality Lab\n\n- Revision: `{revision}`\n- Attempt: `{attempt_id}`\n\
         - Profile: `audio-callback-tails`\n\n\
         | Collector | Status | Duration (ms) | Note |\n| --- | --- | ---: | --- |\n\
         | native_usdt_dtrace | {status} | {duration_ms} | {clean} |\n"
    );
    io::atomic_write(&json, format!("{body}\n").as_bytes())?;
    io::atomic_write(&markdown, md.as_bytes())?;
    Ok(SummaryPaths { json, markdown })
}

fn render_markdown(revision: &str, profile: Profile, manifests: &[ToolManifest]) -> String {
    let mut markdown = format!(
        "# Quality Lab\n\n- Revision: `{revision}`\n- Profile: `{profile}`\n\n\
         | Tool | Version | Status | Duration (ms) | Note |\n\
         | --- | --- | --- | ---: | --- |\n"
    );
    for manifest in manifests {
        let note = manifest
            .note
            .as_deref()
            .unwrap_or("")
            .replace('|', "\\|")
            .replace('\n', " ");
        markdown.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            manifest.tool, manifest.tool_version, manifest.status, manifest.duration_ms, note
        ));
    }
    markdown
}

#[cfg(test)]
mod tests {
    use std::thread;

    use tempfile::tempdir;

    use super::*;
    use crate::lab::manifest::{Status, Tool};

    #[test]
    fn markdown_preserves_stable_tool_order_and_statuses() {
        let manifests = vec![
            manifest(Tool::Cha, Status::Findings),
            manifest(Tool::Rustqual, Status::Clean),
        ];

        let markdown = render_markdown("abc123", Profile::Scheduled, &manifests);

        let cha = markdown.find("| cha |").expect("Cha row");
        let rustqual = markdown.find("| rustqual |").expect("rustqual row");
        assert!(cha < rustqual);
        assert!(markdown.contains("| cha | 1.0.0 | findings |"));
        assert!(markdown.contains("| rustqual | 1.0.0 | clean |"));
    }

    fn manifest(tool: Tool, status: Status) -> ToolManifest {
        ToolManifest {
            tool,
            status,
            schema_version: 1,
            revision: "abc123".to_owned(),
            profile: Profile::Scheduled,
            tool_version: "1.0.0".to_owned(),
            duration_ms: 10,
            invocations: Vec::new(),
            note: None,
        }
    }

    #[test]
    fn write_callback_tail_serializes_concurrent_updates_and_rejects_symlinks() {
        let dir = tempdir().expect("tempdir");
        let rev_dir = dir.path().join("rev");
        fs::create_dir(&rev_dir).expect("rev dir");

        let handles: Vec<_> = (1_u64..=6)
            .map(|idx| {
                let rev_dir = rev_dir.clone();
                thread::spawn(move || {
                    let attempt_id = format!("attempt-{idx}");
                    let note = format!("attempt-note-{idx}");
                    write_callback_tail(
                        &rev_dir,
                        &CallbackTailSummary {
                            revision: "deadbeef",
                            attempt_id: &attempt_id,
                            status: Status::Clean,
                            duration_ms: idx * 100,
                            note: Some(&note),
                        },
                    )
                    .expect("write summary");
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("join");
        }

        let json_text =
            fs::read_to_string(rev_dir.join("audio-callback-tails-summary.json")).expect("json");
        let json: serde_json::Value = serde_json::from_str(&json_text).expect("valid json");
        let md =
            fs::read_to_string(rev_dir.join("audio-callback-tails-summary.md")).expect("markdown");
        let published_attempt = json["attempt_id"].as_str().expect("attempt_id");
        let published_note = json["note"].as_str().expect("note");
        let published_ms = json["duration_ms"].as_u64().expect("duration_ms");
        assert!(md.contains(&format!("- Attempt: `{published_attempt}`")));
        assert!(md.contains(published_note));
        assert!(md.contains(&format!("| {published_ms} |")));

        #[cfg(unix)]
        {
            let outside = dir.path().join("outside.json");
            fs::write(&outside, "keep").expect("outside");
            let sym_dir = dir.path().join("sym-rev");
            fs::create_dir(&sym_dir).expect("sym_dir");
            std::os::unix::fs::symlink(&outside, sym_dir.join("audio-callback-tails-summary.json"))
                .expect("symlink");
            assert!(
                write_callback_tail(
                    &sym_dir,
                    &CallbackTailSummary {
                        revision: "deadbeef",
                        attempt_id: "attempt-sym",
                        status: Status::Clean,
                        duration_ms: 1,
                        note: None,
                    },
                )
                .is_err()
            );
            assert_eq!(fs::read_to_string(&outside).expect("read"), "keep");
        }
    }
}
