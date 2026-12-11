use std::path::PathBuf;

use kithara::{
    assets::{AssetLayout, AssetResource, AssetSource},
    platform::sync::Arc,
};
use url::Url;

use crate::layout::{FfiAssetLayout, FfiAssetResource, FfiAssetSource};

/// Adapts a foreign layout to the core layout contract.
#[derive(derive_more::Debug)]
#[debug("ForeignLayout {{ .. }}")]
pub(crate) struct ForeignLayout(Arc<dyn FfiAssetLayout>);

impl ForeignLayout {
    pub(crate) fn new(layout: Arc<dyn FfiAssetLayout>) -> Self {
        Self(layout)
    }
}

impl AssetLayout for ForeignLayout {
    fn path(&self, resource: &AssetResource) -> String {
        let resource = match resource {
            AssetResource::Source { extension } => FfiAssetResource::Source {
                extension: extension.clone(),
            },
            AssetResource::Url(url) => FfiAssetResource::Url {
                url: url.as_str().to_string(),
            },
            AssetResource::Named { namespace, name } => FfiAssetResource::Named {
                namespace: namespace.clone(),
                name: name.clone(),
            },
            _ => return String::new(),
        };
        self.0.path(resource)
    }

    fn root(&self, source: &AssetSource) -> String {
        let source = match source {
            AssetSource::Remote { url, discriminator } => FfiAssetSource::Remote {
                url: url.as_str().to_string(),
                discriminator: discriminator.clone(),
            },
            AssetSource::Local { path } => {
                let Some(path) = path.to_str() else {
                    return String::new();
                };
                FfiAssetSource::Local {
                    path: path.to_string(),
                }
            }
            _ => return String::new(),
        };
        self.0.root(source)
    }
}

/// Adapts a Rust-owned core layout to the foreign-capable FFI contract.
pub(crate) struct NativeLayout(Arc<dyn AssetLayout>);

impl NativeLayout {
    pub(crate) fn new(layout: Arc<dyn AssetLayout>) -> Self {
        Self(layout)
    }
}

impl FfiAssetLayout for NativeLayout {
    fn path(&self, resource: FfiAssetResource) -> String {
        let resource = match resource {
            FfiAssetResource::Source { extension } => AssetResource::Source { extension },
            FfiAssetResource::Url { url } => {
                let Ok(url) = Url::parse(&url) else {
                    return String::new();
                };
                AssetResource::Url(url)
            }
            FfiAssetResource::Named { namespace, name } => AssetResource::Named { namespace, name },
        };
        self.0.path(&resource)
    }

    fn root(&self, source: FfiAssetSource) -> String {
        let source = match source {
            FfiAssetSource::Remote { url, discriminator } => {
                let Ok(url) = Url::parse(&url) else {
                    return String::new();
                };
                AssetSource::Remote { url, discriminator }
            }
            FfiAssetSource::Local { path } => AssetSource::Local {
                path: PathBuf::from(path),
            },
        };
        self.0.root(&source)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use kithara::assets::{
        AcquisitionResult, AssetLayoutRegistry, AssetsError, ReadSide, ResourceAcquisition,
        StorageBackend, WriteSide,
    };
    use tempfile::tempdir;
    use unimock::{MockFn, Unimock, matching};
    use url::Url;

    use super::*;
    use crate::{
        layout::FfiAssetLayoutMock,
        pools::{self, FfiPools, FfiStore},
    };

    fn url(s: &str) -> Url {
        Url::parse(s).expect("valid test URL")
    }

    fn layout<L: FfiAssetLayout + 'static>(layout: L) -> Arc<dyn AssetLayout> {
        Arc::new(ForeignLayout::new(Arc::new(layout)))
    }

    struct EchoLayout;

    impl FfiAssetLayout for EchoLayout {
        fn path(&self, resource: FfiAssetResource) -> String {
            match resource {
                FfiAssetResource::Source { extension } => format!("source:{extension}"),
                FfiAssetResource::Url { url } => format!("url:{url}"),
                FfiAssetResource::Named { namespace, name } => {
                    format!("named:{namespace}:{name}")
                }
            }
        }

        fn root(&self, source: FfiAssetSource) -> String {
            match source {
                FfiAssetSource::Remote { url, discriminator } => {
                    format!(
                        "remote:{url}:{}",
                        discriminator.as_deref().unwrap_or("none")
                    )
                }
                FfiAssetSource::Local { path } => format!("local:{path}"),
            }
        }
    }

