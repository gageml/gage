//! Where the session viewer reads sessions and writes notes.
//!
//! A [`Backend`] is a gage-query context over a native source or
//! over the store. Session and entry rows come from the context's
//! `session` and `entry` tables in either case. Notes and attachments target stored sessions, so
//! only the store backend reads them.

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use datafusion::arrow::array::{
    Array, ArrayRef, BooleanArray, Int64Array, ListArray, RecordBatch, StringArray,
    TimestampMillisecondArray, UInt64Array,
};
use datafusion::arrow::json::ArrayWriter;
use datafusion::prelude::SessionContext;
use gage_query::ContextBuilder;
use gage_registry::driver::DriverRegistry;
use gage_session::is_system;
use gage_session::{Driver, EntryValue, NativeLookupError, SourceOptions};
use gage_store::url::{self, LineSelection};
use gage_store::{
    ChangeKind, ExternalSession, NoteEdit, NoteFull, NoteInput, NoteStore, NoteValue, Store,
};
use ratatui::crossterm::terminal;
use serde_json::Value;

use crate::doc::{
    AttachmentFile, BodySource, Document, Entry, Note, Redaction, Session, SessionAttachment,
    ToolUse,
};
use crate::format;

#[derive(Clone)]
pub struct Backend {
    ctx: SessionContext,
    kind: Kind,
    registry: Arc<DriverRegistry>,
    /// The projects the session-open picker is limited to, as the
    /// `session` table records them. Without one the picker lists
    /// every session.
    projects: Vec<String>,
    /// The dataset whose members the session-open picker is limited
    /// to, by id. Without one the picker lists every session.
    dataset: Option<String>,
}

#[derive(Clone)]
enum Kind {
    /// A driver source: sessions are native and carry no notes
    Native { driver: Arc<dyn Driver> },
    /// The store: sessions are objects and notes target them. With
    /// `pending`, the sessions are the pending publish working trees,
    /// which are not objects and take no notes. With `remote`, the
    /// store reads the objects fetched from a remote, which are read
    /// only: their notes are shown and none is written.
    Stored {
        store: Arc<Mutex<Store>>,
        pending: bool,
        remote: bool,
    },
}

/// Width the picker gives a project name
const PROJECT_WIDTH: usize = 24;

/// Fewest sessions a picker page holds
const PICKER_PAGE_MIN: usize = 50;

/// Sessions per page of the session-open picker for the current
/// terminal. The floor applies when the terminal size is unavailable,
/// as when stdout is not a terminal.
pub fn picker_page_size() -> usize {
    match terminal::size() {
        Ok((_cols, rows)) => page_size_for_rows(rows),
        Err(_) => PICKER_PAGE_MIN,
    }
}

/// Two screens of picker rows, never fewer than the floor. The picker
/// frame takes ten of the terminal's lines: a two-line margin above
/// and below, two borders, one line of padding, the header, a gap,
/// and the key hint.
fn page_size_for_rows(rows: u16) -> usize {
    let visible = usize::from(rows.saturating_sub(10));
    (visible * 2).max(PICKER_PAGE_MIN)
}

impl Backend {
    /// Over the driver source `spec` names. Empty names the default
    /// driver's default location. The returned builder opens the
    /// backend with [`NativeBackend::open`].
    pub fn native(spec: &str) -> NativeBackend {
        NativeBackend {
            spec: spec.to_string(),
            show_agents: false,
            cache_root: None,
        }
    }

    /// Over the native source holding the running agent session
    /// `native_id`, read with the runtime's own in-flight agent
    /// sessions. An agent runs on the driver its model names, so each
    /// driver's default source is asked for the session, in
    /// registration order. A disabled driver is not asked. A session no driver holds opens the default
    /// driver's source, whose read then reports it missing; a driver
    /// that fails to answer is the error when no other holds it.
    pub async fn live_agent(native_id: &str) -> Result<Backend, Box<dyn Error>> {
        let registry = DriverRegistry::builtin();
        let mut failed = None;
        for driver in registry.enabled_drivers() {
            let Some(scheme) = driver.schemes().first() else {
                continue;
            };
            let spec = format!("{scheme}:");
            let mut options = SourceOptions::new(&spec);
            options.show_agents(true);
            let found = driver
                .open_source(&options)
                .map_err(NativeLookupError::Driver)
                .and_then(|source| source.find_native(native_id));
            match found {
                Ok(_) => return Backend::native(&spec).show_agents().open().await,
                Err(NativeLookupError::NoMatch(_)) => {}
                Err(e) => failed = Some(format!("{} driver: {e}", driver.name())),
            }
        }
        match failed {
            Some(e) => Err(e.into()),
            None => Backend::native("").show_agents().open().await,
        }
    }

    /// Over the store.
    pub async fn stored(store: Store) -> Backend {
        Self::shared(Arc::new(Mutex::new(store))).await
    }

    /// Over a store handle the caller shares with other readers.
    pub async fn shared(store: Arc<Mutex<Store>>) -> Backend {
        let remote = store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stored_remote()
            .is_some();
        Backend {
            ctx: ContextBuilder::new(Some(Arc::clone(&store))).build().await,
            kind: Kind::Stored {
                store,
                pending: false,
                remote,
            },
            registry: Arc::new(DriverRegistry::builtin()),
            projects: Vec::new(),
            dataset: None,
        }
    }

    /// Over `sessions`, the pending publishes as the session
    /// directories they are. The picker lists them and nothing else,
    /// and no note is read or written.
    pub async fn pending(store: Arc<Mutex<Store>>, sessions: Vec<ExternalSession>) -> Backend {
        Backend {
            ctx: ContextBuilder::new(Some(Arc::clone(&store)))
                .external(sessions)
                .build()
                .await,
            kind: Kind::Stored {
                store,
                pending: true,
                remote: false,
            },
            registry: Arc::new(DriverRegistry::builtin()),
            projects: Vec::new(),
            dataset: None,
        }
    }

    /// Limit the session-open picker to the sessions of `projects`,
    /// each a project as the `session` table records it. Opening a
    /// session by id is not limited.
    pub fn with_projects(mut self, projects: Vec<String>) -> Self {
        self.projects = projects;
        self
    }

    /// Limit the session-open picker to the member sessions of the
    /// dataset `id`, in member order. Opening a session by id is not
    /// limited. A native backend has no datasets and takes none.
    pub fn with_dataset(mut self, id: impl Into<String>) -> Self {
        self.dataset = Some(id.into());
        self
    }

    /// The query context over the backend's sessions
    pub fn context(&self) -> &SessionContext {
        &self.ctx
    }

    /// True over a native source, whose ids are the driver's
    pub fn is_native(&self) -> bool {
        matches!(self.kind, Kind::Native { .. })
    }

    /// True when notes can be written: the store backend over the
    /// store's own sessions
    pub fn supports_notes(&self) -> bool {
        matches!(
            self.kind,
            Kind::Stored {
                pending: false,
                remote: false,
                ..
            }
        )
    }

