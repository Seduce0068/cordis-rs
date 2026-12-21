#![forbid(unsafe_code)]
// CI gate: docs must report the exact number of #[test] attributes and ports.
// Test count covers both integration tests (tests/**/*.rs) and unit tests in src/.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const DOC_FILES: [&str; 3] = [
    "README.md",
    "docs/PROGRESS.md",
    "docs/ADR-001-cordis-runtime-reimplementation.md",
];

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

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    let mut entries: Vec<PathBuf> = read_entries(dir)?;
    entries.sort();
    for path in entries {
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if meta.is_dir() {
            collect_rs_files(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
    Ok(())
}

fn read_entries(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        paths.push(entry?.path());
    }
    Ok(paths)
}

fn count_test_attrs(files: &[PathBuf]) -> io::Result<usize> {
    let mut total = 0usize;
    for file in files {
        let bytes = fs::read(file)?;
        let content = String::from_utf8_lossy(&bytes);
        total += content.matches("#[test]").count();
        total += content.matches("#[tokio::test]").count();
    }
    Ok(total)
}

fn count_top_level_rs(dir: &Path) -> io::Result<usize> {
    let mut count = 0usize;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == "mod.rs" {
            continue;
        }
        if name.ends_with(".rs") {
            count += 1;
        }
    }
    Ok(count)
}

fn read_lossy(path: &str) -> Option<String> {
    fs::read(path)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

fn check_file(file: &str, expected: &str, label: &str, fail: &mut bool) {
    let found = read_lossy(file)
        .map(|text| text.contains(expected))
        .unwrap_or(false);
    if !found {
        eprintln!("docs drift: {file} does not report {label}={expected}");
        *fail = true;
    }
}

fn match_count_tail(bytes: &[u8], mut pos: usize) -> bool {
    let start = pos;
    while pos < bytes.len() && bytes[pos].is_ascii_digit() {
        pos += 1;
    }
    if pos == start {
        return false;
    }
    if pos < bytes.len() && bytes[pos] == b' ' {
        pos += 1;
    }
    bytes[pos..].starts_with("件".as_bytes()) || bytes[pos..].starts_with("テスト".as_bytes())
}

fn has_test_count_pattern(line: &str) -> bool {
    let bytes = line.as_bytes();
    let prefixes: [&[u8]; 2] = ["テスト ".as_bytes(), "全 ".as_bytes()];
    for i in 0..bytes.len() {
        for prefix in prefixes {
            if bytes[i..].starts_with(prefix) {
                if match_count_tail(bytes, i + prefix.len()) {
                    return true;
                }
            }
        }
    }
    false
}

fn allowed_test_count_line(line: &str, tests: usize, integration: usize, unit: usize) -> bool {
    let forms = [
        format!(" {}件", tests),
        format!(" {} 件", tests),
        format!(" {}テスト", tests),
        format!(" {} テスト", tests),
    ];
    if forms.iter().any(|form| line.contains(form)) {
        return true;
    }
    line.contains(&format!("統合 {}", integration)) || line.contains(&format!("unit {}", unit))
}

fn match_port_tail(bytes: &[u8], mut pos: usize) -> bool {
    let start = pos;
    while pos < bytes.len() && bytes[pos].is_ascii_digit() {
        pos += 1;
    }
    if pos == start {
        return false;
    }
    if pos < bytes.len() && bytes[pos] == b' ' {
        pos += 1;
    }
    bytes[pos..].starts_with(b"port")
}

fn has_port_count_pattern(line: &str) -> bool {
    let bytes = line.as_bytes();
    let prefixes: [&[u8]; 4] = [
        "再利用 port ".as_bytes(),
        "現状 ".as_bytes(),
        "現状は ".as_bytes(),
        "全 ".as_bytes(),
    ];
    for i in 0..bytes.len() {
        for prefix in prefixes {
            if bytes[i..].starts_with(prefix) && match_port_tail(bytes, i + prefix.len()) {
                return true;
            }
        }
        if bytes[i..].starts_with(b"port ") {
            let mut pos = i + 5;
            let start = pos;
            while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                pos += 1;
            }
            if pos > start && bytes[pos..].starts_with(" 個".as_bytes()) {
                return true;
            }
        }
        if bytes[i..].starts_with("port（".as_bytes()) {
            let mut pos = i + "port（".len();
            let start = pos;
            while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                pos += 1;
            }
            if pos > start && bytes[pos..].starts_with("）".as_bytes()) {
                return true;
            }
        }
    }
    false
}

