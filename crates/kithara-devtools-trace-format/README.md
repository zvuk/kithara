<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-trace-format.svg)](https://crates.io/crates/kithara-devtools-trace-format)
[![docs.rs](https://docs.rs/kithara-devtools-trace-format/badge.svg)](https://docs.rs/kithara-devtools-trace-format)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-trace-format

Versioned architecture trace records and a JSONL writer. Runtime scenarios depend
on this format crate without building the devtools command infrastructure.

```rust
use kithara_devtools_trace_format::{TraceRecord, TraceWriter};

let path = std::env::temp_dir().join(format!(
    "kithara-trace-readme-{}.jsonl",
    std::process::id()
));
let mut writer = TraceWriter::create(&path).expect("trace file");
let record: TraceRecord = serde_json::from_str(
    r#"{"schema_version":1,"sequence":1,"kind":"event","name":"queue.append"}"#,
)
.expect("trace record");
writer.write(&record).expect("write record");
writer.finish().expect("flush trace");
assert!(std::fs::read_to_string(&path).expect("read trace").contains("queue.append"));
let _ = std::fs::remove_file(&path);
```

The schema version, optional record fields, and IO errors are retained from the
architecture trace format. Devtools owns importing, correlation, source matching,
and graph rendering. See the [architecture trace contract](https://github.com/zvuk/kithara/wiki/kithara-devtools).
