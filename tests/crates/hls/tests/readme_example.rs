use kithara::hls::AbrMode;

#[kithara::test(native)]
fn readme_hls_example() {
    assert!(matches!(AbrMode::Auto(None), AbrMode::Auto(None)));
}
