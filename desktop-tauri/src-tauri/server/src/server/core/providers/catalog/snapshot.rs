use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

mod validation;

pub(crate) use validation::{ValidationCache, ValidationSnapshot};

use crate::server::config;
use crate::server::core::account_store::{AccountStore, RoutingSnapshot};

static GENERATION: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub(crate) struct CatalogCacheKey {
    generation: u64,
    accounts: Arc<RoutingSnapshot>,
    config: Arc<config::RuntimeConfig>,
}

impl CatalogCacheKey {
    pub(crate) fn new(
        generation: u64,
        accounts: Arc<RoutingSnapshot>,
        config: Arc<config::RuntimeConfig>,
    ) -> Self {
        Self { generation, accounts, config }
    }

    pub(crate) fn capture(store: &AccountStore) -> Self {
        Self {
            generation: generation(),
            accounts: store.routing_snapshot(),
            config: config::current_arc(),
        }
    }

    pub(crate) fn same_source(&self, other: &Self) -> bool {
        self.generation == other.generation
            && Arc::ptr_eq(&self.accounts, &other.accounts)
            && Arc::ptr_eq(&self.config, &other.config)
    }

    pub(crate) fn fresh(&self, current: &Self, elapsed: Duration) -> bool {
        super::catalog_fresh(self.generation, current.generation, elapsed)
            && Arc::ptr_eq(&self.accounts, &current.accounts)
            && Arc::ptr_eq(&self.config, &current.config)
    }

    pub(crate) fn available_providers(&self) -> &std::collections::HashSet<String> {
        &self.accounts.available_providers
    }
}

pub(crate) fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

pub(crate) fn invalidate() {
    GENERATION.fetch_add(1, Ordering::AcqRel);
    crate::server::core::panel_events::notify(crate::server::core::panel_events::Change::Accounts);
}

pub(crate) fn validation_snapshot(store: &AccountStore) -> std::sync::Arc<ValidationSnapshot> {
    validation::snapshot(store, store.validation_cache())
}

pub(crate) fn config_changed(before: &config::RuntimeConfig, after: &config::RuntimeConfig) -> bool {
    let keys = [crate::server::core::model_rules::KEY_MODEL_RULES,
        crate::server::core::custom_providers::KEY_CUSTOM_PROVIDERS, config::KEY_ROUTING_PROFILES,
        config::KEY_ROUTING_PROVIDER_PREFIXED_MODELS, config::web_tools::KEY];
    keys.iter().any(|key| before.raw().get(*key) != after.raw().get(*key))
}
