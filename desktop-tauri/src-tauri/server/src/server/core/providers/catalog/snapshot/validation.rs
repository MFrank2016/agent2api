use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::server::core::account_store::AccountStore;

pub(crate) struct ValidationSnapshot {
    pub available: bool,
    pub models: Vec<String>,
}

pub(crate) struct ValidationCache {
    key: super::CatalogCacheKey,
    built_at: Instant,
    snapshot: Arc<ValidationSnapshot>,
}

pub(crate) fn snapshot(store: &AccountStore, cache: &Mutex<Option<ValidationCache>>) -> Arc<ValidationSnapshot> {
    let current = super::CatalogCacheKey::capture(store);
    if let Ok(cached) = cache.lock() {
        if let Some(cached) = cached.as_ref().filter(|cached| {
            cached.key.fresh(&current, cached.built_at.elapsed())
        }) {
            return cached.snapshot.clone();
        }
    }
    let (available, models) = super::super::view::validation_catalog(store);
    let snapshot = Arc::new(ValidationSnapshot { available, models });
    if current.same_source(&super::CatalogCacheKey::capture(store)) {
        if let Ok(mut cached) = cache.lock() {
            *cached = Some(ValidationCache {
                key: current,
                built_at: Instant::now(),
                snapshot: snapshot.clone(),
            });
        }
    }
    snapshot
}