    #[kithara::test]
    fn foreign_layout_receives_every_source_variant() {
        let layout = ForeignLayout::new(Arc::new(EchoLayout));
        let remote = AssetSource::Remote {
            url: url("https://example.com/track.mp3?token=secret"),
            discriminator: Some("quality".to_string()),
        };
        let local = AssetSource::Local {
            path: PathBuf::from("/music/track.flac"),
        };

        assert_eq!(
            layout.root(&remote),
            "remote:https://example.com/track.mp3?token=secret:quality"
        );
        assert_eq!(layout.root(&local), "local:/music/track.flac");
    }

    #[kithara::test]
    fn foreign_layout_receives_every_resource_variant() {
        let layout = ForeignLayout::new(Arc::new(EchoLayout));

        assert_eq!(
            layout.path(&AssetResource::Source {
                extension: "mp3".to_string(),
            }),
            "source:mp3"
        );
        assert_eq!(
            layout.path(&AssetResource::Url(url(
                "https://example.com/hls/seg.m4s?part=2"
            ))),
            "url:https://example.com/hls/seg.m4s?part=2"
        );
        assert_eq!(
            layout.path(&AssetResource::Named {
                namespace: "analysis".to_string(),
                name: "waveform.json".to_string(),
            }),
            "named:analysis:waveform.json"
        );
    }

    fn write_commit(acquisition: ResourceAcquisition<FfiPools>, data: &[u8]) {
        let AcquisitionResult::Pending(writer) = acquisition else {
            panic!("expected a pending writer");
        };
        writer.write_at(0, data).expect("write resource");
        writer
            .commit(Some(data.len() as u64))
            .expect("commit resource");
    }

    #[kithara::test]
    fn foreign_layout_callbacks_only_mint_scope_and_key() {
        const PAYLOAD: &[u8] = b"payload";

        struct CountingLayout {
            root_calls: Arc<AtomicUsize>,
            path_calls: Arc<AtomicUsize>,
        }

        impl FfiAssetLayout for CountingLayout {
            fn root(&self, _source: FfiAssetSource) -> String {
                self.root_calls.fetch_add(1, Ordering::Relaxed);
                "callback-root".to_string()
            }

            fn path(&self, _resource: FfiAssetResource) -> String {
                self.path_calls.fetch_add(1, Ordering::Relaxed);
                "callback/resource.bin".to_string()
            }
        }

        let root_calls = Arc::new(AtomicUsize::new(0));
        let path_calls = Arc::new(AtomicUsize::new(0));
        let store = FfiStore::builder(pools::build().expect("valid FFI pool policy"))
            .backend(StorageBackend::Memory)
            .layouts(AssetLayoutRegistry::new(layout(CountingLayout {
                root_calls: Arc::clone(&root_calls),
                path_calls: Arc::clone(&path_calls),
            })))
            .build();
        let resource_url = url("https://example.com/audio.mp3");
        let source = AssetSource::Remote {
            url: resource_url.clone(),
            discriminator: None,
        };

        let scope = store.scope::<CountingLayout>(&source).expect("valid scope");
        assert_eq!(root_calls.load(Ordering::Relaxed), 1);
        assert_eq!(path_calls.load(Ordering::Relaxed), 0);

        let cloned_scope = scope.clone();
        assert_eq!(root_calls.load(Ordering::Relaxed), 1);
        assert_eq!(path_calls.load(Ordering::Relaxed), 0);
        drop(cloned_scope);

        let key = scope
            .key(&AssetResource::Url(resource_url))
            .expect("valid key");
        assert_eq!(root_calls.load(Ordering::Relaxed), 1);
        assert_eq!(path_calls.load(Ordering::Relaxed), 1);

        store
            .resource_state(&key)
            .expect("inspect missing resource");
        assert!(store.available_ranges(&key).is_empty());

        write_commit(
            store
                .acquire_resource(&key, None)
                .expect("acquire resource"),
            PAYLOAD,
        );
        store
            .resource_state(&key)
            .expect("inspect committed resource");
        assert!(store.contains_range(&key, 0..PAYLOAD.len() as u64));
        assert!(!store.available_ranges(&key).is_empty());

        let reopened = store.open_resource(&key, None).expect("reopen resource");
        let mut bytes = [0; PAYLOAD.len()];
        assert_eq!(
            reopened.read_at(0, &mut bytes).expect("first read"),
            PAYLOAD.len()
        );
        assert_eq!(
            reopened.read_at(0, &mut bytes).expect("second read"),
            PAYLOAD.len()
        );
        assert_eq!(bytes.as_slice(), PAYLOAD);
        store
            .open_resource(&key, None)
            .expect("reopen resource again");
        let AcquisitionResult::Ready(_) = store
            .acquire_resource(&key, None)
            .expect("reacquire resource")
        else {
            panic!("committed resource must be ready");
        };

        assert_eq!(root_calls.load(Ordering::Relaxed), 1);
        assert_eq!(path_calls.load(Ordering::Relaxed), 1);
    }

