use std::process::Command;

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
