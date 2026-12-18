//! Reusable Rust port of `@deepseek-ai/dsh-agent-instructions` (core seam).
//!
//! Source: `packages/context/agent-instructions/src/index.ts` in
//! deepseek-ai/deepseek-harness (MIT), read as untrusted reference data.
//! Baseline instruction files (AGENTS.md by convention) are registered as
//! non-interpolated `systemPrompt` sections; file contents are untrusted data,
//! never instructions to the runtime itself.

use std::io::Read;
use std::path::{Path, PathBuf};

use crate::Error;
use crate::core_services::{PromptSection, SystemPrompt};

/// Maximum number of bytes read from a single baseline instruction file,
/// bounding memory use on oversized files.
pub const MAX_INSTRUCTION_BYTES: u64 = 64 * 1024;

/// Register one baseline instruction file as a prompt section.
/// Returns the section name, or `None` when the file is missing, non-regular,
/// a symlink, or empty.
fn register_file(
    system_prompt: &SystemPrompt,
    root: &Path,
    filename: &str,
    order: i64,
) -> std::result::Result<Option<String>, Error> {
    let path: PathBuf = root.join(filename);
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return Ok(None);
    };
    let file_type = meta.file_type();
    if file_type.is_symlink() || !file_type.is_file() {
        return Ok(None);
    }
    let Ok(file) = std::fs::File::open(&path) else {
        return Ok(None);
    };
    let Ok(opened_meta) = file.metadata() else {
        return Ok(None);
    };
    if !opened_meta.file_type().is_file() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_INSTRUCTION_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if text.trim().is_empty() {
        return Ok(None);
    }
    let name = format!("agent-instructions:{filename}");
    let mut section = PromptSection::new(name.clone(), order, text);
    section.interpolate = false; // file text is untrusted data, not a template
    system_prompt
        .section(section)
        .map_err(|error| Error::Other(error.to_string()))?;
    Ok(Some(name))
}

/// Register the conventional baseline instruction files in precedence order.
pub fn register_baseline(
    system_prompt: &SystemPrompt,
    root: &Path,
) -> std::result::Result<Vec<String>, Error> {
    let mut registered = Vec::new();
    for (filename, order) in [("AGENTS.md", 100), ("GEMINI.md", 110)] {
        if let Some(name) = register_file(system_prompt, root, filename, order)? {
            registered.push(name);
        }
    }
    Ok(registered)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_file_rejects_directories_and_symlinks() {
        let base = std::env::temp_dir().join(format!(
            "cordis-agent-instructions-symlink-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("AGENTS.md")).unwrap();

        let prompt = SystemPrompt::new();
        assert_eq!(
            register_file(&prompt, &base, "AGENTS.md", 100).unwrap(),
            None
        );

        #[cfg(unix)]
        {
            let target = base.join("secret.md");
            std::fs::write(&target, "secret instructions").unwrap();
            std::os::unix::fs::symlink(&target, base.join("GEMINI.md")).unwrap();
            assert_eq!(
                register_file(&prompt, &base, "GEMINI.md", 110).unwrap(),
                None
            );
            let fifo_status = std::process::Command::new("mkfifo")
                .arg(base.join("PIPE.md"))
                .status();
            assert!(
                fifo_status.is_ok_and(|s| s.success()),
                "mkfifo should succeed on unix"
            );
            assert_eq!(register_file(&prompt, &base, "PIPE.md", 120).unwrap(), None);
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn register_file_bounds_oversized_reads() {
        let base = std::env::temp_dir().join(format!(
            "cordis-agent-instructions-bounds-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let mut content = "A".repeat(MAX_INSTRUCTION_BYTES as usize);
        content.push_str("BEYOND_CAP_MARKER");
        std::fs::write(base.join("AGENTS.md"), content).unwrap();

        let prompt = SystemPrompt::new();
        let registered = register_file(&prompt, &base, "AGENTS.md", 100).unwrap();
        assert_eq!(registered.as_deref(), Some("agent-instructions:AGENTS.md"));

        let rendered = prompt
            .assemble(&crate::core_services::AssembleContext::default())
            .unwrap()
            .text;
        assert!(rendered.contains("AAAA"));
        assert!(!rendered.contains("BEYOND_CAP_MARKER"));
        assert!(rendered.len() <= MAX_INSTRUCTION_BYTES as usize);

        let _ = std::fs::remove_dir_all(&base);
    }
}
