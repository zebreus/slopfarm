//! The lists that providers publish for their keys: their models and, for some, their
//! prices. A list is fetched when it is first needed, which waits for it, and again in
//! the background once it is 10 minutes old; a failed fetch keeps the list from before
//! and is tried again after a minute. The store keeps each list as fetched last, so that
//! it is there at start.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::BoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use slopfarm_upstream::Client;

use crate::cache::{Cache, Fetch, Latest};
use crate::gateway::Provider;
use crate::journal::Store;

/// How long a list counts as current.
const CURRENT: Duration = Duration::from_secs(600);
/// How long after a failed fetch the list is fetched again.
const RETRY: Duration = Duration::from_secs(60);
/// How long a caller waits for a list that has not come yet.
const WAIT: Duration = Duration::from_secs(10);

/// How a list is fetched with a provider's client.
pub(crate) type Fetcher<T> = fn(Arc<Client>) -> BoxFuture<'static, Result<T, slopfarm_upstream::Error>>;

/// One list of each provider, kept in a table of the store.
#[derive(Debug)]
pub(crate) struct Lists<T> {
    /// `model_lists` or `price_lists`.
    table: &'static str,
    fetch: Fetcher<T>,
    store: Store,
    lists: HashMap<Arc<str>, Arc<Cache<Arc<T>>>>,
}

impl<T: Serialize + DeserializeOwned + Send + Sync + 'static> Lists<T> {
    /// The lists of `providers`, as `table` keeps them, fetched with `fetch`.
    pub(crate) async fn new<'a>(
        table: &'static str,
        fetch: Fetcher<T>,
        providers: impl Iterator<Item = &'a Arc<Provider>>,
        store: Store,
    ) -> Self {
        let mut stored = store.lists::<T>(table).await.unwrap_or_else(|error| {
            tracing::warn!(%error, table, "cannot read the stored lists");
            HashMap::new()
        });
        let lists = providers
            .map(|provider| {
                let list = stored.remove(&*provider.name).map(|(at, list)| (at, Arc::new(list)));
                let due = list.as_ref().map_or(UNIX_EPOCH, |(at, _)| *at + CURRENT);
                (provider.name.clone(), Cache::new(list, due))
            })
            .collect();
        Self {
            table,
            fetch,
            store,
            lists,
        }
    }

    /// The provider's list as fetched last. Fetches it when it is due, and waits for it
    /// while there is none.
    pub(crate) async fn get(&self, provider: &Arc<Provider>) -> Latest<Arc<T>> {
        let Some(list) = self.lists.get(&provider.name) else {
            return Latest::default();
        };
        let fetch = |_| {
            let fetching = (self.fetch)(provider.client.get());
            let (table, store, name) = (self.table, self.store.clone(), provider.name.clone());
            async move {
                let fetched = fetching.await.map_err(|e| e.to_string());
                match &fetched {
                    Ok(list) => {
                        if let Err(error) = store.save_list(table, &name, SystemTime::now(), list).await {
                            tracing::warn!(%error, provider = &*name, table, "cannot store the list");
                        }
                    }
                    Err(error) => tracing::warn!(%error, provider = &*name, table, "cannot fetch the list"),
                }
                Fetch {
                    next: if fetched.is_ok() { CURRENT } else { RETRY },
                    value: fetched.map(Arc::new),
                }
            }
        };
        list.wait(fetch, WAIT).await
    }

    /// The provider's list as fetched last, without fetching.
    pub(crate) fn latest(&self, provider: &str) -> Latest<Arc<T>> {
        self.lists.get(provider).map(|list| list.latest()).unwrap_or_default()
    }

    /// Each provider's list as fetched last, by provider.
    pub(crate) fn all(&self) -> impl Iterator<Item = (&Arc<str>, Latest<Arc<T>>)> {
        self.lists.iter().map(|(provider, list)| (provider, list.latest()))
    }

    /// The cache of a provider's list.
    #[cfg(test)]
    pub(crate) fn cache(&self, provider: &str) -> &Arc<Cache<Arc<T>>> {
        &self.lists[provider]
    }
}
