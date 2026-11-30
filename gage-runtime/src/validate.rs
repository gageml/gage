//! Work reuse: `carry_forward_notes`, `Mark`, `watermark`, `hwm`,
//! and `unseen`.
//!
//! A watermark is the record `watermarks/<oid>/<key>` in a scan's
//! tree, holding `<version> <mark>`: the position the task under
//! `key` reached on the object `oid`, at the version of the object
//! the task read. The version is the commit for a session or a note,
//! and the content digest for an attachment, so an attachment's mark
//! follows its files and survives a name or target edit. The mark's
//! axis is the object's: lines for a session, 0 or 1 for a whole
//! object such as a note or an attachment. A `Mark` names an object
//! and the position its constructor derives, `line_count` for
//! `Mark::session(s)` and 1 for `Mark::note(n)` and
//! `Mark::attachment(a)`, and `watermark(mark, key)` writes the
//! record into the scan directory.
//!
//! `scan().sessions().hwm(key)`, `scan().notes().hwm(key)`, and
//! `scan().attachments().hwm(key)` read every live scan's watermarks
//! through the `scan_watermark` table and pair each object with its
//! high-water mark under the key: for a session the largest mark
//! whose commit is on the session's commit chain, for a note the mark
//! at its current commit, for an attachment the largest mark at its
//! current digest, or 0 with none. `unseen(key)` on each query is the derived form: the
//! sessions with `hwm < line_count` paired with the unseen line
//! range, and the notes and attachments with `hwm == 0`. A session
//! commit that is not on the chain, such as a later commit of the
//! same session, is never consulted. A note that was edited or
//! replaced has a new commit and so no mark, and an attachment whose
//! files changed has a new digest and so no mark: each is unseen
//! again.
//!
//! `carry_forward_notes(key)` links into this scan every note whose
//! work id is `key` and whose target is one of the scan's
//! sessions at a commit on the session's chain, or one of the scan's
//! attachments at a commit holding the attachment's current digest:
//! a writer's carry of its own prior outputs. A note written against
//! an attachment's earlier files is not carried, so a re-summary
//! replaces it. `carry_forward_notes_named(pattern)` links the notes
//! whose name matches `pattern` under the same rules, whatever key
//! they carry: a consumer's carry of the notes it reads, so a scan
//! that runs the consumer alone holds the findings already written
//! for its sessions.
//!
//! A scan run with `invalidate` set reports 0 for every object and
//! carries no notes; it still writes watermarks.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use crate::error::Error;
use datafusion::arrow::array::StringArray;
use datafusion::arrow::array::{Array, UInt64Array};
use gage_store::{AttachmentStore, Store};
use rune::alloc::fmt::TryWrite;
use rune::runtime::{Formatter, Protocol, Ref, Value, VmError};
use rune::{Any, ContextError, Module};

use crate::attachment::{
    Attachment, AttachmentsQuery, AttachmentsSelect, FilteredAttachmentsQuery, attachment_id,
    attachment_list, scan_attachments,
};
use crate::key::encode_key;
use crate::note::{FilteredNotesQuery, Note, NotesQuery, NotesSelect, fetch_notes, name_predicate};
use crate::scan::{
    ScanContext, Session, SessionsQuery, current, members, run, session_id, sql_str, string_column,
};

pub(crate) fn module() -> Result<Module, ContextError> {
    let mut m = Module::with_crate("gage")?;
    m.function("carry_forward_notes", carry_forward_notes)
        .build()?;
    m.function("carry_forward_notes_named", carry_forward_notes_named)
        .build()?;
    m.function("watermark", watermark).build()?;
    Ok(m)
}

