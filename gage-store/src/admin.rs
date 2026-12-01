//! Store administration: creating the bare repository, reading its
//! status, running `fsck`, and running `gc`. These operations touch
//! the store as a Git repository; the Gage-object concepts they do
//! not depend on live in [`crate::object`].

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use gage_core::config::{default_cache_root, gage_home};

use crate::git::{git_cmd, git_in, run};
use crate::remote::{Remote, RemoteStore};
use crate::store::{locate, read_config_u32, remove_index_file};
use crate::{Store, StoreError};

/// The ref generation stamped into `gage.version` at init, the
/// repository's own record of the layout it was created for. The refs
/// themselves carry it in their names; see [`crate::refs`].
pub const STORE_VERSION: u32 = crate::refs::GENERATION;

/// The hook scripts' version, recorded in the store as
/// `gage.hookVersion`. Bumped with any change to either script; a
/// store whose recorded version differs has its hooks rewritten at
/// open, so an upgraded build repairs every store it touches.
pub const HOOK_VERSION: u32 = 3;
const HOOK_VERSION_KEY: &str = "gage.hookVersion";

/// Settings every store carries. `denyDeletes` and `denyNonFastForwards`
/// cover `refs/heads/*` and are branch-scoped by git; the Gage refs
/// are protected by the `update` hook installed below. `fsckObjects`
/// verifies every object received over the wire. `push.default`
/// makes a `git push <remote>` with no refspec an error, and
/// `core.hooksPath` pins the hook directory to the store's own so a
/// user's global setting cannot redirect the hooks.
const STORE_CONFIG: [(&str, &str); 5] = [
    ("receive.denyDeletes", "true"),
    ("receive.denyNonFastForwards", "true"),
    ("transfer.fsckObjects", "true"),
    ("push.default", "nothing"),
    ("core.hooksPath", "hooks"),
];

/// Update hook script installed at `hooks/update` on init. The script
/// enforces the ref rules for this generation's object, tag, and key
/// refs and accepts every other ref, so a later generation can be
/// pushed into a repository initialized for this one.
pub(crate) const UPDATE_HOOK: &str = include_str!("hooks/update");

/// Relative path of the update hook inside the store.
pub(crate) const UPDATE_HOOK_PATH: &str = "hooks/update";

/// Pre-push hook script installed at `hooks/pre-push` on init. The
/// script accepts a push to a backup remote, or one whose ref set
/// Gage approved through `GAGE_PUSH_APPROVAL`, and rejects any other.
pub(crate) const PRE_PUSH_HOOK: &str = include_str!("hooks/pre-push");

/// Relative path of the pre-push hook inside the store.
pub(crate) const PRE_PUSH_HOOK_PATH: &str = "hooks/pre-push";

/// The store a config file names for this process, once named
static CONFIG_STORE: OnceLock<PathBuf> = OnceLock::new();

/// Name the store that the config in effect names, which
/// [`store_path`] returns when `GAGE_STORE` is not set. The path is
/// fixed once set. Naming a different one afterwards is refused with
/// the path already set.
pub fn set_config_store(path: PathBuf) -> Result<(), PathBuf> {
    let set = CONFIG_STORE.get_or_init(|| path.clone());
    if *set == path {
        Ok(())
    } else {
        Err(set.clone())
    }
}

/// The site this process creates objects at, once named
static SITE: OnceLock<String> = OnceLock::new();

/// Name the site of this process: what each store opened afterwards
/// writes as the `site` marker of an object it creates. A name is one
/// line with something on it, because the marker is. The name is
/// fixed once set, and naming a different one afterwards is refused.
pub fn set_site(name: &str) -> Result<(), StoreError> {
    check_site_name(name)?;
    let set = SITE.get_or_init(|| name.to_string());
    if set == name {
        Ok(())
    } else {
        Err(StoreError::SiteName {
            name: name.to_string(),
            reason: format!("is not the site already named, {set:?}"),
        })
    }
}

/// Refuse a site name the `site` marker cannot hold.
pub fn check_site_name(name: &str) -> Result<(), StoreError> {
    let reason = if name.trim().is_empty() {
        "is empty"
    } else if name.contains(['\n', '\r']) {
        "has a line break"
    } else {
        return Ok(());
    };
    Err(StoreError::SiteName {
        name: name.to_string(),
        reason: reason.to_string(),
    })
}

/// The site a store opened now creates objects at: the one
/// [`set_site`] named, none when the process named none. The crate's
/// own tests name none and create objects at [`TEST_SITE`].
pub(crate) fn process_site() -> Option<String> {
    SITE.get().cloned().or_else(unnamed_site)
}

#[cfg(not(test))]
fn unnamed_site() -> Option<String> {
    None
}

#[cfg(test)]
fn unnamed_site() -> Option<String> {
    Some(TEST_SITE.to_string())
}

#[cfg(test)]
pub(crate) const TEST_SITE: &str = "tester@testhost";

/// What selected the store [`store_path`] returns
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreOrigin {
    /// The `GAGE_STORE` variable
    Variable,
    /// The `store.path` setting of a config file, through
    /// [`set_config_store`]
    Config,
    /// The Gage home
    Home,
}

/// Path to the default store: `$GAGE_STORE` when set, else the
/// store a config file names when [`set_config_store`] named one, else
/// `<gage_home>/store.git`, located as [`locate`] does so a working
/// tree names its repository. The variable and the setting move the
/// store alone; the cache, config, and everything else under the
/// home stay where `GAGE_HOME` puts them.
pub fn store_path() -> PathBuf {
    locate(&default_store().0)
}

/// What selected the store [`store_path`] returns.
pub fn store_origin() -> StoreOrigin {
    default_store().1
}

