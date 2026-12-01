//! `gage publish`: the publish of selected sessions when no
//! subcommand is given, and the pending-publish life cycle commands.
//!
//! A run stages a pending publish per selected session, applies the
//! filters to it, and writes it to the store. Each session is
//! published under an id derived from the session and the filters, so
//! a later run finds it again. With `--stage` a run stops after
//! staging. `list`, `view`, `query`, and `show` read a pending
//! publish; `edit` and `refresh` rebuild the staged session from its
//! definition file; `abort` and `apply` end the publish. A run and
//! `apply` are the only commands that write the store. The original
//! sessions are resolved through `--native` and `--stored`, the way
//! `gage scan` resolves sessions: a `--stored` session is used as is,
//! and a native session is added to the store first so it has an
//! object id and commit for `origin`.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::slice;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Subcommand};
use cliclack as cli;
use console::style;
use gage_core::config::{Config, FilterConfig};
use gage_core::style::IdHighlighter;
use gage_core::uuid::short_uuid;
use gage_publish::{FilterEntry, Problem, PublishError, PublishedState, Publisher, Staging};
use gage_registry::filter::{Filter, FilterDef, FilterRegistry, filter_source};
use gage_registry::scanner::split_scanner_spec;
use gage_session::{Driver, NativeSession, SourceOptions};
use gage_store::url::parse_session_origin;
use gage_store::{
    ExternalSessionRecord, SESSION_TYPE, SessionRecord, SessionStore, ShareStore, Store,
    StoreError, TagStore,
};
use tabled::{
    Table,
    settings::{
        Alignment, Color, Style, Width,
        object::{Columns, Object, Rows},
        peaker::Priority,
    },
};

use crate::author::resolve_author;
use crate::cmd_query::{self, QueryRunArgs};
use crate::cmd_session::{self, ViewOptionArgs};
use crate::cmd_tag::TAG_HELP;
use crate::dialog::{self, DialogError, DialogResult};
use crate::error::CliError;
use crate::human::{count, format_elapsed_ms};
use crate::progress;
use crate::session_filter::{
    ProjectChoices, SINCE_HELP, SessionFilterArgs, SessionLine, SessionSelect, SessionSelectError,
    preview_sessions, project_choices, select_sessions,
};
use crate::session_identity::environment_session_id;
use crate::source;
use crate::style::{self, IdKind};

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct PublishArgs {
    #[command(subcommand)]
    command: Option<PublishCommand>,

    #[command(flatten)]
    run_args: PublishRunArgs,
}

#[derive(Args)]
pub struct PublishRunArgs {
    /// Sessions to publish (ID or prefix)
    ///
    /// Without SESSION or a selection option, dialog prompts for a
    /// project and every session of it is published.
    #[arg(value_name = "SESSION", conflicts_with_all = SELECT_ARG_NAMES)]
    sessions: Vec<String>,

    /// Session source
    #[arg(
        short = 'N',
        long,
        value_name = "SOURCE",
        long_help = format!("Session source\n\n{}", source::SOURCE_HELP),
        conflicts_with = "stored",
    )]
    native: Option<String>,

    /// Publish stored sessions
    #[arg(short = 'S', long)]
    stored: bool,

    #[command(flatten)]
    select: PublishSelectArgs,

    /// Filter to apply (repeatable)
    #[arg(
        short,
        long,
        value_name = "FILTER",
        conflicts_with = "no_filter",
        long_help = format!("Filter to apply (repeatable)\n\n{FILTER_HELP}")
    )]
    filter: Vec<String>,

    /// Apply no filter
    #[arg(long)]
    no_filter: bool,

    /// Add to share (tag, ID, or prefix; repeatable)
    #[arg(
        long,
        value_name = "SHARE",
        conflicts_with = "stage",
        long_help = format!("Add to share (tag, ID, or prefix; repeatable)\n\n{SHARE_HELP}")
    )]
    share: Vec<String>,

    /// Stage publishes and write nothing to store
    ///
    /// Each session is staged as a pending publish. gage publish view
    /// shows a pending publish, gage publish apply writes it, and
    /// gage publish abort deletes it. A later run without --stage
    /// stages each session again and writes it.
    #[arg(long)]
    stage: bool,

    /// Skip confirmation prompt
    ///
    /// Without SESSION or a selection option, project of current
    /// directory is published.
    #[arg(short, long)]
    yes: bool,

    /// Show available filters and exit
    #[arg(long, exclusive = true)]
    list_filters: bool,
}

/// Names of the arg fields of [`PublishSelectArgs`], which the
/// positional session list conflicts with.
const SELECT_ARG_NAMES: &[&str] = &["project", "touches", "since"];

/// The options that select the sessions of a run. Every session the
/// options match is selected: a run has no default window and no
/// default limit.
#[derive(Args)]
pub struct PublishSelectArgs {
    /// Publish sessions of project (path or name)
    ///
    /// PROJECT is a project directory path (absolute, relative, or
    /// ~-prefixed) or a project slug as shown by 'gage session list'.
    #[arg(short = 'p', long, value_name = "PROJECT", allow_hyphen_values = true)]
    project: Option<String>,

    /// Limit sessions to a touched directory
    ///
    /// A session touches DIR when it wrote or read a file in DIR or
    /// below it, or when it started in DIR.
    #[arg(long, value_name = "DIR")]
    touches: Option<PathBuf>,

    #[arg(
        long,
        value_parser = crate::parse_duration,
        help = "Limit sessions to those active within SINCE",
        long_help = format!("Limit sessions to those active within SINCE\n\n{SINCE_HELP}"),
    )]
    since: Option<Duration>,
}

impl PublishSelectArgs {
    fn is_empty(&self) -> bool {
        self.project.is_none() && self.touches.is_none() && self.since.is_none()
    }

    /// The selection as the shared session filter reads it: every
    /// session the options match, with a window only when `--since`
    /// gives one.
    fn filter(&self) -> SessionFilterArgs {
        SessionFilterArgs {
            project: self.project.clone(),
            touches: self.touches.clone(),
            since: self.since,
            all: self.since.is_none(),
            limit: None,
            sample: None,
        }
    }
}

#[derive(Subcommand)]
pub enum PublishCommand {
    /// List pending publish sessions
    List,

    /// View a pending publish session
    ///
    /// View a pending publish session. Opens session view on staged
    /// session, as gage session view does. Without SESSION, a picker
    /// lists pending publish sessions.
    View(ViewArgs),

    /// Query pending publish sessions
    ///
    /// Query pending publish sessions with SQL, as gage query does.
    /// Tables session, entry, message, tool_use, tool_use_file, and
    /// session_publish_change hold staged sessions and nothing else; no other
    /// table is present.
    Query(QueryRunArgs),

    /// Show definition of a pending publish
    ///
    /// Show definition of a pending publish. Prints definition file.
    Show(ShowArgs),

    /// Edit definition of a pending publish
    ///
    /// Edit definition of a pending publish. Opens definition file in
    /// $VISUAL or $EDITOR and rebuilds staged session when editor
    /// exits, as refresh does. An invalid definition is reported and
    /// nothing changes; file is kept as saved. With --check, reports
    /// each problem of definition file by line and makes no change
    /// instead. With --path, prints definition file path and makes no
    /// change.
    Edit(EditArgs),

    /// Rebuild a pending publish from its definition
    ///
    /// Rebuild a pending publish from its definition. Re-applies
    /// definition file as it is on disk, for a definition edited
    /// elsewhere. Every named filter runs again, and a redaction
    /// without an author takes author of this run. An invalid
    /// definition is reported and nothing changes.
    Refresh(RefreshArgs),

    /// Abort pending publishes
    ///
    /// Deletes each staged publish. Nothing was written to store. Every
    /// session is resolved before any is deleted, so an unknown or
    /// ambiguous ID aborts nothing.
    Abort(AbortArgs),

    /// Publish a pending publish
    ///
    /// Checks that staged session is original with removals only, adds
    /// it to store as a new session, and deletes staged publish. This
    /// is the only publish command that writes to store.
    Apply(ApplyArgs),
}

/// The paragraph `--share` options share on what adding to a share
/// means.
const SHARE_HELP: &str = "A share holds published sessions. Each named share's filter \
requirements are checked against publish definition before anything is written, and published \
session is linked to each share after it is written.";

/// The paragraph `--filter` options share on what a filter argument
/// is.
const FILTER_HELP: &str = "A filter name; see --list-filters. A trailing #{..} overrides filter \
params, as name#{ key: \"value\" }. Without --filter, every filter is applied.";

