use kithara_test_utils::kithara;

#[kithara::test(native)]
fn correctly_rounded_json_is_a_workspace_dependency_contract() {
    let manifest: toml::Value = toml::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../Cargo.toml"
    )))
    .expect("workspace manifest");
    let json = &manifest["workspace"]["dependencies"]["serde_json"];
    assert!(
        json.get("features")
            .and_then(toml::Value::as_array)
            .is_some_and(|features| features
                .iter()
                .any(|value| value.as_str() == Some("float_roundtrip"))),
        "workspace JSON must own correctly rounded number parsing"
    );
}
