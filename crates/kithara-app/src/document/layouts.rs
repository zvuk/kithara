use kithara::{
    assets::{AssetLayout, AssetLayoutRegistry, AssetResource, AssetSource},
    file::File,
    hls::Hls,
    platform::sync::Arc,
    play::policy::{QueryIdentityLayout, QueryIdentityRule, domain_matches},
};
use url::Url;

use super::schema::{Assets, Drm};
use crate::pools::AppPools;

/// Build the shared media-identity registry the asset store reads. Ordered
/// rules, first match wins; file and HLS share one layout, so the same track
/// resolves to the same asset root either way.
#[must_use]
pub(crate) fn asset_layouts(assets: &Assets, drm: &Drm) -> AssetLayoutRegistry {
    let layout = Arc::new(DrmIdentityLayout {
        query: QueryIdentityLayout::new(
            assets
                .cache_identity
                .iter()
                .map(|rule| QueryIdentityRule::new(&rule.domains, &rule.query_parameters)),
        ),
        drm: drm.clone(),
    }) as Arc<dyn AssetLayout>;

    AssetLayoutRegistry::default()
        .with::<File<AppPools>>(Arc::clone(&layout))
        .with::<Hls<AppPools>>(layout)
}

#[derive(derive_more::Debug)]
struct DrmIdentityLayout {
    query: QueryIdentityLayout,
    #[debug(skip)]
    drm: Drm,
}

impl DrmIdentityLayout {
    fn identity(&self, url: &Url, discriminator: Option<&str>) -> Option<String> {
        let provider = url.host_str().and_then(|host| {
            self.drm.providers.iter().find(|provider| {
                provider
                    .domains
                    .iter()
                    .any(|domain| domain_matches(domain, host))
            })
        })?;
        Some(self.query.root(&AssetSource::Remote {
            url: url.clone(),
            discriminator: Some(format!(
                "drm:{}:{}:{:?}:{}:{discriminator:?}",
                provider.cipher_key.len(),
                provider.cipher_key,
                provider.seed.alphabet,
                provider.seed.length,
            )),
        }))
    }
}

impl AssetLayout for DrmIdentityLayout {
    fn path(&self, resource: &AssetResource) -> String {
        let path = self.query.path(resource);
        if let AssetResource::Url(url) = resource
            && let Some(identity) = self.identity(url, None)
        {
            return format!("~drm/{identity}/{path}");
        }
        path
    }

    fn root(&self, source: &AssetSource) -> String {
        if let AssetSource::Remote { url, discriminator } = source
            && let Some(identity) = self.identity(url, discriminator.as_deref())
        {
            return identity;
        }
        self.query.root(source)
    }
}

#[cfg(test)]
mod tests {
    use kithara::assets::{AssetResource, AssetSource, ResourceKey, StorageBackend};
    use url::Url;

    use super::asset_layouts;
    #[cfg(feature = "zvuk")]
    use crate::baked::BAKED_DOCUMENT;
    use crate::{
        document::schema::{Document, SeedAlphabet, SeedSpec},
        pools::{self, AppPools, AppStore},
    };

    fn source(host: &str, id: &str, expires: &str) -> AssetSource {
        AssetSource::Remote {
            url: Url::parse(&format!(
                "https://{host}/track/streamhq?id={id}&expires={expires}"
            ))
            .expect("valid source URL"),
            discriminator: None,
        }
    }

    fn cached_key(
        cipher: &str,
        seed: SeedSpec,
        source_host: &str,
        key_host: &str,
        discriminator: Option<&str>,
    ) -> ResourceKey {
        let mut document: Document = serde_yaml_ng::from_str(&format!(
            "drm:\n  providers:\n    - name: test\n      domains: [example.com, '*.example.com']\n      cipher_key: {cipher}\n"
        ))
        .unwrap();
        document.drm.providers[0].seed = seed;
        let store = AppStore::builder(pools::build(&pools::PoolsSection::default()).unwrap())
            .backend(StorageBackend::Memory)
            .layouts(asset_layouts(&document.assets, &document.drm))
            .build();
        let scope = store
            .scope::<kithara::hls::Hls<AppPools>>(&AssetSource::Remote {
                url: Url::parse(&format!("https://{source_host}/master.m3u8")).unwrap(),
                discriminator: discriminator.map(str::to_owned),
            })
            .unwrap();
        scope
            .key(&AssetResource::Url(
                Url::parse(&format!("https://{key_host}/key")).unwrap(),
            ))
            .unwrap()
    }