fn default_store() -> (PathBuf, StoreOrigin) {
    store_path_from(
        env::var_os("GAGE_STORE").as_deref(),
        CONFIG_STORE.get().map(PathBuf::as_path),
        &gage_home(),
    )
}

/// The store path for a `GAGE_STORE` value, a config's store, and a
/// home, with what selected it.
fn store_path_from(
    gage_store: Option<&OsStr>,
    project: Option<&Path>,
    home: &Path,
) -> (PathBuf, StoreOrigin) {
    match (gage_store, project) {
        (Some(path), _) if !path.is_empty() => (PathBuf::from(path), StoreOrigin::Variable),
        (_, Some(path)) => (path.to_path_buf(), StoreOrigin::Config),
        _ => (home.join("store.git"), StoreOrigin::Home),
    }
}

/// True when a bare Git repository is present at `path`.
pub(crate) fn exists(path: &Path) -> bool {
    path.join("HEAD").is_file()
}

#[derive(Debug, PartialEq, Eq)]
pub enum InitOutcome {
    Created,
    Reinitialized,
}

/// Creates a bare repository at `path`, or reinitializes it if present.
///
/// A newly created store has no objects, so any object index already
/// in its corpus directory under the default cache root belongs to a
/// store that was removed or replaced, and is deleted. A
/// reinitialized store keeps its index, and must be at this build's
/// version: see [`check_generation`]. A repository that is not a Gage
/// store, one with a working tree or refs outside `refs/gage/`, is
/// refused with [`StoreError::ForeignRepository`]: Gage never takes
/// over a repository it did not create.
/// Leading directories are created as needed. The empty template keeps
/// sample hooks and `description` out of the store and ignores any
/// `init.templateDir` in the user's Git config; the store's own
/// hooks are written afterwards by [`write_hooks`]. The
/// initial branch is fixed so `HEAD` does not depend on
/// `init.defaultBranch`.
pub fn init(path: &Path) -> Result<InitOutcome, StoreError> {
    init_with_cache_root(path, &default_cache_root())
}

/// As [`init`], with the object index looked for under `cache_root`.
pub fn init_with_cache_root(path: &Path, cache_root: &Path) -> Result<InitOutcome, StoreError> {
    let path = &locate(path);
    let existing = exists(path);
    if existing {
        check_foreign(path)?;
        check_generation(path)?;
    }
    let mut cmd = git_cmd();
    cmd.args([
        "init",
        "--bare",
        "--quiet",
        "--template=",
        "--initial-branch=main",
    ])
    .arg(path);
    run(cmd)?;
    for (key, value) in STORE_CONFIG {
        run(git_in(path, ["config", key, value]))?;
    }
    run(git_in(
        path,
        ["config", "gage.version", &STORE_VERSION.to_string()],
    ))?;
    write_hooks(path)?;
    if existing {
        return Ok(InitOutcome::Reinitialized);
    }
    remove_index_file(cache_root, path)?;
    Ok(InitOutcome::Created)
}

/// A repository being reinitialized is stamped with this build's
/// version, so it must already be at that version. A stamped store at
/// another version is refused: init is not a migration, and `open`
/// is where one runs. An unstamped repository, such as a clone of a
/// backup, is accepted when every `refs/gage/<n>/` it holds is this
/// generation, so the stamp never misnames the refs under it.
fn check_generation(path: &Path) -> Result<(), StoreError> {
    let found = match read_config_u32(path, "gage.version")? {
        Some(version) => version,
        None => match ref_generations(path)?
            .into_iter()
            .find(|g| *g != STORE_VERSION)
        {
            Some(other) => other,
            None => return Ok(()),
        },
    };
    if found != STORE_VERSION {
        return Err(StoreError::VersionMismatch {
            found,
            supported: STORE_VERSION,
        });
    }
    Ok(())
}

/// A repository with a working tree or a ref outside `refs/gage/` is
/// someone else's and is refused.
fn check_foreign(path: &Path) -> Result<(), StoreError> {
    let bare = run(git_in(path, ["config", "--get", "core.bare"]))?;
    if bare.trim() != "true" {
        return Err(StoreError::ForeignRepository(path.to_path_buf()));
    }
    let refs = run(git_in(path, ["for-each-ref", "--format=%(refname)"]))?;
    if refs.lines().any(|name| !name.starts_with("refs/gage/")) {
        return Err(StoreError::ForeignRepository(path.to_path_buf()));
    }
    Ok(())
}

/// The generations named by the refs under `refs/gage/`.
pub(crate) fn ref_generations(path: &Path) -> Result<BTreeSet<u32>, StoreError> {
    let out = run(git_in(
        path,
        ["for-each-ref", "--format=%(refname)", "refs/gage/"],
    ))?;
    let mut generations = BTreeSet::new();
    for name in out.lines() {
        let segment = name
            .strip_prefix("refs/gage/")
            .and_then(|rest| rest.split('/').next())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| StoreError::Parse(format!("ref outside refs/gage/: {name}")))?;
        let generation = segment
            .parse()
            .map_err(|e| StoreError::Parse(format!("ref generation in {name}: {e}")))?;
        generations.insert(generation);
    }
    Ok(generations)
}

/// One store upgrade: a store at `from` becomes a store at `to`. A
/// step uses git and the store's own primitives only. [`migrate`]
/// applies the steps in order before anything reads the store.
pub(crate) struct Migration {
    pub(crate) from: u32,
    pub(crate) to: u32,
    pub(crate) apply: fn(&Path) -> Result<(), StoreError>,
}

