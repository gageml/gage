//! `write_note(name, value)`: a note written to the scan directory,
//! and `scan().notes()`: the scan's own notes read back.
//!
//! The builder carries the name, the value, the target set by
//! `.target(object)`, and the metadata. The target is a `Target`, or
//! a `Session` or an `Attachment` as a whole-object target. Awaiting
//! the builder validates the target through the store, writes the
//! note tree into the scan directory
//! (`gage_store::NoteStore::write_to_dir`) linked to the version of
//! the target the scan reads, and returns the [`Note`]. The runtime sets `author` to `task:<scanner>:<task>` and
//! `attrs.scan` to the active scan. Apply creates the object. Bad
//! input is `Error::Args`; a failure to reach the scan directory or
//! the store is a VM error.
//!
//! A plain write always inserts. `.replace()` and `.once()` give the
//! write a key, and a later write under the same key finds the note:
//! `.replace()` records the write as that note's next commit, whose
//! first parent is the note's prior commit and whose next parent is
//! the target's commit, and `.once()` writes nothing and returns the
//! note. The default key is the note's name, target, and author
//! together, so a task holds one note of a name per target.
//! `.replace_keyed(key)` and `.once_keyed(key)` take the key from the
//! scanner instead, a string or a tuple in the form of an issue key;
//! such a key is the scanner's alone to keep distinct, since the
//! author is not part of it. A second write under a key in one scan
//! replaces or returns the scan's own first write. A note's key has
//! no ref; see `gage_store::note` for what holds in place of one.
//!
//! `scan().notes()` is a [`NotesQuery`]; awaiting it reads the notes
//! written by this scan's tasks and the notes carried into it, and
//! nothing else, through the scan-scoped `note` table. It takes no
//! argument, so its await is the list itself. `.name(name)` and
//! `.names([...])` match names exactly or by a `*` pattern and move
//! the chain to a [`FilteredNotesQuery`], whose await is a `Result`:
//! a pattern is a syntax, and the scanner handles a bad one. A task
//! sees every note its upstream tasks wrote because the runner
//! releases it only after they returned. `.hwm(key)` and
//! `.unseen(key)` on either query read the notes' watermarks under
//! `key`; see `crate::validate`.
//!
//! A note's value and its metadata hold only `json::Null`, booleans,
//! numbers, strings, lists, and objects. The write converts nothing
//! and rejects any other value, so a read returns what was written.

use std::fs;
use std::io;

use crate::datetime::{DateTime, Duration};
use crate::error::Error;
use crate::json::Null;
use crate::value::json_to_value;
use datafusion::arrow::array::{Array, StringArray, TimestampMillisecondArray};
use gage_core::datetime::now_ms;
use gage_core::uuid::new_uuid;
use gage_store::{NoteFull, NoteInput, NoteStore, NoteValue, StoreError, validate_key};
use rune::alloc::fmt::TryWrite;
use rune::runtime::{Formatter, Object, Protocol, Ref, Value, Vec as RuneVec, VmError};
use rune::{Any, ContextError, Module};

use crate::OUTPUT_SINK;
use crate::attachment::scan_attachments;
use crate::key::{KeyPolicy, encode_key, encode_object_key};
use crate::scan::{Scan, ScanContext, current, run, sql_str, string_column};
use crate::target::{Target, target_of};

pub(crate) fn module() -> Result<Module, ContextError> {
    let mut m = Module::with_crate("gage")?;
    m.function("write_note", write_note).build()?;
    Ok(m)
}

pub(crate) fn types_module() -> Result<Module, ContextError> {
    let mut m = Module::new();
    m.ty::<NoteWrite>()?;
    m.function_meta(NoteWrite::target)?;
    m.function_meta(NoteWrite::metadata)?;
    m.function_meta(NoteWrite::carry_forward)?;
    m.function_meta(NoteWrite::replace)?;
    m.function_meta(NoteWrite::once)?;
    m.function_meta(NoteWrite::replace_keyed)?;
    m.function_meta(NoteWrite::once_keyed)?;
    m.associated_function(&Protocol::INTO_FUTURE, |w: NoteWrite| async move {
        do_write_note(w).await
    })?;
    m.ty::<Note>()?;
    m.function_meta(Note::debug)?;
    m.ty::<NotesQuery>()?;
    m.function_meta(notes)?;
    m.function_meta(NotesQuery::name)?;
    m.function_meta(NotesQuery::names)?;
    m.function_meta(crate::validate::notes_hwm)?;
    m.function_meta(crate::validate::notes_unseen)?;
    m.associated_function(&Protocol::INTO_FUTURE, |q: NotesQuery| async move {
        fetch_notes(q.select).await
    })?;
    m.ty::<FilteredNotesQuery>()?;
    m.function_meta(FilteredNotesQuery::name)?;
    m.function_meta(FilteredNotesQuery::names)?;
    m.function_meta(crate::validate::filtered_notes_hwm)?;
    m.function_meta(crate::validate::filtered_notes_unseen)?;
    m.associated_function(&Protocol::INTO_FUTURE, |q: FilteredNotesQuery| async move {
        fetch_filtered_notes(q.select).await
    })?;
    Ok(m)
}

