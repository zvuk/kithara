/// A value kept beside the key it was built from.
///
/// Keep the guard at the call site. Cache hits skip preparation, so this
/// holds no builder and accepts none. A caller asks whether the key still
/// holds, and only then builds.
#[derive(fieldwork::Fieldwork)]
#[derive_where::derive_where(Default)]
#[fieldwork(opt_in, get)]
pub struct CachedValue<K: PartialEq + Default, V> {
    #[field(get, vis = "pub")]
    key: K,
    value: Option<V>,
}

impl<K: PartialEq + Default, V> CachedValue<K, V> {
    /// Takes the new pair when the old one no longer answers. A matching key
    /// keeps its paired value, preventing a re-derived key from storing stale
    /// data.
    pub fn update(&mut self, key: K, value: Option<V>) {
        if self.value.is_none() || self.key != key {
            self.key = key;
            self.value = value;
        }
    }

    pub fn value(&self) -> Option<&V> {
        self.value.as_ref()
    }
}