/// Every upgrade step, in order. Empty at generation 1.
pub(crate) const MIGRATIONS: &[Migration] = &[];

/// Upgrade the store at `path` from version `found` toward
/// [`STORE_VERSION`], stamping `gage.version` after each step so an
/// interrupted upgrade resumes where it stopped. Returns the version
/// reached, which is below `STORE_VERSION` when no step starts there.
pub(crate) fn migrate(path: &Path, found: u32) -> Result<u32, StoreError> {
    let mut version = found;
    while version < STORE_VERSION {
        let Some(step) = MIGRATIONS.iter().find(|m| m.from == version) else {
            break;
        };
        (step.apply)(path)?;
        run(git_in(
            path,
            ["config", "gage.version", &step.to.to_string()],
        ))?;
        version = step.to;
    }
    Ok(version)
}

/// Write both hook scripts and record their version. Overwrites any
/// existing file, so a reinit or a refresh restores the shipped
/// scripts.
pub(crate) fn write_hooks(path: &Path) -> Result<(), StoreError> {
    write_hook(path, UPDATE_HOOK_PATH, UPDATE_HOOK)?;
    write_hook(path, PRE_PUSH_HOOK_PATH, PRE_PUSH_HOOK)?;
    run(git_in(
        path,
        ["config", HOOK_VERSION_KEY, &HOOK_VERSION.to_string()],
    ))?;
    Ok(())
}

/// Rewrite the hooks unless the store records this build's
/// [`HOOK_VERSION`]. Returns whether a rewrite happened.
pub(crate) fn refresh_hooks(path: &Path) -> Result<bool, StoreError> {
    if read_config_u32(path, HOOK_VERSION_KEY)? == Some(HOOK_VERSION) {
        return Ok(false);
    }
    write_hooks(path)?;
    Ok(true)
}

/// Writes a hook script to `<path>/<rel>` and marks it executable on
/// Unix. Overwrites any existing file so a reinit restores the shipped
/// script.
fn write_hook(path: &Path, rel: &str, content: &str) -> Result<(), StoreError> {
    let hook = path.join(rel);
    let hook_write = |source| StoreError::Write {
        path: hook.clone(),
        source,
    };
    if let Some(parent) = hook.parent() {
        fs::create_dir_all(parent).map_err(hook_write)?;
    }
    fs::write(&hook, content).map_err(hook_write)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&hook).map_err(hook_write)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&hook, perms).map_err(hook_write)?;
    }
    Ok(())
}

/// What Git reports about the store: object and pack counts, disk size,
/// ref count, and configured remotes.
#[derive(Debug, PartialEq, Eq)]
pub struct StoreStatus {
    pub path: PathBuf,
    /// Whether Gage created and configures the repository; see
    /// [`Store::is_owned`]
    pub owned: bool,
    pub loose_objects: u64,
    pub packed_objects: u64,
    pub packs: u64,
    /// Bytes on disk for loose objects and packs together
    pub size: u64,
    pub refs: u64,
    /// Count of refs under each proper prefix beneath `refs/gage/`,
    /// sorted by prefix. A ref `refs/gage/1/object/<id>` contributes
    /// to `refs/gage`, `refs/gage/1`, and `refs/gage/1/object`; the
    /// leaf ref name itself is not a prefix.
    pub ref_prefixes: Vec<(String, u64)>,
    pub remotes: Vec<Remote>,
}

/// Before-and-after counts for a `gc` run.
#[derive(Debug)]
pub struct GcOutcome {
    pub before: StoreStatus,
    pub after: StoreStatus,
    /// Index rows for commits `git gc` made collectable
    pub pruned_commits: usize,
}

impl Store {
    /// Reads the status of the store.
    pub fn status(&self) -> Result<StoreStatus, StoreError> {
        let path = self.path();
        let counts = parse_count_objects(&run(git_in(path, ["count-objects", "-v"]))?)?;
        let ref_names = run(git_in(path, ["for-each-ref", "--format=%(refname)"]))?;
        let refs = ref_names.lines().count() as u64;
        let ref_prefixes = compute_ref_prefixes(&ref_names);
        let remotes = RemoteStore::from(self).list()?;
        Ok(StoreStatus {
            path: path.to_path_buf(),
            owned: self.is_owned(),
            loose_objects: counts.count,
            packed_objects: counts.in_pack,
            packs: counts.packs,
            size: (counts.size + counts.size_pack) * 1024,
            refs,
            ref_prefixes,
            remotes,
        })
    }

    /// Run `git fsck --full` and return every line it printed. A
    /// failing status is an error carrying those lines. A passing fsck
    /// may still report notices, such as `HEAD` pointing at a branch
    /// that has no commit, which is every Gage store's state; the
    /// caller decides how to show them.
    ///
    /// Runs with `--strict`, which is the set of checks a receiving
    /// store applies under `transfer.fsckObjects`; a store that passes
    /// here can be pushed.
    pub fn fsck(&self) -> Result<Vec<String>, StoreError> {
        let mut cmd = git_in(self.path(), ["fsck", "--full", "--strict", "--no-progress"]);
        let output = cmd.output().map_err(StoreError::Spawn)?;
        let lines: Vec<String> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .chain(String::from_utf8_lossy(&output.stderr).lines())
            .map(String::from)
            .filter(|l| !l.trim().is_empty())
            .collect();
        if !output.status.success() {
            return Err(StoreError::Git {
                status: output.status,
                stderr: lines.join("\n"),
            });
        }
        Ok(lines)
    }

