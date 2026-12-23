use super::*;
use bot_core::{
    access::{Action, Edit, Knock, Person},
    id::PrincipalId,
    scope::role_scopes,
};
use bot_profile::{HostCatalog, Limits};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

#[derive(Default)]
struct MemoryAccess {
    rows: Mutex<Rows>,
    broken: AtomicBool,
    reads: AtomicU32,
}

impl MemoryAccess {
    fn guard<T>(&self, value: T) -> Reply<'_, T>
    where
        T: Send + 'static,
    {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let out = if self.broken.load(Ordering::SeqCst) {
            Err(Error::Unavailable)
        } else {
            Ok(value)
        };
        Box::pin(std::future::ready(out))
    }

    fn change(&self, principal: &str, edit: &Edit) {
        let mut rows = self.rows.lock().unwrap();
        rows.apply(&PrincipalId(principal.into()), edit);
        rows.version += 1;
    }
}

impl AccessStore for MemoryAccess {
    fn access_versions(&self) -> Reply<'_, BTreeMap<ProfileId, u64>> {
        let version = self.rows.lock().unwrap().version;
        self.guard(BTreeMap::from([(ProfileId("personal".into()), version)]))
    }

    fn access_rows<'a>(&'a self, _: &'a ProfileId) -> Reply<'a, Rows> {
        let rows = self.rows.lock().unwrap().clone();
        self.guard(rows)
    }

    fn change_access(&self, change: Change) -> Reply<'_, ()> {
        self.change(&change.principal.0, &change.edit);
        self.guard(())
    }

    fn record_knock(&self, _: ProfileId, _: PrincipalId, _: Option<String>) -> Reply<'_, ()> {
        self.guard(())
    }

    fn recent_knocks<'a>(&'a self, _: &'a ProfileId) -> Reply<'a, Vec<Knock>> {
        self.guard(Vec::new())
    }
}

struct Dir(std::path::PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn registry(features: &str) -> (Arc<Registry>, Dir) {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let root = std::env::temp_dir().join(format!(
        "bot-access-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let dir = root.join("personal");
    std::fs::create_dir_all(dir.join("agents/main")).unwrap();
    std::fs::write(dir.join("agents/main/AGENT.md"), "Help.\n").unwrap();
    let profile = format!(
        "version: 1\nid: personal\nmodel: assistant\nroles: {{owner: [run, docs.read]}}\nmembers: [{{identity: \"local:owner\", roles: [owner]}}]\nbindings: [{{id: desk, adapter: cli, account: owner, agent: main}}]\n{features}"
    );
    std::fs::write(dir.join("profile.yaml"), profile).unwrap();
    let registry = Arc::new(Registry::new());
    let host = HostCatalog::demo();
    registry
        .reload(&root, &host, &Limits::default())
        .unwrap_or_else(|report| panic!("{report}"));
    (registry, Dir(root))
}

fn person(roles: &[&str]) -> Edit {
    Edit::Set {
        person: Some(Person {
            name: None,
            roles: Some(roles.iter().map(|r| (*r).to_owned()).collect()),
        }),
        levels: Default::default(),
    }
}

const FEATURES: &str = "features: {docs: {title: Docs, read: [docs.read]}}\n";

fn profile() -> ProfileId {
    ProfileId("personal".into())
}

fn member(catalog: &AccessCatalog, id: &str) -> bool {
    catalog
        .current(&profile())
        .is_some_and(|s| s.members.contains_key(&PrincipalId(id.into())))
}

#[tokio::test]
async fn a_profile_without_features_is_the_registry_and_reads_nothing() {
    let (registry, _dir) = registry("");
    let store = Arc::new(MemoryAccess::default());
    store.change("telegram:9", &person(&["owner"]));
    let catalog = AccessCatalog::new(registry.clone(), store.clone());
    catalog.load().await.unwrap();
    catalog.refresh().await.unwrap();
    assert_eq!(store.reads.load(Ordering::SeqCst), 0);
    assert!(Arc::ptr_eq(
        &catalog.active(),
        &ProfileCatalog::active(registry.as_ref())
    ));
    assert!(!member(&catalog, "telegram:9"));
}

#[tokio::test]
async fn rows_reach_the_catalog_when_their_version_moves() {
    let (registry, _dir) = registry(FEATURES);
    let store = Arc::new(MemoryAccess::default());
    let catalog = AccessCatalog::new(registry.clone(), store.clone());
    catalog.load().await.unwrap();
    let before = catalog.active();
    assert!(Arc::ptr_eq(
        &before,
        &ProfileCatalog::active(registry.as_ref())
    ));
    let revision = before[&profile()].revision.clone();

    store.change("telegram:9", &person(&["owner"]));
    assert!(!member(&catalog, "telegram:9"), "not read yet");
    catalog.refresh().await.unwrap();
    assert!(member(&catalog, "telegram:9"));
    let laid = catalog.active();
    assert!(
        Arc::ptr_eq(&laid, &catalog.active()),
        "stable between changes"
    );
    assert!(!Arc::ptr_eq(&laid, &before));
    assert_eq!(laid[&profile()].revision, revision, "the same revision");
    let pinned = catalog.lookup(&profile(), &revision).unwrap();
    assert!(role_scopes(&pinned, &PrincipalId("telegram:9".into())).is_some());
    assert!(
        !ProfileCatalog::active(registry.as_ref())[&profile()]
            .members
            .contains_key(&PrincipalId("telegram:9".into()))
    );
}

#[tokio::test]
async fn a_failed_read_keeps_the_last_rows() {
    let (registry, _dir) = registry(FEATURES);
    let store = Arc::new(MemoryAccess::default());
    store.change("telegram:9", &person(&["owner"]));
    let catalog = AccessCatalog::new(registry, store.clone());
    catalog.load().await.unwrap();
    assert!(member(&catalog, "telegram:9"));
    store.broken.store(true, Ordering::SeqCst);
    store.change("telegram:9", &Edit::Remove);
    assert!(catalog.refresh().await.is_err());
    assert!(member(&catalog, "telegram:9"), "last good rows");
    store.broken.store(false, Ordering::SeqCst);
    catalog.refresh().await.unwrap();
    assert!(!member(&catalog, "telegram:9"));
}

#[tokio::test]
async fn a_change_written_here_is_visible_at_once() {
    let (registry, _dir) = registry(FEATURES);
    let store = Arc::new(MemoryAccess::default());
    let catalog = AccessCatalog::new(registry, store);
    catalog.load().await.unwrap();
    catalog
        .write(Change {
            profile: profile(),
            expected: 0,
            actor: "local:owner".into(),
            principal: PrincipalId("telegram:9".into()),
            action: Action::Grant,
            edit: person(&["owner"]),
        })
        .await
        .unwrap();
    assert!(member(&catalog, "telegram:9"));
    let book = catalog.read(&profile()).await.unwrap();
    assert_eq!(book.rows.version, 1);
    assert!(
        !book
            .declared
            .members
            .contains_key(&PrincipalId("telegram:9".into())),
        "the book carries the profile as written"
    );
}
