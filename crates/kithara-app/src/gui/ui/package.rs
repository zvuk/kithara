use std::{path::Path, rc::Rc};

use kithara::ui::{
    builtin,
    error::UiDocError,
    ids::{ScreenRole, SourceUri},
    package::{PackageDoc, load_package},
    render::Skin,
    skin::load_skin,
    source::{FillDocument, Limits, MemResolver, OverlayResolver, SourceResolver},
    text::{TextDoc, parse_text},
};
use kithara_app_library::SECTIONS;

use super::{cache::DeckLayout, registry::Registry};
use crate::gui::{library::SourceAdditions, settings::SECTIONS as CORE_SECTIONS};

include!(concat!(env!("OUT_DIR"), "/ui_documents.rs"));

fn role(layout: DeckLayout) -> ScreenRole {
    ScreenRole(
        match layout {
            DeckLayout::Single => "deck-single",
            DeckLayout::Dual => "deck-dual",
        }
        .to_owned(),
    )
}

/// One loaded UI package: the documents it is read through, the screens it
/// answered for, and the skin and catalog it dresses them in.
///
/// Everything a host needs to draw this app comes from here. The window and
/// its pages cannot read from two different packages.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct Package {
    resolver: Box<dyn SourceResolver>,
    #[field(get, vis = "pub(in crate::gui)")]
    registry: Registry,
    screens: Screens,
    #[field(get, vis = "pub(in crate::gui)")]
    skin: Skin,
    #[field(get, vis = "pub(in crate::gui)")]
    text: TextDoc,
}

