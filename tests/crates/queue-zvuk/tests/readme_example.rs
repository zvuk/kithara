use ::kithara::drm::UniqueBinaryCipher;
use bytes::Bytes;
use kithara_integration_tests::kithara;

#[kithara::test(native)]
fn readme_queue_zvuk_example() {
    let cipher = UniqueBinaryCipher::new("test-key");
    let input = Bytes::from_static(&[1_u8; 16]);
    let first = cipher.decrypt(&input);
    let second = cipher.decrypt(&input);
    assert_eq!(first.len(), 16);
    assert_ne!(first, input);
    assert_eq!(first, second);
}
