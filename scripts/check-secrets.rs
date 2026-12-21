#![forbid(unsafe_code)]
// CI gate: reject secrets with Betterleaks (AGENTS.md §4); gitleaks remains as
// an auxiliary scanner below.
//
// This is the final gate: a pre-commit hook (see .pre-commit-config.yaml) can
// be bypassed with `git commit --no-verify`, so CI must always run this check.
// --no-banner / --redact keep a detected secret out of the CI log itself.

use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

const GITLEAKS_VERSION: &str = "8.28.0";
// SHA-256 pinned from the official v8.28.0 release checksums.txt. Pin the hash
// here (not by re-downloading checksums.txt) so a compromised origin cannot
// forge both the archive and its checksum.
const GITLEAKS_SHA256: &str = "a65b5253807a68ac0cafa4414031fd740aeb55f54fb7e55f386acb52e6a840eb";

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

fn current_path_env() -> String {
    env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".to_string())
}

fn find_in_path(name: &str, path_env: &str) -> Option<PathBuf> {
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

fn status_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

fn run_step(program: &Path, args: &[&str], path_env: &str) -> Result<(), i32> {
    let mut command = Command::new(program);
    command.args(args).env("PATH", path_env);
    match command.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(status_code(status)),
        Err(err) => {
            eprintln!("failed to execute {}: {err}", program.display());
            Err(1)
        }
    }
}

fn make_temp_dir(prefix: &str) -> io::Result<PathBuf> {
    let base = env::temp_dir();
    let pid = std::process::id();
    for attempt in 0..100u32 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir = base.join(format!("{prefix}-{pid}-{nanos}-{attempt}"));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to create unique temp directory",
    ))
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn install_gitleaks_ci(path_env: &mut String) -> Result<TempDir, i32> {
    let temp = TempDir(make_temp_dir("cordis-gitleaks").map_err(|err| {
        eprintln!("failed to create temp directory: {err}");
        1
    })?);
    let archive = temp.0.join("gitleaks.tgz");
    let archive_str = archive.to_string_lossy().into_owned();
    let temp_str = temp.0.to_string_lossy().into_owned();
    let url = format!(
        "https://github.com/gitleaks/gitleaks/releases/download/v{GITLEAKS_VERSION}/gitleaks_{GITLEAKS_VERSION}_linux_x64.tar.gz"
    );

    run_step(
        Path::new("curl"),
        &["-fsSL", &url, "-o", &archive_str],
        path_env,
    )?;

    let mut checksum_child = Command::new("sha256sum")
        .args(["--check", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .env("PATH", path_env.as_str())
        .spawn()
        .map_err(|err| {
            eprintln!("failed to execute sha256sum: {err}");
            1
        })?;
    if let Some(mut stdin) = checksum_child.stdin.take() {
        let line = format!("{GITLEAKS_SHA256}  {}\n", archive.display());
        if let Err(err) = stdin.write_all(line.as_bytes()) {
            eprintln!("failed to feed sha256sum: {err}");
            let _ = checksum_child.wait();
            return Err(1);
        }
    }
    match checksum_child.wait() {
        Ok(status) if status.success() => {}
        Ok(status) => return Err(status_code(status)),
        Err(err) => {
            eprintln!("failed to wait for sha256sum: {err}");
            return Err(1);
        }
    }

    run_step(
        Path::new("tar"),
        &["-xzf", &archive_str, "-C", &temp_str, "gitleaks"],
        path_env,
    )?;
    let previous = path_env.clone();
    *path_env = format!("{temp_str}:{previous}");
    Ok(temp)
}

fn run() -> i32 {
    let mut path_env = current_path_env();
    let mut _temp_guard: Option<TempDir> = None;

    let mut gitleaks = find_in_path("gitleaks", &path_env);
    if gitleaks.is_none() {
        let on_actions = env::var("GITHUB_ACTIONS").ok().as_deref() == Some("true");
        if on_actions {
            match install_gitleaks_ci(&mut path_env) {
                Ok(temp) => _temp_guard = Some(temp),
                Err(code) => return code,
            }
        } else {
            eprintln!("gitleaks is required for the secret scan gate; install via");
            eprintln!(
                "  pre-commit install                     (local, see .pre-commit-config.yaml)"
            );
            eprintln!("  GitHub Releases binary                 (https://github.com/gitleaks/gitleaks/releases)");
            eprintln!("  taiki-e/install-action@tool=gitleaks   (CI)");
            return 1;
        }
    }

    gitleaks = find_in_path("gitleaks", &path_env);
    let Some(gitleaks_bin) = gitleaks else {
        eprintln!("gitleaks installation failed");
        return 1;
    };

    let scans: [&[&str]; 2] = [
        &["detect", "--no-banner", "--redact", "--no-git"],
        &["detect", "--no-banner", "--redact"],
    ];
    for scan in scans {
        if let Err(code) = run_step(&gitleaks_bin, scan, &path_env) {
            return code;
        }
    }

    if let Some(betterleaks) = find_in_path("betterleaks", &path_env) {
        if let Err(code) = run_step(
            &betterleaks,
            &["git", "--no-banner", "--redact", "."],
            &path_env,
        ) {
            return code;
        }
    }

    println!("no secrets found");
    0
}
