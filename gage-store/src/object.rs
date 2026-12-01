//! The Gage object model: one tree grammar and one create, edit, and
//! delete path for every object type.
//!
//! An object is a commit under `refs/gage/<generation>/object/<id>`
//! (see [`crate::refs`]). Its tree
//! carries the marker files `type` (`gage::<name> <version>`), `id`,
//! `created`, `modified`, `site` (the name of the site that created the
//! object), and, on a tombstone, `deleted`; an edit adds
//! `first-parent` holding the previous version's SHA. Type-specific content
//! is `attrs.json`, blob-valued attribute files (`value.txt`), link
//! files (`*.link`, one commit SHA per line), and opaque subtrees
//! whose name ends in `.d` (`files.d/`). Gage schema walkers stop at
//! the root of a `.d` subtree; its interior is producer-owned. See
//! README: Appendix: Object tree layout.
//!
//! The rules that make a commit well formed live here and nowhere
//! else: the `first-parent` SHA is the first commit parent, every SHA in
//! every link file is a commit parent, a tombstone is parentless and
//! carries only the markers, and an edit whose content matches the
//! current commit writes nothing. Type modules (`note`, `dataset`,
//! `session`) supply an [`ObjectTree`] and decode one; they do not
//! build tree entries.
//!
//! The Git primitives these operations compose from live in
//! [`crate::git`] and [`crate::writer`].

use std::collections::VecDeque;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use gage_core::datetime::now_ms;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value as JsonValue};

use crate::git::{EntryKind, git_in, run};
use crate::index::IdMatch;
use crate::key::plan_key_ref;
pub(crate) use crate::refs::object_ref;
use crate::url;
use crate::writer::{TreeInput, commit_tree, mktree, write_blob};
use crate::{Store, StoreError, TagStore, attachment, dataset, issue, note, scan, session, share};

/// Size of the short-prefix set; see [`Store::resolve_in`].
pub const SHORT_PREFIX_SET_SIZE: usize = 10_000;

/// One ref under the object namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectRef {
    /// Full ref name, e.g. `refs/gage/1/object/<id>`.
    pub ref_name: String,
    pub id: String,
    /// SHA the ref points to.
    pub tip_sha: String,
}

/// The marker files of one commit. `type` and `id` are required; the
/// others are optional so a reader can classify a commit without
/// parsing its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectHeader {
    /// The `<name>` half of the `type` blob (`gage::note` etc.).
    pub object_type: String,
    /// The `<version>` half of the `type` blob (`1` etc.).
    pub version: String,
    /// Contents of the `id` blob.
    pub id: String,
    /// UNIX time millis from `created`, when present.
    pub created_ms: Option<i64>,
    /// UNIX time millis from `modified`, when present.
    pub modified_ms: Option<i64>,
    /// UNIX time millis from `deleted`, when present. Non-none marks a
    /// tombstone commit.
    pub deleted_ms: Option<i64>,
    /// SHA from the `first-parent` blob, when present. Absent for new
    /// objects and redactions.
    pub first_parent: Option<String>,
    /// Contents of the `site` blob: the name of the site that created
    /// the object. Absent on an object created before sites were
    /// recorded, and on one a build that does not know the marker
    /// deleted or replaced.
    pub site: Option<String>,
}

impl ObjectHeader {
    pub fn is_tombstone(&self) -> bool {
        self.deleted_ms.is_some()
    }
}

/// The type-specific content of an object, independent of the type.
/// A type module builds one of these to write and decodes one when
/// reading.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObjectTree {
    /// Structured state, written to `attrs.json`. `None` when the type
    /// has no structured state.
    pub attrs: Option<JsonValue>,
    /// Blob-valued attribute files by file name (`value.txt`).
    pub blobs: BTreeMap<String, Vec<u8>>,
    /// Link files by file name (`target.link`), each listing commit
    /// SHAs in file order. Every SHA becomes a commit parent.
    pub links: BTreeMap<String, Vec<String>>,
    /// Opaque subtrees by directory name (`files`), each a tree SHA
    /// built ahead of time by the type module.
    pub subtrees: BTreeMap<String, String>,
}

/// One object at one commit: the markers, the content, and the raw
/// entry SHAs the content was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub commit_sha: String,
    pub header: ObjectHeader,
    pub tree: ObjectTree,
    /// Top-level tree entries by name, for reuse on edit and delete.
    entries: BTreeMap<String, TreeEntryRef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TreeEntryRef {
    mode: String,
    kind: String,
    sha: String,
}

/// Marker blob naming the previous version's commit, which the edit
/// commit lists as its first parent. Also the staging file name under
/// a scan directory, which apply reads as the commit to replace.
pub(crate) const FIRST_PARENT_FILE: &str = "first-parent";

/// Marker blob naming the site that created the object. It is
/// written at creation and every later commit of the object copies it,
/// so it says where the object was created wherever the object is
/// edited, merged, or held.
const SITE_FILE: &str = "site";

const MARKERS: [&str; 7] = [
    "type",
    "id",
    "created",
    "modified",
    "deleted",
    FIRST_PARENT_FILE,
    SITE_FILE,
];

/// Outcome of [`Store::edit`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EditOutcome {
    /// The candidate content matched the current commit; nothing was
    /// written.
    Unchanged,
    /// A child commit was written with the given SHA.
    Written(String),
}

impl Store {
    /// Resolve an object-ish to `(id, tip SHA)` across every object
    /// type. See [`Store::resolve_in`] for the scoping rule.
    pub fn resolve_id(&self, objectish: &str) -> Result<(String, String), StoreError> {
        let found = self.resolve_in(objectish, None)?;
        Ok((found.id, found.tip_sha))
    }

    /// Resolve an object-ish, live or tombstoned: a tag name matched
    /// exactly, else an id or unique prefix. A tag name that is also
    /// a valid prefix resolves as the tag. `object_type` scopes the
    /// prefix match only; a tag naming an object of another type is
    /// returned as is, for the caller's type check to report.
    ///
    /// A prefix is resolved preferring the
    /// short-prefix set: the [`SHORT_PREFIX_SET_SIZE`] most recently
    /// modified live objects, of `object_type` when given. A prefix
    /// that matches exactly one object in that set names it even when
    /// the prefix is ambiguous store-wide; one that matches several in
    /// the set is ambiguous; one that matches none falls back to the
    /// whole store, where it must be unique among objects of the type
    /// when the type has any match, else among all objects. Listings
    /// highlight the prefix unique within the same set, so a shown
    /// prefix resolves.
    pub fn resolve_in(
        &self,
        objectish: &str,
        object_type: Option<&str>,
    ) -> Result<IdMatch, StoreError> {
        if let Some(found) = TagStore::from(self).resolve(objectish)? {
            return Ok(found);
        }
        self.resolve_scoped(objectish, object_type, SHORT_PREFIX_SET_SIZE)
    }

    fn resolve_scoped(
        &self,
        id_or_prefix: &str,
        object_type: Option<&str>,
        set_size: usize,
    ) -> Result<IdMatch, StoreError> {
        if id_or_prefix.is_empty() {
            return Err(StoreError::ObjectNotFound(id_or_prefix.to_string()));
        }
        let all = self.index.ids_with_prefix(id_or_prefix)?;
        let recent: HashSet<String> = self
            .index
            .recent_ids(object_type, set_size)?
            .into_iter()
            .collect();
        let in_set: Vec<IdMatch> = all
            .iter()
            .filter(|m| recent.contains(&m.id))
            .cloned()
            .collect();
        match in_set.len() {
            1 => return Ok(in_set.into_iter().next().expect("len is 1")),
            0 => {}
            _ => return Err(StoreError::AmbiguousId(id_or_prefix.to_string(), in_set)),
        }
        let typed: Vec<IdMatch> = match object_type {
            Some(t) => all.iter().filter(|m| m.object_type == t).cloned().collect(),
            None => Vec::new(),
        };
        let mut global = if typed.is_empty() { all } else { typed };
        match global.len() {
            0 => Err(StoreError::ObjectNotFound(id_or_prefix.to_string())),
            1 => Ok(global.remove(0)),
            _ => Err(StoreError::AmbiguousId(id_or_prefix.to_string(), global)),
        }
    }

    /// Ids of the short-prefix set: the [`SHORT_PREFIX_SET_SIZE`] most
    /// recently modified live objects, of `object_type` when given.
    /// Listings compute their highlighted prefix over this set.
    pub fn short_prefix_ids(&self, object_type: Option<&str>) -> Result<Vec<String>, StoreError> {
        self.index.recent_ids(object_type, SHORT_PREFIX_SET_SIZE)
    }

    /// Read the object at `commit` (any commit-ish): markers,
    /// `attrs.json`, every blob attribute, every link file, and the
    /// SHA of every subtree. A missing `type` or `id` blob is a parse
    /// error.
    pub fn read_object(&self, commit: &str) -> Result<Object, StoreError> {
        let commit_sha = self
            .object_info(&format!("{commit}^{{commit}}"))?
            .ok_or_else(|| StoreError::MissingObject(commit.to_string()))?
            .sha;
        let entries = self.read_entries(&commit_sha)?;
        let header = self.header_from_entries(&commit_sha, &entries)?;

        let mut tree = ObjectTree::default();
        for (name, entry) in &entries {
            if MARKERS.contains(&name.as_str()) {
                continue;
            }
            match entry.kind.as_str() {
                "tree" => {
                    tree.subtrees.insert(name.clone(), entry.sha.clone());
                }
                "blob" if name == "attrs.json" => {
                    let bytes = self.read_blob_bytes(&entry.sha)?;
                    let value: JsonValue = serde_json::from_slice(&bytes).map_err(|e| {
                        StoreError::Parse(format!("attrs.json at {commit_sha}: {e}"))
                    })?;
                    tree.attrs = Some(value);
                }
                "blob" if name.ends_with(".link") => {
                    let bytes = self.read_blob_bytes(&entry.sha)?;
                    tree.links
                        .insert(name.clone(), parse_link(&bytes, name, &commit_sha)?);
                }
                "blob" => {
                    tree.blobs
                        .insert(name.clone(), self.read_blob_bytes(&entry.sha)?);
                }
                other => {
                    return Err(StoreError::Parse(format!(
                        "unexpected entry kind {other} for {name} at {commit_sha}"
                    )));
                }
            }
        }
        Ok(Object {
            commit_sha,
            header,
            tree,
            entries,
        })
    }

    /// Resolve `id_or_prefix` to its current commit, verified to be a
    /// live object of type `object_type`.
    pub(crate) fn resolve_typed(
        &self,
        id_or_prefix: &str,
        object_type: &str,
    ) -> Result<Object, StoreError> {
        let found = self.resolve_in(id_or_prefix, Some(object_type))?;
        let object = self.read_object(&found.tip_sha)?;
        require_type(&object, object_type)?;
        if object.header.is_tombstone() {
            return Err(StoreError::ObjectDeleted(found.id));
        }
        Ok(object)
    }

