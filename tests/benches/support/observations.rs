fn observe_allocator_identity(identity: &str) {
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
                    "policy": ALLOCATOR_POLICY,
                    "inner_backend": ALLOCATOR_POLICY,
                }
            }
        }),
    )
    .expect("write benchmark observation");
    Write::write_all(&mut file, b"\n").expect("terminate observation");
}
