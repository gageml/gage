use std::sync::{Arc, Mutex};

use anyhow::Context;
use clap::{Args, Subcommand};
use cliclack as cli;
use console::style;
use datafusion::arrow::array::{Array, Int64Array, StringArray, TimestampMillisecondArray};
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::prelude::SessionContext;
use gage_core::uuid::short_uuid;
use gage_query::ContextBuilder;
use gage_store::{NOTE_TYPE, NoteEdit, NoteFull, NoteInput, NoteStore, NoteValue, Store, url};
use tabled::{
    Table,
    settings::{
        Color, Style,
        object::{Cell, Columns, Object, Rows},
    },
};

use crate::cmd_session::run_query;
use crate::dialog::{self, DialogError};
use crate::error::CliError;
use crate::human::count;
use crate::source;
use crate::style::{self, IdKind, styled_id};
use crate::target::resolve_target;
use crate::text_arg::text_value;

#[derive(Subcommand)]
pub enum NoteCommand {
    /// List notes
    List(NoteListArgs),

    /// Add a note
    Add(NoteAddArgs),

    /// Show a note
    Show(NoteShowArgs),

    /// Edit a note
    Edit(NoteEditArgs),

    /// Delete notes
    Delete(NoteDeleteArgs),
}

#[derive(Args)]
pub struct NoteListArgs {
    /// Show notes with this name
    #[arg(long)]
    name: Option<String>,

    #[command(flatten)]
    limit: crate::limit::LimitArgs,

    /// Show full note ID
    #[arg(long)]
    full_id: bool,
}

#[derive(Args)]
pub struct NoteAddArgs {
    /// Note text or @PATH to read a file
    ///
    /// Text cannot begin with a literal @
    text: Option<String>,

    /// Note target (ID or prefix)
    ///
    /// An object ID (or unique prefix), optionally followed by '#' and
    /// a line selection such as '12', '12-20', or '12-20,31'. A line
    /// selection applies to a session and limits the match to
    /// sessions.
    #[arg(short, long)]
    target: Option<String>,

    /// Note name (default "comment")
    #[arg(short, long)]
    name: Option<String>,

    /// Store text as JSON
    #[arg(long)]
    json: bool,

    /// Note metadata as a JSON object
    #[arg(short, long, value_name = "JSON")]
    metadata: Option<String>,

    /// Author username (default $USER)
    #[arg(short, long)]
    user: Option<String>,

    /// Skip prompts
    ///
    /// Requires TEXT; other values take their defaults
    #[arg(short, long)]
    yes: bool,
}

#[derive(Args)]
pub struct NoteShowArgs {
    /// Note to show (ID or prefix)
    id: String,

    /// Show note docs
    #[arg(short, long)]
    doc: bool,
}

#[derive(Args)]
pub struct NoteEditArgs {
    /// Note to edit (ID or prefix)
    id: String,

    /// New note text or @PATH to read a file
    ///
    /// Text cannot begin with a literal @
    text: Option<String>,

    /// New note target (ID or prefix)
    ///
    /// An object ID (or unique prefix), optionally followed by '#' and
    /// a line selection
    #[arg(short, long)]
    target: Option<String>,

    /// New note name
    #[arg(short, long)]
    name: Option<String>,

    /// Store text as JSON
    #[arg(long)]
    json: bool,

    /// Skip prompts
    ///
    /// Requires TEXT, --name, or --target; other values are kept
    #[arg(short, long)]
    yes: bool,
}

#[derive(Args)]
pub struct NoteDeleteArgs {
    /// Notes to delete (ID or prefix)
    #[arg(required = true)]
    ids: Vec<String>,

    /// Skip confirmation prompt
    #[arg(short, long)]
    yes: bool,
}

impl NoteCommand {
    /// The command's name when it writes the store, which
    /// `--stored-remote` does not apply to
    pub fn writes(&self) -> Option<&'static str> {
        match self {
            NoteCommand::List(_) | NoteCommand::Show(_) => None,
            NoteCommand::Add(_) => Some("gage note add"),
            NoteCommand::Edit(_) => Some("gage note edit"),
            NoteCommand::Delete(_) => Some("gage note delete"),
        }
    }
}

