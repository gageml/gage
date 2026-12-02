//! `gage backup` over several backup remotes.

use std::path::Path;
use std::process::{Command, Stdio};

fn run(home: &Path, args: &[&str]) -> (i32, String) {
    run_in(home, home, args)
}

fn run_in(home: &Path, cwd: &Path, args: &[&str]) -> (i32, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_gage"))
        .args(args)
        .env("GAGE_HOME", home)
        .env("USER", "tester")
        .env_remove("GAGE_STORE")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let mut text = String::from_utf8(output.stdout).unwrap();
    text.push_str(&String::from_utf8(output.stderr).unwrap());
    (output.status.code().unwrap(), text)
}

/// The object refs the repository at `dir/<name>` holds.
fn object_refs(dir: &Path, name: &str) -> Vec<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir.join(name))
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

#[test]
fn one_batch_sends_a_limited_count_and_a_later_run_sends_the_rest() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    store_with_backup_remotes(home, &["nas.git"]);
    for title in ["Second issue", "Third issue"] {
        let (code, out) = run(home, &["issue", "add", "--title", title, "-y"]);
        assert_eq!(code, 0, "{out}");
    }
    let stored = object_refs(home, "store.git");
    assert_eq!(stored.len(), 3);

    let (code, out) = run(home, &["backup", "--stored", "--one-batch", "2", "-y"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("Backing up 2 of 3 refs to nas.git"), "{out}");
    assert!(
        out.contains("Backed up 2 refs to nas.git; 1 not yet sent"),
        "{out}"
    );
    assert_eq!(object_refs(home, "nas.git"), stored[..2], "{out}");

    let (code, out) = run(home, &["backup", "--stored", "--one-batch", "2", "-y"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("Backed up 1 ref to nas.git"), "{out}");
    assert!(!out.contains("not yet sent"), "{out}");
    assert_eq!(object_refs(home, "nas.git"), stored, "{out}");

    let (code, out) = run(home, &["backup", "--stored", "-y"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("Everything up to date on nas.git"), "{out}");

    let (code, out) = run(home, &["backup", "--stored", "--one-batch", "0", "-y"]);
    assert_ne!(code, 0, "{out}");
}

/// Makes the repository at `home/<name>` reject a push of more than
/// `limit` refs.
fn reject_pushes_over(home: &Path, name: &str, limit: usize) {
    use std::os::unix::fs::PermissionsExt;
    let hook = home.join(name).join("hooks/pre-receive");
    let script = format!(
        "#!/bin/sh\nif [ \"$(wc -l)\" -gt {limit} ]; then\n  echo too many refs >&2\n  exit 1\nfi\n"
    );
    std::fs::write(&hook, script).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A store that holds `issues` issues and the backup remote `nas.git`.
fn store_with_issues(home: &Path, issues: usize) -> Vec<String> {
    store_with_backup_remotes(home, &["nas.git"]);
    for n in 1..issues {
        let title = format!("Issue {n}");
        let (code, out) = run(home, &["issue", "add", "--title", &title, "-y"]);
        assert_eq!(code, 0, "{out}");
    }
    let stored = object_refs(home, "store.git");
    assert_eq!(stored.len(), issues);
    stored
}

#[test]
fn batch_sends_everything_in_pushes_of_the_given_size() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let stored = store_with_issues(home, 5);
    reject_pushes_over(home, "nas.git", 2);

    let (code, out) = run(home, &["backup", "--stored", "--batch", "2", "-y"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("Batch 1: 2 refs (0 of 5 sent)"), "{out}");
    assert!(out.contains("Batch 3: 1 ref (4 of 5 sent)"), "{out}");
    assert!(out.contains("Backed up 5 refs to nas.git"), "{out}");
    assert!(!out.contains("rejected"), "{out}");
    assert_eq!(object_refs(home, "nas.git"), stored, "{out}");
}

#[test]
fn batch_halves_its_size_when_the_remote_rejects_a_push() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let stored = store_with_issues(home, 5);
    reject_pushes_over(home, "nas.git", 2);

    let (code, out) = run(home, &["backup", "--stored", "--batch", "4", "-y"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("Batch of 4 was rejected; continuing with batches of 2"),
        "{out}"
    );
    assert!(out.contains("Batch 4: 1 ref (4 of 5 sent)"), "{out}");
    assert!(out.contains("Backed up 5 refs to nas.git"), "{out}");
    assert_eq!(object_refs(home, "nas.git"), stored, "{out}");
}

#[test]
fn batch_stops_when_the_smallest_batch_is_rejected() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    store_with_issues(home, 3);
    reject_pushes_over(home, "nas.git", 0);

    let (code, out) = run(home, &["backup", "--stored", "--batch", "2", "-y"]);
    assert_ne!(code, 0, "{out}");
    assert!(
        out.contains("gage backup: backup to nas.git was rejected; 3 not yet sent"),
        "{out}"
    );
    assert!(object_refs(home, "nas.git").is_empty(), "{out}");

    let args = ["backup", "--batch", "2", "--one-batch", "2", "-y"];
    assert_ne!(run(home, &args).0, 0);
}

/// A bare repository at `dir/<name>`, added as the backup remote
/// `name` of the store in use in `cwd`.
fn add_backup_remote(home: &Path, cwd: &Path, dir: &Path, name: &str) {
    let url = dir.join(name);
    let status = Command::new("git")
        .args(["init", "--quiet", "--bare"])
        .arg(&url)
        .status()
        .unwrap();
    assert!(status.success(), "git init {name}");
    let (code, out) = run_in(
        home,
        cwd,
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

#[test]
fn a_backup_of_a_project_store_does_not_add_the_sources_of_the_user_config() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    let home = dir.join("home");
    let project = dir.join("project");
    let sessions = dir.join("claude/projects/-w-proj");
    for made in [&home, &project.join(".gage"), &sessions] {
        std::fs::create_dir_all(made).unwrap();
    }
    std::fs::write(
        sessions.join("11111111-2222-4333-8444-555555555555.jsonl"),
        "{\"type\":\"user\",\"uuid\":\"aaaaaaaa-2222-4333-8444-555555555555\",\
         \"parentUuid\":null,\"sessionId\":\"11111111-2222-4333-8444-555555555555\",\
         \"timestamp\":\"2026-01-01T00:00:00.000Z\",\"cwd\":\"/w/proj\",\
         \"message\":{\"role\":\"user\",\"content\":\"Hello\"}}\n",
    )
    .unwrap();
    let source = format!("claude:{}", dir.join("claude").display());
    std::fs::write(
        home.join("config.toml"),
        format!("[site]\nname = \"ada@engine\"\n\n[backup]\nnative = [\"{source}\"]\n"),
    )
    .unwrap();
    let project_config = project.join(".gage/config.toml");
    std::fs::write(&project_config, "[store]\npath = \".gage/store.git\"\n").unwrap();
    assert_eq!(run_in(&home, &project, &["store", "init"]).0, 0);
    add_backup_remote(&home, &project, &dir, "project-nas.git");

    let (code, out) = run_in(&home, &project, &["backup", "-y"]);
    assert_eq!(code, 0, "{out}");
    assert!(!out.contains("Sources"), "{out}");
    assert!(object_refs(&dir, "project-nas.git").is_empty(), "{out}");

    // The user's store is backed up with the user's sources
    assert_eq!(run(&home, &["store", "init"]).0, 0);
    add_backup_remote(&home, &home, &dir, "nas.git");
    let (code, out) = run(&home, &["backup", "-y"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("Added 1 session"), "{out}");
    assert_eq!(object_refs(&dir, "nas.git").len(), 1, "{out}");

    // A project that lists a source has it added to the project store
    std::fs::write(
        &project_config,
        format!("[store]\npath = \".gage/store.git\"\n\n[backup]\nnative = [\"{source}\"]\n"),
    )
    .unwrap();
    let (code, out) = run_in(&home, &project, &["backup", "-y"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(object_refs(&dir, "project-nas.git").len(), 1, "{out}");
}