pub(crate) fn types_module() -> Result<Module, ContextError> {
    let mut m = Module::new();
    m.ty::<Mark>()?;
    m.function_meta(Mark::session)?;
    m.function_meta(Mark::note)?;
    m.function_meta(Mark::attachment)?;
    m.function_meta(Mark::debug)?;
    m.ty::<CarryForwardNotes>()?;
    m.associated_function(&Protocol::INTO_FUTURE, |q: CarryForwardNotes| async move {
        do_carry_forward_notes(q).await
    })?;
    m.ty::<SessionsHwm>()?;
    m.associated_function(&Protocol::INTO_FUTURE, |q: SessionsHwm| async move {
        do_sessions_hwm(q).await
    })?;
    m.ty::<NotesHwm>()?;
    m.associated_function(&Protocol::INTO_FUTURE, |q: NotesHwm| async move {
        do_notes_hwm(q).await
    })?;
    m.ty::<AttachmentsHwm>()?;
    m.associated_function(&Protocol::INTO_FUTURE, |q: AttachmentsHwm| async move {
        do_attachments_hwm(q).await
    })?;
    m.ty::<WatermarkWrite>()?;
    m.associated_function(&Protocol::INTO_FUTURE, |w: WatermarkWrite| async move {
        do_watermark(w).await
    })?;
    Ok(m)
}

/// An object and the position a task reached on it, for `watermark`.
#[derive(Any, Clone)]
#[rune(item = ::gage)]
pub struct Mark {
    #[rune(skip)]
    target: MarkTarget,
}

#[derive(Clone)]
enum MarkTarget {
    /// The whole session at the commit the scan reads: the mark is
    /// its `line_count`
    Session { id: String },
    /// The whole note: the mark is 1
    Note { id: String },
    /// The whole attachment at its content digest: the mark is 1
    Attachment { id: String },
}

impl Mark {
    /// The whole session `s`, a `Session` or a session id string, at
    /// the commit the scan reads.
    #[rune::function(path = Self::session)]
    fn session(s: Value) -> Result<Mark, VmError> {
        Ok(Mark {
            target: MarkTarget::Session {
                id: session_id(&s)?,
            },
        })
    }

    /// The whole note `n`, a `Note` or a note id string.
    #[rune::function(path = Self::note)]
    fn note(n: Value) -> Result<Mark, VmError> {
        if let Ok(note) = n.borrow_ref::<Note>() {
            return Ok(Mark {
                target: MarkTarget::Note {
                    id: note.id.clone(),
                },
            });
        }
        if let Ok(id) = n.borrow_string_ref() {
            return Ok(Mark {
                target: MarkTarget::Note { id: id.to_string() },
            });
        }
        Err(VmError::panic(format!(
            "expected a Note or note id string, got {}",
            n.type_info()
        )))
    }

    /// The whole attachment `a`, an `Attachment` or an attachment id
    /// string, at its content digest.
    #[rune::function(path = Self::attachment)]
    fn attachment(a: Value) -> Result<Mark, VmError> {
        Ok(Mark {
            target: MarkTarget::Attachment {
                id: attachment_id(&a)?,
            },
        })
    }

    #[rune::function(protocol = DEBUG_FMT)]
    fn debug(&self, f: &mut Formatter) -> Result<(), VmError> {
        match &self.target {
            MarkTarget::Session { id } => write!(f, "Mark {{ session: {id:?} }}")?,
            MarkTarget::Note { id, .. } => write!(f, "Mark {{ note: {id:?} }}")?,
            MarkTarget::Attachment { id } => write!(f, "Mark {{ attachment: {id:?} }}")?,
        }
        Ok(())
    }
}

/// The value of `watermark(mark, key)`. Awaiting it writes the
/// record.
#[derive(Any)]
#[rune(item = ::gage)]
pub struct WatermarkWrite {
    #[rune(skip)]
    mark: Mark,
    #[rune(skip)]
    key: Value,
}

fn watermark(mark: Ref<Mark>, key: Value) -> WatermarkWrite {
    WatermarkWrite {
        mark: mark.clone(),
        key,
    }
}

