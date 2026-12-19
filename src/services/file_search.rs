//! `dsh-file-reference-local`: workspace file search for `@` mentions.
//!
//! Upstream: `packages/context/file-reference-local/src/search.ts` in
//! deepseek-ai/deepseek-harness (MIT), read as untrusted reference data.
//! Recursively indexes a workspace, skips well-known build/cache directories
//! and returns deterministic prefix matches.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::{Error, Result};

pub const DEFAULT_MAX_RESULTS: usize = 20;
pub const DEFAULT_MAX_ENTRIES: usize = 50_000;
pub const DEFAULT_EXCLUDED_DIRECTORIES: &[&str] = &[
    ".git",
    "node_modules",
    "dist",
    "build",
    "out",
    "coverage",
    "target",
    ".next",
    ".nuxt",
    ".turbo",
    ".venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".gradle",
];

#[derive(Debug, Clone, PartialEq)]
pub struct FileSearchConfig {
    pub max_results: usize,
    pub max_entries: usize,
    pub excluded_directories: Vec<String>,
}

impl Default for FileSearchConfig {
    fn default() -> Self {
        Self {
            max_results: DEFAULT_MAX_RESULTS,
            max_entries: DEFAULT_MAX_ENTRIES,
            excluded_directories: DEFAULT_EXCLUDED_DIRECTORIES
                .iter()
                .map(|name| name.to_string())
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileSearchCandidate {
    pub path: String,
    pub is_directory: bool,
}

/// Observability for a completed index pass. Lets callers distinguish "no
/// matches" from an incomplete index caused by I/O failures or the entry cap
/// (swarm review R2-ER).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IndexStatus {
    /// Directories that could not be read (path, reason).
    pub io_errors: Vec<(String, String)>,
    /// True when `max_entries` was reached and indexing stopped early.
    pub truncated: bool,
}

/// `WorkspaceFileSearch`: indexes a root once and answers prefix queries.
#[derive(Debug, Clone)]
pub struct WorkspaceFileSearch {
    root: PathBuf,
    config: FileSearchConfig,
    entries: Vec<FileSearchCandidate>,
    status: IndexStatus,
}

impl WorkspaceFileSearch {
    pub fn new(
        root: impl Into<PathBuf>,
        config: FileSearchConfig,
    ) -> std::result::Result<Self, Error> {
        if config.max_results == 0 {
            return Err(Error::Other(
                "file search maxResults must be positive".to_string(),
            ));
        }
        if config.max_entries == 0 {
            return Err(Error::Other(
                "file search maxEntries must be positive".to_string(),
            ));
        }
        if config
            .excluded_directories
            .iter()
            .any(|name| name.is_empty() || name.contains('/') || name.contains('\\'))
        {
            return Err(Error::Other(
                "excludedDirectories entries must be non-empty basenames".to_string(),
            ));
        }
        let root = root.into();
        let mut entries = Vec::new();
        let mut status = IndexStatus::default();
        let excluded: BTreeSet<&str> = config
            .excluded_directories
            .iter()
            .map(String::as_str)
            .collect();
        index_dir(
            &root,
            &root,
            &excluded,
            config.max_entries,
            0,
            &mut entries,
            &mut status,
        );
        Ok(Self {
            root,
            config,
            entries,
            status,
        })
    }

    /// Return up to `max_results` deterministic candidates whose relative path
    /// starts with `query`. Shorter paths sort first, then lexicographically.
    pub fn search(&self, query: &str) -> Vec<FileSearchCandidate> {
        let needle = query.trim_start_matches("./");
        let mut matches: Vec<_> = self
            .entries
            .iter()
            .filter(|entry| entry.path.starts_with(needle))
            .collect();
        matches.sort_by(|a, b| {
            a.path
                .len()
                .cmp(&b.path.len())
                .then_with(|| a.path.cmp(&b.path))
        });
        matches
            .into_iter()
            .take(self.config.max_results)
            .cloned()
            .collect()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Observability for the index pass (I/O errors and entry-cap truncation).
    pub fn status(&self) -> &IndexStatus {
        &self.status
    }
}

fn index_dir(
    root: &Path,
    dir: &Path,
    excluded: &BTreeSet<&str>,
    max_entries: usize,
    depth: usize,
    out: &mut Vec<FileSearchCandidate>,
    status: &mut IndexStatus,
) {
    if out.len() >= max_entries || depth > 64 {
        status.truncated = true;
        return;
    }
    let read_dir = match std::fs::read_dir(dir) {
        Ok(read_dir) => read_dir,
        Err(error) => {
            status
                .io_errors
                .push((dir.to_string_lossy().to_string(), error.to_string()));
            return;
        }
    };
    let mut children = Vec::new();
    for entry in read_dir {
        match entry {
            Ok(entry) => children.push(entry),
            Err(error) => status
                .io_errors
                .push((dir.to_string_lossy().to_string(), error.to_string())),
        }
    }
    children.sort_by_key(|entry| entry.file_name());
    for entry in children {
        if out.len() >= max_entries {
            status.truncated = true;
            return;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(error) => {
                status
                    .io_errors
                    .push((path.to_string_lossy().to_string(), error.to_string()));
                continue;
            }
        };
        if file_type.is_symlink() || (!file_type.is_dir() && !file_type.is_file()) {
            continue;
        }
        let is_dir = file_type.is_dir();
        if is_dir && excluded.contains(name.as_ref()) {
            continue;
        }
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        out.push(FileSearchCandidate {
            path: relative.to_string_lossy().to_string(),
            is_directory: is_dir,
        });
        if is_dir {
            index_dir(root, &path, excluded, max_entries, depth + 1, out, status);
        }
    }
}

pub async fn provide(ctx: &crate::Context) -> Result<WorkspaceFileSearch> {
    let search = WorkspaceFileSearch::new(".", FileSearchConfig::default())?;
    ctx.provide("fileSearch", search.clone()).await?;
    Ok(search)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_dir_skips_symlinks_and_indexes_regular_entries() {
        let base = std::env::temp_dir().join(format!("cordis-file-search-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("workspace");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("link_file.txt"))
                .unwrap();
            std::os::unix::fs::symlink(&outside, root.join("link_dir")).unwrap();
            let fifo_status = std::process::Command::new("mkfifo")
                .arg(root.join("named_pipe"))
                .status();
            assert!(
                fifo_status.is_ok_and(|s| s.success()),
                "mkfifo should succeed on unix"
            );
        }

        let search = WorkspaceFileSearch::new(&root, FileSearchConfig::default()).unwrap();
        let results: Vec<String> = search
            .search("")
            .into_iter()
            .map(|candidate| candidate.path)
            .collect();

        assert!(results.contains(&"src".to_string()));
        assert!(results.contains(&"src/main.rs".to_string()));
        assert!(!results.iter().any(|path| path.contains("link_file")));
        assert!(!results.iter().any(|path| path.contains("link_dir")));
        assert!(!results.iter().any(|path| path.contains("secret.txt")));
        assert!(!results.iter().any(|path| path.contains("named_pipe")));

        let _ = std::fs::remove_dir_all(&base);
    }
}