pub async fn list(stored_remote: Option<String>, args: NoteListArgs) -> Result<(), CliError> {
    let store = source::open_stored(stored_remote.as_deref()).context("gage note list")?;
    let ctx = ContextBuilder::new(Some(Arc::new(Mutex::new(store))))
        .build()
        .await;
    let where_clause = match &args.name {
        Some(name) => format!(" WHERE name = '{}'", name.replace('\'', "''")),
        None => String::new(),
    };
    let limit_clause = match args.limit.fetch_limit() {
        Some(n) => format!(" LIMIT {n}"),
        None => String::new(),
    };
    let sql = format!(
        "SELECT id, id_prefix, name, text, value, target, scan, created \
         FROM note{where_clause} ORDER BY created DESC{limit_clause}"
    );
    let batches = run_query(&ctx, &sql).await.context("gage note list")?;
    let total = count_rows(&ctx, &format!("SELECT COUNT(*) FROM note{where_clause}"))
        .await
        .context("gage note list")?;
    if total == 0 {
        println!("No notes found");
        return Ok(());
    }

    let header: Vec<String> = ["Id", "Name", "Value", "Target", "Scan", "Created"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let mut rows: Vec<Vec<String>> = Vec::new();
    for batch in &batches {
        let ids = column::<StringArray>(batch, 0);
        let prefixes = column::<StringArray>(batch, 1);
        let names = column::<StringArray>(batch, 2);
        let texts = column::<StringArray>(batch, 3);
        let values = column::<StringArray>(batch, 4);
        let targets = column::<StringArray>(batch, 5);
        let scans = column::<StringArray>(batch, 6);
        let createds = column::<TimestampMillisecondArray>(batch, 7);
        for i in 0..batch.num_rows() {
            let id = ids.value(i);
            let shown = if args.full_id { id } else { short_uuid(id) };
            // A text note shows its text; a JSON note its compact JSON
            let raw = if texts.is_valid(i) {
                texts.value(i)
            } else {
                values.value(i)
            };
            let target = if targets.is_valid(i) {
                target_cell(targets.value(i))
            } else {
                String::new()
            };
            let scan = if scans.is_valid(i) {
                short_uuid(scans.value(i)).to_string()
            } else {
                String::new()
            };
            let created = if createds.is_valid(i) {
                crate::human::format_elapsed_ms(createds.value(i))
            } else {
                String::new()
            };
            rows.push(vec![
                styled_id(shown, prefixes.value(i), IdKind::Gage),
                names.value(i).to_string(),
                value_cell(raw),
                target,
                scan,
                created,
            ]);
        }
    }
    let shown = rows.len();

    let mut table = Table::from_iter(std::iter::once(header).chain(rows));
    table.with(Style::rounded());
    style::truncate_to(
        &mut table,
        style::stdout_width(),
        style::IdAwarePriority::new(args.full_id),
    );
    table
        .modify(Rows::first(), style::tty(Color::FG_BRIGHT_YELLOW))
        .modify(
            Columns::one(2).not(Rows::first()),
            style::tty(Color::FG_BRIGHT_CYAN),
        )
        .modify(Columns::new(3..6).not(Rows::first()), style::dim());
    println!("{table}");

    args.limit.print_summary(shown, total, "note");
    Ok(())
}

/// The single count a `SELECT COUNT(*)` query returns
pub(crate) async fn count_rows(
    ctx: &SessionContext,
    sql: &str,
) -> datafusion::error::Result<usize> {
    let batches = run_query(ctx, sql).await?;
    Ok(batches
        .first()
        .map(|b| column::<Int64Array>(b, 0).value(0) as usize)
        .unwrap_or(0))
}

fn column<T: 'static>(batch: &RecordBatch, idx: usize) -> &T {
    batch
        .column(idx)
        .as_any()
        .downcast_ref::<T>()
        .expect("column type matches note-table schema")
}

/// Target cell: the type name, a space, and the short id with any
/// line selection, e.g. `session 6tyx7fs2#12-20`. A value that is not
/// a Gage URL is shown as stored.
pub(crate) fn target_cell(target: &str) -> String {
    let Ok(parsed) = url::parse(target) else {
        return target.to_string();
    };
    let id = short_uuid(parsed.body);
    match parsed.fragment {
        Some(fragment) => format!("{} {id}#{fragment}", parsed.scheme),
        None => format!("{} {id}", parsed.scheme),
    }
}