    /// True over the sessions fetched from a remote
    fn is_remote(&self) -> bool {
        matches!(self.kind, Kind::Stored { remote: true, .. })
    }

    /// True over the pending publish working trees
    fn is_pending(&self) -> bool {
        matches!(self.kind, Kind::Stored { pending: true, .. })
    }

    pub async fn load(&self, session_id: &str) -> Result<Document, Box<dyn Error>> {
        let session = self.load_session(session_id).await?;
        // The entries are read as the harness wrote them; a session
        // that exists must be in the one format this crate reads
        if let Some(content_format) = session.value.get("content_format").and_then(Value::as_str) {
            format::require_supported(session_id, content_format);
        }
        let bodies = self.body_source(&session)?;
        let entries = self.load_entries(session_id, &bodies).await?;
        let turns = self.load_turns(session_id, &entries).await?;
        let tool_uses = self.load_tool_uses(session_id).await?;
        // A native session is never a publish, and its context has no
        // `session_publish_change` relation. A pending publish has redactions, and
        // its context has no `note` relation. Only a stored session is
        // an object an attachment targets.
        let (notes, attachments, redactions) = match self.kind {
            Kind::Native { .. } => (Vec::new(), Vec::new(), Vec::new()),
            Kind::Stored { pending: true, .. } => (
                Vec::new(),
                Vec::new(),
                self.load_redactions(session_id).await?,
            ),
            Kind::Stored { pending: false, .. } => (
                self.load_notes(session_id).await?,
                self.load_attachments(session_id).await?,
                self.load_redactions(session_id).await?,
            ),
        };
        Ok(Document {
            session,
            entries,
            turns,
            tool_uses,
            bodies,
            notes,
            attachments,
            redactions,
        })
    }

    /// The session row without its system columns, as the `<Session>`
    /// pane shows it.
    async fn load_session(&self, session_id: &str) -> Result<Session, Box<dyn Error>> {
        let sql = format!("SELECT * FROM session WHERE id = '{}'", sql_str(session_id));
        let batches = self.ctx.sql(&sql).await?.collect().await?;
        let row = batches.iter().find(|b| b.num_rows() > 0);
        let mut value = row
            .map(first_row_as_value)
            .transpose()?
            .unwrap_or(Value::Null);
        nest_summary(&mut value);
        Ok(Session {
            id: session_id.to_string(),
            value,
            pending: self.is_pending(),
            remote: self.is_remote(),
        })
    }

    /// Every entry with the message subtype the driver derived for
    /// it, when the entry is a message.
    ///
    /// The session id is a literal on both sides of the join. A filter
    /// on the preserved side of a left join is not propagated to the
    /// other side, so an unfiltered message relation scans every
    /// session: 15 s against a store of 198k messages versus 0.4 s
    /// with the literal in the join condition.
    async fn load_entries(
        &self,
        session_id: &str,
        bodies: &BodySource,
    ) -> Result<Vec<Entry>, Box<dyn Error>> {
        let codec = bodies.codec()?;
        let id = sql_str(session_id);
        let sql = format!(
            "SELECT e.line, e.uuid, e.type, m.type, m.subtype, e.raw, e.timestamp \
             FROM entry e LEFT JOIN message m ON m.session_id = '{id}' AND m.line = e.line \
             WHERE e.session_id = '{id}' ORDER BY e.line"
        );
        let batches = self.ctx.sql(&sql).await?.collect().await?;
        let mut entries = Vec::new();
        for batch in &batches {
            let lines = column::<Int64Array>(batch, 0);
            let uuids = column::<StringArray>(batch, 1);
            let types = column::<StringArray>(batch, 2);
            let message_types = column::<StringArray>(batch, 3);
            let subtypes = column::<StringArray>(batch, 4);
            let raws = column::<StringArray>(batch, 5);
            let timestamps = column::<TimestampMillisecondArray>(batch, 6);
            for i in 0..batch.num_rows() {
                // A driver that supplies no raw row leaves the entry
                // with nothing to render; it still holds its line
                let value = if raws.is_null(i) {
                    EntryValue::Null
                } else {
                    codec.decode(raws.value(i).as_bytes())?
                };
                entries.push(Entry {
                    line: u32::try_from(lines.value(i)).unwrap_or(0),
                    uuid: uuids.is_valid(i).then(|| uuids.value(i).to_string()),
                    entry_type: types.value(i).to_string(),
                    message_type: message_types
                        .is_valid(i)
                        .then(|| message_types.value(i).to_string()),
                    message_subtype: subtypes.is_valid(i).then(|| subtypes.value(i).to_string()),
                    timestamp_ms: timestamps.is_valid(i).then(|| timestamps.value(i)),
                    value,
                });
            }
        }
        Ok(entries)
    }

    /// The turn of every entry, aligned with `entries`. A turn is one
    /// API response: the assistant rows that share a response id,
    /// numbered by the line their response first appears on. A row of
    /// another type, or an assistant row without a response id, has
    /// none.
    async fn load_turns(
        &self,
        session_id: &str,
        entries: &[Entry],
    ) -> Result<Vec<Option<usize>>, Box<dyn Error>> {
        let id = sql_str(session_id);
        let sql = format!(
            "WITH a AS (SELECT line, json_extract(raw, '$.message.id') AS mid \
                        FROM entry WHERE session_id = '{id}' AND type = 'assistant'), \
                  f AS (SELECT mid, MIN(line) AS first_line FROM a \
                        WHERE mid IS NOT NULL GROUP BY mid), \
                  t AS (SELECT mid, DENSE_RANK() OVER (ORDER BY first_line) AS turn FROM f) \
             SELECT a.line, t.turn FROM a JOIN t ON a.mid = t.mid"
        );
        let batches = self.ctx.sql(&sql).await?.collect().await?;
        let mut by_line: HashMap<u32, usize> = HashMap::new();
        for batch in &batches {
            let lines = column::<Int64Array>(batch, 0);
            let turns = column::<UInt64Array>(batch, 1);
            for i in 0..batch.num_rows() {
                by_line.insert(
                    u32::try_from(lines.value(i))?,
                    usize::try_from(turns.value(i))?,
                );
            }
        }
        Ok(entries
            .iter()
            .map(|e| by_line.get(&e.line).copied())
            .collect())
    }

