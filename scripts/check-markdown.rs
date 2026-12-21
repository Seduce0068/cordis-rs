#![forbid(unsafe_code)]
// CI gate: lint every Markdown deliverable (swarm review R4-CI02).
//
// Local markdownlint-cli2 is preferred; on GitHub Actions (where it is not
// pre-installed) fall back to a version-pinned npx so local and CI use the
// same rule set. The globs are passed literally so markdownlint-cli2 expands
// them, not the shell.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const MARKDOWNLINT_VERSION: &str = "0.24.1";
const GLOBS: [&str; 3] = ["**/*.md", "!**/target/**", "!**/.git/**"];

fn main() {
    let code = run();
    std::process::exit(code);
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn current_path_env() -> OsString {
    env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/local/bin:/usr/bin:/bin"))
}

fn find_in_path(name: &str, path_env: &OsString) -> Option<PathBuf> {
    for dir in env::split_paths(path_env) {
        let candidate = if dir.as_os_str().is_empty() {
            PathBuf::from(name)
        } else {
            dir.join(name)
        };
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn run() -> i32 {
    let path_env = current_path_env();
    if let Some(bin) = find_in_path("markdownlint-cli2", &path_env) {
        let mut command = Command::new(bin);
        command.args(GLOBS);
        return run_status(&mut command);
    }

    let on_actions = env::var("GITHUB_ACTIONS").ok().as_deref() == Some("true");
    if on_actions {
        if let Some(npx) = find_in_path("npx", &path_env) {
            let package = format!("markdownlint-cli2@{MARKDOWNLINT_VERSION}");
            let mut command = Command::new(npx);
            command.args(["--yes", &package]).args(GLOBS);
            return run_status(&mut command);
        }
    }

    eprintln!("markdownlint-cli2 (or npx on CI) is required for the Markdown gate");
    1
}

fn run_status(command: &mut Command) -> i32 {
    match command.status() {
        Ok(status) => {
            if status.success() {
                println!("all Markdown files pass lint");
                0
            } else {
                status.code().unwrap_or(1)
            }
        }
        Err(err) => {
            eprintln!("failed to run markdownlint: {err}");
            1
        }
    }
}
