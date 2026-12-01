//! Note objects: `gage::note 1`, reached through [`NoteStore`].
//!
//! Content is `attrs.json` (name, author, target URL, and the optional
//! spec fields), the value as `value.txt` (plain text) or `value.json`
//! (structured), and, when a target is given, `target.link` naming
//! the target's commit. Tree construction, commit parents, edits, and
//! tombstones are the generic object model's job; see
//! [`crate::object`].
//!
//! `attrs.key` is the identity a scan's write gave the note so that a
//! later write under the same key replaces the note or leaves it in
//! place. Unlike the key of an issue or an attachment (see
//! [`crate::key`]), a note's key has no ref and nothing makes it
//! unique: it is an indexed attribute a write looks up. A fetch or two
//! scans at once can leave two live notes under one key. A lookup
//! takes the most recently modified, and a replacement deletes the
//! others at apply, so a key names one live note after any
//! replacement.

use std::fs;
use std::path::Path;

use gage_core::uuid::new_uuid;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::index::{ObjectQuery, Order, SelectedTip};
use crate::object::{
    EditOutcome, FIRST_PARENT_FILE, Object, ObjectTree, object_ref, recognized_as,
    require_target_commit, require_type, resolve_target,
};
use crate::{Store, StoreError};

pub const OBJECT_TYPE: &str = "gage::note";
pub(crate) const OBJECT_VERSION: &str = "1";
/// Attribute paths the index extracts from a note's `attrs.json`.
pub(crate) const INDEXED_ATTRS: &[&str] = &["name", "work_id", "key"];
const TEXT_VALUE_FILE: &str = "value.txt";
const JSON_VALUE_FILE: &str = "value.json";
const TARGET_LINK: &str = "target.link";
const ATTRS_FILE: &str = "attrs.json";
/// Scan directory only: present when the note was written as a
/// replacement, so apply deletes every other live note under its key.
/// The commit it replaces, when one existed at the write, is in
/// `first-parent` beside it.
const REPLACE_FILE: &str = "replace";
/// The files this type writes beside `attrs.json`. An edit keeps a
/// file under any other name.
pub(crate) const CONTENT_FILES: &[&str] = &[TEXT_VALUE_FILE, JSON_VALUE_FILE, TARGET_LINK];

/// Note operations over an opened store.
pub struct NoteStore<'a> {
    store: &'a Store,
}

impl<'a> From<&'a Store> for NoteStore<'a> {
    fn from(store: &'a Store) -> Self {
        NoteStore { store }
    }
}

/// A note's value: plain text in `value.txt` or structured data in
/// `value.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoteValue {
    Text(String),
    Json(JsonValue),
}

/// Input to [`NoteStore::create`]. Every string is stored verbatim; the
/// caller is responsible for producing `author` in the `user:` or
/// `task:` URL form.
pub struct NoteInput<'a> {
    pub name: &'a str,
    pub value: NoteValue,
    pub author: &'a str,
    /// A Gage URL under an object scheme with a full id, e.g.
    /// `session:<id>#12-20` or `note:<id>`. The object must exist and
    /// be live, its type must match the scheme, and only `session:`
    /// accepts a fragment, which must be a line selection.
    pub target: Option<&'a str>,
    /// Writer-defined payload, stored and returned verbatim. Has no
    /// Gage schema.
    pub metadata: Option<JsonValue>,
    /// The key under which a scan's `carry_forward_notes(key)`
    /// links this note. `None` means no scan carries it by key.
    pub work_id: Option<&'a str>,
    /// The identity a later write replaces or keeps the note under.
    /// `None` means no write ever matches the note. Stored verbatim
    /// and not checked: a note's key is not a ref name.
    pub key: Option<&'a str>,
}

/// Input to [`NoteStore::edit`]. Every field is optional; `None`
/// keeps the note's current value. The author is never changed.
#[derive(Default)]
pub struct NoteEdit<'a> {
    pub name: Option<&'a str>,
    pub value: Option<NoteValue>,
    /// A new target as a full Gage URL, validated as on `create`.
    /// The existing target cannot be cleared.
    pub target: Option<&'a str>,
}

/// A single note read from the store, projected into the fields the
/// list view needs.
#[derive(Debug, PartialEq, Eq)]
pub struct NoteRecord {
    pub id: String,
    pub name: String,
    pub value: NoteValue,
    pub author: String,
    /// The target URL from `attrs.target`, with the full id.
    pub target: Option<String>,
    pub metadata: Option<JsonValue>,
    /// The scan the note was written during, from `attrs.scan`
    pub scan: Option<String>,
    /// The work id, from `attrs.work_id`
    pub work_id: Option<String>,
    /// The replace key, from `attrs.key`
    pub key: Option<String>,
    /// From the `created` blob: milliseconds since the Unix epoch.
    pub created_ms: i64,
    /// From the `modified` blob: milliseconds since the Unix epoch.
    pub modified_ms: i64,
}

/// Everything a `show` view needs about one note.
#[derive(Debug, PartialEq, Eq)]
pub struct NoteFull {
    pub id: String,
    pub name: String,
    pub value: NoteValue,
    pub author: String,
    /// The target URL from `attrs.target`, with the full id.
    pub target: Option<String>,
    pub metadata: Option<JsonValue>,
    /// The scan the note was written during, from `attrs.scan`
    pub scan: Option<String>,
    /// The work id, from `attrs.work_id`
    pub work_id: Option<String>,
    /// The replace key, from `attrs.key`
    pub key: Option<String>,
    /// The commit `target.link` names; `None` when the note has no
    /// target.
    pub target_commit: Option<String>,
    pub created_ms: i64,
    /// The site that created the object; none when it records none,
    /// and for a note in a scan directory, which is no object yet
    pub site: Option<String>,
    pub modified_ms: i64,
}

/// The `attrs.json` shape. A line selection is part of the target
/// URL's fragment, not a field of its own.
#[derive(Deserialize, Serialize)]
struct NoteAttrs {
    name: String,
    author: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metadata: Option<JsonValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<String>,
}