    /// The records of a stored session's `changes.json`, in line
    /// order; none for a session that is not a publish.
    async fn load_redactions(&self, session_id: &str) -> Result<Vec<Redaction>, Box<dyn Error>> {
        let sql = format!(
            "SELECT type, line, line_end, ref, span_start, span_end, reason, author \
             FROM session_publish_change WHERE session_id = '{}' ORDER BY line, ref, span_start",
            sql_str(session_id)
        );
        let batches = self.ctx.sql(&sql).await?.collect().await?;
        let mut redactions = Vec::new();
        for batch in &batches {
            let kinds = column::<StringArray>(batch, 0);
            let lines = column::<Int64Array>(batch, 1);
            let line_ends = column::<Int64Array>(batch, 2);
            let references = column::<StringArray>(batch, 3);
            let span_starts = column::<Int64Array>(batch, 4);
            let span_ends = column::<Int64Array>(batch, 5);
            let reasons = column::<StringArray>(batch, 6);
            let authors = column::<StringArray>(batch, 7);
            for i in 0..batch.num_rows() {
                let kind = match kinds.value(i) {
                    "line" => ChangeKind::Entry,
                    "value" => ChangeKind::Value,
                    "text" => ChangeKind::Text,
                    "title" => ChangeKind::Title,
                    other => return Err(format!("unknown changes kind {other:?}").into()),
                };
                let line_at = |col: &Int64Array| -> Result<Option<u32>, Box<dyn Error>> {
                    Ok(if col.is_valid(i) {
                        Some(u32::try_from(col.value(i))?)
                    } else {
                        None
                    })
                };
                let offset_at = |col: &Int64Array| -> Result<Option<u64>, Box<dyn Error>> {
                    Ok(if col.is_valid(i) {
                        Some(u64::try_from(col.value(i))?)
                    } else {
                        None
                    })
                };
                redactions.push(Redaction {
                    kind,
                    line: u32::try_from(lines.value(i))?,
                    line_end: line_at(line_ends)?,
                    reference: references
                        .is_valid(i)
                        .then(|| references.value(i).to_string()),
                    span_start: offset_at(span_starts)?,
                    span_end: offset_at(span_ends)?,
                    reason: reasons.is_valid(i).then(|| reasons.value(i).to_string()),
                    author: authors.value(i).to_string(),
                });
            }
        }
        Ok(redactions)
    }

    /// The session's tool calls in the order the table yields them,
    /// which is the order of the calls in the session; the rows are
    /// not sorted, so calls on one line keep that order.
    async fn load_tool_uses(&self, session_id: &str) -> Result<Vec<ToolUse>, Box<dyn Error>> {
        let sql = format!(
            "SELECT line, result_line, name, input_raw, output, is_error \
             FROM tool_use WHERE session_id = '{}'",
            sql_str(session_id),
        );
        let batches = self.ctx.sql(&sql).await?.collect().await?;
        let mut tool_uses = Vec::new();
        for batch in &batches {
            let lines = column::<Int64Array>(batch, 0);
            let result_lines = column::<Int64Array>(batch, 1);
            let names = column::<StringArray>(batch, 2);
            let inputs = column::<StringArray>(batch, 3);
            let outputs = column::<StringArray>(batch, 4);
            let is_errors = column::<BooleanArray>(batch, 5);
            for i in 0..batch.num_rows() {
                tool_uses.push(ToolUse {
                    line: u32::try_from(lines.value(i))?,
                    result_line: result_lines
                        .is_valid(i)
                        .then(|| u32::try_from(result_lines.value(i)))
                        .transpose()?,
                    name: names.value(i).to_string(),
                    input: inputs.value(i).to_string(),
                    output: outputs.is_valid(i).then(|| outputs.value(i).to_string()),
                    is_error: is_errors.is_valid(i).then(|| is_errors.value(i)),
                });
            }
        }
        Ok(tool_uses)
    }

    /// The notes targeting the session, oldest first. The target URL
    /// is `session:<id>` with an optional line fragment, so a prefix
    /// match on the URL selects them in every scope.
    async fn load_notes(&self, session_id: &str) -> Result<Vec<Note>, Box<dyn Error>> {
        let target = format!("session:{}", sql_str(session_id));
        let sql = format!(
            "SELECT id, name, value, text, author, target, metadata, created, modified \
             FROM note WHERE target = '{target}' OR target LIKE '{target}#%' \
             ORDER BY created"
        );
        let batches = self.ctx.sql(&sql).await?.collect().await?;
        let mut notes = Vec::new();
        for batch in &batches {
            let ids = column::<StringArray>(batch, 0);
            let names = column::<StringArray>(batch, 1);
            let values = column::<StringArray>(batch, 2);
            let texts = column::<StringArray>(batch, 3);
            let authors = column::<StringArray>(batch, 4);
            let targets = column::<StringArray>(batch, 5);
            let metadatas = column::<StringArray>(batch, 6);
            let createds = column::<TimestampMillisecondArray>(batch, 7);
            let modifieds = column::<TimestampMillisecondArray>(batch, 8);
            for i in 0..batch.num_rows() {
                let value = if texts.is_valid(i) {
                    NoteValue::Text(texts.value(i).to_string())
                } else {
                    NoteValue::Json(serde_json::from_str(values.value(i))?)
                };
                let (line, line_end) = if targets.is_valid(i) {
                    target_lines(targets.value(i))?
                } else {
                    (None, None)
                };
                let metadata = if metadatas.is_valid(i) {
                    Some(serde_json::from_str(metadatas.value(i))?)
                } else {
                    None
                };
                notes.push(Note {
                    id: ids.value(i).to_string(),
                    name: names.value(i).to_string(),
                    value,
                    author: authors.value(i).to_string(),
                    line,
                    line_end,
                    metadata,
                    created_ms: timestamp_or_zero(createds, i),
                    modified_ms: timestamp_or_zero(modifieds, i),
                });
            }
        }
        Ok(notes)
    }

    /// The attachments whose targets include the session, oldest
    /// first, each with its files.
    async fn load_attachments(
        &self,
        session_id: &str,
    ) -> Result<Vec<SessionAttachment>, Box<dyn Error>> {
        let sql = format!(
            "SELECT id, name, key, targets, root, file_count, size, created, modified \
             FROM attachment WHERE array_has(targets, 'session:{}') ORDER BY created",
            sql_str(session_id)
        );
        let batches = self.ctx.sql(&sql).await?.collect().await?;
        let mut attachments = Vec::new();
        for batch in &batches {
            let ids = column::<StringArray>(batch, 0);
            let names = column::<StringArray>(batch, 1);
            let keys = column::<StringArray>(batch, 2);
            let targets = column::<ListArray>(batch, 3);
            let roots = column::<StringArray>(batch, 4);
            let file_counts = column::<Int64Array>(batch, 5);
            let sizes = column::<Int64Array>(batch, 6);
            let createds = column::<TimestampMillisecondArray>(batch, 7);
            let modifieds = column::<TimestampMillisecondArray>(batch, 8);
            for i in 0..batch.num_rows() {
                attachments.push(SessionAttachment {
                    id: ids.value(i).to_string(),
                    name: optional_string(names, i),
                    key: optional_string(keys, i),
                    targets: list_strings(&targets.value(i)),
                    root: PathBuf::from(roots.value(i)),
                    file_count: file_counts.value(i),
                    size: sizes.value(i),
                    created_ms: timestamp_or_zero(createds, i),
                    modified_ms: timestamp_or_zero(modifieds, i),
                    files: Vec::new(),
                });
            }
        }
        let ids: Vec<&str> = attachments.iter().map(|a| a.id.as_str()).collect();
        let mut files = self.load_attachment_files(&ids).await?;
        for attachment in &mut attachments {
            attachment.files = files.remove(&attachment.id).unwrap_or_default();
        }
        Ok(attachments)
    }

