use kithara::broadcast::BroadcastConfigPatch;

#[kithara::test(native)]
fn readme_broadcast_example() {
    let patch = BroadcastConfigPatch::default();
    let _ = patch;
}