fn allowed_port_count_line(line: &str, ports: usize) -> bool {
    let forms = [
        format!(" {}port", ports),
        format!(" {} port", ports),
        format!("port {} 個", ports),
        format!("port（{}）", ports),
    ];
    forms.iter().any(|form| line.contains(form))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn is_name_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn extract_test_file_refs(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let prefix = b"tests/";
    let mut refs = BTreeSet::new();
    let mut cursor = 0usize;
    while let Some(rel) = find_subslice(&bytes[cursor..], prefix) {
        let start = cursor + rel;
        let mut pos = start + prefix.len();
        let name_start = pos;
        while pos < bytes.len() && is_name_char(bytes[pos]) {
            pos += 1;
        }
        if pos == name_start {
            cursor = start + 1;
            continue;
        }
        let tail = &bytes[pos..];
        let end = if tail.starts_with(b"/main.rs") {
            pos + "/main.rs".len()
        } else if tail.starts_with(b".rs") {
            pos + ".rs".len()
        } else {
            cursor = start + 1;
            continue;
        };
        refs.insert(String::from_utf8_lossy(&bytes[start..end]).into_owned());
        cursor = end;
    }
    refs.into_iter().collect()
}

fn extract_example_refs(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let prefix = b"cargo run --example ";
    let mut refs = BTreeSet::new();
    let mut cursor = 0usize;
    while let Some(rel) = find_subslice(&bytes[cursor..], prefix) {
        let start = cursor + rel;
        let mut pos = start + prefix.len();
        let name_start = pos;
        while pos < bytes.len() && is_name_char(bytes[pos]) {
            pos += 1;
        }
        if pos == name_start {
            cursor = start + 1;
            continue;
        }
        refs.insert(String::from_utf8_lossy(&bytes[name_start..pos]).into_owned());
        cursor = pos;
    }
    refs.into_iter().collect()
}

fn is_regular_file(path: &str) -> bool {
    fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
}

fn extract_port_names() -> io::Result<Vec<String>> {
    let bytes = fs::read("src/ports/mod.rs")?;
    let content = String::from_utf8_lossy(&bytes);
    let mut names = Vec::new();
    for line in content.lines() {
        let Some(rest) = line.strip_prefix("pub mod ") else {
            continue;
        };
        let bytes = rest.as_bytes();
        let mut pos = 0usize;
        while pos < bytes.len()
            && (bytes[pos].is_ascii_lowercase()
                || bytes[pos].is_ascii_digit()
                || bytes[pos] == b'_')
        {
            pos += 1;
        }
        if pos > 0 && pos < bytes.len() && bytes[pos] == b';' {
            names.push(rest[..pos].replace('_', "-"));
        }
    }
    names.sort();
    Ok(names)
}

fn run() -> i32 {
    let root = find_repo_root();
    if let Err(err) = env::set_current_dir(&root) {
        eprintln!("failed to change directory to {}: {}", root.display(), err);
        return 1;
    }

    let mut integration_files = Vec::new();
    if let Err(err) = collect_rs_files(Path::new("tests"), &mut integration_files) {
        eprintln!("failed to scan tests/: {err}");
        return 1;
    }
    let integration = match count_test_attrs(&integration_files) {
        Ok(count) => count,
        Err(err) => {
            eprintln!("failed to read integration tests: {err}");
            return 1;
        }
    };

    let mut unit_files = Vec::new();
    if let Err(err) = collect_rs_files(Path::new("src"), &mut unit_files) {
        eprintln!("failed to scan src/: {err}");
        return 1;
    }
    let unit = match count_test_attrs(&unit_files) {
        Ok(count) => count,
        Err(err) => {
            eprintln!("failed to read unit tests: {err}");
            return 1;
        }
    };

    let tests = integration + unit;
    let ports = match count_top_level_rs(Path::new("src/ports")) {
        Ok(count) => count,
        Err(err) => {
            eprintln!("failed to scan src/ports: {err}");
            return 1;
        }
    };
    let services = match count_top_level_rs(Path::new("src/services")) {
        Ok(count) => count,
        Err(err) => {
            eprintln!("failed to scan src/services: {err}");
            return 1;
        }
    };
    let core_services = services + 1;

    let mut fail = false;
    let test_counts = format!("テスト {tests} 件（統合 {integration} ＋ unit {unit}）");
    check_file("README.md", &test_counts, "tests", &mut fail);
    check_file("docs/PROGRESS.md", &test_counts, "tests", &mut fail);
    let adr_tests = format!("全 {tests} テスト通過（統合 {integration} ＋ unit {unit}）");
    check_file(
        "docs/ADR-001-cordis-runtime-reimplementation.md",
        &adr_tests,
        "tests",
        &mut fail,
    );
    check_file(
        "README.md",
        &format!("再利用 port（{ports}）"),
        "ports",
        &mut fail,
    );
    check_file(
        "docs/PROGRESS.md",
        &format!("現状 {ports} port"),
        "ports",
        &mut fail,
    );
    check_file(
        "README.md",
        &format!("コアサービス（{core_services}）"),
        "core services",
        &mut fail,
    );
    check_file(
        "docs/PROGRESS.md",
        &format!("コアサービス {core_services} 個"),
        "core services",
        &mut fail,
    );
    check_file(
        "docs/ADR-001-cordis-runtime-reimplementation.md",
        &format!("コアサービス {core_services} 個"),
        "core services",
        &mut fail,
    );

    for file in DOC_FILES {
        let Some(content) = read_lossy(file) else {
            continue;
        };
        let mut stale = Vec::new();
        for (idx, line) in content.lines().enumerate() {
            if has_test_count_pattern(line)
                && !allowed_test_count_line(line, tests, integration, unit)
            {
                stale.push(format!("{}:{}", idx + 1, line));
            }
        }
        if !stale.is_empty() {
            eprintln!("docs drift: stale test count in {file}:");
            for entry in stale {
                eprintln!("{entry}");
            }
            fail = true;
        }
    }

    for file in DOC_FILES {
        let Some(content) = read_lossy(file) else {
            continue;
        };
        let mut stale = Vec::new();
        for (idx, line) in content.lines().enumerate() {
            if has_port_count_pattern(line) && !allowed_port_count_line(line, ports) {
                stale.push(format!("{}:{}", idx + 1, line));
            }
        }
        if !stale.is_empty() {
            eprintln!("docs drift: stale port count in {file}:");
            for entry in stale {
                eprintln!("{entry}");
            }
            fail = true;
        }
    }

    let output = match Command::new("cargo")
        .args(["test", "--all-targets", "--", "--list"])
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) => output,
        Err(err) => {
            eprintln!("docs drift check failed: cannot run cargo test --list: {err}");
            return 1;
        }
    };
    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    if !output.status.success() {
        eprintln!("docs drift check failed: cargo test --all-targets -- --list exited non-zero:");
        eprintln!("{}", combined.trim_end_matches('\n'));
        return 1;
    }
    let listed = combined
        .lines()
        .filter(|line| line.ends_with(": test"))
        .count();
    if listed != tests {
        eprintln!(
            "docs drift: cargo test --all-targets -- --list reports {listed} tests, docs report {tests}"
        );
        fail = true;
    }

    let readme = read_lossy("README.md").unwrap_or_default();
    let mut direct_tests = Vec::new();
    let mut nested_tests = Vec::new();
    if let Ok(entries) = fs::read_dir("tests") {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".rs") {
                direct_tests.push(format!("tests/{name}"));
            }
            if path.is_dir() {
                if let Ok(inner) = fs::read_dir(&path) {
                    for nested in inner.flatten() {
                        if nested.file_name().to_string_lossy() == "main.rs" {
                            nested_tests.push(format!("tests/{name}/main.rs"));
                        }
                    }
                }
            }
        }
    }
    direct_tests.sort();
    nested_tests.sort();
    for file in direct_tests.into_iter().chain(nested_tests) {
        if !readme.contains(&file) {
            eprintln!("docs drift: README does not list {file}");
            fail = true;
        }
    }
    for file in extract_test_file_refs(&readme) {
        if !is_regular_file(&file) {
            eprintln!("docs drift: README lists missing {file}");
            fail = true;
        }
    }

    let mut example_names = Vec::new();
    if let Ok(entries) = fs::read_dir("examples") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(stem) = name.strip_suffix(".rs") {
                example_names.push(stem.to_string());
            }
        }
    }
    example_names.sort();
    for name in &example_names {
        if !readme.contains(&format!("cargo run --example {name}")) {
            eprintln!("docs drift: README does not list example {name}");
            fail = true;
        }
    }
    for name in extract_example_refs(&readme) {
        if !is_regular_file(&format!("examples/{name}.rs")) {
            eprintln!("docs drift: README lists missing example {name}");
            fail = true;
        }
    }

    let port_names = match extract_port_names() {
        Ok(names) => names,
        Err(err) => {
            eprintln!("docs drift check failed: cannot read src/ports/mod.rs: {err}");
            return 1;
        }
    };
    for name in &port_names {
        if !readme.contains(&format!("`{name}`")) {
            eprintln!("docs drift: README port listing is missing {name}");
            fail = true;
        }
    }

    if fail {
        eprintln!(
            "Actual counts: tests={tests} (integration={integration} unit={unit}) ports={ports}"
        );
        return 1;
    }
    println!(
        "doc counts verified: tests={tests} (integration={integration} unit={unit}) ports={ports} core_services={core_services} (modules={services} + messageFeedback)"
    );
    0
}