/// Record the mark under `key`. A session that is not a member of
/// the scan, a note the scan neither wrote nor carried, or an
/// attachment outside the scan's dataset or without a digest, is an
/// `Args` error. A note this scan wrote has no commit until apply, so
/// its record is deferred through the scan directory's
/// `note_watermarks` file; apply resolves the commit and writes the
/// record.
async fn do_watermark(w: WatermarkWrite) -> Result<Result<(), Error>, VmError> {
    let key = match encode_key(&w.key) {
        Ok(key) => key,
        Err(e) => return Ok(Err(e)),
    };
    let ctx = current()?;
    let (oid, version, mark) = match w.mark.target {
        MarkTarget::Session { id } => {
            let Some(member) = members(ctx.scan_context().await?, false)
                .await?
                .into_iter()
                .find(|s| s.id == id)
            else {
                return Ok(Err(Error::Args(format!(
                    "session {id} is not a member of the scan"
                ))));
            };
            let mark = u64::try_from(member.line_count).unwrap();
            (id, member.commit, mark)
        }
        MarkTarget::Note { id } => {
            // The scan's `note` table holds the notes it wrote, with no
            // commit yet, and the notes it carried, with theirs
            let sql = format!("SELECT commit FROM note WHERE id = '{}'", sql_str(&id));
            let batches = run(ctx.scan_context().await?, &sql).await?;
            let Some(batch) = batches.iter().find(|b| b.num_rows() > 0) else {
                return Ok(Err(Error::Args(format!(
                    "note {id} was neither written nor carried by the scan"
                ))));
            };
            let commits = batch
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("note commit is a string column");
            if !commits.is_valid(0) {
                let line = format!("{id} {key} 1\n");
                append(&ctx.paths.note_watermarks(), &line)
                    .map_err(|e| VmError::panic(format!("note watermarks: {e}")))?;
                tracing::debug!(key, note = id, "watermark deferred to apply");
                return Ok(Ok(()));
            }
            (id, commits.value(0).to_string(), 1)
        }
        MarkTarget::Attachment { id } => {
            let Some(attachment) = scan_attachments().await?.into_iter().find(|a| a.id == id)
            else {
                return Ok(Err(Error::Args(format!(
                    "attachment {id} is not in the scan's dataset"
                ))));
            };
            let Some(digest) = attachment.digest else {
                return Ok(Err(Error::Args(format!(
                    "attachment {id} has no content digest"
                ))));
            };
            (id, digest, 1)
        }
    };
    let dir = ctx.paths.watermarks_dir().join(&oid);
    let written = fs::create_dir_all(&dir)
        .and_then(|()| write_atomic(&dir.join(&key), format!("{version} {mark}\n").as_bytes()));
    match written {
        Ok(()) => {
            tracing::debug!(key, oid, version, mark, "watermark");
            Ok(Ok(()))
        }
        Err(e) => Err(VmError::panic(format!("watermark {oid}: {e}"))),
    }
}

fn append(path: &Path, line: &str) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(line.as_bytes())
}

/// Write `bytes` to a sibling temp file and rename it over `path`,
/// the scan directory's convention for whole files.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

/// The value of `scan().sessions().hwm(key)` and `.unseen(key)`.
/// Awaiting it reads the watermarks.
#[derive(Any)]
#[rune(item = ::gage)]
pub struct SessionsHwm {
    #[rune(skip)]
    key: Value,
    #[rune(skip)]
    newest_first: bool,
    #[rune(skip)]
    shape: Shape,
}

/// What a watermark read yields per object
#[derive(Clone, Copy)]
enum Shape {
    /// Every object with its high-water mark
    Hwm,
    /// The objects with work above the mark
    Unseen,
}

/// Pair each of the scan's sessions with its high-water mark under
/// `key`, in the order the sessions query would read them.
#[rune::function(instance, path = hwm)]
pub(crate) fn sessions_hwm(sessions: Ref<SessionsQuery>, key: Value) -> SessionsHwm {
    SessionsHwm {
        key,
        newest_first: sessions.newest_first,
        shape: Shape::Hwm,
    }
}

