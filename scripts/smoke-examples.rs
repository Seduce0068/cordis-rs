#![forbid(unsafe_code)]
// Run every cargo example as a headless smoke test.
// Convention: every .rs directly under examples/ is a runnable smoke target.

use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::thread;
use std::time::{Duration, Instant};

const EXAMPLE_TIMEOUT: Duration = Duration::from_secs(60);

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

fn stdout_flush() {
    let _ = io::stdout().flush();
}

fn status_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

fn run_example(name: &str) -> i32 {
    let mut child = match Command::new("cargo")
        .args(["run", "--quiet", "--example", name])
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            eprintln!("failed to run cargo for example {name}: {err}");
            return 127;
        }
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status_code(status),
            Ok(None) => {
                if started.elapsed() >= EXAMPLE_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    return 124;
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                eprintln!("failed to wait for example {name}: {err}");
                return 1;
            }
        }
    }
}

fn run() -> i32 {
    let root = find_repo_root();
    if let Err(err) = env::set_current_dir(&root) {
        eprintln!("failed to change directory to {}: {}", root.display(), err);
        return 1;
    }

    let mut examples = Vec::new();
    if let Ok(entries) = fs::read_dir("examples") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(stem) = name.strip_suffix(".rs") {
                examples.push(stem.to_string());
            }
        }
    }
    examples.sort();

    if examples.is_empty() {
        eprintln!("FAIL: no cargo examples found under examples/; smoke gate cannot pass");
        return 1;
    }

    for example in &examples {
        println!("=== {example} ===");
        stdout_flush();
        let code = run_example(example);
        if code != 0 {
            return code;
        }
        println!("ok: {example}");
    }

    println!("all {} examples passed", examples.len());
    0
}