    /// The files of the attachments `ids`, keyed by attachment id, in
    /// tree order. One query serves every attachment because the
    /// `attachment_file` table reads every attachment's bytes on each
    /// query.
    async fn load_attachment_files(
        &self,
        ids: &[&str],
    ) -> Result<HashMap<String, Vec<AttachmentFile>>, Box<dyn Error>> {
        let mut files: HashMap<String, Vec<AttachmentFile>> = HashMap::new();
        if ids.is_empty() {
            return Ok(files);
        }
        let list = ids
            .iter()
            .map(|id| format!("'{}'", sql_str(id)))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT attachment_id, path, size, text FROM attachment_file \
             WHERE attachment_id IN ({list})"
        );
        let batches = self.ctx.sql(&sql).await?.collect().await?;
        for batch in &batches {
            let attachment_ids = column::<StringArray>(batch, 0);
            let paths = column::<StringArray>(batch, 1);
            let sizes = column::<Int64Array>(batch, 2);
            let texts = column::<StringArray>(batch, 3);
            for i in 0..batch.num_rows() {
                files
                    .entry(attachment_ids.value(i).to_string())
                    .or_default()
                    .push(AttachmentFile {
                        path: paths.value(i).to_string(),
                        size: sizes.value(i),
                        text: optional_string(texts, i),
                    });
            }
        }
        Ok(files)
    }

    /// One page of recent sessions, newest first, for the session-open
    /// picker: `limit` rows starting `offset` rows in. A backend
    /// limited to projects lists the sessions of those projects alone.
    /// A backend limited to a dataset lists the dataset's members
    /// alone, in member order, as `gage session list --dataset` does.
    pub async fn list_recent(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<SessionListItem>, Box<dyn Error>> {
        let mut from = "session".to_string();
        let mut predicates = Vec::new();
        let mut order = "session.modified DESC";
        if let Some(dataset) = &self.dataset {
            from.push_str(" JOIN dataset_session m ON m.session_id = session.id");
            predicates.push(format!("m.dataset_id = '{}'", sql_str(dataset)));
            order = "m.session_num ASC";
        }
        if !self.projects.is_empty() {
            let literals: Vec<String> = self
                .projects
                .iter()
                .map(|project| format!("'{}'", sql_str(project)))
                .collect();
            predicates.push(format!("session.project IN ({})", literals.join(", ")));
        }
        let filter = if predicates.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", predicates.join(" AND "))
        };
        let sql = format!(
            "SELECT session.id, session.id_display, session.project, session.title, \
             session.modified, session.driver \
             FROM {from}{filter} ORDER BY {order} LIMIT {limit} OFFSET {offset}"
        );
        let batches = self.ctx.sql(&sql).await?.collect().await?;
        let mut items = Vec::new();
        for batch in &batches {
            let ids = column::<StringArray>(batch, 0);
            let displays = column::<StringArray>(batch, 1);
            let projects = column::<StringArray>(batch, 2);
            let titles = column::<StringArray>(batch, 3);
            let times = column::<TimestampMillisecondArray>(batch, 4);
            let drivers = column::<StringArray>(batch, 5);
            for i in 0..batch.num_rows() {
                let driver = self.row_driver(drivers.value(i))?;
                let project = if projects.is_valid(i) {
                    driver.format_project(projects.value(i), PROJECT_WIDTH)
                } else {
                    String::new()
                };
                items.push(SessionListItem {
                    id: ids.value(i).to_string(),
                    id_display: displays.value(i).to_string(),
                    project,
                    title: string_or_empty(titles, i),
                    time_ms: timestamp_or_zero(times, i),
                });
            }
        }
        Ok(items)
    }

    /// The driver that describes the session's entries and the
    /// content format they are in.
    fn body_source(&self, session: &Session) -> Result<BodySource, Box<dyn Error>> {
        let field = |key| {
            session
                .value
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
        };
        let driver = self.row_driver(field("driver"))?;
        Ok(BodySource::new(driver, field("content_format")))
    }

    /// The driver that names a listed row's project: the source's
    /// driver for a native row, the recorded driver for a stored one.
    fn row_driver(&self, driver_col: &str) -> Result<Arc<dyn Driver>, Box<dyn Error>> {
        match &self.kind {
            Kind::Native { driver, .. } => Ok(Arc::clone(driver)),
            Kind::Stored { .. } => {
                // The store records `"<name> <version>"`
                let name = driver_col
                    .split_once(' ')
                    .map_or(driver_col, |(name, _)| name);
                self.registry
                    .for_name(name)
                    .ok_or_else(|| format!("unknown session driver '{name}'").into())
            }
        }
    }

    /// Write a note on the session, on `line` when given. Returns the
    /// note as stored.
    pub fn add_note(
        &self,
        session_id: &str,
        line: Option<u32>,
        name: &str,
        text: String,
        author: &str,
    ) -> Result<Note, Box<dyn Error>> {
        let store = self.store()?;
        let target = match line {
            Some(line) => format!("session:{session_id}#{line}"),
            None => format!("session:{session_id}"),
        };
        let notes = NoteStore::from(&*store);
        let id = notes.create(NoteInput {
            name,
            value: NoteValue::Text(text),
            author,
            target: Some(&target),
            metadata: None,
            work_id: None,
            key: None,
        })?;
        note_from_full(notes.get(&id)?)
    }

    /// Replace a note's value. Returns the note as stored.
    pub fn edit_note(&self, note_id: &str, text: String) -> Result<Note, Box<dyn Error>> {
        let store = self.store()?;
        let notes = NoteStore::from(&*store);
        notes.edit(
            note_id,
            NoteEdit {
                value: Some(NoteValue::Text(text)),
                ..NoteEdit::default()
            },
        )?;
        note_from_full(notes.get(note_id)?)
    }

    pub fn delete_note(&self, note_id: &str) -> Result<(), Box<dyn Error>> {
        let store = self.store()?;
        NoteStore::from(&*store).delete(note_id)?;
        Ok(())
    }

    fn store(&self) -> Result<MutexGuard<'_, Store>, Box<dyn Error>> {
        match &self.kind {
            Kind::Stored { pending: true, .. } => {
                Err("notes cannot target a pending publish session".into())
            }
            Kind::Stored { remote: true, .. } => {
                Err("notes cannot target a session fetched from a remote".into())
            }
            Kind::Stored { store, .. } => Ok(store
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())),
            Kind::Native { .. } => Err("notes require a stored session".into()),
        }
    }
}

/// A native backend before it is opened: the source, whether the
/// runtime's own in-flight agent sessions are read, and where the
/// source keeps its derived state.
pub struct NativeBackend {
    spec: String,
    show_agents: bool,
    cache_root: Option<PathBuf>,
}

