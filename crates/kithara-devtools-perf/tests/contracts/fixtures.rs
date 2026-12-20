use serde_json::{Value, json};

/// Build one-frame Gecko samples with a one-millisecond interval.
pub(crate) fn gecko_samples(stack: Value, cpu: Option<Value>, length: Option<usize>) -> Value {
    let mut profile = json!({
        "meta": {"interval": 1.0},
        "threads": [{
            "name": "worker",
            "samples": {},
            "stackTable": {"frame": [0], "prefix": [null]},
            "frameTable": {"func": [0]},
            "funcTable": {"name": [0]},
            "stringArray": ["worker"]
        }]
    });
    let samples = &mut profile["threads"][0]["samples"];
    samples["stack"] = stack;
    if let Some(cpu) = cpu {
        samples["threadCPUDelta"] = cpu;
    }
    if let Some(length) = length {
        samples["length"] = json!(length);
    }
    profile
}

/// Build one usable sample with the specified CPU measurement.
pub(crate) fn gecko_profile(cpu_delta: i64) -> Value {
    gecko_samples(json!([0]), Some(json!([cpu_delta])), None)
}