    /// Write a new object: a parentless commit (except for link
    /// parents) under the object's ref, which must not exist.
    /// Returns the commit SHA.
    pub(crate) fn create(
        &self,
        object_type: &str,
        version: &str,
        id: &str,
        tree: &ObjectTree,
        message: &str,
    ) -> Result<String, StoreError> {
        let site = self.site()?;
        let path = self.path();
        let now = now_ms();
        let type_sha = write_blob(path, format!("{object_type} {version}\n").as_bytes())?;
        let id_sha = write_blob(path, format!("{id}\n").as_bytes())?;
        let stamp_sha = write_blob(path, format!("{now}\n").as_bytes())?;
        let site_sha = write_blob(path, format!("{site}\n").as_bytes())?;

        let content = write_content(path, tree)?;
        let mut entries = content.entries;
        entries.insert("type".to_string(), blob_entry(&type_sha));
        entries.insert("id".to_string(), blob_entry(&id_sha));
        entries.insert("created".to_string(), blob_entry(&stamp_sha));
        entries.insert("modified".to_string(), blob_entry(&stamp_sha));
        entries.insert(SITE_FILE.to_string(), blob_entry(&site_sha));
        let tree_sha = mktree(path, &tree_lines(&entries))?;

        let key = plan_key_ref(self, None, object_type, id, Some(tree))?;
        let links = self.link_files_for_write(tree, &tree_sha)?;
        let parents = link_parents(None, &links);
        let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
        let commit_sha = commit_tree(path, &tree_sha, message, &parents)?;
        let object = Object {
            commit_sha: commit_sha.clone(),
            header: ObjectHeader {
                object_type: object_type.to_string(),
                version: version.to_string(),
                id: id.to_string(),
                created_ms: Some(now),
                modified_ms: Some(now),
                deleted_ms: None,
                first_parent: None,
                site: Some(site.to_string()),
            },
            tree: tree.clone(),
            entries,
        };
        self.record_write(&object, &links, "", key.as_ref())?;
        Ok(commit_sha)
    }

    /// Write a new version of `current` with `tree` as its content,
    /// and with the content of `current` that its type does not
    /// recognize; see [`keep_unrecognized`].
    /// The child commit carries `first-parent` (the current SHA, first
    /// commit parent), reuses `type`, `id`, and `created`, bumps
    /// `modified`, and lists every link SHA as a parent. Returns
    /// [`EditOutcome::Unchanged`] without writing when the content
    /// matches the current commit entry for entry.
    pub(crate) fn edit(
        &self,
        current: &Object,
        tree: &ObjectTree,
        message: &str,
    ) -> Result<EditOutcome, StoreError> {
        if current.header.is_tombstone() {
            return Err(StoreError::ObjectDeleted(current.header.id.clone()));
        }
        let tree = &keep_unrecognized(current, tree);
        let path = self.path();
        let content = write_content(path, tree)?;
        if content.shas == content_shas(&current.entries) {
            return Ok(EditOutcome::Unchanged);
        }

        let now = now_ms();
        let modified_sha = write_blob(path, format!("{now}\n").as_bytes())?;
        let parent_sha = write_blob(path, format!("{}\n", current.commit_sha).as_bytes())?;
        let version = current.header.version.clone();
        let mut entries = content.entries;
        entries.insert("type".to_string(), current.marker("type")?);
        entries.insert("id".to_string(), current.marker("id")?);
        entries.insert("created".to_string(), current.marker("created")?);
        entries.insert("modified".to_string(), blob_entry(&modified_sha));
        entries.insert(FIRST_PARENT_FILE.to_string(), blob_entry(&parent_sha));
        current.copy_site(&mut entries);
        let tree_sha = mktree(path, &tree_lines(&entries))?;

        let key = plan_key_ref(
            self,
            Some(current),
            &current.header.object_type,
            &current.header.id,
            Some(tree),
        )?;
        let links = self.link_files_for_write(tree, &tree_sha)?;
        let parents = link_parents(Some(&current.commit_sha), &links);
        let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
        let commit_sha = commit_tree(path, &tree_sha, message, &parents)?;
        let object = Object {
            commit_sha: commit_sha.clone(),
            header: ObjectHeader {
                version,
                modified_ms: Some(now),
                deleted_ms: None,
                first_parent: Some(current.commit_sha.clone()),
                ..current.header.clone()
            },
            tree: tree.clone(),
            entries,
        };
        self.record_write(&object, &links, &current.commit_sha, key.as_ref())?;
        Ok(EditOutcome::Written(commit_sha))
    }

    /// Write `tree` as a child commit of `onto`, the remote's commit of
    /// the same object, while the local ref holds `local_tip`: the
    /// rebase of local work onto what a remote has, after a fetch. The
    /// child carries `first-parent` = `onto` and `onto`'s identity
    /// markers. Content equal to `onto`'s moves the ref to `onto` and
    /// writes nothing. The ref write expects `local_tip`, so a
    /// concurrent local write fails rather than being overwritten.
    /// Returns the ref's new commit.
    pub(crate) fn edit_onto(
        &self,
        onto: &Object,
        tree: &ObjectTree,
        message: &str,
        local_tip: &str,
    ) -> Result<String, StoreError> {
        if onto.header.is_tombstone() {
            return Err(StoreError::ObjectDeleted(onto.header.id.clone()));
        }
        let path = self.path();
        let content = write_content(path, tree)?;
        if content.shas == content_shas(&onto.entries) {
            self.record_ref_move(onto, local_tip)?;
            return Ok(onto.commit_sha.clone());
        }
        let now = now_ms();
        let modified_sha = write_blob(path, format!("{now}\n").as_bytes())?;
        let parent_sha = write_blob(path, format!("{}\n", onto.commit_sha).as_bytes())?;
        let version = onto.header.version.clone();
        let mut entries = content.entries;
        entries.insert("type".to_string(), onto.marker("type")?);
        entries.insert("id".to_string(), onto.marker("id")?);
        entries.insert("created".to_string(), onto.marker("created")?);
        entries.insert("modified".to_string(), blob_entry(&modified_sha));
        entries.insert(FIRST_PARENT_FILE.to_string(), blob_entry(&parent_sha));
        onto.copy_site(&mut entries);
        let tree_sha = mktree(path, &tree_lines(&entries))?;
        let key = plan_key_ref(
            self,
            Some(onto),
            &onto.header.object_type,
            &onto.header.id,
            Some(tree),
        )?;
        let links = self.link_files_for_write(tree, &tree_sha)?;
        let parents = link_parents(Some(&onto.commit_sha), &links);
        let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
        let commit_sha = commit_tree(path, &tree_sha, message, &parents)?;
        let object = Object {
            commit_sha: commit_sha.clone(),
            header: ObjectHeader {
                version,
                modified_ms: Some(now),
                deleted_ms: None,
                first_parent: Some(onto.commit_sha.clone()),
                ..onto.header.clone()
            },
            tree: tree.clone(),
            entries,
        };
        self.record_write(&object, &links, local_tip, key.as_ref())?;
        Ok(commit_sha)
    }

    /// Point the object's ref at `object`, a commit already in the
    /// repository, while the ref holds `expected_tip` (empty for a ref
    /// that must not exist), and index it. The fetch path uses this for
    /// every outcome that takes a remote commit as is.
    pub(crate) fn record_ref_move(
        &self,
        object: &Object,
        expected_tip: &str,
    ) -> Result<(), StoreError> {
        let links = self.find_link_files(&object.commit_sha)?;
        // Key refs are derived from the merged objects afterwards, by
        // the fetch loop, so none is written here
        self.record_write(object, &links, expected_tip, None)?;
        // The merged commit may bring ancestors the index has not seen
        self.in_index_transaction(|| self.index_from(&object.commit_sha))
    }

    /// Delete the object `id_or_prefix` names, whatever its type, by
    /// writing a tombstone as [`Store::delete`] does. The object's
    /// content is read as the object model alone, so a type whose
    /// decoder rejects the content is still deletable. Nothing that
    /// links the object is edited: a dataset keeps naming the
    /// pre-tombstone commit, which stays readable. Returns the
    /// header as it was before the tombstone and the tombstone's SHA.
    pub fn delete_object(&self, id_or_prefix: &str) -> Result<(ObjectHeader, String), StoreError> {
        let (_, tip_sha) = self.resolve_id(id_or_prefix)?;
        let current = self.read_object(&tip_sha)?;
        let type_name = current
            .header
            .object_type
            .strip_prefix("gage::")
            .unwrap_or(&current.header.object_type)
            .to_string();
        let message = format!("{type_name} delete: {}", current.header.id);
        let sha = self.delete(&current, &message)?;
        Ok((current.header, sha))
    }

    /// Delete `current` by writing a parentless tombstone: `type`,
    /// `id`, `created`, `site`, and `modified` = `deleted` = now. Content,
    /// `first-parent`, and link files are dropped, so prior commits become
    /// unreachable from the ref. Returns the tombstone's SHA.
    pub(crate) fn delete(&self, current: &Object, message: &str) -> Result<String, StoreError> {
        if current.header.is_tombstone() {
            return Err(StoreError::ObjectDeleted(current.header.id.clone()));
        }
        let path = self.path();
        let now = now_ms();
        let stamp_sha = write_blob(path, format!("{now}\n").as_bytes())?;
        let mut entries = BTreeMap::new();
        entries.insert("type".to_string(), current.marker("type")?);
        entries.insert("id".to_string(), current.marker("id")?);
        entries.insert("created".to_string(), current.marker("created")?);
        entries.insert("modified".to_string(), blob_entry(&stamp_sha));
        entries.insert("deleted".to_string(), blob_entry(&stamp_sha));
        current.copy_site(&mut entries);
        let tree_sha = mktree(path, &tree_lines(&entries))?;
        let key = plan_key_ref(
            self,
            Some(current),
            &current.header.object_type,
            &current.header.id,
            None,
        )?;
        let commit_sha = commit_tree(path, &tree_sha, message, &[])?;
        let object = Object {
            commit_sha: commit_sha.clone(),
            header: ObjectHeader {
                modified_ms: Some(now),
                deleted_ms: Some(now),
                first_parent: None,
                ..current.header.clone()
            },
            tree: ObjectTree::default(),
            entries,
        };
        self.record_write(&object, &[], &current.commit_sha, key.as_ref())?;
        self.deleted.set(true);
        Ok(commit_sha)
    }

    /// Supersede the tombstone `current` with a parentless live commit
    /// carrying `tree` as its content. `type`, `id`, and `created` are
    /// the tombstone's entries, so the object keeps its identity;
    /// `modified` is now; `deleted` and `first-parent` are absent. Prior
    /// content is not restored. Applies to objects whose id is derived
    /// from external inputs, where re-adding the same input after a
    /// delete names the same object. Returns the new commit's SHA.
    pub(crate) fn resurrect(
        &self,
        current: &Object,
        tree: &ObjectTree,
        message: &str,
    ) -> Result<String, StoreError> {
        if !current.header.is_tombstone() {
            return Err(StoreError::ObjectLive(current.header.id.clone()));
        }
        // A tombstone carries no key, so the live commit claims it as
        // a create does
        self.supersede(current, None, tree, message)
    }

