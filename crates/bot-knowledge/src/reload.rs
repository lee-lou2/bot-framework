//! Content-hashed atomic hot-reload wrapper (`ReloadableKnowledge`) with RAII sidecar lifetime and serialized reloads.

use crate::{engine::KnowledgeEngine, model::KnowledgeError, tree::DecisionOracle};
use sha2::{Digest, Sha256};
use std::{
    fs,
    ops::Deref,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

fn io_err(path: &Path, source: std::io::Error) -> KnowledgeError {
    KnowledgeError::Io {
        path: path.display().to_string(),
        source,
    }
}

/// Deterministic SHA-256 content fingerprint of a knowledge folder (all non-hidden regular files except SQLite sidecars).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FolderFingerprint {
    pub sha256_hex: String,
    pub file_count: usize,
}

impl FolderFingerprint {
    /// Walks `root` in deterministic lexical order and hashes every regular non-hidden file (excluding SQLite sidecars and editor swap files).
    pub fn compute(root: &Path) -> Result<Self, KnowledgeError> {
        let mut rel_paths = Vec::new();
        collect_files(root, root, &mut rel_paths)?;
        rel_paths.sort();

        let mut hasher = Sha256::new();
        for rel in &rel_paths {
            let full = root.join(rel);
            let bytes = fs::read(&full).map_err(|e| io_err(&full, e))?;
            hasher.update(rel.as_bytes());
            hasher.update([0u8]);
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(&bytes);
            hasher.update([0xffu8]);
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{b:02x}");
        }
        Ok(Self {
            sha256_hex: hex,
            file_count: rel_paths.len(),
        })
    }
}

fn is_ignored_file(path: &Path, name: &str) -> bool {
    if name.starts_with('.') || name.ends_with('~') {
        return true;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "sqlite" | "sqlite3" | "db" | "db-wal" | "db-shm" | "db-journal" | "swp" | "tmp"
    )
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), KnowledgeError> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| io_err(dir, e))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    entries.sort();

    for path in entries {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let meta = fs::symlink_metadata(&path).map_err(|e| io_err(&path, e))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_files(root, &path, out)?;
            continue;
        }
        if !meta.is_file() || is_ignored_file(&path, name) {
            continue;
        }
        if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

/// Outcome returned by `ReloadableKnowledge::reload_if_changed`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReloadOutcome {
    Unchanged,
    Reloaded {
        generation: u64,
        fingerprint: FolderFingerprint,
    },
}

/// Deletes a compiled SQLite sidecar file only after the last snapshot referencing it is dropped.
struct SidecarGuard(PathBuf);

impl Drop for SidecarGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Cheaply cloneable snapshot handle keeping both `KnowledgeEngine` and its SQLite sidecar alive.
#[derive(Clone)]
pub struct KnowledgeSnapshot {
    engine: Arc<KnowledgeEngine>,
    _sidecar: Arc<SidecarGuard>,
}

impl Deref for KnowledgeSnapshot {
    type Target = KnowledgeEngine;

    fn deref(&self) -> &Self::Target {
        &self.engine
    }
}

struct LiveState {
    snapshot: KnowledgeSnapshot,
    fingerprint: FolderFingerprint,
    as_of_date: String,
    generation: u64,
}

/// Thread-safe, fail-closed live-reloadable wrapper around `KnowledgeEngine`.
///
/// Serializes reload builds with unique generation-stamped sidecar paths, swaps snapshots atomically
/// only after lint and boot checks pass, and retains old sidecar files via RAII until every active
/// `KnowledgeSnapshot` reader has dropped.
pub struct ReloadableKnowledge {
    root: PathBuf,
    index_dir: PathBuf,
    oracle: Option<Arc<dyn DecisionOracle>>,
    reload_lock: Mutex<()>,
    next_file_id: AtomicU64,
    state: RwLock<LiveState>,
}

