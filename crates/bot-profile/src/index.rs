//! Anchored, race-safe, resource-bounded disk indexer for `bot add` without full profile assembly.
//!
//! Opens the profile root once (or reuses the caller's opened directory fd via `index_at`), performs all
//! subdirectory and file reads with `openat(..., O_NOFOLLOW)`, inspects each opened descriptor via `fstat`
//! (regular file, `nlink == 1`, size limit), and enforces entry, agent, depth, and total byte caps.

use crate::{
    issue::{Issue, Issues},
    limits::Limits,
    model::ProfileVersion,
    names, parse,
    scan::{IGNORED, Tree},
    topology,
};
use bot_core::id::AgentId;
use rustix::{
    fs::{AtFlags, Dir, FileType, Mode, OFlags, fstat, open, openat, statat},
    io::Errno,
};
use std::{
    collections::HashSet,
    fs::File,
    io::Read,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    path::Path,
};

/// Lightweight disk index of a profile's version and agents (`id`, `parent`, `dir`) without running full assembly.
#[derive(Clone, Debug)]
pub struct IndexedAgent {
    pub id: AgentId,
    pub parent: Option<AgentId>,
    pub dir: String,
}

#[derive(Clone, Debug)]
pub struct IndexedProfile {
    pub version: ProfileVersion,
    pub agents: Vec<IndexedAgent>,
}

/// Opens `profile_dir` once and delegates to `index_at`.
pub fn index(profile_dir: &Path, limits: &Limits) -> Result<IndexedProfile, Vec<Issue>> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let fd = open(profile_dir, flags, Mode::empty()).map_err(|_| {
        refuse(
            "dir-unreadable",
            &profile_dir.display().to_string(),
            "cannot open profile directory",
        )
    })?;
    let folder = profile_dir.file_name().and_then(|n| n.to_str());
    index_at(fd.as_fd(), folder, limits)
}

/// Indexes `profile.yaml` and `agents/` anchored to an already-opened profile directory descriptor.
pub fn index_at(
    root: BorrowedFd<'_>,
    folder: Option<&str>,
    limits: &Limits,
) -> Result<IndexedProfile, Vec<Issue>> {
    let mut issues = Issues::new(limits.max_issues);
    let mut reader = Reader::new(root, limits)?;
    let Some(prof_bytes) =
        reader.read_regular(root, "profile.yaml", "profile.yaml", limits.max_yaml_bytes)?
    else {
        return Err(refuse(
            "missing-file",
            "profile.yaml",
            "profile.yaml is required",
        ));
    };
    let mut tree = Tree::default();
    tree.files.insert("profile.yaml".to_owned(), prof_bytes);
    let Some(parts) = parse::parse_profile(&tree, folder, limits, &mut issues) else {
        return Err(issues.into_vec());
    };
    drop(tree);
    let Some(agents_fd) = reader.open_dir_opt(root, "agents", "agents")? else {
        return Ok(IndexedProfile {
            version: parts.version,
            agents: Vec::new(),
        });
    };
    let agents = match parts.version {
        ProfileVersion::V1 => reader.index_v1(agents_fd.as_fd(), &mut issues)?,
        ProfileVersion::V2 => reader.index_v2(agents_fd.as_fd(), &mut issues)?,
    };
    if issues.has_errors() {
        return Err(issues.into_vec());
    }
    Ok(IndexedProfile {
        version: parts.version,
        agents,
    })
}

struct Reader<'a> {
    limits: &'a Limits,
    bytes: u64,
    entries: usize,
    dirs: usize,
    seen: HashSet<(u64, u64)>,
}

impl<'a> Reader<'a> {
    fn new(root: BorrowedFd<'_>, limits: &'a Limits) -> Result<Self, Vec<Issue>> {
        let st = fstat(root)
            .map_err(|_| refuse("dir-unreadable", ".", "cannot stat profile directory"))?;
        let mut seen = HashSet::new();
        seen.insert((st.st_dev as u64, st.st_ino as u64));
        Ok(Self {
            limits,
            bytes: 0,
            entries: 0,
            dirs: 0,
            seen,
        })
    }

