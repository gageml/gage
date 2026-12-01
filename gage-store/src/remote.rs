//! Remotes: the Git remotes a store pushes to, fetches from, and backs
//! up to, reached through [`RemoteStore`].
//!
//! A remote is a stanza in the store's Git config. `add` writes the
//! fetch refspec `+refs/gage/1/*:refs/remotes/<name>/gage/1/*`, so a
//! `git fetch <name>` tracks the remote's Gage refs and nothing else,
//! and turns tag auto-following off, since Gage tags are not under
//! `refs/tags/`. A remote has at most one role. A backup remote
//! carries `gage-backup = true`, which the store's `pre-push` hook
//! reads and which `backup` requires. A mirror carries
//! `gage-mirror = true`. A build that predates the mirror role reads a
//! backup remote as it always did and ignores the mirror key.
//! `gage-push` and `gage-fetch` each hold the objects a push or a
//! fetch of the remote takes when none is named, one value per object.
//! They parallel git's `remote.<name>.push` and `remote.<name>.fetch`
//! and name objects where git's name refs: the refs an object stands
//! for are its link closure, which changes as the object is edited.
//! A remote with a role records neither: a backup remote is sent the
//! whole store and a mirror is fetched whole.
//! `delete` removes the stanza and the remote-tracking refs with it.
//!
//! A fetch does not need a remote. A bare Git URL or path is fetched
//! with the refspec given on the command line, as git itself allows,
//! into a transient namespace under `refs/gage-fetch/` that the
//! command deletes before it exits. [`Repository`] names either kind
//! for push, fetch, and backup alike; [`FetchSource`] adds the prefix
//! a fetch's refs land under.

use std::collections::BTreeMap;
use std::fmt;
use std::path;
use std::process::{Command, ExitStatus, Stdio};

use gage_core::uuid::new_uuid;

use crate::git::{git_in, git_transport_in, run, run_with_stdin};
use crate::object::Object;
use crate::refs::{GENERATION, OBJECT_REFS, ROOT, TAG_REFS};
use crate::session::is_published;
use crate::share::OBJECT_TYPE as SHARE_TYPE;
use crate::{Store, StoreError};

/// Typed view over a [`Store`] for remotes.
pub struct RemoteStore<'a> {
    store: &'a Store,
}

impl<'a> From<&'a Store> for RemoteStore<'a> {
    fn from(store: &'a Store) -> Self {
        RemoteStore { store }
    }
}

/// One remote as the store's config records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub name: String,
    pub url: String,
    /// What the remote is used for, when it is set apart for one use
    pub role: Option<RemoteRole>,
    /// The objects a push takes when none is named (`gage-push`), each
    /// as it was given: a tag, an id, or an id prefix
    pub push: Vec<String>,
    /// The objects a fetch takes when none is named (`gage-fetch`)
    pub fetch: Vec<String>,
}

/// The one use a remote is set apart for. A remote with no role is
/// pushed to, fetched from, and pulled from by named objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteRole {
    /// A repository this store sends its whole store to
    Backup,
    /// This store's read-only copy of another site's store, fetched
    /// whole and never sent to
    Mirror,
}

impl RemoteRole {
    pub const ALL: [RemoteRole; 2] = [RemoteRole::Backup, RemoteRole::Mirror];

    pub fn as_str(self) -> &'static str {
        match self {
            RemoteRole::Backup => "backup",
            RemoteRole::Mirror => "mirror",
        }
    }

    /// The config key under `remote.<name>.` that records the role.
    /// The backup key is the one the store's `pre-push` hook reads.
    fn key(self) -> &'static str {
        match self {
            RemoteRole::Backup => BACKUP_KEY,
            RemoteRole::Mirror => MIRROR_KEY,
        }
    }
}

impl fmt::Display for RemoteRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The refs one push changes on the remote, by what happens to each:
/// sent as a new ref or a fast-forward, sent with force so the
/// remote's commit is replaced, replaced on the condition that the
/// remote still holds an expected commit, or deleted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushSet {
    pub send: Vec<String>,
    pub force: Vec<String>,
    pub replace: Vec<LeasedRef>,
    pub delete: Vec<String>,
}

/// A ref a push replaces on the remote only while the remote holds
/// `expect`. A remote that moved since `expect` was read rejects the
/// ref, so the push never discards a commit the caller did not see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeasedRef {
    pub name: String,
    pub expect: String,
}

/// How a push of a local commit relates to the different commit the
/// remote holds for the same ref.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retraction {
    /// The local commit is not a retraction of the remote's: it is sent
    /// as any other commit and the remote decides
    No,
    /// The local commit retracts the remote's, which the store holds
    /// and which names the same object
    Verified,
    /// The local commit is retraction-shaped and the store does not
    /// hold the remote's commit, so what it would replace is unknown
    Unverified,
}

impl PushSet {
    /// Every remote ref name the push touches: the set the `pre-push`
    /// hook digests.
    pub fn names(&self) -> Vec<String> {
        self.send
            .iter()
            .chain(&self.force)
            .chain(self.replace.iter().map(|r| &r.name))
            .chain(&self.delete)
            .cloned()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.send.len() + self.force.len() + self.replace.len() + self.delete.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The store's object and tag refs against a remote's, from
/// [`RemoteStore::diff_remote`]. Names are full ref names in ref
/// order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteDiff {
    /// In the store and not on the remote.
    pub new: Vec<String>,
    /// On the remote at a commit in the local commit's history.
    pub update: Vec<String>,
    /// On the remote at a commit whose history holds the local
    /// commit: the remote is ahead, as it is after another store sent a
    /// later edit of the object. A push of the local commit would
    /// replace the later edit with the earlier one.
    pub behind: Vec<String>,
    /// On the remote at a commit that neither continues the local
    /// commit nor is continued by it, or that the store does not hold.
    pub diverged: Vec<String>,
    /// On the remote under the object or tag prefix and not in the
    /// store.
    pub remote_only: Vec<String>,
    /// On the remote at the local commit.
    pub same: usize,
    /// In the store and withheld: refs of objects whose links reach a
    /// session held only as fetched from a remote, and tags naming
    /// them. They are in none of the lists above.
    pub withheld: usize,
}

const BACKUP_KEY: &str = "gage-backup";
const MIRROR_KEY: &str = "gage-mirror";
const PUSH_KEY: &str = "gage-push";
const FETCH_KEY: &str = "gage-fetch";

/// The remote-tracking prefix of `name`: `refs/remotes/<name>/gage/1/`.
pub fn tracking_prefix(name: &str) -> String {
    format!("refs/remotes/{name}/gage/1/")
}

/// A repository the store talks to: a configured remote by name, or
/// a bare Git URL or path with no configuration. Push, fetch, and
/// backup take either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    spec: String,
    name: String,
    remote: bool,
}

impl Repository {
    /// The configured remote `name`.
    pub fn from_remote(name: &str) -> Repository {
        Repository {
            spec: name.to_string(),
            name: name.to_string(),
            remote: true,
        }
    }

    /// A Git URL or path with no configuration. A path is made
    /// absolute against the process working directory before git
    /// sees it: git resolves a relative path against the directory it
    /// runs in, which is the store, so `.` would name the store
    /// itself.
    pub fn from_url(url: &str) -> Result<Repository, StoreError> {
        let spec = repository_spec(url)?;
        Ok(Repository {
            name: redact_userinfo(&spec),
            spec,
            remote: false,
        })
    }

    /// What git is given: the remote name or the URL.
    pub fn spec(&self) -> &str {
        &self.spec
    }

    /// The repository as a report and a merge entry name it: the
    /// remote name, or the URL with any userinfo removed. A merge
    /// entry is object content and travels to every other store.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// True for a configured remote.
    pub fn is_remote(&self) -> bool {
        self.remote
    }
}

/// `url` as git is given it: a URL unchanged, a path made absolute
/// against the working directory.
fn repository_spec(url: &str) -> Result<String, StoreError> {
    if is_url(url) {
        return Ok(url.to_string());
    }
    let absolute = path::absolute(url).map_err(|source| StoreError::RepositoryPath {
        path: url.to_string(),
        source,
    })?;
    Ok(absolute.to_string_lossy().into_owned())
}

/// True when git reads `spec` as a URL rather than a local path: a
/// scheme (`https://`, `file://`), a transport helper (`hg::...`), or
/// the scp form `host:path`. Git's rule is a colon before any slash;
/// `./host:path` is the path form git itself requires for a local
/// directory with a colon in its name.
fn is_url(spec: &str) -> bool {
    match (spec.find(':'), spec.find('/')) {
        (Some(colon), Some(slash)) => colon < slash,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// The URL with its userinfo removed, as Git prints a URL. The
/// username goes too: hosts such as GitHub issue tokens in the
/// username position of `https://<token>@host/...`. Scheme URLs lose
/// everything between `://` and the `@` of the authority; scp-style
/// `user@host:path` loses `user@`. Paths, URLs with no `@`, and an
/// `@` inside the path pass through.
fn redact_userinfo(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://") {
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        return match authority.rsplit_once('@') {
            Some((_, host)) => format!("{scheme}://{host}{path}"),
            None => url.to_string(),
        };
    }
    match url.split_once('@') {
        Some((_, host_path)) if host_path.contains(':') && !url.contains('/') => {
            host_path.to_string()
        }
        _ => url.to_string(),
    }
}

/// The root of the transient namespaces a URL fetch writes under:
/// `refs/gage-fetch/<run>/1/`. Nothing under it outlives the command
/// that wrote it.
pub const TRANSIENT_ROOT: &str = "refs/gage-fetch/";

/// A repository to fetch from and the prefix its refs are written
/// under: the remote-tracking prefix of a configured remote, or a
/// transient namespace for a URL that the command deletes when it
/// ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchSource {
    repository: Repository,
    tracking: String,
}

