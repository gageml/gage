//! `gage backup` over several backup remotes.

use std::path::Path;
use std::process::{Command, Stdio};

fn run(home: &Path, args: &[&str]) -> (i32, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_gage"))
        .args(args)
        .env("GAGE_HOME", home)
        .env("USER", "tester")
        .env_remove("GAGE_STORE")
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let mut text = String::from_utf8(output.stdout).unwrap();
    text.push_str(&String::from_utf8(output.stderr).unwrap());
    (output.status.code().unwrap(), text)
}

/// The object refs the repository at `home/<name>` holds.
fn object_refs(home: &Path, name: &str) -> Vec<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(home.join(name))
        .args(["for-each-ref", "--format=%(refname)", "refs/gage/1/object"])
        .output()
        .unwrap();
    assert!(output.status.success(), "git for-each-ref in {name}");
    let text = String::from_utf8(output.stdout).unwrap();
    text.lines().map(ToString::to_string).collect()
}

/// A store that holds one issue, and the bare repositories `names`,
/// each added as a backup remote of the same name.
fn store_with_backup_remotes(home: &Path, names: &[&str]) {
    std::fs::write(home.join("config.toml"), "[site]\nname = \"ada@engine\"\n").unwrap();
    assert_eq!(run(home, &["store", "init"]).0, 0);
    let (code, out) = run(home, &["issue", "add", "--title", "First issue", "-y"]);
    assert_eq!(code, 0, "{out}");
    for name in names {
        let status = Command::new("git")
            .args(["init", "--quiet", "--bare"])
            .arg(home.join(name))
            .status()
            .unwrap();
        assert!(status.success(), "git init {name}");
        let url = home.join(name);
        let (code, out) = run(
            home,
            &[
                "remote",
                "add",
                name,
                url.to_str().unwrap(),
                "--backup",
                "-y",
            ],
        );
        assert_eq!(code, 0, "{out}");
    }
}

#[test]
fn a_backup_with_no_argument_sends_to_every_backup_remote() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    store_with_backup_remotes(home, &["nas.git", "offsite.git"]);
    let stored = object_refs(home, "store.git");
    assert_eq!(stored.len(), 1);

    let (code, out) = run(home, &["backup", "--stored", "-y"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(object_refs(home, "nas.git"), stored, "{out}");
    assert_eq!(object_refs(home, "offsite.git"), stored, "{out}");
}

#[test]
fn a_backup_takes_several_targets_and_leaves_the_others_alone() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    store_with_backup_remotes(home, &["nas.git", "offsite.git", "spare.git"]);
    let stored = object_refs(home, "store.git");

    let (code, out) = run(home, &["backup", "nas.git", "spare.git", "--stored", "-y"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(object_refs(home, "nas.git"), stored, "{out}");
    assert_eq!(object_refs(home, "spare.git"), stored, "{out}");
    assert!(object_refs(home, "offsite.git").is_empty(), "{out}");
}

#[test]
fn a_remote_that_fails_is_named_and_the_rest_are_still_backed_up() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    store_with_backup_remotes(home, &["gone.git", "nas.git"]);
    std::fs::remove_dir_all(home.join("gone.git")).unwrap();
    let stored = object_refs(home, "store.git");

    let (code, out) = run(home, &["backup", "--stored", "-y"]);
    assert_ne!(code, 0, "{out}");
    assert!(
        out.contains("gage backup: backup did not complete for gone.git"),
        "{out}"
    );
    assert_eq!(object_refs(home, "nas.git"), stored, "{out}");
}
