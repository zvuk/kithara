/// Append one JSON line naming the allocator behind `identity`.
///
/// `policy` and `inner_backend` both carry `allocator_policy` (`system` or
/// `mimalloc`). The record is skipped when `KITHARA_BENCH_OBSERVATIONS` is unset.
pub fn observe_allocator_identity(identity: &str, allocator_policy: &str) {
    use std::{env, fs::OpenOptions, io::Write};

    let Some(path) = env::var_os("KITHARA_BENCH_OBSERVATIONS") else {
        return;
    };
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open benchmark observations");
    serde_json::to_writer(
        &mut file,
        &serde_json::json!({
            "identity": identity,
            "observation": {
                "timing": {
                    "policy": allocator_policy,
                    "inner_backend": allocator_policy,
                }
            }
        }),
    )
    .expect("write benchmark observation");
    Write::write_all(&mut file, b"\n").expect("terminate observation");
}
