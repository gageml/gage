//! What `gage push`, `fetch`, `merge`, `pull`, `backup`, and `restore`
//! do with a backup remote and with a mirror.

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

/// The object refs the repository at `repository` holds, each with
/// its commit.
fn object_refs(repository: &Path) -> Vec<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args([
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/gage/1/object",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "git for-each-ref");
    let text = String::from_utf8(output.stdout).unwrap();
    text.lines().map(ToString::to_string).collect()
}

/// The ids of the objects the repository at `repository` holds.
fn object_ids(repository: &Path) -> Vec<String> {
    object_refs(repository)
        .iter()
        .map(|line| {
            let name = line.split(' ').next().unwrap();
            name.rsplit('/').next().unwrap().to_string()
        })
        .collect()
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

/// A Gage home under `root` whose store holds two issues.
fn site_with_issues(root: &Path, name: &str) -> std::path::PathBuf {
    let home = site(root, name);
    for title in ["First issue", "Second issue"] {
        ok(&home, &["issue", "add", "--title", title, "-y"]);
    }
    home
}

fn bare_repository(root: &Path, name: &str) -> String {
    let path = root.join(name);
    let status = Command::new("git")
        .args(["init", "--quiet", "--bare"])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success(), "git init {name}");
    path.to_str().unwrap().to_string()
}

fn add_remote(home: &Path, name: &str, url: &str, role: Option<&str>) {
    let mut args = vec!["remote", "add", name, url, "-y"];
    if let Some(role) = role {
        args.push(match role {
            "backup" => "--backup",
            "mirror" => "--mirror",
            other => panic!("no role {other}"),
        });
    }
    ok(home, &args);
}

#[test]
fn a_backup_remote_is_backed_up_to_and_refuses_the_other_transfers() {
    let root = tempfile::tempdir().unwrap();
    let home = site_with_issues(root.path(), "home");
    let offsite = bare_repository(root.path(), "offsite.git");
    add_remote(&home, "offsite", &offsite, Some("backup"));
    let id = object_ids(&home.join("store.git")).remove(0);

    let out = refused(&home, &["push", "offsite", &id, "-y"]);
    assert!(
        out.contains(
            "gage push: cannot push to offsite because its role is 'backup' - \
             use 'gage backup' instead"
        ),
        "{out}"
    );
    assert!(object_refs(Path::new(&offsite)).is_empty());

    ok(&home, &["backup", "--stored", "-y"]);
    assert_eq!(
        object_refs(Path::new(&offsite)),
        object_refs(&home.join("store.git"))
    );

    for args in [
        &["fetch", "offsite", "-y"][..],
        &["fetch", "offsite", "--all", "-y"],
    ] {
        let out = refused(&home, args);
        assert!(
            out.contains(
                "gage fetch: cannot fetch from offsite because its role is 'backup' - \
                 use 'gage restore' instead"
            ),
            "gage {args:?}: {out}"
        );
    }

    for (args, action) in [
        (&["merge", "offsite", "--all", "-y"][..], "merge from"),
        (&["merge", "offsite", &id, "-y"], "merge from"),
        (&["pull", "offsite", "--all", "-y"], "pull from"),
        (&["pull", "offsite", &id, "-y"], "pull from"),
    ] {
        let out = refused(&home, args);
        let expected = format!(
            "gage {}: cannot {action} offsite because its role is 'backup' - \
             use 'gage restore' instead",
            args[0]
        );
        assert!(out.contains(&expected), "gage {args:?}: {out}");
    }

    // The same repository given as a path has no role
    ok(&home, &["push", &offsite, &id, "-y"]);
    ok(&home, &["pull", &offsite, "--all", "-y"]);
}

#[test]
fn a_restore_into_an_empty_store_takes_everything_a_backup_remote_holds() {
    let root = tempfile::tempdir().unwrap();
    let home = site_with_issues(root.path(), "home");
    let offsite = bare_repository(root.path(), "offsite.git");
    add_remote(&home, "offsite", &offsite, Some("backup"));
    ok(&home, &["backup", "--stored", "-y"]);
    let held = object_refs(&home.join("store.git"));
    assert_eq!(held.len(), 2);

    let fresh = site(root.path(), "fresh");
    let out = refused(&fresh, &["restore", "-y"]);
    assert!(
        out.contains(
            "gage restore: cannot restore because the store has no backup remote - \
             use 'gage remote add --backup' to add one"
        ),
        "{out}"
    );

    add_remote(&fresh, "offsite", &offsite, Some("backup"));
    let out = ok(&fresh, &["restore", "-y"]);
    assert!(out.contains("Restored from offsite: 2 created"), "{out}");
    assert_eq!(object_refs(&fresh.join("store.git")), held);
    let listed = ok(&fresh, &["issue", "list"]);
    assert!(
        listed.contains("First issue") && listed.contains("Second issue"),
        "{listed}"
    );

    let out = ok(&fresh, &["restore", "offsite", "-y"]);
    assert!(out.contains("Restored from offsite: 2 up to date"), "{out}");

    let spare = bare_repository(root.path(), "spare.git");
    add_remote(&fresh, "spare", &spare, Some("backup"));
    let out = refused(&fresh, &["restore", "-y"]);
    assert!(
        out.contains(
            "gage restore: cannot restore because the store has 2 backup remotes - \
             name one of: offsite, spare"
        ),
        "{out}"
    );
    ok(&fresh, &["restore", "offsite", "--theirs", "-y"]);
}

#[test]
fn a_restore_takes_a_backup_remote_and_nothing_else() {
    let root = tempfile::tempdir().unwrap();
    let home = site(root.path(), "home");
    let other = bare_repository(root.path(), "other.git");
    add_remote(&home, "site", &other, Some("mirror"));
    add_remote(&home, "up", &other, None);

    let out = refused(&home, &["restore", "site", "-y"]);
    assert!(
        out.contains("gage restore: cannot restore from site because its role is 'mirror'"),
        "{out}"
    );
    let out = refused(&home, &["restore", "up", "-y"]);
    assert!(
        out.contains("gage restore: cannot restore from up because it has no role"),
        "{out}"
    );
    let out = refused(&home, &["restore", &other, "-y"]);
    assert!(out.contains("because it is not a remote"), "{out}");

    let out = refused(&home, &["backup", "site", "--stored", "-y"]);
    assert!(
        out.contains(
            "gage backup: cannot back up to site because its role is 'mirror' - \
             use a remote added with 'gage remote add --backup' instead"
        ),
        "{out}"
    );
    let out = refused(&home, &["backup", "up", "--stored", "-y"]);
    assert!(
        out.contains("gage backup: cannot back up to up because it has no role"),
        "{out}"
    );
}

#[test]
fn a_mirror_is_fetched_whole_merged_from_by_name_and_never_sent_to() {
    let root = tempfile::tempdir().unwrap();
    let theirs = site_with_issues(root.path(), "theirs");
    let their_store = theirs.join("store.git");
    let ids = object_ids(&their_store);
    let home = site(root.path(), "home");
    ok(&home, &["issue", "add", "--title", "Our issue", "-y"]);
    let ours = object_ids(&home.join("store.git")).remove(0);
    add_remote(&home, "site", their_store.to_str().unwrap(), Some("mirror"));

    let out = refused(&home, &["fetch", "site", &ids[0], "-y"]);
    assert!(
        out.contains(
            "gage fetch: cannot fetch named objects from site because its role is 'mirror' - \
             use 'gage fetch site' and 'gage merge site <OBJECT>...' instead"
        ),
        "{out}"
    );
    let out = ok(&home, &["fetch", "site", "--list"]);
    assert!(out.contains("2 objects (2 new)"), "{out}");

    let out = ok(&home, &["fetch", "site", "-y"]);
    assert!(
        out.contains("Fetched from site: 2 objects, 0 tags"),
        "{out}"
    );
    assert!(
        out.contains("Merge into store with: gage merge site <OBJECT>..."),
        "{out}"
    );
    ok(&home, &["fetch", "site", "--all", "-y"]);
    assert_eq!(
        object_ids(&home.join("store.git")),
        std::slice::from_ref(&ours)
    );

    // What the fetch took is read apart from the store's own objects
    let query = "select count(*) as n from issue";
    let out = ok(&home, &["query", "--stored-remote", "site", query]);
    assert!(out.contains('2'), "{out}");
    let out = ok(&home, &["store", "status"]);
    assert!(out.contains("(mirror)"), "{out}");

    for args in [
        &["merge", "site", "--all", "-y"][..],
        &["merge", "site", "-y"],
    ] {
        let out = refused(&home, args);
        assert!(
            out.contains(
                "gage merge: cannot merge from site without naming objects because its role is \
                 'mirror' - use 'gage merge site <OBJECT>...' instead"
            ),
            "gage {args:?}: {out}"
        );
    }
    assert_eq!(
        object_ids(&home.join("store.git")),
        std::slice::from_ref(&ours)
    );

    let out = ok(&home, &["merge", "site", &ids[0], "-y"]);
    assert!(out.contains("Merged from site: 1 created"), "{out}");
    let mut expected = vec![ours.clone(), ids[0].clone()];
    expected.sort();
    assert_eq!(object_ids(&home.join("store.git")), expected);

    let out = refused(&home, &["push", "site", &ours, "-y"]);
    assert!(
        out.contains(
            "gage push: cannot push to site because its role is 'mirror' - \
             use a remote that has no role instead"
        ),
        "{out}"
    );
    for args in [
        &["pull", "site", "--all", "-y"][..],
        &["pull", "site", &ids[1], "-y"],
    ] {
        let out = refused(&home, args);
        assert!(
            out.contains(
                "gage pull: cannot pull from site because its role is 'mirror' - \
                 use 'gage fetch' and 'gage merge' instead"
            ),
            "gage {args:?}: {out}"
        );
    }
    assert_eq!(object_ids(&their_store), ids);
    assert_eq!(object_ids(&home.join("store.git")), expected);
}

#[test]
fn a_role_is_set_listed_and_kept_apart_from_default_objects() {
    let root = tempfile::tempdir().unwrap();
    let home = site(root.path(), "home");
    let url = bare_repository(root.path(), "other.git");

    add_remote(&home, "offsite", &url, Some("backup"));
    add_remote(&home, "site", &url, Some("mirror"));
    add_remote(&home, "up", &url, None);
    let listed = ok(&home, &["remote", "list"]);
    assert!(listed.contains("Role"), "{listed}");
    assert!(!listed.contains("Backup"), "{listed}");
    let row = |name: &str| {
        let line = listed.lines().find(|l| l.contains(&format!(" {name} ")));
        line.unwrap_or_else(|| panic!("no row for {name}: {listed}"))
            .to_string()
    };
    assert!(row("offsite").contains(" backup "), "{listed}");
    assert!(row("site").contains(" mirror "), "{listed}");
    assert!(!row("up").contains("backup") && !row("up").contains("mirror"));

    let out = refused(&home, &["remote", "edit", "site", "--push", "work", "-y"]);
    assert!(
        out.contains("cannot set objects to push for site because its role is 'mirror'"),
        "{out}"
    );
    let out = refused(
        &home,
        &[
            "remote", "add", "new", &url, "--backup", "--fetch", "x", "-y",
        ],
    );
    assert!(
        out.contains("cannot set objects to fetch for new because its role is 'backup'"),
        "{out}"
    );
    assert!(!ok(&home, &["remote", "list"]).contains(" new "));

    ok(&home, &["remote", "edit", "up", "--push", "work", "-y"]);
    let out = refused(&home, &["remote", "edit", "up", "--backup", "-y"]);
    assert!(
        out.contains(
            "cannot set the role of up to 'backup' because it records objects to push - \
             use 'gage remote edit up --no-push' first"
        ),
        "{out}"
    );
    ok(
        &home,
        &["remote", "edit", "up", "--no-push", "--backup", "-y"],
    );
    let out = refused(&home, &["remote", "edit", "up", "--no-mirror", "-y"]);
    assert!(
        out.contains("cannot clear the 'mirror' role of up because its role is 'backup'"),
        "{out}"
    );
    ok(
        &home,
        &[
            "remote",
            "edit",
            "up",
            "--no-backup",
            "--fetch",
            "theirs",
            "-y",
        ],
    );
    let out = refused(&home, &["remote", "edit", "up", "--no-backup", "-y"]);
    assert!(
        out.contains("cannot clear the 'backup' role of up because it has no role"),
        "{out}"
    );
    let listed = ok(&home, &["remote", "list"]);
    let up = listed.lines().find(|l| l.contains(" up ")).unwrap();
    assert!(up.contains("theirs") && !up.contains("backup"), "{listed}");

    for gone in [
        &["remote", "add", "x", &url, "--role", "backup", "-y"][..],
        &["remote", "edit", "up", "--role", "backup", "-y"],
        &["remote", "edit", "up", "--no-role", "-y"],
        &["merge", "up", "--type", "issue", "-y"],
        &["pull", "up", "--type", "issue", "-y"],
    ] {
        let out = refused(&home, gone);
        assert!(out.contains("unexpected argument"), "gage {gone:?}: {out}");
    }
}