/// One-line cell for a note value: flattened to a single line and
/// cut at 400 chars
pub(crate) fn value_cell(raw: &str) -> String {
    let flattened: String = raw
        .split(['\n', '\r'])
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if flattened.len() > 400 {
        let mut end = 400;
        while !flattened.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &flattened[..end])
    } else {
        flattened
    }
}

pub fn add(args: NoteAddArgs) -> Result<(), CliError> {
    if args.yes && args.text.is_none() {
        return Err(CliError::message("gage note add: --yes requires TEXT"));
    }
    let store = Store::open(&gage_store::store_path()).context("gage note add")?;
    let target = args
        .target
        .as_deref()
        .map(|input| resolve_target(&store, input))
        .transpose()
        .map_err(|e| CliError::message(format!("gage note add: {e}")))?;
    let metadata = args
        .metadata
        .as_deref()
        .map(parse_metadata)
        .transpose()
        .map_err(|e| CliError::message(format!("gage note add: {e}")))?;

    dialog::run("Add note", || {
        if let Some(url) = &target {
            cli::log::step(format!("Target\n{}", style(url).dim()))?;
        }
        if let Some(m) = &metadata {
            cli::log::step(format!("Metadata\n{}", style(m).dim()))?;
        }
        let label = if args.json { "JSON" } else { "Text" };
        let given = args
            .text
            .as_deref()
            .map(|value| text_value("gage note add", "TEXT", value))
            .transpose()?;
        let text: String = match given {
            Some(ref t) => {
                cli::log::step(format!("{label}\n{}", style(t).dim()))?;
                t.clone()
            }
            None if args.json => cli::input(label)
                .validate(|s: &String| {
                    serde_json::from_str::<serde_json::Value>(s)
                        .map(|_| ())
                        .map_err(|e| format!("not valid JSON: {e}"))
                })
                .interact()?,
            None => cli::input(label).interact()?,
        };
        // Validate the value before any further prompt so a bad
        // argument fails first
        let value = if args.json {
            let json = serde_json::from_str(&text)
                .map_err(|e| DialogError::Failed(format!("text is not valid JSON: {e}")))?;
            NoteValue::Json(json)
        } else {
            NoteValue::Text(text)
        };
        let name: String = match args.name {
            Some(ref n) => n.clone(),
            None if args.yes => "comment".to_string(),
            None => cli::input("Name")
                .default_input("comment")
                .placeholder("comment")
                .interact()?,
        };
        let username: String = match args.user.clone().or_else(env_user) {
            Some(u) => u,
            None if args.yes => {
                return Err(DialogError::Failed(
                    "--yes requires --user when $USER is not set".into(),
                ));
            }
            None => cli::input("User")
                .placeholder("your user name")
                .interact()?,
        };

        dialog::confirm(args.yes, true)?;

        let author = format!("user:{username}");
        let id = NoteStore::from(&store)
            .create(NoteInput {
                name: &name,
                value,
                author: &author,
                target: target.as_deref(),
                metadata: metadata.clone(),
                work_id: None,
                key: None,
            })
            .map_err(|e| DialogError::Failed(e.to_string()))?;
        Ok(format!("Added note {}", style::outro_id(&store, NOTE_TYPE, &id)).into())
    })
}

/// A `--metadata` argument as a JSON object
fn parse_metadata(raw: &str) -> Result<serde_json::Value, String> {
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("--metadata is not valid JSON: {e}"))?;
    if !value.is_object() {
        return Err("--metadata must be a JSON object".to_string());
    }
    Ok(value)
}

/// The doc that the task that wrote the note `id` declared for the
/// note's name, in the scan the note was written during. `None` for a
/// note that no scan wrote and for a declaration without a doc.
async fn declared_doc(ctx: &SessionContext, id: &str) -> Result<Option<String>, CliError> {
    let sql = format!(
        "SELECT d.doc FROM note n JOIN note_doc d \
         ON d.scan_id = n.scan AND d.note_name = n.name \
         AND concat('task:', d.scanner, ':', d.task) = n.author \
         WHERE n.id = '{id}' AND d.doc <> ''"
    );
    let batches = run_query(ctx, &sql).await.context("gage note show")?;
    Ok(batches
        .iter()
        .find(|b| b.num_rows() > 0)
        .map(|batch| column::<StringArray>(batch, 0).value(0).to_string()))
}

/// `$USER` when set and non-empty
fn env_user() -> Option<String> {
    std::env::var_os("USER")
        .map(|u| u.to_string_lossy().into_owned())
        .filter(|u| !u.is_empty())
}

