//! The profile catalog the roles read, with the database's access rows laid over the snapshots.
//!
//! Profiles without `features` are served exactly as written. Rows are read again when their version moves, and a
//! failed read keeps the last rows read. Activation, bundles, grants, and static schedules use the plain registry.
//! Lock order: `reload` -> `rows` -> `cache`.

use bot_core::{
    access::{AccessBook, AccessStore, Book, Change, Rows, overlay},
    id::{ProfileId, Revision},
    port::{Error, Reply},
    profile::{ProfileCatalog, Snapshot},
};
use bot_profile::Registry;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Mutex, PoisonError, RwLock},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

/// How often other processes' changes are looked for; a change made here is visible at once.
const POLL: Duration = Duration::from_secs(2);

type Active = Arc<BTreeMap<ProfileId, Arc<Snapshot>>>;

#[derive(Default)]
struct Loaded {
    /// Moves whenever any profile's rows change.
    epoch: u64,
    rows: BTreeMap<ProfileId, Arc<Rows>>,
}

#[derive(Default)]
struct Cache {
    epoch: u64,
    /// The last plain active set and what it looked like with rows laid over it.
    active: Option<(Active, Active)>,
    pinned: HashMap<(ProfileId, Revision), Arc<Snapshot>>,
}

pub struct AccessCatalog {
    registry: Arc<Registry>,
    store: Arc<dyn AccessStore>,
    rows: RwLock<Loaded>,
    cache: Mutex<Cache>,
    reload: tokio::sync::Mutex<()>,
}

fn read_rows(rows: &RwLock<Loaded>) -> std::sync::RwLockReadGuard<'_, Loaded> {
    rows.read().unwrap_or_else(PoisonError::into_inner)
}

impl AccessCatalog {
    pub fn new(registry: Arc<Registry>, store: Arc<dyn AccessStore>) -> Arc<Self> {
        Arc::new(Self {
            registry,
            store,
            rows: RwLock::new(Loaded::default()),
            cache: Mutex::new(Cache::default()),
            reload: tokio::sync::Mutex::new(()),
        })
    }

    /// Profiles that declare `features`, in the active set or a revision still pinned by work.
    fn managed(&self) -> BTreeSet<ProfileId> {
        self.registry
            .snapshots()
            .iter()
            .filter(|s| !s.features.is_empty())
            .map(|s| s.id.clone())
            .collect()
    }

    /// Reads rows whose version moved.
    pub async fn load(&self) -> Result<(), Error> {
        let managed = self.managed();
        if managed.is_empty() {
            return Ok(());
        }
        let _one = self.reload.lock().await;
        let versions = self.store.access_versions().await?;
        for profile in managed {
            let wanted = versions.get(&profile).copied().unwrap_or(0);
            let held = read_rows(&self.rows).rows.get(&profile).map(|r| r.version);
            if held == Some(wanted) {
                continue;
            }
            let rows = Arc::new(self.store.access_rows(&profile).await?);
            let mut loaded = self.rows.write().unwrap_or_else(PoisonError::into_inner);
            loaded.rows.insert(profile, rows);
            loaded.epoch += 1;
        }
        Ok(())
    }

    /// Looks for changes made by other processes until `stop`.
    pub fn watch(self: &Arc<Self>, stop: CancellationToken) -> tokio::task::JoinHandle<()> {
        let catalog = self.clone();
        tokio::spawn(async move {
            let mut failing = false;
            loop {
                tokio::select! {
                    () = stop.cancelled() => return,
                    () = tokio::time::sleep(POLL) => {}
                }
                match catalog.load().await {
                    Ok(()) => failing = false,
                    Err(error) => {
                        if !failing {
                            tracing::warn!(
                                ?error,
                                "cannot read access rows — keeping the last ones"
                            );
                        }
                        failing = true;
                    }
                }
            }
        })
    }

    /// `snapshot` with the rows laid over it; the same `Arc` when they change nothing.
    fn lay(loaded: &Loaded, snapshot: &Arc<Snapshot>) -> Arc<Snapshot> {
        loaded
            .rows
            .get(&snapshot.id)
            .and_then(|rows| overlay(snapshot, rows))
            .map_or_else(|| snapshot.clone(), Arc::new)
    }

    fn cache(&self, epoch: u64) -> std::sync::MutexGuard<'_, Cache> {
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.epoch != epoch {
            *cache = Cache {
                epoch,
                ..Cache::default()
            };
        }
        cache
    }
}

impl ProfileCatalog for AccessCatalog {
    fn active(&self) -> Active {
        let plain = ProfileCatalog::active(self.registry.as_ref());
        if plain.values().all(|s| s.features.is_empty()) {
            return plain;
        }
        let loaded = read_rows(&self.rows);
        let mut cache = self.cache(loaded.epoch);
        if let Some((from, laid)) = &cache.active
            && Arc::ptr_eq(from, &plain)
        {
            return laid.clone();
        }
        let laid: BTreeMap<_, _> = plain
            .iter()
            .map(|(id, s)| (id.clone(), Self::lay(&loaded, s)))
            .collect();
        // Callers cache by identity, so an unchanged set keeps the registry's own `Arc`.
        let laid = if laid.iter().all(|(id, s)| Arc::ptr_eq(s, &plain[id])) {
            plain.clone()
        } else {
            Arc::new(laid)
        };
        cache.active = Some((plain, laid.clone()));
        laid
    }

    fn lookup(&self, profile: &ProfileId, revision: &Revision) -> Option<Arc<Snapshot>> {
        let plain = self.registry.lookup(profile, revision)?;
        if plain.features.is_empty() {
            return Some(plain);
        }
        let loaded = read_rows(&self.rows);
        let key = (profile.clone(), revision.clone());
        let mut cache = self.cache(loaded.epoch);
        Some(
            cache
                .pinned
                .entry(key)
                .or_insert_with(|| Self::lay(&loaded, &plain))
                .clone(),
        )
    }

    fn refresh(&self) -> Reply<'_, ()> {
        Box::pin(self.load())
    }
}

impl AccessBook for AccessCatalog {
    fn read<'a>(&'a self, profile: &'a ProfileId) -> Reply<'a, Book> {
        Box::pin(async move {
            let declared =
                ProfileCatalog::current(self.registry.as_ref(), profile).ok_or(Error::Missing)?;
            Ok(Book {
                declared,
                rows: self.store.access_rows(profile).await?,
                knocks: self.store.recent_knocks(profile).await?,
            })
        })
    }

    fn write(&self, change: Change) -> Reply<'_, ()> {
        Box::pin(async move {
            self.store.change_access(change).await?;
            // The write stands even if this read fails; the poll catches up.
            if let Err(error) = self.load().await {
                tracing::warn!(?error, "access changed but could not be read back yet");
            }
            Ok(())
        })
    }
}

#[cfg(test)]
#[path = "access_tests.rs"]
mod tests;