impl NoteStore<'_> {
    /// Create a note. Returns the new note's id.
    pub fn create(&self, input: NoteInput) -> Result<String, StoreError> {
        self.store.require_local()?;
        let target_sha = match input.target {
            Some(url) => Some(resolve_target(self.store, url)?),
            None => None,
        };
        let attrs = NoteAttrs {
            name: input.name.to_string(),
            author: input.author.to_string(),
            target: input.target.map(String::from),
            metadata: input.metadata,
            scan: None,
            work_id: input.work_id.map(String::from),
            key: input.key.map(String::from),
        };
        let tree = build_tree(&attrs, &input.value, target_sha)?;
        let id = new_uuid();
        let message = format!("note: {}", input.name);
        self.store
            .create(OBJECT_TYPE, OBJECT_VERSION, &id, &tree, &message)?;
        Ok(id)
    }

    /// Write a note as a tree under `dir` in a scan directory, the
    /// object tree the note will carry, for the scan to create at
    /// apply. `id` is the
    /// note's id, `scan` the writing scan's id, and `target_commit`,
    /// when given, the commit `target.link` names in place of the
    /// target's tip: a scan links the version it read. The target is
    /// validated as on [`NoteStore::create`], except that a target
    /// this store holds no ref for is accepted when `target_commit` is
    /// a live commit of it: a scan of sessions fetched from a remote
    /// targets sessions the store holds only under tracking refs.
    pub fn write_to_dir(
        &self,
        dir: &Path,
        id: &str,
        input: &NoteInput,
        scan: &str,
        target_commit: Option<&str>,
    ) -> Result<(), StoreError> {
        let _ = id;
        self.write_dir(dir, input, scan, target_commit, None)
    }

    /// Write a note as [`NoteStore::write_to_dir`] does and mark it a
    /// replacement under its key: apply deletes every other live note
    /// carrying the key. `prev` is the commit of the live note the
    /// write replaces, when one exists; `dir` is then named by that
    /// note's id, and apply writes the tree as its next commit.
    pub fn write_replace_to_dir(
        &self,
        dir: &Path,
        input: &NoteInput,
        scan: &str,
        target_commit: Option<&str>,
        prev: Option<&str>,
    ) -> Result<(), StoreError> {
        self.write_dir(dir, input, scan, target_commit, Some(prev))
    }

    /// The tree of a note under `dir`. `replace` is `None` for a plain
    /// write and otherwise the commit the write replaces, if any.
    fn write_dir(
        &self,
        dir: &Path,
        input: &NoteInput,
        scan: &str,
        target_commit: Option<&str>,
        replace: Option<Option<&str>>,
    ) -> Result<(), StoreError> {
        let link = match input.target {
            Some(url) => match (resolve_target(self.store, url), target_commit) {
                (Ok(tip), commit) => Some(commit.map_or(tip, String::from)),
                (Err(StoreError::TargetNotFound(_)), Some(commit)) => {
                    require_target_commit(self.store, url, commit)?;
                    Some(commit.to_string())
                }
                (Err(e), _) => return Err(e),
            },
            None => None,
        };
        let attrs = NoteAttrs {
            name: input.name.to_string(),
            author: input.author.to_string(),
            target: input.target.map(String::from),
            metadata: input.metadata.clone(),
            scan: Some(scan.to_string()),
            work_id: input.work_id.map(String::from),
            key: input.key.map(String::from),
        };
        let tree = build_tree(&attrs, &input.value, link)?;
        let write = |name: &str, bytes: &[u8]| -> Result<(), StoreError> {
            fs::write(dir.join(name), bytes).map_err(|e| StoreError::Write {
                path: dir.join(name),
                source: e,
            })
        };
        fs::create_dir_all(dir).map_err(|e| StoreError::Write {
            path: dir.to_path_buf(),
            source: e,
        })?;
        let mut json = serde_json::to_string(&tree.attrs)
            .map_err(|e| StoreError::Parse(format!("note attrs encode: {e}")))?;
        json.push('\n');
        write(ATTRS_FILE, json.as_bytes())?;
        for (name, bytes) in &tree.blobs {
            write(name, bytes)?;
        }
        for (name, shas) in &tree.links {
            let content: String = shas.iter().map(|s| format!("{s}\n")).collect();
            write(name, content.as_bytes())?;
        }
        if let Some(prev) = replace {
            write(REPLACE_FILE, b"")?;
            if let Some(sha) = prev {
                write(FIRST_PARENT_FILE, format!("{sha}\n").as_bytes())?;
            }
        }
        Ok(())
    }

    /// Apply the note under `dir`: create it, or when the tree
    /// replaces a live note, write it as that note's next commit. A
    /// replacement then deletes every other live note under its key.
    /// The directory name is the note's id. Idempotent: a created note
    /// whose ref already exists is not rewritten, and a replacement
    /// whose content the note already holds writes nothing. Returns
    /// `(id, commit SHA)`.
    pub fn apply_from_dir(&self, dir: &Path) -> Result<(String, String), StoreError> {
        let record = read_note_dir(dir)?;
        let tree = build_tree(&record.attrs, &record.value, record.target_commit)?;
        let sha = match &record.replaces {
            Some(_) => {
                let object = self.store.resolve_typed(&record.id, OBJECT_TYPE)?;
                let message = format!("note replace: {}", record.attrs.name);
                match self.store.edit(&object, &tree, &message)? {
                    EditOutcome::Written(sha) => sha,
                    EditOutcome::Unchanged => object.commit_sha,
                }
            }
            None => match self.store.rev_parse(&object_ref(&record.id))? {
                Some(sha) => sha,
                None => {
                    let message = format!("note: {}", record.attrs.name);
                    self.store
                        .create(OBJECT_TYPE, OBJECT_VERSION, &record.id, &tree, &message)?
                }
            },
        };
        if record.replace
            && let Some(key) = &record.attrs.key
        {
            for tip in self.query().key(key).tips()? {
                if tip.id != record.id {
                    self.delete(&tip.id)?;
                }
            }
        }
        Ok((record.id, sha))
    }

    /// The commit a note directory written by
    /// [`NoteStore::write_replace_to_dir`] replaces, when it names one.
    pub fn replaced_in_dir(&self, dir: &Path) -> Result<Option<String>, StoreError> {
        read_first_parent(dir)
    }

    /// The live note carrying `key` with its commit: the most recently
    /// modified when several carry it, or `None` when none does.
    pub fn live_under_key(&self, key: &str) -> Result<Option<(NoteFull, String)>, StoreError> {
        let tips = self
            .query()
            .key(key)
            .order(Order::ModifiedDesc)
            .limit(1)
            .tips()?;
        match tips.into_iter().next() {
            Some(tip) => Ok(Some((self.at_commit(&tip.sha)?, tip.sha))),
            None => Ok(None),
        }
    }

    /// Read the note [`NoteStore::write_to_dir`] wrote under `dir`, as
    /// a active scan reads its own notes before apply. The note has
    /// no commit yet, so `created_ms` and `modified_ms` are the time
    /// it was written.
    pub fn read_from_dir(&self, dir: &Path) -> Result<NoteFull, StoreError> {
        let record = read_note_dir(dir)?;
        let written_ms = fs::metadata(dir.join(ATTRS_FILE))
            .and_then(|m| m.modified())
            .map_err(|e| StoreError::Write {
                path: dir.join(ATTRS_FILE),
                source: e,
            })?
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        Ok(NoteFull {
            id: record.id,
            name: record.attrs.name,
            value: record.value,
            author: record.attrs.author,
            target: record.attrs.target,
            metadata: record.attrs.metadata,
            scan: record.attrs.scan,
            work_id: record.attrs.work_id,
            key: record.attrs.key,
            target_commit: record.target_commit,
            created_ms: written_ms,
            site: None,
            modified_ms: written_ms,
        })
    }

    /// Look up one note by full id or unique prefix.
    ///
    /// Returns [`StoreError::ObjectNotFound`] when no object matches,
    /// [`StoreError::AmbiguousId`] when more than one does, and
    /// [`StoreError::WrongType`] when the match is not a note.
    pub fn get(&self, id_or_prefix: &str) -> Result<NoteFull, StoreError> {
        let object = self.store.resolve_typed(id_or_prefix, OBJECT_TYPE)?;
        decode_full(&object)
    }

    /// Read the note at the given commit SHA.
    pub fn at_commit(&self, commit_sha: &str) -> Result<NoteFull, StoreError> {
        decode_full(&self.store.read_object(commit_sha)?)
    }

    /// Every live note, newest created first, read lazily.
    pub fn iter(
        &self,
    ) -> Result<impl Iterator<Item = Result<NoteRecord, StoreError>> + '_, StoreError> {
        self.query().iter()
    }

    /// Start a selection over notes.
    pub fn query(&self) -> NoteQuery<'_> {
        NoteQuery {
            store: self.store,
            query: ObjectQuery::new(OBJECT_TYPE),
        }
    }

    /// Edit an existing note. Fields left `None` in `edit` keep their
    /// current values; a new target is validated and re-linked, and an
    /// unchanged target keeps the commit it was linked at. Returns the
    /// resolved id.
    pub fn edit(&self, id_or_prefix: &str, edit: NoteEdit) -> Result<String, StoreError> {
        let object = self.store.resolve_typed(id_or_prefix, OBJECT_TYPE)?;
        let (mut attrs, current_value) = decode_content(&object)?;
        if let Some(name) = edit.name {
            attrs.name = name.to_string();
        }
        let value = edit.value.unwrap_or(current_value);
        let target_commit = match edit.target {
            Some(url) => {
                let sha = resolve_target(self.store, url)?;
                attrs.target = Some(url.to_string());
                Some(sha)
            }
            None => target_commit(&object)?,
        };
        let tree = build_tree(&attrs, &value, target_commit)?;
        let message = format!("note edit: {}", attrs.name);
        match self.store.edit(&object, &tree, &message)? {
            EditOutcome::Unchanged | EditOutcome::Written(_) => Ok(object.header.id),
        }
    }

    /// Delete a note by writing a parentless tombstone commit. Returns
    /// the resolved id.
    pub fn delete(&self, id_or_prefix: &str) -> Result<String, StoreError> {
        let object = self.store.resolve_typed(id_or_prefix, OBJECT_TYPE)?;
        let (attrs, _) = decode_content(&object)?;
        let message = format!("note delete: {}", attrs.name);
        self.store.delete(&object, &message)?;
        Ok(object.header.id)
    }
}

