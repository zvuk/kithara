#[cfg(feature = "hls")]
mod inner {
    use std::{io, path::Path};

    use crate::store;

    /// The side-file store is reached by the families that package their own
    /// segments; the rest produce their bytes in one piece and never open it.
    pub(crate) struct BuildContext<'a> {
        namespace: &'a Path,
        asset_id: &'a str,
    }

    impl<'a> BuildContext<'a> {
        pub(crate) const fn new(namespace: &'a Path, asset_id: &'a str) -> Self {
            Self {
                namespace,
                asset_id,
            }
        }

        fn write_entry(&self, id: &str, ext: &str, bytes: &[u8]) -> io::Result<String> {
            if !store::has_entry(self.namespace, id, ext) {
                let _lock = store::lock_entry(self.namespace, id)?;
                if !store::has_entry(self.namespace, id, ext) {
                    store::write_entry(self.namespace, id, ext, bytes)?;
                }
            }
            Ok(format!("{id}.{ext}"))
        }

        pub(crate) fn store(&self, key: &str, ext: &str, bytes: &[u8]) -> io::Result<String> {
            let id = store::asset_id(self.asset_id, key);
            self.write_entry(&id, ext, bytes)
        }
    }

    #[cfg(feature = "remote")]
    mod remote {
        use std::{fs, io};

        use crate::store;

        impl super::BuildContext<'_> {
            pub(crate) fn store_content(
                &self,
                key: &str,
                ext: &str,
                bytes: &[u8],
            ) -> io::Result<String> {
                let id = store::formatted_asset_id(self.asset_id, key, bytes);
                self.write_entry(&id, ext, bytes)
            }

            pub(crate) fn read(&self, file: &str) -> io::Result<Vec<u8>> {
                fs::read(self.namespace.join(file))
            }
        }
    }
}

#[cfg(not(feature = "hls"))]
mod inner {
    use std::{marker::PhantomData, path::Path};

    pub(crate) struct BuildContext<'a>(PhantomData<&'a Path>);

    impl<'a> BuildContext<'a> {
        pub(crate) const fn new(_namespace: &'a Path, _asset_id: &'a str) -> Self {
            Self(PhantomData)
        }
    }
}

pub(crate) use inner::BuildContext;