pub async fn show(stored_remote: Option<String>, args: NoteShowArgs) -> Result<(), CliError> {
    let store = source::open_stored(stored_remote.as_deref()).context("gage note show")?;
    // The prefix resolves through the store; the row comes from SQL
    let found = store
        .resolve_in(&args.id, Some(NOTE_TYPE))
        .context("gage note show")?;
    if found.deleted {
        return Err(CliError::message(format!(
            "gage note show: note {} is deleted",
            short_uuid(&found.id)
        )));
    }
    let id = found.id;
    let ctx = ContextBuilder::new(Some(Arc::new(Mutex::new(store))))
        .build()
        .await;
    let sql = format!(
        "SELECT name, value, text, metadata, target, author, created, modified \
         FROM note WHERE id = '{id}'"
    );
    let batches = run_query(&ctx, &sql).await.context("gage note show")?;
    let Some(batch) = batches.iter().find(|b| b.num_rows() > 0) else {
        return Err(CliError::message(format!(
            "gage note show: note {id} not found"
        )));
    };
    let text_col = column::<StringArray>(batch, 2);
    let value = if text_col.is_valid(0) {
        NoteValue::Text(text_col.value(0).to_string())
    } else {
        let json = serde_json::from_str(column::<StringArray>(batch, 1).value(0))
            .with_context(|| format!("gage note show: note {id} value"))?;
        NoteValue::Json(json)
    };
    let metadata_col = column::<StringArray>(batch, 3);
    let metadata: Option<serde_json::Value> = if metadata_col.is_valid(0) {
        let json = serde_json::from_str(metadata_col.value(0))
            .with_context(|| format!("gage note show: note {id} metadata"))?;
        Some(json)
    } else {
        None
    };
    let opt_string = |idx: usize| {
        let col = column::<StringArray>(batch, idx);
        col.is_valid(0).then(|| col.value(0).to_string())
    };
    let iso = |idx: usize| {
        let col = column::<TimestampMillisecondArray>(batch, idx);
        if col.is_valid(0) {
            gage_core::datetime::ms_to_iso8601(col.value(0))
        } else {
            String::new()
        }
    };
    let name = column::<StringArray>(batch, 0).value(0).to_string();

    let mut attrs = vec![
        ("id", id.clone()),
        ("name", name.clone()),
        ("value", String::new()),
        ("target", opt_string(4).unwrap_or_default()),
        ("author", opt_string(5).unwrap_or_default()),
        ("metadata", String::new()),
        ("created", iso(6)),
        ("modified", iso(7)),
    ];
    if args.doc {
        let doc = declared_doc(&ctx, &id)
            .await?
            .unwrap_or_else(|| "(no scan declares this note)".to_string());
        attrs.push(("doc", doc));
    }

    let label_width = attrs.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    let value_width = style::value_width(style::stdout_width(), label_width);

    // A JSON value is pretty-printed and colored token by token; text
    // is wrapped and colored as one cell
    let (value_cell, value_is_json) = match &value {
        NoteValue::Text(text) => (textwrap::fill(text, value_width), false),
        NoteValue::Json(json) => (crate::json::render(json), true),
    };
    let metadata_cell = metadata
        .as_ref()
        .map(crate::json::render)
        .unwrap_or_default();
    let rows: Vec<Vec<String>> = attrs
        .into_iter()
        .map(|(k, v)| {
            let value = match k {
                "value" => value_cell.clone(),
                "metadata" => metadata_cell.clone(),
                "doc" => crate::markdown::render(&v, value_width),
                _ => textwrap::fill(&v, value_width),
            };
            vec![k.to_string(), value]
        })
        .collect();

    let mut table = Table::from_iter(rows);
    table
        .with(Style::rounded())
        .modify(Columns::first(), style::tty(Color::FG_BRIGHT_YELLOW));
    if !value_is_json {
        table.modify(Cell::new(2, 1), style::tty(Color::FG_BRIGHT_CYAN));
    }
    println!("{table}");
    Ok(())
}

