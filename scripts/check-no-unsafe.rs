#![forbid(unsafe_code)]
// CI gate: reject forbidden Rust constructs (AGENTS.md §15).
// Comments and string literals that merely mention the word are allowed.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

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

fn is_posix_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn match_at_token(line: &[u8], start: usize) -> bool {
    let mut pos = start;

    if line[pos..].starts_with(b"pub") {
        let after = pos + 3;
        if after < line.len() && is_posix_space(line[after]) {
            pos = after;
            while pos < line.len() && is_posix_space(line[pos]) {
                pos += 1;
            }
        }
    }

    if line[pos..].starts_with(b"async") {
        let after = pos + 5;
        if after < line.len() && is_posix_space(line[after]) {
            pos = after;
            while pos < line.len() && is_posix_space(line[pos]) {
                pos += 1;
            }
        }
    }

    if !line[pos..].starts_with(b"unsafe") {
        return false;
    }
    pos += "unsafe".len();

    let mut brace_pos = pos;
    while brace_pos < line.len() && is_posix_space(line[brace_pos]) {
        brace_pos += 1;
    }
    if brace_pos < line.len() && line[brace_pos] == b'{' {
        return true;
    }

    if pos >= line.len() || !is_posix_space(line[pos]) {
        return false;
    }
    while pos < line.len() && is_posix_space(line[pos]) {
        pos += 1;
    }

    let rest = &line[pos..];
    if rest.starts_with(b"extern") {
        let mut after_extern = pos + "extern".len();
        if after_extern < line.len() && is_posix_space(line[after_extern]) {
            while after_extern < line.len() && is_posix_space(line[after_extern]) {
                after_extern += 1;
            }
            if after_extern < line.len() && line[after_extern] == b'"' {
                if let Some(rel) = line[after_extern + 1..]
                    .iter()
                    .position(|&byte| byte == b'"')
                {
                    let close = after_extern + 1 + rel;
                    let mut after_quote = close + 1;
                    if after_quote < line.len() && is_posix_space(line[after_quote]) {
                        while after_quote < line.len() && is_posix_space(line[after_quote]) {
                            after_quote += 1;
                        }
                        let tail = &line[after_quote..];
                        if tail.starts_with(b"fn") || tail.starts_with(b"block") {
                            return true;
                        }
                    }
                }
            } else {
                let tail = &line[after_extern..];
                if tail.starts_with(b"fn") || tail.starts_with(b"block") {
                    return true;
                }
            }
        }
    }

    rest.starts_with(b"fn")
        || rest.starts_with(b"impl")
        || rest.starts_with(b"trait")
        || rest.starts_with(b"block")
}

fn has_unsafe_pattern(line: &[u8]) -> bool {
    let mut i = 0usize;
    while i <= line.len() {
        if i == 0 || is_posix_space(line[i - 1]) {
            if match_at_token(line, i) {
                return true;
            }
        }
        if i == line.len() {
            break;
        }
        i += 1;
    }
    false
}

fn read_entries(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        paths.push(entry?.path());
    }
    paths.sort();
    Ok(paths)
}

fn walk_rs(dir: &Path, is_root: bool, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for path in read_entries(dir)? {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if is_root && name == "target" {
            continue;
        }
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if meta.is_dir() {
            walk_rs(&path, false, out)?;
        } else if name.ends_with(".rs") {
            out.push(path);
        }
    }
    Ok(())
}

fn scan_unsafe(files: &[PathBuf], out: &mut Vec<String>) {
    for file in files {
        let Ok(bytes) = fs::read(file) else {
            continue;
        };
        let content = String::from_utf8_lossy(&bytes);
        for (idx, line) in content.lines().enumerate() {
            if has_unsafe_pattern(line.as_bytes()) {
                out.push(format!("{}:{}:{}", file.display(), idx + 1, line));
            }
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn walk_ghost(dir: &Path, out: &mut Vec<String>) -> io::Result<()> {
    for path in read_entries(dir)? {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if meta.is_dir() {
            walk_ghost(&path, out)?;
            continue;
        }
        if !name.ends_with(".rs") {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let content = String::from_utf8_lossy(&bytes);
        for (idx, line) in content.lines().enumerate() {
            if find_subslice(line.as_bytes(), b"Fiber::mount(").is_some() {
                out.push(format!("{}:{}:{}", path.display(), idx + 1, line));
            }
        }
    }
    Ok(())
}

fn make_temp_dir() -> io::Result<PathBuf> {
    let base = env::temp_dir();
    let pid = std::process::id();
    for attempt in 0..100u32 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir = base.join(format!("cordis-no-unsafe-{pid}-{nanos}-{attempt}"));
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

fn run() -> i32 {
    let root = find_repo_root();
    if let Err(err) = env::set_current_dir(&root) {
        eprintln!("failed to change directory to {}: {}", root.display(), err);
        return 1;
    }

    let mut files = Vec::new();
    if let Err(err) = walk_rs(Path::new("."), true, &mut files) {
        eprintln!("failed to scan Rust source files: {err}");
        return 1;
    }
    let mut hits = Vec::new();
    scan_unsafe(&files, &mut hits);
    if !hits.is_empty() {
        eprintln!("unsafe Rust usage is forbidden (AGENTS.md §15):");
        for hit in hits {
            eprintln!("{hit}");
        }
        return 1;
    }
    println!("no unsafe Rust usage found");

    let mut ghost_hits = Vec::new();
    let _ = walk_ghost(Path::new("src/ports"), &mut ghost_hits);
    if !ghost_hits.is_empty() {
        eprintln!("raw Fiber::mount result must be retained in ports (use mount_retained):");
        for hit in ghost_hits {
            eprintln!("{hit}");
        }
        return 1;
    }

    let forbidden = [
        concat!("unsafe", " { let x = 1; }"),
        concat!("    unsafe", " { let x = 1; }"),
        concat!("pub unsafe", " extern \"C\" fn f() {}"),
    ];
    for case in forbidden {
        if !has_unsafe_pattern(case.as_bytes()) {
            eprintln!("unsafe gate self-test failed for: {case}");
            return 1;
        }
    }
    println!("unsafe gate self-test passed");

    let temp = match make_temp_dir() {
        Ok(path) => TempDir(path),
        Err(err) => {
            eprintln!("failed to create self-test directory: {err}");
            return 1;
        }
    };
    let ghost_file = temp.0.join("ghost.rs");
    if let Err(err) = fs::write(
        &ghost_file,
        "let _ = crate::Fiber::mount(ctx, plugin).await?;\n",
    ) {
        eprintln!("failed to write self-test fixture: {err}");
        return 1;
    }
    let found = fs::read(&ghost_file)
        .map(|bytes| find_subslice(&bytes, b"Fiber::mount(").is_some())
        .unwrap_or(false);
    if !found {
        eprintln!("ghost-fiber gate self-test failed");
        return 1;
    }
    println!("no raw Fiber::mount results discarded in ports");
    0
}