/// The scan's sessions with lines above their high-water mark under
/// `key`, each paired with `(start, end)`, the inclusive unseen line
/// range, in the order the sessions query would read them.
#[rune::function(instance, path = unseen)]
pub(crate) fn sessions_unseen(sessions: Ref<SessionsQuery>, key: Value) -> SessionsHwm {
    SessionsHwm {
        key,
        newest_first: sessions.newest_first,
        shape: Shape::Unseen,
    }
}

async fn do_sessions_hwm(q: SessionsHwm) -> Result<Result<Vec<Value>, Error>, VmError> {
    let key = match encode_key(&q.key) {
        Ok(key) => key,
        Err(e) => return Ok(Err(e)),
    };
    let ctx = current()?;
    let sessions = members(ctx.scan_context().await?, q.newest_first).await?;
    let with_commit: Vec<(&str, Option<&str>)> = sessions
        .iter()
        .map(|s| (s.id.as_str(), Some(s.commit.as_str())))
        .collect();
    let marks = hwm(&ctx, &key, &with_commit, Versions::Chain).await?;
    let mut out = Vec::with_capacity(sessions.len());
    for (s, hwm) in sessions.into_iter().zip(marks) {
        let value = match q.shape {
            Shape::Hwm => rune::to_value((s, hwm)),
            Shape::Unseen if hwm < s.line_count => {
                let range = (hwm + 1, s.line_count);
                rune::to_value((s, range))
            }
            Shape::Unseen => continue,
        };
        out.push(value.map_err(VmError::from)?);
    }
    Ok(Ok(out))
}

/// The value of `scan().notes().hwm(key)` and `.unseen(key)`.
/// Awaiting it reads the notes and their watermarks.
#[derive(Any)]
#[rune(item = ::gage)]
pub struct NotesHwm {
    #[rune(skip)]
    select: NotesSelect,
    #[rune(skip)]
    key: Value,
    #[rune(skip)]
    shape: Shape,
}

/// Pair each of the query's notes with its high-water mark under
/// `key`: 1 when a task under the key processed the note at its
/// commit, 0 otherwise.
#[rune::function(instance, path = hwm)]
pub(crate) fn notes_hwm(notes: Ref<NotesQuery>, key: Value) -> NotesHwm {
    NotesHwm {
        select: notes.select.clone(),
        key,
        shape: Shape::Hwm,
    }
}

/// The query's notes with a high-water mark of 0 under `key`.
#[rune::function(instance, path = unseen)]
pub(crate) fn notes_unseen(notes: Ref<NotesQuery>, key: Value) -> NotesHwm {
    NotesHwm {
        select: notes.select.clone(),
        key,
        shape: Shape::Unseen,
    }
}

/// As [`notes_hwm`], on a name-filtered query.
#[rune::function(instance, path = hwm)]
pub(crate) fn filtered_notes_hwm(notes: Ref<FilteredNotesQuery>, key: Value) -> NotesHwm {
    NotesHwm {
        select: notes.select.clone(),
        key,
        shape: Shape::Hwm,
    }
}

/// As [`notes_unseen`], on a name-filtered query.
#[rune::function(instance, path = unseen)]
pub(crate) fn filtered_notes_unseen(notes: Ref<FilteredNotesQuery>, key: Value) -> NotesHwm {
    NotesHwm {
        select: notes.select.clone(),
        key,
        shape: Shape::Unseen,
    }
}

