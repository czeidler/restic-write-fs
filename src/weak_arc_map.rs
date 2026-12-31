use std::collections::HashMap;
use std::sync::{Arc, Weak};

#[derive(Debug)]
pub struct WeakArcMap<T> {
    items: HashMap<String, Weak<T>>,
}

impl<T> WeakArcMap<T> {
    pub fn new() -> Self {
        Self {
            items: HashMap::new(),
        }
    }

    pub fn insert(&mut self, key: impl Into<String>, value: &Arc<T>) {
        self.items.insert(key.into(), Arc::downgrade(value));
    }

    pub fn get(&mut self, key: &str) -> Option<Arc<T>> {
        let weak = self.items.get(key)?;

        match weak.upgrade() {
            Some(arc) => Some(arc),
            None => {
                // Lazy cleanup: prune expired entry on cache miss
                self.items.remove(key);
                None
            }
        }
    }

    pub fn get_or_insert_with<F>(&mut self, key: impl Into<String>, f: F) -> Arc<T>
    where
        F: FnOnce() -> Arc<T>,
    {
        let key = key.into();
        if let Some(arc) = self.items.get(&key).and_then(Weak::upgrade) {
            return arc;
        }

        let arc = f();
        self.items.insert(key, Arc::downgrade(&arc));
        arc
    }

    pub fn cleanup(&mut self) {
        self.items.retain(|_, weak| weak.strong_count() > 0);
    }

    /// Moves the entry for `old_key` to `new_key` if it still points to `value`.
    pub fn rekey(&mut self, old_key: &str, new_key: impl Into<String>, value: &Arc<T>) {
        if let Some(weak) = self.items.get(old_key)
            && weak.ptr_eq(&Arc::downgrade(value))
        {
            self.items.remove(old_key);
        }
        self.items.insert(new_key.into(), Arc::downgrade(value));
    }

    /// Removes and returns all live entries whose key equals `prefix` or starts
    /// with `prefix/`.
    pub fn take_prefix(&mut self, prefix: &str) -> Vec<(String, Arc<T>)> {
        let nested = format!("{prefix}/");
        let keys: Vec<String> = self
            .items
            .keys()
            .filter(|key| key.as_str() == prefix || key.starts_with(&nested))
            .cloned()
            .collect();
        let mut entries = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(weak) = self.items.remove(&key)
                && let Some(arc) = weak.upgrade()
            {
                entries.push((key, arc));
            }
        }
        entries
    }
}