pub fn edit(args: NoteEditArgs) -> Result<(), CliError> {
    if args.yes && args.text.is_none() && args.name.is_none() && args.target.is_none() {
        return Err(CliError::message(
            "gage note edit: --yes requires TEXT, --name, or --target",
        ));
    }
    let store = Store::open(&gage_store::store_path()).context("gage note edit")?;
    let notes = NoteStore::from(&store);
    let current = notes.get(&args.id).context("gage note edit")?;
    let given_target = args
        .target
        .as_deref()
        .map(|input| resolve_target(&store, input))
        .transpose()
        .map_err(|e| CliError::message(format!("gage note edit: {e}")))?;

    dialog::run("Edit note", || {
        cli::log::step(format!("Note\n{}", style(short_uuid(&current.id)).dim()))?;

        // Target and name are never prompted: the given value or the
        // current one, shown either way
        let target: Option<String> = given_target.clone().or_else(|| current.target.clone());
        if let Some(url) = &target {
            cli::log::step(format!("Target\n{}", style(url).dim()))?;
        }
        let name: String = args.name.clone().unwrap_or_else(|| current.name.clone());
        cli::log::step(format!("Name\n{}", style(&name).dim()))?;

        // The value keeps its form unless TEXT or --json says otherwise
        let as_json =
            args.json || (args.text.is_none() && matches!(current.value, NoteValue::Json(_)));
        let label = if as_json { "JSON" } else { "Text" };
        let current_text = match &current.value {
            NoteValue::Text(text) => text.clone(),
            NoteValue::Json(json) => json.to_string(),
        };
        let given = args
            .text
            .as_deref()
            .map(|value| text_value("gage note edit", "TEXT", value))
            .transpose()?;
        let text: String = match given {
            Some(ref t) => {
                cli::log::step(format!("{label}\n{}", style(t).dim()))?;
                t.clone()
            }
            None if args.yes => current_text.clone(),
            None if as_json => cli::input(label)
                .default_input(&current_text)
                .validate(|s: &String| {
                    serde_json::from_str::<serde_json::Value>(s)
                        .map(|_| ())
                        .map_err(|e| format!("not valid JSON: {e}"))
                })
                .interact()?,
            None => cli::input(label).default_input(&current_text).interact()?,
        };
        let value = if as_json {
            let json = serde_json::from_str(&text)
                .map_err(|e| DialogError::Failed(format!("text is not valid JSON: {e}")))?;
            NoteValue::Json(json)
        } else {
            NoteValue::Text(text)
        };

        dialog::confirm(args.yes, true)?;

        // Only what differs is sent, so an unchanged target keeps the
        // commit it was linked at
        let edit = NoteEdit {
            name: (name != current.name).then_some(name.as_str()),
            value: (value != current.value).then_some(value),
            target: target
                .as_deref()
                .filter(|url| Some(*url) != current.target.as_deref()),
        };
        if edit.name.is_none() && edit.value.is_none() && edit.target.is_none() {
            return Ok(format!("Unchanged note {}", short_uuid(&current.id)).into());
        }
        notes
            .edit(&current.id, edit)
            .map_err(|e| DialogError::Failed(e.to_string()))?;
        Ok(format!("Updated note {}", short_uuid(&current.id)).into())
    })
}

pub fn delete(args: NoteDeleteArgs) -> Result<(), CliError> {
    let store = Store::open(&gage_store::store_path()).context("gage note delete")?;
    let notes = NoteStore::from(&store);

    // Resolve every argument before writing anything, so one bad
    // argument leaves the store untouched
    let mut targets: Vec<NoteFull> = Vec::with_capacity(args.ids.len());
    let mut errors = 0;
    for prefix in &args.ids {
        match notes.get(prefix) {
            Ok(full) => targets.push(full),
            Err(e) => {
                eprintln!("gage note delete: {e}");
                errors += 1;
            }
        }
    }
    if errors > 0 {
        return Err(CliError::exit(1));
    }

    let total = targets.len();
    dialog::run("Delete notes", || {
        dialog::step_list(
            "Notes",
            targets
                .iter()
                .map(|n| format!("{} {}", short_uuid(&n.id), n.name)),
        )?;

        dialog::confirm_irreversible(args.yes)?;

        let mut deleted = 0;
        for note in &targets {
            match notes.delete(&note.id) {
                Ok(_) => deleted += 1,
                Err(e) => cli::log::warning(format!("{}: {e}", short_uuid(&note.id)))?,
            }
        }
        if deleted < total {
            return Err(dialog::partial("Deleted", deleted, total, "note"));
        }
        Ok(format!("Deleted {}", count(deleted, "note")).into())
    })
}