async fn do_notes_hwm(q: NotesHwm) -> Result<Result<Vec<Value>, Error>, VmError> {
    let key = match encode_key(&q.key) {
        Ok(key) => key,
        Err(e) => return Ok(Err(e)),
    };
    let notes = fetch_notes(q.select).await?;
    let ctx = current()?;
    let with_commit: Vec<(&str, Option<&str>)> = notes
        .iter()
        .map(|n| (n.id.as_str(), n.commit.as_deref()))
        .collect();
    let marks = hwm(&ctx, &key, &with_commit, Versions::Exact).await?;
    let mut out = Vec::with_capacity(notes.len());
    for (n, hwm) in notes.into_iter().zip(marks) {
        let value = match q.shape {
            Shape::Hwm => rune::to_value((n, hwm)),
            Shape::Unseen if hwm == 0 => rune::to_value(n),
            Shape::Unseen => continue,
        };
        out.push(value.map_err(VmError::from)?);
    }
    Ok(Ok(out))
}

/// The value of `scan().attachments().hwm(key)` and `.unseen(key)`.
/// Awaiting it reads the attachments and their watermarks.
#[derive(Any)]
#[rune(item = ::gage)]
pub struct AttachmentsHwm {
    #[rune(skip)]
    select: AttachmentsSelect,
    #[rune(skip)]
    key: Value,
    #[rune(skip)]
    shape: Shape,
}

/// Pair each of the query's attachments with its high-water mark
/// under `key`: 1 when a task under the key processed the attachment
/// at its current content digest, 0 otherwise.
#[rune::function(instance, path = hwm)]
pub(crate) fn attachments_hwm(attachments: Ref<AttachmentsQuery>, key: Value) -> AttachmentsHwm {
    AttachmentsHwm {
        select: attachments.select(),
        key,
        shape: Shape::Hwm,
    }
}

/// The query's attachments with a high-water mark of 0 under `key`.
#[rune::function(instance, path = unseen)]
pub(crate) fn attachments_unseen(attachments: Ref<AttachmentsQuery>, key: Value) -> AttachmentsHwm {
    AttachmentsHwm {
        select: attachments.select(),
        key,
        shape: Shape::Unseen,
    }
}

/// As [`attachments_hwm`], on a filtered query.
#[rune::function(instance, path = hwm)]
pub(crate) fn filtered_attachments_hwm(
    attachments: Ref<FilteredAttachmentsQuery>,
    key: Value,
) -> AttachmentsHwm {
    AttachmentsHwm {
        select: attachments.select.clone(),
        key,
        shape: Shape::Hwm,
    }
}

/// As [`attachments_unseen`], on a filtered query.
#[rune::function(instance, path = unseen)]
pub(crate) fn filtered_attachments_unseen(
    attachments: Ref<FilteredAttachmentsQuery>,
    key: Value,
) -> AttachmentsHwm {
    AttachmentsHwm {
        select: attachments.select.clone(),
        key,
        shape: Shape::Unseen,
    }
}

async fn do_attachments_hwm(q: AttachmentsHwm) -> Result<Result<Vec<Value>, Error>, VmError> {
    let key = match encode_key(&q.key) {
        Ok(key) => key,
        Err(e) => return Ok(Err(e)),
    };
    let attachments = match attachment_list(q.select).await? {
        Ok(attachments) => attachments,
        Err(e) => return Ok(Err(e)),
    };
    let ctx = current()?;
    let marks = digest_hwm(&ctx, &key, &attachments).await?;
    let mut out = Vec::with_capacity(attachments.len());
    for (a, hwm) in attachments.into_iter().zip(marks) {
        let value = match q.shape {
            Shape::Hwm => rune::to_value((a, hwm)),
            Shape::Unseen if hwm == 0 => rune::to_value(a),
            Shape::Unseen => continue,
        };
        out.push(value.map_err(VmError::from)?);
    }
    Ok(Ok(out))
}

