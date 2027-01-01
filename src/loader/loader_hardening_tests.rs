//! Loader regression and hardening tests.

use super::CompositionState;
use super::expression::split_once_top_level;

#[test]
fn composition_state_try_load_rejects_oversized_file() {
    let dir = std::env::temp_dir().join(format!("cordis-loader-oversized-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("state.json");
    let oversized = " ".repeat((CompositionState::MAX_STATE_BYTES + 1) as usize);
    std::fs::write(&path, oversized).unwrap();

    let err = CompositionState::try_load(&path).unwrap_err();
    assert!(
        err.to_string().contains("limit"),
        "expected size limit error, got: {err}"
    );
    // Non-regular targets (directories and symlinks) must fail closed.
    let dir_err = CompositionState::try_load(&dir).unwrap_err();
    assert!(
        dir_err.to_string().contains("regular file"),
        "expected regular file error for directory, got: {dir_err}"
    );
    #[cfg(unix)]
    {
        let target = dir.join("real.json");
        let link = dir.join("link.json");
        std::fs::write(&target, "{}").unwrap();
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let sym_err = CompositionState::try_load(&link).unwrap_err();
        assert!(
            sym_err.to_string().contains("regular file"),
            "expected regular file error for symlink, got: {sym_err}"
        );
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&target);
    }

    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(&dir);
}

#[test]
fn split_once_top_level_handles_multibyte_and_empty_separator() {
    assert_eq!(
        split_once_top_level("あいう==えお", "=="),
        Some(("あいう", "えお"))
    );
    assert_eq!(split_once_top_level("あいう", "い"), Some(("あ", "う")));
    assert_eq!(split_once_top_level("abc", ""), None);
}

#[test]
fn parse_composition_rejects_tab_indentation() {
    let yaml = "entries:\n\t- id: foo\n";
    let err = super::parser::parse_composition(yaml, &super::VarTable::new()).unwrap_err();
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("tab") || msg.contains("indent"),
        "unexpected error: {msg}"
    );
}

#[test]
fn parse_composition_rejects_unresolved_reference() {
    let yaml = "entries:\n  - id: $missing\n";
    let err = super::parser::parse_composition(yaml, &super::VarTable::new()).unwrap_err();
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("unresolved")
            || msg.contains("missing")
            || msg.contains("reference")
            || msg.contains("$missing"),
        "unexpected error: {msg}"
    );
}

#[test]
fn parse_composition_rejects_malformed_inline_entry() {
    let yaml = "entries:\n  - {id: [unterminated}\n";
    let err = super::parser::parse_composition(yaml, &super::VarTable::new()).unwrap_err();
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("inline")
            || msg.contains("expected")
            || msg.contains("syntax")
            || msg.contains("structure")
            || msg.contains("bracket")
            || msg.contains("map")
            || msg.contains("unterminated")
            || msg.contains("missing")
            || msg.contains("plugin"),
        "unexpected error: {msg}"
    );
}

#[test]
fn parse_composition_rejects_deep_nesting() {
    // Build deeply nested flow arrays to exceed parser nesting limit.
    let mut yaml = String::from("entries:\n  - ");
    for _ in 0..300 {
        yaml.push('[');
    }
    yaml.push('1');
    for _ in 0..300 {
        yaml.push(']');
    }
    yaml.push('\n');
    let err = super::parser::parse_composition(&yaml, &super::VarTable::new()).unwrap_err();
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("deep")
            || msg.contains("nest")
            || msg.contains("limit")
            || msg.contains("recursion"),
        "unexpected error: {msg}"
    );
}