impl From<Repository> for FetchSource {
    /// A URL names a new transient namespace on each conversion.
    fn from(repository: Repository) -> FetchSource {
        let tracking = if repository.is_remote() {
            tracking_prefix(repository.name())
        } else {
            format!("{TRANSIENT_ROOT}{}/{GENERATION}/", new_uuid())
        };
        FetchSource {
            repository,
            tracking,
        }
    }
}

impl FetchSource {
    pub fn repository(&self) -> &Repository {
        &self.repository
    }

    /// The prefix fetched refs are written under, ending in `/`.
    pub fn tracking(&self) -> &str {
        &self.tracking
    }

    /// True when the tracking prefix is a transient namespace.
    pub fn is_transient(&self) -> bool {
        self.tracking.starts_with(TRANSIENT_ROOT)
    }
}

impl RemoteStore<'_> {
    /// Add the remote `name` at `url` with `role`. A path is recorded
    /// absolute, so it names the same directory on every later use. A
    /// name git's remote rules reject is [`StoreError::RemoteName`]; a
    /// name in use is [`StoreError::RemoteExists`].
    pub fn add(
        &self,
        name: &str,
        url: &str,
        role: Option<RemoteRole>,
    ) -> Result<Remote, StoreError> {
        self.validate_name(name)?;
        if self.list()?.iter().any(|r| r.name == name) {
            return Err(StoreError::RemoteExists(name.to_string()));
        }
        let url = repository_spec(url)?;
        let url = url.as_str();
        let path = self.store.path();
        run(git_in(path, ["remote", "add", name, url]))?;
        let fetch = format!("+{ROOT}*:{}*", tracking_prefix(name));
        run(git_in(
            path,
            [
                "config",
                "--replace-all",
                &format!("remote.{name}.fetch"),
                &fetch,
            ],
        ))?;
        run(git_in(
            path,
            ["config", &format!("remote.{name}.tagOpt"), "--no-tags"],
        ))?;
        if let Some(role) = role {
            run(git_in(
                path,
                ["config", &format!("remote.{name}.{}", role.key()), "true"],
            ))?;
        }
        Ok(Remote {
            name: name.to_string(),
            url: url.to_string(),
            role,
            push: Vec::new(),
            fetch: Vec::new(),
        })
    }

    /// Replace the objects a push of remote `name` takes when none is
    /// named. An empty list leaves the remote with no default. Each
    /// object is recorded as given and resolved by the push that uses
    /// it. A name no remote has is [`StoreError::RemoteNotFound`]; an
    /// object that is empty or holds whitespace is
    /// [`StoreError::RemoteObject`]; a default for a remote with a role
    /// is [`StoreError::RemoteDefaultRole`].
    pub fn set_push(&self, name: &str, objects: &[String]) -> Result<(), StoreError> {
        self.set_objects(name, PUSH_KEY, objects)
    }

    /// Replace the objects a fetch of remote `name` takes when none is
    /// named, under the rules of [`RemoteStore::set_push`].
    pub fn set_fetch(&self, name: &str, objects: &[String]) -> Result<(), StoreError> {
        self.set_objects(name, FETCH_KEY, objects)
    }

    fn set_objects(&self, name: &str, key: &str, objects: &[String]) -> Result<(), StoreError> {
        let remote = self.get(name)?;
        validate_objects(objects)?;
        if let Some(role) = remote.role
            && !objects.is_empty()
        {
            return Err(StoreError::RemoteDefaultRole {
                name: name.to_string(),
                role,
                direction: if key == PUSH_KEY { "push" } else { "fetch" },
            });
        }
        let path = self.store.path();
        let key = format!("remote.{name}.{key}");
        self.unset(&key)?;
        for object in objects {
            run(git_in(path, ["config", "--add", &key, object]))?;
        }
        Ok(())
    }

    /// Replace the URL of remote `name`, under the rules `add` has for
    /// a URL, and return the URL as recorded. A name no remote has is
    /// [`StoreError::RemoteNotFound`].
    pub fn set_url(&self, name: &str, url: &str) -> Result<String, StoreError> {
        self.get(name)?;
        let url = repository_spec(url)?;
        run(git_in(
            self.store.path(),
            [
                "config",
                "--replace-all",
                &format!("remote.{name}.url"),
                &url,
            ],
        ))?;
        Ok(url)
    }

    /// Give remote `name` the role `role`, in place of any role it
    /// has, or clear its role with `None`. A name no remote has is
    /// [`StoreError::RemoteNotFound`]; a role for a remote that records
    /// a push or fetch default is [`StoreError::RemoteRoleDefaults`].
    pub fn set_role(&self, name: &str, role: Option<RemoteRole>) -> Result<(), StoreError> {
        let remote = self.get(name)?;
        if let Some(role) = role
            && !(remote.push.is_empty() && remote.fetch.is_empty())
        {
            return Err(StoreError::RemoteRoleDefaults {
                name: name.to_string(),
                role,
                push: !remote.push.is_empty(),
                fetch: !remote.fetch.is_empty(),
            });
        }
        // The other role's key goes first, so no failure between the
        // two writes leaves the remote with both roles
        for other in RemoteRole::ALL {
            if Some(other) != role {
                self.unset(&format!("remote.{name}.{}", other.key()))?;
            }
        }
        if let Some(role) = role {
            let key = format!("remote.{name}.{}", role.key());
            run(git_in(
                self.store.path(),
                ["config", "--replace-all", &key, "true"],
            ))?;
        }
        Ok(())
    }

    /// Remove every value of config `key`. A key with no value is left
    /// as it is.
    fn unset(&self, key: &str) -> Result<(), StoreError> {
        match run(git_in(self.store.path(), ["config", "--unset-all", key])) {
            Ok(_) => Ok(()),
            // Exit 5 is "no such key"
            Err(StoreError::Git { status, .. }) if status.code() == Some(5) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Rename remote `old` to `new`. The config moves with every key
    /// it holds, the fetch refspec is written for the new name, and
    /// the remote-tracking refs move under the new prefix. A remote
    /// whose refspec named some other prefix has its tracking refs
    /// deleted instead: git does not move them, and the next fetch
    /// writes them under the new prefix. A name no remote has is
    /// [`StoreError::RemoteNotFound`]; a new name is checked as `add`
    /// checks a name.
    pub fn rename(&self, old: &str, new: &str) -> Result<Remote, StoreError> {
        self.validate_name(new)?;
        let known = self.list()?;
        if !known.iter().any(|r| r.name == old) {
            return Err(StoreError::RemoteNotFound(old.to_string()));
        }
        if known.iter().any(|r| r.name == new) {
            return Err(StoreError::RemoteExists(new.to_string()));
        }
        let path = self.store.path();

        // Where the remote's refs are now: its own prefix and whatever
        // its refspecs name. A prefix another remote owns is not stale.
        let mut stale = vec![tracking_prefix(old)];
        let refspecs = match run(git_in(
            path,
            ["config", "--get-all", &format!("remote.{old}.fetch")],
        )) {
            Ok(output) => output,
            // Exit 1 is "no such key": the remote has no refspec
            Err(StoreError::Git { status, .. }) if status.code() == Some(1) => String::new(),
            Err(e) => return Err(e),
        };
        for refspec in refspecs.lines() {
            let Some((_, dst)) = refspec.rsplit_once(':') else {
                continue;
            };
            let dst = dst.trim_end_matches('*');
            if dst.starts_with("refs/remotes/") && dst.ends_with('/') {
                stale.push(dst.to_string());
            }
        }
        let kept: Vec<String> = known
            .iter()
            .filter(|r| r.name != old)
            .map(|r| tracking_prefix(&r.name))
            .chain([tracking_prefix(new)])
            .collect();
        stale.retain(|prefix| !kept.contains(prefix));
        stale.dedup();

        // `git remote rename` moves each ref in its own transaction
        // and takes time quadratic in the ref count, so the refs move
        // in one transaction here. The refs move first: a failure
        // leaves the remote as it was.
        self.move_refs(
            &format!("refs/remotes/{old}/"),
            &format!("refs/remotes/{new}/"),
        )?;
        run(git_in(
            path,
            [
                "config",
                "--rename-section",
                &format!("remote.{old}"),
                &format!("remote.{new}"),
            ],
        ))?;
        run(git_in(
            path,
            [
                "config",
                "--replace-all",
                &format!("remote.{new}.fetch"),
                &format!("+{ROOT}*:{}*", tracking_prefix(new)),
            ],
        ))?;
        for prefix in &stale {
            self.delete_refs_under(prefix)?;
        }
        self.get(new)
    }

    /// The remote `name`. A name no remote has is
    /// [`StoreError::RemoteNotFound`].
    pub fn get(&self, name: &str) -> Result<Remote, StoreError> {
        self.list()?
            .into_iter()
            .find(|r| r.name == name)
            .ok_or_else(|| StoreError::RemoteNotFound(name.to_string()))
    }

    /// Every remote in name order. A remote whose config records both
    /// roles is [`StoreError::RemoteRoles`].
    pub fn list(&self) -> Result<Vec<Remote>, StoreError> {
        let output = match run(git_in(
            self.store.path(),
            [
                "config",
                "--get-regexp",
                r"^remote\..+\.(url|gage-backup|gage-mirror|gage-push|gage-fetch)$",
            ],
        )) {
            Ok(output) => output,
            // Exit 1 is "no match": a store with no remotes
            Err(StoreError::Git { status, .. }) if status.code() == Some(1) => String::new(),
            Err(e) => return Err(e),
        };
        parse_remote_config(&output)
    }

    /// The role of `repository`: that of the configured remote it
    /// names, and none for a URL or path.
    pub fn role(&self, repository: &Repository) -> Result<Option<RemoteRole>, StoreError> {
        if !repository.is_remote() {
            return Ok(None);
        }
        Ok(self.get(repository.name())?.role)
    }

    /// `arg` as the configured remote of that name when one exists,
    /// else as a URL or path: git's own rule for a repository argument.
    pub fn resolve(&self, arg: &str) -> Result<Repository, StoreError> {
        if self.list()?.iter().any(|r| r.name == arg) {
            Ok(Repository::from_remote(arg))
        } else {
            Repository::from_url(arg)
        }
    }

    /// Remove the remote `name`, its config, and its remote-tracking
    /// refs. A name no remote has is [`StoreError::RemoteNotFound`].
    pub fn delete(&self, name: &str) -> Result<Remote, StoreError> {
        let remote = self.get(name)?;
        run(git_in(self.store.path(), ["remote", "remove", name]))?;
        Ok(remote)
    }

    /// The Gage refs `repository` advertises, as ref name to commit
    /// SHA. One `git ls-remote` over `refs/gage/1/*`.
    pub fn ls_remote(
        &self,
        repository: &Repository,
    ) -> Result<BTreeMap<String, String>, StoreError> {
        let pattern = format!("{ROOT}*");
        let out = run(git_transport_in(
            self.store.path(),
            ["ls-remote", "--refs", repository.spec(), &pattern],
        ))?;
        let mut refs = BTreeMap::new();
        for line in out.lines() {
            let (sha, ref_name) = line
                .split_once('\t')
                .ok_or_else(|| StoreError::Parse(format!("ls-remote line: {line}")))?;
            refs.insert(ref_name.to_string(), sha.to_string());
        }
        Ok(refs)
    }

    /// The digest the store's `pre-push` hook accepts for a push of
    /// `ref_names`: the names sorted, one per line, hashed with
    /// `git hash-object --stdin`.
    pub fn approval_digest(&self, ref_names: &[String]) -> Result<String, StoreError> {
        let mut names: Vec<&str> = ref_names.iter().map(String::as_str).collect();
        names.sort_unstable();
        let input: String = names.iter().map(|n| format!("{n}\n")).collect();
        let sha = run_with_stdin(
            git_in(self.store.path(), ["hash-object", "--stdin"]),
            input.as_bytes(),
        )?;
        Ok(sha.trim().to_string())
    }

    /// Push `set` to `repository` with `approval` set for the store's
    /// `pre-push` hook. A sent ref is one refspec with no force, a
    /// forced ref is one with `+`, a replaced ref is one with no `+`
    /// under a lease naming the commit the remote is expected to hold,
    /// and a deleted ref is one with an empty source. A `+` on a
    /// leased ref would override the lease. Git's output goes to the terminal as it runs.
    /// Returns git's exit status; a rejection by either hook is a
    /// failing status whose reason git has already printed.
    pub fn push(
        &self,
        repository: &Repository,
        set: &PushSet,
        approval: &str,
    ) -> Result<ExitStatus, StoreError> {
        let mut cmd = git_transport_in(self.store.path(), ["push", repository.spec()]);
        for ref_name in &set.send {
            cmd.arg(format!("{ref_name}:{ref_name}"));
        }
        for ref_name in &set.force {
            cmd.arg(format!("+{ref_name}:{ref_name}"));
        }
        for LeasedRef { name, expect } in &set.replace {
            cmd.arg(format!("--force-with-lease={name}:{expect}"));
            cmd.arg(format!("{name}:{name}"));
        }
        for ref_name in &set.delete {
            cmd.arg(format!(":{ref_name}"));
        }
        cmd.env("GAGE_PUSH_APPROVAL", approval);
        run_transport(cmd)
    }

    /// Whether the local commit `local_sha` retracts `remote_sha`, the
    /// different commit a remote holds for the same ref. A retraction
    /// is a tombstone, a published session, or a share whose history
    /// was cut since the remote's commit: the three writes that take
    /// content out of reach instead of adding to it. It is verified
    /// when the store holds the remote's commit, that commit is of the
    /// same object, and the two histories share no commit. Histories
    /// that share a commit are an update or a divergence, which a
    /// fetch merges, and are not retractions.
    pub fn retraction(&self, local_sha: &str, remote_sha: &str) -> Result<Retraction, StoreError> {
        let local = self.store.read_object(local_sha)?;
        if !retracts(&local) {
            return Ok(Retraction::No);
        }
        let local_chain = self.store.walk_parent_chain(local_sha)?;
        if local_chain.iter().any(|sha| sha == remote_sha) {
            return Ok(Retraction::No);
        }
        let held = self
            .store
            .object_info(&format!("{remote_sha}^{{commit}}"))?
            .is_some();
        if !held {
            return Ok(Retraction::Unverified);
        }
        let remote = self.store.read_header(remote_sha)?;
        let same_identity = remote.id == local.header.id
            && remote.object_type == local.header.object_type
            && remote.created_ms == local.header.created_ms;
        let remote_chain = self.store.walk_parent_chain(remote_sha)?;
        let related = remote_chain.iter().any(|sha| local_chain.contains(sha));
        if same_identity && !related {
            Ok(Retraction::Verified)
        } else {
            Ok(Retraction::No)
        }
    }

    /// The store's object and tag refs against what `repository`
    /// advertises, each ref classified by what a push of it would do.
    /// A remote commit the store holds in the local commit's
    /// first-parent chain is an update. A remote commit the store
    /// holds whose first-parent chain has the local commit is behind.
    /// Any other remote commit is a divergence. That includes one the
    /// store does not have, so a remote that is ahead by a commit the
    /// store never fetched is a divergence.
    pub fn diff_remote(&self, repository: &Repository) -> Result<RemoteDiff, StoreError> {
        let (local, withheld) = self.sendable_refs()?;
        let advertised = self.ls_remote(repository)?;
        let mut diff = RemoteDiff {
            withheld,
            ..RemoteDiff::default()
        };
        for (name, sha) in &local {
            match advertised.get(name) {
                None => diff.new.push(name.clone()),
                Some(remote_sha) if remote_sha == sha => diff.same += 1,
                Some(remote_sha) => {
                    if self.descends(sha, remote_sha)? {
                        diff.update.push(name.clone());
                    } else if self.descends(remote_sha, sha)? {
                        diff.behind.push(name.clone());
                    } else {
                        diff.diverged.push(name.clone());
                    }
                }
            }
        }
        for name in advertised.keys() {
            let backed_up = name.starts_with(OBJECT_REFS) || name.starts_with(TAG_REFS);
            if backed_up && !local.contains_key(name) {
                diff.remote_only.push(name.clone());
            }
        }
        Ok(diff)
    }

    /// True when the store holds both commits and `ancestor` is in the
    /// first-parent chain of `commit`.
    fn descends(&self, commit: &str, ancestor: &str) -> Result<bool, StoreError> {
        if self.store.object_info(ancestor)?.is_none() || self.store.object_info(commit)?.is_none()
        {
            return Ok(false);
        }
        Ok(self
            .store
            .walk_parent_chain(commit)?
            .iter()
            .any(|c| c == ancestor))
    }

    /// Every object and tag ref of this store that `backup` sends, as
    /// ref name to commit SHA. Key refs are not included: a key ref is
    /// this store's index of which live object carries a key, and a
    /// restoring store derives its own from `attrs.key` in the object
    /// tree. Withheld objects and the tags naming them are not
    /// included either.
    pub fn gage_refs(&self) -> Result<BTreeMap<String, String>, StoreError> {
        Ok(self.sendable_refs()?.0)
    }

    /// The refs [`RemoteStore::gage_refs`] returns, and the number of
    /// object and tag refs left out as withheld.
    fn sendable_refs(&self) -> Result<(BTreeMap<String, String>, usize), StoreError> {
        let withheld = self.store.withheld_ids()?;
        let mut refs = self.object_and_tag_refs()?;
        if withheld.is_empty() {
            return Ok((refs, 0));
        }
        let total = refs.len();
        let mut kept = BTreeMap::new();
        while let Some((name, sha)) = refs.pop_first() {
            let id = match name.strip_prefix(OBJECT_REFS) {
                Some(id) => id.to_string(),
                None => self.store.read_header(&sha)?.id,
            };
            if !withheld.contains(&id) {
                kept.insert(name, sha);
            }
        }
        let left_out = total - kept.len();
        Ok((kept, left_out))
    }

    /// Every object and tag ref of this store as ref name to commit
    /// SHA.
    fn object_and_tag_refs(&self) -> Result<BTreeMap<String, String>, StoreError> {
        let out = run(git_in(
            self.store.path(),
            [
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                OBJECT_REFS,
                TAG_REFS,
            ],
        ))?;
        let mut refs = BTreeMap::new();
        for line in out.lines() {
            let (ref_name, sha) = line
                .split_once(' ')
                .ok_or_else(|| StoreError::Parse(format!("for-each-ref line: {line}")))?;
            refs.insert(ref_name.to_string(), sha.to_string());
        }
        Ok(refs)
    }

    /// Fetch every Gage ref `source` advertises into its tracking
    /// prefix, pruning the ones it no longer has. The refspec is given
    /// on the command line, so a URL with no configuration fetches the
    /// same way a remote does. Git's output goes to the terminal as it
    /// runs.
    pub fn fetch_all(&self, source: &FetchSource) -> Result<ExitStatus, StoreError> {
        let refspec = format!("+{ROOT}*:{}*", source.tracking());
        let cmd = git_transport_in(
            self.store.path(),
            ["fetch", "--prune", source.repository().spec(), &refspec],
        );
        run_transport(cmd)
    }

    /// Fetch the named Gage refs of `source` into its tracking prefix,
    /// forced.
    pub fn fetch_refs(
        &self,
        source: &FetchSource,
        ref_names: &[String],
    ) -> Result<ExitStatus, StoreError> {
        let mut cmd = git_transport_in(self.store.path(), ["fetch", source.repository().spec()]);
        for ref_name in ref_names {
            let tracking = match ref_name.strip_prefix(ROOT) {
                Some(rest) => format!("{}{rest}", source.tracking()),
                None => return Err(StoreError::Parse(format!("not a Gage ref: {ref_name}"))),
            };
            cmd.arg(format!("+{ref_name}:{tracking}"));
        }
        run_transport(cmd)
    }

    /// Delete every ref under every transient namespace: what a URL
    /// fetch that did not reach its end left behind. Runs before a URL
    /// fetch starts, so two URL fetches in one store at the same time
    /// are not supported. Returns how many refs were deleted.
    pub fn clear_transient(&self) -> Result<usize, StoreError> {
        self.delete_refs_under(TRANSIENT_ROOT)
    }

    /// Delete the transient namespace of `source`. A configured
    /// remote's tracking refs are left alone. Returns how many refs
    /// were deleted.
    pub fn discard(&self, source: &FetchSource) -> Result<usize, StoreError> {
        if !source.is_transient() {
            return Ok(0);
        }
        self.delete_refs_under(source.tracking())
    }

    /// Move every ref under prefix `from` to the same name under
    /// prefix `to` in one `update-ref` transaction. A ref already at
    /// the new name is overwritten.
    fn move_refs(&self, from: &str, to: &str) -> Result<(), StoreError> {
        let out = run(git_in(
            self.store.path(),
            ["for-each-ref", "--format=%(objectname) %(refname)", from],
        ))?;
        let mut input = String::new();
        for line in out.lines() {
            let Some((oid, name)) = line.split_once(' ') else {
                continue;
            };
            let Some(rest) = name.strip_prefix(from) else {
                continue;
            };
            input.push_str(&format!("update {to}{rest} {oid}\ndelete {name} {oid}\n"));
        }
        if input.is_empty() {
            return Ok(());
        }
        run_with_stdin(
            git_in(self.store.path(), ["update-ref", "--stdin"]),
            input.as_bytes(),
        )?;
        Ok(())
    }

    /// Delete every ref under `prefix` in one `update-ref` transaction.
    fn delete_refs_under(&self, prefix: &str) -> Result<usize, StoreError> {
        let out = run(git_in(
            self.store.path(),
            ["for-each-ref", "--format=%(refname)", prefix],
        ))?;
        let names: Vec<&str> = out.lines().collect();
        if names.is_empty() {
            return Ok(0);
        }
        let input: String = names.iter().map(|n| format!("delete {n}\n")).collect();
        run_with_stdin(
            git_in(self.store.path(), ["update-ref", "--stdin"]),
            input.as_bytes(),
        )?;
        Ok(names.len())
    }

    /// Git's rule for a remote name is the ref name rule with one
    /// level allowed. A leading `-` passes it but reads as an option.
    fn validate_name(&self, name: &str) -> Result<(), StoreError> {
        if name.is_empty() || name.starts_with('-') {
            return Err(StoreError::RemoteName(name.to_string()));
        }
        match run(git_in(
            self.store.path(),
            ["check-ref-format", "--allow-onelevel", name],
        )) {
            Ok(_) => Ok(()),
            Err(StoreError::Git { status, .. }) if status.code() == Some(1) => {
                Err(StoreError::RemoteName(name.to_string()))
            }
            Err(e) => Err(e),
        }
    }
}

/// Whether a commit of `object` with no `first-parent` takes content
/// out of reach: a tombstone, a published session, or a share.
fn retracts(object: &Object) -> bool {
    object.header.is_tombstone() || object.header.object_type == SHARE_TYPE || is_published(object)
}

/// Check `objects` as the default objects of a remote. One that is
/// empty or holds whitespace is [`StoreError::RemoteObject`]: no tag,
/// id, or id prefix has that form, and a remote's config is read back
/// one object per line.
pub fn validate_objects(objects: &[String]) -> Result<(), StoreError> {
    match objects
        .iter()
        .find(|o| o.is_empty() || o.contains(char::is_whitespace))
    {
        Some(bad) => Err(StoreError::RemoteObject(bad.clone())),
        None => Ok(()),
    }
}

/// Run a push or fetch and return git's exit status. Git's output goes
/// to the terminal as it runs, so progress and a hook's rejection
/// reason reach the user live. Under the crate's own tests the output
/// is captured and re-emitted through Rust's stderr instead: a child
/// writing to an inherited descriptor bypasses the test harness, which
/// captures only the test thread's own prints, so the re-emitted bytes
/// show on a failing test alone.
fn run_transport(mut cmd: Command) -> Result<ExitStatus, StoreError> {
    cmd.stdin(Stdio::null());
    if !cfg!(test) {
        cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
        return cmd.status().map_err(StoreError::Spawn);
    }
    let (status, output) = capture_transport(cmd)?;
    eprint!("{output}");
    Ok(status)
}

/// Run a transport command to completion with its output captured:
/// the exit status and git's stdout followed by its stderr.
fn capture_transport(mut cmd: Command) -> Result<(ExitStatus, String), StoreError> {
    let output = cmd.output().map_err(StoreError::Spawn)?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok((output.status, text))
}

/// Parse `git config --get-regexp` lines of the form
/// `remote.<name>.url <url>`, `remote.<name>.gage-backup <bool>`,
/// `remote.<name>.gage-mirror <bool>`, and
/// `remote.<name>.gage-push <object>` into remotes, in name order. A
/// remote name may hold dots, so the key is split at its last dot. A
/// default object key has one line per object, in the order set. A
/// role key counts when its value is `true`, which is what the
/// `pre-push` hook accepts; a remote with both role keys set is
/// [`StoreError::RemoteRoles`].
fn parse_remote_config(output: &str) -> Result<Vec<Remote>, StoreError> {
    let mut remotes: BTreeMap<String, Remote> = BTreeMap::new();
    for line in output.lines() {
        let Some((key, value)) = line.split_once(' ') else {
            continue;
        };
        let Some(rest) = key.strip_prefix("remote.") else {
            continue;
        };
        let Some((name, field)) = rest.rsplit_once('.') else {
            continue;
        };
        let remote = remotes.entry(name.to_string()).or_insert_with(|| Remote {
            name: name.to_string(),
            url: String::new(),
            role: None,
            push: Vec::new(),
            fetch: Vec::new(),
        });
        let role = match field {
            "url" => {
                remote.url = value.to_string();
                continue;
            }
            PUSH_KEY => {
                remote.push.push(value.to_string());
                continue;
            }
            FETCH_KEY => {
                remote.fetch.push(value.to_string());
                continue;
            }
            BACKUP_KEY => RemoteRole::Backup,
            MIRROR_KEY => RemoteRole::Mirror,
            _ => continue,
        };
        if value != "true" {
            continue;
        }
        if remote.role.is_some_and(|held| held != role) {
            return Err(StoreError::RemoteRoles(name.to_string()));
        }
        remote.role = Some(role);
    }
    Ok(remotes.into_values().collect())
}

#[cfg(test)]
mod tests {
    use std::path::{Component, Path, PathBuf};

    use super::*;
    use crate::test_support::open_store;

    /// A captured transport reports the failing status and carries
    /// git's own reason, which the harness shows on a failing test.
    #[test]
    fn capture_transport_returns_the_status_and_gits_output() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(dir.path());
        let missing = dir.path().join("missing.git");
        let cmd = git_transport_in(store.path(), ["fetch", missing.to_str().unwrap()]);
        let (status, output) = capture_transport(cmd).unwrap();
        assert!(!status.success());
        assert!(
            output.contains("does not appear to be a git repository"),
            "{output}"
        );
    }

    #[test]
    fn add_writes_the_tracking_refspec_and_list_reads_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(dir.path());
        let remotes = RemoteStore::from(&store);
        assert!(remotes.list().unwrap().is_empty());

        remotes.add("share", "/srv/share.git", None).unwrap();
        remotes
            .add("offsite", "git@host:x.git", Some(RemoteRole::Backup))
            .unwrap();
        assert_eq!(
            remotes.list().unwrap(),
            [
                Remote {
                    name: "offsite".into(),
                    url: "git@host:x.git".into(),
                    role: Some(RemoteRole::Backup),
                    push: vec![],
                    fetch: vec![],
                },
                Remote {
                    name: "share".into(),
                    url: "/srv/share.git".into(),
                    role: None,
                    push: vec![],
                    fetch: vec![],
                },
            ]
        );
        let config = run(git_in(store.path(), ["config", "--list", "--local"])).unwrap();
        assert!(
            config.contains("remote.share.fetch=+refs/gage/1/*:refs/remotes/share/gage/1/*"),
            "{config}"
        );
        assert!(!config.contains("refs/heads/*"), "{config}");
        assert!(config.contains("remote.share.tagopt=--no-tags"), "{config}");
        assert!(
            config.contains("remote.offsite.gage-backup=true"),
            "{config}"
        );
        assert!(!config.contains("remote.share.gage-backup"), "{config}");
    }

    /// The default objects of each direction are kept apart, read
    /// back in the order set, replaced as a whole, and cleared by an
    /// empty list.
    #[test]
    fn set_push_and_set_fetch_replace_the_default_objects() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(dir.path());
        let remotes = RemoteStore::from(&store);
        remotes.add("a.b", "/srv/share.git", None).unwrap();
        let objects = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();

        remotes
            .set_push("a.b", &objects(&["work", "7zzz"]))
            .unwrap();
        remotes.set_fetch("a.b", &objects(&["theirs"])).unwrap();
        let remote = remotes.get("a.b").unwrap();
        assert_eq!(remote.push, ["work", "7zzz"]);
        assert_eq!(remote.fetch, ["theirs"]);
        assert_eq!(remote.url, "/srv/share.git");

        remotes.set_push("a.b", &objects(&["other"])).unwrap();
        remotes.set_fetch("a.b", &[]).unwrap();
        let remote = remotes.get("a.b").unwrap();
        assert_eq!(remote.push, ["other"]);
        assert!(remote.fetch.is_empty());
        // Clearing a default the remote does not have is not an error
        remotes.set_fetch("a.b", &[]).unwrap();

        assert!(matches!(
            remotes.set_push("nope", &objects(&["work"])),
            Err(StoreError::RemoteNotFound(n)) if n == "nope"
        ));
        for bad in ["", "a b", "a\nb"] {
            assert!(
                matches!(
                    remotes.set_push("a.b", &objects(&[bad])),
                    Err(StoreError::RemoteObject(o)) if o == bad
                ),
                "{bad:?}"
            );
        }
        assert_eq!(remotes.get("a.b").unwrap().push, ["other"]);
    }

    #[test]
    fn add_rejects_a_used_or_invalid_name() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(dir.path());
        let remotes = RemoteStore::from(&store);
        remotes.add("share", "/srv/share.git", None).unwrap();
        assert!(matches!(
            remotes.add("share", "/elsewhere.git", None),
            Err(StoreError::RemoteExists(n)) if n == "share"
        ));
        for bad in ["", "-x", "a b", "a..b", "x/"] {
            assert!(
                matches!(remotes.add(bad, "/x.git", None), Err(StoreError::RemoteName(n)) if n == bad),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn delete_removes_the_config_and_tracking_refs() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(dir.path());
        let remotes = RemoteStore::from(&store);
        remotes
            .add("share", "/srv/share.git", Some(RemoteRole::Backup))
            .unwrap();
        // A tracking ref the remote left behind
        let tree = run(git_in(store.path(), ["mktree"])).unwrap();
        let commit = run(git_in(
            store.path(),
            ["commit-tree", tree.trim(), "-m", "x"],
        ))
        .unwrap();
        let tracking = format!("{}object/x", tracking_prefix("share"));
        run(git_in(
            store.path(),
            ["update-ref", &tracking, commit.trim()],
        ))
        .unwrap();

        let deleted = remotes.delete("share").unwrap();
        assert_eq!(deleted.name, "share");
        assert_eq!(deleted.role, Some(RemoteRole::Backup));
        assert!(remotes.list().unwrap().is_empty());
        assert!(store.rev_parse(&tracking).unwrap().is_none());
        assert!(matches!(
            remotes.delete("share"),
            Err(StoreError::RemoteNotFound(n)) if n == "share"
        ));
    }

    /// A commit in `store` with ref `name` pointing at it
    fn tracking_ref(store: &Store, name: &str) {
        let tree = run(git_in(store.path(), ["mktree"])).unwrap();
        let commit = run(git_in(
            store.path(),
            ["commit-tree", tree.trim(), "-m", "x"],
        ))
        .unwrap();
        run(git_in(store.path(), ["update-ref", name, commit.trim()])).unwrap();
    }

    #[test]
    fn set_url_replaces_the_url_the_remote_records() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(dir.path());
        let remotes = RemoteStore::from(&store);
        remotes.add("share", "/srv/share.git", None).unwrap();

        assert_eq!(
            remotes.set_url("share", "git@host:x.git").unwrap(),
            "git@host:x.git"
        );
        assert_eq!(remotes.get("share").unwrap().url, "git@host:x.git");
        assert!(matches!(
            remotes.set_url("nope", "/x.git"),
            Err(StoreError::RemoteNotFound(n)) if n == "nope"
        ));
    }

    /// A role is one config key, a new role takes the place of the
    /// one before it, and clearing leaves neither key.
    #[test]
    fn a_role_is_added_replaced_and_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(dir.path());
        let remotes = RemoteStore::from(&store);
        let config = || run(git_in(store.path(), ["config", "--list", "--local"])).unwrap();
        let role = |name: &str| remotes.get(name).unwrap().role;

        let added = remotes
            .add("site", "/srv/site.git", Some(RemoteRole::Mirror))
            .unwrap();
        assert_eq!(added.role, Some(RemoteRole::Mirror));
        assert_eq!(role("site"), Some(RemoteRole::Mirror));
        assert!(config().contains("remote.site.gage-mirror=true"));
        assert!(!config().contains("remote.site.gage-backup"));

        remotes.set_role("site", Some(RemoteRole::Backup)).unwrap();
        assert_eq!(role("site"), Some(RemoteRole::Backup));
        assert!(config().contains("remote.site.gage-backup=true"));
        assert!(!config().contains("remote.site.gage-mirror"));

        remotes.set_role("site", Some(RemoteRole::Mirror)).unwrap();
        assert_eq!(role("site"), Some(RemoteRole::Mirror));
        assert!(!config().contains("remote.site.gage-backup"));

        remotes.set_role("site", None).unwrap();
        // Clearing a role the remote does not have is not an error
        remotes.set_role("site", None).unwrap();
        assert_eq!(role("site"), None);
        assert!(!config().contains("gage-backup"), "{}", config());
        assert!(!config().contains("gage-mirror"), "{}", config());

        assert!(matches!(
            remotes.set_role("nope", Some(RemoteRole::Backup)),
            Err(StoreError::RemoteNotFound(n)) if n == "nope"
        ));
    }

    /// A URL has no role, and a remote has the one its config records.
    #[test]
    fn role_reads_a_remote_and_gives_a_url_none() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(dir.path());
        let remotes = RemoteStore::from(&store);
        remotes
            .add("offsite", "/srv/offsite.git", Some(RemoteRole::Backup))
            .unwrap();
        remotes.add("plain", "/srv/plain.git", None).unwrap();

        let role = |arg: &str| remotes.role(&remotes.resolve(arg).unwrap()).unwrap();
        assert_eq!(role("offsite"), Some(RemoteRole::Backup));
        assert_eq!(role("plain"), None);
        assert_eq!(role("/srv/offsite.git"), None);
    }

    /// A remote with a role records no default, and a remote that
    /// records a default takes no role until the default is cleared.
    #[test]
    fn a_role_and_default_objects_exclude_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(dir.path());
        let remotes = RemoteStore::from(&store);
        let work = ["work".to_string()];
        remotes
            .add("site", "/srv/site.git", Some(RemoteRole::Mirror))
            .unwrap();

        let err = remotes.set_push("site", &work).unwrap_err();
        assert_eq!(
            err.to_string(),
            "remote site is a mirror remote, which records no push default"
        );
        let err = remotes.set_fetch("site", &work).unwrap_err();
        assert_eq!(
            err.to_string(),
            "remote site is a mirror remote, which records no fetch default"
        );
        // Clearing a default is not setting one
        remotes.set_push("site", &[]).unwrap();
        let remote = remotes.get("site").unwrap();
        assert!(remote.push.is_empty() && remote.fetch.is_empty());

        remotes.add("up", "/srv/up.git", None).unwrap();
        remotes.set_push("up", &work).unwrap();
        let err = remotes
            .set_role("up", Some(RemoteRole::Backup))
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "remote up records a push default, which a backup remote does not have; \
             clear it first: gage remote edit up --no-push"
        );
        remotes.set_fetch("up", &work).unwrap();
        let err = remotes
            .set_role("up", Some(RemoteRole::Mirror))
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "remote up records push and fetch defaults, which a mirror remote does not have; \
             clear them first: gage remote edit up --no-push --no-fetch"
        );
        assert_eq!(remotes.get("up").unwrap().role, None);
        // A remote with defaults still has its role cleared
        remotes.set_role("up", None).unwrap();

        remotes.set_push("up", &[]).unwrap();
        remotes.set_fetch("up", &[]).unwrap();
        remotes.set_role("up", Some(RemoteRole::Backup)).unwrap();
        assert_eq!(remotes.get("up").unwrap().role, Some(RemoteRole::Backup));
    }

    /// A config that records both roles for one remote is an error
    /// that names the remote, for every read of the remotes.
    #[test]
    fn a_remote_with_both_roles_is_an_error_that_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(dir.path());
        let remotes = RemoteStore::from(&store);
        remotes
            .add("both", "/srv/both.git", Some(RemoteRole::Backup))
            .unwrap();
        run(git_in(
            store.path(),
            ["config", "remote.both.gage-mirror", "true"],
        ))
        .unwrap();

        let err = remotes.list().unwrap_err();
        assert!(matches!(&err, StoreError::RemoteRoles(n) if n == "both"));
        assert_eq!(
            err.to_string(),
            "remote both records both the backup and the mirror role \
             (remote.both.gage-backup and remote.both.gage-mirror in the store's Git config); \
             unset one of them"
        );
        assert!(remotes.get("both").is_err());

        // A role key that is not true is not a role
        run(git_in(
            store.path(),
            ["config", "remote.both.gage-backup", "false"],
        ))
        .unwrap();
        assert_eq!(remotes.get("both").unwrap().role, Some(RemoteRole::Mirror));
    }

    #[test]
    fn rename_moves_the_config_the_refspec_and_the_tracking_refs() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(dir.path());
        let remotes = RemoteStore::from(&store);
        remotes.add("old", "/srv/share.git", None).unwrap();
        remotes.set_push("old", &["work".to_string()]).unwrap();
        remotes
            .add("kept", "/srv/kept.git", Some(RemoteRole::Mirror))
            .unwrap();
        assert_eq!(
            remotes.rename("kept", "site").unwrap().role,
            Some(RemoteRole::Mirror)
        );
        remotes.delete("site").unwrap();
        let old_ref = format!("{}object/x", tracking_prefix("old"));
        tracking_ref(&store, &old_ref);

        let renamed = remotes.rename("old", "new").unwrap();
        assert_eq!(
            renamed,
            Remote {
                name: "new".into(),
                url: "/srv/share.git".into(),
                role: None,
                push: vec!["work".into()],
                fetch: vec![],
            }
        );
        assert_eq!(remotes.list().unwrap(), [renamed]);
        let config = run(git_in(store.path(), ["config", "--list", "--local"])).unwrap();
        assert!(
            config.contains("remote.new.fetch=+refs/gage/1/*:refs/remotes/new/gage/1/*"),
            "{config}"
        );
        assert!(config.contains("remote.new.tagopt=--no-tags"), "{config}");
        assert!(!config.contains("remote.old."), "{config}");
        assert!(store.rev_parse(&old_ref).unwrap().is_none());
        let new_ref = format!("{}object/x", tracking_prefix("new"));
        assert!(store.rev_parse(&new_ref).unwrap().is_some());
    }

    /// A refspec that names a prefix other than the remote's own is
    /// rewritten for the new name, and the refs under that prefix are
    /// deleted unless another remote owns it.
    #[test]
    fn rename_rewrites_a_refspec_that_names_another_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(dir.path());
        let remotes = RemoteStore::from(&store);
        let set_refspec = |name: &str, prefix: &str| {
            run(git_in(
                store.path(),
                [
                    "config",
                    "--replace-all",
                    &format!("remote.{name}.fetch"),
                    &format!("+refs/gage/1/*:refs/remotes/{prefix}/gage/1/*"),
                ],
            ))
            .unwrap();
        };
        remotes
            .add("github", "/srv/a.git", Some(RemoteRole::Backup))
            .unwrap();
        set_refspec("github", "backup");
        let stale = format!("{}object/x", tracking_prefix("backup"));
        tracking_ref(&store, &stale);

        remotes.rename("github", "offsite").unwrap();
        let config = run(git_in(store.path(), ["config", "--list", "--local"])).unwrap();
        assert!(
            config.contains("remote.offsite.fetch=+refs/gage/1/*:refs/remotes/offsite/gage/1/*"),
            "{config}"
        );
        assert!(!config.contains("refs/remotes/backup/"), "{config}");
        assert!(store.rev_parse(&stale).unwrap().is_none());

        // The prefix belongs to another remote: its refs are kept
        remotes.add("other", "/srv/b.git", None).unwrap();
        set_refspec("offsite", "other");
        let owned = format!("{}object/y", tracking_prefix("other"));
        tracking_ref(&store, &owned);
        remotes.rename("offsite", "third").unwrap();
        assert!(store.rev_parse(&owned).unwrap().is_some());
    }

    #[test]
    fn rename_rejects_an_unknown_remote_and_a_used_or_invalid_name() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(dir.path());
        let remotes = RemoteStore::from(&store);
        remotes.add("a", "/srv/a.git", None).unwrap();
        remotes.add("b", "/srv/b.git", None).unwrap();
        assert!(matches!(
            remotes.rename("nope", "c"),
            Err(StoreError::RemoteNotFound(n)) if n == "nope"
        ));
        assert!(matches!(
            remotes.rename("a", "b"),
            Err(StoreError::RemoteExists(n)) if n == "b"
        ));
        assert!(matches!(
            remotes.rename("a", "a"),
            Err(StoreError::RemoteExists(n)) if n == "a"
        ));
        for bad in ["", "-x", "a b"] {
            assert!(
                matches!(remotes.rename("a", bad), Err(StoreError::RemoteName(n)) if n == bad),
                "{bad:?}"
            );
        }
        assert_eq!(remotes.list().unwrap().len(), 2);
    }

    /// A push into a working tree repository lands under `refs/gage/`
    /// with no hooks on the receiving side, and a guest open of that
    /// repository reads the object.
    #[test]
    fn a_push_into_a_working_tree_is_read_by_a_guest_open() {
        use crate::note::{NoteInput, NoteStore, NoteValue};
        let dir = tempfile::tempdir().unwrap();
        let (source, _fsck) = open_store(&dir.path().join("source"));
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        run(git_in(
            &project,
            ["init", "--quiet", "--initial-branch=main"],
        ))
        .unwrap();
        let id = NoteStore::from(&source)
            .create(NoteInput {
                name: "n",
                value: NoteValue::Text("v".into()),
                author: "user:test",
                target: None,
                metadata: None,
                work_id: None,
                key: None,
            })
            .unwrap();
        let ref_name = format!("{OBJECT_REFS}{id}");
        let remotes = RemoteStore::from(&source);
        let url = Repository::from_url(project.to_str().unwrap()).unwrap();
        let set = PushSet {
            send: vec![ref_name.clone()],
            ..PushSet::default()
        };
        let digest = remotes.approval_digest(&set.names()).unwrap();
        assert!(remotes.push(&url, &set, &digest).unwrap().success());

        let guest = Store::open_with_cache_root(&project, &dir.path().join("cache")).unwrap();
        assert!(!guest.is_owned());
        assert_eq!(guest.path(), project.join(".git"));
        assert_eq!(NoteStore::from(&guest).get(&id).unwrap().name, "n");
    }

    #[test]
    fn push_sends_approved_refs_and_ls_remote_reads_them_back() {
        use crate::note::{NoteInput, NoteStore, NoteValue};
        let dir = tempfile::tempdir().unwrap();
        let (source, _fsck) = open_store(&dir.path().join("source"));
        let (target, _fsck2) = open_store(&dir.path().join("target"));
        let remotes = RemoteStore::from(&source);
        remotes
            .add("share", target.path().to_str().unwrap(), None)
            .unwrap();
        let id = NoteStore::from(&source)
            .create(NoteInput {
                name: "comment",
                value: NoteValue::Text("v".into()),
                author: "user:test",
                target: None,
                metadata: None,
                work_id: None,
                key: None,
            })
            .unwrap();
        let ref_name = format!("{OBJECT_REFS}{id}");
        let tip = source.rev_parse(&ref_name).unwrap().unwrap();
        let share = remotes.resolve("share").unwrap();
        assert!(share.is_remote());
        assert!(remotes.ls_remote(&share).unwrap().is_empty());

        // The hook rejects a digest for another set
        let wrong = remotes
            .approval_digest(&[ref_name.clone(), "refs/gage/1/tag/x".into()])
            .unwrap();
        let set = PushSet {
            send: vec![ref_name.clone()],
            ..PushSet::default()
        };
        let status = remotes.push(&share, &set, &wrong).unwrap();
        assert!(!status.success());

        let digest = remotes.approval_digest(&set.names()).unwrap();
        let status = remotes.push(&share, &set, &digest).unwrap();
        assert!(status.success());
        assert_eq!(
            remotes.ls_remote(&share).unwrap(),
            BTreeMap::from([(ref_name.clone(), tip.clone())])
        );
        assert_eq!(target.rev_parse(&ref_name).unwrap().unwrap(), tip);

        // The same push to the target's path, with no remote configured
        let url = remotes.resolve(target.path().to_str().unwrap()).unwrap();
        assert!(!url.is_remote());
        let second = NoteStore::from(&source)
            .create(NoteInput {
                name: "comment",
                value: NoteValue::Text("w".into()),
                author: "user:test",
                target: None,
                metadata: None,
                work_id: None,
                key: None,
            })
            .unwrap();
        let set = PushSet {
            send: vec![format!("{OBJECT_REFS}{second}")],
            ..PushSet::default()
        };
        let status = remotes.push(&url, &set, &wrong).unwrap();
        assert!(!status.success(), "a URL push still needs the digest");
        let digest = remotes.approval_digest(&set.names()).unwrap();
        let status = remotes.push(&url, &set, &digest).unwrap();
        assert!(status.success());
        assert_eq!(remotes.ls_remote(&url).unwrap().len(), 2);
        assert_eq!(remotes.list().unwrap().len(), 1, "no remote is added");
    }

    /// A note in `store`, returning its object ref name and tip.
    fn note_ref(store: &Store, text: &str) -> (String, String) {
        use crate::note::{NoteInput, NoteStore, NoteValue};
        let id = NoteStore::from(store)
            .create(NoteInput {
                name: "comment",
                value: NoteValue::Text(text.into()),
                author: "user:test",
                target: None,
                metadata: None,
                work_id: None,
                key: None,
            })
            .unwrap();
        let ref_name = format!("{OBJECT_REFS}{id}");
        let tip = store.rev_parse(&ref_name).unwrap().unwrap();
        (ref_name, tip)
    }

    /// A parentless commit of an empty tree in the repository at
    /// `path`: a commit unrelated to any object.
    fn unrelated_commit(path: &Path) -> String {
        let tree = run(git_in(path, ["mktree"])).unwrap();
        run(git_in(path, ["commit-tree", tree.trim(), "-m", "x"]))
            .unwrap()
            .trim()
            .to_string()
    }

    /// A tombstone retracts the live commit a remote holds. The push
    /// replaces that commit under a lease on it, and a remote that
    /// moved to another commit since refuses the ref.
    #[test]
    fn a_leased_replacement_needs_the_remote_at_the_expected_commit() {
        use crate::note::NoteStore;
        let dir = tempfile::tempdir().unwrap();
        let (source, _fsck) = open_store(&dir.path().join("source"));
        let target = dir.path().join("target.git");
        run(git_in(dir.path(), ["init", "--bare", "-q", "target.git"])).unwrap();
        let remotes = RemoteStore::from(&source);
        let repository = remotes.resolve(target.to_str().unwrap()).unwrap();
        let (ref_name, live) = note_ref(&source, "v");
        let sent = PushSet {
            send: vec![ref_name.clone()],
            ..PushSet::default()
        };
        let digest = remotes.approval_digest(&sent.names()).unwrap();
        assert!(remotes.push(&repository, &sent, &digest).unwrap().success());

        NoteStore::from(&source)
            .delete(ref_name.strip_prefix(OBJECT_REFS).unwrap())
            .unwrap();
        let tombstone = source.rev_parse(&ref_name).unwrap().unwrap();
        assert_eq!(
            remotes.retraction(&tombstone, &live).unwrap(),
            Retraction::Verified
        );
        assert_eq!(
            remotes.retraction(&tombstone, &"0".repeat(40)).unwrap(),
            Retraction::Unverified
        );
        assert_eq!(
            remotes.retraction(&live, &tombstone).unwrap(),
            Retraction::No
        );
        let replace = |expect: &str| {
            let set = PushSet {
                replace: vec![LeasedRef {
                    name: ref_name.clone(),
                    expect: expect.to_string(),
                }],
                ..PushSet::default()
            };
            let digest = remotes.approval_digest(&set.names()).unwrap();
            remotes.push(&repository, &set, &digest).unwrap().success()
        };

        let moved = unrelated_commit(&target);
        run(git_in(&target, ["update-ref", &ref_name, &moved])).unwrap();
        assert!(!replace(&live), "the remote no longer holds the commit");
        assert_eq!(remotes.ls_remote(&repository).unwrap()[&ref_name], moved);

        run(git_in(&target, ["update-ref", &ref_name, &live])).unwrap();
        assert!(replace(&live));
        assert_eq!(
            remotes.ls_remote(&repository).unwrap()[&ref_name],
            tombstone
        );
    }

    #[test]
    fn diff_remote_classifies_every_ref() {
        use crate::note::{NoteEdit, NoteStore, NoteValue};
        let dir = tempfile::tempdir().unwrap();
        let (source, _fsck) = open_store(&dir.path().join("source"));
        let target = dir.path().join("target.git");
        run(git_in(dir.path(), ["init", "--bare", "-q", "target.git"])).unwrap();
        let remotes = RemoteStore::from(&source);
        let repository = remotes.resolve(target.to_str().unwrap()).unwrap();

        let (same, _) = note_ref(&source, "same");
        let (update, _) = note_ref(&source, "update");
        let (diverged, _) = note_ref(&source, "diverged");
        let set = PushSet {
            send: vec![same.clone(), update.clone(), diverged.clone()],
            ..PushSet::default()
        };
        let digest = remotes.approval_digest(&set.names()).unwrap();
        assert!(remotes.push(&repository, &set, &digest).unwrap().success());

        // The remote takes a later edit and the store goes back to the
        // commit before it, still holding the later one
        let (behind, earlier) = note_ref(&source, "behind");
        NoteStore::from(&source)
            .edit(
                behind.strip_prefix(OBJECT_REFS).unwrap(),
                NoteEdit {
                    name: None,
                    value: Some(NoteValue::Text("later".into())),
                    target: None,
                },
            )
            .unwrap();
        let set = PushSet {
            send: vec![behind.clone()],
            ..PushSet::default()
        };
        let digest = remotes.approval_digest(&set.names()).unwrap();
        assert!(remotes.push(&repository, &set, &digest).unwrap().success());
        run(git_in(source.path(), ["update-ref", &behind, &earlier])).unwrap();

        let (new, _) = note_ref(&source, "new");
        NoteStore::from(&source)
            .edit(
                update.strip_prefix(OBJECT_REFS).unwrap(),
                NoteEdit {
                    name: None,
                    value: Some(NoteValue::Text("edited".into())),
                    target: None,
                },
            )
            .unwrap();
        let unrelated = unrelated_commit(&target);
        run(git_in(&target, ["update-ref", &diverged, &unrelated])).unwrap();
        let remote_only = format!("{OBJECT_REFS}remoteonly");
        run(git_in(&target, ["update-ref", &remote_only, &unrelated])).unwrap();
        let key_only = format!("{}note/k", crate::refs::KEY_REFS);
        run(git_in(&target, ["update-ref", &key_only, &unrelated])).unwrap();

        let diff = remotes.diff_remote(&repository).unwrap();
        assert_eq!(
            diff,
            RemoteDiff {
                new: vec![new],
                update: vec![update],
                behind: vec![behind],
                diverged: vec![diverged],
                remote_only: vec![remote_only],
                same: 1,
                withheld: 0,
            }
        );
    }

    #[test]
    fn push_forces_and_deletes_on_a_plain_repository() {
        let dir = tempfile::tempdir().unwrap();
        let (source, _fsck) = open_store(&dir.path().join("source"));
        let target = dir.path().join("target.git");
        run(git_in(dir.path(), ["init", "--bare", "-q", "target.git"])).unwrap();
        let remotes = RemoteStore::from(&source);
        let repository = remotes.resolve(target.to_str().unwrap()).unwrap();
        let (ref_name, tip) = note_ref(&source, "v");
        let unrelated = unrelated_commit(&target);
        run(git_in(&target, ["update-ref", &ref_name, &unrelated])).unwrap();
        let extra = format!("{OBJECT_REFS}extra");
        run(git_in(&target, ["update-ref", &extra, &unrelated])).unwrap();

        let plain = PushSet {
            send: vec![ref_name.clone()],
            ..PushSet::default()
        };
        let digest = remotes.approval_digest(&plain.names()).unwrap();
        let status = remotes.push(&repository, &plain, &digest).unwrap();
        assert!(!status.success(), "a divergent ref is not a fast-forward");

        let set = PushSet {
            force: vec![ref_name.clone()],
            delete: vec![extra.clone()],
            ..PushSet::default()
        };
        assert_eq!(set.len(), 2);
        let wrong = remotes.approval_digest(&set.force).unwrap();
        let status = remotes.push(&repository, &set, &wrong).unwrap();
        assert!(!status.success(), "the digest covers deleted names too");
        let digest = remotes.approval_digest(&set.names()).unwrap();
        let status = remotes.push(&repository, &set, &digest).unwrap();
        assert!(status.success());
        assert_eq!(
            remotes.ls_remote(&repository).unwrap(),
            BTreeMap::from([(ref_name, tip)])
        );
        assert_eq!(remotes.diff_remote(&repository).unwrap().same, 1);
    }

    #[test]
    fn gage_store_target_rejects_force_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let (source, _fsck) = open_store(&dir.path().join("source"));
        let (target, _fsck2) = open_store(&dir.path().join("target"));
        let remotes = RemoteStore::from(&source);
        remotes
            .add(
                "offsite",
                target.path().to_str().unwrap(),
                Some(RemoteRole::Backup),
            )
            .unwrap();
        let repository = remotes.resolve("offsite").unwrap();
        let (ref_name, _) = note_ref(&source, "v");
        let (other_ref, _) = note_ref(&source, "w");
        let set = PushSet {
            send: vec![ref_name.clone(), other_ref.clone()],
            ..PushSet::default()
        };
        assert!(remotes.push(&repository, &set, "").unwrap().success());
        let unrelated = unrelated_commit(target.path());
        run(git_in(target.path(), ["update-ref", &ref_name, &unrelated])).unwrap();

        let force = PushSet {
            force: vec![ref_name.clone()],
            ..PushSet::default()
        };
        let status = remotes.push(&repository, &force, "").unwrap();
        assert!(
            !status.success(),
            "the update hook refuses a non-fast-forward"
        );
        let delete = PushSet {
            delete: vec![other_ref.clone()],
            ..PushSet::default()
        };
        let status = remotes.push(&repository, &delete, "").unwrap();
        assert!(!status.success(), "the update hook refuses a deletion");
        let on_remote = remotes.ls_remote(&repository).unwrap();
        assert_eq!(on_remote[&ref_name], unrelated);
        assert!(on_remote.contains_key(&other_ref));
    }

    #[test]
    fn url_repository_redacts_the_userinfo_and_names_a_valid_transient_prefix() {
        let url = Repository::from_url("https://me:s3cret@host/x.git").unwrap();
        assert_eq!(url.spec(), "https://me:s3cret@host/x.git");
        assert_eq!(url.name(), "https://host/x.git");
        assert!(!url.is_remote());
        let source = FetchSource::from(url);
        assert!(source.is_transient());
        for (with_userinfo, redacted) in [
            (
                "https://ghp_t0ken@github.com/o/x.git",
                "https://github.com/o/x.git",
            ),
            ("https://me@host/x.git", "https://host/x.git"),
            ("https://me:s3cret@host", "https://host"),
            ("ssh://git@host:22/x.git", "ssh://host:22/x.git"),
            ("git@host:x.git", "host:x.git"),
            ("me:s3cret@host:x.git", "host:x.git"),
        ] {
            assert_eq!(
                Repository::from_url(with_userinfo).unwrap().name(),
                redacted
            );
        }
        for plain in [
            "/srv/x.git",
            "/srv/me@host/x.git",
            "https://host/x.git",
            "https://host/me@x.git",
            "https://host",
        ] {
            assert_eq!(Repository::from_url(plain).unwrap().name(), plain);
        }
        assert_ne!(
            FetchSource::from(Repository::from_url("/x").unwrap()).tracking(),
            FetchSource::from(Repository::from_url("/x").unwrap()).tracking()
        );
        let dir = tempfile::tempdir().unwrap();
        let ref_name = format!("{}object/x", source.tracking());
        run(git_in(dir.path(), ["check-ref-format", &ref_name])).unwrap();

        let remote = FetchSource::from(Repository::from_remote("share"));
        assert_eq!(remote.repository().spec(), "share");
        assert_eq!(remote.repository().name(), "share");
        assert!(remote.repository().is_remote());
        assert_eq!(remote.tracking(), "refs/remotes/share/gage/1/");
        assert!(!remote.is_transient());
    }

    #[test]
    fn path_repository_is_absolute_against_the_working_directory() {
        let cwd = std::env::current_dir().unwrap();
        for (relative, expected) in [
            (".", cwd.clone()),
            ("./x", cwd.join("x")),
            ("x/y", cwd.join("x/y")),
            ("../x", cwd.join("../x")),
            ("./host:x", cwd.join("host:x")),
        ] {
            let repository = Repository::from_url(relative).unwrap();
            assert_eq!(repository.spec(), expected.to_str().unwrap(), "{relative}");
            assert_eq!(repository.name(), expected.to_str().unwrap(), "{relative}");
            assert!(!repository.is_remote());
        }
        for url in [
            "/srv/x.git",
            "https://host/x.git",
            "file:///srv/x.git",
            "git@host:x.git",
            "host:x",
            "hg::https://host/x",
        ] {
            assert_eq!(Repository::from_url(url).unwrap().spec(), url);
        }
        let err = Repository::from_url("").unwrap_err();
        assert!(
            matches!(&err, StoreError::RepositoryPath { path, .. } if path.is_empty()),
            "{err}"
        );
    }

    /// The path the user typed names a directory under the working
    /// directory, not under the store. Before the fix, `.` resolved to
    /// the store itself and a push reported every ref up to date.
    #[test]
    fn relative_path_names_the_working_directory_repository_not_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let (source, _fsck) = open_store(&dir.path().join("source"));
        run(git_in(dir.path(), ["init", "--bare", "-q", "target.git"])).unwrap();
        let target = dir.path().join("target.git");
        let relative = relative_from_cwd(&target);
        assert!(relative.is_relative(), "{}", relative.display());
        let remotes = RemoteStore::from(&source);
        let (ref_name, tip) = note_ref(&source, "v");

        let repository = remotes.resolve(relative.to_str().unwrap()).unwrap();
        assert!(Path::new(repository.spec()).is_absolute());
        assert_eq!(canonical(repository.spec()), canonical(&target));
        assert!(remotes.ls_remote(&repository).unwrap().is_empty());
        let set = PushSet {
            send: vec![ref_name.clone()],
            ..PushSet::default()
        };
        let digest = remotes.approval_digest(&set.names()).unwrap();
        assert!(remotes.push(&repository, &set, &digest).unwrap().success());
        assert_eq!(
            remotes.ls_remote(&repository).unwrap(),
            BTreeMap::from([(ref_name.clone(), tip.clone())])
        );
        assert_eq!(
            run(git_in(&target, ["rev-parse", &ref_name]))
                .unwrap()
                .trim(),
            tip
        );

        let added = remotes
            .add("proj", relative.to_str().unwrap(), None)
            .unwrap();
        assert!(Path::new(&added.url).is_absolute());
        assert_eq!(canonical(&added.url), canonical(&target));
        assert_eq!(remotes.list().unwrap()[0].url, added.url);
        let named = remotes.resolve("proj").unwrap();
        assert!(named.is_remote());
        assert_eq!(
            remotes.ls_remote(&named).unwrap(),
            BTreeMap::from([(ref_name, tip)])
        );
    }

    fn canonical(path: impl AsRef<Path>) -> PathBuf {
        std::fs::canonicalize(path).unwrap()
    }

    /// `target` as a path relative to the working directory: one `..`
    /// per working-directory component, then `target` without its
    /// root. `current_dir` is the physical path, so each `..` steps to
    /// the directory the next component was joined to.
    fn relative_from_cwd(target: &Path) -> PathBuf {
        let cwd = std::env::current_dir().unwrap();
        let mut relative = PathBuf::new();
        for _ in cwd
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
        {
            relative.push("..");
        }
        for component in target.components() {
            if let Component::Normal(part) = component {
                relative.push(part);
            }
        }
        relative
    }

    #[test]
    fn parses_remote_config_with_dotted_names() {
        let output = "remote.a.b.url /x.git\nremote.a.b.gage-backup true\n\
                      remote.a.b.gage-push work\nremote.a.b.gage-push 7zzz\n\
                      remote.c.url /y.git\nremote.c.gage-fetch theirs\n\
                      remote.d.url /z.git\nremote.d.gage-mirror true\n\
                      remote.e.url /w.git\nremote.e.gage-backup false\n";
        assert_eq!(
            parse_remote_config(output).unwrap(),
            [
                Remote {
                    name: "a.b".into(),
                    url: "/x.git".into(),
                    role: Some(RemoteRole::Backup),
                    push: vec!["work".into(), "7zzz".into()],
                    fetch: vec![],
                },
                Remote {
                    name: "c".into(),
                    url: "/y.git".into(),
                    role: None,
                    push: vec![],
                    fetch: vec!["theirs".into()],
                },
                Remote {
                    name: "d".into(),
                    url: "/z.git".into(),
                    role: Some(RemoteRole::Mirror),
                    push: vec![],
                    fetch: vec![],
                },
                Remote {
                    name: "e".into(),
                    url: "/w.git".into(),
                    role: None,
                    push: vec![],
                    fetch: vec![],
                },
            ]
        );

        let both = "remote.x.y.gage-mirror true\nremote.x.y.gage-backup true\n";
        assert!(matches!(
            parse_remote_config(both),
            Err(StoreError::RemoteRoles(n)) if n == "x.y"
        ));
    }
}
