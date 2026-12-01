//! The `drivers.<name>.enabled` setting disables a driver. A disabled
//! driver reads no native source, and a config that makes one the
//! default stops every command but `gage config` and `gage native`,
//! which is how the setting is corrected.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

fn run(home: &Path, args: &[&str]) -> (i32, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_gage"))
        .args(args)
        .env("GAGE_HOME", home)
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn disable_codex(home: &Path) {
    fs::write(
        home.join("config.toml"),
        "[drivers.codex]\nenabled = false\n",
    )
    .unwrap();
}

#[test]
fn every_driver_is_enabled_until_config_disables_one() {
    let home = tempfile::tempdir().unwrap();
    let enabled = |home: &Path| -> Vec<String> {
        let (code, stdout, stderr) = run(home, &["config", "list"]);
        assert_eq!(code, 0, "{stderr}");
        stdout
            .lines()
            .filter(|line| line.contains(".enabled = "))
            .map(str::to_string)
            .collect()
    };
    assert_eq!(
        enabled(home.path()),
        [
            "drivers.claude.enabled = true",
            "drivers.codex.enabled = true",
            "drivers.pi.enabled = true",
        ]
    );
    disable_codex(home.path());
    assert_eq!(
        enabled(home.path()),
        [
            "drivers.claude.enabled = true",
            "drivers.codex.enabled = false",
            "drivers.pi.enabled = true",
        ]
    );
}

#[test]
fn a_disabled_driver_reads_no_native_source() {
    let home = tempfile::tempdir().unwrap();
    disable_codex(home.path());
    for source in ["codex", "codex:/nowhere"] {
        let (code, _stdout, stderr) = run(home.path(), &["session", "list", "--native", source]);
        assert_eq!(code, 1, "{stderr}");
        assert_eq!(
            stderr.trim_end(),
            format!(
                "gage session list: --native {source}: the codex driver is disabled; \
                 set drivers.codex.enabled to true in the config to enable it"
            )
        );
    }
    // Another driver reads its sources as before
    let (code, _stdout, stderr) = run(
        home.path(),
        &["session", "list", "--native", "claude:/nowhere"],
    );
    assert_eq!(code, 0, "{stderr}");
}

#[test]
fn a_disabled_driver_is_left_out_of_status_and_the_native_list() {
    let home = tempfile::tempdir().unwrap();
    disable_codex(home.path());
    let (_code, stdout, _stderr) = run(home.path(), &["status"]);
    assert!(stdout.contains("\n  claude\n"), "{stdout}");
    assert!(!stdout.contains("\n  codex\n"), "{stdout}");

    let (code, stdout, stderr) = run(home.path(), &["native", "list"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("claude:"), "{stdout}");
    assert!(!stdout.contains("codex"), "{stdout}");
}

#[test]
fn a_disabled_default_driver_stops_commands_and_leaves_config_usable() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("config.toml");
    fs::write(
        &config,
        "[drivers]\ndefault = \"codex\"\n\n[drivers.codex]\nenabled = false\n",
    )
    .unwrap();

    let (code, _stdout, stderr) = run(home.path(), &["scanner", "list"]);
    assert_eq!(code, 1, "{stderr}");
    assert_eq!(
        stderr.trim_end(),
        format!(
            "{}: drivers.default: the codex driver is disabled by drivers.codex.enabled, \
             so it cannot be the default driver",
            config.display()
        )
    );

    let (code, stdout, stderr) = run(home.path(), &["config", "get", "drivers.codex.enabled"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout.trim_end(), "false");
}

#[test]
fn init_refuses_to_set_up_a_disabled_driver() {
    let home = tempfile::tempdir().unwrap();
    disable_codex(home.path());
    let (code, stdout, stderr) = run(home.path(), &["init", "--yes", "--driver", "codex"]);
    assert_eq!(code, 1, "{stdout}{stderr}");
    let shown = format!("{stdout}{stderr}");
    assert!(
        shown.contains(
            "The codex driver is disabled. Set drivers.codex.enabled to true in config to set it up."
        ),
        "{shown}"
    );
}