#[derive(Args)]
pub struct ViewArgs {
    /// Pending publish session to view (ID or prefix)
    ///
    /// A trailing ":LINES" opens the view at a session line, as
    /// "7260:2956". LINES is a line ("42"), a range ("10-20"), or a
    /// comma-separated list of them ("10-20,42"); the view opens at
    /// the first line
    #[arg(value_name = "SESSION")]
    session: Option<String>,

    #[command(flatten)]
    view: ViewOptionArgs,
}

#[derive(Args)]
pub struct ShowArgs {
    /// Pending publish session to show (ID or prefix)
    #[arg(value_name = "SESSION")]
    session: String,
}

#[derive(Args)]
pub struct EditArgs {
    /// Pending publish session to edit (ID or prefix)
    #[arg(value_name = "SESSION")]
    session: String,

    /// Check definition file and report each problem by line
    ///
    /// Check definition file and report each problem by line. A
    /// problem is one line on standard error, as "PATH:LINE:COLUMN:
    /// error: MESSAGE". A file without problems prints nothing. Exit
    /// status is 1 when there is a problem.
    #[arg(long)]
    check: bool,

    /// Print definition file path
    ///
    /// Print definition file path and make no other change. Prints
    /// the absolute path of the definition file on standard output.
    #[arg(long, conflicts_with = "check")]
    path: bool,
}

#[derive(Args)]
pub struct RefreshArgs {
    /// Pending publish session to rebuild (ID or prefix)
    #[arg(value_name = "SESSION")]
    session: String,

    /// Skip confirmation prompt
    #[arg(short, long)]
    yes: bool,
}

#[derive(Args)]
pub struct AbortArgs {
    /// Pending publish sessions to abort (ID or prefix; repeatable)
    #[arg(value_name = "SESSION", required = true)]
    session: Vec<String>,

    /// Skip confirmation prompt
    #[arg(short, long)]
    yes: bool,
}

#[derive(Args)]
pub struct ApplyArgs {
    /// Pending publish session to publish (ID or prefix)
    #[arg(value_name = "SESSION")]
    session: String,

    /// Add session to share (tag, ID, or prefix; repeatable)
    #[arg(
        long,
        value_name = "SHARE",
        long_help = format!(
            "Add session to share (tag, ID, or prefix; repeatable)\n\n{SHARE_HELP}"
        )
    )]
    share: Vec<String>,

    /// Tag published session
    #[arg(
        short,
        long,
        value_name = "NAME",
        long_help = format!("Tag published session\n\n{TAG_HELP}")
    )]
    tag: Option<String>,

    /// Move tag if it exists
    #[arg(long, requires = "tag")]
    force_tag: bool,

    /// Publish session even when definition changed nothing
    #[arg(long)]
    force: bool,

    /// Skip confirmation prompt
    #[arg(short, long)]
    yes: bool,
}

pub async fn run(args: PublishArgs) -> Result<(), CliError> {
    let Some(command) = args.command else {
        return publish_sessions(args.run_args).await;
    };
    match command {
        PublishCommand::List => list(),
        PublishCommand::View(args) => {
            cmd_session::view_pending(args.session.as_deref(), &args.view).await
        }
        PublishCommand::Query(args) => cmd_query::publish(args).await,
        PublishCommand::Show(args) => show(args),
        PublishCommand::Edit(args) => edit(args).await,
        PublishCommand::Refresh(args) => refresh(args).await,
        PublishCommand::Abort(args) => abort(args),
        PublishCommand::Apply(args) => apply(args).await,
    }
}

/// Publish the selected sessions. The filters, the shares, and a
/// session selection given by argument are resolved before the dialog
/// opens, so a bad argument fails without a prompt. Without a
/// selection the dialog asks for a project. Nothing is written before
/// the confirmation. After it each session is staged under the id
/// derived from it and the filters, and written, so a session
/// published before is found again: one that is current is left as it
/// is, one that was removed stays removed, and the rest are published.
/// Every session found or published is placed in the shares given.
/// With `--stage` each session is staged and nothing is written.
async fn publish_sessions(args: PublishRunArgs) -> Result<(), CliError> {
    let fail = |e: String| CliError::message(format!("gage publish: {e}"));
    if args.list_filters {
        list_filters(&FilterRegistry::load());
        return Ok(());
    }
    let store = Store::open(&gage_store::store_path()).map_err(|e| fail(e.to_string()))?;
    let publisher = Publisher::new(&store, FilterRegistry::load());
    let registry = publisher.filters();
    let config = Config::load().map_err(|e| fail(e.to_string()))?;
    let filter_args = filter_args(registry, &args);
    let specs = resolve_filter_specs("gage publish", registry, &filter_args)?;
    let filters: Vec<FilterEntry> = selected_filters(&config.filters, &specs)
        .map_err(fail)?
        .iter()
        .map(FilterEntry::from_filter)
        .collect();
    let shares = resolve_shares("gage publish", &store, &args.share)?;
    let applied = publisher.applied(&filters);
    for share in &shares {
        ShareStore::from(&store)
            .accepts(share, "a published session", &applied)
            .map_err(|e| fail(e.to_string()))?;
    }
    let source = SessionSource {
        store: &store,
        native: args.native.as_deref(),
        stored: args.stored,
    };
    let given = if selects_sessions(&args) {
        let originals = resolve_originals(&source, &args.sessions, &args.select.filter())
            .await
            .map_err(fail)?;
        Some(originals)
    } else {
        None
    };

    dialog::run_async("Publish sessions", || async {
        let originals = match given {
            Some(originals) => originals,
            None => {
                let select = PublishSelectArgs {
                    project: project_step(&source, args.yes).await?,
                    touches: None,
                    since: None,
                };
                resolve_originals(&source, &[], &select.filter())
                    .await
                    .map_err(DialogError::Failed)?
            }
        };
        originals.preview()?;
        if filters.is_empty() {
            dialog::step_none("Filters")?;
        } else {
            dialog::step_list("Filters", filters.iter().map(|f| f.name.clone()))?;
        }
        if !shares.is_empty() {
            dialog::step_list("Shares", shares.iter().map(|s| short_uuid(s).to_string()))?;
        }
        dialog::confirm(args.yes, true)?;

        let run = Run {
            publisher: &publisher,
            shares: &shares,
            filters: &filters,
            stage: args.stage,
        };
        let label = if args.stage {
            "Staging sessions"
        } else {
            "Publishing sessions"
        };
        let tally = progress::busy_async(label, run.run(originals.into_stored(&store)))
            .await
            .map_err(DialogError::Failed)?;
        if tally.staged + tally.published > 0 && !tally.changes.is_empty() {
            dialog::step_list(
                "Changes",
                tally
                    .changes
                    .iter()
                    .map(|(name, n)| format!("{name}: {}", count(*n, "change"))),
            )?;
        }
        if tally.removed > 0 {
            cli::log::info(format!(
                "Skipped {} removed after an earlier publish",
                count(tally.removed, "session")
            ))?;
        }
        if tally.interrupted {
            let (verb, done) = if args.stage {
                ("Staged", tally.staged)
            } else {
                ("Published", tally.published)
            };
            return Err(dialog::partial(verb, done, done + tally.left, "session"));
        }
        Ok(DialogResult::from(tally.outro(args.stage)))
    })
    .await
}

/// The inputs of a run that hold for every session.
struct Run<'a> {
    publisher: &'a Publisher<'a>,
    /// Resolved share ids every found or published session joins
    shares: &'a [String],
    filters: &'a [FilterEntry],
    /// Leave each staged publish pending
    stage: bool,
}

/// What a run did with the sessions it was given.
#[derive(Debug, Default, PartialEq, Eq)]
struct Tally {
    /// Sessions written to the store now
    published: usize,
    /// Sessions staged and left pending
    staged: usize,
    /// Sessions found published and current
    current: usize,
    /// Sessions whose published copy was removed
    removed: usize,
    /// Sessions an interrupted run did not reach
    left: usize,
    /// The change records of the sessions staged, by filter name
    changes: BTreeMap<String, usize>,
    /// The run stopped on an interrupt with sessions left
    interrupted: bool,
}

impl Tally {
    /// The closing line of a run that staged only, or of one that
    /// published.
    fn outro(&self, stage: bool) -> String {
        let mut text = if stage {
            format!("Staged {}", count(self.staged, "session"))
        } else {
            format!("Published {}", count(self.published, "session"))
        };
        if self.current > 0 {
            text.push_str(&format!("; {} already current", self.current));
        }
        text
    }
}