    fn read_regular(
        &mut self,
        dir: BorrowedFd<'_>,
        name: &str,
        rel: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, Vec<Issue>> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = match openat(dir, name, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => {
                return Err(refuse("symlink", rel, "symlinks are not allowed"));
            }
            Err(_) => {
                return Err(refuse("file-unreadable", rel, "cannot open file"));
            }
        };
        let st = fstat(&fd).map_err(|_| refuse("file-unreadable", rel, "cannot stat file"))?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(refuse("special-file", rel, "expected a regular file"));
        }
        if st.st_nlink > 1 {
            return Err(refuse("hardlink", rel, "hard-linked files are not allowed"));
        }
        if st.st_size < 0 || st.st_size as u64 > max_bytes {
            return Err(refuse(
                "too-large",
                rel,
                &format!("file exceeds size limit ({max_bytes} bytes)"),
            ));
        }
        let mut buf = Vec::with_capacity(usize::try_from(st.st_size).unwrap_or(0));
        File::from(fd)
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|_| refuse("file-unreadable", rel, "cannot read file"))?;
        if buf.len() as u64 > max_bytes {
            return Err(refuse(
                "too-large",
                rel,
                &format!("file exceeds size limit ({max_bytes} bytes)"),
            ));
        }
        self.bytes = self.bytes.saturating_add(buf.len() as u64);
        if self.bytes > self.limits.max_profile_bytes {
            return Err(refuse(
                "too-large-total",
                rel,
                &format!(
                    "profile exceeds total size limit ({} bytes)",
                    self.limits.max_profile_bytes
                ),
            ));
        }
        Ok(Some(buf))
    }

    fn has_regular_file(
        &self,
        dir: BorrowedFd<'_>,
        name: &str,
        rel: &str,
    ) -> Result<bool, Vec<Issue>> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = match openat(dir, name, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(false),
            Err(Errno::LOOP) => {
                return Err(refuse("symlink", rel, "symlinks are not allowed"));
            }
            Err(_) => {
                return Err(refuse("file-unreadable", rel, "cannot inspect file"));
            }
        };
        let st = fstat(&fd).map_err(|_| refuse("file-unreadable", rel, "cannot stat file"))?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(refuse("special-file", rel, "expected a regular file"));
        }
        if st.st_nlink > 1 {
            return Err(refuse("hardlink", rel, "hard-linked files are not allowed"));
        }
        Ok(true)
    }

    fn open_dir_opt(
        &mut self,
        parent: BorrowedFd<'_>,
        name: &str,
        rel: &str,
    ) -> Result<Option<OwnedFd>, Vec<Issue>> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = match openat(parent, name, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP | Errno::NOTDIR) => {
                let is_link = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)
                    .is_ok_and(|s| FileType::from_raw_mode(s.st_mode) == FileType::Symlink);
                if is_link {
                    return Err(refuse("symlink", rel, "symlinks are not allowed"));
                }
                return Err(refuse("unknown-file", rel, "expected a directory"));
            }
            Err(_) => {
                return Err(refuse("dir-unreadable", rel, "cannot open directory"));
            }
        };
        let st = fstat(&fd).map_err(|_| refuse("dir-unreadable", rel, "cannot stat directory"))?;
        if !self.seen.insert((st.st_dev as u64, st.st_ino as u64)) {
            return Err(refuse("dir-loop", rel, "directory appears twice (loop)"));
        }
        self.dirs += 1;
        if self.dirs > self.limits.max_dirs {
            return Err(refuse(
                "too-many-files",
                rel,
                &format!("too many directories (max {})", self.limits.max_dirs),
            ));
        }
        Ok(Some(fd))
    }

    fn list_subdirs(&mut self, dir: BorrowedFd<'_>, rel: &str) -> Result<Vec<String>, Vec<Issue>> {
        let dup = dir
            .try_clone_to_owned()
            .map_err(|_| refuse("dir-unreadable", rel, "cannot clone directory descriptor"))?;
        let iter = Dir::read_from(&dup)
            .map_err(|_| refuse("dir-unreadable", rel, "cannot read directory"))?;
        let mut names = Vec::new();
        for entry in iter {
            let entry = entry.map_err(|_| refuse("dir-unreadable", rel, "cannot read entry"))?;
            let raw = entry.file_name().to_bytes();
            if raw == b"." || raw == b".." {
                continue;
            }
            let name = std::str::from_utf8(raw)
                .map_err(|_| refuse("bad-name", rel, "entry name is not valid UTF-8"))?;
            if IGNORED.contains(&name) {
                continue;
            }
            self.entries += 1;
            if self.entries > self.limits.max_files {
                return Err(refuse(
                    "too-many-files",
                    rel,
                    &format!("too many entries (max {})", self.limits.max_files),
                ));
            }
            let child_rel = format!("{rel}/{name}");
            let st = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|_| refuse("dir-unreadable", &child_rel, "cannot stat entry"))?;
            match FileType::from_raw_mode(st.st_mode) {
                FileType::Symlink => {
                    return Err(refuse("symlink", &child_rel, "symlinks are not allowed"));
                }
                FileType::Directory => {
                    if names.len() > self.limits.max_agents {
                        return Err(refuse(
                            "too-many",
                            &child_rel,
                            &format!("too many agents (max {})", self.limits.max_agents),
                        ));
                    }
                    names.push(name.to_owned());
                }
                _ => {}
            }
        }
        names.sort();
        Ok(names)
    }

    fn index_v1(
        &mut self,
        agents_root: BorrowedFd<'_>,
        issues: &mut Issues,
    ) -> Result<Vec<IndexedAgent>, Vec<Issue>> {
        let mut out = Vec::new();
        self.walk_v1(agents_root, "agents", None, 1, &mut out, issues)?;
        Ok(out)
    }

    fn walk_v1(
        &mut self,
        parent_agents_fd: BorrowedFd<'_>,
        parent_rel: &str,
        parent_id: Option<&str>,
        depth: usize,
        out: &mut Vec<IndexedAgent>,
        issues: &mut Issues,
    ) -> Result<(), Vec<Issue>> {
        let subdirs = self.list_subdirs(parent_agents_fd, parent_rel)?;
        for name in subdirs {
            let rel_dir = format!("{parent_rel}/{name}");
            if !names::is_name(&name) {
                issues.error("bad-name", &rel_dir, "invalid agent directory name");
                continue;
            }
            if depth > self.limits.max_agent_depth {
                issues.error(
                    "too-deep",
                    &rel_dir,
                    format!(
                        "agent hierarchy is too deep (max {})",
                        self.limits.max_agent_depth
                    ),
                );
                continue;
            }
            if out.len() >= self.limits.max_agents {
                issues.error("too-many", &rel_dir, "Too many agents");
                break;
            }
            let Some(agent_fd) = self.open_dir_opt(parent_agents_fd, &name, &rel_dir)? else {
                continue;
            };
            let id = match parent_id {
                Some(p) => format!("{p}/{name}"),
                None => name.clone(),
            };
            let md_rel = format!("{rel_dir}/AGENT.md");
            if self.has_regular_file(agent_fd.as_fd(), "AGENT.md", &md_rel)? {
                out.push(IndexedAgent {
                    id: AgentId(id.clone()),
                    parent: parent_id.map(|p| AgentId(p.to_owned())),
                    dir: rel_dir.clone(),
                });
            }
            let sub_rel = format!("{rel_dir}/agents");
            if let Some(sub_fd) = self.open_dir_opt(agent_fd.as_fd(), "agents", &sub_rel)? {
                self.walk_v1(sub_fd.as_fd(), &sub_rel, Some(&id), depth + 1, out, issues)?;
            }
        }
        Ok(())
    }

    fn index_v2(
        &mut self,
        agents_root: BorrowedFd<'_>,
        issues: &mut Issues,
    ) -> Result<Vec<IndexedAgent>, Vec<Issue>> {
        let folders = self.list_subdirs(agents_root, "agents")?;
        let mut nodes = Vec::new();
        for name in folders {
            let rel_dir = format!("agents/{name}");
            if !names::is_name(&name) {
                issues.error("bad-name", &rel_dir, "invalid agent directory name");
                continue;
            }
            if nodes.len() >= self.limits.max_agents {
                issues.error("too-many", &rel_dir, "Too many agents");
                break;
            }
            let Some(agent_fd) = self.open_dir_opt(agents_root, &name, &rel_dir)? else {
                continue;
            };
            let nested_rel = format!("{rel_dir}/agents");
            match statat(&agent_fd, "agents", AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Symlink => {
                    return Err(refuse("symlink", &nested_rel, "symlinks are not allowed"));
                }
                Ok(_) => {
                    issues.error(
                        "nested-agents",
                        &nested_rel,
                        "Version 2 profiles use flat `agents/<name>/` directories with `parent:` in AGENT.md",
                    );
                    continue;
                }
                Err(Errno::NOENT) => {}
                Err(_) => {
                    return Err(refuse(
                        "dir-unreadable",
                        &nested_rel,
                        "cannot inspect agents entry",
                    ));
                }
            }
            let rel_md = format!("{rel_dir}/AGENT.md");
            let Some(bytes) = self.read_regular(
                agent_fd.as_fd(),
                "AGENT.md",
                &rel_md,
                self.limits.max_file_bytes,
            )?
            else {
                continue;
            };
            // Parse front matter from a one-file tree so agent bodies are never retained across iterations.
            let mut single = Tree::default();
            single.files.insert(rel_md.clone(), bytes);
            let parent_name =
                parse::parse_agent_parent(&single, &rel_md, self.limits, issues).flatten();
            nodes.push(topology::Node {
                leaf: name.clone(),
                dir: rel_dir,
                parent_name,
                id: AgentId(name),
                parent: None,
            });
        }
        if issues.has_errors() {
            return Ok(Vec::new());
        }
        let keep = topology::resolve_nodes(&mut nodes, self.limits, issues);
        if issues.has_errors() {
            return Ok(Vec::new());
        }
        let mut out: Vec<IndexedAgent> = nodes
            .into_iter()
            .zip(keep)
            .filter_map(|(n, ok)| {
                ok.then_some(IndexedAgent {
                    id: n.id,
                    parent: n.parent,
                    dir: n.dir,
                })
            })
            .collect();
        out.sort_by(|a, b| a.id.0.split('/').cmp(b.id.0.split('/')));
        Ok(out)
    }
}