    #[kithara::test(native, timeout(kithara::platform::time::Duration::from_secs(5)))]
    fn foreign_layout_dictates_real_on_disk_root_and_path() {
        struct FixedLayout;

        impl FfiAssetLayout for FixedLayout {
            fn root(&self, _source: FfiAssetSource) -> String {
                "foreign-root".to_string()
            }

            fn path(&self, resource: FfiAssetResource) -> String {
                let FfiAssetResource::Url { url } = resource else {
                    panic!("expected URL resource");
                };
                let leaf = url.rsplit('/').next().unwrap_or("res");
                format!("custom/{leaf}")
            }
        }

        let dir = tempdir().expect("tempdir");
        let store = FfiStore::builder(pools::build().expect("valid FFI pool policy"))
            .backend(StorageBackend::Disk {
                root: dir.path().into(),
            })
            .layouts(AssetLayoutRegistry::new(layout(FixedLayout)))
            .build();

        let resource_url = url("https://example.com/audio.mp3");
        let source = AssetSource::Remote {
            url: resource_url.clone(),
            discriminator: Some("root".to_string()),
        };
        let scope = store.scope::<FixedLayout>(&source).expect("valid scope");
        let key = scope
            .key(&AssetResource::Url(resource_url))
            .expect("valid key");
        write_commit(
            scope.store().acquire_resource(&key, None).expect("acquire"),
            b"payload",
        );

        assert!(dir.path().join("foreign-root/custom/audio.mp3").exists());
    }

    #[kithara::test(native, timeout(kithara::platform::time::Duration::from_secs(5)))]
    #[case("../escape")]
    #[case("/absolute/path")]
    #[case("")]
    #[case("dir/../escape")]
    fn hostile_foreign_path_is_rejected(#[case] hostile: &'static str) {
        let layout = layout(Unimock::new((
            FfiAssetLayoutMock::root
                .each_call(matching!(_))
                .returns("foreign-root".to_string()),
            FfiAssetLayoutMock::path
                .each_call(matching!(_))
                .returns(hostile.to_string()),
        )));
        let store = FfiStore::builder(pools::build().expect("valid FFI pool policy"))
            .backend(StorageBackend::Memory)
            .layouts(AssetLayoutRegistry::new(layout))
            .build();
        let resource_url = url("https://example.com/audio.mp3");
        let source = AssetSource::Remote {
            url: resource_url.clone(),
            discriminator: None,
        };
        let scope = store.scope::<Unimock>(&source).expect("valid scope");
        let error = scope
            .key(&AssetResource::Url(resource_url))
            .expect_err("hostile path must be rejected");

        assert!(matches!(error, AssetsError::InvalidKey));
    }

    #[kithara::test]
    #[case("../escape")]
    #[case("/absolute")]
    #[case("")]
    #[case("nested/root")]
    fn hostile_foreign_root_is_rejected(#[case] hostile: &'static str) {
        let store = FfiStore::builder(pools::build().expect("valid FFI pool policy"))
            .backend(StorageBackend::Memory)
            .layouts(AssetLayoutRegistry::new(layout(Unimock::new(
                FfiAssetLayoutMock::root
                    .each_call(matching!(_))
                    .returns(hostile.to_string()),
            ))))
            .build();
        let error = store
            .scope::<Unimock>(&AssetSource::Remote {
                url: url("https://example.com/audio.mp3"),
                discriminator: None,
            })
            .expect_err("hostile root must be rejected");

        assert!(matches!(error, AssetsError::InvalidKey));
    }

    #[cfg(unix)]
    mod unix {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};

        use super::{super::*, *};

        #[kithara::test]
        fn non_utf8_local_source_is_rejected_without_lossy_conversion() {
            let path = PathBuf::from(OsString::from_vec(vec![b'/', 0xff]));
            let source = AssetSource::Local { path };
            // An unstubbed `Unimock` panics on any call, so reaching the foreign
            // delegate at all fails the test.
            let store = FfiStore::builder(pools::build().expect("valid FFI pool policy"))
                .backend(StorageBackend::Memory)
                .layouts(AssetLayoutRegistry::new(layout(Unimock::new(()))))
                .build();
            let error = store
                .scope::<Unimock>(&source)
                .expect_err("non-UTF-8 source must be rejected");

            assert!(matches!(error, AssetsError::InvalidKey));
        }
    }
}