/// The high-water mark under `key` of each attachment, in order: the
/// largest mark recorded by any live scan at the attachment's current
/// content digest, or 0 with none. An attachment without a digest is
/// 0.
async fn digest_hwm(
    ctx: &ScanContext,
    key: &str,
    attachments: &[Attachment],
) -> Result<Vec<i64>, VmError> {
    if ctx.invalidate {
        tracing::info!(key, "hwm ignores watermarks: scan invalidates prior work");
        return Ok(vec![0; attachments.len()]);
    }
    let ids: Vec<&str> = attachments
        .iter()
        .filter(|a| a.digest.is_some())
        .map(|a| a.id.as_str())
        .collect();
    if ids.is_empty() {
        return Ok(vec![0; attachments.len()]);
    }
    let marks = marks(ctx, key, &ids).await?;
    let mut out = Vec::with_capacity(attachments.len());
    for a in attachments {
        let hwm = match (&a.digest, marks.get(&a.id)) {
            (Some(digest), Some(recorded)) => recorded
                .iter()
                .filter(|(version, _)| version == digest)
                .map(|(_, mark)| *mark)
                .max()
                .unwrap_or(0),
            _ => 0,
        };
        out.push(i64::try_from(hwm).unwrap());
    }
    Ok(out)
}

/// Which recorded versions of an object a high-water mark counts.
#[derive(Clone, Copy)]
enum Versions {
    /// A mark at any commit on the object's chain: a session, whose
    /// mark is a line count that an earlier commit's lines still hold
    Chain,
    /// A mark at the object's own commit: a note, whose mark says the
    /// whole note was read and so says nothing of a later version
    Exact,
}

/// The high-water mark under `key` of each object given as
/// `(id, commit)`, in order: the largest mark recorded by any live
/// scan at a version `versions` admits, or 0 with none. An object
/// with no commit, such as a note this scan wrote, is 0.
async fn hwm(
    ctx: &ScanContext,
    key: &str,
    objects: &[(&str, Option<&str>)],
    versions: Versions,
) -> Result<Vec<i64>, VmError> {
    if ctx.invalidate {
        tracing::info!(key, "hwm ignores watermarks: scan invalidates prior work");
        return Ok(vec![0; objects.len()]);
    }
    let ids: Vec<&str> = objects
        .iter()
        .filter(|(_, commit)| commit.is_some())
        .map(|(id, _)| *id)
        .collect();
    if ids.is_empty() {
        return Ok(vec![0; objects.len()]);
    }
    let marks = marks(ctx, key, &ids).await?;
    let store = ctx.store.lock().await;
    let mut out = Vec::with_capacity(objects.len());
    for (id, commit) in objects {
        let Some(commit) = commit else {
            out.push(0);
            continue;
        };
        let hwm = match marks.get(*id) {
            Some(recorded) => {
                let admitted: HashSet<String> = match versions {
                    Versions::Chain => chain(&store, commit)?.into_iter().collect(),
                    Versions::Exact => HashSet::from([(*commit).to_string()]),
                };
                recorded
                    .iter()
                    .filter(|(sha, _)| admitted.contains(sha))
                    .map(|(_, mark)| *mark)
                    .max()
                    .unwrap_or(0)
            }
            None => 0,
        };
        out.push(i64::try_from(hwm).unwrap());
    }
    Ok(out)
}

/// The `(version, mark)` records under `key` per object id.
async fn marks(
    ctx: &ScanContext,
    key: &str,
    ids: &[&str],
) -> Result<HashMap<String, Vec<(String, u64)>>, VmError> {
    let sql = format!(
        "SELECT oid, version, mark FROM scan_watermark \
         WHERE work_id = '{}' AND oid IN ({})",
        sql_str(key),
        id_list(ids)
    );
    let batches = run(ctx.store_context().await?, &sql).await?;
    let mut out: HashMap<String, Vec<(String, u64)>> = HashMap::new();
    for batch in &batches {
        let oids = string_column(batch, 0);
        let commits = string_column(batch, 1);
        let marks = batch
            .column(2)
            .as_any()
            .downcast_ref::<UInt64Array>()
            .expect("mark is an unsigned integer column");
        for i in 0..batch.num_rows() {
            out.entry(oids.value(i).to_string())
                .or_default()
                .push((commits.value(i).to_string(), marks.value(i)));
        }
    }
    Ok(out)
}