fn refuse(code: &'static str, path: &str, message: &str) -> Vec<Issue> {
    vec![Issue::error(code, path.to_owned(), message)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    struct Temp(PathBuf);
    impl Temp {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU32, Ordering};
            static N: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "bot-profile-index-{}-{}-{tag}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_v2_profile(dir: &Path) {
        fs::create_dir_all(dir.join("agents/main")).unwrap();
        fs::write(
            dir.join("profile.yaml"),
            "version: 2\nid: org\ntimezone: UTC\nmodel: assistant\n\
             roles:\n  owner: [run]\nmembers:\n  - {identity: 'local:owner', roles: [owner]}\n\
             bindings:\n  - {id: desk, adapter: cli, account: owner, agent: main}\n\
             policy:\n  scopes: [run]\n  approve: []\n",
        )
        .unwrap();
        fs::write(dir.join("agents/main/AGENT.md"), "Main.\n").unwrap();
    }

    #[test]
    fn rejects_oversize_profile_yaml_and_nested_agents_in_v2() {
        let dir = Temp::new("oversize");
        let prof = dir.0.join("org");
        write_v2_profile(&prof);
        let tight = Limits {
            max_yaml_bytes: 16,
            ..Default::default()
        };
        let err = index(&prof, &tight).unwrap_err();
        assert_eq!(err[0].code, "too-large");

        fs::create_dir_all(prof.join("agents/main/agents/sub")).unwrap();
        let err = index(&prof, &Limits::default()).unwrap_err();
        assert!(err.iter().any(|i| i.code == "nested-agents"), "{err:?}");
    }

    #[test]
    fn enforces_total_byte_budget_and_rejects_symlinks_and_hardlinks() {
        let dir = Temp::new("budget");
        let prof = dir.0.join("org");
        write_v2_profile(&prof);
        fs::create_dir_all(prof.join("agents/sub")).unwrap();
        fs::write(
            prof.join("agents/sub/AGENT.md"),
            format!("---\nparent: main\n---\n{}\n", "x".repeat(400)),
        )
        .unwrap();
        let tight = Limits {
            max_profile_bytes: 450,
            ..Default::default()
        };
        let err = index(&prof, &tight).unwrap_err();
        assert_eq!(err[0].code, "too-large-total");

        let copy = dir.0.join("outside.md");
        fs::hard_link(prof.join("agents/sub/AGENT.md"), &copy).unwrap();
        let err = index(&prof, &Limits::default()).unwrap_err();
        assert_eq!(err[0].code, "hardlink");
    }
}
