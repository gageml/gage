//! `--stored-remote` on the commands that read the store: each reads
//! the objects fetched from the remote, and each command that writes
//! refuses the option.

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

fn ok(home: &Path, args: &[&str]) -> String {
    let (code, out) = run(home, args);
    assert_eq!(code, 0, "gage {args:?}: {out}");
    out
}

/// The output of a run that fails.
fn refused(home: &Path, args: &[&str]) -> String {
    let (code, out) = run(home, args);
    assert_ne!(code, 0, "gage {args:?}: {out}");
    out
}

/// A Gage home under `root` with an empty store.
fn site(root: &Path, name: &str) -> std::path::PathBuf {
    let home = root.join(name);
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[site]\nname = \"tester@testhost\"\n",
    )
    .unwrap();
    ok(&home, &["store", "init"]);
    home
}

/// A home whose store has one issue of its own and a remote `acme`
/// that an issue and a note were fetched from.
fn home_with_fetched(root: &Path) -> std::path::PathBuf {
    let theirs = site(root, "theirs");
    ok(&theirs, &["issue", "add", "--title", "Their issue", "-y"]);
    ok(&theirs, &["note", "add", "Their note", "-y"]);
    let home = site(root, "home");
    ok(&home, &["issue", "add", "--title", "Our issue", "-y"]);
    let url = theirs.join("store.git");
    ok(
        &home,
        &["remote", "add", "acme", url.to_str().unwrap(), "-y"],
    );
    ok(&home, &["fetch", "acme", "--all", "-y"]);
    home
}

#[test]
fn the_read_commands_read_what_was_fetched_from_the_remote() {
    let root = tempfile::tempdir().unwrap();
    let home = home_with_fetched(root.path());

    let ours = ok(&home, &["issue", "list"]);
    assert!(ours.contains("Our issue"), "{ours}");
    assert!(!ours.contains("Their issue"), "{ours}");

    // The option is accepted before the subcommand and after it
    for args in [
        &["issue", "list", "--stored-remote", "acme"][..],
        &["issue", "-R", "acme", "list"],
    ] {
        let out = ok(&home, args);
        assert!(out.contains("Their issue"), "gage {args:?}: {out}");
        assert!(!out.contains("Our issue"), "gage {args:?}: {out}");
    }

    let out = ok(&home, &["note", "list", "-R", "acme"]);
    assert!(out.contains("Their note"), "{out}");
    let out = ok(&home, &["note", "list"]);
    assert!(!out.contains("Their note"), "{out}");

    for args in [
        &["tag", "list", "-R", "acme"][..],
        &["dataset", "list", "-R", "acme"],
        &["share", "list", "-R", "acme"],
        &["attachment", "list", "-R", "acme"],
    ] {
        ok(&home, args);
    }

    let out = refused(&home, &["issue", "list", "-R", "nowhere"]);
    assert!(out.contains("gage issue list:"), "{out}");
    assert!(out.contains("nowhere"), "{out}");
}

#[test]
fn the_commands_that_write_refuse_a_stored_remote() {
    let root = tempfile::tempdir().unwrap();
    let home = home_with_fetched(root.path());
    let before = refs(&home);
    assert!(!before.is_empty());

    for args in [
        &["issue", "add", "--title", "x", "-y"][..],
        &["issue", "delete", "x", "-y"],
        &["issue", "close", "x"],
        &["issue", "open", "x"],
        &["issue", "comment", "x", "-m", "text"],
        &["note", "add", "x", "-y"],
        &["note", "edit", "x"],
        &["note", "delete", "x", "-y"],
        &["tag", "add", "name", "x"],
        &["tag", "rename", "a", "b"],
        &["tag", "delete", "a", "-y"],
        &["dataset", "add", "-y"],
        &["dataset", "refresh", "x"],
        &["dataset", "delete", "x", "-y"],
        &["dataset", "link", "x", "y"],
        &["dataset", "unlink", "x", "y"],
        &["share", "add", "-y"],
        &["share", "edit", "x", "--description", "d"],
        &["share", "delete", "x", "-y"],
        &["share", "link", "x", "y"],
        &["share", "unlink", "x", "y"],
        &["attachment", "add", ".", "-y"],
        &["attachment", "delete", "x", "-y"],
    ] {
        let mut given = args.to_vec();
        given.extend(["-R", "acme"]);
        let out = refused(&home, &given);
        let expected = format!(
            "gage {} {}: --stored-remote does not apply; objects fetched from a remote are \
             read only",
            args[0], args[1]
        );
        assert!(out.contains(&expected), "gage {given:?}: {out}");
    }

    assert_eq!(refs(&home), before, "a refused command wrote the store");
}

/// Every ref of the store under `home` with the commit it names. A
/// command that writes the store changes a ref, so equal lists before
/// and after a command show that it wrote nothing.
fn refs(home: &Path) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(home.join("store.git"))
        .args(["for-each-ref", "--format=%(refname) %(objectname)"])
        .output()
        .unwrap();
    assert!(output.status.success(), "git for-each-ref");
    String::from_utf8(output.stdout).unwrap()
}