/// A selection over notes: filters on the indexed attributes, an
/// order, and a limit. `iter` reads matching notes one at a time.
pub struct NoteQuery<'a> {
    store: &'a Store,
    query: ObjectQuery,
}

impl<'a> NoteQuery<'a> {
    /// Select notes whose `name` equals `name`.
    pub fn name(mut self, name: &str) -> Self {
        self.query.attrs.push(("name", name.to_string()));
        self
    }

    /// Select notes whose work id equals `key`.
    pub fn work_id(mut self, key: &str) -> Self {
        self.query.attrs.push(("work_id", key.to_string()));
        self
    }

    /// Select notes whose replace key equals `key`.
    pub fn key(mut self, key: &str) -> Self {
        self.query.attrs.push(("key", key.to_string()));
        self
    }

    pub fn order(mut self, order: Order) -> Self {
        self.query.order = order;
        self
    }

    pub fn limit(mut self, limit: usize) -> Self {
        self.query.limit = Some(limit);
        self
    }

    /// The number of notes the selection matches, ignoring any limit.
    /// Served by the index; no object is read.
    pub fn count(&self) -> Result<usize, StoreError> {
        let unlimited = ObjectQuery {
            limit: None,
            ..self.query.clone()
        };
        Ok(self.store.select(&unlimited)?.len())
    }

    /// The matching tips, in query order, without reading any object.
    pub fn tips(self) -> Result<Vec<SelectedTip>, StoreError> {
        self.store.select(&self.query)
    }

    /// Run the selection. Matching tips are resolved by the index in
    /// one step; each note is read from the repository as the iterator
    /// advances.
    pub fn iter(
        self,
    ) -> Result<impl Iterator<Item = Result<NoteRecord, StoreError>> + 'a, StoreError> {
        let store = self.store;
        let tips = store.select(&self.query)?;
        Ok(tips.into_iter().map(move |tip| {
            let object = store.read_object(&tip.sha)?;
            let full = decode_full(&object)?;
            Ok(NoteRecord {
                id: full.id,
                name: full.name,
                value: full.value,
                author: full.author,
                target: full.target,
                metadata: full.metadata,
                scan: full.scan,
                work_id: full.work_id,
                key: full.key,
                created_ms: full.created_ms,
                modified_ms: full.modified_ms,
            })
        }))
    }
}

/// `value` reduced to the members `NoteAttrs` names.
pub(crate) fn recognized_attrs(value: &JsonValue) -> Option<JsonValue> {
    recognized_as::<NoteAttrs>(value)
}

fn build_tree(
    attrs: &NoteAttrs,
    value: &NoteValue,
    target_commit: Option<String>,
) -> Result<ObjectTree, StoreError> {
    let mut tree = ObjectTree {
        attrs: Some(
            serde_json::to_value(attrs)
                .map_err(|e| StoreError::Parse(format!("note attrs encode: {e}")))?,
        ),
        ..ObjectTree::default()
    };
    let (file, bytes) = match value {
        NoteValue::Text(text) => (TEXT_VALUE_FILE, text.as_bytes().to_vec()),
        NoteValue::Json(json) => {
            let mut bytes = serde_json::to_vec(json)
                .map_err(|e| StoreError::Parse(format!("note value encode: {e}")))?;
            bytes.push(b'\n');
            (JSON_VALUE_FILE, bytes)
        }
    };
    tree.blobs.insert(file.to_string(), bytes);
    if let Some(sha) = target_commit {
        tree.links.insert(TARGET_LINK.to_string(), vec![sha]);
    }
    Ok(tree)
}

/// A note's files in a scan directory, decoded.
struct NoteDir {
    id: String,
    attrs: NoteAttrs,
    value: NoteValue,
    target_commit: Option<String>,
    /// Whether the note was written as a replacement under its key
    replace: bool,
    /// The commit the note replaces, when it replaces a live note
    replaces: Option<String>,
}