    fn assert_query_identity_separates_tracks(document: &Document, host: &str) {
        let store = AppStore::builder(
            pools::build(&pools::PoolsSection::default()).expect("valid app pool policy"),
        )
        .backend(StorageBackend::Memory)
        .layouts(asset_layouts(&document.assets, &document.drm))
        .build();
        let first = source(host, "27390231", "100");
        let renewed = source(host, "27390231", "200");
        let second = source(host, "151585912", "100");

        let file_first = store
            .scope::<kithara::file::File<AppPools>>(&first)
            .expect("first file scope");
        let file_renewed = store
            .scope::<kithara::file::File<AppPools>>(&renewed)
            .expect("renewed file scope");
        let file_second = store
            .scope::<kithara::file::File<AppPools>>(&second)
            .expect("second file scope");
        let hls_first = store
            .scope::<kithara::hls::Hls<AppPools>>(&first)
            .expect("first HLS scope");
        let hls_renewed = store
            .scope::<kithara::hls::Hls<AppPools>>(&renewed)
            .expect("renewed HLS scope");
        let hls_second = store
            .scope::<kithara::hls::Hls<AppPools>>(&second)
            .expect("second HLS scope");

        assert_eq!(file_first.asset_root(), file_renewed.asset_root());
        assert_ne!(file_first.asset_root(), file_second.asset_root());
        assert_eq!(hls_first.asset_root(), hls_renewed.asset_root());
        assert_ne!(hls_first.asset_root(), hls_second.asset_root());
    }

    #[kithara::test(native)]
    fn document_query_identity_separates_tracks_without_splitting_renewed_urls() {
        let document: Document = serde_yaml_ng::from_str(
            "assets:\n  cache_identity:\n    - domains: [cdn.example.test]\n      query_parameters: [id]\n",
        )
        .expect("the cache-identity document parses");
        assert_query_identity_separates_tracks(&document, "cdn.example.test");
    }

    #[kithara::test(native)]
    #[cfg(feature = "zvuk")]
    fn baked_zvuk_document_query_identity_separates_tracks_without_splitting_renewed_urls() {
        let document: Document =
            serde_yaml_ng::from_str(BAKED_DOCUMENT).expect("the baked document parses");
        assert_query_identity_separates_tracks(&document, "cdn-edge.zvq.me");
    }

    #[kithara::test(native)]
    fn changing_the_cipher_cannot_reuse_a_processed_key() {
        let cached_key = |cipher: &str, host: &str, discriminator: Option<&str>| {
            cached_key(cipher, SeedSpec::default(), host, host, discriminator)
        };

        for host in ["example.com", "cdn.example.com"] {
            let old = cached_key("old-cipher", host, None);
            let corrected = cached_key("corrected-cipher", host, None);
            assert_ne!(old, corrected, "a corrected cipher must refetch its key");
            assert_eq!(corrected, cached_key("corrected-cipher", host, None));
            assert_ne!(
                corrected,
                cached_key("corrected-cipher", host, Some("other"))
            );
        }
        assert_eq!(
            cached_key("old-cipher", "unrelated.test", None),
            cached_key("corrected-cipher", "unrelated.test", None)
        );
    }

    #[kithara::test(native)]
    #[case::cross_domain_cipher(
        "unrelated.test",
        "example.com",
        "corrected-cipher",
        SeedSpec::default()
    )]
    #[case::cross_domain_length("unrelated.test", "example.com", "old-cipher", SeedSpec { length: 16, ..SeedSpec::default() })]
    #[case::cross_domain_alphabet("unrelated.test", "example.com", "old-cipher", SeedSpec { alphabet: SeedAlphabet::Alphanumeric, ..SeedSpec::default() })]
    #[case::source_cipher(
        "example.com",
        "unrelated.test",
        "corrected-cipher",
        SeedSpec::default()
    )]
    #[case::source_length("example.com", "unrelated.test", "old-cipher", SeedSpec { length: 16, ..SeedSpec::default() })]
    #[case::source_alphabet("example.com", "unrelated.test", "old-cipher", SeedSpec { alphabet: SeedAlphabet::Alphanumeric, ..SeedSpec::default() })]
    fn processing_changes_isolate_cross_domain_keys(
        #[case] source_host: &str,
        #[case] key_host: &str,
        #[case] cipher: &str,
        #[case] seed: SeedSpec,
    ) {
        let previous = cached_key(
            "old-cipher",
            SeedSpec::default(),
            source_host,
            key_host,
            None,
        );
        let current = cached_key(cipher, seed.clone(), source_host, key_host, None);
        assert_ne!(
            previous, current,
            "processing changes must isolate cached keys"
        );
        assert_eq!(
            current,
            cached_key(cipher, seed, source_host, key_host, None)
        );
        assert!(!format!("{current:?}").contains(cipher));
    }
}