    /// Replace the live commit `current` with a live commit carrying
    /// `tree` that does not descend from it: no `first-parent`, and
    /// link SHAs as the only commit parents. `type`, `id`, and
    /// `created` are `current`'s entries, so the object keeps its
    /// identity. The replaced commit and the content only it reaches
    /// are no longer reachable from the object's ref, which is what
    /// retracting published content requires. Returns the new commit's
    /// SHA.
    pub(crate) fn replace(
        &self,
        current: &Object,
        tree: &ObjectTree,
        message: &str,
    ) -> Result<String, StoreError> {
        if current.header.is_tombstone() {
            return Err(StoreError::ObjectDeleted(current.header.id.clone()));
        }
        self.supersede(current, Some(current), tree, message)
    }

    /// Write a live commit over `current` that keeps its identity
    /// entries and has no `first-parent`. `keyed` is the commit whose
    /// key the write carries over, none when `current` holds no key.
    fn supersede(
        &self,
        current: &Object,
        keyed: Option<&Object>,
        tree: &ObjectTree,
        message: &str,
    ) -> Result<String, StoreError> {
        let path = self.path();
        let now = now_ms();
        let modified_sha = write_blob(path, format!("{now}\n").as_bytes())?;
        let content = write_content(path, tree)?;
        let mut entries = content.entries;
        entries.insert("type".to_string(), current.marker("type")?);
        entries.insert("id".to_string(), current.marker("id")?);
        entries.insert("created".to_string(), current.marker("created")?);
        entries.insert("modified".to_string(), blob_entry(&modified_sha));
        current.copy_site(&mut entries);
        let tree_sha = mktree(path, &tree_lines(&entries))?;

        let key = plan_key_ref(
            self,
            keyed,
            &current.header.object_type,
            &current.header.id,
            Some(tree),
        )?;
        let links = self.link_files_for_write(tree, &tree_sha)?;
        let parents = link_parents(None, &links);
        let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
        let commit_sha = commit_tree(path, &tree_sha, message, &parents)?;
        let object = Object {
            commit_sha: commit_sha.clone(),
            header: ObjectHeader {
                modified_ms: Some(now),
                deleted_ms: None,
                first_parent: None,
                ..current.header.clone()
            },
            tree: tree.clone(),
            entries,
        };
        self.record_write(&object, &links, &current.commit_sha, key.as_ref())?;
        Ok(commit_sha)
    }

    /// The objects reachable from `ids` through link files, each once,
    /// in discovery order: the named objects first, then everything
    /// their tips link, transitively. A link names a commit, and the
    /// object it belongs to is taken from that commit's `id`; the
    /// result carries the object's current tip, which may be newer
    /// than the linked commit. A tombstoned object has no links.
    pub fn link_closure(&self, ids: &[String]) -> Result<Vec<IdMatch>, StoreError> {
        self.link_closure_checked(ids, |_| Ok(()))
    }

    /// As [`Store::link_closure`], for a set that is sent to another
    /// repository. A withheld object in the closure is
    /// [`StoreError::Withheld`]: sending it would send a session the
    /// store holds only as fetched from a remote.
    pub fn sendable_closure(&self, ids: &[String]) -> Result<Vec<IdMatch>, StoreError> {
        let withheld = self.withheld_ids()?;
        self.link_closure_checked(ids, |id| {
            if withheld.contains(id) {
                return Err(StoreError::Withheld(id.to_string()));
            }
            Ok(())
        })
    }