impl NativeBackend {
    /// Read the runtime's own in-flight agent sessions too. The live
    /// scan view opens a running agent through such a backend.
    pub fn show_agents(mut self) -> Self {
        self.show_agents = true;
        self
    }

    /// Keep the source's derived state under `root` rather than the
    /// default cache root.
    pub fn cache_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.cache_root = Some(root.into());
        self
    }

    pub async fn open(self) -> Result<Backend, Box<dyn Error>> {
        let registry = DriverRegistry::builtin();
        let (driver, spec) = registry
            .resolve_source(&self.spec)
            .map_err(|e| format!("{}: {e}", self.spec))?;
        let mut ctx = ContextBuilder::new(None);
        if self.show_agents {
            ctx = ctx.show_agents();
        }
        if let Some(root) = self.cache_root {
            ctx = ctx.cache_root(root);
        }
        Ok(Backend {
            ctx: ctx.build_source(&spec)?,
            kind: Kind::Native { driver },
            registry: Arc::new(registry),
            projects: Vec::new(),
            dataset: None,
        })
    }
}

/// A row in the session-open picker.
pub struct SessionListItem {
    pub id: String,
    /// The short display form of `id`
    pub id_display: String,
    /// The project as the driver displays it; empty when unrecorded
    pub project: String,
    pub title: String,
    /// The session file's modification time for a source, the
    /// store's `modified` marker for the store
    pub time_ms: i64,
}

fn note_from_full(full: NoteFull) -> Result<Note, Box<dyn Error>> {
    let (line, line_end) = match &full.target {
        Some(target) => target_lines(target)?,
        None => (None, None),
    };
    Ok(Note {
        id: full.id,
        name: full.name,
        value: full.value,
        author: full.author,
        line,
        line_end,
        metadata: full.metadata,
        created_ms: full.created_ms,
        modified_ms: full.modified_ms,
    })
}

/// The first range of a target URL's line selection: `#12` gives
/// `(12, None)`, `#12-20,31` gives `(12, 20)`, no fragment gives
/// `(None, None)`.
fn target_lines(target: &str) -> Result<(Option<u32>, Option<u32>), Box<dyn Error>> {
    let Some(fragment) = url::parse(target)?.fragment else {
        return Ok((None, None));
    };
    let selection: LineSelection = fragment.parse()?;
    let Some(&(start, end)) = selection.ranges().first() else {
        return Ok((None, None));
    };
    let start = u32::try_from(start)?;
    let end = u32::try_from(end)?;
    Ok((Some(start), (start != end).then_some(end)))
}

/// Replace the row's `summary` text with the JSON object it holds, so
/// the pane's YAML nests its keys. The `summary` column is a text
/// column that carries a JSON object; a value that does not parse is
/// left as text, which the pane still shows.
fn nest_summary(row: &mut Value) {
    let Some(summary) = row.get_mut("summary") else {
        return;
    };
    let Some(text) = summary.as_str() else {
        return;
    };
    if let Ok(parsed) = serde_json::from_str::<Value>(text) {
        *summary = parsed;
    }
}

fn first_row_as_value(batch: &RecordBatch) -> Result<Value, Box<dyn Error>> {
    let keep: Vec<usize> = batch
        .schema()
        .fields()
        .iter()
        .enumerate()
        .filter(|(_, f)| !is_system(f))
        .map(|(i, _)| i)
        .collect();
    let row = batch.slice(0, 1).project(&keep)?;
    let mut buf: Vec<u8> = Vec::new();
    let mut writer = ArrayWriter::new(&mut buf);
    writer.write(&row)?;
    writer.finish()?;
    let arr: Vec<Value> = serde_json::from_slice(&buf)?;
    Ok(arr.into_iter().next().unwrap_or(Value::Null))
}

fn column<T: 'static>(batch: &RecordBatch, idx: usize) -> &T {
    batch
        .column(idx)
        .as_any()
        .downcast_ref::<T>()
        .expect("column type matches the session, entry, or note schema")
}

fn optional_string(col: &StringArray, i: usize) -> Option<String> {
    col.is_valid(i).then(|| col.value(i).to_string())
}

/// The strings of one list cell.
fn list_strings(cell: &ArrayRef) -> Vec<String> {
    let strings = cell
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("attachment targets hold strings");
    (0..strings.len())
        .map(|i| strings.value(i).to_string())
        .collect()
}

fn string_or_empty(col: &StringArray, i: usize) -> String {
    if col.is_valid(i) {
        col.value(i).to_string()
    } else {
        String::new()
    }
}

fn timestamp_or_zero(col: &TimestampMillisecondArray, i: usize) -> i64 {
    if col.is_valid(i) { col.value(i) } else { 0 }
}