impl ReloadableKnowledge {
    /// Compiles and validates the initial snapshot from `root`, placing SQLite sidecars inside `index_dir`.
    pub fn open(
        root: impl Into<PathBuf>,
        index_dir: impl Into<PathBuf>,
        as_of_date: &str,
        oracle: Option<Arc<dyn DecisionOracle>>,
    ) -> Result<Self, KnowledgeError> {
        let root = root.into();
        let index_dir = index_dir.into();
        fs::create_dir_all(&index_dir).map_err(|e| io_err(&index_dir, e))?;
        let fingerprint = FolderFingerprint::compute(&root)?;
        let sidecar_path = index_dir.join("knowledge-g0.sqlite");
        let engine =
            match KnowledgeEngine::from_folder(&root, &sidecar_path, as_of_date, oracle.clone()) {
                Ok(engine) => engine,
                Err(err) => {
                    let _ = fs::remove_file(&sidecar_path);
                    return Err(err);
                }
            };
        let snapshot = KnowledgeSnapshot {
            engine: Arc::new(engine),
            _sidecar: Arc::new(SidecarGuard(sidecar_path)),
        };
        Ok(Self {
            root,
            index_dir,
            oracle,
            reload_lock: Mutex::new(()),
            next_file_id: AtomicU64::new(1),
            state: RwLock::new(LiveState {
                snapshot,
                fingerprint,
                as_of_date: as_of_date.to_owned(),
                generation: 0,
            }),
        })
    }

    /// Returns a snapshot handle that keeps its underlying SQLite sidecar alive until dropped.
    pub fn snapshot(&self) -> KnowledgeSnapshot {
        self.state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .snapshot
            .clone()
    }

    /// Returns the content fingerprint of the active snapshot.
    pub fn fingerprint(&self) -> FolderFingerprint {
        self.state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .fingerprint
            .clone()
    }

    /// Returns the active generation counter (starts at `0` and increments on each reload).
    pub fn generation(&self) -> u64 {
        self.state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .generation
    }

    /// Recomputes the folder fingerprint and atomically reloads only if files or `as_of_date` changed.
    pub fn reload_if_changed(&self, as_of_date: &str) -> Result<ReloadOutcome, KnowledgeError> {
        let _guard = self
            .reload_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let fresh_fp = FolderFingerprint::compute(&self.root)?;
        let next_gen = {
            let cur = self.state.read().unwrap_or_else(PoisonError::into_inner);
            if cur.fingerprint == fresh_fp && cur.as_of_date == as_of_date {
                return Ok(ReloadOutcome::Unchanged);
            }
            cur.generation.saturating_add(1)
        };
        self.compile_and_swap_locked(fresh_fp, as_of_date, next_gen)
    }

    /// Unconditionally recompiles and swaps the snapshot from disk.
    pub fn force_reload(&self, as_of_date: &str) -> Result<ReloadOutcome, KnowledgeError> {
        let _guard = self
            .reload_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let fresh_fp = FolderFingerprint::compute(&self.root)?;
        let next_gen = self
            .state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .generation
            .saturating_add(1);
        self.compile_and_swap_locked(fresh_fp, as_of_date, next_gen)
    }

    fn compile_and_swap_locked(
        &self,
        fingerprint: FolderFingerprint,
        as_of_date: &str,
        generation: u64,
    ) -> Result<ReloadOutcome, KnowledgeError> {
        fs::create_dir_all(&self.index_dir).map_err(|e| io_err(&self.index_dir, e))?;
        let file_id = self.next_file_id.fetch_add(1, Ordering::Relaxed);
        let next_sidecar = self
            .index_dir
            .join(format!("knowledge-g{generation}-f{file_id}.sqlite"));
        let compiled = match KnowledgeEngine::from_folder(
            &self.root,
            &next_sidecar,
            as_of_date,
            self.oracle.clone(),
        ) {
            Ok(engine) => Arc::new(engine),
            Err(err) => {
                let _ = fs::remove_file(&next_sidecar);
                return Err(err);
            }
        };

        let next_snapshot = KnowledgeSnapshot {
            engine: compiled,
            _sidecar: Arc::new(SidecarGuard(next_sidecar)),
        };
        {
            let mut cur = self.state.write().unwrap_or_else(PoisonError::into_inner);
            cur.snapshot = next_snapshot;
            cur.fingerprint = fingerprint.clone();
            cur.as_of_date = as_of_date.to_owned();
            cur.generation = generation;
        }
        Ok(ReloadOutcome::Reloaded {
            generation,
            fingerprint,
        })
    }
}