impl Run<'_> {
    /// Take each of `originals` through the publish. A session whose
    /// published copy was removed is counted and left alone. One found
    /// current is placed in the shares. Each of the rest is staged,
    /// and then written and placed in the shares unless the run only
    /// stages.
    async fn run(
        &self,
        originals: impl Iterator<Item = Result<SessionRecord, String>>,
    ) -> Result<Tally, String> {
        let mut tally = Tally::default();
        for filter in self.filters {
            tally.changes.insert(filter.name.clone(), 0);
        }
        let mut stale: Vec<SessionRecord> = Vec::new();
        for original in originals {
            let original = original?;
            let found = self
                .publisher
                .published(&original, self.filters)
                .map_err(|e| e.to_string())?;
            match found.state {
                PublishedState::Removed => tally.removed += 1,
                PublishedState::Current => {
                    self.place(&found.id)?;
                    tally.current += 1;
                }
                PublishedState::Absent | PublishedState::Stale => stale.push(original),
            }
        }
        let mut left = stale.into_iter();
        for original in left.by_ref() {
            if dialog::interrupted() {
                tally.interrupted = true;
                tally.left += 1;
                break;
            }
            let at = |e: PublishError| format!("{}: {e}", short_uuid(&original.id));
            let init = self
                .publisher
                .init(&original, self.filters)
                .await
                .map_err(at)?;
            for (author, n) in self.publisher.recorded_changes(&init.id).map_err(at)? {
                if let Some(name) = author.strip_prefix("filter:") {
                    *tally.changes.entry(name.to_string()).or_insert(0) += n;
                }
            }
            if self.stage {
                tally.staged += 1;
                continue;
            }
            self.publisher.apply(&init.id, true).await.map_err(at)?;
            self.place(&init.id)?;
            tally.published += 1;
        }
        tally.left += left.count();
        Ok(tally)
    }

    /// Make the published session `id` a member of every share, at
    /// its current commit.
    fn place(&self, id: &str) -> Result<(), String> {
        let shares = ShareStore::from(self.publisher.store());
        for share in self.shares {
            shares
                .link(share, slice::from_ref(&id.to_string()))
                .map_err(|e| format!("share {}: {e}", short_uuid(share)))?;
        }
        Ok(())
    }
}

/// The `--filter` values of a run: those given, none with
/// `--no-filter`, and otherwise every filter of the registry.
fn filter_args(registry: &FilterRegistry, args: &PublishRunArgs) -> Vec<String> {
    if args.no_filter {
        Vec::new()
    } else if args.filter.is_empty() {
        registry.names().iter().map(|n| n.to_string()).collect()
    } else {
        args.filter.clone()
    }
}

/// The filters `specs` select, in the order given.
fn selected_filters<'a>(
    config: &FilterConfig,
    specs: &'a [ResolvedSpec<'a>],
) -> Result<Vec<Filter<'a>>, String> {
    specs.iter().map(|spec| spec.filter(config)).collect()
}

/// A positional session or a selection option was given.
fn selects_sessions(args: &PublishRunArgs) -> bool {
    !args.sessions.is_empty() || !args.select.is_empty()
}

/// The "Project" step of a run given no session and no selection
/// option: a prompt over the projects the source holds sessions for,
/// with the project of the current directory selected, and a choice
/// that takes every project. `yes` takes the project of the current
/// directory without asking and fails when it holds no session.
/// Returns the project, or `None` for every project.
async fn project_step(
    source: &SessionSource<'_>,
    yes: bool,
) -> Result<Option<String>, DialogError> {
    let choices = project_choices(source.select())
        .await
        .map_err(SessionSelectError::into_dialog_error)?;
    if choices.projects.is_empty() {
        return Err(DialogError::Failed("No sessions to publish".to_string()));
    }
    if yes {
        let Some(current) = choices.current.clone() else {
            return Err(DialogError::Failed(
                "Current directory is not a project with sessions; give SESSION or --project"
                    .to_string(),
            ));
        };
        dialog::step_value("Project", choices.label(&current))?;
        return Ok(Some(current));
    }
    let mut prompt = cli::select("Project").filter_mode();
    for slug in project_order(&choices) {
        let hint = if choices.current.as_ref() == Some(slug) {
            "current directory"
        } else {
            ""
        };
        prompt = prompt.item(Some(slug.clone()), choices.label(slug), hint);
    }
    prompt = prompt.item(None, "All projects", "");
    if let Some(current) = &choices.current {
        prompt = prompt.initial_value(Some(current.clone()));
    }
    Ok(prompt.interact()?)
}

/// The projects in the order the prompt lists them: the project of
/// the current directory first, then the rest in slug order.
fn project_order(choices: &ProjectChoices) -> Vec<&String> {
    let current = choices.current.as_ref();
    current
        .into_iter()
        .chain(choices.projects.iter().filter(|p| Some(*p) != current))
        .collect()
}

/// List the pending publish working trees, read from the file system,
/// newest first. Ids are highlighted against the stored sessions plus
/// the pending set, the peers a pending prefix resolves against.
fn list() -> Result<(), CliError> {
    let fail = |e: String| CliError::message(format!("gage publish list: {e}"));
    let store = Store::open(&gage_store::store_path()).map_err(|e| fail(e.to_string()))?;
    let pending = Staging::from(&store)
        .list()
        .map_err(|e| fail(e.to_string()))?;
    if pending.is_empty() {
        println!("No pending publish sessions");
        return Ok(());
    }
    let stored = store
        .short_prefix_ids(Some(SESSION_TYPE))
        .map_err(|e| fail(e.to_string()))?;
    let (ids, origins) = list_highlighters(&pending, stored);

    let header: Vec<String> = ["Id", "Origin", "Title", "Redactions", "Modified"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let publisher = Publisher::new(&store, FilterRegistry::load());
    let rows = pending_rows(pending, &ids, &origins, |id| {
        redaction_count(&publisher, id)
    })
    .map_err(|e| fail(e.to_string()))?;
    let table = Table::from_iter(std::iter::once(header).chain(rows))
        .with(Style::rounded())
        .modify(Rows::first(), style::tty(Color::FG_BRIGHT_YELLOW))
        .modify(Columns::one(3), Alignment::right())
        .modify(Columns::one(2).not(Rows::first()), style::dim())
        .modify(Columns::one(4).not(Rows::first()), style::dim())
        .to_string();
    println!("{table}");
    Ok(())
}

/// The listing's highlighters: a pending id resolves among the pending
/// publishes alone, as the publish commands resolve it, and an origin
/// among the store's short-prefix set of sessions.
fn list_highlighters(
    pending: &[ExternalSessionRecord],
    stored: Vec<String>,
) -> (IdHighlighter, IdHighlighter) {
    let ids = IdHighlighter::new(pending.iter().map(|p| p.id.clone()).collect());
    (ids, IdHighlighter::new(stored))
}

/// One row per pending publish, newest first: the short id highlighted
/// by `ids`, the `origin` highlighted by `origins` and title from
/// `attrs.json`, the redaction count `redactions` gives for the id,
/// and the age of the working tree.
fn pending_rows(
    mut pending: Vec<ExternalSessionRecord>,
    ids: &IdHighlighter,
    origins: &IdHighlighter,
    redactions: impl Fn(&str) -> Result<String, PublishError>,
) -> Result<Vec<Vec<String>>, PublishError> {
    pending.sort_by_key(|p| Reverse(p.attrs_modified_ms));
    pending
        .iter()
        .map(|p| {
            Ok(vec![
                ids.short(&p.id),
                origin_cell(&p.attrs.origin, origins),
                p.attrs.summary.title.clone().unwrap_or_default(),
                redactions(&p.id)?,
                format_elapsed_ms(p.attrs_modified_ms),
            ])
        })
        .collect()
}

/// The redaction count of the pending publish `id` from its
/// definition, "invalid" for a definition that does not read, or no
/// count when the definition was deleted.
fn redaction_count(publisher: &Publisher<'_>, id: &str) -> Result<String, PublishError> {
    match publisher.definition(id) {
        Ok(definition) => Ok(definition.redact.len().to_string()),
        Err(PublishError::Definition(_)) => Ok("invalid".into()),
        Err(PublishError::Store(StoreError::ObjectNotFound(_))) => Ok(String::new()),
        Err(e) => Err(e),
    }
}

/// A derived origin, `session:<id>@<commit>`, as the highlighted short
/// id of the original session, a space, and the first 8 characters of
/// the commit dimmed. Any other origin is shown as stored.
fn origin_cell(origin: &str, highlighter: &IdHighlighter) -> String {
    let Ok((id, commit)) = parse_session_origin(origin) else {
        return origin.to_string();
    };
    let commit: String = commit.chars().take(8).collect();
    format!("{} {}", highlighter.short(id), console::style(commit).dim())
}

/// The author of what this run writes: the session this process's
/// environment names, as a harness sets it for the commands a session
/// runs, as `session:<id>`, else the user.
fn default_author() -> String {
    match environment_session_id(&source::driver_registry()) {
        Some(id) => format!("session:{id}"),
        None => resolve_author(None),
    }
}

/// Print the filters as a table, the way `gage scanner list`
/// prints scanners, then the files that failed to parse and the
/// declarations with problems.
fn list_filters(registry: &FilterRegistry) {
    let header: Vec<String> = ["Filter", "Source", "Description"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let rows = filter_rows(registry);
    let mut table = Table::from_iter(std::iter::once(header).chain(rows));
    table.with(Style::rounded());
    if let Some(width) = style::stdout_width() {
        table.with(
            Width::wrap(width)
                .keep_words(true)
                .priority(Priority::max(true)),
        );
    }
    table
        .modify(Rows::first(), style::tty(Color::FG_BRIGHT_YELLOW))
        .modify(
            Columns::one(0).not(Rows::first()),
            style::tty(Color::FG_BRIGHT_YELLOW),
        )
        .modify(Columns::new(1..).not(Rows::first()), style::dim());
    println!("{table}");

    let errors: Vec<_> = registry.parse_errors().collect();
    if !errors.is_empty() {
        println!();
        eprintln!(
            "{}",
            style(format!("{} filter file(s) failed to parse:", errors.len()))
                .red()
                .bold()
        );
        for (path, rendered) in errors {
            eprintln!();
            eprintln!("{}", style(path.display()).yellow());
            eprintln!("{rendered}");
        }
    }

    let invalid: Vec<&FilterDef> = registry
        .list()
        .into_iter()
        .filter(|d| !d.problems.is_empty())
        .collect();
    if !invalid.is_empty() {
        println!();
        eprintln!(
            "{}",
            style(format!(
                "{} filter(s) have an invalid FILTER declaration:",
                invalid.len()
            ))
            .red()
            .bold()
        );
        for def in invalid {
            eprintln!();
            eprintln!("{}", style(def.path.display()).yellow());
            eprintln!("{}", def.render_problems());
        }
    }
}

/// One row per filter, by name: name, where its file lives, and
/// description.
fn filter_rows(registry: &FilterRegistry) -> Vec<Vec<String>> {
    registry
        .list()
        .into_iter()
        .map(|d| {
            vec![
                d.name.clone(),
                filter_source(&d.path).to_string(),
                d.description.clone(),
            ]
        })
        .collect()
}

/// One `--filter` value resolved against the registry.
struct ResolvedSpec<'a> {
    def: &'a FilterDef,
    /// The `#{...}` params override, when given
    params: Option<&'a str>,
    /// The value as the user gave it, for diagnostics
    spec: &'a str,
}

impl ResolvedSpec<'_> {
    /// The filter with the config's params and its params override
    /// applied.
    fn filter(&self, config: &FilterConfig) -> Result<Filter<'_>, String> {
        Filter::from_spec(self.def, config, self.params, self.spec).map_err(|e| e.to_string())
    }
}

