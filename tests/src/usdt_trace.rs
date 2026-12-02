pub use kithara_test_utils::test::usdt::{
    ProbeEvent, Scope, count, events, events_of, last, recorded, scope,
};
use sha2::{Digest, Sha256};

/// Write the original native tape with captured wall offsets and its SHA-256 digest.
pub fn write_jsonl(
    events: &[ProbeEvent],
    output: &mut impl std::io::Write,
) -> std::io::Result<String> {
    let mut digest = Sha256::new();
    if let Some(origin) = events.iter().map(|event| event.wall_time).min() {
        for (index, event) in events.iter().enumerate() {
            let elapsed = event.wall_time.duration_since(origin).as_nanos();
            let mut line = serde_json::to_vec(&serde_json::json!({
                "index": index,
                "probe": event.probe,
                "target": event.target,
                "file": event.file,
                "line": event.line,
                "thread": format!("{:?}", event.thread),
                "wall_ns": elapsed,
                "fields": event.fields().collect::<Vec<_>>(),
            }))?;
            line.push(b'\n');
            output.write_all(&line)?;
            digest.update(&line);
        }
    }
    Ok(hex::encode(digest.finalize()))
}
