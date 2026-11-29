use ::kithara::drm::DecryptContext;
use kithara_integration_tests::kithara;

#[kithara::test(native)]
fn readme_hls_keys_example() {
    let _ctx = DecryptContext::new([0_u8; 16], [0_u8; 16]);
}
