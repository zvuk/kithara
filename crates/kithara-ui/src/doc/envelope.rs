use serde::{Deserialize, de::DeserializeOwned};

use super::ron_io;
use crate::{
    error::UiDocError,
    ids::{DocId, SourceUri},
};

pub const LAYOUT_VERSION: u32 = 1;
pub const MODULE_VERSION: u32 = 1;
pub const PACKAGE_VERSION: u32 = 1;
pub const SKIN_VERSION: u32 = 1;
pub const TEXT_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DocKind {
    Layout,
    Module,
    Package,
    Skin,
    Text,
}

impl DocKind {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Layout => "layout",
            Self::Module => "module",
            Self::Package => "package",
            Self::Skin => "skin",
            Self::Text => "text",
        }
    }
}

#[derive(Debug, Deserialize)]
struct EnvelopeProbe {
    id: DocId,
    schema: String,
    version: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct Envelope {
    pub id: DocId,
    pub kind: DocKind,
    pub version: u32,
}

/// Reads and validates a document envelope.
///
/// # Errors
/// Returns [`UiDocError`] when the RON, schema, or version is invalid.
pub fn probe(text: &str, origin: &SourceUri) -> Result<Envelope, UiDocError> {
    let raw: EnvelopeProbe =
        ron_io::options()
            .from_str(text)
            .map_err(|source| UiDocError::Syntax {
                origin: origin.clone(),
                source: Box::new(source),
            })?;
    check(raw.id, &raw.schema, raw.version, origin)
}

pub(crate) fn check(
    id: DocId,
    schema: &str,
    version: u32,
    origin: &SourceUri,
) -> Result<Envelope, UiDocError> {
    const LAYOUT_SCHEMA: &str = "kithara.layout";
    const MODULE_SCHEMA: &str = "kithara.module";
    const PACKAGE_SCHEMA: &str = "kithara.package";
    const SKIN_SCHEMA: &str = "kithara.skin";
    const TEXT_SCHEMA: &str = "kithara.text";

    let (kind, max) = if schema == LAYOUT_SCHEMA {
        (DocKind::Layout, LAYOUT_VERSION)
    } else if schema == MODULE_SCHEMA {
        (DocKind::Module, MODULE_VERSION)
    } else if schema == PACKAGE_SCHEMA {
        (DocKind::Package, PACKAGE_VERSION)
    } else if schema == SKIN_SCHEMA {
        (DocKind::Skin, SKIN_VERSION)
    } else if schema == TEXT_SCHEMA {
        (DocKind::Text, TEXT_VERSION)
    } else {
        return Err(UiDocError::UnknownSchema {
            origin: origin.clone(),
            schema: schema.to_owned(),
        });
    };
    if version == 0 || version > max {
        return Err(UiDocError::UnsupportedVersion {
            max,
            origin: origin.clone(),
            schema: schema.to_owned(),
            version,
        });
    }
    Ok(Envelope { id, kind, version })
}

/// Parses a document body after checking its envelope matches `kind`.
///
/// # Errors
/// Returns [`UiDocError`] when the RON, schema, version, or kind is invalid.
pub(crate) fn parse_doc<T>(text: &str, origin: &SourceUri, kind: DocKind) -> Result<T, UiDocError>
where
    T: DeserializeOwned,
{
    let envelope = probe(text, origin)?;
    if envelope.kind != kind {
        return Err(UiDocError::WrongDocKind {
            origin: origin.clone(),
            expected: kind.name(),
            found: envelope.kind.name(),
        });
    }
    ron_io::options()
        .from_str(text)
        .map_err(|source| UiDocError::Syntax {
            origin: origin.clone(),
            source: Box::new(source),
        })
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::text::TextDoc;

    fn origin() -> SourceUri {
        SourceUri("test.ktext.ron".into())
    }

    #[kithara::test]
    fn parse_doc_accepts_valid_ron_text() {
        let text = r#"(
            id: "sample",
            schema: "kithara.text",
            version: 1,
            entries: { "deck.transport.play": "PLAY" },
        )"#;
        let doc: TextDoc = parse_doc(text, &origin(), DocKind::Text).expect("valid text");
        assert_eq!(doc.get("deck.transport.play"), Some("PLAY"));
    }

    #[kithara::test]
    fn parse_doc_rejects_wrong_kind() {
        let text = r#"(id: "sample", schema: "kithara.text", version: 1, entries: {})"#;
        let error = parse_doc::<TextDoc>(text, &origin(), DocKind::Layout).unwrap_err();
        assert!(matches!(
            error,
            UiDocError::WrongDocKind {
                expected: "layout",
                found: "text",
                ..
            }
        ));
    }

    #[kithara::test]
    fn parse_doc_rejects_invalid_ron() {
        let error = parse_doc::<TextDoc>("not ron", &origin(), DocKind::Text).unwrap_err();
        assert!(matches!(error, UiDocError::Syntax { .. }));
    }
}
