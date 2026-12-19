//! Content-hashed atomic hot-reload wrapper (`ReloadableKnowledge`) for standalone and host-embedded `KnowledgeEngine` instances.

use crate::{engine::KnowledgeEngine, model::KnowledgeError, tree::DecisionOracle};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, PoisonError, RwLock},
};

fn io_err(path: &Path, source: std::io::Error) -> KnowledgeError {
    KnowledgeError::Io {
        path: path.display().to_string(),
        source,
    }
}

/// Deterministic SHA-256 content fingerprint of a knowledge folder (excluding SQLite sidecars and hidden files).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FolderFingerprint {
    pub sha256_hex: String,
    pub file_count: usize,
}

impl FolderFingerprint {
    /// Walks `root` in deterministic lexical order and hashes every regular `.yaml`, `.yml`, `.md`, `.jsonl`, and `.json` file.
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
        if !meta.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(ext.as_str(), "yaml" | "yml" | "md" | "jsonl" | "json") {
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

struct LiveState {
    engine: Arc<KnowledgeEngine>,
    fingerprint: FolderFingerprint,
    as_of_date: String,
    generation: u64,
    sidecar_path: PathBuf,
}

/// Thread-safe, fail-closed live-reloadable wrapper around `KnowledgeEngine`.
///
/// Compiles updated snapshots into generation-stamped SQLite sidecars outside the read lock and
/// swaps `Arc<KnowledgeEngine>` atomically only after lint and boot checks pass; failed reloads
/// preserve the last valid snapshot.
pub struct ReloadableKnowledge {
    root: PathBuf,
    index_dir: PathBuf,
    oracle: Option<Arc<dyn DecisionOracle>>,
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
            KnowledgeEngine::from_folder(&root, &sidecar_path, as_of_date, oracle.clone())?;
        Ok(Self {
            root,
            index_dir,
            oracle,
            state: RwLock::new(LiveState {
                engine: Arc::new(engine),
                fingerprint,
                as_of_date: as_of_date.to_owned(),
                generation: 0,
                sidecar_path,
            }),
        })
    }

    /// Returns a lock-free snapshot handle to the currently active `KnowledgeEngine`.
    pub fn snapshot(&self) -> Arc<KnowledgeEngine> {
        self.state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .engine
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
        let fresh_fp = FolderFingerprint::compute(&self.root)?;
        let next_gen = {
            let cur = self.state.read().unwrap_or_else(PoisonError::into_inner);
            if cur.fingerprint == fresh_fp && cur.as_of_date == as_of_date {
                return Ok(ReloadOutcome::Unchanged);
            }
            cur.generation.saturating_add(1)
        };
        self.compile_and_swap(fresh_fp, as_of_date, next_gen)
    }

    /// Unconditionally recompiles and swaps the snapshot from disk.
    pub fn force_reload(&self, as_of_date: &str) -> Result<ReloadOutcome, KnowledgeError> {
        let fresh_fp = FolderFingerprint::compute(&self.root)?;
        let next_gen = self
            .state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .generation
            .saturating_add(1);
        self.compile_and_swap(fresh_fp, as_of_date, next_gen)
    }

    fn compile_and_swap(
        &self,
        fingerprint: FolderFingerprint,
        as_of_date: &str,
        generation: u64,
    ) -> Result<ReloadOutcome, KnowledgeError> {
        fs::create_dir_all(&self.index_dir).map_err(|e| io_err(&self.index_dir, e))?;
        let next_sidecar = self
            .index_dir
            .join(format!("knowledge-g{generation}.sqlite"));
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

        let old_sidecar = {
            let mut cur = self.state.write().unwrap_or_else(PoisonError::into_inner);
            let old = std::mem::replace(&mut cur.sidecar_path, next_sidecar);
            cur.engine = compiled;
            cur.fingerprint = fingerprint.clone();
            cur.as_of_date = as_of_date.to_owned();
            cur.generation = generation;
            old
        };
        if old_sidecar
            != self
                .index_dir
                .join(format!("knowledge-g{generation}.sqlite"))
        {
            let _ = fs::remove_file(old_sidecar);
        }
        Ok(ReloadOutcome::Reloaded {
            generation,
            fingerprint,
        })
    }
}