/// The builder `write_note(name, value)` returns.
#[derive(Any)]
#[rune(item = ::gage)]
pub struct NoteWrite {
    #[rune(skip)]
    name: String,
    #[rune(skip)]
    value: Value,
    /// The target as given; resolved and validated at the await
    #[rune(skip)]
    target: Option<Target>,
    #[rune(skip)]
    metadata: Option<Value>,
    #[rune(skip)]
    carry_forward: Option<Value>,
    /// What the write does with its key; `None` is a plain insert
    #[rune(skip)]
    policy: Option<KeyPolicy>,
    /// The key as given; `None` under a policy is the default key
    #[rune(skip)]
    key: Option<Value>,
}

fn write_note(name: &str, value: Value) -> NoteWrite {
    NoteWrite {
        name: name.to_string(),
        value,
        target: None,
        metadata: None,
        carry_forward: None,
        policy: None,
        key: None,
    }
}

impl NoteWrite {
    /// What the note is about: a `Target`, or a `Session` or an
    /// `Attachment` as a whole-object target. The note links the
    /// target at the version the scan reads, so a carry can compare
    /// that version with the current one.
    #[rune::function(instance)]
    fn target(mut self, object: Value) -> Result<Self, VmError> {
        self.target = Some(target_of(&object)?);
        Ok(self)
    }

    /// The writer's payload, an object stored and returned verbatim.
    #[rune::function(instance)]
    fn metadata(mut self, metadata: Value) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// Mark the note for carry-forward under `key`: a later scan's
    /// `carry_forward_notes(key)` links the note when its target
    /// session is in that scan. A string, or a tuple of strings and
    /// integers rendered colon-joined.
    #[rune::function(instance)]
    fn carry_forward(mut self, key: Value) -> Self {
        self.carry_forward = Some(key);
        self
    }

    /// Replace the note an earlier write left under the default key:
    /// this note's name, target, and author. The write becomes that
    /// note's next commit. With no such note the write creates one.
    #[rune::function(instance)]
    fn replace(mut self) -> Self {
        self.policy = Some(KeyPolicy::Replace);
        self.key = None;
        self
    }

    /// Write only when no note exists under the default key, and
    /// return the existing note otherwise.
    #[rune::function(instance)]
    fn once(mut self) -> Self {
        self.policy = Some(KeyPolicy::Once);
        self.key = None;
        self
    }

    /// As `replace`, under `key` in place of the default key: a
    /// string, or a tuple of strings and integers.
    #[rune::function(instance)]
    fn replace_keyed(mut self, key: Value) -> Self {
        self.policy = Some(KeyPolicy::Replace);
        self.key = Some(key);
        self
    }

    /// As `once`, under `key` in place of the default key.
    #[rune::function(instance)]
    fn once_keyed(mut self, key: Value) -> Self {
        self.policy = Some(KeyPolicy::Once);
        self.key = Some(key);
        self
    }
}

/// A note the scan wrote, as returned to the scanner.
#[derive(Any)]
#[rune(item = ::gage)]
pub struct Note {
    #[rune(get)]
    pub id: String,
    #[rune(get)]
    pub name: String,
    #[rune(get)]
    pub value: Value,
    #[rune(get)]
    pub author: String,
    /// The target URL as stored, or `None`
    #[rune(get)]
    pub target: Option<String>,
    /// The metadata object; empty when none was given
    #[rune(get)]
    pub metadata: Value,
    /// UNIX time millis
    #[rune(get)]
    pub created: i64,
    /// The key a later write replaces or keeps the note under, or
    /// `None` for a note written without one
    #[rune(get)]
    pub key: Option<String>,
    /// The note's commit: the carried commit for a carried note,
    /// `None` for a note this scan wrote, which has none until apply
    #[rune(skip)]
    pub(crate) commit: Option<String>,
}

impl Note {
    #[rune::function(protocol = DEBUG_FMT)]
    fn debug(&self, f: &mut Formatter) -> Result<(), VmError> {
        write!(
            f,
            "Note {{ id: {:?}, name: {:?}, author: {:?}, target: {:?}, value: ",
            self.id, self.name, self.author, self.target
        )?;
        self.value.debug_fmt(f)?;
        write!(f, ", created: {} }}", self.created)?;
        Ok(())
    }
}

/// The outer error is a VM error; the inner is the scanner's `Result`.
type Written = Result<Result<Note, Error>, VmError>;

