fn canonical_id(value: impl std::fmt::Display) -> String {
    let suffix: String = value
        .to_string()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect();
    format!("case_{}", suffix.to_ascii_lowercase())
}
