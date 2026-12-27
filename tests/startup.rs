use std::process::Command;

#[test]
fn launch_requires_a_saved_enabled_agent_without_starting_the_panel() {
    let root = tempfile::tempdir().unwrap();
    for agent in ["claude", "gpt"] {
        let output = Command::new(env!("CARGO_BIN_EXE_anew"))
            .args(["launch", agent])
            .env("XDG_CONFIG_HOME", root.path())
            .env_remove("ANEW_CODEX_HOME")
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("启用"));
        assert!(!root.path().join("anew").exists());
    }
}

#[test]
fn credential_helpers_do_not_print_an_unconfigured_key() {
    let root = tempfile::tempdir().unwrap();
    for command in ["--claude-desktop-credential", "--codex-credential"] {
        let output = Command::new(env!("CARGO_BIN_EXE_anew"))
            .arg(command)
            .arg(root.path())
            .arg(uuid::Uuid::new_v4().to_string())
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(std::fs::read_dir(root.path()).unwrap().next().is_none());
    }
}

/// Verifies that the built binary starts, reports its version, and exits cleanly.
#[test]
fn binary_starts_and_exits_successfully() {
    let output = Command::new(env!("CARGO_BIN_EXE_anew"))
        .output()
        .expect("launch the built application binary");

    assert!(
        output.status.success(),
        "unexpected exit status {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 startup output");
    assert_eq!(
        stdout.trim_end(),
        concat!(env!("CARGO_PKG_NAME"), " ", env!("CARGO_PKG_VERSION"))
    );
}