    /// The link closure of `ids`, with `check` run on each object id
    /// before its links are followed.
    fn link_closure_checked(
        &self,
        ids: &[String],
        check: impl Fn(&str) -> Result<(), StoreError>,
    ) -> Result<Vec<IdMatch>, StoreError> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<String> = ids.iter().cloned().collect();
        let mut out = Vec::new();
        while let Some(id) = queue.pop_front() {
            if !seen.insert(id.clone()) {
                continue;
            }
            check(&id)?;
            let tip = self
                .rev_parse(&self.refs().object_ref(&id))?
                .ok_or_else(|| StoreError::ObjectNotFound(id.clone()))?;
            let header = self.read_header(&tip)?;
            if !header.is_tombstone() {
                for link in self.find_link_files(&tip)? {
                    for sha in link.shas {
                        let linked = self.read_header(&sha)?.id;
                        if !seen.contains(&linked) {
                            queue.push_back(linked);
                        }
                    }
                }
            }
            out.push(IdMatch {
                id,
                tip_sha: tip,
                deleted: header.is_tombstone(),
                object_type: header.object_type,
            });
        }
        Ok(out)
    }

    /// List every ref under the object namespace with its id and tip
    /// SHA.
    pub fn list_object_refs(&self) -> Result<Vec<ObjectRef>, StoreError> {
        let namespace = self.refs().objects();
        let out = run(git_in(
            self.path(),
            [
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                &namespace,
            ],
        ))?;
        let mut refs = Vec::new();
        for line in out.lines() {
            let (name, sha) = line
                .split_once(' ')
                .ok_or_else(|| StoreError::Parse(format!("for-each-ref line: {line}")))?;
            let Some(id) = name.strip_prefix(&namespace) else {
                continue;
            };
            if id.is_empty() {
                continue;
            }
            refs.push(ObjectRef {
                ref_name: name.to_string(),
                id: id.to_string(),
                tip_sha: sha.to_string(),
            });
        }
        Ok(refs)
    }

    /// Read a commit's markers only.
    pub fn read_header(&self, commit: &str) -> Result<ObjectHeader, StoreError> {
        let entries = self.read_entries(commit)?;
        self.header_from_entries(commit, &entries)
    }

    /// Top-level entries of `commit`'s tree by name.
    fn read_entries(&self, commit: &str) -> Result<BTreeMap<String, TreeEntryRef>, StoreError> {
        Ok(self
            .read_tree(commit)?
            .into_iter()
            .map(|e| {
                (
                    e.name,
                    TreeEntryRef {
                        mode: e.mode,
                        kind: e.kind.as_str().to_string(),
                        sha: e.sha,
                    },
                )
            })
            .collect())
    }

    fn header_from_entries(
        &self,
        commit: &str,
        entries: &BTreeMap<String, TreeEntryRef>,
    ) -> Result<ObjectHeader, StoreError> {
        let type_blob = self
            .read_marker(commit, entries, "type")?
            .ok_or_else(|| StoreError::Parse(format!("missing type blob at {commit}")))?;
        let (object_type, version) = type_blob
            .trim()
            .split_once(' ')
            .map(|(t, v)| (t.to_string(), v.to_string()))
            .ok_or_else(|| StoreError::Parse(format!("type blob at {commit}: {type_blob:?}")))?;
        let id = self
            .read_marker(commit, entries, "id")?
            .ok_or_else(|| StoreError::Parse(format!("missing id blob at {commit}")))?
            .trim()
            .to_string();
        let created_ms = self.read_marker_ms(commit, entries, "created")?;
        let modified_ms = self.read_marker_ms(commit, entries, "modified")?;
        let deleted_ms = self.read_marker_ms(commit, entries, "deleted")?;
        let first_parent = match self.read_marker(commit, entries, FIRST_PARENT_FILE)? {
            Some(text) => Some(parse_sha(text.trim(), "first-parent blob", commit)?),
            None => None,
        };
        let site = self
            .read_marker(commit, entries, SITE_FILE)?
            .map(|text| text.trim_end_matches('\n').to_string());
        Ok(ObjectHeader {
            object_type,
            version,
            id,
            created_ms,
            modified_ms,
            deleted_ms,
            first_parent,
            site,
        })
    }

    fn read_marker(
        &self,
        commit: &str,
        entries: &BTreeMap<String, TreeEntryRef>,
        name: &str,
    ) -> Result<Option<String>, StoreError> {
        let Some(entry) = entries.get(name) else {
            return Ok(None);
        };
        if entry.mode != "100644" {
            return Err(StoreError::Parse(format!(
                "marker {name} at {commit} has mode {}",
                entry.mode
            )));
        }
        let bytes = self.read_blob_bytes(&entry.sha)?;
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }

    fn read_marker_ms(
        &self,
        commit: &str,
        entries: &BTreeMap<String, TreeEntryRef>,
        name: &str,
    ) -> Result<Option<i64>, StoreError> {
        let Some(text) = self.read_marker(commit, entries, name)? else {
            return Ok(None);
        };
        let ms: i64 = text
            .trim()
            .parse()
            .map_err(|e| StoreError::Parse(format!("{name} at {commit}: {e}")))?;
        Ok(Some(ms))
    }

    /// Every link file a write carries, for its commit parents and its
    /// index rows. The root links are in `tree`; a subtree that is not
    /// `.d` is walked at `tree_sha`, the same walk a rebuild uses, so
    /// the write and the rebuild agree.
    fn link_files_for_write(
        &self,
        tree: &ObjectTree,
        tree_sha: &str,
    ) -> Result<Vec<LinkFile>, StoreError> {
        if tree.subtrees.keys().all(|name| name.ends_with(".d")) {
            Ok(tree
                .links
                .iter()
                .map(|(path, shas)| LinkFile {
                    path: path.clone(),
                    shas: shas.clone(),
                })
                .collect())
        } else {
            self.find_link_files(tree_sha)
        }
    }

    /// Walk the commit tree and return every `.link` file with its
    /// listed SHAs. The path is relative to the commit's root.
    ///
    /// Subtrees whose name ends in `.d` are opaque: their contents are
    /// producer-owned and Gage schema walkers stop at the root of such
    /// a subtree. A `.link` blob inside a `.d` subtree is producer
    /// content, not a Gage link.
    pub fn find_link_files(&self, commit: &str) -> Result<Vec<LinkFile>, StoreError> {
        let mut link_blobs: Vec<(String, String)> = Vec::new();
        self.walk_link_scannable(commit, "", &mut link_blobs)?;
        let mut files = Vec::with_capacity(link_blobs.len());
        for (path, sha) in link_blobs {
            let bytes = self.read_blob_bytes(&sha)?;
            let shas = parse_link(&bytes, &path, commit)?;
            files.push(LinkFile { path, shas });
        }
        Ok(files)
    }

    fn walk_link_scannable(
        &self,
        tree_ish: &str,
        prefix: &str,
        out: &mut Vec<(String, String)>,
    ) -> Result<(), StoreError> {
        for entry in self.read_tree(tree_ish)? {
            let path = if prefix.is_empty() {
                entry.name.clone()
            } else {
                format!("{prefix}/{}", entry.name)
            };
            match entry.kind {
                EntryKind::Blob if entry.name.ends_with(".link") => {
                    out.push((path, entry.sha));
                }
                EntryKind::Tree if !entry.name.ends_with(".d") => {
                    self.walk_link_scannable(&entry.sha, &path, out)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Split a commit's parents into `first-parent`, link parents (attributed
    /// to their link file), and any residuals. `unattributed` and
    /// `missing` are empty in a well-formed commit; the viewer surfaces
    /// them as warnings so structural anomalies are visible.
    pub fn classify_parents(&self, commit: &str) -> Result<ClassifiedParents, StoreError> {
        let meta = self.read_commit(commit)?;
        let header = self.read_header(commit)?;
        let link_files = self.find_link_files(commit)?;

        let mut links: Vec<LinkParent> = Vec::new();
        for file in &link_files {
            for sha in &file.shas {
                links.push(LinkParent {
                    link_file: file.path.clone(),
                    sha: sha.clone(),
                });
            }
        }

        let expected: Vec<String> = header
            .first_parent
            .iter()
            .cloned()
            .chain(links.iter().map(|l| l.sha.clone()))
            .collect();
        let unattributed: Vec<String> = meta
            .parents
            .iter()
            .filter(|p| !expected.iter().any(|e| e == *p))
            .cloned()
            .collect();
        let missing: Vec<String> = expected
            .iter()
            .filter(|e| !meta.parents.iter().any(|p| p == *e))
            .cloned()
            .collect();

        Ok(ClassifiedParents {
            first_parent: header.first_parent,
            links,
            unattributed,
            missing,
        })
    }

    /// The objects that `former`, an earlier commit of some object,
    /// links and that are tombstones now, each once. These are the
    /// objects a later commit dropped because their content was
    /// removed; a push that supersedes `former` on a remote carries
    /// their tombstones so the remote stops holding the content.
    pub fn tombstoned_links(&self, former: &str) -> Result<Vec<IdMatch>, StoreError> {
        let mut out: Vec<IdMatch> = Vec::new();
        for link in self.find_link_files(former)? {
            for sha in link.shas {
                let id = self.read_header(&sha)?.id;
                if out.iter().any(|m| m.id == id) {
                    continue;
                }
                let Some(tip) = self.rev_parse(&self.refs().object_ref(&id))? else {
                    continue;
                };
                let header = self.read_header(&tip)?;
                if header.is_tombstone() {
                    out.push(IdMatch {
                        id,
                        tip_sha: tip,
                        deleted: true,
                        object_type: header.object_type,
                    });
                }
            }
        }
        Ok(out)
    }

    /// Walk the `first-parent` chain from `commit`, oldest last (index 0
    /// is `commit` itself). Stops at the first commit whose header has
    /// no `first-parent` blob. The walk terminates because every SHA is a
    /// SHA: a cycle would need a commit whose SHA covers a blob naming
    /// a commit whose SHA covers a blob naming it back.
    pub fn walk_parent_chain(&self, commit: &str) -> Result<Vec<String>, StoreError> {
        let mut chain = Vec::new();
        let mut current = commit.to_string();
        loop {
            chain.push(current.clone());
            match self.read_header(&current)?.first_parent {
                Some(parent) => current = parent,
                None => return Ok(chain),
            }
        }
    }
}

/// The one scheme whose target URLs may carry a fragment
const SESSION_SCHEME: &str = "session";

/// Validate a target URL and return the tip SHA of the object it
/// names. The body is a full id; the object must be live and of the
/// scheme's type; a fragment is accepted for `session:` only and must
/// be a line selection.
pub(crate) fn resolve_target(store: &Store, raw: &str) -> Result<String, StoreError> {
    let parsed = url::parse(raw)?;
    match parsed.fragment {
        Some(fragment) if parsed.scheme == SESSION_SCHEME => {
            url::validate_line_selection(fragment)?
        }
        Some(_) => return Err(StoreError::BadTarget(raw.to_string())),
        None => {}
    }
    let sha = store
        .rev_parse(&object_ref(parsed.body))?
        .ok_or_else(|| StoreError::TargetNotFound(raw.to_string()))?;
    let target = store.read_object(&sha)?;
    require_type(&target, &format!("gage::{}", parsed.scheme))?;
    if target.header.is_tombstone() {
        return Err(StoreError::ObjectDeleted(target.header.id));
    }
    Ok(sha)
}

/// Check that `commit` is a live commit of the object the target URL
/// `raw` names: the object's id and the type its scheme names. A
/// commit of another object, of another type, or a tombstone is
/// [`StoreError::TargetNotFound`].
pub(crate) fn require_target_commit(
    store: &Store,
    raw: &str,
    commit: &str,
) -> Result<(), StoreError> {
    let parsed = url::parse(raw)?;
    let not_found = || StoreError::TargetNotFound(raw.to_string());
    if store.object_info(commit)?.is_none() {
        return Err(not_found());
    }
    let header = store.read_header(commit)?;
    let expected = format!("gage::{}", parsed.scheme);
    if header.id != parsed.body || header.object_type != expected || header.is_tombstone() {
        return Err(not_found());
    }
    Ok(())
}

/// Fail unless the object's `type` is `expected` at a version this
/// build reads: the name must match, and the version must not exceed
/// the one this build writes for the type. An older version passes;
/// each type's decoder reads every version up to its own.
pub(crate) fn require_type(object: &Object, expected: &str) -> Result<(), StoreError> {
    require_header_type(&object.header, expected)
}

/// [`require_type`] over an object's markers alone, for a reader that
/// does not load the object.
pub(crate) fn require_header_type(header: &ObjectHeader, expected: &str) -> Result<(), StoreError> {
    if header.object_type != expected {
        return Err(StoreError::WrongType {
            id: header.id.clone(),
            expected: expected.to_string(),
            actual: header.object_type.clone(),
        });
    }
    let Some(supported) = object_version(expected) else {
        return Ok(());
    };
    let id = &header.id;
    let found = parse_version(&header.version, id)?;
    let supported = parse_version(supported, id)?;
    if found > supported {
        return Err(StoreError::ObjectVersion {
            id: id.clone(),
            object_type: expected.to_string(),
            found,
            supported,
        });
    }
    Ok(())
}

/// The `type` version this build writes for objects of `object_type`,
/// or `None` for a type it does not know.
pub(crate) fn object_version(object_type: &str) -> Option<&'static str> {
    match object_type {
        note::OBJECT_TYPE => Some(note::OBJECT_VERSION),
        issue::OBJECT_TYPE => Some(issue::OBJECT_VERSION),
        dataset::OBJECT_TYPE => Some(dataset::OBJECT_VERSION),
        session::OBJECT_TYPE => Some(session::OBJECT_VERSION),
        attachment::OBJECT_TYPE => Some(attachment::OBJECT_VERSION),
        scan::OBJECT_TYPE => Some(scan::OBJECT_VERSION),
        share::OBJECT_TYPE => Some(share::OBJECT_VERSION),
        _ => None,
    }
}

fn parse_version(version: &str, id: &str) -> Result<u32, StoreError> {
    version
        .parse()
        .map_err(|e| StoreError::Parse(format!("object {id}: type version {version:?}: {e}")))
}

/// `tree` with the content of `from` that the type of `from` does not
/// recognize: each file under a name the type does not write, and each
/// `attrs.json` member its record does not name. A newer build added
/// that content, and a build that edits the object keeps it. Content
/// `tree` holds under the same name is left as it is. Content the type
/// does recognize is not kept, so an edit that leaves a file or a
/// member out removes it. A type this build does not know keeps
/// nothing.
pub(crate) fn keep_unrecognized(from: &Object, tree: &ObjectTree) -> ObjectTree {
    let mut kept = tree.clone();
    let Some(content) = recognized_content(&from.header.object_type) else {
        return kept;
    };
    let written = |name: &String| {
        content.files.contains(&name.as_str())
            || tree.blobs.contains_key(name)
            || tree.links.contains_key(name)
            || tree.subtrees.contains_key(name)
    };
    for (name, bytes) in &from.tree.blobs {
        if !written(name) {
            kept.blobs.insert(name.clone(), bytes.clone());
        }
    }
    for (name, shas) in &from.tree.links {
        if !written(name) {
            kept.links.insert(name.clone(), shas.clone());
        }
    }
    for (name, sha) in &from.tree.subtrees {
        if !written(name) {
            kept.subtrees.insert(name.clone(), sha.clone());
        }
    }

    let Some(JsonValue::Object(current)) = &from.tree.attrs else {
        return kept;
    };
    let mut members = match &tree.attrs {
        Some(JsonValue::Object(members)) => members.clone(),
        Some(_) => return kept,
        None => Map::new(),
    };
    let Some(JsonValue::Object(recognized)) = (content.attrs)(&JsonValue::Object(current.clone()))
    else {
        return kept;
    };
    keep_members(&mut members, current, &recognized);
    if tree.attrs.is_some() || !members.is_empty() {
        kept.attrs = Some(JsonValue::Object(members));
    }
    kept
}

/// Add to `kept` each member of `current` that `recognized` lacks and
/// `kept` does not hold. A member all three hold as an object is
/// compared member by member the same way. A recognized object that
/// `kept` lacks was removed by the edit, so nothing of it is kept. An
/// array is one value: a member inside an array element is not
/// compared.
fn keep_members(
    kept: &mut Map<String, JsonValue>,
    current: &Map<String, JsonValue>,
    recognized: &Map<String, JsonValue>,
) {
    for (name, value) in current {
        match recognized.get(name) {
            None => {
                if !kept.contains_key(name) {
                    kept.insert(name.clone(), value.clone());
                }
            }
            Some(JsonValue::Object(recognized)) => {
                if let (JsonValue::Object(current), Some(JsonValue::Object(kept))) =
                    (value, kept.get_mut(name))
                {
                    keep_members(kept, current, recognized);
                }
            }
            Some(_) => {}
        }
    }
}

/// What a type recognizes of an object's content.
struct RecognizedContent {
    /// The names of the files the type writes beside `attrs.json`
    files: &'static [&'static str],
    /// An `attrs.json` value reduced to the members the type's record
    /// names; see [`recognized_as`]
    attrs: fn(&JsonValue) -> Option<JsonValue>,
}

/// What `object_type` recognizes, or `None` for a type whose objects
/// this build does not edit.
fn recognized_content(object_type: &str) -> Option<RecognizedContent> {
    let (files, attrs): (_, fn(&JsonValue) -> Option<JsonValue>) = match object_type {
        note::OBJECT_TYPE => (note::CONTENT_FILES, note::recognized_attrs),
        issue::OBJECT_TYPE => (issue::CONTENT_FILES, issue::recognized_attrs),
        dataset::OBJECT_TYPE => (dataset::CONTENT_FILES, dataset::recognized_attrs),
        session::OBJECT_TYPE => (session::CONTENT_FILES, session::recognized_attrs),
        attachment::OBJECT_TYPE => (attachment::CONTENT_FILES, attachment::recognized_attrs),
        share::OBJECT_TYPE => (share::CONTENT_FILES, share::recognized_attrs),
        _ => return None,
    };
    Some(RecognizedContent { files, attrs })
}

/// `value` decoded as the record `T` and encoded again, which leaves
/// the members `T` names. `None` when `value` is not a `T`: the type's
/// own decoder reports that when it reads the object.
pub(crate) fn recognized_as<T: DeserializeOwned + Serialize>(
    value: &JsonValue,
) -> Option<JsonValue> {
    let record: T = serde_json::from_value(value.clone()).ok()?;
    serde_json::to_value(record).ok()
}

impl Object {
    /// An in-memory object with only a type and attrs, for tests that
    /// exercise attribute extraction without a repository.
    #[cfg(test)]
    pub(crate) fn for_test(object_type: &str, attrs: JsonValue) -> Object {
        Object {
            commit_sha: String::new(),
            header: ObjectHeader {
                object_type: object_type.to_string(),
                version: "1".to_string(),
                id: String::new(),
                created_ms: None,
                modified_ms: None,
                deleted_ms: None,
                first_parent: None,
                site: None,
            },
            tree: ObjectTree {
                attrs: Some(attrs),
                ..ObjectTree::default()
            },
            entries: BTreeMap::new(),
        }
    }

    /// The tree entry of marker `name`, for reuse in a child commit.
    fn marker(&self, name: &str) -> Result<TreeEntryRef, StoreError> {
        self.entries
            .get(name)
            .cloned()
            .ok_or_else(|| StoreError::Parse(format!("missing {name} blob at {}", self.commit_sha)))
    }

    /// Give `entries` this commit's `site` marker, when it has one. A
    /// commit that follows another of the same object carries the site
    /// the object was created at and never the site that writes it.
    fn copy_site(&self, entries: &mut BTreeMap<String, TreeEntryRef>) {
        if let Some(site) = self.entries.get(SITE_FILE) {
            entries.insert(SITE_FILE.to_string(), site.clone());
        }
    }
}

/// Content entries written for an [`ObjectTree`], with the SHAs that
/// identify the content.
struct WrittenContent {
    /// Content entries by name.
    entries: BTreeMap<String, TreeEntryRef>,
    /// Entry name to object SHA, for change detection.
    shas: BTreeMap<String, String>,
}

fn write_content(path: &Path, tree: &ObjectTree) -> Result<WrittenContent, StoreError> {
    let mut entries = BTreeMap::new();
    let mut shas = BTreeMap::new();
    if let Some(attrs) = &tree.attrs {
        let mut json = serde_json::to_string(attrs)
            .map_err(|e| StoreError::Parse(format!("attrs.json encode: {e}")))?;
        json.push('\n');
        let sha = write_blob(path, json.as_bytes())?;
        entries.insert("attrs.json".to_string(), blob_entry(&sha));
        shas.insert("attrs.json".to_string(), sha);
    }
    for (name, bytes) in &tree.blobs {
        let sha = write_blob(path, bytes)?;
        entries.insert(name.clone(), blob_entry(&sha));
        shas.insert(name.clone(), sha);
    }
    for (name, link_shas) in &tree.links {
        let content: String = link_shas.iter().map(|s| format!("{s}\n")).collect();
        let sha = write_blob(path, content.as_bytes())?;
        entries.insert(name.clone(), blob_entry(&sha));
        shas.insert(name.clone(), sha);
    }
    for (name, sha) in &tree.subtrees {
        entries.insert(
            name.clone(),
            TreeEntryRef {
                mode: "040000".to_string(),
                kind: "tree".to_string(),
                sha: sha.clone(),
            },
        );
        shas.insert(name.clone(), sha.clone());
    }
    Ok(WrittenContent { entries, shas })
}

/// The commit parents for a write: the previous version first, then
/// every SHA in every link file in file order. Every link SHA becomes a
/// parent, which is what makes a link a link: the target stays
/// reachable, and a fetch of this object carries it. Repeats are
/// written once.
fn link_parents(previous: Option<&str>, links: &[LinkFile]) -> Vec<String> {
    let mut parents: Vec<String> = Vec::new();
    for sha in previous
        .into_iter()
        .chain(links.iter().flat_map(|l| l.shas.iter().map(String::as_str)))
    {
        if !parents.iter().any(|p| p == sha) {
            parents.push(sha.to_string());
        }
    }
    parents
}

/// `mktree` input for `entries`.
fn tree_lines(entries: &BTreeMap<String, TreeEntryRef>) -> Vec<TreeInput<'_>> {
    entries
        .iter()
        .map(|(name, e)| TreeInput {
            mode: &e.mode,
            sha: &e.sha,
            name,
        })
        .collect()
}