async fn do_write_note(w: NoteWrite) -> Written {
    let NoteWrite {
        name,
        value,
        target,
        metadata,
        carry_forward,
        policy,
        key,
    } = w;
    let note_value = match note_value(&value) {
        Ok(v) => v,
        Err(e) => return Ok(Err(e)),
    };
    let metadata = match metadata.as_ref().map(metadata_json).transpose() {
        Ok(m) => m,
        Err(e) => return Ok(Err(e)),
    };
    let work_id = match carry_forward.as_ref().map(encode_key).transpose() {
        Ok(k) => k,
        Err(e) => return Ok(Err(e)),
    };
    let keyed = match policy {
        Some(policy) => match key.as_ref().map(encode_object_key).transpose() {
            Ok(key) => Some((policy, key)),
            Err(e) => return Ok(Err(e)),
        },
        None => None,
    };
    let written = match write_note_spec(NoteSpec {
        name,
        value: note_value,
        target,
        metadata,
        work_id,
        keyed,
    })
    .await?
    {
        Ok(written) => written,
        Err(e) => return Ok(Err(e)),
    };
    let metadata = match written.metadata {
        Some(json) => json_to_value(&json),
        None => rune::to_value(Object::new()).map_err(VmError::from)?,
    };
    // A kept note returns the value it holds, not the one offered
    let value = match &written.kept {
        Some(NoteValue::Text(text)) => rune::to_value(text.clone()).map_err(VmError::from)?,
        Some(NoteValue::Json(json)) => json_to_value(json),
        None => value,
    };
    Ok(Ok(Note {
        id: written.id,
        name: written.name,
        value,
        author: written.author,
        target: written.target,
        metadata,
        created: written.created,
        key: written.key,
        commit: written.commit,
    }))
}

/// A write with its Rune-held inputs resolved to owned values, so the
/// write is a `Send` future the MCP service can run for the
/// `note_write` tool as well as the builder's await.
pub(crate) struct NoteSpec {
    pub(crate) name: String,
    pub(crate) value: NoteValue,
    pub(crate) target: Option<Target>,
    pub(crate) metadata: Option<serde_json::Value>,
    pub(crate) work_id: Option<String>,
    /// The key policy and the key the scanner gave in storage form,
    /// `None` for the default key; `None` overall for a plain insert
    pub(crate) keyed: Option<(KeyPolicy, Option<String>)>,
}

/// A note as written to the scan directory, or the existing note a
/// `once` write kept
pub(crate) struct WrittenNote {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) author: String,
    /// The target URL as stored, or `None`
    pub(crate) target: Option<String>,
    pub(crate) metadata: Option<serde_json::Value>,
    pub(crate) created: i64,
    pub(crate) key: Option<String>,
    /// The value of the existing note when the write kept it
    pub(crate) kept: Option<NoteValue>,
    /// The commit of a kept note that is in the store
    pub(crate) commit: Option<String>,
}

impl WrittenNote {
    /// The existing note a `once` write kept, at `commit` when it is
    /// in the store
    fn kept(note: NoteFull, commit: Option<String>) -> Self {
        WrittenNote {
            id: note.id,
            name: note.name,
            author: note.author,
            target: note.target,
            metadata: note.metadata,
            created: note.created_ms,
            key: note.key,
            kept: Some(note.value),
            commit,
        }
    }
}

/// The note a key names.
enum Prior {
    /// Written by this scan, in the scan directory
    InDir(Box<NoteFull>),
    /// Live in the store, with its commit
    Stored(Box<NoteFull>, String),
}

/// The default key of a note: its name, target, and author as a JSON
/// array. The form holds characters a key from the scanner cannot, so
/// the two never match each other.
fn default_key(name: &str, target: Option<&str>, author: &str) -> String {
    serde_json::Value::from(vec![name, target.unwrap_or(""), author]).to_string()
}

