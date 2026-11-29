use kithara::decode::GaplessMode;

#[kithara::test(native)]
fn readme_decode_example() {
    assert_eq!(GaplessMode::CodecPriming, GaplessMode::CodecPriming);
}
