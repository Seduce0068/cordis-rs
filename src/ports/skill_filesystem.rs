//! Reusable Rust port of `@deepseek-ai/dsh-skill-filesystem`.
//!
//! Discovers `SKILL.md` files under configured roots and registers them on the
//! `ctx.skills` provider registry. Source:
//! `packages/skill/skill-filesystem/src/index.ts` in
//! deepseek-ai/deepseek-harness (MIT), read as untrusted reference data.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use crate::services::skills::{Skill, SkillProvider, SkillRegistry};
use crate::{Context, Result};

/// Maximum number of bytes read from a single `SKILL.md` when extracting its
/// description, bounding memory use on oversized files.
pub const MAX_SKILL_MD_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone)]
pub struct SkillFsConfig {
    /// Discovered skill roots.
    pub roots: Vec<PathBuf>,
    /// Provider rank used when merging catalogs.
    pub rank: i64,
}

impl Default for SkillFsConfig {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            rank: 100,
        }
    }
}

/// Scan one root for `*/SKILL.md` and `<skill>/SKILL.md` bundles.
pub fn discover(root: &Path, source: &str) -> Vec<Skill> {
    let mut skills = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return skills;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            let skill_md = path.join("SKILL.md");
            let Ok(skill_meta) = std::fs::symlink_metadata(&skill_md) else {
                continue;
            };
            let skill_type = skill_meta.file_type();
            if !skill_type.is_symlink() && skill_type.is_file() {
                skills.push(skill_from_dir(&path, source));
            }
        } else if file_type.is_file()
            && path.file_name().and_then(|name| name.to_str()) == Some("SKILL.md")
        {
            // A flat skill file directly in the root: use the directory name.
            let name = root
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("skill")
                .to_string();
            skills.push(Skill {
                name,
                description: read_description(&path),
                path: path.to_string_lossy().to_string(),
                source: source.to_string(),
            });
        }
    }
    skills
}

fn skill_from_dir(path: &Path, source: &str) -> Skill {
    let skill_md = path.join("SKILL.md");
    Skill {
        name: path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("skill")
            .to_string(),
        description: read_description(&skill_md),
        path: skill_md.to_string_lossy().to_string(),
        source: source.to_string(),
    }
}

fn read_description(path: &Path) -> String {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return String::new();
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return String::new();
    }
    let Ok(file) = std::fs::File::open(path) else {
        return String::new();
    };
    let Ok(opened_meta) = file.metadata() else {
        return String::new();
    };
    if !opened_meta.file_type().is_file() {
        return String::new();
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_SKILL_MD_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return String::new();
    }
    let content = String::from_utf8_lossy(&bytes);
    // Skip a YAML frontmatter block if present, then take the first non-empty
    // line that is not a heading as the description.
    let mut in_frontmatter = false;
    for (index, line) in content.lines().enumerate() {
        if index == 0 && line.trim() == "---" {
            in_frontmatter = true;
            continue;
        }
        if in_frontmatter {
            if line.trim() == "---" {
                in_frontmatter = false;
            }
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        return trimmed.to_string();
    }
    String::new()
}

/// The `dsh-skill-filesystem` plugin. `inject = ['skills']`.
pub struct SkillFilesystem {
    pub config: SkillFsConfig,
}

#[async_trait]
impl crate::Plugin for SkillFilesystem {
    fn name(&self) -> &str {
        "skill-filesystem"
    }

    fn inject(&self) -> &[&str] {
        &["skills"]
    }

    async fn apply(&self, ctx: &Context) -> Result<()> {
        let registry = ctx.require::<SkillRegistry>("skills").await?;
        let config = self.config.clone();
        ctx.effect(move |scope| {
            let registry = registry.clone();
            let config = config.clone();
            async move {
                let roots = config.roots.clone();
                let rank = config.rank;
                let provider: SkillProvider = Arc::new(move || {
                    let mut skills = Vec::new();
                    for root in &roots {
                        skills.extend(discover(root, "filesystem"));
                    }
                    Ok(skills)
                });
                let disposer = registry.register_provider(rank, provider);
                scope.on_dispose(move || async move { disposer.dispose().await });
                Ok(())
            }
        })
        .await
    }
}

/// Mount with the shared skills seam.
pub async fn mount(ctx: &Context, config: SkillFsConfig) -> Result<SkillRegistry> {
    let (registry, disposer) = if let Some(existing) = ctx.get::<SkillRegistry>("skills") {
        ((*existing).clone(), None)
    } else {
        let (registry, disposer) = crate::core_services::provide_skills_with_disposer(ctx).await?;
        (registry, Some(disposer))
    };
    let fiber = crate::Fiber::mount_retained(ctx, Box::new(SkillFilesystem { config })).await;
    if let Err(error) = fiber {
        if let Some(disposer) = disposer {
            disposer.dispose().await?;
        }
        return Err(error);
    }
    Ok(registry)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_sorts_entries_rejects_symlinks_and_bounds_reads() {
        let base =
            std::env::temp_dir().join(format!("cordis-skill-fs-hardening-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("skills");
        std::fs::create_dir_all(root.join("zeta")).unwrap();
        std::fs::create_dir_all(root.join("alpha")).unwrap();
        std::fs::create_dir_all(root.join("huge")).unwrap();
        std::fs::write(root.join("zeta/SKILL.md"), "# Zeta\nZeta description\n").unwrap();
        std::fs::write(root.join("alpha/SKILL.md"), "# Alpha\nAlpha description\n").unwrap();

        // Oversized file: description beyond MAX_SKILL_MD_BYTES must not be read.
        let mut oversized = "# Huge\n".to_string();
        oversized.push_str(&"\n".repeat(MAX_SKILL_MD_BYTES as usize + 128));
        oversized.push_str("Should not be read\n");
        std::fs::write(root.join("huge/SKILL.md"), oversized).unwrap();

        #[cfg(unix)]
        {
            let outside = base.join("outside");
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("SKILL.md"), "Secret outside skill\n").unwrap();
            std::os::unix::fs::symlink(&outside, root.join("linked-dir")).unwrap();

            std::fs::create_dir_all(root.join("linked-file")).unwrap();
            std::os::unix::fs::symlink(outside.join("SKILL.md"), root.join("linked-file/SKILL.md"))
                .unwrap();
            std::fs::create_dir_all(root.join("fifo-skill")).unwrap();
            let fifo_status = std::process::Command::new("mkfifo")
                .arg(root.join("fifo-skill/SKILL.md"))
                .status();
            assert!(
                fifo_status.is_ok_and(|s| s.success()),
                "mkfifo should succeed on unix"
            );
        }

        let discovered = discover(&root, "filesystem");
        let names: Vec<&str> = discovered.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "huge", "zeta"]);
        assert_eq!(discovered[0].description, "Alpha description");
        assert_eq!(discovered[1].description, "");
        assert_eq!(discovered[2].description, "Zeta description");

        let _ = std::fs::remove_dir_all(&base);
    }
}