/// The value of `carry_forward_notes(key)` and
/// `carry_forward_notes_named(pattern)`. Awaiting it links the notes.
#[derive(Any)]
#[rune(item = ::gage)]
pub struct CarryForwardNotes {
    #[rune(skip)]
    select: CarrySelect,
}

/// Which prior notes a carry links.
enum CarrySelect {
    /// The notes carrying this key, as given
    Key(Value),
    /// The notes whose name matches, `*` a wildcard
    Named(String),
}

fn carry_forward_notes(key: Value) -> CarryForwardNotes {
    CarryForwardNotes {
        select: CarrySelect::Key(key),
    }
}

fn carry_forward_notes_named(pattern: &str) -> CarryForwardNotes {
    CarryForwardNotes {
        select: CarrySelect::Named(pattern.to_string()),
    }
}

/// Link into this scan every selected note whose target is one of the
/// scan's sessions at a commit in that session's chain, or one of
/// the scan's attachments at a commit holding its current digest.
/// The note commits are appended to the scan directory's carried
/// list, which apply writes as `notes_carried.link`. Returns the
/// number of notes newly linked; a note already carried by this scan
/// counts zero.
async fn do_carry_forward_notes(q: CarryForwardNotes) -> Result<Result<i64, Error>, VmError> {
    let (select, predicate) = match &q.select {
        CarrySelect::Key(key) => match encode_key(key) {
            Ok(key) => (key.clone(), format!("n.work_id = '{}'", sql_str(&key))),
            Err(e) => return Ok(Err(e)),
        },
        CarrySelect::Named(pattern) => (
            pattern.clone(),
            name_predicate("n.name", std::slice::from_ref(pattern)),
        ),
    };
    let ctx = current()?;
    if ctx.invalidate {
        tracing::info!(
            select,
            "carry_forward_notes skipped: scan invalidates prior work"
        );
        return Ok(Ok(0));
    }
    let mut commits = session_carries(&ctx, &predicate).await?;
    commits.extend(attachment_carries(&ctx, &predicate).await?);
    let added = append_carried(&ctx.paths.carried_notes(), &commits)?;
    tracing::info!(select, notes = added, "carry_forward_notes");
    Ok(Ok(i64::try_from(added).unwrap()))
}

/// The commits of the notes matching `predicate` that target one of
/// the scan's sessions at a commit on its chain.
async fn session_carries(ctx: &ScanContext, predicate: &str) -> Result<BTreeSet<String>, VmError> {
    let mut commits = BTreeSet::new();
    let sessions = members(ctx.scan_context().await?, false).await?;
    if sessions.is_empty() {
        return Ok(commits);
    }
    let ids: Vec<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    let batches = run(
        ctx.store_context().await?,
        &target_links_sql(predicate, "session", &ids),
    )
    .await?;
    let chains = chains(ctx, &sessions).await?;
    for batch in &batches {
        let note_commits = string_column(batch, 0);
        let target_ids = string_column(batch, 1);
        let target_commits = string_column(batch, 2);
        for i in 0..batch.num_rows() {
            let in_chain = chains
                .get(target_ids.value(i))
                .is_some_and(|chain| chain.contains(target_commits.value(i)));
            if in_chain {
                commits.insert(note_commits.value(i).to_string());
            }
        }
    }
    Ok(commits)
}

