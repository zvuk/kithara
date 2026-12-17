#[cfg(target_os = "ios")]
mod platform {
    use kithara::assets::StorageBackend;

    pub(crate) fn default_backend() -> StorageBackend {
        kithara_apple::foundation::filesystem::prepare_documents_directory("Files/Kithara")
            .map_or_else(StorageBackend::default, |root| StorageBackend::Disk {
                root,
            })
    }
}

#[cfg(not(target_os = "ios"))]
mod platform {
    use kithara::assets::StorageBackend;

    pub(crate) fn default_backend() -> StorageBackend {
        StorageBackend::default()
    }
}

pub(super) use platform::default_backend;

#[cfg(all(test, target_os = "ios"))]
mod ios_tests {
    #[kithara::test(native, platform = ios)]
    fn storage_uses_the_ios_documents_directory() {
        let kithara::assets::StorageBackend::Disk { root } = super::default_backend() else {
            panic!("iOS storage must use a disk backend");
        };
        assert!(
            root.ends_with("Documents/Files/Kithara"),
            "{}",
            root.display()
        );
        assert!(root.is_dir(), "{}", root.display());
    }
}

#[cfg(all(test, not(target_os = "ios")))]
mod tests {
    use kithara::assets::StorageBackend;

    use crate::asset::FfiAssetStore;

    #[kithara::test]
    fn platform_default_root_is_preserved() {
        let store = FfiAssetStore::for_test();
        let StorageBackend::Disk { root } = StorageBackend::default() else {
            panic!("native storage defaults to disk");
        };
        assert_eq!(store.handle().expect("open fixture store").root_dir(), root);
    }
}
