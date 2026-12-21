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