    /// Run `git gc`, optionally with `--prune=<expire>`, then prune
    /// the index of commits no tip reaches, which are the ones a
    /// delete left behind. `git gc`'s output is passed through to the
    /// caller's stdout/stderr so progress is visible, unless `quiet`
    /// passes `--quiet` to git.
    pub fn gc(&self, prune: Option<&str>, quiet: bool) -> Result<GcOutcome, StoreError> {
        let before = self.status()?;
        let mut cmd = git_in(self.path(), ["gc"]);
        if quiet {
            cmd.arg("--quiet");
        }
        let prune_flag: String;
        if let Some(expire) = prune {
            prune_flag = format!("--prune={expire}");
            cmd.arg(&prune_flag);
        }
        let status = cmd.status().map_err(StoreError::Spawn)?;
        if !status.success() {
            return Err(StoreError::Git {
                status,
                stderr: String::new(),
            });
        }
        let pruned_commits = self.in_index_transaction(|| self.index.prune())?;
        let after = self.status()?;
        Ok(GcOutcome {
            before,
            after,
            pruned_commits,
        })
    }
}

/// The `git count-objects -v` fields this module reads. Sizes are in
/// KiB as git reports them.
#[derive(Debug, Default, PartialEq, Eq)]
struct CountObjects {
    count: u64,
    size: u64,
    in_pack: u64,
    packs: u64,
    size_pack: u64,
}

fn parse_count_objects(output: &str) -> Result<CountObjects, StoreError> {
    let mut counts = CountObjects::default();
    for line in output.lines() {
        let Some((key, value)) = line.split_once(": ") else {
            return Err(StoreError::Parse(format!("count-objects line: {line}")));
        };
        let value: u64 = value
            .trim()
            .parse()
            .map_err(|e| StoreError::Parse(format!("count-objects value: {line}: {e}")))?;
        match key {
            "count" => counts.count = value,
            "size" => counts.size = value,
            "in-pack" => counts.in_pack = value,
            "packs" => counts.packs = value,
            "size-pack" => counts.size_pack = value,
            _ => {}
        }
    }
    Ok(counts)
}