/// The commit in a note directory's `first-parent` file, when present.
fn read_first_parent(dir: &Path) -> Result<Option<String>, StoreError> {
    match fs::read_to_string(dir.join(FIRST_PARENT_FILE)) {
        Ok(text) => Ok(Some(text.trim().to_string()).filter(|s| !s.is_empty())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(StoreError::Write {
            path: dir.join(FIRST_PARENT_FILE),
            source: e,
        }),
    }
}

/// Decode the files [`NoteStore::write_to_dir`] wrote under `dir`. The
/// directory name is the note's id.
fn read_note_dir(dir: &Path) -> Result<NoteDir, StoreError> {
    let id = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| StoreError::InvalidPath {
            path: dir.display().to_string(),
            reason: "a note directory is named by its id".to_string(),
        })?;
    let read = |name: &str| -> Result<Option<Vec<u8>>, StoreError> {
        match fs::read(dir.join(name)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(StoreError::Write {
                path: dir.join(name),
                source: e,
            }),
        }
    };
    let attrs_bytes = read(ATTRS_FILE)?
        .ok_or_else(|| StoreError::Parse(format!("note dir {id}: missing {ATTRS_FILE}")))?;
    let attrs: NoteAttrs = serde_json::from_slice(&attrs_bytes)
        .map_err(|e| StoreError::Parse(format!("note dir {id} {ATTRS_FILE}: {e}")))?;
    let value = if let Some(bytes) = read(TEXT_VALUE_FILE)? {
        NoteValue::Text(
            String::from_utf8(bytes)
                .map_err(|e| StoreError::Parse(format!("note dir {id} {TEXT_VALUE_FILE}: {e}")))?,
        )
    } else if let Some(bytes) = read(JSON_VALUE_FILE)? {
        NoteValue::Json(
            serde_json::from_slice(&bytes)
                .map_err(|e| StoreError::Parse(format!("note dir {id} {JSON_VALUE_FILE}: {e}")))?,
        )
    } else {
        return Err(StoreError::Parse(format!(
            "note dir {id}: missing {TEXT_VALUE_FILE} or {JSON_VALUE_FILE}"
        )));
    };
    let target_commit = match read(TARGET_LINK)? {
        Some(bytes) => {
            let shas: Vec<String> = String::from_utf8_lossy(&bytes)
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect();
            Some(single_target(shas, &format!("note dir {id}"))?)
        }
        None => None,
    };
    let replace = dir.join(REPLACE_FILE).exists();
    let replaces = read_first_parent(dir)?;
    Ok(NoteDir {
        id,
        attrs,
        value,
        target_commit,
        replace,
        replaces,
    })
}

/// The one commit a note's `target.link` names, or `None` when the
/// note has no such file.
fn target_commit(object: &Object) -> Result<Option<String>, StoreError> {
    match object.tree.links.get(TARGET_LINK) {
        Some(shas) => Ok(Some(single_target(
            shas.clone(),
            &format!("note {}", object.commit_sha),
        )?)),
        None => Ok(None),
    }
}

/// A note is about one object, so its `target.link` names one commit.
fn single_target(mut shas: Vec<String>, what: &str) -> Result<String, StoreError> {
    match shas.len() {
        1 => Ok(shas.remove(0)),
        n => Err(StoreError::Parse(format!(
            "{what} {TARGET_LINK}: expected one commit, found {n}"
        ))),
    }
}

fn decode_full(object: &Object) -> Result<NoteFull, StoreError> {
    let (attrs, value) = decode_content(object)?;
    Ok(NoteFull {
        id: object.header.id.clone(),
        name: attrs.name,
        value,
        author: attrs.author,
        target: attrs.target,
        metadata: attrs.metadata,
        scan: attrs.scan,
        work_id: attrs.work_id,
        key: attrs.key,
        target_commit: target_commit(object)?,
        created_ms: marker_ms(object, "created", object.header.created_ms)?,
        site: object.header.site.clone(),
        modified_ms: marker_ms(object, "modified", object.header.modified_ms)?,
    })
}

fn decode_content(object: &Object) -> Result<(NoteAttrs, NoteValue), StoreError> {
    require_type(object, OBJECT_TYPE)?;
    let id = &object.header.id;
    let attrs_value = object
        .tree
        .attrs
        .clone()
        .ok_or_else(|| StoreError::Parse(format!("note {id}: missing attrs.json")))?;
    let attrs: NoteAttrs = serde_json::from_value(attrs_value)
        .map_err(|e| StoreError::Parse(format!("note {id} attrs.json: {e}")))?;
    let value = if let Some(bytes) = object.tree.blobs.get(TEXT_VALUE_FILE) {
        NoteValue::Text(
            String::from_utf8(bytes.clone())
                .map_err(|e| StoreError::Parse(format!("note {id} {TEXT_VALUE_FILE}: {e}")))?,
        )
    } else if let Some(bytes) = object.tree.blobs.get(JSON_VALUE_FILE) {
        NoteValue::Json(
            serde_json::from_slice(bytes)
                .map_err(|e| StoreError::Parse(format!("note {id} {JSON_VALUE_FILE}: {e}")))?,
        )
    } else {
        return Err(StoreError::Parse(format!(
            "note {id}: missing {TEXT_VALUE_FILE} or {JSON_VALUE_FILE}"
        )));
    };
    Ok((attrs, value))
}