/// Resolve every `--filter` value, in order. A value is a filter name
/// with an optional `#{...}` params override. A name outside the
/// registry is a usage error in clap's layout, since the argument
/// accepts any text and the names are the registry's to decide; a
/// filter named twice is a plain error.
fn resolve_filter_specs<'a>(
    command: &str,
    registry: &'a FilterRegistry,
    specs: &'a [String],
) -> Result<Vec<ResolvedSpec<'a>>, CliError> {
    let mut out: Vec<ResolvedSpec<'a>> = Vec::with_capacity(specs.len());
    for spec in specs {
        let (name, params) = split_scanner_spec(spec);
        let Some(def) = registry.get_def(name) else {
            return Err(CliError::invalid_value(
                command,
                "--filter",
                name,
                &registry.names(),
            ));
        };
        if out.iter().any(|r| r.def.name == def.name) {
            return Err(CliError::message(format!(
                "{command}: filter {name:?} given more than once"
            )));
        }
        out.push(ResolvedSpec { def, params, spec });
    }
    Ok(out)
}

/// Resolve every `--share` value to a share id before anything runs,
/// so one bad argument leaves nothing half done.
fn resolve_shares(
    command: &str,
    store: &Store,
    shares: &[String],
) -> Result<Vec<String>, CliError> {
    let share_store = ShareStore::from(store);
    let mut ids = Vec::with_capacity(shares.len());
    for share in shares {
        let id = share_store
            .resolve_id(share)
            .map_err(|e| CliError::message(format!("{command}: --share {share}: {e}")))?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// Print the definition file of a pending publish or the problems the
/// file has.
fn show(args: ShowArgs) -> Result<(), CliError> {
    let fail = |e: String| CliError::message(format!("gage publish show: {e}"));
    let store = Store::open(&gage_store::store_path()).map_err(|e| fail(e.to_string()))?;
    let publisher = Publisher::new(&store, FilterRegistry::load());
    let pending = publisher
        .staging()
        .get(&args.session)
        .map_err(|e| fail(e.to_string()))?;
    let path = publisher.staging().definition_file(&pending.id);
    let text = fs::read_to_string(&path).map_err(|e| fail(format!("{}: {e}", path.display())))?;
    print!("{text}");
    Ok(())
}

/// A problem of the definition file at `path` in the form a compiler
/// reports, `path:line:column: error: message`.
fn diagnostic(path: &Path, problem: &Problem) -> String {
    format!(
        "{}:{}:{}: error: {}",
        path.display(),
        problem.line,
        problem.column,
        problem.message
    )
}

/// Open the definition file in the editor and rebuild when the editor
/// exits. The editor save is the confirmation. A file the editor left
/// as it was rebuilds nothing.
async fn edit(args: EditArgs) -> Result<(), CliError> {
    let fail = |e: String| CliError::message(format!("gage publish edit: {e}"));
    let store = Store::open(&gage_store::store_path()).map_err(|e| fail(e.to_string()))?;
    let publisher = Publisher::new(&store, FilterRegistry::load());
    let pending = publisher
        .staging()
        .get(&args.session)
        .map_err(|e| fail(e.to_string()))?;
    let path = publisher.staging().definition_file(&pending.id);
    if args.check {
        return match publisher.definition(&pending.id) {
            Ok(_) => Ok(()),
            Err(PublishError::Definition(problems)) => {
                for problem in &problems {
                    eprintln!("{}", diagnostic(&path, problem));
                }
                Err(CliError::exit(1))
            }
            Err(e) => Err(fail(e.to_string())),
        };
    }
    if args.path {
        println!("{}", path.display());
        return Ok(());
    }
    let read =
        |path: &PathBuf| fs::read(path).map_err(|e| fail(format!("{}: {e}", path.display())));
    let before = read(&path)?;

    let editor = env::var_os("VISUAL")
        .or_else(|| env::var_os("EDITOR"))
        .unwrap_or_else(|| "vi".into());
    let status = Command::new(&editor).arg(&path).status().map_err(|e| {
        fail(format!(
            "cannot launch editor {}: {e}",
            editor.to_string_lossy()
        ))
    })?;
    if !status.success() {
        return Err(fail(format!("editor exited with status {status}")));
    }
    if read(&path)? == before {
        println!("No change");
        return Ok(());
    }
    refresh_dialog("Edit publish", &publisher, &pending, false).await
}

/// Rebuild a pending publish from its definition after confirmation.
async fn refresh(args: RefreshArgs) -> Result<(), CliError> {
    let fail = |e: String| CliError::message(format!("gage publish refresh: {e}"));
    let store = Store::open(&gage_store::store_path()).map_err(|e| fail(e.to_string()))?;
    let publisher = Publisher::new(&store, FilterRegistry::load());
    let pending = publisher
        .staging()
        .get(&args.session)
        .map_err(|e| fail(e.to_string()))?;
    refresh_dialog("Refresh publish", &publisher, &pending, !args.yes).await
}

/// The dialog that rebuilds `pending` from its definition: the
/// definition is read and checked, its counts shown, the rebuild
/// confirmed when `confirm` is set and run under a spinner, and every
/// redaction that matches nothing reported by its position. A
/// definition with problems ends the dialog, and the problems follow
/// it one per line as `edit --check` prints them.
async fn refresh_dialog(
    heading: &str,
    publisher: &Publisher<'_>,
    pending: &ExternalSessionRecord,
    confirm: bool,
) -> Result<(), CliError> {
    let author = default_author();
    let path = publisher.staging().definition_file(&pending.id);
    let mut problems = Vec::new();
    let result = dialog::run_async(heading, || async {
        dialog::step_value("Session", short_uuid(&pending.id))?;
        let mut definition = publisher.definition(&pending.id).map_err(|e| match e {
            PublishError::Definition(found) => {
                problems = found;
                DialogError::Failed(format!(
                    "Publish definition for {} has errors",
                    short_uuid(&pending.id)
                ))
            }
            e => DialogError::Failed(e.to_string()),
        })?;
        definition.fill_authors(&author);
        definition
            .validate()
            .map_err(|e| DialogError::Failed(e.to_string()))?;
        dialog::step_value(
            "Definition",
            format!(
                "{}, {}, {}",
                count(definition.filters.len(), "filter"),
                count(definition.segments.len(), "segment"),
                count(definition.redact.len(), "redaction")
            ),
        )?;
        dialog::confirm(!confirm, true)?;
        let refreshed = progress::busy_async(
            "Refreshing session",
            publisher.refresh(&pending.id, &author),
        )
        .await
        .map_err(|e| DialogError::Failed(e.to_string()))?;
        for (position, literal) in &refreshed.unmatched {
            cli::log::warning(format!("Redaction {position} matches nothing: {literal:?}"))?;
        }
        Ok(format!(
            "Refreshed publish {}, {}",
            short_uuid(&pending.id),
            count(refreshed.instances, "instance")
        )
        .into())
    })
    .await;
    for problem in &problems {
        eprintln!("{}", diagnostic(&path, problem));
    }
    result
}

/// The error of a definition read as its message, or, for a file with
/// problems, one diagnostic per line.
fn definition_failure(path: &Path, e: &PublishError) -> String {
    match e {
        PublishError::Definition(problems) => problems
            .iter()
            .map(|p| diagnostic(path, p))
            .collect::<Vec<_>>()
            .join("\n"),
        e => e.to_string(),
    }
}

/// Delete a pending publish after confirmation. The id is resolved
/// before the dialog opens, so a bad argument fails without a prompt.
fn abort(args: AbortArgs) -> Result<(), CliError> {
    let fail = |e: String| CliError::message(format!("gage publish abort: {e}"));
    let store = Store::open(&gage_store::store_path()).map_err(|e| fail(e.to_string()))?;
    let publish = Staging::from(&store);
    let mut pending: Vec<ExternalSessionRecord> = Vec::new();
    for session in &args.session {
        let found = publish.get(session).map_err(|e| fail(e.to_string()))?;
        if !pending.iter().any(|p| p.id == found.id) {
            pending.push(found);
        }
    }

    dialog::run("Abort publish", || {
        let lines: Vec<SessionLine> = pending.iter().map(SessionLine::from).collect();
        preview_sessions(&lines, IdKind::Gage, None)?;
        cli::log::remark("Original sessions are unaffected")?;
        dialog::confirm(args.yes, false)?;
        for p in &pending {
            publish
                .abort(&p.id)
                .map_err(|e| DialogError::Other(e.into()))?;
        }
        Ok(format!("Aborted {}", count(pending.len(), "publish")).into())
    })
}

/// Publish a pending publish after confirmation. The staged session is
/// checked and the tag's availability confirmed before the dialog
/// opens, so a refusal leaves the store untouched and shows no prompt.
async fn apply(args: ApplyArgs) -> Result<(), CliError> {
    let fail = |e: String| CliError::message(format!("gage publish apply: {e}"));
    let store = Store::open(&gage_store::store_path()).map_err(|e| fail(e.to_string()))?;
    let publisher = Publisher::new(&store, FilterRegistry::load());
    let pending = publisher
        .staging()
        .get(&args.session)
        .map_err(|e| fail(e.to_string()))?;
    let path = publisher.staging().definition_file(&pending.id);
    let definition = publisher
        .definition(&pending.id)
        .map_err(|e| fail(definition_failure(&path, &e)))?;
    publisher
        .verify(&pending.id, args.force)
        .await
        .map_err(|e| match e {
            PublishError::Unchanged => fail(format!("{e} (use --force to publish it unchanged)")),
            e => fail(e.to_string()),
        })?;
    let tags = TagStore::from(&store);
    if let Some(name) = &args.tag {
        tags.check_available(name, args.force_tag)
            .map_err(|e| match e {
                StoreError::TagExists { .. } => fail(format!("{e} (use --force-tag to move it)")),
                e => fail(e.to_string()),
            })?;
    }
    // Every share admits the publish as defined, before anything is
    // written; a refusal names the session and the rule it fails
    let share_ids = resolve_shares("gage publish apply", &store, &args.share)?;
    let shares = ShareStore::from(&store);
    let publish_attrs = publisher.publish_attrs(&definition);
    for share in &share_ids {
        shares
            .accepts(share, &pending.id, &publish_attrs)
            .map_err(|e| fail(e.to_string()))?;
    }
    let instances: usize = publisher
        .instances(&pending.id)
        .await
        .map_err(|e| fail(e.to_string()))?
        .values()
        .sum();

    dialog::run_async("Apply publish", || async {
        dialog::step_value("Session", short_uuid(&pending.id))?;
        dialog::step_value("Origin", &pending.attrs.origin)?;
        dialog::step_value(
            "Definition",
            format!(
                "{}, {}, {}, {}",
                count(definition.filters.len(), "filter"),
                count(definition.segments.len(), "segment"),
                count(definition.redact.len(), "redaction"),
                count(instances, "instance")
            ),
        )?;
        if let Some(name) = &args.tag {
            dialog::step_value("Tag", name)?;
        }
        if !share_ids.is_empty() {
            dialog::step_list(
                "Shares",
                share_ids.iter().map(|s| short_uuid(s).to_string()),
            )?;
        }
        dialog::confirm(args.yes, true)?;
        publisher
            .apply(&pending.id, args.force)
            .await
            .map_err(|e| DialogError::Failed(e.to_string()))?;
        for share in &share_ids {
            shares
                .link(share, slice::from_ref(&pending.id))
                .map_err(|e| DialogError::Failed(e.to_string()))?;
            cli::log::info(format!(
                "Added session {} to share {}",
                short_uuid(&pending.id),
                short_uuid(share)
            ))?;
        }
        if let Some(name) = &args.tag {
            let added = tags
                .add(name, &pending.id, args.force_tag)
                .map_err(|e| DialogError::Failed(e.to_string()))?;
            match added.previous_id {
                Some(previous) => cli::log::info(format!(
                    "Moved tag {name} from {} to session {}",
                    short_uuid(&previous),
                    short_uuid(&pending.id)
                ))?,
                None => cli::log::info(format!(
                    "Tagged session {} as {name}",
                    short_uuid(&pending.id)
                ))?,
            }
        }
        Ok(format!("Published session {}", short_uuid(&pending.id)).into())
    })
    .await
}

/// The sessions a publish starts from, resolved but not yet written.
enum Originals {
    /// Sessions already in the store, used as they are.
    Stored(Vec<SessionRecord>),
    /// Native sessions, each added to the store when the publish is
    /// confirmed so it has an object id and commit for `origin`.
    Native {
        driver: Arc<dyn Driver>,
        spec: String,
        natives: Vec<Box<dyn NativeSession>>,
    },
}

impl Originals {
    /// The `Source` step for native sessions, then the `Sessions`
    /// step.
    fn preview(&self) -> io::Result<()> {
        match self {
            Originals::Stored(records) => {
                let lines: Vec<SessionLine> = records.iter().map(SessionLine::from).collect();
                preview_sessions(&lines, IdKind::Gage, None)
            }
            Originals::Native {
                driver,
                spec,
                natives,
            } => {
                dialog::step_value("Source", source::describe_source(driver.as_ref(), spec))?;
                let lines: Vec<SessionLine> = natives
                    .iter()
                    .map(|native| SessionLine {
                        id: native.id().to_string(),
                        title: native.attrs().title().map(String::from),
                    })
                    .collect();
                preview_sessions(&lines, IdKind::Native, None)
            }
        }
    }

    /// The stored sessions to publish, in order: each record as it
    /// is, or each native session added to the store now.
    fn into_stored<'a>(
        self,
        store: &'a Store,
    ) -> Box<dyn Iterator<Item = Result<SessionRecord, String>> + 'a> {
        match self {
            Originals::Stored(records) => Box::new(records.into_iter().map(Ok)),
            Originals::Native {
                driver, natives, ..
            } => Box::new(natives.into_iter().map(move |mut native| {
                let sessions = SessionStore::from(store);
                let outcome = sessions
                    .add(driver.as_ref(), native.as_mut())
                    .map_err(|e| e.to_string())?;
                sessions
                    .at_commit(&outcome.commit_sha)
                    .map_err(|e| e.to_string())
            })),
        }
    }
}

