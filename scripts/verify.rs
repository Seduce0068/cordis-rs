#![forbid(unsafe_code)]
// Full local verification loop matching the CI gates, in the same order.
// Update together with .github/workflows/ci.yml and rust-gates.yml@v1.

use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let code = run();
    std::process::exit(code);
}

fn has_repo_markers(path: &Path) -> bool {
    path.join("Cargo.toml").is_file() && path.join("scripts").is_dir() && path.join("src").is_dir()
}

fn find_repo_root() -> PathBuf {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let exe = env::current_exe().ok();
    let mut starts: Vec<&Path> = vec![cwd.as_path()];
    if let Some(parent) = exe.as_deref().and_then(|p| p.parent()) {
        starts.push(parent);
    }
    for start in starts {
        let mut current = Some(start);
        while let Some(dir) = current {
            if has_repo_markers(dir) {
                return dir.to_path_buf();
            }
            current = dir.parent();
        }
    }
    if let Ok(output) = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
    {
        if output.status.success() {
            let root = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !root.is_empty() && has_repo_markers(Path::new(&root)) {
                return PathBuf::from(root);
            }
        }
    }
    cwd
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

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_env = env::var_os("PATH").unwrap_or_default();
    for dir in env::split_paths(&path_env) {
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

fn run_command(program: &str, args: &[&str]) -> Result<(), i32> {
    let _ = io::stdout().flush();
    match Command::new(program).args(args).status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(status.code().unwrap_or(1)),
        Err(err) => {
            eprintln!("failed to execute {program}: {err}");
            Err(127)
        }
    }
}

fn run_step(program: &str, args: &[&str]) -> Result<(), i32> {
    run_command(program, args)
}

fn run() -> i32 {
    let root = find_repo_root();
    if let Err(err) = env::set_current_dir(&root) {
        eprintln!("failed to change directory to {}: {}", root.display(), err);
        return 1;
    }

    let steps: [(&str, &str, &[&str]); 5] = [
        ("fmt", "cargo", &["fmt", "--all", "--check"]),
        ("check", "cargo", &["check", "--all-targets", "--locked"]),
        ("test", "cargo", &["test", "--all-targets", "--locked"]),
        (
            "clippy",
            "cargo",
            &[
                "clippy",
                "--all-targets",
                "--locked",
                "--",
                "-D",
                "warnings",
                "-A",
                "clippy::type_complexity",
                "-D",
                "clippy::undocumented_unsafe_blocks",
            ],
        ),
        ("secret scan", "bash", &["scripts/check-secrets.sh"]),
    ];
    for (label, program, args) in steps {
        println!("=== {label} ===");
        if let Err(code) = run_step(program, args) {
            return code;
        }
    }

    println!("=== markdownlint (all Markdown deliverables) ===");
    if let Err(code) = run_step("bash", &["scripts/check-markdown.sh"]) {
        return code;
    }

    println!("=== examples smoke ===");
    if let Err(code) = run_step("bash", &["scripts/smoke-examples.sh"]) {
        return code;
    }

    println!("=== no unsafe ===");
    if let Err(code) = run_step("bash", &["scripts/check-no-unsafe.sh"]) {
        return code;
    }

    println!("=== doc counts ===");
    if let Err(code) = run_step("bash", &["scripts/check-doc-counts.sh"]) {
        return code;
    }

    println!("=== cargo audit ===");
    if find_in_path("cargo-audit").is_some() {
        if let Err(code) = run_step("cargo", &["audit"]) {
            return code;
        }
    } else if env::var("AUDIT_SKIP").ok().as_deref() == Some("1") {
        eprintln!("cargo-audit not installed; skipped by explicit AUDIT_SKIP=1");
    } else {
        eprintln!(
            "FAIL: cargo-audit is required (CI runs it). Install with 'cargo install cargo-audit',"
        );
        eprintln!("      or set AUDIT_SKIP=1 to explicitly opt out of this local gate.");
        return 1;
    }

    println!("all verification gates passed");
    0
}