/// The commits of the notes matching `predicate` that target one of
/// the scan's attachments at a commit whose content digest is the
/// attachment's current one.
async fn attachment_carries(
    ctx: &ScanContext,
    predicate: &str,
) -> Result<BTreeSet<String>, VmError> {
    let mut commits = BTreeSet::new();
    let attachments = scan_attachments().await?;
    let digests: HashMap<&str, &str> = attachments
        .iter()
        .filter_map(|a| a.digest.as_deref().map(|d| (a.id.as_str(), d)))
        .collect();
    if digests.is_empty() {
        return Ok(commits);
    }
    let ids: Vec<&str> = digests.keys().copied().collect();
    let batches = run(
        ctx.store_context().await?,
        &target_links_sql(predicate, "attachment", &ids),
    )
    .await?;
    let store = ctx.store.lock().await;
    let store_attachments = AttachmentStore::from(&*store);
    for batch in &batches {
        let note_commits = string_column(batch, 0);
        let target_ids = string_column(batch, 1);
        let target_commits = string_column(batch, 2);
        for i in 0..batch.num_rows() {
            let current = digests
                .get(target_ids.value(i))
                .expect("the query selected the scan's attachment ids");
            let linked = store_attachments
                .at_commit(target_commits.value(i))
                .map_err(|e| {
                    VmError::panic(format!(
                        "read attachment commit {}: {e}",
                        target_commits.value(i)
                    ))
                })?;
            if linked.attrs.digest.as_deref() == Some(*current) {
                commits.insert(note_commits.value(i).to_string());
            }
        }
    }
    Ok(commits)
}

/// The `(note_commit, target_id, target_commit)` rows of the notes
/// matching `predicate` whose target is one of `ids`, of
/// `target_type`.
fn target_links_sql(predicate: &str, target_type: &str, ids: &[&str]) -> String {
    format!(
        "SELECT t.note_commit, t.target_id, t.target_commit \
         FROM note n JOIN note_target_link t ON t.note_id = n.id \
         WHERE ({predicate}) AND t.target_type = '{target_type}' \
           AND t.target_id IN ({})",
        id_list(ids)
    )
}

/// Append the commits not already listed to the carried list.
/// Returns how many were appended.
fn append_carried(path: &Path, commits: &BTreeSet<String>) -> Result<usize, VmError> {
    let already: BTreeSet<String> = match fs::read_to_string(path) {
        Ok(text) => text.lines().map(String::from).collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeSet::new(),
        Err(e) => return Err(VmError::panic(format!("carried notes: {e}"))),
    };
    let new: Vec<&String> = commits.iter().filter(|c| !already.contains(*c)).collect();
    if new.is_empty() {
        return Ok(0);
    }
    let lines: String = new.iter().map(|c| format!("{c}\n")).collect();
    append(path, &lines).map_err(|e| VmError::panic(format!("carried notes: {e}")))?;
    Ok(new.len())
}

/// The commit chain of each session, as a set, keyed by session id.
async fn chains(
    ctx: &ScanContext,
    sessions: &[Session],
) -> Result<HashMap<String, HashSet<String>>, VmError> {
    let store = ctx.store.lock().await;
    let mut out = HashMap::with_capacity(sessions.len());
    for s in sessions {
        let chain: HashSet<String> = chain(&store, &s.commit)?.into_iter().collect();
        out.insert(s.id.clone(), chain);
    }
    Ok(out)
}

/// The commit chain of an object from `commit` back to its first
/// commit: `commit` first, then each `first-parent` in turn.
fn chain(store: &Store, commit: &str) -> Result<Vec<String>, VmError> {
    let mut out = vec![commit.to_string()];
    let mut sha = commit.to_string();
    loop {
        let header = store
            .read_header(&sha)
            .map_err(|e| VmError::panic(format!("read object commit {sha}: {e}")))?;
        match header.first_parent {
            Some(parent) => {
                out.push(parent.clone());
                sha = parent;
            }
            None => return Ok(out),
        }
    }
}

fn id_list(ids: &[&str]) -> String {
    ids.iter()
        .map(|id| format!("'{}'", sql_str(id)))
        .collect::<Vec<_>>()
        .join(", ")
}
