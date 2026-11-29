use kithara::decode::GaplessMode;

#[kithara::test(native)]
fn readme_decode_gapless_example() {
    assert_eq!(GaplessMode::default(), GaplessMode::CodecPriming);
}