/// Counts every proper prefix under `refs/gage/` across the given
/// newline-separated ref names. `refs/gage/1/object/<id>` contributes
/// to `refs/gage`, `refs/gage/1`, and `refs/gage/1/object`; the full
/// ref name is not a prefix. Refs outside `refs/gage/` are ignored.
fn compute_ref_prefixes(ref_names: &str) -> Vec<(String, u64)> {
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for name in ref_names.lines() {
        if !name.starts_with("refs/gage/") {
            continue;
        }
        let segments: Vec<&str> = name.split('/').collect();
        let mut prefix = String::new();
        for (i, seg) in segments.iter().enumerate() {
            if i + 1 == segments.len() {
                break;
            }
            if i > 0 {
                prefix.push('/');
            }
            prefix.push_str(seg);
            if i >= 1 {
                *counts.entry(prefix.clone()).or_insert(0) += 1;
            }
        }
    }
    counts.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{git_in, run};
    use crate::note::{NoteEdit, NoteInput, NoteStore, NoteValue};
    use crate::object::object_ref;
    use crate::session::tests::{attrs_with_origin, write_session_dir};
    use crate::store::index_path;
    use crate::test_support::{cache_root_for, init_for_test, open, plant_blob, reopen};
    use crate::writer::{TreeInput, commit_tree, mktree};
    use crate::{
        PublishAttrs, SessionAttrsRecord, SessionStore, ShareAttrs, ShareStore,
        published_session_id,
    };

    #[test]
    fn a_site_name_is_one_line_with_something_on_it() {
        for name in ["ada@engine", "Ada at the engine", " padded "] {
            check_site_name(name).unwrap();
        }
        for (name, reason) in [
            ("", "is empty"),
            ("  ", "is empty"),
            ("ada\nengine", "has a line break"),
            ("ada@engine\r", "has a line break"),
        ] {
            let err = check_site_name(name).unwrap_err();
            assert!(err.to_string().ends_with(reason), "{err}");
        }
    }

    #[test]
    fn store_path_is_gage_store_then_the_project_store_then_under_the_home() {
        let home = Path::new("/h/.gage");
        let project = Path::new("/p/.gage/store.git");
        let variable = OsStr::new("/v/store.git");
        let at_home = (PathBuf::from("/h/.gage/store.git"), StoreOrigin::Home);
        assert_eq!(store_path_from(None, None, home), at_home);
        assert_eq!(store_path_from(Some(OsStr::new("")), None, home), at_home);
        assert_eq!(
            store_path_from(Some(variable), None, home),
            (PathBuf::from("/v/store.git"), StoreOrigin::Variable)
        );
        let in_project = (project.to_path_buf(), StoreOrigin::Config);
        assert_eq!(store_path_from(None, Some(project), home), in_project);
        assert_eq!(
            store_path_from(Some(OsStr::new("")), Some(project), home),
            in_project
        );
        assert_eq!(
            store_path_from(Some(variable), Some(project), home),
            (PathBuf::from("/v/store.git"), StoreOrigin::Variable)
        );
    }

    #[test]
    fn init_creates_then_reinitializes() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("home").join("store.git");

        assert_eq!(
            init_with_cache_root(&store, &cache_root_for(&store)).unwrap(),
            InitOutcome::Created
        );
        assert_eq!(
            std::fs::read_to_string(store.join("HEAD")).unwrap().trim(),
            "ref: refs/heads/main"
        );
        let config = std::fs::read_to_string(store.join("config")).unwrap();
        assert!(config.contains("bare = true"), "{config}");
        assert!(config.contains("denyDeletes = true"), "{config}");
        assert!(config.contains("denyNonFastForwards = true"), "{config}");
        assert!(config.contains("fsckObjects = true"), "{config}");
        assert!(config.contains("default = nothing"), "{config}");
        assert!(config.contains("hooksPath = hooks"), "{config}");
        assert!(
            config.contains(&format!("version = {STORE_VERSION}")),
            "{config}"
        );

        for (rel, content) in [
            (UPDATE_HOOK_PATH, UPDATE_HOOK),
            (PRE_PUSH_HOOK_PATH, PRE_PUSH_HOOK),
        ] {
            let hook = store.join(rel);
            assert!(hook.exists(), "{}", hook.display());
            assert_eq!(std::fs::read_to_string(&hook).unwrap(), content);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&hook).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o755, "mode {mode:o}");
            }
        }

        assert_eq!(
            init_with_cache_root(&store, &cache_root_for(&store)).unwrap(),
            InitOutcome::Reinitialized
        );
    }

    #[test]
    fn init_of_a_new_store_removes_a_leftover_index() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let store = home.join("store.git");
        let cache_root = cache_root_for(&store);
        let index = index_path(&cache_root, &store);
        std::fs::create_dir_all(index.parent().unwrap()).unwrap();
        std::fs::write(&index, b"stale").unwrap();

        assert_eq!(
            init_with_cache_root(&store, &cache_root).unwrap(),
            InitOutcome::Created
        );
        assert!(!index.exists());

        std::fs::write(&index, b"current").unwrap();
        assert_eq!(
            init_with_cache_root(&store, &cache_root).unwrap(),
            InitOutcome::Reinitialized
        );
        assert!(index.exists());
    }

    #[test]
    fn update_hook_enforces_object_ref_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let source_path = tmp.path().join("source.git");
        let target_path = tmp.path().join("target.git");
        init_for_test(&source_path);
        init_for_test(&target_path);
        let source = open(&source_path).unwrap();
        let notes = NoteStore::from(&source);
        let tip = |id: &str| source.rev_parse(&object_ref(id)).unwrap().unwrap();

        let a = note(&notes, "a");
        let a_first = tip(&a);
        notes
            .edit(
                &a,
                NoteEdit {
                    value: Some(NoteValue::Text("v2".into())),
                    ..NoteEdit::default()
                },
            )
            .unwrap();
        let a_second = tip(&a);
        let b = note(&notes, "b");
        let b_first = tip(&b);
        notes.delete(&b).unwrap();
        let b_tomb = tip(&b);
        let a_ref = object_ref(&a);
        let push = |sha: &str, refname: &str| push(&source_path, &target_path, sha, refname);

        // Create, then a fast-forward edit
        push(&a_first, &a_ref).unwrap();
        push(&a_second, &a_ref).unwrap();

        // Rewind, deletion, and a parentless commit without `deleted`
        assert_declined(push(&a_first, &a_ref), "not a tombstone");
        assert_declined(push("", &a_ref), "deletion");
        assert_declined(push(&b_first, &a_ref), "not a tombstone");

        // A tombstone for a different object
        assert_declined(push(&b_tomb, &a_ref), "object identity");

        // A tombstone with a parent, whether or not it fast-forwards
        notes.delete(&a).unwrap();
        let a_tomb = tip(&a);
        let tomb_tree = run(git_in(
            &source_path,
            ["rev-parse", &format!("{a_tomb}^{{tree}}")],
        ))
        .unwrap();
        let parented =
            commit_tree(&source_path, tomb_tree.trim(), "parented", &[&a_second]).unwrap();
        assert_declined(push(&parented, &a_ref), "parentless");

        // The valid tombstone; then no edit and no second tombstone
        push(&a_tomb, &a_ref).unwrap();
        assert_declined(push(&a_second, &a_ref), "closed by tombstone");
        let again = commit_tree(&source_path, tomb_tree.trim(), "again", &[]).unwrap();
        assert_declined(push(&again, &a_ref), "closed by tombstone");

        // Resurrection: a parentless live commit with the tombstone's
        // identity blobs. With a parent it is an edit onto a tombstone;
        // with another object's identity it is declined.
        let live_tree = tree_without(&source, &source_path, &a_tomb, "deleted");
        let parented_live =
            commit_tree(&source_path, &live_tree, "parented live", &[&a_second]).unwrap();
        assert_declined(push(&parented_live, &a_ref), "closed by tombstone");
        let b_live_tree = tree_without(&source, &source_path, &b_tomb, "deleted");
        let b_live = commit_tree(&source_path, &b_live_tree, "b live", &[]).unwrap();
        assert_declined(push(&b_live, &a_ref), "object identity");
        let a_live = commit_tree(&source_path, &live_tree, "live", &[]).unwrap();
        push(&a_live, &a_ref).unwrap();

        // The resurrected object edits and deletes as any live object
        assert_declined(push(&a_second, &a_ref), "not a tombstone");
        let a_tomb_2 = commit_tree(&source_path, tomb_tree.trim(), "tomb 2", &[]).unwrap();
        push(&a_tomb_2, &a_ref).unwrap();

        // Refs outside the namespace are not examined
        push(&a_second, "refs/tags/x").unwrap();
        push(&a_first, "refs/tags/x").unwrap();

        let target = open(&target_path).unwrap();
        assert_eq!(target.rev_parse(&a_ref).unwrap().unwrap(), a_tomb_2);
    }

    /// The tree of `commit` minus the entry named `drop`.
    fn tree_without(store: &Store, path: &Path, commit: &str, drop: &str) -> String {
        let entries = store.list_tree(commit).unwrap();
        let inputs: Vec<TreeInput<'_>> = entries
            .iter()
            .filter(|e| e.name != drop)
            .map(|e| TreeInput {
                mode: &e.mode,
                sha: &e.sha,
                name: &e.name,
            })
            .collect();
        mktree(path, &inputs).unwrap()
    }

    fn note(notes: &NoteStore<'_>, name: &str) -> String {
        notes
            .create(NoteInput {
                name,
                value: NoteValue::Text("v1".into()),
                author: "user:test",
                target: None,
                metadata: None,
                work_id: None,
                key: None,
            })
            .unwrap()
    }

    /// Force-pushes `sha` from `source` to `refname` in `target`, so the
    /// client's own non-fast-forward check does not preempt the hook. An
    /// empty `sha` pushes a deletion. The push carries the approval the
    /// source's pre-push hook requires.
    fn push(source: &Path, target: &Path, sha: &str, refname: &str) -> Result<String, StoreError> {
        let refspec = format!("+{sha}:{refname}");
        raw_push(
            source,
            target.to_str().unwrap(),
            &refspec,
            Some(&approval(source, &[refname])),
        )
    }

    /// `git push <remote> <refspec>` from `source`, with
    /// `GAGE_PUSH_APPROVAL` set when `approval` is given.
    fn raw_push(
        source: &Path,
        remote: &str,
        refspec: &str,
        approval: Option<&str>,
    ) -> Result<String, StoreError> {
        let mut cmd = git_in(source, ["push", "--quiet", remote, refspec]);
        if let Some(digest) = approval {
            cmd.env("GAGE_PUSH_APPROVAL", digest);
        }
        run(cmd)
    }

    /// The digest the pre-push hook expects for a push of `refnames`:
    /// the names sorted, one per line, hashed with `git hash-object`.
    fn approval(path: &Path, refnames: &[&str]) -> String {
        use std::io::Write as _;
        use std::process::Stdio;
        let mut names: Vec<&str> = refnames.to_vec();
        names.sort_unstable();
        let input: String = names.iter().map(|n| format!("{n}\n")).collect();
        let mut cmd = git_in(path, ["hash-object", "--stdin"]);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    #[test]
    fn update_hook_enforces_tag_and_key_ref_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let source_path = tmp.path().join("source.git");
        let target_path = tmp.path().join("target.git");
        init_for_test(&source_path);
        init_for_test(&target_path);
        let source = open(&source_path).unwrap();
        let notes = NoteStore::from(&source);
        let tip = |id: &str| source.rev_parse(&object_ref(id)).unwrap().unwrap();

        let a = note(&notes, "a");
        let a_first = tip(&a);
        notes
            .edit(
                &a,
                NoteEdit {
                    value: Some(NoteValue::Text("v2".into())),
                    ..NoteEdit::default()
                },
            )
            .unwrap();
        let a_second = tip(&a);
        let b = note(&notes, "b");
        let b_first = tip(&b);
        let push = |sha: &str, refname: &str| push(&source_path, &target_path, sha, refname);

        // A tag: create, advance in either direction, never delete or
        // retarget
        let tag = "refs/gage/1/tag/t";
        push(&a_first, tag).unwrap();
        push(&a_second, tag).unwrap();
        push(&a_first, tag).unwrap();
        assert_declined(push("", tag), "deletion");
        assert_declined(push(&b_first, tag), "retargeted");

        // A key: the same, except that a key on a tombstone is free
        let key = "refs/gage/1/key/note/k";
        push(&a_first, key).unwrap();
        assert_declined(push(&b_first, key), "retargeted");
        notes.delete(&a).unwrap();
        let a_tomb = tip(&a);
        push(&a_tomb, key).unwrap();
        assert_declined(push("", key), "deletion");
        push(&b_first, key).unwrap();

        let target = open(&target_path).unwrap();
        assert_eq!(target.rev_parse(tag).unwrap().unwrap(), a_first);
        assert_eq!(target.rev_parse(key).unwrap().unwrap(), b_first);
    }

    #[test]
    fn pre_push_hook_requires_approval_or_a_backup_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let source_path = tmp.path().join("source.git");
        let target_path = tmp.path().join("target.git");
        init_for_test(&source_path);
        init_for_test(&target_path);
        let source = open(&source_path).unwrap();
        let notes = NoteStore::from(&source);
        let a = note(&notes, "a");
        let a_ref = object_ref(&a);
        let sha = source.rev_parse(&a_ref).unwrap().unwrap();
        let refspec = format!("{sha}:{a_ref}");
        let url = target_path.to_str().unwrap();

        let rejected = |result: Result<String, StoreError>| match result {
            Err(StoreError::Git { stderr, .. }) => {
                assert!(stderr.contains("not approved"), "{stderr}")
            }
            other => panic!("expected the pre-push hook to reject, got {other:?}"),
        };
        rejected(raw_push(&source_path, url, &refspec, None));
        rejected(raw_push(&source_path, url, &refspec, Some("not-a-digest")));
        let wrong_set = approval(&source_path, &[&a_ref, "refs/gage/1/tag/x"]);
        rejected(raw_push(&source_path, url, &refspec, Some(&wrong_set)));
        raw_push(
            &source_path,
            url,
            &refspec,
            Some(&approval(&source_path, &[&a_ref])),
        )
        .unwrap();

        // A named remote flagged as a backup target needs no approval.
        // A second object, since a ref the target already holds sends
        // nothing and the hook sees no input.
        let b = note(&notes, "b");
        let b_ref = object_ref(&b);
        let b_sha = source.rev_parse(&b_ref).unwrap().unwrap();
        let b_refspec = format!("{b_sha}:{b_ref}");
        run(git_in(&source_path, ["remote", "add", "offsite", url])).unwrap();
        rejected(raw_push(&source_path, "offsite", &b_refspec, None));
        run(git_in(
            &source_path,
            ["config", "remote.offsite.gage-role", "backup"],
        ))
        .unwrap();
        raw_push(&source_path, "offsite", &b_refspec, None).unwrap();

        // Without a refspec, push.default = nothing makes the push an error
        let err = run(git_in(&source_path, ["push", "--quiet", "offsite"])).unwrap_err();
        assert!(matches!(err, StoreError::Git { .. }), "{err}");
    }

    fn assert_declined(result: Result<String, StoreError>, reason: &str) {
        match result {
            Err(StoreError::Git { stderr, .. }) => {
                assert!(stderr.contains("hook declined"), "{stderr}");
                assert!(stderr.contains(reason), "{stderr}");
            }
            other => panic!("expected the hook to decline with {reason:?}, got {other:?}"),
        }
    }

    #[test]
    fn init_reports_git_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("occupied");
        std::fs::write(&file, "").unwrap();

        match init(&file.join("store.git")) {
            Err(StoreError::Git { stderr, .. }) => assert!(!stderr.is_empty()),
            other => panic!("expected git failure, got {other:?}"),
        }
    }

    #[test]
    fn status_of_fresh_store() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        init_for_test(&path);

        let status = open(&path).unwrap().status().unwrap();
        assert_eq!(
            status,
            StoreStatus {
                path,
                owned: true,
                loose_objects: 0,
                packed_objects: 0,
                packs: 0,
                size: 0,
                refs: 0,
                ref_prefixes: vec![],
                remotes: vec![],
            }
        );
    }

    #[test]
    fn parses_count_objects() {
        let output = "count: 5141\nsize: 67720\nin-pack: 9110\npacks: 4\nsize-pack: 2839\nprune-packable: 26\ngarbage: 0\nsize-garbage: 0\n";
        assert_eq!(
            parse_count_objects(output).unwrap(),
            CountObjects {
                count: 5141,
                size: 67720,
                in_pack: 9110,
                packs: 4,
                size_pack: 2839,
            }
        );
    }

    #[test]
    fn counts_ref_prefixes() {
        let refs = "\
refs/gage/1/object/abc123\n\
refs/gage/1/object/def456\n\
refs/gage/1/tag/alpha/one\n\
refs/gage/1/tag/beta\n\
refs/heads/main\n";
        let prefixes = compute_ref_prefixes(refs);
        assert_eq!(
            prefixes,
            vec![
                ("refs/gage".to_string(), 4),
                ("refs/gage/1".to_string(), 4),
                ("refs/gage/1/object".to_string(), 2),
                ("refs/gage/1/tag".to_string(), 2),
                ("refs/gage/1/tag/alpha".to_string(), 1),
            ]
        );
    }

    #[test]
    fn ref_prefixes_of_empty_input_is_empty() {
        assert_eq!(compute_ref_prefixes(""), Vec::<(String, u64)>::new());
    }

    /// An edit, a tombstone, and a resurrection each copy the `type`
    /// blob of the commit they follow, so the hook's identity check
    /// compares like with like on an object of an earlier version.
    #[test]
    fn update_hook_accepts_delete_and_resurrection_of_an_earlier_version() {
        let tmp = tempfile::tempdir().unwrap();
        let source_path = tmp.path().join("source.git");
        let target_path = tmp.path().join("target.git");
        init_for_test(&source_path);
        init_for_test(&target_path);
        let source = open(&source_path).unwrap();
        let a = note(&NoteStore::from(&source), "a");
        plant_blob(&source, &a, "type", "gage::note 0\n");
        let source = reopen(source);
        let notes = NoteStore::from(&source);
        let tip = |id: &str| source.rev_parse(&object_ref(id)).unwrap().unwrap();
        let type_blob = |commit: &str| {
            run(git_in(
                &source_path,
                ["rev-parse", &format!("{commit}:type")],
            ))
            .unwrap()
        };

        let first = tip(&a);
        notes
            .edit(
                &a,
                NoteEdit {
                    value: Some(NoteValue::Text("v2".into())),
                    ..NoteEdit::default()
                },
            )
            .unwrap();
        let second = tip(&a);
        assert_eq!(type_blob(&first), type_blob(&second));

        let a_ref = object_ref(&a);
        let push = |sha: &str| push(&source_path, &target_path, sha, &a_ref);
        push(&first).unwrap();
        push(&second).unwrap();
        notes.delete(&a).unwrap();
        let tomb = tip(&a);
        assert_eq!(type_blob(&tomb), type_blob(&second));
        push(&tomb).unwrap();
        let live_tree = tree_without(&source, &source_path, &tomb, "deleted");
        let live = commit_tree(&source_path, &live_tree, "live", &[]).unwrap();
        push(&live).unwrap();

        let target = open(&target_path).unwrap();
        assert_eq!(target.rev_parse(&a_ref).unwrap().unwrap(), live);
    }

    /// A published session written again without descent replaces the
    /// commit the remote holds, and so does a share rewritten after a
    /// member was removed. A session that is not a publish is held to
    /// the fast-forward rule.
    #[test]
    fn update_hook_accepts_a_replaced_published_session_and_a_rewritten_share() {
        let tmp = tempfile::tempdir().unwrap();
        let source_path = tmp.path().join("source.git");
        let target_path = tmp.path().join("target.git");
        init_for_test(&source_path);
        init_for_test(&target_path);
        let source = open(&source_path).unwrap();
        let sessions = SessionStore::from(&source);
        let tip = |id: &str| source.rev_parse(&object_ref(id)).unwrap().unwrap();
        let push = |id: &str| push(&source_path, &target_path, &tip(id), &object_ref(id));
        let write = |id: &str, publish: Option<PublishAttrs>, content: &str| {
            let attrs = SessionAttrsRecord {
                publish,
                ..attrs_with_origin("session:original@abc")
            };
            write_session_dir(
                tmp.path(),
                id,
                &attrs,
                "[]\n",
                &[("session.jsonl", content)],
            )
        };
        let published = published_session_id("original", "gitleaks");
        let plain = published_session_id("original", "none");
        let publish = Some(PublishAttrs::default());
        sessions
            .create_from_dir(&write(&published, publish.clone(), "a\nsecret\n"))
            .unwrap();
        sessions
            .create_from_dir(&write(&plain, None, "a\nsecret\n"))
            .unwrap();
        let share = ShareStore::from(&source)
            .create(&ShareAttrs::default(), &[published.clone(), plain.clone()])
            .unwrap();
        for id in [&published, &plain, &share] {
            push(id).unwrap();
        }

        sessions
            .replace_from_dir(&write(&published, publish, "a\n"))
            .unwrap();
        push(&published).unwrap();
        push(&share).unwrap();

        sessions
            .replace_from_dir(&write(&plain, None, "a\n"))
            .unwrap();
        assert_declined(push(&plain), "not a tombstone or a replacement");

        sessions.remove(std::slice::from_ref(&plain)).unwrap();
        push(&plain).unwrap();
        push(&share).unwrap();
        let target = open(&target_path).unwrap();
        for id in [&published, &plain, &share] {
            assert_eq!(target.rev_parse(&object_ref(id)).unwrap().unwrap(), tip(id));
        }
    }

    /// A bare repository that received a backup's refs and carries no
    /// store config is the restore case: init stamps it when every ref
    /// generation is this build's, and the objects read.
    #[test]
    fn init_accepts_an_unstamped_repository_holding_this_generation() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        init_for_test(&origin);
        let a = note(&NoteStore::from(&open(&origin).unwrap()), "a");

        let restored = tmp.path().join("restored.git");
        let mut cmd = git_cmd();
        cmd.args(["init", "--bare", "--quiet"]).arg(&restored);
        run(cmd).unwrap();
        run(git_in(
            &restored,
            [
                "fetch",
                "--quiet",
                origin.to_str().unwrap(),
                "+refs/gage/*:refs/gage/*",
            ],
        ))
        .unwrap();
        assert!(!open(&restored).unwrap().is_owned());

        assert_eq!(
            init_with_cache_root(&restored, &cache_root_for(&restored)).unwrap(),
            InitOutcome::Reinitialized
        );
        let store = open(&restored).unwrap();
        assert!(store.is_owned());
        assert_eq!(NoteStore::from(&store).get(&a).unwrap().name, "a");
    }

    /// Init never takes over a repository Gage did not create: one
    /// with a working tree, or a bare one with a branch.
    #[test]
    fn init_refuses_a_foreign_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("project");
        std::fs::create_dir_all(&wt).unwrap();
        run(git_in(&wt, ["init", "--quiet"])).unwrap();
        let config_before = run(git_in(&wt, ["config", "--list", "--local"])).unwrap();
        assert!(matches!(
            init_with_cache_root(&wt, &cache_root_for(&wt)).unwrap_err(),
            StoreError::ForeignRepository(p) if p == wt.join(".git")
        ));
        assert_eq!(
            run(git_in(&wt, ["config", "--list", "--local"])).unwrap(),
            config_before
        );

        let bare = tmp.path().join("other.git");
        let mut cmd = git_cmd();
        cmd.args(["init", "--bare", "--quiet"]).arg(&bare);
        run(cmd).unwrap();
        let tree = run(git_in(
            &bare,
            ["hash-object", "-t", "tree", "--stdin", "-w"],
        ));
        let tree = match tree {
            Ok(sha) => sha,
            Err(e) => panic!("{e}"),
        };
        let commit = run(git_in(
            &bare,
            [
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit-tree",
                tree.trim(),
                "-m",
                "x",
            ],
        ))
        .unwrap();
        run(git_in(
            &bare,
            ["update-ref", "refs/heads/main", commit.trim()],
        ))
        .unwrap();
        assert!(matches!(
            init_with_cache_root(&bare, &cache_root_for(&bare)).unwrap_err(),
            StoreError::ForeignRepository(_)
        ));
    }

    /// Init is not a migration: a repository at another generation,
    /// stamped or not, is refused rather than restamped.
    #[test]
    fn init_refuses_a_repository_at_another_generation() {
        let tmp = tempfile::tempdir().unwrap();

        let unstamped = tmp.path().join("unstamped.git");
        let mut cmd = git_cmd();
        cmd.args(["init", "--bare", "--quiet"]).arg(&unstamped);
        run(cmd).unwrap();
        let tree = mktree(&unstamped, &[]).unwrap();
        let commit = commit_tree(&unstamped, &tree, "x", &[]).unwrap();
        run(git_in(
            &unstamped,
            ["update-ref", "refs/gage/7/object/x", &commit],
        ))
        .unwrap();
        let err = init(&unstamped).unwrap_err();
        assert!(
            matches!(err, StoreError::VersionMismatch { found: 7, supported } if supported == STORE_VERSION),
            "{err}"
        );

        let stamped = tmp.path().join("stamped.git");
        init_for_test(&stamped);
        run(git_in(&stamped, ["config", "gage.version", "0"])).unwrap();
        let err = init(&stamped).unwrap_err();
        assert!(
            matches!(err, StoreError::VersionMismatch { found: 0, supported } if supported == STORE_VERSION),
            "{err}"
        );
    }
}