/// Escape a value for a single-quoted SQL literal
fn sql_str(s: &str) -> String {
    s.replace('\'', "''")
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Read;

    use gage_core::uuid::new_uuid;
    use gage_session::SourceOptions;
    use gage_store::{
        AttachmentSpec, AttachmentStore, SessionAttrsRecord, SessionDirLayout, SessionStore,
    };
    use tempfile::TempDir;

    use gage_session::{BodyAttr, BodyBlock};

    use super::*;
    use crate::doc::Body;

    fn blocks(doc: &Document, index: usize) -> Vec<BodyBlock> {
        match doc.entry_body(index) {
            Some(Body::Entry(body)) => body.blocks,
            _ => panic!("entry {index} has a driver body"),
        }
    }

    fn markdown(text: &str) -> Vec<BodyBlock> {
        vec![BodyBlock::Markdown(text.to_string())]
    }

    /// A native Claude session in a temporary source, also added to a
    /// temporary store: the source spec, the native id, the store,
    /// and the Gage session id. The temp dirs are returned to keep
    /// them alive.
    pub(crate) struct Fixture {
        pub spec: String,
        pub native_id: String,
        pub store: Store,
        pub session_id: String,
        /// Where the source keeps its derived state, beside the store
        pub cache_root: PathBuf,
        _dirs: (TempDir, TempDir),
    }

    pub(crate) fn fixture() -> Fixture {
        fixture_with_content(concat!(
            r#"{"type":"user","uuid":"u1","timestamp":"2025-01-01T00:00:00Z","cwd":"/w/proj","message":{"role":"user","content":"hello there"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a1","timestamp":"2025-01-01T00:00:01Z","message":{"role":"assistant","model":"claude-x","content":[{"type":"text","text":"hi"}]}}"#,
            "\n",
        ))
    }

    /// The fixture over a session whose JSONL is `content`.
    pub(crate) fn fixture_with_content(content: &str) -> Fixture {
        let claude_root = tempfile::tempdir().unwrap();
        let native_id = "11111111-2222-3333-4444-555555555555";
        let project_dir = claude_root.path().join("projects").join("-w-proj");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(project_dir.join(format!("{native_id}.jsonl")), content).unwrap();
        let store_root = tempfile::tempdir().unwrap();
        let path = store_root.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &store_root.path().join("cache")).unwrap();
        let cache_root = store_root.path().join("cache");
        let spec = format!("claude:{}", claude_root.path().display());
        let registry = DriverRegistry::builtin();
        let driver = registry.resolve_source(&spec).unwrap().0;
        let source = driver
            .open_source(SourceOptions::new(&spec).cache_root(&cache_root))
            .unwrap();
        let mut native = source.open_native(native_id).unwrap();
        let session_id = SessionStore::from(&store)
            .add(driver.as_ref(), native.as_mut())
            .unwrap()
            .id;
        Fixture {
            spec,
            native_id: native_id.to_string(),
            store,
            session_id,
            cache_root,
            _dirs: (claude_root, store_root),
        }
    }

    /// The fixture over a Codex session whose rollout is the Codex
    /// driver's test rollout.
    fn codex_fixture() -> Fixture {
        let rollout = include_str!("../../gage-codex/testdata/rollout.jsonl");
        let native_id = "00000000-0000-7000-8000-000000000001";
        let codex_home = tempfile::tempdir().unwrap();
        let day = codex_home.path().join("sessions/2026/01/02");
        std::fs::create_dir_all(&day).unwrap();
        let file = format!("rollout-2026-01-02T03-04-05-{native_id}.jsonl");
        std::fs::write(day.join(file), rollout).unwrap();
        let store_root = tempfile::tempdir().unwrap();
        let path = store_root.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let cache_root = store_root.path().join("cache");
        let store = Store::open_with_cache_root(&path, &cache_root).unwrap();
        let spec = format!("codex:{}", codex_home.path().display());
        let registry = DriverRegistry::builtin();
        let driver = registry.resolve_source(&spec).unwrap().0;
        let source = driver
            .open_source(SourceOptions::new(&spec).cache_root(&cache_root))
            .unwrap();
        let mut native = source.open_native(native_id).unwrap();
        let session_id = SessionStore::from(&store)
            .add(driver.as_ref(), native.as_mut())
            .unwrap()
            .id;
        Fixture {
            spec,
            native_id: native_id.to_string(),
            store,
            session_id,
            cache_root,
            _dirs: (codex_home, store_root),
        }
    }

    /// A Codex session's rows are labelled by who produced the
    /// message, not by the entry types Codex names, and its tool call
    /// rows pair with the `tool_use` table as any driver's do. The
    /// stored and native backends agree.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_codex_session_loads_with_labels_tool_calls_and_bodies() {
        let f = codex_fixture();
        let labels_of = |doc: &Document| -> Vec<(u32, String)> {
            doc.entries
                .iter()
                .filter(|e| e.message_subtype.is_some())
                .map(|e| (e.line, e.label().to_string()))
                .collect()
        };
        let expected_labels = [
            (4, "meta"),
            (5, "meta"),
            (7, "user"),
            (9, "thinking"),
            (11, "assistant"),
            (12, "tool_use"),
            (15, "tool_result"),
            (16, "tool_use"),
            (19, "tool_result"),
            (20, "assistant"),
        ]
        .map(|(line, label)| (line, label.to_string()));

        let stored = Backend::stored(f.store).await;
        let native = Backend::native(&f.spec)
            .cache_root(&f.cache_root)
            .open()
            .await
            .unwrap();
        let docs = [
            stored.load(&f.session_id).await.unwrap(),
            native.load(&f.native_id).await.unwrap(),
        ];
        for doc in &docs {
            assert_eq!(doc.entries.len(), 23);
            assert_eq!(doc.entries[0].label(), "session_meta");
            assert_eq!(labels_of(doc), expected_labels);
            let calls: Vec<(u32, Option<u32>, &str)> = doc
                .tool_uses
                .iter()
                .map(|t| (t.line, t.result_line, t.name.as_str()))
                .collect();
            assert_eq!(
                calls,
                [
                    (12, Some(15), "exec_command"),
                    (16, Some(19), "apply_patch"),
                    (16, Some(19), "mcp__gage__query"),
                ]
            );
            // Line 16 made two calls; line 7 is the prompt
            assert!(matches!(doc.entry_body(15), Some(Body::ToolCalls(calls)) if calls.len() == 2));
            assert!(matches!(doc.entry_body(6), Some(Body::Entry(_))));
        }
    }

    /// Turns number the assistant rows by API response: the rows of one
    /// response share a turn, and a row without a response id has none.
    /// The stored and native backends agree.
    #[tokio::test(flavor = "multi_thread")]
    async fn turns_group_assistant_rows_by_response_id() {
        let f = fixture_with_content(concat!(
            r#"{"type":"user","uuid":"u1","timestamp":"2025-01-01T00:00:00Z","cwd":"/w/proj","message":{"role":"user","content":"one"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a1","timestamp":"2025-01-01T00:00:01Z","message":{"id":"msg_1","role":"assistant","model":"claude-x","content":[{"type":"text","text":"a"}]}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a2","timestamp":"2025-01-01T00:00:02Z","message":{"id":"msg_1","role":"assistant","model":"claude-x","content":[{"type":"text","text":"b"}]}}"#,
            "\n",
            r#"{"type":"user","uuid":"u2","timestamp":"2025-01-01T00:00:03Z","message":{"role":"user","content":"two"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a3","timestamp":"2025-01-01T00:00:04Z","message":{"id":"msg_2","role":"assistant","model":"claude-x","content":[{"type":"text","text":"c"}]}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a4","timestamp":"2025-01-01T00:00:05Z","message":{"role":"assistant","model":"claude-x","content":[{"type":"text","text":"d"}]}}"#,
            "\n",
        ));
        let expected = vec![None, Some(1), Some(1), None, Some(2), None];

        let stored = Backend::stored(f.store).await;
        let doc = stored.load(&f.session_id).await.unwrap();
        assert_eq!(doc.entries.len(), 6);
        assert_eq!(doc.turns, expected);

        let native = Backend::native(&f.spec)
            .cache_root(&f.cache_root)
            .open()
            .await
            .unwrap();
        let doc = native.load(&f.native_id).await.unwrap();
        assert_eq!(doc.turns, expected);
    }

    /// A tool call row's calls and a tool result row's results come
    /// from the `tool_use` table, paired by line. The stored and native
    /// backends agree.
    #[tokio::test(flavor = "multi_thread")]
    async fn tool_uses_load_from_the_tool_use_table() {
        let f = fixture_with_content(concat!(
            r#"{"type":"user","uuid":"u1","timestamp":"2025-01-01T00:00:00Z","cwd":"/w/proj","message":{"role":"user","content":"list"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a1","timestamp":"2025-01-01T00:00:01Z","message":{"id":"msg_1","role":"assistant","model":"claude-x","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls"}},{"type":"tool_use","id":"toolu_2","name":"Read","input":{"file_path":"/w/proj/a"}}]}}"#,
            "\n",
            r#"{"type":"user","uuid":"u2","timestamp":"2025-01-01T00:00:02Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"a\nb"},{"type":"tool_result","tool_use_id":"toolu_2","content":"missing","is_error":true}]}}"#,
            "\n",
        ));
        let expected = vec![
            ToolUse {
                line: 2,
                result_line: Some(3),
                name: "Bash".into(),
                input: r#"{"command":"ls"}"#.into(),
                output: Some("a\nb".into()),
                is_error: Some(false),
            },
            ToolUse {
                line: 2,
                result_line: Some(3),
                name: "Read".into(),
                input: r#"{"file_path":"/w/proj/a"}"#.into(),
                output: Some("missing".into()),
                is_error: Some(true),
            },
        ];

        let stored = Backend::stored(f.store).await;
        let doc = stored.load(&f.session_id).await.unwrap();
        assert_eq!(doc.entries[1].message_subtype.as_deref(), Some("tool_use"));
        assert_eq!(
            doc.entries[2].message_subtype.as_deref(),
            Some("tool_result")
        );
        assert_eq!(doc.tool_uses, expected);

        let native = Backend::native(&f.spec)
            .cache_root(&f.cache_root)
            .open()
            .await
            .unwrap();
        let doc = native.load(&f.native_id).await.unwrap();
        assert_eq!(doc.tool_uses, expected);
    }

    #[test]
    fn page_size_is_two_screens_with_a_floor() {
        assert_eq!(page_size_for_rows(24), 50);
        assert_eq!(page_size_for_rows(35), 50);
        assert_eq!(page_size_for_rows(36), 52);
        assert_eq!(page_size_for_rows(60), 100);
        assert_eq!(page_size_for_rows(0), 50);
    }

    #[test]
    fn target_lines_reads_the_first_range() {
        assert_eq!(target_lines("session:abc").unwrap(), (None, None));
        assert_eq!(target_lines("session:abc#12").unwrap(), (Some(12), None));
        assert_eq!(
            target_lines("session:abc#12-20,31").unwrap(),
            (Some(12), Some(20))
        );
    }

    #[test]
    fn target_lines_rejects_a_line_beyond_u32() {
        let beyond = u64::from(u32::MAX) + 1;
        assert!(target_lines(&format!("session:abc#{beyond}")).is_err());
        assert!(target_lines(&format!("session:abc#1-{beyond}")).is_err());
    }

    /// A loaded entry's body is the driver's, over the value the
    /// driver's codec decodes: a message with text after its leading
    /// tags shows the text, and a message that is all tags shows the
    /// tags.
    #[tokio::test]
    async fn loaded_entries_have_the_drivers_body() {
        let f = fixture_with_content(concat!(
            r#"{"type":"user","uuid":"u1","timestamp":"2025-01-01T00:00:00Z","cwd":"/w/proj","message":{"role":"user","content":"<ide_opened_file>a.rs</ide_opened_file>\nhello there"}}"#,
            "\n",
            r#"{"type":"user","uuid":"u2","timestamp":"2025-01-01T00:00:01Z","message":{"role":"user","content":"<command-name>/gage:publish</command-name>"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a1","timestamp":"2025-01-01T00:00:02Z","message":{"role":"assistant","model":"claude-x","content":[{"type":"text","text":"hi"}]}}"#,
            "\n",
        ));
        let backend = Backend::stored(f.store).await;
        let doc = backend.load(&f.session_id).await.unwrap();
        assert_eq!(blocks(&doc, 0), markdown("hello there"));
        assert_eq!(
            blocks(&doc, 1),
            [BodyBlock::Attrs(vec![BodyAttr::new(
                "command-name",
                "/gage:publish"
            )])]
        );
        assert_eq!(blocks(&doc, 2), markdown("hi"));
        let keys: Vec<&str> = doc.entries[0]
            .value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["type", "uuid", "timestamp", "cwd", "message"]);
    }

    /// The store backend reads the session, its entries, and its
    /// notes anchored by line, and writes notes back through the
    /// store; the system columns stay out of the session value.
    #[tokio::test]
    async fn stored_backend_loads_and_writes_notes() {
        let f = fixture();
        let backend = Backend::stored(f.store).await;
        assert!(backend.supports_notes());
        assert!(!backend.is_native());

        let doc = backend.load(&f.session_id).await.unwrap();
        assert_eq!(doc.entries.len(), 2);
        assert_eq!(doc.entries[0].entry_type(), "user");
        // 2025-01-01T00:00:00Z and one second later
        assert_eq!(doc.entries[0].timestamp_ms, Some(1_735_689_600_000));
        assert_eq!(doc.entries[1].timestamp_ms, Some(1_735_689_601_000));
        assert_eq!(blocks(&doc, 0), markdown("hello there"));
        assert_eq!(blocks(&doc, 1), markdown("hi"));
        let origin = doc.session.value["origin"].as_str().unwrap();
        assert!(origin.ends_with(&f.native_id), "{origin}");
        assert!(doc.session.value.get("locator").is_none());
        let summary = doc.session.value["summary"]
            .as_object()
            .expect("the summary column should load as a nested object");
        assert!(summary.contains_key("message_count"));
        assert!(!doc.session.pending);
        assert!(doc.notes.is_empty());
        // The row holds the members the root row shows, as the table
        // has them
        let row = &doc.session.value;
        assert_eq!(row["title"], "hello there");
        assert_eq!(row["project"], "-w-proj");
        assert_eq!(row["session_type"], "claude");
        assert!(row["model"].is_string(), "{row}");
        assert!(row["size"].is_u64(), "{row}");
        assert_eq!(row["message_count"], 2);
        assert!(row["created"].is_string(), "{row}");

        let note = backend
            .add_note(
                &f.session_id,
                Some(2),
                "comment",
                "on line two".into(),
                "user:t",
            )
            .unwrap();
        assert_eq!((note.line, note.line_end), (Some(2), None));
        let whole = backend
            .add_note(
                &f.session_id,
                None,
                "comment",
                "whole session".into(),
                "user:t",
            )
            .unwrap();
        assert_eq!(whole.line, None);

        let doc = backend.load(&f.session_id).await.unwrap();
        assert_eq!(doc.notes.len(), 2);
        assert_eq!(doc.notes_for_line(2)[0].text(), "on line two");
        assert_eq!(doc.session_notes()[0].text(), "whole session");

        let edited = backend.edit_note(&note.id, "revised".into()).unwrap();
        assert_eq!(edited.text(), "revised");
        backend.delete_note(&whole.id).unwrap();
        let doc = backend.load(&f.session_id).await.unwrap();
        assert_eq!(doc.notes.len(), 1);
        assert_eq!(doc.notes[0].text(), "revised");

        let recent = backend.list_recent(10, 0).await.unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].id, f.session_id);
    }

    /// The stored backend loads the attachments whose targets include
    /// the session, each with its files and their text, and leaves out
    /// an attachment that targets nothing. A file whose bytes are not
    /// UTF-8 has no text.
    #[tokio::test(flavor = "multi_thread")]
    async fn stored_backend_loads_the_attachments_that_target_the_session() {
        let f = fixture();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("settings.json"), "{\"a\": 1}").unwrap();
        std::fs::write(root.path().join("blob.bin"), [0xff, 0xfe, 0x00]).unwrap();
        let includes = vec!["settings.json".to_string(), "blob.bin".to_string()];
        let attachments = AttachmentStore::from(&f.store);
        let target = format!("session:{}", f.session_id);
        let targeted = attachments
            .add(&AttachmentSpec {
                name: Some("cfg"),
                key: None,
                targets: std::slice::from_ref(&target),
                root: root.path(),
                includes: &includes,
                excludes: &[],
            })
            .unwrap();
        attachments
            .add(&AttachmentSpec {
                name: Some("other"),
                key: None,
                targets: &[],
                root: root.path(),
                includes: &includes,
                excludes: &[],
            })
            .unwrap();

        let backend = Backend::stored(f.store).await;
        let doc = backend.load(&f.session_id).await.unwrap();
        assert_eq!(doc.attachments.len(), 1);
        let attachment = &doc.attachments[0];
        assert_eq!(attachment.id, targeted.id);
        assert_eq!(attachment.name.as_deref(), Some("cfg"));
        assert_eq!(attachment.key, None);
        assert_eq!(attachment.targets, [target]);
        assert_eq!(attachment.root, root.path());
        assert_eq!(attachment.file_count, 2);
        assert_eq!(attachment.size, 11);
        assert!(attachment.created_ms > 0);
        let paths: Vec<&str> = attachment.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["blob.bin", "settings.json"]);
        let settings = attachment.file("settings.json").unwrap();
        assert_eq!(settings.size, 8);
        assert_eq!(settings.text.as_deref(), Some("{\"a\": 1}"));
        let blob = attachment.file("blob.bin").unwrap();
        assert_eq!(blob.size, 3);
        assert_eq!(blob.text, None);
    }

    /// A backend limited to projects lists the sessions of those
    /// projects alone in the picker, and still loads a session of any
    /// project by id.
    #[tokio::test]
    async fn a_project_limits_the_picker_and_not_a_load_by_id() {
        let f = fixture();
        let open = || async {
            Backend::native(&f.spec)
                .cache_root(&f.cache_root)
                .open()
                .await
                .unwrap()
        };
        let recent = open().await.list_recent(10, 0).await.unwrap();
        assert_eq!(recent.len(), 1);

        let limited = |projects: &[&str]| projects.iter().map(|p| p.to_string()).collect();
        let backend = open()
            .await
            .with_projects(limited(&["-w-other", "-w-proj"]));
        let recent = backend.list_recent(10, 0).await.unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].id, f.native_id);

        let backend = open().await.with_projects(limited(&["-w-other"]));
        assert!(backend.list_recent(10, 0).await.unwrap().is_empty());
        let doc = backend.load(&f.native_id).await.unwrap();
        assert_eq!(doc.entries.len(), 2);

        let stored = Backend::stored(f.store)
            .await
            .with_projects(limited(&["-w-other"]));
        assert!(stored.list_recent(10, 0).await.unwrap().is_empty());
    }

    /// The native backend reads the same session by native id, with
    /// no notes and the note writes refused.
    #[tokio::test]
    async fn native_backend_loads_without_notes() {
        let f = fixture();
        let backend = Backend::native(&f.spec)
            .cache_root(&f.cache_root)
            .open()
            .await
            .unwrap();
        assert!(backend.is_native());
        assert!(!backend.supports_notes());

        let doc = backend.load(&f.native_id).await.unwrap();
        assert!(
            f.cache_root.is_dir(),
            "the source's cache is under the given root"
        );
        assert_eq!(doc.entries.len(), 2);
        assert_eq!(doc.session.value["id"], f.native_id);
        assert!(doc.session.value.get("locator").is_none());
        assert!(doc.notes.is_empty());
        assert!(doc.attachments.is_empty());
        // The native row names its session type and carries the
        // file's modification time, with no created time
        let row = &doc.session.value;
        assert_eq!(row["title"], "hello there");
        assert_eq!(row["project"], "-w-proj");
        assert_eq!(row["session_type"], "claude");
        assert_eq!(row["message_count"], 2);
        assert!(row["modified"].is_string(), "{row}");
        assert!(row.get("created").is_none_or(Value::is_null), "{row}");
        assert!(
            backend
                .add_note(&f.native_id, None, "comment", "x".into(), "user:t")
                .is_err()
        );

        let recent = backend.list_recent(10, 0).await.unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].id, f.native_id);
        // The driver shows a project it cannot resolve by its stored name
        assert_eq!(recent[0].project, "-w-proj");
    }

    /// The pending backend lists the session directories it is given
    /// and not the stored sessions, loads one with its redactions,
    /// marks it pending, and takes no notes.
    #[tokio::test(flavor = "multi_thread")]
    async fn pending_backend_loads_session_directories_without_notes() {
        let f = fixture();
        let sessions = SessionStore::from(&f.store);
        let original = sessions.get(&f.session_id).unwrap();
        // A derived copy of the original as a session directory
        let mut text = String::new();
        sessions
            .content(&original.commit_sha)
            .open("session.jsonl")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        let id = new_uuid();
        let dir = f.cache_root.join("publish").join(&id);
        let layout = SessionDirLayout::new(&dir);
        std::fs::create_dir_all(layout.files_dir()).unwrap();
        let attrs = SessionAttrsRecord {
            origin: format!("session:{}@{}", original.id, original.commit_sha),
            ..original.attrs
        };
        std::fs::write(layout.attrs_file(), serde_json::to_vec(&attrs).unwrap()).unwrap();
        std::fs::write(
            layout.changes_file(),
            r#"[["text", 1, "/message/content", 6, 11, "pii", "filter:pii"]]"#,
        )
        .unwrap();
        std::fs::write(layout.files_dir().join("session.jsonl"), text).unwrap();
        let pending = ExternalSession {
            id: id.clone(),
            dir,
        };

        let backend = Backend::pending(Arc::new(Mutex::new(f.store)), vec![pending.clone()]).await;
        assert!(!backend.supports_notes());
        assert!(!backend.is_native());

        let recent = backend.list_recent(10, 0).await.unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].id, pending.id);

        let doc = backend.load(&pending.id).await.unwrap();
        assert!(doc.session.pending);
        assert_eq!(doc.entries.len(), 2);
        assert_eq!(blocks(&doc, 0), markdown("hello there"));
        assert_eq!(doc.redactions.len(), 1);
        assert!(doc.notes.is_empty());
        let origin = doc.session.value["origin"].as_str().unwrap();
        assert!(origin.starts_with("session:"), "{origin}");

        let err = backend
            .add_note(&pending.id, None, "comment", "x".into(), "user:t")
            .unwrap_err();
        assert!(err.to_string().contains("pending"), "{err}");
    }
}