/// Where a run reads its sessions: the store with `--stored`, else a
/// native source.
struct SessionSource<'a> {
    store: &'a Store,
    /// The `--native` value; `None` is the default source
    native: Option<&'a str>,
    stored: bool,
}

impl SessionSource<'_> {
    fn select(&self) -> SessionSelect<'_> {
        if self.stored {
            SessionSelect::Stored(self.store)
        } else {
            SessionSelect::Native(self.native)
        }
    }
}

/// Resolve the selection in `source` without writing. A selection
/// that matches nothing is an error.
async fn resolve_originals(
    source: &SessionSource<'_>,
    sessions: &[String],
    select: &SessionFilterArgs,
) -> Result<Originals, String> {
    let ids = select_sessions(source.select(), sessions, select)
        .await
        .map_err(|e| e.to_string())?;
    if ids.is_empty() {
        return Err("no sessions matched the selection".to_string());
    }
    if source.stored {
        let records = ids
            .iter()
            .map(|id| SessionStore::from(source.store).get(id))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        return Ok(Originals::Stored(records));
    }
    let registry = source::driver_registry();
    let (driver, spec) = source::resolve_source(&registry, source.native)?;
    let opened = driver
        .open_source(&SourceOptions::new(&spec))
        .map_err(|e| format!("{spec}: {e}"))?;
    let natives = ids
        .iter()
        .map(|id| opened.open_native(id).map_err(|e| format!("{id}: {e}")))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Originals::Native {
        driver,
        spec,
        natives,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::Parser;
    use gage_core::datetime::now_ms;
    use gage_publish::derived_id;
    use gage_registry::driver::DriverRegistry;
    use gage_store::{SessionAttrsRecord, ShareAttrs, SummaryAttrs};

    use super::*;
    use crate::{Cli, Command};

    /// The registry over the filters this repository ships.
    fn registry() -> FilterRegistry {
        let builtin = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../filters"));
        FilterRegistry::load_from_roots(&builtin, vec![builtin.clone()])
    }

    /// The filter `name` with no params.
    fn filter(name: &str) -> FilterEntry {
        FilterEntry {
            name: name.into(),
            params: None,
        }
    }

    /// Write a one-message Claude session `id` under `claude_root`
    /// and add it to `store`: the stored session.
    fn add_stored(store: &Store, claude_root: &Path, id: &str) -> SessionRecord {
        let project_dir = claude_root.join("projects").join("-w-proj");
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(
            project_dir.join(format!("{id}.jsonl")),
            concat!(
                r#"{"type":"user","uuid":"u1","timestamp":"2025-01-01T00:00:00Z","message":{"role":"user","content":"hello, mail alice@example.com"}}"#,
                "\n",
            ),
        )
        .unwrap();
        let spec = format!("claude:{}", claude_root.display());
        let drivers = DriverRegistry::builtin();
        let driver = drivers.resolve_source(&spec).unwrap().0;
        let source = driver
            .open_source(SourceOptions::new(&spec).cache_root(claude_root.join("cache")))
            .unwrap();
        let mut native = source.open_native(id).unwrap();
        let sessions = SessionStore::from(store);
        let outcome = sessions.add(driver.as_ref(), native.as_mut()).unwrap();
        sessions.at_commit(&outcome.commit_sha).unwrap()
    }

    /// A run writes each session under its derived id, places it in
    /// the share, and counts the change records of each filter. A
    /// second run finds every session current, writes nothing, and
    /// still places a session the share lost. A session whose
    /// published copy was removed is counted and stays out of the
    /// share.
    #[tokio::test]
    async fn a_run_is_idempotent_and_places_sessions_in_the_share() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &tmp.path().join("cache")).unwrap();
        let claude_root = tmp.path().join("claude");
        let originals = [
            add_stored(&store, &claude_root, "11111111-2222-3333-4444-555555555555"),
            add_stored(&store, &claude_root, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"),
        ];
        let publisher = Publisher::with_root(&store, tmp.path().join("publish"), registry());
        let shares = ShareStore::from(&store);
        let share = shares.create(&ShareAttrs::default(), &[]).unwrap();
        let filters = [filter("gitleaks"), filter("pii")];
        let in_share = slice::from_ref(&share);
        let run = Run {
            publisher: &publisher,
            shares: in_share,
            filters: &filters,
            stage: false,
        };
        let records = || originals.iter().cloned().map(Ok);
        let ids: Vec<String> = originals
            .iter()
            .map(|o| derived_id(&o.id, &filters))
            .collect();
        let members = || -> Vec<String> {
            let mut ids: Vec<String> = shares
                .sessions(&share)
                .unwrap()
                .into_iter()
                .map(|r| r.id)
                .collect();
            ids.sort();
            ids
        };
        let mut sorted_ids = ids.clone();
        sorted_ids.sort();

        let tally = run.run(records()).await.unwrap();
        assert_eq!((tally.published, tally.current, tally.removed), (2, 0, 0));
        assert_eq!((tally.staged, tally.left, tally.interrupted), (0, 0, false));
        assert_eq!(tally.outro(false), "Published 2 sessions");
        // One mail address in each session is the pii filter's
        assert_eq!(
            tally.changes,
            BTreeMap::from([("gitleaks".to_string(), 0), ("pii".to_string(), 2)])
        );
        assert_eq!(members(), sorted_ids);
        assert!(publisher.staging().list().unwrap().is_empty());
        let tips: Vec<String> = ids
            .iter()
            .map(|id| SessionStore::from(&store).get(id).unwrap().commit_sha)
            .collect();

        shares.unlink(&share, slice::from_ref(&ids[0])).unwrap();
        let tally = run.run(records()).await.unwrap();
        assert_eq!((tally.published, tally.current, tally.removed), (0, 2, 0));
        assert_eq!(
            tally.outro(false),
            "Published 0 sessions; 2 already current"
        );
        assert_eq!(members(), sorted_ids);
        for (id, tip) in ids.iter().zip(&tips) {
            assert_eq!(&SessionStore::from(&store).get(id).unwrap().commit_sha, tip);
        }

        SessionStore::from(&store)
            .remove(slice::from_ref(&ids[0]))
            .unwrap();
        let tally = run.run(records()).await.unwrap();
        assert_eq!((tally.published, tally.current, tally.removed), (0, 1, 1));
        assert_eq!(members(), [ids[1].clone()]);
    }

    /// A run that only stages leaves each session as a pending publish
    /// under its derived id and writes nothing to the store. A run
    /// after it stages each session again and writes it.
    #[tokio::test]
    async fn a_staging_run_writes_nothing_and_a_later_run_publishes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &tmp.path().join("cache")).unwrap();
        let claude_root = tmp.path().join("claude");
        let originals = [
            add_stored(&store, &claude_root, "11111111-2222-3333-4444-555555555555"),
            add_stored(&store, &claude_root, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"),
        ];
        let publisher = Publisher::with_root(&store, tmp.path().join("publish"), registry());
        let filters = [filter("pii")];
        let run = |stage: bool| Run {
            publisher: &publisher,
            shares: &[],
            filters: &filters,
            stage,
        };
        let records = || originals.iter().cloned().map(Ok);
        let mut ids: Vec<String> = originals
            .iter()
            .map(|o| derived_id(&o.id, &filters))
            .collect();
        ids.sort();
        let pending = || -> Vec<String> {
            let mut ids: Vec<String> = publisher
                .staging()
                .list()
                .unwrap()
                .into_iter()
                .map(|p| p.id)
                .collect();
            ids.sort();
            ids
        };
        let stored = || SessionStore::from(&store).iter().unwrap().count();

        let tally = run(true).run(records()).await.unwrap();
        assert_eq!((tally.staged, tally.published, tally.current), (2, 0, 0));
        assert_eq!(tally.outro(true), "Staged 2 sessions");
        assert_eq!(tally.changes["pii"], 2);
        assert_eq!(pending(), ids);
        assert_eq!(stored(), 2);

        let tally = run(false).run(records()).await.unwrap();
        assert_eq!((tally.staged, tally.published, tally.current), (0, 2, 0));
        assert!(pending().is_empty());
        assert_eq!(stored(), 4);
    }

    /// A share whose filters the run does not apply refuses the run's
    /// publishes, by the filter the share requires.
    #[test]
    fn a_share_refuses_a_run_without_its_filters() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &tmp.path().join("cache")).unwrap();
        let publisher = Publisher::with_root(&store, tmp.path().join("publish"), registry());
        let shares = ShareStore::from(&store);
        let strict = shares
            .create(
                &ShareAttrs {
                    description: None,
                    filters: vec!["gitleaks".into(), "system".into()],
                },
                &[],
            )
            .unwrap();
        let accepts = |names: &[&str]| {
            let filters: Vec<FilterEntry> = names.iter().map(|n| filter(n)).collect();
            shares.accepts(&strict, "a published session", &publisher.applied(&filters))
        };
        accepts(&["gitleaks", "harness", "pii", "system"]).unwrap();
        let err = accepts(&["gitleaks"]).unwrap_err().to_string();
        assert!(err.contains("published without filter system"), "{err}");
        let err = accepts(&[]).unwrap_err().to_string();
        assert!(err.contains("published without filter gitleaks"), "{err}");
    }

    /// An unknown filter name reports as clap reports a value outside
    /// a known set, naming the argument as its help does, the names,
    /// and the nearest one; a filter given twice is a plain error.
    #[test]
    fn unknown_filter_name_is_a_usage_error_in_claps_layout() {
        let registry = registry();
        let specs = ["gitleak".to_string()];
        let rendered = match resolve_filter_specs("gage publish", &registry, &specs) {
            Err(CliError::Usage(e)) => {
                assert_eq!(e.exit_code(), 2);
                e.render().to_string()
            }
            Err(_) => panic!("not a usage error"),
            Ok(_) => panic!("gitleak resolved"),
        };
        assert!(
            rendered.contains("invalid value 'gitleak' for '--filter <FILTER>'"),
            "{rendered}"
        );
        assert!(
            rendered.contains("[possible values: gitleaks, harness, pii, system]"),
            "{rendered}"
        );
        assert!(
            rendered.contains("a similar value exists: 'gitleaks'"),
            "{rendered}"
        );
        let specs = ["pii".to_string(), "pii#{ key: \"x\" }".to_string()];
        let message = match resolve_filter_specs("gage publish", &registry, &specs) {
            Err(CliError::Exit {
                message: Some(m), ..
            }) => m,
            Err(_) => panic!("not a plain error"),
            Ok(_) => panic!("a duplicate resolved"),
        };
        assert!(message.contains("given more than once"), "{message}");
    }

    /// The publish commands live under `gage publish`, not `gage
    /// session`. Each takes a pending session and no scope option. A
    /// word that names no subcommand is a run's positional session.
    #[test]
    fn publish_is_a_top_level_command() {
        for argv in [
            vec!["list"],
            vec!["show", "abc"],
            vec!["edit", "abc", "--check"],
            vec!["edit", "abc", "--path"],
            vec!["edit", "abc"],
            vec!["refresh", "abc", "-y"],
            vec!["apply", "abc", "--tag", "x"],
            vec!["apply", "abc", "--share", "s"],
            vec!["view"],
            vec!["query"],
            vec!["query", "SELECT 1", "-f", "json", "--system"],
        ] {
            Cli::try_parse_from([&["gage", "publish"], &argv[..]].concat())
                .unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        }
        // The view and query wrappers take the view and query options
        // and no scope option of their own
        let cli =
            Cli::try_parse_from(["gage", "publish", "view", "abc:12", "-v", "tools"]).unwrap();
        let Command::Publish(PublishArgs {
            command: Some(PublishCommand::View(view)),
            ..
        }) = cli.command
        else {
            panic!("expected publish view");
        };
        assert_eq!(view.session.as_deref(), Some("abc:12"));
        assert_eq!(view.view.options.as_deref(), Some("tools"));
        for argv in [
            vec!["view", "-P"],
            vec!["view", "--stored"],
            vec!["query", "--scan", "abc"],
            vec!["query", "-P"],
            vec!["show", "--stored", "abc"],
            vec!["show", "abc", "--check"],
            vec!["edit"],
            vec!["edit", "abc", "--check", "--path"],
            vec!["edit", "abc", "--title", "New"],
            vec!["edit", "abc", "--redact", "-"],
            vec!["edit", "abc", "-y"],
            vec!["abort"],
        ] {
            assert!(
                Cli::try_parse_from([&["gage", "publish"], &argv[..]].concat()).is_err(),
                "{argv:?} parsed"
            );
        }
        assert!(Cli::try_parse_from(["gage", "query", "-P"]).is_err());
        assert!(Cli::try_parse_from(["gage", "session", "view", "-P"]).is_err());
        assert!(Cli::try_parse_from(["gage", "session", "publish", "list"]).is_err());
        // The former subcommands are a run's positional sessions
        for former in ["init", "candidate", "status"] {
            let cli = Cli::try_parse_from(["gage", "publish", former, "abc"]).unwrap();
            let Command::Publish(PublishArgs {
                command: None,
                run_args,
            }) = cli.command
            else {
                panic!("expected a publish run");
            };
            assert_eq!(run_args.sessions, [former, "abc"]);
        }
        let cli = Cli::try_parse_from(["gage", "publish", "abort", "abc", "def", "-y"]).unwrap();
        let Command::Publish(PublishArgs {
            command: Some(PublishCommand::Abort(args)),
            ..
        }) = cli.command
        else {
            panic!("expected publish abort");
        };
        assert_eq!(args.session, ["abc", "def"]);
    }

    /// A problem renders as a compiler does, with the path.
    #[test]
    fn diagnostic_is_path_line_column_and_message() {
        let problem = Problem {
            line: 4,
            column: 14,
            message: "unknown reason \"bogus\"".into(),
        };
        assert_eq!(
            diagnostic(Path::new("/p/abc.publish.jsonc"), &problem),
            "/p/abc.publish.jsonc:4:14: error: unknown reason \"bogus\""
        );
        let e = PublishError::Definition(vec![problem.clone(), problem]);
        assert_eq!(definition_failure(Path::new("x"), &e).lines().count(), 2);
        let e = PublishError::Unchanged;
        assert_eq!(definition_failure(Path::new("x"), &e), e.to_string());
    }

    /// `gage publish` without a subcommand is a run: its positional
    /// sessions, source, selection options, filters, and shares parse
    /// into the run args. The positional sessions exclude the
    /// selection options, `--native` excludes `--stored`, `--filter`
    /// excludes `--no-filter`, `--stage` excludes `--share`, and
    /// `--list-filters` stands alone. A run takes no limit, no sample,
    /// no model, and no option of the former agent session.
    #[test]
    fn publish_without_a_subcommand_is_a_run() {
        let run_args = |argv: &[&str]| {
            let cli = Cli::try_parse_from([&["gage", "publish"], argv].concat()).unwrap();
            let Command::Publish(PublishArgs {
                command: None,
                run_args,
            }) = cli.command
            else {
                panic!("expected a publish run");
            };
            run_args
        };
        let args = run_args(&[
            "abc", "def", "-f", "gitleaks", "-f", "pii", "--share", "s1", "-y",
        ]);
        assert_eq!(args.sessions, ["abc", "def"]);
        assert_eq!(args.filter, ["gitleaks", "pii"]);
        assert_eq!(args.share, ["s1"]);
        assert!(args.yes && !args.stored && !args.stage && !args.no_filter);
        assert!(selects_sessions(&args));
        let args = run_args(&["-S", "--since", "7d", "--no-filter", "--stage"]);
        assert!(args.stored && args.no_filter && args.stage);
        assert_eq!(args.select.since, Some(Duration::from_secs(7 * 86_400)));
        assert!(selects_sessions(&args));
        let args = run_args(&["--native", "claude:/tmp/claude", "-p", "Code-gage"]);
        assert_eq!(args.native.as_deref(), Some("claude:/tmp/claude"));
        assert_eq!(args.select.project.as_deref(), Some("Code-gage"));
        run_args(&["--list-filters"]);
        assert!(!selects_sessions(&run_args(&[])));
        for argv in [
            vec!["abc", "--since", "7d"],
            vec!["abc", "-p", "Code-gage"],
            vec!["--native", "claude:/tmp/claude", "--stored", "abc"],
            vec!["--list-filters", "abc"],
            vec!["-f", "pii", "--no-filter", "abc"],
            vec!["--stage", "--share", "s1", "abc"],
            vec!["-a"],
            vec!["--all"],
            vec!["-n", "5"],
            vec!["--limit", "5"],
            vec!["-r", "5"],
            vec!["--sample", "5"],
            vec!["-b", "abc"],
            vec!["--batch", "abc"],
            vec!["-m", "opus", "abc"],
            vec!["-d", "For the blog", "abc"],
            vec!["-t", "The question", "abc"],
            vec!["--segment", "The question", "abc"],
            vec!["-g", "public", "abc"],
            vec!["--group", "public", "abc"],
        ] {
            assert!(
                Cli::try_parse_from([&["gage", "publish"], &argv[..]].concat()).is_err(),
                "{argv:?} parsed"
            );
        }
    }

    /// A run's selection takes every session its options match: no
    /// limit, no sample, and a window only when `--since` gives one.
    #[test]
    fn a_run_selects_every_matching_session() {
        let select = PublishSelectArgs {
            project: Some("Code-gage".into()),
            touches: None,
            since: None,
        };
        let filter = select.filter();
        assert_eq!(filter.project.as_deref(), Some("Code-gage"));
        assert!(filter.all && filter.limit.is_none() && filter.sample.is_none());
        assert!(filter.since.is_none());
        let every = PublishSelectArgs {
            project: None,
            touches: None,
            since: None,
        };
        assert!(every.is_empty() && every.filter().all);
        let windowed = PublishSelectArgs {
            project: None,
            touches: None,
            since: Some(Duration::from_secs(60)),
        };
        let filter = windowed.filter();
        assert!(!filter.all && filter.limit.is_none());
        assert_eq!(filter.since, Some(Duration::from_secs(60)));
    }

    /// The prompt lists the project of the current directory first,
    /// then the rest in the order given.
    #[test]
    fn the_project_prompt_lists_the_current_project_first() {
        let order = |current: Option<&str>| -> Vec<String> {
            let choices = ProjectChoices::for_test(&["-a", "-b", "-c"], current);
            project_order(&choices).into_iter().cloned().collect()
        };
        assert_eq!(order(Some("-b")), ["-b", "-a", "-c"]);
        assert_eq!(order(None), ["-a", "-b", "-c"]);
    }

    /// `apply --force` stands alone; `--force-tag` still needs `--tag`.
    #[test]
    fn apply_force_is_separate_from_force_tag() {
        let cli = Cli::try_parse_from(["gage", "publish", "apply", "abc", "--force"]).unwrap();
        let Command::Publish(PublishArgs {
            command: Some(PublishCommand::Apply(args)),
            ..
        }) = cli.command
        else {
            panic!("expected publish apply");
        };
        assert!(args.force);
        assert!(!args.force_tag);
        assert!(Cli::try_parse_from(["gage", "publish", "apply", "abc", "--force-tag"]).is_err());
    }
    fn pending(
        id: &str,
        origin: &str,
        title: Option<&str>,
        modified_ms: i64,
    ) -> ExternalSessionRecord {
        ExternalSessionRecord {
            id: id.to_string(),
            attrs: SessionAttrsRecord {
                driver: "claude 1".to_string(),
                origin: origin.to_string(),
                native_mtime: 0,
                native_size: 0,
                session_type: "claude".to_string(),
                content_format: "claude-jsonl 1".to_string(),
                size: 0,
                project: None,
                summary: SummaryAttrs {
                    title: title.map(String::from),
                    ..SummaryAttrs::default()
                },
                summary_version: None,
                publish: None,
            },
            dir: PathBuf::from("/tmp/publish").join(id),
            attrs_modified_ms: modified_ms,
        }
    }
    /// Rows come newest first and carry the short id, the origin, the
    /// title, the redaction count, and the age.
    #[test]
    fn pending_rows_are_newest_first_with_id_origin_count_and_age() {
        let now = now_ms();
        let orig1 = "cccccccc-0000-4000-8000-000000000003";
        let orig2 = "dddddddd-0000-4000-8000-000000000004";
        let older = pending(
            "aaaaaaaa-0000-4000-8000-000000000001",
            &format!("session:{orig1}@0123456789abcdef0123456789abcdef01234567"),
            None,
            now - 3_600_000,
        );
        let newer = pending(
            "bbbbbbbb-0000-4000-8000-000000000002",
            &format!("session:{orig2}@fedcba9876543210fedcba9876543210fedcba98"),
            Some("Fix the duck"),
            now - 5_000,
        );
        let (ids, origins) = list_highlighters(
            &[older.clone(), newer.clone()],
            vec![orig1.to_string(), orig2.to_string()],
        );

        let rows = pending_rows(vec![older.clone(), newer.clone()], &ids, &origins, |id| {
            Ok(if id == newer.id {
                "3".to_string()
            } else {
                String::new()
            })
        })
        .unwrap();

        assert_eq!(rows.len(), 2);
        let plain = |cell: &str| console::strip_ansi_codes(cell).into_owned();
        assert_eq!(plain(&rows[0][0]), short_uuid(&newer.id));
        assert_eq!(
            plain(&rows[0][1]),
            format!("{} fedcba98", short_uuid(orig2))
        );
        assert_eq!(rows[0][2], "Fix the duck");
        assert_eq!(rows[0][3], "3");
        assert_eq!(rows[0][4], "5s ago");
        assert_eq!(plain(&rows[1][0]), short_uuid(&older.id));
        assert_eq!(
            plain(&rows[1][1]),
            format!("{} 01234567", short_uuid(orig1))
        );
        assert_eq!(rows[1][2], "");
        assert_eq!(rows[1][3], "", "a deleted definition shows no count");
        assert_eq!(rows[1][4], "1h ago");
    }
    /// A pending id's prefix is unique among the pending publishes
    /// alone, so a stored session sharing its leading characters does
    /// not lengthen it; an origin's prefix is unique among the stored
    /// sessions.
    #[test]
    fn list_highlights_pending_ids_among_pending_publishes_alone() {
        let now = now_ms();
        let one = pending(
            "aaaaaaaa-0000-4000-8000-000000000001",
            "session:aaaaaaaa-0000-4000-8000-000000000002@0123456789abcdef0123456789abcdef01234567",
            None,
            now,
        );
        let stored = vec![
            "aaaaaaaa-0000-4000-8000-000000000002".to_string(),
            "aaaaaaaa-0000-4000-8000-000000000003".to_string(),
        ];
        let (ids, origins) = list_highlighters(std::slice::from_ref(&one), stored);
        assert_eq!(ids.unique_prefix_len(&one.id), 1);
        assert_eq!(
            origins.unique_prefix_len("aaaaaaaa-0000-4000-8000-000000000002"),
            36
        );
    }

    #[test]
    fn origin_cell_shows_a_native_origin_as_stored() {
        let highlighter = IdHighlighter::new(vec![]);
        assert_eq!(
            console::strip_ansi_codes(&origin_cell("claude:/home/u/.claude/abc", &highlighter)),
            "claude:/home/u/.claude/abc"
        );
    }
    /// The listing has one row per filter by name, with its source and
    /// a description.
    #[test]
    fn filter_rows_list_every_filter_with_its_source_and_description() {
        let registry = registry();
        let rows = filter_rows(&registry);
        let names: Vec<&str> = rows.iter().map(|r| r[0].as_str()).collect();
        assert_eq!(names, registry.names());
        assert_eq!(names, ["gitleaks", "harness", "pii", "system"]);
        assert!(rows.iter().all(|r| r.len() == 3 && !r[2].is_empty()));
        let row = |name: &str| rows.iter().find(|r| r[0] == name).unwrap();
        // The repository's filters directory is outside Gage home, so
        // the source is a project's
        assert_eq!(row("gitleaks")[1], "project");
    }

    /// A run applies every filter of the registry unless filters are
    /// given, and none with `--no-filter`. The filters given are
    /// applied in the order given.
    #[test]
    fn a_run_applies_every_filter_unless_told_otherwise() {
        let registry = registry();
        let config = FilterConfig::default();
        let names = |argv: &[&str]| -> Vec<String> {
            let cli = Cli::try_parse_from([&["gage", "publish"], argv].concat()).unwrap();
            let Command::Publish(PublishArgs { run_args, .. }) = cli.command else {
                panic!("expected publish");
            };
            let filter_args = filter_args(&registry, &run_args);
            let Ok(specs) = resolve_filter_specs("gage publish", &registry, &filter_args) else {
                panic!("{filter_args:?} resolve");
            };
            selected_filters(&config, &specs)
                .unwrap()
                .iter()
                .map(|f| FilterEntry::from_filter(f).name)
                .collect()
        };
        assert_eq!(names(&["abc"]), ["gitleaks", "harness", "pii", "system"]);
        assert_eq!(
            names(&["abc", "-f", "pii", "-f", "gitleaks"]),
            ["pii", "gitleaks"]
        );
        assert!(names(&["abc", "--no-filter"]).is_empty());
    }
}
