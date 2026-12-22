use std::fs;
use std::process::{Command, Stdio};

#[test]
fn bug_report_exits_zero_on_closed_stdout_pipe() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("session.log");
    fs::write(&log, "2026-01-01T00:00:00Z start\n").unwrap();

    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);

    let status = Command::new(env!("CARGO_BIN_EXE_inkmark"))
        .arg("--bug-report")
        .env("INKMARK_LOG", &log)
        .stdout(Stdio::from(writer))
        .stderr(Stdio::piped())
        .status()
        .unwrap();

    assert!(status.success(), "expected exit 0 on EPIPE, got {status}");
}

#[test]
fn bug_report_sanitizes_when_home_is_unset_and_warns_on_inkmark_log() {
    let dir = tempfile::tempdir().unwrap();
    let fake_home = dir.path().join("fakeuser");
    let state_dir = fake_home.join(".local/state");
    let log_dir = state_dir.join("inkmark");
    fs::create_dir_all(&log_dir).unwrap();
    let log = log_dir.join("session.log");
    fs::write(
        &log,
        format!(
            "2026-01-01T00:00:00Z open file://{}/notes.md /run/media/alice/USB/doc.md\n",
            fake_home.display()
        ),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_inkmark"))
        .arg("--bug-report")
        .env_remove("HOME")
        .env_remove("INKMARK_LOG")
        .env("XDG_STATE_HOME", &state_dir)
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("file://~/notes.md"), "{stdout}");
    assert!(stdout.contains("/run/media/<user>/USB/doc.md"), "{stdout}");
    assert!(
        stdout.contains("~/.local/state/inkmark/session.log"),
        "{stdout}"
    );
    assert!(!stdout.contains(&fake_home.to_string_lossy().to_string()));
    assert!(!stdout.contains("/run/media/alice"));
    assert!(stdout.contains("Review this report and redact any private file names or paths"));
}
