use kithara::effects::GainDb;

#[kithara::test(native)]
fn readme_effects_example() {
    let unity = GainDb::from(0.0);
    assert_eq!(f32::from(unity), 0.0);
}