/// The note `key` names: the one this scan wrote under the key, else
/// the live note in the store carrying it.
fn prior_note(
    ctx: &ScanContext,
    notes: &NoteStore<'_>,
    key: &str,
) -> Result<Option<Prior>, VmError> {
    match fs::read_to_string(ctx.paths.note_key_file(key)) {
        Ok(id) => {
            let dir = ctx.paths.notes_dir().join(id.trim());
            let note = notes
                .read_from_dir(&dir)
                .map_err(|e| VmError::panic(format!("note dir {}: {e}", dir.display())))?;
            // The file name is a digest of the key
            if note.key.as_deref() == Some(key) {
                return Ok(Some(Prior::InDir(Box::new(note))));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(VmError::panic(format!("write_note: key {key}: {e}"))),
    }
    let live = notes
        .live_under_key(key)
        .map_err(|e| VmError::panic(format!("write_note: key {key}: {e}")))?;
    Ok(live.map(|(note, commit)| Prior::Stored(Box::new(note), commit)))
}

/// Write the note under the calling task's scan context and output
/// sink. A target the writer named wrong is `Error::Args`; a failure
/// to reach the scan directory or the store is a VM error.
pub(crate) async fn write_note_spec(spec: NoteSpec) -> Result<Result<WrittenNote, Error>, VmError> {
    let ctx = current()?;
    let (scanner, task) = OUTPUT_SINK
        .try_with(|sink| (sink.scanner.clone(), sink.task.clone()))
        .map_err(|_outside_task| {
            VmError::panic("write_note is available only inside a active scan task")
        })?;
    let author = format!("task:{scanner}:{task}");

    // The target URL and the target's commit as the scan reads it,
    // which the note links in place of the tip
    let (target, pinned) = match &spec.target {
        Some(t @ (Target::Session(id) | Target::SessionLines(id, _))) => {
            (Some(t.to_url()), ctx.member_commit(id).await?)
        }
        Some(t @ Target::Attachment(id)) => {
            let commit = scan_attachments()
                .await?
                .into_iter()
                .find(|a| a.id == *id)
                .map(|a| a.commit);
            (Some(t.to_url()), commit)
        }
        None => (None, None),
    };

    // A key from the scanner follows the rules of an issue key
    let key = match &spec.keyed {
        Some((_, Some(key))) => {
            if let Err(e) = validate_key(key) {
                return Ok(Err(Error::Args(format!("write_note: {e}"))));
            }
            Some(key.clone())
        }
        Some((_, None)) => Some(default_key(&spec.name, target.as_deref(), &author)),
        None => None,
    };
    let policy = spec.keyed.as_ref().map(|(policy, _)| *policy);
    let input = NoteInput {
        name: &spec.name,
        value: spec.value,
        author: &author,
        target: target.as_deref(),
        metadata: spec.metadata.clone(),
        work_id: spec.work_id.as_deref(),
        key: key.as_deref(),
    };
    // The lookup and the write hold the store lock together, so two
    // tasks writing under one key do not both find nothing
    let (id, written) = {
        let store = ctx.store.lock().await;
        let notes = NoteStore::from(&*store);
        let prior = match &key {
            Some(key) => prior_note(&ctx, &notes, key)?,
            None => None,
        };
        let notes_dir = ctx.paths.notes_dir();
        let pinned = pinned.as_deref();
        match (policy, prior) {
            (Some(KeyPolicy::Once), Some(Prior::InDir(note))) => {
                tracing::debug!(
                    id = note.id,
                    name = spec.name,
                    key,
                    "write_note: kept the scan's own"
                );
                return Ok(Ok(WrittenNote::kept(*note, None)));
            }
            (Some(KeyPolicy::Once), Some(Prior::Stored(note, commit))) => {
                tracing::debug!(id = note.id, name = spec.name, key, "write_note: kept");
                return Ok(Ok(WrittenNote::kept(*note, Some(commit))));
            }
            (Some(KeyPolicy::Replace), Some(Prior::InDir(note))) => {
                // The scan's first write replaced a live note, or
                // created one; the second write does the same
                let dir = notes_dir.join(&note.id);
                let prev = notes
                    .replaced_in_dir(&dir)
                    .map_err(|e| VmError::panic(format!("write_note: read {}: {e}", note.id)))?;
                fs::remove_dir_all(&dir)
                    .map_err(|e| VmError::panic(format!("write_note: remove {}: {e}", note.id)))?;
                let written =
                    notes.write_replace_to_dir(&dir, &input, &ctx.scan_id, pinned, prev.as_deref());
                (note.id, written)
            }
            (Some(KeyPolicy::Replace), Some(Prior::Stored(note, commit))) => {
                let dir = notes_dir.join(&note.id);
                let written =
                    notes.write_replace_to_dir(&dir, &input, &ctx.scan_id, pinned, Some(&commit));
                (note.id, written)
            }
            (Some(KeyPolicy::Replace), None) => {
                let id = new_uuid();
                let written = notes.write_replace_to_dir(
                    &notes_dir.join(&id),
                    &input,
                    &ctx.scan_id,
                    pinned,
                    None,
                );
                (id, written)
            }
            (Some(KeyPolicy::Once), None) | (None, _) => {
                let id = new_uuid();
                let written =
                    notes.write_to_dir(&notes_dir.join(&id), &id, &input, &ctx.scan_id, pinned);
                (id, written)
            }
        }
    };
    match written {
        Ok(()) => {}
        // A target the writer named wrong is its error; anything else
        // is the store's
        Err(
            e @ (StoreError::BadUrl(_)
            | StoreError::BadLineSelection(_)
            | StoreError::BadTarget(_)
            | StoreError::TargetNotFound(_)
            | StoreError::ObjectDeleted(_)
            | StoreError::WrongType { .. }),
        ) => return Ok(Err(Error::Args(format!("write_note target: {e}")))),
        Err(e) => return Err(VmError::panic(format!("write_note: {e}"))),
    }
    // Recorded after the write, so the file never names a note that
    // was refused
    if let Some(key) = &key {
        let file = ctx.paths.note_key_file(key);
        let recorded = file
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(&file, &id));
        recorded.map_err(|e| VmError::panic(format!("write_note: key {key}: {e}")))?;
    }
    tracing::debug!(id, name = spec.name, author, target, key, "write_note");
    Ok(Ok(WrittenNote {
        id,
        name: spec.name,
        author,
        target,
        metadata: spec.metadata,
        created: now_ms(),
        key,
        kept: None,
        commit: None,
    }))
}

/// A string is stored as text, anything else as JSON.
fn note_value(v: &Value) -> Result<NoteValue, Error> {
    if let Ok(s) = v.borrow_string_ref() {
        return Ok(NoteValue::Text(s.to_string()));
    }
    let json = plain_json(v).map_err(|r| r.into_error("value"))?;
    Ok(NoteValue::Json(json))
}

fn metadata_json(v: &Value) -> Result<serde_json::Value, Error> {
    let json = plain_json(v).map_err(|r| r.into_error("metadata"))?;
    if !json.is_object() {
        return Err(Error::Args("metadata must be an object".into()));
    }
    Ok(json)
}

/// The JSON of a note's value or metadata. The value is made only of
/// `json::Null`, booleans, numbers, strings, lists, and objects, at
/// any depth. Nothing is converted: JSON has no form for any other
/// type, so a read could not return one as it was written.
fn plain_json(v: &Value) -> Result<serde_json::Value, Rejected> {
    if v.borrow_ref::<Null>().is_ok() {
        return Ok(serde_json::Value::Null);
    }
    if let Ok(b) = v.as_bool() {
        return Ok(serde_json::Value::Bool(b));
    }
    if let Ok(i) = v.as_integer::<i64>() {
        return Ok(serde_json::Value::from(i));
    }
    if let Ok(u) = v.as_integer::<u64>() {
        return Ok(serde_json::Value::from(u));
    }
    if let Ok(f) = v.as_float() {
        return Ok(serde_json::Value::from(f));
    }
    if let Ok(s) = v.borrow_string_ref() {
        return Ok(serde_json::Value::String(s.to_string()));
    }
    if let Ok(list) = v.borrow_ref::<RuneVec>() {
        let mut out = Vec::with_capacity(list.len());
        for (i, val) in list.iter().enumerate() {
            out.push(plain_json(val).map_err(|r| r.at_index(i))?);
        }
        return Ok(serde_json::Value::Array(out));
    }
    if let Ok(obj) = v.borrow_ref::<Object>() {
        let mut map = serde_json::Map::with_capacity(obj.len());
        for (k, val) in obj.iter() {
            let json = plain_json(val).map_err(|r| r.at_key(k.as_str()))?;
            map.insert(k.as_str().to_owned(), json);
        }
        return Ok(serde_json::Value::Object(map));
    }
    Err(Rejected::new(v))
}

/// A value a note cannot store, with its place in the value or the
/// metadata and what the scanner stores in its place.
struct Rejected {
    /// The place below the root, as `.key` and `[index]` steps
    path: String,
    what: String,
    fix: &'static str,
}

impl Rejected {
    fn new(v: &Value) -> Self {
        let (what, fix) = if v.borrow_ref::<DateTime>().is_ok() {
            (
                "a `DateTime`".to_owned(),
                "store the string from `to_rfc3339()`",
            )
        } else if v.borrow_ref::<Duration>().is_ok() {
            (
                "a `Duration`".to_owned(),
                "store a number, such as `as_millis()`",
            )
        } else if let Ok(option) = v.borrow_ref::<Option<Value>>() {
            match option.as_ref() {
                Some(_) => ("`Some`".to_owned(), "store the value inside it"),
                None => ("`None`".to_owned(), ABSENT_FIX),
            }
        } else if v.into_unit().is_ok() {
            ("`()`".to_owned(), ABSENT_FIX)
        } else if v.borrow_tuple_ref().is_ok() {
            ("a tuple".to_owned(), "store a list")
        } else {
            let ty = v.type_info().to_string();
            let ty = ty.strip_prefix("::").unwrap_or(&ty);
            (
                format!("a `{ty}` value"),
                "store `json::Null`, a boolean, a number, a string, a list, or an object",
            )
        };
        Rejected {
            path: String::new(),
            what,
            fix,
        }
    }

    fn at_key(mut self, key: &str) -> Self {
        self.path = format!(".{key}{}", self.path);
        self
    }

    fn at_index(mut self, index: usize) -> Self {
        self.path = format!("[{index}]{}", self.path);
        self
    }

    /// The error for a value under `root`, which is `value` or
    /// `metadata`.
    fn into_error(self, root: &str) -> Error {
        let Rejected { path, what, fix } = self;
        Error::Args(format!(
            "{root}{path} is {what}, which a note cannot store: {fix}"
        ))
    }
}

const ABSENT_FIX: &str = "store `json::Null` or leave it out";

/// The value of `scan().notes()`: the scan's own notes, read when
/// awaited. It has no argument, so its await is the list itself.
#[derive(Any, Clone)]
#[rune(item = ::gage)]
pub struct NotesQuery {
    #[rune(skip)]
    pub(crate) select: NotesSelect,
}

/// `scan().notes()` narrowed by name. Its await is a `Result`
/// because a pattern is a syntax. The grammar today, `*` for any run
/// of characters and every other character literal, admits every
/// string, so the `Err` arm is the contract and not yet a case.
#[derive(Any, Clone)]
#[rune(item = ::gage)]
pub struct FilteredNotesQuery {
    #[rune(skip)]
    pub(crate) select: NotesSelect,
}

/// What a notes read selects, shared by both query types.
#[derive(Clone)]
pub(crate) struct NotesSelect {
    /// Name patterns to keep, any of them; `None` keeps every note
    names: Option<Vec<String>>,
}

/// The notes this scan wrote or carried, read when awaited.
#[rune::function(instance)]
fn notes(_scan: Ref<Scan>) -> NotesQuery {
    NotesQuery {
        select: NotesSelect { names: None },
    }
}

impl NotesQuery {
    /// Keep the notes whose name matches `name`: an exact name, or a
    /// pattern in which `*` matches any run of characters.
    #[rune::function(instance)]
    fn name(self, name: &str) -> FilteredNotesQuery {
        FilteredNotesQuery {
            select: NotesSelect {
                names: Some(vec![name.to_string()]),
            },
        }
    }

    /// Keep the notes whose name matches any of `names`, each an exact
    /// name or a `*` pattern.
    #[rune::function(instance)]
    fn names(self, names: Ref<RuneVec>) -> Result<FilteredNotesQuery, VmError> {
        Ok(FilteredNotesQuery {
            select: NotesSelect {
                names: Some(patterns(&names)?),
            },
        })
    }
}

impl FilteredNotesQuery {
    /// As [`NotesQuery::name`], replacing the patterns so far.
    #[rune::function(instance)]
    fn name(mut self, name: &str) -> Self {
        self.select.names = Some(vec![name.to_string()]);
        self
    }

    /// As [`NotesQuery::names`], replacing the patterns so far.
    #[rune::function(instance)]
    fn names(mut self, names: Ref<RuneVec>) -> Result<Self, VmError> {
        self.select.names = Some(patterns(&names)?);
        Ok(self)
    }
}

/// The strings of a pattern list. A non-string element is a type
/// error.
pub(crate) fn patterns(names: &RuneVec) -> Result<Vec<String>, VmError> {
    let mut out = Vec::with_capacity(names.len());
    for v in names.iter() {
        let s = v
            .borrow_string_ref()
            .map_err(|e| VmError::panic(format!("names: expected strings: {e}")))?;
        out.push(s.to_string());
    }
    Ok(out)
}

/// The notes a filtered query selects; the `Err` arm is reserved for
/// a pattern the grammar rejects.
async fn fetch_filtered_notes(select: NotesSelect) -> Result<Result<Vec<Note>, Error>, VmError> {
    Ok(Ok(fetch_notes(select).await?))
}

/// Read the scan's notes through the scan-scoped `note` table,
/// filtered by name, oldest first and by id among equals.
pub(crate) async fn fetch_notes(select: NotesSelect) -> Result<Vec<Note>, VmError> {
    let ctx = current()?;
    let filter = match &select.names {
        Some(patterns) => format!(" WHERE {}", name_predicate("name", patterns)),
        None => String::new(),
    };
    let sql = format!(
        "SELECT id, name, target, author, value, text, metadata, created, commit, key \
         FROM note{filter} ORDER BY created, id"
    );
    let batches = run(ctx.scan_context().await?, &sql).await?;
    let mut out = Vec::new();
    for batch in &batches {
        let ids = string_column(batch, 0);
        let names = string_column(batch, 1);
        let targets = string_column(batch, 2);
        let authors = string_column(batch, 3);
        let values = string_column(batch, 4);
        let texts = string_column(batch, 5);
        let metadatas = string_column(batch, 6);
        let createds = batch
            .column(7)
            .as_any()
            .downcast_ref::<TimestampMillisecondArray>()
            .expect("note created is a timestamp column");
        let commits = string_column(batch, 8);
        let keys = string_column(batch, 9);
        let optional =
            |arr: &StringArray, i: usize| arr.is_valid(i).then(|| arr.value(i).to_string());
        for i in 0..batch.num_rows() {
            let id = ids.value(i);
            let value = match optional(texts, i) {
                Some(text) => rune::to_value(text).map_err(VmError::from)?,
                None => json_to_value(&parse_json(id, "value", values.value(i))?),
            };
            let metadata = match optional(metadatas, i) {
                Some(json) => json_to_value(&parse_json(id, "metadata", &json)?),
                None => rune::to_value(Object::new()).map_err(VmError::from)?,
            };
            out.push(Note {
                id: id.to_string(),
                name: names.value(i).to_string(),
                value,
                author: authors.value(i).to_string(),
                target: optional(targets, i),
                metadata,
                created: createds.value(i),
                key: optional(keys, i),
                commit: optional(commits, i),
            });
        }
    }
    Ok(out)
}

/// The `WHERE` clause matching `column` against name patterns: `*`
/// matches any run of characters, as in a task's `wants`; a pattern
/// without `*` is an exact name.
pub(crate) fn name_predicate(column: &str, patterns: &[String]) -> String {
    patterns
        .iter()
        .map(|p| {
            if p.contains('*') {
                let regex: String = p
                    .split('*')
                    .map(regex::escape)
                    .collect::<Vec<_>>()
                    .join(".*");
                format!("regexp_like({column}, '^{}$')", sql_str(&regex))
            } else {
                format!("{column} = '{}'", sql_str(p))
            }
        })
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn parse_json(id: &str, column: &str, text: &str) -> Result<serde_json::Value, VmError> {
    serde_json::from_str(text)
        .map_err(|e| VmError::panic(format!("note {id} {column} is not JSON: {e}")))
}

#[cfg(test)]
mod tests {
    use rune::Vm;
    use rune::sync::Arc as RuneArc;
    use rune::{Diagnostics, Source, Sources};

    use super::*;

    fn vm(script: &str) -> Vm {
        let context = crate::context().unwrap();
        let rt = RuneArc::try_new(context.runtime().unwrap()).unwrap();
        let mut sources = Sources::new();
        sources.insert(Source::memory(script).unwrap()).unwrap();
        let mut diagnostics = Diagnostics::new();
        let unit = rune::prepare(&mut sources)
            .with_context(&context)
            .with_diagnostics(&mut diagnostics)
            .build()
            .unwrap();
        Vm::new(rt, RuneArc::try_new(unit).unwrap())
    }

    /// `names` borrows its list, so the caller's list is still
    /// readable afterwards.
    #[test]
    fn notes_names_leaves_the_caller_list_readable() {
        let mut vm = vm(r#"
            pub fn check(scan) {
                let names = ["a", "b"];
                let query = scan.notes().names(names);
                (names.len(), names[1])
            }
            "#);
        let scan = Scan {
            id: "scan".into(),
            dataset: None,
        };
        let output = vm.call(["check"], (scan,)).unwrap();
        #[expect(
            clippy::disallowed_methods,
            reason = "takes the VM execution's return value; the test holds the only live handle"
        )]
        let (len, second): (i64, String) = rune::from_value(output).unwrap();
        assert_eq!((len, second.as_str()), (2, "b"));
    }

    /// `names` on a filtered query borrows its list too, so both the
    /// first and the replacing list stay readable.
    #[test]
    fn filtered_notes_names_leaves_the_caller_list_readable() {
        let mut vm = vm(r#"
            pub fn check(scan) {
                let first = ["a"];
                let second = ["b", "c"];
                let query = scan.notes().names(first).names(second);
                (first[0], second.len())
            }
            "#);
        let scan = Scan {
            id: "scan".into(),
            dataset: None,
        };
        let output = vm.call(["check"], (scan,)).unwrap();
        #[expect(
            clippy::disallowed_methods,
            reason = "takes the VM execution's return value; the test holds the only live handle"
        )]
        let (first, len): (String, i64) = rune::from_value(output).unwrap();
        assert_eq!((first.as_str(), len), ("a", 2));
    }

    /// `target` borrows its argument, so the caller's attachment is
    /// still readable afterwards.
    #[test]
    fn target_leaves_the_caller_value_readable() {
        let mut vm = vm(r#"
            use gage::write_note;

            pub fn check(a) {
                let w = write_note("n", "v").target(a);
                a.id
            }
            "#);
        let attachment = crate::attachment::Attachment {
            id: "att-1".into(),
            name: None,
            key: None,
            targets: rune::to_value(Vec::<String>::new()).unwrap(),
            root: "/r".into(),
            digest: None,
            commit: "c".into(),
        };
        let output = vm.call(["check"], (attachment,)).unwrap();
        #[expect(
            clippy::disallowed_methods,
            reason = "takes the VM execution's return value; the test holds the only live handle"
        )]
        let id: String = rune::from_value(output).unwrap();
        assert_eq!(id, "att-1");
    }

    /// A note's value holds each JSON kind at each nesting, and the
    /// read path returns a value equal to the one written.
    #[test]
    fn a_note_value_stores_each_json_kind_and_reads_it_back() {
        let cases = nested(&KINDS);
        let mut vm = vm(&script(cases.iter().map(|(expr, _)| expr.as_str())));
        for (item, (expr, json)) in made(&mut vm).iter().zip(&cases) {
            let expected: serde_json::Value = serde_json::from_str(json).unwrap();
            let read = match note_value(item) {
                Ok(NoteValue::Text(text)) => {
                    assert_eq!(serde_json::Value::String(text.clone()), expected, "{expr}");
                    rune::to_value(text).unwrap()
                }
                Ok(NoteValue::Json(stored)) => {
                    assert_eq!(stored, expected, "{expr}");
                    json_to_value(&stored)
                }
                Err(e) => panic!("{expr}: {e:?}"),
            };
            assert!(same(&mut vm, item, &read), "{expr} reads back changed");
        }
    }

    /// A note's metadata holds each JSON kind at each nesting under a
    /// key, and the read path returns a value equal to the one written.
    #[test]
    fn note_metadata_stores_each_json_kind_and_reads_it_back() {
        let cases: Vec<(String, String)> = nested(&KINDS)
            .into_iter()
            .map(|(expr, json)| (format!("#{{ v: {expr} }}"), format!(r#"{{"v":{json}}}"#)))
            .collect();
        let mut vm = vm(&script(cases.iter().map(|(expr, _)| expr.as_str())));
        for (item, (expr, json)) in made(&mut vm).iter().zip(&cases) {
            let expected: serde_json::Value = serde_json::from_str(json).unwrap();
            let stored = match metadata_json(item) {
                Ok(stored) => stored,
                Err(e) => panic!("{expr}: {e:?}"),
            };
            assert_eq!(stored, expected, "{expr}");
            let read = json_to_value(&stored);
            assert!(same(&mut vm, item, &read), "{expr} reads back changed");
        }
    }

    /// A note's value rejects every value that is not a JSON kind,
    /// wherever it is nested, and the error names the place.
    #[test]
    fn a_note_value_rejects_a_value_that_is_not_a_json_kind() {
        for (expr, what) in REJECTED {
            let mut vm = vm(&script(
                PLACES.iter().map(|(place, _)| place.replace('X', expr)),
            ));
            for (item, (place, path)) in made(&mut vm).iter().zip(PLACES) {
                let Err(Error::Args(message)) = note_value(item) else {
                    panic!("{expr} in {place} is stored");
                };
                let opening = format!("value{path} is {what}, which a note cannot store: ");
                assert!(
                    message.starts_with(&opening),
                    "{expr} in {place}: {message}"
                );
            }
        }
    }

    /// Metadata rejects the same values, and the error's place starts
    /// at the metadata.
    #[test]
    fn note_metadata_rejects_a_value_that_is_not_a_json_kind() {
        for (expr, what) in REJECTED {
            let mut vm =
                vm(&script(PLACES.iter().map(|(place, _)| {
                    format!("#{{ v: {} }}", place.replace('X', expr))
                })));
            for (item, (place, path)) in made(&mut vm).iter().zip(PLACES) {
                let Err(Error::Args(message)) = metadata_json(item) else {
                    panic!("{expr} in {place} is stored");
                };
                let opening = format!("metadata.v{path} is {what}, which a note cannot store: ");
                assert!(
                    message.starts_with(&opening),
                    "{expr} in {place}: {message}"
                );
            }
        }
    }

    /// The error for a `DateTime` says what to store in its place.
    #[test]
    fn a_rejected_datetime_names_the_conversion() {
        let mut vm = vm(&script(["#{ at: DateTime::from_millis(0) }"]));
        let Err(Error::Args(message)) = metadata_json(&made(&mut vm)[0]) else {
            panic!("a DateTime is stored");
        };
        assert_eq!(
            message,
            "metadata.at is a `DateTime`, which a note cannot store: \
             store the string from `to_rfc3339()`"
        );
    }

    /// Each JSON kind as a script expression and the JSON it stores.
    const KINDS: [(&str, &str); 9] = [
        ("json::Null", "null"),
        ("true", "true"),
        ("7", "7"),
        ("-3", "-3"),
        ("1.5", "1.5"),
        (r#""s""#, r#""s""#),
        ("[]", "[]"),
        ("[1, [2]]", "[1,[2]]"),
        ("#{}", "{}"),
    ];

    /// Each value that is not a JSON kind, as a script expression and
    /// the name the error gives it. `message` is a `Message`.
    const REJECTED: [(&str, &str); 7] = [
        ("DateTime::from_millis(0)", "a `DateTime`"),
        ("Duration::seconds(1)", "a `Duration`"),
        ("Some(1)", "`Some`"),
        ("None", "`None`"),
        ("(1, 2)", "a tuple"),
        ("()", "`()`"),
        ("message", "a `Message` value"),
    ];

    /// Each nesting of a value `X` as a script expression and the
    /// place of `X` in it.
    const PLACES: [(&str, &str); 5] = [
        ("X", ""),
        ("[X]", "[0]"),
        ("#{ k: X }", ".k"),
        ("#{ k: [1, X] }", ".k[1]"),
        ("[#{ k: X }]", "[0].k"),
    ];

    /// Every kind in every place, with the JSON each stores.
    fn nested(kinds: &[(&str, &str)]) -> Vec<(String, String)> {
        let json_places = ["X", "[X]", r#"{"k":X}"#, r#"{"k":[1,X]}"#, r#"[{"k":X}]"#];
        let mut cases = Vec::new();
        for (expr, json) in kinds {
            for ((place, _), json_place) in PLACES.iter().zip(json_places) {
                cases.push((place.replace('X', expr), json_place.replace('X', json)));
            }
        }
        cases
    }

    /// A script whose `make` returns the expressions as one list and
    /// whose `same` compares two values.
    fn script<S: AsRef<str>>(exprs: impl IntoIterator<Item = S>) -> String {
        let items: Vec<String> = exprs.into_iter().map(|e| e.as_ref().to_owned()).collect();
        format!(
            "use gage::{{DateTime, Duration}};\n\
             pub fn make(message) {{ [{}] }}\n\
             pub fn same(a, b) {{ a == b }}\n",
            items.join(", ")
        )
    }

    fn made(vm: &mut Vm) -> Vec<Value> {
        let message = crate::row::Message {
            inner: Object::new(),
            object: std::sync::OnceLock::new(),
        };
        let output = vm.call(["make"], (message,)).unwrap();
        let list = output.borrow_ref::<RuneVec>().unwrap();
        list.iter().cloned().collect()
    }

    fn same(vm: &mut Vm, a: &Value, b: &Value) -> bool {
        let output = vm.call(["same"], (a.clone(), b.clone())).unwrap();
        output.as_bool().unwrap()
    }
}
