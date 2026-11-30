use std::fs;

use crate::testing::package;

#[test]
fn every_declared_leak_timeout_fails_the_test() {
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(package().join("../..").join(".config/nextest.toml"))
            .expect("nextest configuration"),
    )
    .expect("nextest TOML");
    let profiles = config["profile"].as_table().expect("nextest profiles");
    let mut checked = 0;
    for (name, profile) in profiles {
        let Some(timeout) = profile.get("leak-timeout") else {
            continue;
        };
        assert_eq!(
            timeout.get("result").and_then(toml::Value::as_str),
            Some("fail"),
            "profile `{name}` must fail tests whose output handles leak past its timeout"
        );
        checked += 1;
    }
    assert!(checked > 0, "a leak timeout policy must be declared");
}