impl Package {
    /// The front slot of each overview band, and the overview it holds.
    const BANDS: [(&'static str, &'static str); 2] = [
        (
            "app-overview-band/front",
            "modules/app-overview.kmodule.ron",
        ),
        (
            "app-overview-band-single/front",
            "modules/app-overview-single.kmodule.ron",
        ),
    ];
    const MANIFEST: &'static str = "package.kpackage.ron";
    const MASTER: &'static str = "modules/app-master.kmodule.ron";
    const BLOCKS: [(&'static str, &'static str); 2] = [
        ("fx", "modules/app-master/fx.kmodule.ron"),
        ("rec", "modules/app-master/rec.kmodule.ron"),
    ];
    pub(crate) const REQUIRED: &'static [&'static str] = &[
        "deck.transport.toggle_play@deck=a",
        "deck.transport.seek_normalized@deck=a",
    ];

    pub(in crate::gui) fn document(&self, layout: DeckLayout) -> &str {
        self.screens.document(layout)
    }

    pub(in crate::gui) fn load(
        root: Option<&Path>,
        pages: SourceAdditions,
        limits: &Limits,
    ) -> Result<Rc<Self>, UiDocError> {
        match root {
            Some(root) => platform::read_folder(root, pages, limits),
            None => Self::read(embedded(), pages, limits),
        }
    }

    fn read<R: SourceResolver + 'static>(
        documents: R,
        pages: SourceAdditions,
        limits: &Limits,
    ) -> Result<Rc<Self>, UiDocError> {
        let SourceAdditions {
            fills,
            registry,
            texts,
        } = pages;
        let mut core = MemResolver::default();
        for section in CORE_SECTIONS
            .iter()
            .filter(|section| !section.keys.is_empty())
        {
            core.fill(
                SECTIONS,
                section.id,
                FillDocument::Path(section.document.to_owned()),
            );
        }
        for (band, waves) in Self::BANDS {
            for (member, document) in [("ov", waves), ("master", Self::MASTER)] {
                core.fill(band, member, FillDocument::Path(document.to_owned()));
            }
        }
        for (block, document) in Self::BLOCKS {
            core.fill(
                "app-master/blocks",
                block,
                FillDocument::Path(document.to_owned()),
            );
        }
        let resolver: Box<dyn SourceResolver> = Box::new(OverlayResolver::new(
            core,
            OverlayResolver::new(fills, documents),
        ));
        let manifest = load_package(resolver.as_ref(), Self::MANIFEST, limits)?;
        let screens = Screens::resolve(&manifest, resolver.as_ref())?;
        let mut text = catalog(resolver.as_ref(), &manifest)?;
        for document in texts {
            let origin = SourceUri(document.path.to_owned());
            text = text.merge(&parse_text(document.text, &origin)?, &origin)?;
        }
        let skin = dress(resolver.as_ref(), &manifest, &text)?;
        Ok(Rc::new(Self {
            resolver,
            registry,
            screens,
            skin,
            text,
        }))
    }

    pub(in crate::gui) fn resolver(&self) -> &dyn SourceResolver {
        self.resolver.as_ref()
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod platform {
    use std::{path::Path, rc::Rc};

    use kithara::ui::{
        error::UiDocError,
        ids::SourceUri,
        source::{FileResolver, Limits, OverlayResolver},
    };

    use super::{Package, SourceAdditions, embedded};

    pub(super) fn read_folder(
        root: &Path,
        pages: SourceAdditions,
        limits: &Limits,
    ) -> Result<Rc<Package>, UiDocError> {
        if !root.exists() {
            return Package::read(embedded(), pages, limits);
        }
        let files = FileResolver::new(root).map_err(|error| UiDocError::Unreadable {
            origin: SourceUri(root.display().to_string()),
            rel: String::new(),
            source: error,
        })?;
        Package::read(OverlayResolver::new(files, embedded()), pages, limits)
    }
}

#[cfg(target_arch = "wasm32")]
mod platform {
    use std::{io::ErrorKind, path::Path, rc::Rc};

    use kithara::ui::{error::UiDocError, ids::SourceUri, source::Limits};

    use super::{Package, SourceAdditions};

    pub(super) fn read_folder(
        root: &Path,
        _pages: SourceAdditions,
        _limits: &Limits,
    ) -> Result<Rc<Package>, UiDocError> {
        Err(UiDocError::Unreadable {
            origin: SourceUri(root.display().to_string()),
            rel: String::new(),
            source: ErrorKind::Unsupported.into(),
        })
    }
}

struct Screens {
    dual: String,
    single: String,
}

impl Screens {
    fn document(&self, layout: DeckLayout) -> &str {
        match layout {
            DeckLayout::Single => &self.single,
            DeckLayout::Dual => &self.dual,
        }
    }

    fn resolve(manifest: &PackageDoc, resolver: &dyn SourceResolver) -> Result<Self, UiDocError> {
        Ok(Self {
            dual: manifest.screen(resolver, &role(DeckLayout::Dual))?,
            single: manifest.screen(resolver, &role(DeckLayout::Single))?,
        })
    }
}

fn catalog(resolver: &dyn SourceResolver, manifest: &PackageDoc) -> Result<TextDoc, UiDocError> {
    let Some(rel) = manifest.text.as_deref() else {
        return Ok(builtin::text_doc().clone());
    };
    let loaded = resolver.load(None, rel)?;
    let extra = parse_text(&loaded.text, &loaded.uri)?;
    builtin::text_doc().merge(&extra, &loaded.uri)
}

fn dress(
    resolver: &dyn SourceResolver,
    manifest: &PackageDoc,
    text: &TextDoc,
) -> Result<Skin, UiDocError> {
    let Some(rel) = manifest.skin.as_deref() else {
        return Ok(builtin::skin().clone());
    };
    let document = load_skin(resolver, rel, &Limits::default())?;
    Skin::resolve(document, text, &SourceUri(rel.to_owned()), resolver)
}

pub(crate) fn embedded() -> MemResolver {
    let mut resolver = builtin::resolver();
    for (path, text) in DOCS {
        resolver.insert(path, text);
    }
    resolver
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::gui::test_fixture;

    mod consts {
        /// The toolkit documents this build ships its own version of.
        ///
        /// The application's own documents are read over the toolkit's, so one
        /// standing at a path the toolkit also ships replaces it. The menu and
        /// window row replace `ui.window.focus`, `ui.window.open`,
        /// `ui.window.close`, `ui.window.cycle_display`, `ui.window.hidden`,
        /// `ui.window.can_open`, `ui.settings.open`, and `ui.modules.title`.
        /// Those commands have no handler here and would fail. The module cell
        /// adds the app's shown, off and no-room status. The layout row, toggle
        /// row and hint row are taken from the toolkit rather than copied.
        pub(super) const REPLACED: [&str; 3] = [
            "modules/app-menu.kmodule.ron",
            "modules/app-menu/module-cell.kmodule.ron",
            "modules/app-menu/window-row.kmodule.ron",
        ];
    }

    #[kithara::test]
    fn this_build_replaces_only_the_toolkit_documents_it_means_to() {
        let toolkit = builtin::resolver();

        let replaced: Vec<&str> = DOCS
            .iter()
            .map(|(path, _)| *path)
            .filter(|path| toolkit.load(None, path).is_ok())
            .collect();

        assert_eq!(replaced, consts::REPLACED);
    }

    #[kithara::test]
    fn no_folder_reads_the_documents_this_build_carries() {
        let package = test_fixture::package(None).expect("the embedded package must load");

        for (path, text) in DOCS {
            let loaded = package
                .resolver()
                .load(None, path)
                .unwrap_or_else(|error| panic!("`{path}` must be readable: {error}"));
            assert_eq!(loaded.text, *text, "`{path}` must be the embedded copy");
        }
    }
}
