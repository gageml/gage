//! [`StoreError`] and its formatters.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::process::ExitStatus;

use gage_core::style::IdHighlighter;

use crate::index::IdMatch;
use crate::remote::RemoteRole;

#[derive(Debug)]
pub enum StoreError {
    /// No repository at the path
    NotFound(PathBuf),
    /// The repository has a working tree or refs outside `refs/gage/`
    /// and cannot become a Gage store
    ForeignRepository(PathBuf),
    /// The store's `gage.version` is not the one this build supports
    VersionMismatch { found: u32, supported: u32 },
    /// The repository uses an object format the writer does not produce
    UnsupportedObjectFormat(String),
    /// The `git` binary could not be started
    Spawn(io::Error),
    /// A file could not be written into the store
    Write { path: PathBuf, source: io::Error },
    /// Content supplied by the caller could not be read
    ReadContent(io::Error),
    /// `git` ran and exited with a failure status
    Git { status: ExitStatus, stderr: String },
    /// `git` output did not have the expected shape
    Parse(String),
    /// An object name did not resolve in the repository
    MissingObject(String),
    /// A Gage URL has no scheme or a malformed one
    BadUrl(String),
    /// A repository path could not be made absolute against the
    /// working directory
    RepositoryPath { path: String, source: io::Error },
    /// A line selection fragment does not follow the grammar
    BadLineSelection(String),
    /// A target URL is well-formed but not allowed here, e.g. a
    /// fragment on a scheme that defines none
    BadTarget(String),
    /// A target URL names an object that does not exist
    TargetNotFound(String),
    /// No object matched the given id or prefix
    ObjectNotFound(String),
    /// More than one object matched the given prefix; the candidates
    /// are what the prefix could name
    AmbiguousId(String, Vec<IdMatch>),
    /// Operation refused because the object's current commit is a tombstone
    ObjectDeleted(String),
    /// Resurrection refused because the object's current commit is live
    ObjectLive(String),
    /// Creation refused because the object's ref already exists
    ObjectExists(String),
    /// A tree entry name or session file path failed validation
    InvalidPath { path: String, reason: String },
    /// The object exists but is not of the type the operation requires
    WrongType {
        id: String,
        expected: String,
        actual: String,
    },
    /// The object's `type` version is newer than the one this build reads
    ObjectVersion {
        id: String,
        object_type: String,
        found: u32,
        supported: u32,
    },
    /// No session in the dataset matched the given id
    SessionNotFound(String),
    /// The object index could not be opened, written, or queried
    Index(String),
    /// A session's content exceeds the configured maximum storage size
    SessionTooLarge { size: u64, max: u64 },
    /// Issue input the store cannot record: an empty title, a closing
    /// reason on a non-closing change, an empty comment
    IssueInput(String),
    /// A status change to the status the issue already has
    IssueStatusUnchanged { id: String, status: String },
    /// Attachment input the store cannot record: an empty or malformed
    /// name, a root that is not a directory, a malformed glob
    AttachmentInput(String),
    /// A file under an attachment root could not be read or listed
    Read { path: PathBuf, source: io::Error },
    /// A tag name git's ref rules reject
    TagName(String),
    /// A key git's ref rules or the lowercase rule reject
    KeyName(String),
    /// A live object other than the one being written carries the key
    KeyTaken { key: String, id: String },
    /// A tag with the name exists and names the given object
    TagExists { name: String, id: String },
    /// No tag has the given name
    TagNotFound(String),
    /// A remote name git's remote rules reject
    RemoteName(String),
    /// A remote with the name exists
    RemoteExists(String),
    /// No remote has the given name
    RemoteNotFound(String),
    /// A default object of a remote that is empty or holds whitespace
    RemoteObject(String),
    /// A remote whose config records a role this build does not know:
    /// the remote and the role
    RemoteRole { name: String, role: String },
    /// A role for a remote that records default objects: `push` and
    /// `fetch` say which directions record one
    RemoteRoleDefaults {
        name: String,
        role: RemoteRole,
        push: bool,
        fetch: bool,
    },
    /// Default objects of `direction`, "push" or "fetch", for a remote
    /// that has a role
    RemoteDefaultRole {
        name: String,
        role: RemoteRole,
        direction: &'static str,
    },
    /// A remote whose tracking refs hold no object: nothing was
    /// fetched from it
    RemoteNotFetched(String),
    /// A write to a store opened on the tracking refs of the named
    /// remote, which are read and never written
    StoredRemoteWrite(String),
    /// An object that is not sent to another repository: its links
    /// reach a session the store holds only as fetched from a remote
    Withheld(String),
    /// A listing pattern the glob syntax rejects
    ListPattern(String),
    /// No namespace, reference, tree, or file at the path, and no
    /// match for the pattern
    PathNotFound(String),
    /// A pattern matched more than one path where one is required
    PathAmbiguous { pattern: String, count: usize },
    /// A share filter spec entry the grammar rejects: the entry and
    /// the reason
    FilterSpec(String),
    /// A session a share refuses: its publish did not apply a filter
    /// the share requires at an accepted version
    ShareMembership { session: String, reason: String },
    /// An object was to be created and no site is named
    SiteUnnamed,
    /// A site name an object cannot record: the name and the reason
    SiteName { name: String, reason: String },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::NotFound(path) => {
                write!(f, "no Gage store at {} (run `gage init`)", path.display())
            }
            StoreError::ForeignRepository(path) => {
                write!(
                    f,
                    "repository at {} has a working tree or refs outside refs/gage/ and cannot become a Gage store; a Gage store is a bare repository Gage creates",
                    path.display()
                )
            }
            StoreError::VersionMismatch { found, supported } if found > supported => {
                write!(
                    f,
                    "store version {found} is newer than the supported version {supported}; upgrade gage"
                )
            }
            StoreError::VersionMismatch { found, supported } => {
                write!(
                    f,
                    "store version {found} is older than the supported version {supported}; no migration is available"
                )
            }
            StoreError::UnsupportedObjectFormat(format) => {
                write!(
                    f,
                    "store object format {format} is not supported; only sha1 is"
                )
            }
            StoreError::Spawn(e) => write!(f, "failed to run git: {e}"),
            StoreError::Write { path, source } => {
                write!(f, "failed to write {}: {source}", path.display())
            }
            StoreError::ReadContent(e) => write!(f, "failed to read content: {e}"),
            StoreError::Git { status, stderr } => write!(f, "git {status}: {stderr}"),
            StoreError::Parse(what) => write!(f, "unexpected git output: {what}"),
            StoreError::MissingObject(name) => write!(f, "no such object: {name}"),
            StoreError::BadUrl(u) => write!(f, "not a Gage URL (scheme:body): {u}"),
            StoreError::RepositoryPath { path, source } => {
                write!(f, "repository path {path:?}: {source}")
            }
            StoreError::BadLineSelection(sel) => {
                write!(f, "invalid line selection: {sel}")
            }
            StoreError::BadTarget(t) => write!(f, "invalid target: {t}"),
            StoreError::TargetNotFound(t) => write!(f, "target not found: {t}"),
            StoreError::ObjectNotFound(id) => write!(f, "object not found: {id}"),
            StoreError::AmbiguousId(prefix, candidates) => {
                write!(
                    f,
                    "ambiguous id prefix {prefix}: matches {} objects:",
                    candidates.len()
                )?;
                let ids = candidates.iter().map(|c| c.id.clone()).collect();
                let highlighter = IdHighlighter::new(ids).for_stderr();
                for c in candidates {
                    let type_name = c
                        .object_type
                        .strip_prefix("gage::")
                        .unwrap_or(&c.object_type);
                    let state = if c.deleted { " (deleted)" } else { "" };
                    let id = highlighter.short_unique(&c.id);
                    write!(f, "\n  {type_name} {id}{state}")?;
                }
                Ok(())
            }
            StoreError::ObjectDeleted(id) => write!(f, "object is deleted: {id}"),
            StoreError::ObjectLive(id) => write!(f, "object is not deleted: {id}"),
            StoreError::ObjectExists(id) => write!(f, "object already exists: {id}"),
            StoreError::InvalidPath { path, reason } => {
                write!(f, "invalid path {path:?}: {reason}")
            }
            StoreError::WrongType {
                id,
                expected,
                actual,
            } => write!(f, "{id} is a {actual}, not a {expected}"),
            StoreError::ObjectVersion {
                id,
                object_type,
                found,
                supported,
            } => {
                let type_name = object_type.strip_prefix("gage::").unwrap_or(object_type);
                write!(
                    f,
                    "{id} is a {type_name} at version {found}; this build reads version \
                     {supported} (upgrade gage)"
                )
            }
            StoreError::SessionNotFound(s) => write!(f, "session not found: {s}"),
            StoreError::Index(what) => write!(f, "object index: {what}"),
            StoreError::SessionTooLarge { size, max } => write!(
                f,
                "session content reached {size} bytes, over the {max}-byte limit \
                 (raise it with --max-size)"
            ),
            StoreError::IssueInput(what) => write!(f, "invalid issue input: {what}"),
            StoreError::IssueStatusUnchanged { id, status } => {
                write!(f, "issue {id} is already {status}")
            }
            StoreError::AttachmentInput(what) => write!(f, "invalid attachment input: {what}"),
            StoreError::Read { path, source } => {
                write!(f, "failed to read {}: {source}", path.display())
            }
            StoreError::TagName(name) => write!(
                f,
                "invalid tag name {name:?}: a tag name follows git's ref rules \
                 (no spaces, '..', '~', '^', ':', '?', '*', '[', or '\\'; no \
                 leading '-' or '.'; no trailing '/', '.', or '.lock')"
            ),
            StoreError::KeyName(key) => write!(
                f,
                "invalid key {key:?}: a key is lowercase and follows git's ref \
                 rules (no spaces, '..', '~', '^', ':', '?', '*', '[', or '\\'; \
                 no leading '-' or '.'; no trailing '/', '.', or '.lock')"
            ),
            StoreError::KeyTaken { key, id } => {
                write!(f, "key {key:?} is carried by live object {id}")
            }
            StoreError::TagExists { name, id } => {
                write!(f, "tag {name} exists and names {id}")
            }
            StoreError::TagNotFound(name) => write!(f, "tag not found: {name}"),
            StoreError::RemoteName(name) => write!(
                f,
                "invalid remote name {name:?}: a remote name follows git's ref \
                 rules (no spaces, '..', '~', '^', ':', '?', '*', '[', or '\\'; \
                 no leading '-' or '.'; no trailing '/', '.', or '.lock')"
            ),
            StoreError::RemoteExists(name) => write!(f, "remote {name} exists"),
            StoreError::RemoteNotFound(name) => write!(f, "remote not found: {name}"),
            StoreError::RemoteNotFetched(name) => write!(
                f,
                "remote {name} has no fetched objects: run gage fetch {name}"
            ),
            StoreError::StoredRemoteWrite(name) => {
                write!(f, "objects fetched from remote {name} are read only")
            }
            StoreError::Withheld(id) => write!(
                f,
                "object {id} links a session fetched from a remote and is not sent"
            ),
            StoreError::RemoteObject(object) => write!(
                f,
                "invalid object {object:?}: an object is a tag, an ID, or an ID prefix"
            ),
            StoreError::RemoteRole { name, role } => write!(
                f,
                "remote {name} has the role {role:?}, which is not backup or mirror; set \
                 remote.{name}.gage-role in the store's Git config to one of them, or unset it"
            ),
            StoreError::RemoteRoleDefaults {
                name,
                role,
                push,
                fetch,
            } => {
                let (what, clear) = match (push, fetch) {
                    (true, true) => (
                        "push and fetch defaults",
                        "clear them first: gage remote edit {name} --no-push --no-fetch",
                    ),
                    (true, false) => (
                        "a push default",
                        "clear it first: gage remote edit {name} --no-push",
                    ),
                    (false, _) => (
                        "a fetch default",
                        "clear it first: gage remote edit {name} --no-fetch",
                    ),
                };
                write!(
                    f,
                    "remote {name} records {what}, which a {role} remote does not have; {}",
                    clear.replace("{name}", name)
                )
            }
            StoreError::RemoteDefaultRole {
                name,
                role,
                direction,
            } => write!(
                f,
                "remote {name} is a {role} remote, which records no {direction} default"
            ),
            StoreError::ListPattern(what) => write!(f, "invalid pattern: {what}"),
            StoreError::PathNotFound(path) => write!(f, "no such path: {path}"),
            StoreError::PathAmbiguous { pattern, count } => {
                write!(f, "{pattern} matches {count} paths; name one")
            }
            StoreError::FilterSpec(detail) => write!(
                f,
                "invalid filter spec {detail}; an entry is a filter name followed by \
                 optional version comparators separated by spaces"
            ),
            StoreError::ShareMembership { session, reason } => {
                write!(f, "session {session} cannot join share: {reason}")
            }
            StoreError::SiteUnnamed => write!(
                f,
                "config names no site, which every new object records; run `gage init` to \
                 name it, or set name under [site] with `gage config edit`"
            ),
            StoreError::SiteName { name, reason } => {
                write!(f, "site name {name:?} {reason}")
            }
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StoreError::Spawn(e) => Some(e),
            StoreError::Write { source, .. } => Some(source),
            StoreError::Read { source, .. } => Some(source),
            StoreError::ReadContent(e) => Some(e),
            StoreError::RepositoryPath { source, .. } => Some(source),
            StoreError::NotFound(_)
            | StoreError::ForeignRepository(_)
            | StoreError::VersionMismatch { .. }
            | StoreError::UnsupportedObjectFormat(_)
            | StoreError::Git { .. }
            | StoreError::Parse(_)
            | StoreError::MissingObject(_)
            | StoreError::BadUrl(_)
            | StoreError::BadLineSelection(_)
            | StoreError::BadTarget(_)
            | StoreError::TargetNotFound(_)
            | StoreError::ObjectNotFound(_)
            | StoreError::AmbiguousId(..)
            | StoreError::ObjectDeleted(_)
            | StoreError::ObjectLive(_)
            | StoreError::ObjectExists(_)
            | StoreError::InvalidPath { .. }
            | StoreError::WrongType { .. }
            | StoreError::ObjectVersion { .. }
            | StoreError::SessionNotFound(_)
            | StoreError::Index(_)
            | StoreError::SessionTooLarge { .. }
            | StoreError::IssueInput(_)
            | StoreError::IssueStatusUnchanged { .. }
            | StoreError::AttachmentInput(_)
            | StoreError::TagName(_)
            | StoreError::KeyName(_)
            | StoreError::KeyTaken { .. }
            | StoreError::TagExists { .. }
            | StoreError::TagNotFound(_)
            | StoreError::RemoteName(_)
            | StoreError::RemoteExists(_)
            | StoreError::RemoteNotFound(_)
            | StoreError::RemoteObject(_)
            | StoreError::RemoteRole { .. }
            | StoreError::RemoteRoleDefaults { .. }
            | StoreError::RemoteDefaultRole { .. }
            | StoreError::RemoteNotFetched(_)
            | StoreError::StoredRemoteWrite(_)
            | StoreError::Withheld(_)
            | StoreError::ListPattern(_)
            | StoreError::PathNotFound(_)
            | StoreError::PathAmbiguous { .. }
            | StoreError::FilterSpec(_)
            | StoreError::ShareMembership { .. }
            | StoreError::SiteUnnamed
            | StoreError::SiteName { .. } => None,
        }
    }
}
