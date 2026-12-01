//! The site an object records: `site.name` of the user config, which
//! a command needs only when it creates an object.

use std::fs;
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

fn git(home: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(home.join("store.git"))
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}");
    String::from_utf8(output.stdout).unwrap()
}

const ADD_ISSUE: [&str; 4] = ["issue", "add", "--title", "First issue"];

#[test]
fn a_create_is_refused_until_config_names_a_site_and_a_read_is_not() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    assert_eq!(run(home, &["store", "init"]).0, 0);

    let (code, out) = run(home, &[&ADD_ISSUE[..], &["-y"]].concat());
    assert_ne!(code, 0, "{out}");
    assert!(out.contains("config names no site"), "{out}");
    assert!(out.contains("gage init"), "{out}");
    assert_eq!(git(home, &["for-each-ref", "refs/gage"]), "");

    let (code, out) = run(home, &["issue", "list"]);
    assert_eq!(code, 0, "{out}");
}

#[test]
fn an_object_records_the_site_config_names() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    fs::write(home.join("config.toml"), "[site]\nname = \"ada@engine\"\n").unwrap();
    assert_eq!(run(home, &["store", "init"]).0, 0);
    let (code, out) = run(home, &[&ADD_ISSUE[..], &["-y"]].concat());
    assert_eq!(code, 0, "{out}");

    let refs = git(
        home,
        &["for-each-ref", "--format=%(refname)", "refs/gage/1/object"],
    );
    let issue = refs.lines().next().unwrap();
    assert_eq!(
        git(home, &["cat-file", "-p", &format!("{issue}:site")]),
        "ada@engine\n"
    );

    let (code, out) = run(home, &["config", "get", "site.name"]);
    assert_eq!((code, out.as_str()), (0, "ada@engine\n"));
}

#[test]
fn a_site_name_that_is_not_one_line_of_text_is_an_error() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    fs::write(home.join("config.toml"), "[site]\nname = \"\"\n").unwrap();
    let (code, out) = run(home, &["issue", "list"]);
    assert_ne!(code, 0, "{out}");
    assert!(out.contains("site.name"), "{out}");
    assert!(out.contains("is empty"), "{out}");
}