fn marker_ms(object: &Object, name: &str, value: Option<i64>) -> Result<i64, StoreError> {
    value.ok_or_else(|| StoreError::Parse(format!("note {}: missing {name}", object.header.id)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{git_in, run};
    use crate::test_support::open_store;
    use crate::{DatasetStore, SessionStore};

    fn cat_file(store: &Store, spec: &str) -> String {
        run(git_in(store.path(), ["cat-file", "-p", spec])).unwrap()
    }

    fn rev_parse(store: &Store, id: &str) -> String {
        store.rev_parse(&object_ref(id)).unwrap().unwrap()
    }

    fn note(store: &Store, name: &str, value: &str, target: Option<&str>) -> String {
        NoteStore::from(store)
            .create(NoteInput {
                name,
                value: NoteValue::Text(value.to_string()),
                author: "user:test",
                target,
                metadata: None,
                work_id: None,
                key: None,
            })
            .unwrap()
    }

    fn session(store: &Store, native_id: &str) -> String {
        use crate::session::tests::{FakeDriver, fake};
        SessionStore::from(store)
            .add(
                &FakeDriver,
                &mut fake(native_id, &[("session.jsonl", "{}\n")]),
            )
            .unwrap()
            .id
    }

    #[test]
    fn create_writes_ref_tree_and_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());

        let id = note(&store, "comment", "looks fine", None);
        assert_eq!(id.len(), 26);

        let ref_path = object_ref(&id);
        let commit_sha = rev_parse(&store, &id);
        let commit = cat_file(&store, &commit_sha);
        assert!(
            commit.contains("author gage <noreply@gage.localhost>"),
            "{commit}"
        );
        assert!(
            commit.contains("committer gage <noreply@gage.localhost>"),
            "{commit}"
        );
        assert!(commit.contains("\nnote: comment"), "{commit}");
        assert!(!commit.contains("\nparent "), "{commit}");

        let listing = run(git_in(store.path(), ["ls-tree", "--name-only", &ref_path])).unwrap();
        let names: Vec<&str> = listing.lines().collect();
        assert_eq!(
            names,
            vec![
                "attrs.json",
                "created",
                "id",
                "modified",
                "site",
                "type",
                "value.txt"
            ]
        );
        assert_eq!(
            cat_file(&store, &format!("{ref_path}:type")),
            "gage::note 1\n"
        );
        assert_eq!(
            cat_file(&store, &format!("{ref_path}:id")),
            format!("{id}\n")
        );
        assert_eq!(
            cat_file(&store, &format!("{ref_path}:attrs.json")),
            "{\"author\":\"user:test\",\"name\":\"comment\"}\n"
        );
        assert_eq!(
            cat_file(&store, &format!("{ref_path}:value.txt")),
            "looks fine"
        );
    }

    #[test]
    fn create_writes_target_link_when_target_given() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());

        let first = note(&store, "root", "v", None);
        let first_commit = rev_parse(&store, &first);
        let second = note(&store, "reply", "v2", Some(&format!("note:{first}")));

        let target_content = cat_file(&store, &format!("{}:target.link", object_ref(&second)));
        assert_eq!(target_content, format!("{first_commit}\n"));

        let commit = cat_file(&store, &rev_parse(&store, &second));
        assert!(
            commit.contains(&format!("parent {first_commit}")),
            "{commit}"
        );
    }

    fn create_with_target(store: &Store, target: &str) -> Result<String, StoreError> {
        NoteStore::from(store).create(NoteInput {
            name: "n",
            value: NoteValue::Text("v".into()),
            author: "user:test",
            target: Some(target),
            metadata: None,
            work_id: None,
            key: None,
        })
    }

    #[test]
    fn create_rejects_target_missing_scheme() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        assert!(matches!(
            create_with_target(&store, "abc").unwrap_err(),
            StoreError::BadUrl(t) if t == "abc"
        ));
    }

    #[test]
    fn create_rejects_target_pointing_at_missing_ref() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        assert!(matches!(
            create_with_target(&store, "note:doesnotexist").unwrap_err(),
            StoreError::TargetNotFound(t) if t == "note:doesnotexist"
        ));
    }

    #[test]
    fn create_rejects_target_of_another_type() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let dataset = DatasetStore::from(&store).create().unwrap();
        assert!(matches!(
            create_with_target(&store, &format!("note:{dataset}")).unwrap_err(),
            StoreError::WrongType { id, expected, actual }
                if id == dataset && expected == "gage::note" && actual == "gage::dataset"
        ));
        // The scheme is what fixes the expected type
        assert!(create_with_target(&store, &format!("dataset:{dataset}")).is_ok());
    }

    #[test]
    fn create_rejects_deleted_target() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let gone = note(&store, "gone", "v", None);
        NoteStore::from(&store).delete(&gone).unwrap();
        assert!(matches!(
            create_with_target(&store, &format!("note:{gone}")).unwrap_err(),
            StoreError::ObjectDeleted(id) if id == gone
        ));
    }

    #[test]
    fn session_target_carries_line_selection_and_others_refuse_fragments() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let session_id = session(&store, "s1");
        let session_commit = rev_parse(&store, &session_id);
        let target = format!("session:{session_id}#12-20,31");

        let id = create_with_target(&store, &target).unwrap();
        let full = NoteStore::from(&store).get(&id).unwrap();
        assert_eq!(full.target.as_deref(), Some(target.as_str()));
        assert_eq!(full.target_commit, Some(session_commit.clone()));
        let attrs = cat_file(&store, &format!("{}:attrs.json", object_ref(&id)));
        assert!(
            attrs.contains(&format!("\"target\":\"{target}\"")),
            "{attrs}"
        );

        assert!(matches!(
            create_with_target(&store, &format!("session:{session_id}#0")).unwrap_err(),
            StoreError::BadLineSelection(f) if f == "0"
        ));
        let other = note(&store, "n", "v", None);
        let bad = format!("note:{other}#1");
        assert!(matches!(
            create_with_target(&store, &bad).unwrap_err(),
            StoreError::BadTarget(t) if t == bad
        ));
        assert!(create_with_target(&store, &format!("session:{session_id}")).is_ok());
    }

    #[test]
    fn edit_changes_name_and_target_and_keeps_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let notes = NoteStore::from(&store);
        let first = note(&store, "root", "v", None);
        let session_id = session(&store, "s1");
        let id = note(&store, "comment", "hello", Some(&format!("note:{first}")));

        // Name only: value and target stay
        notes
            .edit(
                &id,
                NoteEdit {
                    name: Some("summary"),
                    ..NoteEdit::default()
                },
            )
            .unwrap();
        let full = notes.get(&id).unwrap();
        assert_eq!(full.name, "summary");
        assert_eq!(full.value, NoteValue::Text("hello".into()));
        assert_eq!(
            full.target.as_deref(),
            Some(format!("note:{first}").as_str())
        );
        assert_eq!(full.target_commit, Some(rev_parse(&store, &first)));

        // Target only: re-linked to the new object's commit
        let target = format!("session:{session_id}#3");
        notes
            .edit(
                &id,
                NoteEdit {
                    target: Some(&target),
                    ..NoteEdit::default()
                },
            )
            .unwrap();
        let full = notes.get(&id).unwrap();
        assert_eq!(full.name, "summary");
        assert_eq!(full.target.as_deref(), Some(target.as_str()));
        assert_eq!(full.target_commit, Some(rev_parse(&store, &session_id)));
        let commit = cat_file(&store, &rev_parse(&store, &id));
        assert!(commit.contains("\nnote edit: summary"), "{commit}");

        // A bad target changes nothing
        let tip = rev_parse(&store, &id);
        assert!(matches!(
            notes
                .edit(
                    &id,
                    NoteEdit {
                        target: Some("note:missing"),
                        ..NoteEdit::default()
                    },
                )
                .unwrap_err(),
            StoreError::TargetNotFound(_)
        ));
        assert_eq!(rev_parse(&store, &id), tip);
    }

    /// `metadata` is written to `attrs.json` verbatim and comes back
    /// on both the full and the list record; a note without it reads
    /// as `None`.
    #[test]
    fn metadata_round_trips_through_attrs() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let notes = NoteStore::from(&store);
        let metadata = serde_json::json!({"model": "m", "lines": [1, 2]});
        let with = notes
            .create(NoteInput {
                name: "summary",
                value: NoteValue::Text("t".into()),
                author: "user:test",
                target: None,
                metadata: Some(metadata.clone()),
                work_id: None,
                key: None,
            })
            .unwrap();
        let without = notes
            .create(NoteInput {
                name: "summary",
                value: NoteValue::Text("t".into()),
                author: "user:test",
                target: None,
                metadata: None,
                work_id: None,
                key: None,
            })
            .unwrap();

        assert_eq!(notes.get(&with).unwrap().metadata, Some(metadata.clone()));
        assert_eq!(notes.get(&without).unwrap().metadata, None);
        let listed: Vec<NoteRecord> = notes.iter().unwrap().map(Result::unwrap).collect();
        let by_id = |id: &str| listed.iter().find(|n| n.id == id).unwrap();
        assert_eq!(by_id(&with).metadata, Some(metadata));
        assert_eq!(by_id(&without).metadata, None);
    }

    #[test]
    fn json_value_round_trips_through_value_json() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let notes = NoteStore::from(&store);
        let json = serde_json::json!({"score": 3, "tags": ["a", "b"]});
        let id = notes
            .create(NoteInput {
                name: "rating",
                value: NoteValue::Json(json.clone()),
                author: "user:test",
                target: None,
                metadata: None,
                work_id: None,
                key: None,
            })
            .unwrap();
        let listing = run(git_in(
            store.path(),
            ["ls-tree", "--name-only", &object_ref(&id)],
        ))
        .unwrap();
        assert_eq!(
            listing.lines().collect::<Vec<_>>(),
            vec![
                "attrs.json",
                "created",
                "id",
                "modified",
                "site",
                "type",
                "value.json"
            ]
        );
        assert_eq!(notes.get(&id).unwrap().value, NoteValue::Json(json));

        // An edit may switch the value's form; the old file goes away
        notes
            .edit(
                &id,
                NoteEdit {
                    value: Some(NoteValue::Text("plain".into())),
                    ..NoteEdit::default()
                },
            )
            .unwrap();
        let listing = run(git_in(
            store.path(),
            ["ls-tree", "--name-only", &object_ref(&id)],
        ))
        .unwrap();
        assert!(
            listing.contains("value.txt") && !listing.contains("value.json"),
            "{listing}"
        );
        assert_eq!(
            notes.get(&id).unwrap().value,
            NoteValue::Text("plain".into())
        );
    }

    #[test]
    fn list_returns_notes_only() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());

        let first = note(&store, "a", "one", None);
        let second = note(&store, "b", "two", None);
        DatasetStore::from(&store).create().unwrap();

        let records: Vec<NoteRecord> = NoteStore::from(&store)
            .iter()
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(records.len(), 2);
        let ids: Vec<&str> = records.iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&first.as_str()));
        assert!(ids.contains(&second.as_str()));
        for r in &records {
            assert!(r.created_ms > 0);
            assert_eq!(r.created_ms, r.modified_ms);
            assert_eq!(r.author, "user:test");
        }
    }

    #[test]
    fn get_returns_full_record() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let root = note(&store, "root", "v", None);
        let root_commit = rev_parse(&store, &root);
        let id = note(
            &store,
            "reply",
            "hello\nworld",
            Some(&format!("note:{root}")),
        );

        let full = NoteStore::from(&store).get(&id[..8]).unwrap();
        assert_eq!(full.id, id);
        assert_eq!(full.name, "reply");
        assert_eq!(full.value, NoteValue::Text("hello\nworld".into()));
        assert_eq!(full.author, "user:test");
        assert_eq!(full.target_commit, Some(root_commit));
        assert_eq!(full.created_ms, full.modified_ms);
    }

    #[test]
    fn get_rejects_other_types() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let dataset = DatasetStore::from(&store).create().unwrap();
        assert!(matches!(
            NoteStore::from(&store).get(&dataset).unwrap_err(),
            StoreError::WrongType { actual, .. } if actual == "gage::dataset"
        ));
    }

    #[test]
    fn create_writes_created_and_modified_blobs() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());

        let before = gage_core::datetime::now_ms();
        let id = note(&store, "n", "v", None);
        let after = gage_core::datetime::now_ms();

        let ref_path = object_ref(&id);
        let created = cat_file(&store, &format!("{ref_path}:created"))
            .trim()
            .parse::<i64>()
            .unwrap();
        let modified = cat_file(&store, &format!("{ref_path}:modified"))
            .trim()
            .parse::<i64>()
            .unwrap();
        assert_eq!(created, modified);
        assert!((before..=after).contains(&created));
    }

    #[test]
    fn edit_preserves_created_and_bumps_modified() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());

        let id = note(&store, "n", "v", None);
        let ref_path = object_ref(&id);
        let created_before = cat_file(&store, &format!("{ref_path}:created"));
        let modified_before = cat_file(&store, &format!("{ref_path}:modified"))
            .trim()
            .parse::<i64>()
            .unwrap();

        std::thread::sleep(std::time::Duration::from_millis(2));
        NoteStore::from(&store)
            .edit(
                &id,
                NoteEdit {
                    value: Some(NoteValue::Text("v2".into())),
                    ..NoteEdit::default()
                },
            )
            .unwrap();

        let created_after = cat_file(&store, &format!("{ref_path}:created"));
        let modified_after = cat_file(&store, &format!("{ref_path}:modified"))
            .trim()
            .parse::<i64>()
            .unwrap();
        assert_eq!(created_before, created_after);
        assert!(modified_after > modified_before);
    }

    #[test]
    fn iter_of_empty_store_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        assert_eq!(NoteStore::from(&store).iter().unwrap().count(), 0);
    }

    #[test]
    fn query_filters_by_name_and_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let notes = NoteStore::from(&store);
        let a1 = note(&store, "a", "1", None);
        std::thread::sleep(std::time::Duration::from_millis(2));
        let a2 = note(&store, "a", "2", None);
        note(&store, "b", "3", None);

        let ids: Vec<String> = notes
            .query()
            .name("a")
            .iter()
            .unwrap()
            .map(|r| r.unwrap().id)
            .collect();
        assert_eq!(ids, vec![a2.clone(), a1.clone()]);

        let ids: Vec<String> = notes
            .query()
            .name("a")
            .order(Order::CreatedAsc)
            .limit(1)
            .iter()
            .unwrap()
            .map(|r| r.unwrap().id)
            .collect();
        assert_eq!(ids, vec![a1]);

        assert_eq!(notes.query().name("zzz").iter().unwrap().count(), 0);
    }

    #[test]
    fn edit_replaces_value_and_chains_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());

        let id = note(&store, "comment", "first", None);
        let ref_path = object_ref(&id);
        let original_commit = rev_parse(&store, &id);

        assert_eq!(
            NoteStore::from(&store)
                .edit(
                    &id,
                    NoteEdit {
                        value: Some(NoteValue::Text("second".into())),
                        ..NoteEdit::default()
                    }
                )
                .unwrap(),
            id
        );

        let new_commit = rev_parse(&store, &id);
        assert_ne!(new_commit, original_commit);
        let parent = run(git_in(store.path(), ["rev-parse", &format!("{ref_path}^")]))
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(parent, original_commit);
        assert_eq!(
            cat_file(&store, &format!("{ref_path}:first-parent")),
            format!("{original_commit}\n")
        );
        assert_eq!(cat_file(&store, &format!("{ref_path}:value.txt")), "second");
        assert_eq!(
            cat_file(&store, &format!("{ref_path}:attrs.json")),
            "{\"author\":\"user:test\",\"name\":\"comment\"}\n"
        );
        let commit = cat_file(&store, &new_commit);
        assert!(commit.contains("\nnote edit: comment"), "{commit}");
    }

    #[test]
    fn edit_with_same_value_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let id = note(&store, "n", "same", None);
        let before = rev_parse(&store, &id);
        NoteStore::from(&store)
            .edit(
                &id,
                NoteEdit {
                    value: Some(NoteValue::Text("same".into())),
                    ..NoteEdit::default()
                },
            )
            .unwrap();
        assert_eq!(rev_parse(&store, &id), before);
    }

    #[test]
    fn edit_preserves_target_link() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());

        let root = note(&store, "root", "v", None);
        let root_commit = rev_parse(&store, &root);
        let child = note(&store, "reply", "first", Some(&format!("note:{root}")));
        NoteStore::from(&store)
            .edit(
                &child,
                NoteEdit {
                    value: Some(NoteValue::Text("second".into())),
                    ..NoteEdit::default()
                },
            )
            .unwrap();

        let target_content = cat_file(&store, &format!("{}:target.link", object_ref(&child)));
        assert_eq!(target_content, format!("{root_commit}\n"));
        let commit = cat_file(&store, &rev_parse(&store, &child));
        assert!(
            commit.contains(&format!("parent {root_commit}")),
            "{commit}"
        );
    }

    #[test]
    fn edit_accepts_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let id = note(&store, "n", "v", None);
        assert_eq!(
            NoteStore::from(&store)
                .edit(
                    &id[..8],
                    NoteEdit {
                        value: Some(NoteValue::Text("v2".into())),
                        ..NoteEdit::default()
                    }
                )
                .unwrap(),
            id
        );
    }

    #[test]
    fn edit_errors_on_missing_note() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let err = NoteStore::from(&store)
            .edit(
                "doesnotexist",
                NoteEdit {
                    value: Some(NoteValue::Text("v".into())),
                    ..NoteEdit::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::ObjectNotFound(id) if id == "doesnotexist"));
    }

    #[test]
    fn delete_writes_parentless_tombstone() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());

        let id = note(&store, "n", "v", None);
        let ref_path = object_ref(&id);
        let created_before = cat_file(&store, &format!("{ref_path}:created"));

        assert_eq!(NoteStore::from(&store).delete(&id).unwrap(), id);

        let commit = cat_file(&store, &rev_parse(&store, &id));
        assert!(!commit.contains("\nparent "), "{commit}");
        assert!(commit.contains("\nnote delete: n"), "{commit}");

        let listing = run(git_in(store.path(), ["ls-tree", "--name-only", &ref_path])).unwrap();
        let names: Vec<&str> = listing.lines().collect();
        assert_eq!(
            names,
            vec!["created", "deleted", "id", "modified", "site", "type"]
        );
        assert_eq!(
            cat_file(&store, &format!("{ref_path}:created")),
            created_before
        );
        assert_eq!(
            cat_file(&store, &format!("{ref_path}:deleted")),
            cat_file(&store, &format!("{ref_path}:modified"))
        );
    }

    #[test]
    fn delete_hides_from_list() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let notes = NoteStore::from(&store);

        let keep = note(&store, "keep", "v", None);
        let gone = note(&store, "gone", "v", None);
        notes.delete(&gone).unwrap();

        let ids: Vec<String> = notes.iter().unwrap().map(|r| r.unwrap().id).collect();
        assert_eq!(ids, vec![keep]);
    }

    #[test]
    fn get_and_edit_refuse_deleted_notes() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let notes = NoteStore::from(&store);

        let id = note(&store, "n", "v", None);
        notes.delete(&id).unwrap();

        assert!(matches!(
            notes.get(&id).unwrap_err(),
            StoreError::ObjectDeleted(x) if x == id
        ));
        assert!(matches!(
            notes.edit(&id, NoteEdit { value: Some(NoteValue::Text("v2".into())), ..NoteEdit::default() }).unwrap_err(),
            StoreError::ObjectDeleted(x) if x == id
        ));
        assert!(matches!(
            notes.delete(&id).unwrap_err(),
            StoreError::ObjectDeleted(x) if x == id
        ));
    }

    /// A note written to a scan directory carries the writing scan and
    /// the pinned target commit; creating it is idempotent.
    #[test]
    fn write_to_dir_then_create_round_trips_with_scan_and_pinned_target() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let notes = NoteStore::from(&store);
        let target_id = notes
            .create(NoteInput {
                name: "target",
                value: NoteValue::Text("t".into()),
                author: "user:a",
                target: None,
                metadata: None,
                work_id: None,
                key: None,
            })
            .unwrap();
        let target_sha = store.rev_parse(&object_ref(&target_id)).unwrap().unwrap();
        let pinned = store
            .create(
                "gage::note",
                "1",
                "pinnedpinnedpinnedpinned00",
                &ObjectTree::default(),
                "x",
            )
            .unwrap();

        let id = "writtenwrittenwrittenwrit00";
        let dir = tmp.path().join("notes").join(id);
        let url = format!("note:{target_id}");
        notes
            .write_to_dir(
                &dir,
                id,
                &NoteInput {
                    name: "finding",
                    value: NoteValue::Json(serde_json::json!({"n": 1})),
                    author: "task:s:t",
                    target: Some(&url),
                    metadata: Some(serde_json::json!({"k": "v"})),
                    work_id: None,
                    key: None,
                },
                "SCAN1",
                Some(&pinned),
            )
            .unwrap();
        assert!(dir.join("attrs.json").is_file());
        assert!(dir.join("value.json").is_file());
        assert_eq!(
            std::fs::read_to_string(dir.join("target.link")).unwrap(),
            format!("{pinned}\n")
        );

        let (created_id, sha) = notes.apply_from_dir(&dir).unwrap();
        assert_eq!(created_id, id);
        let full = notes.get(id).unwrap();
        assert_eq!(full.name, "finding");
        assert_eq!(full.author, "task:s:t");
        assert_eq!(full.scan.as_deref(), Some("SCAN1"));
        assert_eq!(full.target.as_deref(), Some(url.as_str()));
        assert_eq!(full.target_commit, Some(pinned.clone()));
        assert_eq!(full.value, NoteValue::Json(serde_json::json!({"n": 1})));
        assert_ne!(full.target_commit, Some(target_sha));
        assert_eq!(
            store.read_commit(&sha).unwrap().parents,
            [pinned],
            "the pinned commit is the link parent"
        );
        assert_eq!(notes.apply_from_dir(&dir).unwrap(), (id.to_string(), sha));
    }

    fn keyed(store: &Store, key: &str, value: &str) -> String {
        NoteStore::from(store)
            .create(NoteInput {
                name: "summary",
                value: NoteValue::Text(value.to_string()),
                author: "task:s:t",
                target: None,
                metadata: None,
                work_id: None,
                key: Some(key),
            })
            .unwrap()
    }

    #[test]
    fn live_under_key_takes_the_most_recently_modified() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let notes = NoteStore::from(&store);
        assert!(notes.live_under_key("k").unwrap().is_none());
        let older = keyed(&store, "k", "older");
        std::thread::sleep(std::time::Duration::from_millis(5));
        let newer = keyed(&store, "k", "newer");
        keyed(&store, "other", "x");
        let (found, sha) = notes.live_under_key("k").unwrap().unwrap();
        assert_eq!(found.id, newer);
        assert_eq!(found.key.as_deref(), Some("k"));
        assert_eq!(sha, rev_parse(&store, &newer));

        std::thread::sleep(std::time::Duration::from_millis(5));
        notes
            .edit(
                &older,
                NoteEdit {
                    value: Some(NoteValue::Text("edited".into())),
                    ..NoteEdit::default()
                },
            )
            .unwrap();
        let (found, _) = notes.live_under_key("k").unwrap().unwrap();
        assert_eq!(found.id, older, "an edit makes a note the most recent");
        assert_eq!(found.key.as_deref(), Some("k"), "an edit keeps the key");

        notes.delete(&older).unwrap();
        let (found, _) = notes.live_under_key("k").unwrap().unwrap();
        assert_eq!(found.id, newer, "a deleted note holds no key");
    }

    #[test]
    fn replace_writes_the_next_commit_and_deletes_other_notes_under_the_key() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let notes = NoteStore::from(&store);
        let target = note(&store, "target", "t", None);
        let target_sha = rev_parse(&store, &target);
        let duplicate = keyed(&store, "k", "duplicate");
        std::thread::sleep(std::time::Duration::from_millis(5));
        let prior = keyed(&store, "k", "prior");
        let unrelated = keyed(&store, "other", "x");
        let (live, prior_sha) = notes.live_under_key("k").unwrap().unwrap();
        assert_eq!(live.id, prior);

        let dir = tmp.path().join("notes").join(&prior);
        let url = format!("note:{target}");
        let input = NoteInput {
            name: "summary",
            value: NoteValue::Text("replacement".into()),
            author: "task:s:t",
            target: Some(&url),
            metadata: None,
            work_id: None,
            key: Some("k"),
        };
        notes
            .write_replace_to_dir(&dir, &input, "SCAN2", None, Some(&prior_sha))
            .unwrap();
        assert_eq!(
            notes.replaced_in_dir(&dir).unwrap().as_deref(),
            Some(prior_sha.as_str())
        );
        let staged = notes.read_from_dir(&dir).unwrap();
        assert_eq!(staged.key.as_deref(), Some("k"));

        let (id, sha) = notes.apply_from_dir(&dir).unwrap();
        assert_eq!(id, prior);
        assert_eq!(
            store.read_commit(&sha).unwrap().parents,
            [prior_sha.clone(), target_sha],
            "the prior commit, then the target's commit"
        );
        let full = notes.get(&prior).unwrap();
        assert_eq!(full.value, NoteValue::Text("replacement".into()));
        assert_eq!(full.scan.as_deref(), Some("SCAN2"));
        let tree = cat_file(&store, &format!("{sha}^{{tree}}"));
        assert!(
            !tree.contains("\treplace\n"),
            "the replace marker stays in the scan directory: {tree}"
        );
        assert!(matches!(
            notes.get(&duplicate),
            Err(StoreError::ObjectDeleted(_))
        ));
        notes.get(&unrelated).unwrap();
        assert_eq!(notes.query().key("k").count().unwrap(), 1);
        assert_eq!(
            notes.apply_from_dir(&dir).unwrap(),
            (prior.clone(), sha),
            "a second apply writes nothing"
        );
    }

    #[test]
    fn replace_with_no_prior_creates_the_note_and_deletes_others_under_the_key() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let notes = NoteStore::from(&store);
        // A note that appeared under the key after the scan's write
        // looked, as from a second scan running at once
        let other = keyed(&store, "k", "other scan");
        let id = "writtenwrittenwrittenwrit00";
        let dir = tmp.path().join("notes").join(id);
        let input = NoteInput {
            name: "summary",
            value: NoteValue::Text("mine".into()),
            author: "task:s:t",
            target: None,
            metadata: None,
            work_id: None,
            key: Some("k"),
        };
        notes
            .write_replace_to_dir(&dir, &input, "SCAN1", None, None)
            .unwrap();
        assert_eq!(notes.replaced_in_dir(&dir).unwrap(), None);
        let (created, sha) = notes.apply_from_dir(&dir).unwrap();
        assert_eq!(created, id);
        assert!(store.read_commit(&sha).unwrap().parents.is_empty());
        assert!(matches!(
            notes.get(&other),
            Err(StoreError::ObjectDeleted(_))
        ));
        let (live, _) = notes.live_under_key("k").unwrap().unwrap();
        assert_eq!(live.id, id);
    }

    #[test]
    fn write_to_dir_rejects_a_bad_target_before_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let dir = tmp.path().join("notes").join("badbadbadbadbadbadbadbad00");
        let err = NoteStore::from(&store)
            .write_to_dir(
                &dir,
                "badbadbadbadbadbadbadbad00",
                &NoteInput {
                    name: "n",
                    value: NoteValue::Text("v".into()),
                    author: "task:s:t",
                    target: Some("session:nope#1"),
                    metadata: None,
                    work_id: None,
                    key: None,
                },
                "SCAN1",
                None,
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::TargetNotFound(_)), "{err}");
        assert!(!dir.exists());
    }

    /// The exact tree a note writes. A change here is a change to the
    /// stored format and is reviewed as one.
    #[test]
    fn layout_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let target = note(&store, "t", "v", None);
        let target_sha = rev_parse(&store, &target);
        let target_url = format!("note:{target}");
        let id = NoteStore::from(&store)
            .create(NoteInput {
                name: "n",
                value: NoteValue::Json(serde_json::json!({"k": 1})),
                author: "user:test",
                target: Some(&target_url),
                metadata: Some(serde_json::json!({"m": true})),
                work_id: Some("w"),
                key: None,
            })
            .unwrap();
        let sha = rev_parse(&store, &id);

        let paths: Vec<String> = store
            .ls(&sha)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(
            paths,
            [
                "attrs.json",
                "created",
                "id",
                "modified",
                "site",
                "target.link",
                "type",
                "value.json"
            ]
        );
        assert_eq!(cat_file(&store, &format!("{sha}:type")), "gage::note 1\n");
        assert_eq!(cat_file(&store, &format!("{sha}:id")), format!("{id}\n"));
        assert_eq!(
            cat_file(&store, &format!("{sha}:attrs.json")),
            format!(
                "{{\"author\":\"user:test\",\"metadata\":{{\"m\":true}},\"name\":\"n\",\"target\":\"{target_url}\",\"work_id\":\"w\"}}\n"
            )
        );
        assert_eq!(
            cat_file(&store, &format!("{sha}:target.link")),
            format!("{target_sha}\n")
        );
        assert_eq!(
            cat_file(&store, &format!("{sha}:value.json")),
            "{\"k\":1}\n"
        );
        let text_sha = rev_parse(&store, &target);
        assert_eq!(cat_file(&store, &format!("{text_sha}:value.txt")), "v");
    }
}