fn content_shas(entries: &BTreeMap<String, TreeEntryRef>) -> BTreeMap<String, String> {
    entries
        .iter()
        .filter(|(name, _)| !MARKERS.contains(&name.as_str()))
        .map(|(name, e)| (name.clone(), e.sha.clone()))
        .collect()
}

fn blob_entry(sha: &str) -> TreeEntryRef {
    TreeEntryRef {
        mode: "100644".to_string(),
        kind: "blob".to_string(),
        sha: sha.to_string(),
    }
}

/// The commit SHAs listed in a link file, one per line. Every line
/// must be a SHA: a ref name would resolve, and a ref that points back
/// at the object makes every walk over parents and links a loop.
fn parse_link(bytes: &[u8], path: &str, commit: &str) -> Result<Vec<String>, StoreError> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|line| parse_sha(line, &format!("link file {path}"), commit))
        .collect()
}

/// `value` when it is a 40-character lowercase hex SHA, as the store
/// writes them. `what` names the source for the error.
fn parse_sha(value: &str, what: &str, commit: &str) -> Result<String, StoreError> {
    let is_sha = value.len() == 40
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if is_sha {
        Ok(value.to_string())
    } else {
        Err(StoreError::Parse(format!(
            "{what} at {commit}: {value:?} is not a commit SHA"
        )))
    }
}

/// The parents of one commit, split into the previous-version parent
/// (from the `first-parent` blob) and the link parents (each attributed to
/// the link file that named it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedParents {
    /// SHA named by the `first-parent` blob, when present.
    pub first_parent: Option<String>,
    /// Link parents attributed to the link file that named them.
    pub links: Vec<LinkParent>,
    /// Commit parents that appear in the commit but do not match
    /// `first-parent` or any listed link file. Empty when everything checks
    /// out.
    pub unattributed: Vec<String>,
    /// SHAs named by `first-parent` or a link file that are not commit
    /// parents. Empty when everything checks out.
    pub missing: Vec<String>,
}

/// One SHA named by one link file, and the path of that file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkParent {
    pub link_file: String,
    pub sha: String,
}

