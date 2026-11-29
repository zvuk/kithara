use kithara::decode::LandingClock;

#[kithara::test(native)]
fn readme_decode_seek_example() {
    assert_ne!(LandingClock::Kept, LandingClock::Restarted);
}