/// The full contents of one link file discovered under a commit tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkFile {
    /// Path relative to the commit tree root.
    pub path: String,
    /// SHAs listed in the file, in file order.
    pub shas: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DatasetStore;
    use crate::note::{NoteEdit, NoteInput, NoteStore, NoteValue};
    use crate::test_support::{open, open_store, reopen};
    use serde_json::json;

    fn tree_names(store: &Store, commit: &str) -> Vec<String> {
        run(git_in(store.path(), ["ls-tree", "--name-only", commit]))
            .unwrap()
            .lines()
            .map(String::from)
            .collect()
    }

    fn cat(store: &Store, spec: &str) -> String {
        run(git_in(store.path(), ["cat-file", "-p", spec])).unwrap()
    }

    fn commit_parents(store: &Store, commit: &str) -> Vec<String> {
        store.read_commit(commit).unwrap().parents
    }

    /// Rewrites the object at `id` so its tree carries `name` as a blob
    /// with `content`, bypassing the writer's checks.
    fn plant_blob(store: &Store, id: &str, name: &str, content: &str) -> String {
        let (_, sha) = store.resolve_id(id).unwrap();
        let mut entries = store.read_entries(&sha).unwrap();
        let blob = write_blob(store.path(), content.as_bytes()).unwrap();
        entries.insert(name.to_string(), blob_entry(&blob));
        let tree = mktree(store.path(), &tree_lines(&entries)).unwrap();
        let commit = commit_tree(store.path(), &tree, "planted", &[]).unwrap();
        run(git_in(
            store.path(),
            ["update-ref", &object_ref(id), &commit],
        ))
        .unwrap();
        commit
    }

    #[test]
    fn first_parent_naming_a_ref_is_a_parse_error_not_a_loop() {
        // Both the chain walk and the reconcile at open follow
        // `first-parent`. A regression hangs, so the whole test runs on a
        // thread with a bound.
        let (send, recv) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let tmp = tempfile::tempdir().unwrap();
            let (store, _fsck) = open_store(tmp.path());
            let id = note(&store, "n", None);
            let commit = plant_blob(
                &store,
                &id,
                FIRST_PARENT_FILE,
                &format!("{}\n", object_ref(&id)),
            );
            let walk = store.walk_parent_chain(&commit).map_err(|e| e.to_string());
            let path = store.path().to_path_buf();
            drop(store);
            let open = open(&path).map(|_| ()).map_err(|e| e.to_string());
            send.send((walk, open)).unwrap();
        });
        let (walk, open) = recv
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("walk and open should return, not loop");
        match walk {
            Err(e) => assert!(e.contains("first-parent blob"), "{e}"),
            Ok(chain) => panic!("expected a parse error, got {chain:?}"),
        }
        match open {
            Err(e) => assert!(e.contains("first-parent blob"), "{e}"),
            Ok(()) => panic!("expected open to fail with a parse error"),
        }
    }

    #[test]
    fn link_line_naming_a_ref_is_a_parse_error() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let id = note(&store, "n", None);
        let commit = plant_blob(&store, &id, "things.link", "refs/gage/1/object/x\n");

        match store.read_object(&commit) {
            Err(StoreError::Parse(what)) => {
                assert!(what.contains("link file things.link"), "{what}");
            }
            other => panic!("expected a parse error, got {other:?}"),
        }
    }

    /// A `tasks/x/` subtree holding `agent_sessions.link` listing
    /// `shas`, beside an opaque `logs.d` with a decoy `.link`.
    fn nested_link_tree(store: &Store, shas: &[&str]) -> String {
        let listing: String = shas.iter().map(|s| format!("{s}\n")).collect();
        let link_blob = write_blob(store.path(), listing.as_bytes()).unwrap();
        let decoy_blob = write_blob(store.path(), b"not a sha\n").unwrap();
        let logs = mktree(
            store.path(),
            &[TreeInput {
                mode: "100644",
                sha: &decoy_blob,
                name: "decoy.link",
            }],
        )
        .unwrap();
        let task = mktree(
            store.path(),
            &[
                TreeInput {
                    mode: "100644",
                    sha: &link_blob,
                    name: "agent_sessions.link",
                },
                TreeInput {
                    mode: "040000",
                    sha: &logs,
                    name: "logs.d",
                },
            ],
        )
        .unwrap();
        mktree(
            store.path(),
            &[TreeInput {
                mode: "040000",
                sha: &task,
                name: "x",
            }],
        )
        .unwrap()
    }

    #[test]
    fn nested_links_become_commit_parents_on_create_and_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let a = store.resolve_id(&note(&store, "a", None)).unwrap().1;
        let b = store.resolve_id(&note(&store, "b", None)).unwrap().1;
        // The nested link lists b and a; the root link lists a. Every
        // SHA becomes a parent, and a is written once. Git sorts
        // `tasks/` before `things.link`, so the nested SHAs come first.
        let tasks = nested_link_tree(&store, &[&b, &a]);
        let mut tree = ObjectTree {
            attrs: Some(json!({ "n": 1 })),
            ..Default::default()
        };
        tree.links.insert("things.link".into(), vec![a.clone()]);
        tree.subtrees.insert("tasks".to_string(), tasks);

        let first = store
            .create("gage::test", "1", "scan", &tree, "create")
            .unwrap();
        assert_eq!(commit_parents(&store, &first), vec![b.clone(), a.clone()]);
        let classified = store.classify_parents(&first).unwrap();
        assert!(classified.missing.is_empty(), "{classified:?}");
        assert!(classified.unattributed.is_empty(), "{classified:?}");
        assert!(
            classified
                .links
                .iter()
                .any(|l| l.link_file == "tasks/x/agent_sessions.link" && l.sha == b),
            "{classified:?}"
        );

        let current = store.read_object(&first).unwrap();
        let mut edited = tree.clone();
        edited.attrs = Some(json!({ "n": 2 }));
        let EditOutcome::Written(second) = store.edit(&current, &edited, "edit").unwrap() else {
            panic!("edit should write");
        };
        assert_eq!(
            commit_parents(&store, &second),
            vec![first.clone(), b.clone(), a.clone()]
        );
        let classified = store.classify_parents(&second).unwrap();
        assert!(classified.missing.is_empty(), "{classified:?}");
        assert!(classified.unattributed.is_empty(), "{classified:?}");
    }

    /// The expected-old-value argument to `update-ref` is the only
    /// guard against a lost update and a duplicate create.
    #[test]
    fn stale_current_and_duplicate_create_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let id = note(&store, "a", None);
        let first = store.resolve_id(&id).unwrap().1;
        let stale = store.read_object(&first).unwrap();

        NoteStore::from(&store)
            .edit(
                &id,
                NoteEdit {
                    value: Some(NoteValue::Text("v2".into())),
                    ..NoteEdit::default()
                },
            )
            .unwrap();
        let second = store.resolve_id(&id).unwrap().1;
        assert_ne!(first, second);

        let mut tree = stale.tree.clone();
        tree.blobs.insert("value.txt".into(), b"v3\n".to_vec());
        assert!(matches!(
            store.edit(&stale, &tree, "stale edit"),
            Err(StoreError::Git { .. })
        ));
        assert!(matches!(
            store.delete(&stale, "stale delete"),
            Err(StoreError::Git { .. })
        ));
        assert!(matches!(
            store.create("gage::note", "1", &id, &tree, "duplicate"),
            Err(StoreError::Git { .. })
        ));

        assert_eq!(store.resolve_id(&id).unwrap().1, second);
        assert_eq!(
            NoteStore::from(&store).get(&id).unwrap().value,
            NoteValue::Text("v2".into())
        );
        let reopened = open(store.path()).unwrap();
        assert_eq!(
            NoteStore::from(&reopened).get(&id).unwrap().value,
            NoteValue::Text("v2".into())
        );
    }

    #[test]
    fn find_link_files_skips_opaque_d_subtrees() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let target = note(&store, "target", None);
        let target_sha = store.resolve_id(&target).unwrap().1;
        let holder = note(&store, "holder", Some(&format!("note:{target}")));

        // The producer put a `.link`-suffixed blob inside an opaque
        // `.d` subtree. Its content is not a SHA, which would fail
        // `parse_link` if it were read. The walker must not descend.
        let (_, holder_sha) = store.resolve_id(&holder).unwrap();
        let mut entries = store.read_entries(&holder_sha).unwrap();
        let inner_blob = write_blob(store.path(), b"not a sha\n").unwrap();
        let inner_tree = mktree(
            store.path(),
            &[TreeInput {
                mode: "100644",
                sha: &inner_blob,
                name: "leaf.link",
            }],
        )
        .unwrap();
        entries.insert(
            "producer.d".to_string(),
            TreeEntryRef {
                mode: "040000".to_string(),
                kind: "tree".to_string(),
                sha: inner_tree,
            },
        );
        let tree = mktree(store.path(), &tree_lines(&entries)).unwrap();
        let commit = commit_tree(store.path(), &tree, "planted", &[]).unwrap();
        run(git_in(
            store.path(),
            ["update-ref", &object_ref(&holder), &commit],
        ))
        .unwrap();

        let files = store.find_link_files(&commit).unwrap();
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0].path, "target.link");
        assert_eq!(files[0].shas, vec![target_sha]);
    }

    fn note(store: &Store, name: &str, target: Option<&str>) -> String {
        NoteStore::from(store)
            .create(NoteInput {
                name,
                value: NoteValue::Text("v".into()),
                author: "user:test",
                target,
                metadata: None,
                work_id: None,
                key: None,
            })
            .unwrap()
    }

    #[test]
    fn link_closure_follows_links_once_and_stops_at_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(dir.path());
        let root = note(&store, "root", None);
        let child = note(&store, "child", Some(&format!("note:{root}")));
        let grandchild = note(&store, "grandchild", Some(&format!("note:{child}")));

        let ids: Vec<String> = store
            .link_closure(std::slice::from_ref(&grandchild))
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, [grandchild.clone(), child.clone(), root.clone()]);

        // Named twice, reached twice: once in the result
        let ids: Vec<String> = store
            .link_closure(&[child.clone(), grandchild.clone(), root.clone()])
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, [child.clone(), grandchild.clone(), root.clone()]);

        // A tombstone has no links, so the closure ends at it
        NoteStore::from(&store).delete(&child).unwrap();
        let closure = store
            .link_closure(std::slice::from_ref(&grandchild))
            .unwrap();
        let ids: Vec<&str> = closure.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, [grandchild.as_str(), child.as_str()]);
        assert!(closure[1].deleted);
        assert!(!closure[0].deleted);

        assert!(matches!(
            store.link_closure(&["nope".to_string()]),
            Err(StoreError::ObjectNotFound(_))
        ));
    }

    #[test]
    fn create_writes_markers_content_and_link_parents() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let linked = note(&store, "linked", None);
        let linked_sha = store.resolve_id(&linked).unwrap().1;

        let mut tree = ObjectTree {
            attrs: Some(json!({ "b": 1, "a": "x" })),
            ..Default::default()
        };
        tree.blobs.insert("body.txt".into(), b"hello\n".to_vec());
        tree.links
            .insert("things.link".into(), vec![linked_sha.clone()]);
        let sha = store
            .create("gage::test", "7", "abc", &tree, "test: create")
            .unwrap();

        assert_eq!(
            tree_names(&store, &sha),
            vec![
                "attrs.json",
                "body.txt",
                "created",
                "id",
                "modified",
                "site",
                "things.link",
                "type"
            ]
        );
        assert_eq!(cat(&store, &format!("{sha}:type")), "gage::test 7\n");
        assert_eq!(cat(&store, &format!("{sha}:id")), "abc\n");
        assert_eq!(
            cat(&store, &format!("{sha}:attrs.json")),
            "{\"a\":\"x\",\"b\":1}\n"
        );
        assert_eq!(cat(&store, &format!("{sha}:body.txt")), "hello\n");
        assert_eq!(
            cat(&store, &format!("{sha}:created")),
            cat(&store, &format!("{sha}:modified"))
        );
        assert_eq!(commit_parents(&store, &sha), vec![linked_sha]);
        assert_eq!(store.resolve_id("abc").unwrap().1, sha);
    }

    #[test]
    fn read_object_round_trips_content() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let linked = note(&store, "linked", None);
        let linked_sha = store.resolve_id(&linked).unwrap().1;

        let mut tree = ObjectTree {
            attrs: Some(json!({ "n": 2 })),
            ..Default::default()
        };
        tree.blobs.insert("body.txt".into(), b"hello\n".to_vec());
        tree.links.insert("things.link".into(), vec![linked_sha]);
        let sha = store
            .create("gage::test", "1", "abc", &tree, "test")
            .unwrap();

        let object = store.read_object(&sha).unwrap();
        assert_eq!(object.commit_sha, sha);
        assert_eq!(object.header.object_type, "gage::test");
        assert_eq!(object.header.version, "1");
        assert_eq!(object.header.id, "abc");
        assert!(object.header.first_parent.is_none());
        assert!(!object.header.is_tombstone());
        assert_eq!(object.tree, tree);
    }

    #[test]
    fn edit_writes_first_parent_then_links_and_bumps_modified() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let linked = note(&store, "linked", None);
        let linked_sha = store.resolve_id(&linked).unwrap().1;

        let mut tree = ObjectTree {
            attrs: Some(json!({ "n": 1 })),
            ..Default::default()
        };
        tree.links
            .insert("things.link".into(), vec![linked_sha.clone()]);
        let first = store
            .create("gage::test", "1", "abc", &tree, "test")
            .unwrap();
        let current = store.read_object(&first).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(2));
        tree.attrs = Some(json!({ "n": 2 }));
        let outcome = store.edit(&current, &tree, "test: edit").unwrap();
        let EditOutcome::Written(second) = outcome else {
            panic!("expected a written edit, got {outcome:?}");
        };

        assert_eq!(
            commit_parents(&store, &second),
            vec![first.clone(), linked_sha]
        );
        assert_eq!(
            cat(&store, &format!("{second}:first-parent")),
            format!("{first}\n")
        );
        assert_eq!(
            cat(&store, &format!("{second}:created")),
            cat(&store, &format!("{first}:created"))
        );
        assert_ne!(
            cat(&store, &format!("{second}:modified")),
            cat(&store, &format!("{first}:modified"))
        );
        assert_eq!(cat(&store, &format!("{second}:attrs.json")), "{\"n\":2}\n");
        assert_eq!(store.resolve_id("abc").unwrap().1, second);

        let edited = store.read_object(&second).unwrap();
        assert_eq!(edited.header.first_parent.as_deref(), Some(first.as_str()));
    }

    #[test]
    fn edit_with_identical_content_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let mut tree = ObjectTree {
            attrs: Some(json!({ "n": 1 })),
            ..Default::default()
        };
        tree.blobs.insert("body.txt".into(), b"x".to_vec());
        let first = store
            .create("gage::test", "1", "abc", &tree, "test")
            .unwrap();
        let current = store.read_object(&first).unwrap();

        assert_eq!(
            store.edit(&current, &tree, "test: edit").unwrap(),
            EditOutcome::Unchanged
        );
        assert_eq!(store.resolve_id("abc").unwrap().1, first);
    }

    #[test]
    fn delete_writes_parentless_tombstone_with_markers_only() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let mut tree = ObjectTree {
            attrs: Some(json!({ "n": 1 })),
            ..Default::default()
        };
        tree.blobs.insert("body.txt".into(), b"x".to_vec());
        let first = store
            .create("gage::test", "1", "abc", &tree, "test")
            .unwrap();
        let current = store.read_object(&first).unwrap();

        let tomb = store.delete(&current, "test: delete").unwrap();
        assert!(commit_parents(&store, &tomb).is_empty());
        assert_eq!(
            tree_names(&store, &tomb),
            vec!["created", "deleted", "id", "modified", "site", "type"]
        );
        assert_eq!(
            cat(&store, &format!("{tomb}:created")),
            cat(&store, &format!("{first}:created"))
        );
        assert_eq!(
            cat(&store, &format!("{tomb}:deleted")),
            cat(&store, &format!("{tomb}:modified"))
        );
        let object = store.read_object(&tomb).unwrap();
        assert!(object.header.is_tombstone());
        assert_eq!(object.tree, ObjectTree::default());

        assert!(matches!(
            store.edit(&object, &tree, "x").unwrap_err(),
            StoreError::ObjectDeleted(id) if id == "abc"
        ));
        assert!(matches!(
            store.delete(&object, "x").unwrap_err(),
            StoreError::ObjectDeleted(id) if id == "abc"
        ));
    }

    /// A replacement keeps the object's identity entries, has no
    /// parent and no `first-parent`, and leaves the replaced commit
    /// unreachable from the ref. A tombstone is not replaced.
    #[test]
    fn replace_writes_a_live_commit_that_does_not_descend_from_the_replaced_one() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let mut tree = ObjectTree::default();
        tree.blobs.insert("body.txt".into(), b"secret".to_vec());
        let first = store
            .create("gage::test", "1", "abc", &tree, "test")
            .unwrap();
        let live = store.read_object(&first).unwrap();
        let mut new_tree = ObjectTree::default();
        new_tree.blobs.insert("body.txt".into(), b"clean".to_vec());

        let replaced = store.replace(&live, &new_tree, "test: replace").unwrap();
        assert!(commit_parents(&store, &replaced).is_empty());
        for marker in ["type", "id", "created"] {
            assert_eq!(
                cat(&store, &format!("{replaced}:{marker}")),
                cat(&store, &format!("{first}:{marker}")),
                "{marker}"
            );
        }
        assert_eq!(cat(&store, &format!("{replaced}:body.txt")), "clean");
        assert_eq!(
            store.rev_parse(&object_ref("abc")).unwrap().unwrap(),
            replaced
        );
        let object = store.read_object(&replaced).unwrap();
        assert_eq!(object.header.first_parent, None);
        assert_eq!(object.header.created_ms, live.header.created_ms);
        assert_eq!(
            store.walk_parent_chain(&replaced).unwrap(),
            std::slice::from_ref(&replaced)
        );

        let tomb = store.delete(&object, "test: delete").unwrap();
        let tombstone = store.read_object(&tomb).unwrap();
        assert!(matches!(
            store.replace(&tombstone, &new_tree, "x").unwrap_err(),
            StoreError::ObjectDeleted(id) if id == "abc"
        ));
    }

    #[test]
    fn resurrect_writes_parentless_live_commit_with_tombstone_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let mut tree = ObjectTree {
            attrs: Some(json!({ "n": 1 })),
            ..Default::default()
        };
        tree.blobs.insert("body.txt".into(), b"x".to_vec());
        let first = store
            .create("gage::test", "1", "abc", &tree, "test")
            .unwrap();
        let live = store.read_object(&first).unwrap();
        assert!(matches!(
            store.resurrect(&live, &tree, "x").unwrap_err(),
            StoreError::ObjectLive(id) if id == "abc"
        ));

        let tomb = store.delete(&live, "test: delete").unwrap();
        let tombstone = store.read_object(&tomb).unwrap();
        let mut new_tree = ObjectTree {
            attrs: Some(json!({ "n": 2 })),
            ..Default::default()
        };
        new_tree.blobs.insert("body.txt".into(), b"y".to_vec());

        let revived = store
            .resurrect(&tombstone, &new_tree, "test: resurrect")
            .unwrap();
        assert!(commit_parents(&store, &revived).is_empty());
        assert_eq!(
            tree_names(&store, &revived),
            vec![
                "attrs.json",
                "body.txt",
                "created",
                "id",
                "modified",
                "site",
                "type"
            ]
        );
        for marker in ["type", "id", "created"] {
            assert_eq!(
                cat(&store, &format!("{revived}:{marker}")),
                cat(&store, &format!("{tomb}:{marker}")),
                "{marker}"
            );
        }
        assert_eq!(cat(&store, &format!("{revived}:body.txt")), "y");
        assert_eq!(
            store.rev_parse(&object_ref("abc")).unwrap().unwrap(),
            revived
        );

        let object = store.read_object(&revived).unwrap();
        assert!(!object.header.is_tombstone());
        assert_eq!(object.header.created_ms, tombstone.header.created_ms);
        assert_eq!(object.header.first_parent, None);
        assert_eq!(object.tree, new_tree);

        // The revived object edits as any live object, chaining from
        // the resurrection commit
        let edited = match store.edit(&object, &tree, "test: edit").unwrap() {
            EditOutcome::Written(sha) => sha,
            EditOutcome::Unchanged => panic!("content differs"),
        };
        assert_eq!(
            cat(&store, &format!("{edited}:first-parent")),
            format!("{revived}\n")
        );
    }

    #[test]
    fn resolve_id_reports_missing_and_ambiguous() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let tree = ObjectTree::default();
        store.create("gage::test", "1", "abc1", &tree, "t").unwrap();
        store.create("gage::test", "1", "abc2", &tree, "t").unwrap();

        assert!(matches!(
            store.resolve_id("zzz").unwrap_err(),
            StoreError::ObjectNotFound(p) if p == "zzz"
        ));
        assert!(matches!(
            store.resolve_id("abc").unwrap_err(),
            StoreError::AmbiguousId(p, c) if p == "abc" && c.len() == 2
        ));
        assert_eq!(store.resolve_id("abc1").unwrap().0, "abc1");
    }

    #[test]
    fn resolve_prefers_the_short_prefix_set_then_falls_back() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let tree = ObjectTree::default();
        store.create("gage::test", "1", "abc1", &tree, "t").unwrap();
        // Written second, so newest modified
        store.create("gage::note", "1", "abc2", &tree, "t").unwrap();

        // A set of one holds only the newest object: the shared prefix
        // names it even though it is ambiguous store-wide
        let found = store.resolve_scoped("abc", None, 1).unwrap();
        assert_eq!(found.id, "abc2");
        assert_eq!(found.object_type, "gage::note");
        // A set of two holds both: ambiguous within the set
        assert!(matches!(
            store.resolve_scoped("abc", None, 2).unwrap_err(),
            StoreError::AmbiguousId(p, c) if p == "abc" && c.len() == 2
        ));
        // An empty set falls back to the whole store
        assert!(matches!(
            store.resolve_scoped("abc", None, 0).unwrap_err(),
            StoreError::AmbiguousId(..)
        ));
        // A type narrows both tiers
        assert_eq!(
            store
                .resolve_scoped("abc", Some("gage::test"), 1)
                .unwrap()
                .id,
            "abc1"
        );
        assert_eq!(
            store
                .resolve_scoped("abc", Some("gage::test"), 0)
                .unwrap()
                .id,
            "abc1"
        );
        // A full id of another type still resolves, so the caller can
        // report the type mismatch
        assert_eq!(
            store
                .resolve_scoped("abc1", Some("gage::note"), 0)
                .unwrap()
                .id,
            "abc1"
        );
        assert!(matches!(
            store.resolve_scoped("", None, 1).unwrap_err(),
            StoreError::ObjectNotFound(_)
        ));

        // A tombstone stays resolvable, and is reported as such
        let current = store
            .read_object(&store.rev_parse(&object_ref("abc2")).unwrap().unwrap())
            .unwrap();
        store.delete(&current, "x").unwrap();
        let found = store.resolve_in("abc2", None).unwrap();
        assert!(found.deleted);
        assert_eq!(
            store.short_prefix_ids(None).unwrap(),
            vec!["abc1".to_string()]
        );
    }

    #[test]
    fn delete_object_tombstones_any_type_by_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(dir.path());
        let tree = ObjectTree {
            attrs: Some(serde_json::json!({ "shape": "unknown to any decoder" })),
            ..ObjectTree::default()
        };
        let created = store
            .create("gage::widget", "1", "widget-1", &tree, "widget")
            .unwrap();
        let (header, sha) = store.delete_object("widget-").unwrap();
        assert_eq!(header.id, "widget-1");
        assert_eq!(header.object_type, "gage::widget");
        assert!(
            !header.is_tombstone(),
            "the header is the pre-tombstone one"
        );
        let tombstone = store.read_header(&sha).unwrap();
        assert!(tombstone.is_tombstone());
        assert_eq!(store.rev_parse(&object_ref("widget-1")).unwrap(), Some(sha));
        assert!(
            !store.read_object(&created).unwrap().header.is_tombstone(),
            "the prior commit stays readable"
        );
        assert!(matches!(
            store.delete_object("widget-1").unwrap_err(),
            StoreError::ObjectDeleted(_)
        ));
    }

    #[test]
    fn resolve_typed_checks_type_and_tombstone() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let sha = store
            .create("gage::test", "1", "abc", &ObjectTree::default(), "t")
            .unwrap();
        assert_eq!(
            store.resolve_typed("abc", "gage::test").unwrap().commit_sha,
            sha
        );
        assert!(matches!(
            store.resolve_typed("abc", "gage::note").unwrap_err(),
            StoreError::WrongType { id, expected, actual }
                if id == "abc" && expected == "gage::note" && actual == "gage::test"
        ));
        let current = store.read_object(&sha).unwrap();
        store.delete(&current, "t").unwrap();
        assert!(matches!(
            store.resolve_typed("abc", "gage::test").unwrap_err(),
            StoreError::ObjectDeleted(id) if id == "abc"
        ));
    }

    #[test]
    fn list_object_refs_returns_every_object() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let note_id = note(&store, "n", None);
        let dataset_id = DatasetStore::from(&store).create().unwrap();

        let refs = store.list_object_refs().unwrap();
        let names: Vec<&str> = refs.iter().map(|r| r.ref_name.as_str()).collect();
        assert!(names.contains(&object_ref(&note_id).as_str()));
        assert!(names.contains(&object_ref(&dataset_id).as_str()));
    }

    #[test]
    fn classify_parents_splits_parent_and_links() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let notes = NoteStore::from(&store);

        let root = note(&store, "root", None);
        let root_commit = store.resolve_id(&root).unwrap().1;
        let child = note(&store, "reply", Some(&format!("note:{root}")));
        let first_child = store.resolve_id(&child).unwrap().1;
        notes
            .edit(
                &child,
                NoteEdit {
                    value: Some(NoteValue::Text("second".into())),
                    ..NoteEdit::default()
                },
            )
            .unwrap();

        let classified = store.classify_parents(&object_ref(&child)).unwrap();
        assert_eq!(
            classified.first_parent.as_deref(),
            Some(first_child.as_str())
        );
        assert_eq!(classified.links.len(), 1);
        assert_eq!(classified.links[0].link_file, "target.link");
        assert_eq!(classified.links[0].sha, root_commit);
        assert!(classified.unattributed.is_empty());
        assert!(classified.missing.is_empty());
    }

    #[test]
    fn walk_parent_chain_returns_lineage() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let notes = NoteStore::from(&store);

        let id = note(&store, "n", None);
        notes
            .edit(
                &id,
                NoteEdit {
                    value: Some(NoteValue::Text("v2".into())),
                    ..NoteEdit::default()
                },
            )
            .unwrap();
        notes
            .edit(
                &id,
                NoteEdit {
                    value: Some(NoteValue::Text("v3".into())),
                    ..NoteEdit::default()
                },
            )
            .unwrap();

        let tip = store.resolve_id(&id).unwrap().1;
        let chain = store.walk_parent_chain(&tip).unwrap();
        assert_eq!(chain.len(), 3);
        assert_eq!(chain[0], tip);
    }

    #[test]
    fn find_link_files_reads_target_link() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());

        let root = note(&store, "root", None);
        let root_commit = store.resolve_id(&root).unwrap().1;
        let child = note(&store, "reply", Some(&format!("note:{root}")));
        let files = store.find_link_files(&object_ref(&child)).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "target.link");
        assert_eq!(files[0].shas, vec![root_commit]);
    }

    /// A `type` version above this build's is refused by the type's
    /// reader with an error naming the upgrade, while the object model
    /// still reads its markers and tombstones it.
    #[test]
    fn a_newer_type_version_is_refused_by_the_type_reader() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let id = note(&store, "n", None);
        let planted = plant_blob(&store, &id, "type", "gage::note 2\n");
        let store = reopen(store);

        assert_eq!(store.read_header(&planted).unwrap().version, "2");
        let err = NoteStore::from(&store).get(&id).unwrap_err();
        assert!(
            matches!(
                &err,
                StoreError::ObjectVersion { id: i, found: 2, supported: 1, .. } if *i == id
            ),
            "{err}"
        );
        assert!(err.to_string().contains("upgrade gage"), "{err}");
        let (header, _) = store.delete_object(&id).unwrap();
        assert_eq!(header.version, "2");
    }

    /// A newer build's additions survive an edit by this build: a file
    /// under a name the type does not write, and an `attrs.json`
    /// member its record does not name.
    #[test]
    fn an_edit_keeps_content_the_type_does_not_recognize() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let id = note(&store, "n", None);
        let (_, first) = store.resolve_id(&id).unwrap();
        let mut attrs: JsonValue =
            serde_json::from_str(&cat(&store, &format!("{first}:attrs.json"))).unwrap();
        attrs["future"] = json!({ "a": 1 });
        plant_blob(&store, &id, "attrs.json", &attrs.to_string());
        let store = reopen(store);
        plant_blob(&store, &id, "future.bin", "kept\n");
        let store = reopen(store);
        let notes = NoteStore::from(&store);

        notes
            .edit(
                &id,
                NoteEdit {
                    name: Some("renamed"),
                    value: Some(NoteValue::Text("v2".into())),
                    ..NoteEdit::default()
                },
            )
            .unwrap();

        let (_, edited) = store.resolve_id(&id).unwrap();
        assert_ne!(edited, first);
        assert_eq!(cat(&store, &format!("{edited}:future.bin")), "kept\n");
        assert_eq!(cat(&store, &format!("{edited}:value.txt")), "v2");
        let attrs: JsonValue =
            serde_json::from_str(&cat(&store, &format!("{edited}:attrs.json"))).unwrap();
        assert_eq!(attrs["future"], json!({ "a": 1 }));
        assert_eq!(attrs["name"], "renamed");
        assert_eq!(notes.get(&id).unwrap().name, "renamed");
    }

    /// Only what the type does not recognize is kept. A member the
    /// edit wrote is not overwritten, and a recognized object the edit
    /// left out is not brought back by the unrecognized members it held.
    #[test]
    fn keep_members_keeps_unrecognized_members_alone() {
        let object = |value: JsonValue| value.as_object().unwrap().clone();
        let current = object(json!({
            "future": 1,
            "known": { "x": 1, "y": 2 },
            "removed": { "z": 1, "w": 2 },
            "set": "old",
        }));
        let recognized = object(json!({
            "known": { "x": 1 },
            "removed": { "z": 1 },
            "set": "old",
        }));
        let mut kept = object(json!({ "known": { "x": 5 }, "set": "new" }));

        keep_members(&mut kept, &current, &recognized);

        assert_eq!(
            JsonValue::Object(kept),
            json!({ "future": 1, "known": { "x": 5, "y": 2 }, "set": "new" })
        );
    }

    /// An edit keeps the `type` blob of the commit it edits, so an
    /// object stays at the version it was written at; a tombstone
    /// copies the same entry.
    #[test]
    fn an_edit_keeps_the_type_version() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let id = note(&store, "n", None);
        plant_blob(&store, &id, "type", "gage::note 0\n");
        let store = reopen(store);
        let notes = NoteStore::from(&store);
        assert_eq!(notes.get(&id).unwrap().name, "n");

        notes
            .edit(
                &id,
                NoteEdit {
                    value: Some(NoteValue::Text("v2".into())),
                    ..NoteEdit::default()
                },
            )
            .unwrap();
        let (_, edited) = store.resolve_id(&id).unwrap();
        assert_eq!(cat(&store, &format!("{edited}:type")), "gage::note 0\n");
        assert_eq!(store.read_header(&edited).unwrap().version, "0");

        store.delete_object(&id).unwrap();
        let (_, tomb) = store.resolve_id(&id).unwrap();
        assert_eq!(cat(&store, &format!("{tomb}:type")), "gage::note 0\n");
    }

    /// The commit of `id` rewritten with no `site` entry, as a build
    /// from before sites were recorded wrote it.
    fn without_site(store: &Store, id: &str) -> String {
        let tip = store.rev_parse(&object_ref(id)).unwrap().unwrap();
        let entries: Vec<(String, String, String)> = store
            .list_tree(&tip)
            .unwrap()
            .into_iter()
            .filter(|e| e.name != SITE_FILE)
            .map(|e| (e.mode, e.sha, e.name))
            .collect();
        let inputs: Vec<TreeInput<'_>> = entries
            .iter()
            .map(|(mode, sha, name)| TreeInput { mode, sha, name })
            .collect();
        let tree = mktree(store.path(), &inputs).unwrap();
        let commit = commit_tree(store.path(), &tree, "no site", &[]).unwrap();
        run(git_in(
            store.path(),
            ["update-ref", &object_ref(id), &commit],
        ))
        .unwrap();
        commit
    }

    fn body(text: &str) -> ObjectTree {
        let mut tree = ObjectTree::default();
        tree.blobs.insert("body.txt".into(), text.into());
        tree
    }

    #[test]
    fn create_records_the_site_and_no_later_commit_changes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut store, _fsck) = open_store(tmp.path());
        store.set_site_for_test(Some("ada@engine"));
        let first = store
            .create("gage::test", "1", "abc", &body("one"), "test")
            .unwrap();
        assert_eq!(cat(&store, &format!("{first}:site")), "ada@engine\n");
        let created = store.read_object(&first).unwrap();
        assert_eq!(created.header.site.as_deref(), Some("ada@engine"));
        assert_eq!(created.tree, body("one"), "the marker is not content");

        // Every write that follows is made at another site
        store.set_site_for_test(Some("grace@harbor"));
        let EditOutcome::Written(edited) = store.edit(&created, &body("two"), "test").unwrap()
        else {
            panic!("the content changed");
        };
        let edited = store.read_object(&edited).unwrap();
        assert_eq!(edited.header.site.as_deref(), Some("ada@engine"));

        let onto = store
            .edit_onto(&created, &body("three"), "test", &edited.commit_sha)
            .unwrap();
        let onto = store.read_object(&onto).unwrap();
        assert_eq!(onto.header.site.as_deref(), Some("ada@engine"));

        let replaced = store.replace(&onto, &body("four"), "test").unwrap();
        let replaced = store.read_object(&replaced).unwrap();
        assert_eq!(replaced.header.site.as_deref(), Some("ada@engine"));

        let tomb = store.delete(&replaced, "test").unwrap();
        let tomb = store.read_object(&tomb).unwrap();
        assert_eq!(tomb.header.site.as_deref(), Some("ada@engine"));

        let revived = store.resurrect(&tomb, &body("five"), "test").unwrap();
        assert_eq!(cat(&store, &format!("{revived}:site")), "ada@engine\n");
    }

    #[test]
    fn create_is_refused_while_no_site_is_named() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut store, _fsck) = open_store(tmp.path());
        store.set_site_for_test(None);
        let err = store
            .create("gage::test", "1", "abc", &body("one"), "test")
            .unwrap_err();
        assert!(matches!(err, StoreError::SiteUnnamed), "{err}");
        assert!(err.to_string().contains("gage init"), "{err}");
        assert!(store.rev_parse(&object_ref("abc")).unwrap().is_none());
    }

    /// An object from before sites were recorded has none, and a
    /// site with none named still edits and deletes it: only a create
    /// needs the name.
    #[test]
    fn an_object_with_no_site_reads_as_none_and_gains_none() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut store, _fsck) = open_store(tmp.path());
        store
            .create("gage::test", "1", "abc", &body("one"), "test")
            .unwrap();
        let old = without_site(&store, "abc");
        store.set_site_for_test(None);
        let current = store.read_object(&old).unwrap();
        assert_eq!(current.header.site, None);

        let EditOutcome::Written(edited) = store.edit(&current, &body("two"), "test").unwrap()
        else {
            panic!("the content changed");
        };
        assert!(!tree_names(&store, &edited).contains(&"site".to_string()));
        let edited = store.read_object(&edited).unwrap();
        assert_eq!(edited.header.site, None);

        let tomb = store.delete(&edited, "test").unwrap();
        assert_eq!(
            tree_names(&store, &tomb),
            vec!["created", "deleted", "id", "modified", "type"]
        );
    }
}
