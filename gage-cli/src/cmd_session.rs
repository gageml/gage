use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::error::Error;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, anyhow};
use clap::{ArgGroup, Args, Subcommand};
use cliclack as cli;
use datafusion::arrow::array::{
    Array, Float32Array, Int64Array, StringArray, TimestampMillisecondArray,
};
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::prelude::SessionContext;
use gage_core::uuid::short_uuid;
use gage_publish::Staging;
use gage_query::ContextBuilder;
use gage_registry::driver::DriverRegistry;
use gage_session::{Driver, NativeLookupError, SessionLiveError, Source, SourceOptions};
use gage_store::url::LineSelection;
use gage_store::{
    DatasetStore, SESSION_TYPE, SessionOutcome, SessionRecord, SessionStore, ShareRecord,
    ShareStore, Store, StoreError, TagStore,
};
use gage_tui::session::{Backend, picker_page_size};
use gage_tui::{ViewOptions, session_view};
use tabled::{
    Table,
    grid::{config::Position, records::RecordsMut},
    settings::{
        Alignment, Color, Style,
        object::{Columns, Object, Rows},
    },
};
use tokio::task::JoinSet;

use crate::cmd_dataset::{AddCounts, AddEvent, AddView, add_native_to_dataset};
use crate::cmd_tag::TAG_HELP;
use crate::dialog::{self, DialogError, DialogResult};
use crate::error::CliError;
use crate::human::{count, format_elapsed_ms};
use crate::progress;
use crate::session_filter::{
    FILTER_ARG_NAMES, SINCE_HELP, STORED_LAST_ACTIVE, SessionFilterArgs, SessionLine,
    SessionSelect, SessionSelectError, native_session_lines, preview_sessions, project_predicate,
    resolve_project_in, select_sessions, sql_str,
};
use crate::size_limit::SizeLimitArgs;
use crate::source;
use crate::style::{self, IdKind, styled_id, styled_target};

#[derive(Subcommand)]
pub enum SessionCommand {
    /// List available sessions
    ///
    /// Sessions are listed most recent first. A stored session is as
    /// recent as its last entry, and a native session is as recent as
    /// the last modification of its file. Sessions in a dataset are
    /// listed in member order.
    List(SessionListArgs),

    /// Add sessions to store
    ///
    /// Each session is read from the selected source and written as a
    /// session object. Adding a session already in the store updates
    /// it when its content changed.
    Add(SessionAddArgs),

    /// Delete native sessions, or stored sessions with --stored
    ///
    /// Removes each session's files from the selected source. With
    /// --stored, each session is unlinked from every dataset and
    /// share that holds it, then marked removed in the store; the
    /// native session in its source is not affected.
    Delete(SessionDeleteArgs),

    /// Move a native session to another project
    ///
    /// Moves the session's files in the selected source to the project
    /// at DIR and records DIR as the session's working directory, so
    /// the harness resumes it from there. Stored sessions are not
    /// affected. A session that is open in the harness is not moved;
    /// --force skips that check.
    Move(SessionMoveArgs),

    /// View a session
    View(SessionViewArgs),

    /// Find sessions by message text
    ///
    /// Searches message text in the default source, in each --native,
    /// and in the store with --stored, and lists the matching messages
    /// best match first. Bare terms match any of them; "a AND b",
    /// "+a", "-a", a quoted phrase, and a field term such as
    /// "type:assistant" narrow a search. --since searches only the
    /// sessions active within it; --user, --assistant, and --tool
    /// search only messages of those kinds, and --user with
    /// --assistant searches both. --all shows up to 1000 matches per
    /// source
    Find(SessionFindArgs),
}

#[derive(Args)]
#[command(next_display_order = 3)]
pub struct SessionListArgs {
    /// Filter by project (path or name)
    #[arg(short = 'p', long, value_name = "PROJECT", allow_hyphen_values = true)]
    pub project: Option<String>,

    #[arg(
        long,
        value_parser = super::parse_duration,
        help = "Show sessions active within SINCE",
        long_help = format!("Show sessions active within SINCE\n\n{SINCE_HELP}"),
    )]
    pub since: Option<Duration>,

    /// Only show empty sessions
    #[arg(long)]
    pub empty: bool,

    /// List sessions in dataset (ID or prefix)
    ///
    /// Dataset ID (or prefix). Implies --stored; rows are in dataset
    /// member order
    #[arg(short, long, value_name = "DATASET")]
    pub dataset: Option<String>,

    /// List sessions in share (tag, ID, or prefix)
    ///
    /// Share tag, ID, or prefix. Implies --stored; rows are in stored
    /// session order
    #[arg(long, value_name = "SHARE", conflicts_with = "dataset")]
    pub share: Option<String>,

    #[command(flatten)]
    pub limit: crate::limit::LimitArgs,

    /// Show full session ID
    #[arg(long)]
    pub full_id: bool,
}

#[derive(Args)]
#[command(next_display_order = 3)]
#[command(group = ArgGroup::new("session_add_select")
    .required(true)
    .multiple(true)
    .arg("sessions")
    .args(FILTER_ARG_NAMES))]
pub struct SessionAddArgs {
    /// Sessions to add (ID or prefix)
    #[arg(value_name = "SESSION", conflicts_with_all = FILTER_ARG_NAMES)]
    pub sessions: Vec<String>,

    /// Add sessions to dataset (ID or prefix)
    ///
    /// Dataset ID (or prefix). Native sessions are added to the store
    /// and linked in one step
    #[arg(short, long, value_name = "DATASET")]
    pub dataset: Option<String>,

    /// Add sessions to share (tag, ID, or prefix)
    ///
    /// Share tag, ID, or prefix. Native sessions are added to the
    /// store and linked in one step. A share that names filters
    /// admits published sessions only
    #[arg(long, value_name = "SHARE", conflicts_with = "dataset")]
    pub share: Option<String>,

    #[command(flatten)]
    pub filter: SessionFilterArgs,

    #[command(flatten)]
    pub size: SizeLimitArgs,

    /// Tag added session
    #[arg(
        short,
        long,
        value_name = "NAME",
        long_help = format!(
            "Tag added session\n\nApplies when one session is given. The tag names the \
             stored session.\n\n{TAG_HELP}"
        )
    )]
    pub tag: Option<String>,

    /// Move tag if it exists
    #[arg(long, requires = "tag")]
    pub force_tag: bool,

    /// Skip confirmation prompt
    #[arg(short, long)]
    pub yes: bool,
}

#[derive(Args)]
#[command(next_display_order = 3)]
pub struct SessionViewArgs {
    /// Session to view (ID or prefix)
    ///
    /// A trailing ":LINES" opens the view at a session line, as
    /// "7260:2956". LINES is a line ("42"), a range ("10-20"), or a
    /// comma-separated list of them ("10-20,42"), the selection a
    /// session target carries; the view opens at the first line
    pub session: Option<String>,

    /// Limit session list to project (path or name)
    ///
    /// The list the view picks a session from shows the sessions of
    /// PROJECT alone. A SESSION of any project is opened as given
    #[arg(short = 'p', long, value_name = "PROJECT", allow_hyphen_values = true)]
    pub project: Option<String>,

    /// Limit session list to dataset (ID or prefix)
    ///
    /// Dataset ID (or prefix). Implies --stored. The list the view
    /// picks a session from shows the sessions of the dataset alone,
    /// in dataset member order. A SESSION outside the dataset is
    /// opened as given
    #[arg(short, long, value_name = "DATASET")]
    pub dataset: Option<String>,

    #[command(flatten)]
    pub view: ViewOptionArgs,
}

/// The view options every session view command takes
#[derive(Args)]
pub struct ViewOptionArgs {
    /// View options
    ///
    /// Comma separated list of the following values:
    ///
    /// Entry types in outline:
    ///   a, assistant  assistant messages and thinking (default on)
    ///   u, user       user messages (default on)
    ///   t, tools      tool calls (default off)
    ///   e, entries    all entries, including system and bookkeeping
    ///
    /// Content and extras:
    ///   s, source     native source in content pane
    ///   n, turns      turn markers in outline
    ///   c, changes    changes of a published session
    ///
    /// A leading "!" turns an option off, as in "!user"
    #[arg(short = 'v', long, verbatim_doc_comment)]
    pub options: Option<String>,
}

#[derive(Args)]
#[command(next_display_order = 3)]
pub struct SessionFindArgs {
    /// Text to find
    pub query: String,

    /// Session sources to search (repeatable)
    #[arg(
        id = "native",
        short = 'N',
        long = "native",
        value_name = "SOURCE",
        action = clap::ArgAction::Append,
        long_help = format!("Session sources to search (repeatable)\n\n{}", source::SOURCE_HELP),
        display_order = 1
    )]
    pub sources: Vec<String>,

    /// Search stored sessions
    #[arg(id = "stored", short = 'S', long = "stored", display_order = 2)]
    pub stored: bool,

    /// Remotes whose sessions to search (repeatable)
    #[arg(
        id = "stored_remote",
        short = 'R',
        long = "stored-remote",
        value_name = "NAME",
        action = clap::ArgAction::Append,
        long_help = format!(
            "Remotes whose sessions to search (repeatable)\n\n{}",
            source::STORED_REMOTE_HELP
        ),
        display_order = 3
    )]
    pub stored_remotes: Vec<String>,

    #[arg(
        long,
        value_parser = super::parse_duration,
        help = "Search sessions active within SINCE",
        long_help = format!("Search sessions active within SINCE\n\n{SINCE_HELP}"),
    )]
    pub since: Option<Duration>,

    /// Search text typed by user
    #[arg(short = 'U', long)]
    pub user: bool,

    /// Search text written by assistant
    #[arg(short = 'A', long)]
    pub assistant: bool,

    /// Search tool calls and results
    #[arg(short = 'T', long, conflicts_with_all = ["user", "assistant"])]
    pub tool: bool,

    /// Sort hits by date, most recent first
    ///
    /// Sort hits by date, most recent first. The hits shown are
    /// still the best matches; this option changes their order only.
    #[arg(short = 'D', long)]
    pub by_date: bool,

    #[command(flatten)]
    pub limit: crate::limit::LimitArgs,

    /// Show full session ID
    #[arg(long)]
    pub full_id: bool,
}

#[derive(Args)]
#[command(next_display_order = 3)]
pub struct SessionDeleteArgs {
    /// Sessions to delete (ID or prefix)
    #[arg(conflicts_with = "empty")]
    pub ids: Vec<String>,

    /// Delete empty sessions
    ///
    /// Applies to native sessions
    #[arg(long)]
    pub empty: bool,

    /// Skip confirmation prompt
    #[arg(short, long)]
    pub yes: bool,
}

#[derive(Args)]
#[command(next_display_order = 3)]
pub struct SessionMoveArgs {
    /// Session to move (ID or prefix)
    pub session: String,

    /// Project directory to move session to
    pub dir: PathBuf,

    /// Move session without checking that it is closed
    #[arg(long)]
    pub force: bool,

    /// Skip confirmation prompt
    #[arg(short, long)]
    pub yes: bool,
}

pub async fn list(
    source: Option<String>,
    stored: bool,
    stored_remote: Option<String>,
    args: SessionListArgs,
) -> Result<(), CliError> {
    let remote = stored_remote.as_deref();
    if args.dataset.is_some() {
        if source.is_some() {
            return Err(CliError::message(
                "gage session list: --native does not apply with --dataset; a dataset holds stored sessions",
            ));
        }
        if stored {
            eprintln!("warning: --stored is redundant with --dataset");
        }
        list_dataset(remote, args).await
    } else if args.share.is_some() {
        if source.is_some() {
            return Err(CliError::message(
                "gage session list: --native does not apply with --share; a share holds stored sessions",
            ));
        }
        if stored {
            eprintln!("warning: --stored is redundant with --share");
        }
        list_share(remote, args).await
    } else if stored || remote.is_some() {
        list_stored(remote, args).await
    } else {
        list_native(source, args).await
    }
}

async fn list_native(source: Option<String>, args: SessionListArgs) -> Result<(), CliError> {
    let registry = source::driver_registry();
    let (driver, spec) = source::resolve_source(&registry, source.as_deref())
        .map_err(|e| anyhow!("gage session list: {e}"))?;
    // The native session rows and the project filter reach the source
    // through SQL: the context's `session` table is the source's. The
    // command holds no source handle.
    let ctx = ContextBuilder::new(None)
        .build_source(&spec)
        .with_context(|| format!("gage session list: {spec}"))?;
    let (rows, total) = progress::busy_async(LIST_LABEL, async {
        let predicates = project_predicates(&ctx, args.project.as_deref()).await?;
        let listed = query_sessions(&ctx, &args, Listing::Native, "session", &predicates).await?;
        anyhow::Ok(listed)
    })
    .await
    .context("gage session list")?;
    if total > 0 {
        let drivers: Vec<Arc<dyn Driver>> = vec![driver.clone(); rows.len()];
        render_table(&rows, &drivers, Listing::Native, args.full_id);
        args.limit.print_summary(rows.len(), total, "session");
    } else {
        println!("No sessions found");
    }
    Ok(())
}

/// List the sessions in the Gage store. The `session` table is bound
/// to the store, so filters and limits are the same SQL as the native
/// listing. Rows are ordered by when a session was last active, most
/// recent first; `--since` filters on the same time and the `Active`
/// column shows it.
/// List the sessions of the store, or with `remote` the sessions
/// fetched from that remote.
async fn list_stored(remote: Option<&str>, args: SessionListArgs) -> Result<(), CliError> {
    let store = source::open_stored(remote).context("gage session list")?;
    let ctx = ContextBuilder::new(Some(Arc::new(Mutex::new(store))))
        .build()
        .await;
    let (rows, total) = progress::busy_async(LIST_LABEL, async {
        let predicates = project_predicates(&ctx, args.project.as_deref()).await?;
        let listed = query_sessions(&ctx, &args, Listing::Stored, "session", &predicates).await?;
        anyhow::Ok(listed)
    })
    .await
    .context("gage session list")?;
    if total > 0 {
        let registry = source::driver_registry();
        let drivers = stored_drivers(&registry, &rows).context("gage session list")?;
        render_table(&rows, &drivers, Listing::Stored, args.full_id);
        args.limit.print_summary(rows.len(), total, "session");
    } else {
        println!("No sessions found");
    }
    Ok(())
}

/// List the member sessions of a dataset in member order, each at its
/// current commit: the `session` table joined to `dataset_session`.
async fn list_dataset(remote: Option<&str>, args: SessionListArgs) -> Result<(), CliError> {
    let prefix = args
        .dataset
        .as_deref()
        .expect("list_dataset is called with --dataset");
    let store = source::open_stored(remote).context("gage session list")?;
    let dataset = DatasetStore::from(&store)
        .get(prefix)
        .with_context(|| format!("gage session list: --dataset {prefix}"))?;
    let store = Arc::new(Mutex::new(store));
    let ctx = ContextBuilder::new(Some(store)).build().await;
    let from = "session JOIN dataset_session m ON m.session_id = session.id";
    let (rows, total) = progress::busy_async(LIST_LABEL, async {
        let mut predicates = vec![format!("m.dataset_id = '{}'", dataset.id)];
        predicates.extend(project_predicates(&ctx, args.project.as_deref()).await?);
        let listed = query_sessions(&ctx, &args, Listing::Dataset, from, &predicates).await?;
        anyhow::Ok(listed)
    })
    .await
    .context("gage session list")?;
    if total == 0 {
        println!("No sessions found");
        return Ok(());
    }
    let registry = source::driver_registry();
    let drivers = stored_drivers(&registry, &rows).context("gage session list")?;
    render_table(&rows, &drivers, Listing::Dataset, args.full_id);
    args.limit.print_summary(rows.len(), total, "session");
    Ok(())
}

/// List the member sessions of a share the way the stored listing
/// lists them, each at its current commit.
async fn list_share(remote: Option<&str>, args: SessionListArgs) -> Result<(), CliError> {
    let prefix = args
        .share
        .as_deref()
        .expect("list_share is called with --share");
    let store = source::open_stored(remote).context("gage session list")?;
    let share = ShareStore::from(&store)
        .get(prefix)
        .with_context(|| format!("gage session list: --share {prefix}"))?;
    let ctx = ContextBuilder::new(Some(Arc::new(Mutex::new(store))))
        .build()
        .await;
    let (rows, total) = progress::busy_async(LIST_LABEL, share_sessions(&ctx, &args, &share.id))
        .await
        .context("gage session list")?;
    if total == 0 {
        println!("No sessions found");
        return Ok(());
    }
    let registry = source::driver_registry();
    let drivers = stored_drivers(&registry, &rows).context("gage session list")?;
    render_table(&rows, &drivers, Listing::Stored, args.full_id);
    args.limit.print_summary(rows.len(), total, "session");
    Ok(())
}

/// The shown rows and the total of the stored listing narrowed to the
/// members of share `share_id`. The membership join is part of the
/// relation the limit and the count apply to.
async fn share_sessions(
    ctx: &SessionContext,
    args: &SessionListArgs,
    share_id: &str,
) -> anyhow::Result<(Vec<Row>, usize)> {
    let from = "session JOIN share_session m ON m.session_id = session.id";
    let mut predicates = vec![format!("m.share_id = '{}'", sql_str(share_id))];
    predicates.extend(project_predicates(ctx, args.project.as_deref()).await?);
    Ok(query_sessions(ctx, args, Listing::Stored, from, &predicates).await?)
}

/// The indicator label while a listing's queries run
const LIST_LABEL: &str = "Reading sessions";

/// The `project` predicate for a `--project` value, or none without
/// one. The value resolves against the projects `session` records the
/// way every session filter resolves it: a slug as given, the home-relative
/// name the listing shows, or a path. A value naming no recorded
/// project is an error.
async fn project_predicates(
    ctx: &SessionContext,
    project: Option<&str>,
) -> anyhow::Result<Vec<String>> {
    let Some(value) = project else {
        return Ok(Vec::new());
    };
    let slugs = resolve_project_in(ctx, value).await?;
    Ok(vec![project_predicate(&slugs)])
}

fn stored_drivers(registry: &DriverRegistry, rows: &[Row]) -> anyhow::Result<Vec<Arc<dyn Driver>>> {
    rows.iter()
        .map(|r| {
            registry
                .for_name(&r.driver_name)
                .ok_or_else(|| anyhow!("{}: unknown session driver '{}'", r.id, r.driver_name))
        })
        .collect()
}

/// Resolve a `--project` value to the driver's project name: an
/// existing directory is named by the driver, anything else is taken
/// as a name.
/// Which `session` table binding a listing reads, and therefore
/// which columns it shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Listing {
    /// A native source: Native Id, Project, Title, Model, Size,
    /// Msgs, Modified
    Native,
    /// The store: Id, Project, Title, Type, Model, Size, Msgs,
    /// Active
    Stored,
    /// A dataset's members, the stored columns in member order
    Dataset,
}

impl Listing {
    /// The `ORDER BY` clause: most recent first for a source and the
    /// store, each by its `time`, and member order for a dataset
    fn order_clause(self) -> String {
        match self {
            Listing::Native | Listing::Stored => format!("{} DESC", self.time()),
            Listing::Dataset => "m.session_num ASC".to_string(),
        }
    }

    /// The time a listing shows and `--since` bounds: the session
    /// file's modification time for a source, and the last activity of
    /// a stored session
    fn time(self) -> &'static str {
        match self {
            Listing::Native => "modified",
            Listing::Stored | Listing::Dataset => STORED_LAST_ACTIVE,
        }
    }
}

/// Run one SQL query for the shown rows and a second for the total
/// count under the same filter. The count is needed for the summary
/// line; DataFusion's `LIMIT` truncates the shown rows and does not
/// report a total. Both bindings select the same column list, but for
/// the time: the listing's `time`, which is shown, ordered on in a
/// source and the store, and bounded by `--since`. The native list
/// names columns only: a function in the projection makes DataFusion
/// repartition the scan, which keeps the limit from reaching the walk.
async fn query_sessions(
    ctx: &SessionContext,
    args: &SessionListArgs,
    listing: Listing,
    from: &str,
    predicates: &[String],
) -> datafusion::error::Result<(Vec<Row>, usize)> {
    let where_clause = build_where_clause(args, listing, predicates);
    let limit_clause = match args.limit.fetch_limit() {
        Some(n) => format!(" LIMIT {n}"),
        None => String::new(),
    };
    let time = listing.time();
    let order_clause = listing.order_clause();
    let sql = format!(
        "SELECT id, id_display, id_prefix, project, \
         title, session_type, model, size, message_count, \
         {time} AS time, driver \
         FROM {from}{where_clause} \
         ORDER BY {order_clause}{limit_clause}",
    );
    let batches = run_query(ctx, &sql).await?;
    let rows = rows_from_batches(&batches);

    let count_sql = format!("SELECT COUNT(*) FROM {from}{where_clause}");
    let count_batches = run_query(ctx, &count_sql).await?;
    let total = count_batches
        .first()
        .and_then(|b| b.column(0).as_any().downcast_ref::<Int64Array>())
        .map(|a| a.value(0) as usize)
        .unwrap_or(0);
    Ok((rows, total))
}

fn build_where_clause(args: &SessionListArgs, listing: Listing, predicates: &[String]) -> String {
    let mut clauses: Vec<String> = predicates.to_vec();
    if let Some(d) = args.since {
        clauses.push(since_predicate(listing.time(), since_cutoff_ms(d)));
    }
    if args.empty {
        clauses.push("is_empty IS TRUE".to_string());
    }
    if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    }
}

/// The epoch millisecond `d` before now, the cutoff a `--since`
/// window starts at
fn since_cutoff_ms(d: Duration) -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .saturating_sub(d.as_millis()) as i64
}

/// The predicate admitting a row whose `time` is at or after
/// `cutoff_ms`
fn since_predicate(time: &str, cutoff_ms: i64) -> String {
    format!("{time} >= to_timestamp_millis({cutoff_ms})")
}

struct Row {
    id: String,
    /// The short display form of `id`
    id_display: String,
    /// The shortest prefix of `id` unique in its id set
    id_prefix: String,
    /// The driver's project name; empty when the row has none
    project: String,
    title: String,
    session_type: String,
    model: String,
    size: Option<i64>,
    message_count: Option<i64>,
    /// The file's modification time for a native listing, the last
    /// activity for the store
    time_ms: Option<i64>,
    /// The name of the driver that wrote a stored row, or that reads
    /// a native one
    driver_name: String,
}

fn rows_from_batches(batches: &[RecordBatch]) -> Vec<Row> {
    let mut out = Vec::new();
    for batch in batches {
        let ids = column::<StringArray>(batch, 0);
        let id_displays = column::<StringArray>(batch, 1);
        let id_prefixes = column::<StringArray>(batch, 2);
        let projects = column::<StringArray>(batch, 3);
        let titles = column::<StringArray>(batch, 4);
        let types = column::<StringArray>(batch, 5);
        let models = column::<StringArray>(batch, 6);
        let sizes = column::<Int64Array>(batch, 7);
        let counts = column::<Int64Array>(batch, 8);
        let times = column::<TimestampMillisecondArray>(batch, 9);
        let drivers = column::<StringArray>(batch, 10);
        for i in 0..batch.num_rows() {
            out.push(Row {
                id: ids.value(i).to_string(),
                id_display: id_displays.value(i).to_string(),
                id_prefix: id_prefixes.value(i).to_string(),
                project: string_or_empty(projects, i),
                title: string_or_empty(titles, i),
                session_type: string_or_empty(types, i),
                model: string_or_empty(models, i),
                size: sizes.is_valid(i).then(|| sizes.value(i)),
                message_count: counts.is_valid(i).then(|| counts.value(i)),
                time_ms: times.is_valid(i).then(|| times.value(i)),
                driver_name: driver_name_of(drivers.value(i)).to_string(),
            });
        }
    }
    out
}

/// The name part of a stored session's `driver` value, which the
/// store records as `"<name> <version>"`.
fn driver_name_of(driver: &str) -> &str {
    driver.split_once(' ').map_or(driver, |(name, _)| name)
}

pub(crate) fn column<T: 'static>(batch: &RecordBatch, idx: usize) -> &T {
    batch
        .column(idx)
        .as_any()
        .downcast_ref::<T>()
        .expect("column type matches session-table schema")
}

fn string_or_empty(col: &StringArray, i: usize) -> String {
    if col.is_null(i) {
        String::new()
    } else {
        col.value(i).to_string()
    }
}

/// Print the listing. `drivers` holds the driver of each row in
/// `rows`, which formats the row's model and project names.
///
/// The project cell is seeded with the driver's unbounded form of the
/// name, so the width pass lays out the column against the most it
/// could show. When the pass shrinks the column, each project cell is
/// rewritten with the driver's form for the width the column got.
fn render_table(rows: &[Row], drivers: &[Arc<dyn Driver>], listing: Listing, full_id: bool) {
    let id_kind = match listing {
        Listing::Native => IdKind::Native,
        Listing::Stored | Listing::Dataset => IdKind::Gage,
    };
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    for (r, driver) in rows.iter().zip(drivers) {
        let shown = if full_id { &r.id } else { &r.id_display };
        let id_display = styled_id(shown, &r.id_prefix, id_kind);
        let project = driver.format_project(&r.project, usize::MAX);
        let time = r
            .time_ms
            .map(crate::human::format_elapsed_ms)
            .unwrap_or_default();
        let size = r.size.map(crate::human::format_size).unwrap_or_default();
        let count = r.message_count.map(|n| n.to_string()).unwrap_or_default();
        let mut cells = vec![id_display, project, r.title.clone()];
        if listing != Listing::Native {
            cells.push(r.session_type.clone());
        }
        let model = driver.format_model(&r.model);
        cells.extend([model, size, count, time]);
        table_rows.push(cells);
    }

    let header: Vec<String> = match listing {
        Listing::Native => vec![
            "Native Id",
            "Project",
            "Title",
            "Model",
            "Size",
            "Msgs",
            "Modified",
        ],
        Listing::Stored | Listing::Dataset => vec![
            "Id", "Project", "Title", "Type", "Model", "Size", "Msgs", "Active",
        ],
    }
    .into_iter()
    .map(String::from)
    .collect();
    let col_count = header.len();
    // Msgs is the second column from the right
    let messages_col = col_count - 2;

    let mut table = Table::from_iter(std::iter::once(header).chain(table_rows));
    table
        .with(Style::rounded())
        .modify(Rows::first(), style::tty(Color::FG_BRIGHT_YELLOW))
        .modify(Columns::new(2..col_count).not(Rows::first()), style::dim())
        .modify(
            Columns::new(messages_col..messages_col + 1),
            Alignment::right(),
        );
    style::truncate_to(
        &mut table,
        style::stdout_width(),
        style::IdAwarePriority::new(full_id).weight(TITLE_COL, 2),
    );
    refit_project_cells(&mut table, rows, drivers);
    println!("{table}");
}

/// Column index of the project cell in the listing
const PROJECT_COL: usize = 1;

/// Column index of the title cell in the listing
const TITLE_COL: usize = 2;

/// Rewrite each project cell to the driver's form for the width the
/// width pass gave the column. A table that fit the terminal has no
/// stored widths and keeps its seeded cells.
fn refit_project_cells(table: &mut Table, rows: &[Row], drivers: &[Arc<dyn Driver>]) {
    let Some(width) = table
        .get_dimension()
        .get_widths()
        .and_then(|w| w.get(PROJECT_COL).copied())
    else {
        return;
    };
    let budgets: Vec<usize> = (0..rows.len())
        .map(|i| {
            let pos = Position::new(i + 1, PROJECT_COL);
            let padding = table.get_config().get_padding(pos);
            width.saturating_sub(padding.left.size + padding.right.size)
        })
        .collect();
    let records = table.get_records_mut();
    for (i, ((r, driver), budget)) in rows.iter().zip(drivers).zip(budgets).enumerate() {
        let pos = Position::new(i + 1, PROJECT_COL);
        records.set(pos, driver.format_project(&r.project, budget));
    }
}

/// Run `sql` and collect its batches
pub(crate) async fn run_query(
    ctx: &SessionContext,
    sql: &str,
) -> datafusion::error::Result<Vec<RecordBatch>> {
    ctx.sql(sql).await?.collect().await
}

pub async fn add(
    source: Option<String>,
    stored: bool,
    args: SessionAddArgs,
) -> Result<(), CliError> {
    if stored {
        return Err(CliError::message(
            "gage session add: --stored does not apply; sessions are added from a source. \
             Use gage dataset link to add stored sessions to a dataset",
        ));
    }
    if args.tag.is_some() && !selects_one_session(&args) {
        return Err(CliError::message(
            "gage session add: --tag applies to a single session; give one session ID and no selection flags",
        ));
    }
    dialog::run_async("Add sessions", || add_dialog(source, args)).await
}

/// The indicator label while an add resolves its selection
const SELECT_LABEL: &str = "Selecting sessions";

/// The selection is one positional session ID with no filter flags
fn selects_one_session(args: &SessionAddArgs) -> bool {
    args.sessions.len() == 1 && args.filter.is_empty()
}

async fn add_dialog(
    source: Option<String>,
    args: SessionAddArgs,
) -> Result<dialog::DialogResult, DialogError> {
    let store =
        Store::open(&gage_store::store_path()).map_err(|e| DialogError::Failed(format!("{e}")))?;
    let dataset_id = match args.dataset.as_deref() {
        Some(prefix) => Some(
            DatasetStore::from(&store)
                .resolve_id(prefix)
                .map_err(|e| DialogError::Failed(format!("--dataset {prefix}: {e}")))?,
        ),
        None => None,
    };
    let share = match args.share.as_deref() {
        Some(prefix) => Some(open_share(&store, prefix)?),
        None => None,
    };
    let max_bytes = Some(
        args.size
            .max_bytes()
            .map_err(|e| DialogError::Other(e.into()))?,
    );
    let tags = TagStore::from(&store);
    // A tag that cannot be added is reported before anything is
    // written, so the failure leaves the store untouched
    if let Some(name) = &args.tag {
        tags.check_available(name, args.force_tag)
            .map_err(|e| match e {
                StoreError::TagExists { .. } => {
                    DialogError::Failed(format!("{e} (use --force-tag to move it)"))
                }
                e => DialogError::Failed(e.to_string()),
            })?;
    }
    let mut view = AddView::new();
    let registry = source::driver_registry();
    let (driver, spec) =
        source::resolve_source(&registry, source.as_deref()).map_err(DialogError::Failed)?;
    let selected = progress::busy_async(
        SELECT_LABEL,
        select_sessions(
            SessionSelect::Native(source.as_deref()),
            &args.sessions,
            &args.filter,
        ),
    )
    .await
    .map_err(SessionSelectError::into_dialog_error)?;
    if selected.is_empty() {
        return Err(DialogError::Failed(
            "No sessions matched the selection".to_string(),
        ));
    }
    dialog::step_value("Source", source::describe_source(driver.as_ref(), &spec))?;
    if let Some(id) = &dataset_id {
        dialog::step_value("Dataset", short_uuid(id))?;
    }
    if let Some(share) = &share {
        dialog::step_value("Share", short_uuid(&share.id))?;
    }
    let lines = native_session_lines(source.as_deref(), &selected)
        .await
        .map_err(|e| DialogError::Failed(format!("{e}")))?;
    preview_sessions(&lines, IdKind::Native, args.tag.as_deref())?;
    dialog::confirm(args.yes, true)?;
    let placed = add_native(
        &store,
        source,
        dataset_id.as_deref(),
        &selected,
        max_bytes,
        &mut |e| view.on(e),
    )?;
    let done = view.done().to_string();
    view.finish()?;
    if let Some(share) = &share {
        let ids: Vec<String> = placed.iter().map(|p| p.id.clone()).collect();
        let outcomes = ShareStore::from(&store)
            .link(&share.id, &ids)
            .map_err(|e| DialogError::Failed(format!("--share {}: {e}", short_uuid(&share.id))))?;
        let linked = outcomes
            .iter()
            .filter(|o| o.outcome != SessionOutcome::Unchanged)
            .count();
        cli::log::info(format!(
            "Linked {} to share {}",
            count(linked, "session"),
            short_uuid(&share.id)
        ))?;
    }
    if let Some(name) = &args.tag {
        // The selection check in `add` admits one session, and an
        // interrupted add of one session fails before this point
        let id = &placed
            .first()
            .expect("a tagged add should place one session")
            .id;
        let added = tags
            .add(name, id, args.force_tag)
            .map_err(|e| DialogError::Failed(e.to_string()))?;
        match added.previous_id {
            Some(previous) => cli::log::info(format!(
                "Moved tag {name} from {} to session {}",
                short_uuid(&previous),
                short_uuid(id)
            ))?,
            None => cli::log::info(format!("Tagged session {} as {name}", short_uuid(id)))?,
        }
    }
    Ok(add_outro(&store, &placed, dataset_id.as_deref(), &done).into())
}

/// The share `--share` names, refused before anything is written when
/// it names filters: a session added from a source applied none.
fn open_share(store: &Store, prefix: &str) -> Result<ShareRecord, DialogError> {
    let share = ShareStore::from(store)
        .get(prefix)
        .map_err(|e| DialogError::Failed(format!("--share {prefix}: {e}")))?;
    if !share.attrs.filters.is_empty() {
        return Err(DialogError::Failed(format!(
            "--share {prefix}: share requires filters {}; publish sessions to add them",
            share.attrs.filters.join(", ")
        )));
    }
    Ok(share)
}

/// A session an add placed: its stored id and what the add did to it.
struct PlacedSession {
    id: String,
    outcome: SessionOutcome,
}

/// The outro of a native add. One placed session names its stored id
/// and outcome, since the caller has no other way to learn the id; any
/// other count keeps the closing line of the add.
fn add_outro(
    store: &Store,
    placed: &[PlacedSession],
    dataset_id: Option<&str>,
    done: &str,
) -> String {
    let [session] = placed else {
        return done.to_string();
    };
    let shown = style::outro_id(store, SESSION_TYPE, &session.id);
    let place = match dataset_id {
        Some(dataset) => format!("dataset {}", short_uuid(dataset)),
        None => "the store".to_string(),
    };
    match session.outcome {
        SessionOutcome::Added => format!("Added session {shown} to {place}"),
        SessionOutcome::Updated => format!("Updated session {shown} in {place}"),
        SessionOutcome::Unchanged => format!("Session {shown} is unchanged in {place}"),
        SessionOutcome::Older => {
            format!("Kept stored session {shown} in {place} (native is older)")
        }
    }
}

/// Add every session in `source` to `store` inside the caller's
/// dialog, rendering progress as `gage session add --all` does.
/// Returns the closing line for the caller to log.
pub(crate) async fn add_all(
    store: &Store,
    source: &str,
    max_bytes: u64,
) -> Result<String, DialogError> {
    let filter = SessionFilterArgs {
        project: None,
        touches: None,
        since: None,
        all: true,
        limit: None,
        sample: None,
    };
    let selected = select_sessions(SessionSelect::Native(Some(source)), &[], &filter)
        .await
        .map_err(|e| DialogError::Failed(format!("{source}: {e}")))?;
    if selected.is_empty() {
        return Ok(format!("No sessions in {source}"));
    }
    let mut view = AddView::new();
    add_native(
        store,
        Some(source.to_string()),
        None,
        &selected,
        Some(max_bytes),
        &mut |e| view.on(e),
    )?;
    let done = view.done().to_string();
    view.finish()?;
    Ok(format!("{source}: {done}"))
}

/// Add native sessions from `source` to the store and, when
/// `dataset_id` is given, link them as members in the same operation,
/// reporting each to `on_event`. `selected` holds native ids resolved
/// by the shared session picker; they are re-checked against the
/// opened source before anything is written. Returns each placed
/// session, in `selected` order.
fn add_native(
    store: &Store,
    source: Option<String>,
    dataset_id: Option<&str>,
    selected: &[String],
    max_bytes: Option<u64>,
    on_event: &mut dyn FnMut(AddEvent<'_>),
) -> Result<Vec<PlacedSession>, DialogError> {
    if let Some(dataset_id) = dataset_id {
        let outcomes = add_native_to_dataset(
            store,
            dataset_id,
            source.as_deref(),
            selected,
            max_bytes,
            on_event,
        )
        .map_err(DialogError::Failed)?;
        return Ok(outcomes
            .into_iter()
            .map(|o| PlacedSession {
                id: o.id,
                outcome: o.outcome,
            })
            .collect());
    }
    let registry = source::driver_registry();
    let (driver, spec) =
        source::resolve_source(&registry, source.as_deref()).map_err(DialogError::Failed)?;
    let opened = driver
        .open_source(&SourceOptions::new(&spec))
        .map_err(|e| DialogError::Failed(format!("{spec}: {e}")))?;

    // Confirm every selected session is present in the opened source
    // before writing anything, so one missing session leaves the
    // store untouched.
    let mut ids: Vec<String> = Vec::with_capacity(selected.len());
    let mut errors = Vec::new();
    for native_id in selected {
        match opened.find_native(native_id) {
            Ok(id) => ids.push(id),
            Err(e) => errors.push(e.to_string()),
        }
    }
    if !errors.is_empty() {
        return Err(DialogError::Failed(errors.join("\n")));
    }

    let sessions = match max_bytes {
        Some(max) => SessionStore::from(store).with_max_session_size(max),
        None => SessionStore::from(store),
    };
    let total = ids.len();
    let mut placed: Vec<PlacedSession> = Vec::with_capacity(total);
    for id in &ids {
        if dialog::interrupted() {
            break;
        }
        on_event(AddEvent::Starting { total });
        let mut session = opened
            .open_native(id)
            .map_err(|e| DialogError::Failed(format!("{id}: {e}")))?;
        let outcome = sessions
            .add(driver.as_ref(), session.as_mut())
            .map_err(|e| DialogError::Failed(format!("{id}: {e}")))?;
        on_event(AddEvent::Added {
            outcome: outcome.outcome,
            id: &outcome.id,
            native_id: id,
            dataset: None,
        });
        placed.push(PlacedSession {
            id: outcome.id,
            outcome: outcome.outcome,
        });
    }
    on_event(AddEvent::Done {
        counts: AddCounts::from_outcomes(placed.iter().map(|p| p.outcome)),
        dataset: None,
    });
    opened
        .close()
        .map_err(|e| DialogError::Failed(format!("{spec}: {e}")))?;
    if placed.len() < total {
        return Err(dialog::partial(
            "Interrupted after",
            placed.len(),
            total,
            "session",
        ));
    }
    Ok(placed)
}

/// The indicator label while a search runs
const FIND_LABEL: &str = "Searching sessions";

/// Matches per corpus when every match is wanted. A search ranks its
/// hits, so a cap this size leaves nothing a reader would scroll to.
const FIND_ALL_LIMIT: usize = 1000;

pub async fn find(args: SessionFindArgs) -> Result<(), CliError> {
    let mut corpora: Vec<Corpus> = args.sources.iter().cloned().map(Corpus::Native).collect();
    if args.stored {
        corpora.push(Corpus::Stored);
    }
    for remote in &args.stored_remotes {
        let store = source::open_stored(Some(remote))
            .with_context(|| format!("gage session find: --stored-remote {remote}"))?;
        corpora.push(Corpus::StoredRemote {
            remote: remote.clone(),
            store: Arc::new(Mutex::new(store)),
        });
    }
    if corpora.is_empty() {
        corpora.push(Corpus::Native(String::new()));
    }
    let store = match args.stored {
        true => Some(Arc::new(Mutex::new(
            Store::open(&gage_store::store_path()).context("gage session find")?,
        ))),
        false => None,
    };
    let mut contexts = Vec::with_capacity(corpora.len());
    for corpus in &corpora {
        let ctx = corpus
            .context(store.as_ref())
            .await
            .with_context(|| format!("gage session find: {}", corpus.describe()))?;
        contexts.push(ctx);
    }
    let fetch = args.limit.fetch_limit().unwrap_or(FIND_ALL_LIMIT);
    let registry = source::driver_registry();

    // One query per corpus, run at once; each is ranked and capped on
    // its own, then the union is ranked and cut. With --since, each
    // search is restricted to the corpus's sessions in the window, and
    // a kind option restricts it to messages of that kind, so the cap
    // counts admitted hits alone; a corpus with no session in the
    // window is not searched.
    let cutoff_ms = args.since.map(since_cutoff_ms);
    let kind_predicates = kind_predicates(args.user, args.assistant, args.tool);
    let mut hits = progress::busy_async(FIND_LABEL, async {
        let mut tasks = JoinSet::new();
        for (order, (corpus, ctx)) in corpora.iter().zip(&contexts).enumerate() {
            let mut predicates = kind_predicates.clone();
            if let Some(ms) = cutoff_ms {
                let sessions = sessions_since(ctx, corpus.since_time(), ms)
                    .await
                    .with_context(|| format!("gage session find: {}", corpus.describe()))?;
                if sessions.is_empty() {
                    continue;
                }
                predicates.push(in_list_predicate("session_id", &sessions));
            }
            let ctx = ctx.clone();
            let sql = hits_sql(&args.query, &predicates, fetch);
            let corpus = corpus.clone();
            tasks.spawn(async move {
                let batches = run_query(&ctx, &sql).await;
                (order, corpus, batches)
            });
        }
        let mut hits: Vec<Hit> = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            let (order, corpus, batches) = joined.context("gage session find")?;
            let batches =
                batches.with_context(|| format!("gage session find: {}", corpus.describe()))?;
            hits.extend(hits_from_batches(&batches, order, &corpus, &registry)?);
        }
        Ok::<Vec<Hit>, CliError>(hits)
    })
    .await?;
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(a.corpus_order.cmp(&b.corpus_order))
    });
    let total = hits.len();
    let show = args.limit.show_count(total);
    hits.truncate(show);
    if total == 0 {
        println!("No matches found");
        return Ok(());
    }
    progress::busy_async(
        FIND_LABEL,
        attach_timestamps(&contexts, &corpora, &mut hits),
    )
    .await?;
    if args.by_date {
        sort_hits_by_date(&mut hits);
    }
    render_hits(&hits, corpora.len() > 1, args.full_id);
    args.limit.print_summary(show, total, "hit");
    Ok(())
}

/// The predicates on a hit's `type` and `subtype` that the kind
/// options select: typed text for --user and --assistant, together
/// or alone, and tool calls and results for --tool. No option leaves
/// the kind unrestricted.
fn kind_predicates(user: bool, assistant: bool, tool: bool) -> Vec<String> {
    if tool {
        return vec![in_list_predicate(
            "subtype",
            &["tool_use".to_string(), "tool_result".to_string()],
        )];
    }
    let mut types = Vec::new();
    if user {
        types.push("user".to_string());
    }
    if assistant {
        types.push("assistant".to_string());
    }
    if types.is_empty() {
        return Vec::new();
    }
    vec![
        in_list_predicate("type", &types),
        in_list_predicate("subtype", &["text".to_string()]),
    ]
}

/// `col IN (..)` over the distinct `values` as literals
fn in_list_predicate(col: &str, values: &[String]) -> String {
    format!(
        "{col} IN ({})",
        unique_literals(values.iter().map(|v| format!("'{}'", sql_str(v))))
    )
}

/// One body of sessions a search covers
#[derive(Clone)]
enum Corpus {
    /// A session source, by its `--native` value; empty is the
    /// default source
    Native(String),
    Stored,
    /// The sessions fetched from a remote, read through a store
    /// opened on that remote's tracking refs
    StoredRemote {
        remote: String,
        store: Arc<Mutex<Store>>,
    },
}

/// The hits of a corpus for `query`, each joined to its session row
/// for the id's display forms, best match first. The search itself is
/// capped at `fetch` inside the function call, where the limit reaches
/// the index. `predicates` on the hit's raw-term columns go inside the
/// same call, ahead of the cap, so the cap counts admitted hits alone.
fn hits_sql(query: &str, predicates: &[String], fetch: usize) -> String {
    let query = sql_str(query);
    let restrict = match predicates.is_empty() {
        true => String::new(),
        false => format!(" WHERE {}", predicates.join(" AND ")),
    };
    format!(
        "SELECT t.session_id, s.id_display, s.id_prefix, t.line, t.type, t.snippet, \
         t.score, s.driver \
         FROM (SELECT * FROM message_text('{query}'){restrict} LIMIT {fetch}) t \
         JOIN session s ON s.id = t.session_id \
         ORDER BY t.score DESC"
    )
}

/// The ids of a corpus's sessions whose `time` is at or after
/// `cutoff_ms`. `time` is what `gage session list --since` filters
/// on: the session file's modification time for a source and the last
/// activity of a stored session.
async fn sessions_since(
    ctx: &SessionContext,
    time: &str,
    cutoff_ms: i64,
) -> anyhow::Result<Vec<String>> {
    let sql = sessions_since_sql(time, cutoff_ms);
    let batches = run_query(ctx, &sql).await?;
    let mut ids = Vec::new();
    for batch in &batches {
        let col = column::<StringArray>(batch, 0);
        ids.extend((0..batch.num_rows()).map(|i| col.value(i).to_string()));
    }
    Ok(ids)
}

fn sessions_since_sql(time: &str, cutoff_ms: i64) -> String {
    format!(
        "SELECT id FROM session WHERE {}",
        since_predicate(time, cutoff_ms)
    )
}

/// The timestamps of the messages behind `hits`, which all belong to
/// one corpus. Each key is a literal list, so the scan opens only the
/// hit sessions and masks to the hit lines; the cross product of the
/// two lists is matched back to hits by `(session_id, line)`.
fn timestamp_sql(hits: &[&Hit]) -> String {
    let ids = unique_literals(
        hits.iter()
            .map(|h| format!("'{}'", h.id.replace('\'', "''"))),
    );
    let lines = unique_literals(hits.iter().map(|h| h.line.to_string()));
    format!(
        "SELECT session_id, line, timestamp FROM message \
         WHERE session_id IN ({ids}) AND line IN ({lines})"
    )
}

impl Corpus {
    /// A context whose session tables and `message_text` hold this
    /// corpus: the source's, or those of `store`.
    async fn context(&self, store: Option<&Arc<Mutex<Store>>>) -> anyhow::Result<SessionContext> {
        match self {
            Corpus::Native(spec) => Ok(ContextBuilder::new(None).build_source(spec)?),
            Corpus::Stored => {
                let store = store.expect("the store is opened when a stored corpus is searched");
                Ok(ContextBuilder::new(Some(Arc::clone(store))).build().await)
            }
            Corpus::StoredRemote { store, .. } => {
                Ok(ContextBuilder::new(Some(Arc::clone(store))).build().await)
            }
        }
    }

    /// The corpus as the Source column names it
    fn label(&self) -> String {
        match self {
            Corpus::Native(spec) if spec.is_empty() => "default".to_string(),
            Corpus::Native(spec) => spec.clone(),
            Corpus::Stored => "stored".to_string(),
            Corpus::StoredRemote { remote, .. } => format!("remote {remote}"),
        }
    }

    /// The corpus as an error names it
    fn describe(&self) -> String {
        match self {
            Corpus::Native(spec) if spec.is_empty() => "searching default source".to_string(),
            Corpus::Native(spec) => format!("searching source {spec}"),
            Corpus::Stored => "searching stored sessions".to_string(),
            Corpus::StoredRemote { remote, .. } => {
                format!("searching sessions fetched from {remote}")
            }
        }
    }

    fn id_kind(&self) -> IdKind {
        match self {
            Corpus::Native(_) => IdKind::Native,
            Corpus::Stored | Corpus::StoredRemote { .. } => IdKind::Gage,
        }
    }

    /// The time `--since` bounds: the session file's modification
    /// time for a source, and the last activity of a stored session
    fn since_time(&self) -> &'static str {
        match self {
            Corpus::Native(_) => "modified",
            Corpus::Stored | Corpus::StoredRemote { .. } => STORED_LAST_ACTIVE,
        }
    }
}

/// The distinct items of `literals`, comma-separated for an `IN` list
fn unique_literals(literals: impl Iterator<Item = String>) -> String {
    let unique: BTreeSet<String> = literals.collect();
    unique.into_iter().collect::<Vec<_>>().join(", ")
}

struct Hit {
    /// Position of the hit's corpus in the search order, the tiebreak
    /// between equal scores
    corpus_order: usize,
    corpus_label: String,
    id_kind: IdKind,
    id: String,
    id_display: String,
    id_prefix: String,
    line: i64,
    type_: String,
    snippet: String,
    score: f32,
    /// The message's timestamp, epoch milliseconds; `None` until
    /// looked up, or when the message has none
    timestamp_ms: Option<i64>,
}

fn hits_from_batches(
    batches: &[RecordBatch],
    corpus_order: usize,
    corpus: &Corpus,
    registry: &DriverRegistry,
) -> anyhow::Result<Vec<Hit>> {
    let mut out = Vec::new();
    for batch in batches {
        let ids = column::<StringArray>(batch, 0);
        let displays = column::<StringArray>(batch, 1);
        let prefixes = column::<StringArray>(batch, 2);
        let lines = column::<Int64Array>(batch, 3);
        let types = column::<StringArray>(batch, 4);
        let snippets = column::<StringArray>(batch, 5);
        let scores = column::<Float32Array>(batch, 6);
        let drivers = column::<StringArray>(batch, 7);
        for i in 0..batch.num_rows() {
            // A stored row names its driver; the id's display form is
            // the driver's, so an unknown driver is an error here as
            // it is in a listing.
            if let Corpus::Stored | Corpus::StoredRemote { .. } = corpus {
                let name = driver_name_of(drivers.value(i));
                registry
                    .for_name(name)
                    .ok_or_else(|| anyhow!("{}: unknown session driver '{name}'", ids.value(i)))?;
            }
            out.push(Hit {
                corpus_order,
                corpus_label: corpus.label(),
                id_kind: corpus.id_kind(),
                id: ids.value(i).to_string(),
                id_display: string_or_empty(displays, i),
                id_prefix: string_or_empty(prefixes, i),
                line: lines.value(i),
                type_: string_or_empty(types, i),
                snippet: snippets.value(i).to_string(),
                score: scores.value(i),
                timestamp_ms: None,
            });
        }
    }
    Ok(out)
}

/// Fill each hit's timestamp from its corpus's message table. The
/// search index carries no timestamp, so the shown hits are looked up
/// after the cut, one query per corpus with hits.
async fn attach_timestamps(
    contexts: &[SessionContext],
    corpora: &[Corpus],
    hits: &mut [Hit],
) -> anyhow::Result<()> {
    for (order, (corpus, ctx)) in corpora.iter().zip(contexts).enumerate() {
        let in_corpus: Vec<&Hit> = hits.iter().filter(|h| h.corpus_order == order).collect();
        if in_corpus.is_empty() {
            continue;
        }
        let sql = timestamp_sql(&in_corpus);
        let batches = run_query(ctx, &sql)
            .await
            .with_context(|| format!("gage session find: {}", corpus.describe()))?;
        let mut times: HashMap<(String, i64), i64> = HashMap::new();
        for batch in &batches {
            let ids = column::<StringArray>(batch, 0);
            let lines = column::<Int64Array>(batch, 1);
            let stamps = column::<TimestampMillisecondArray>(batch, 2);
            for i in 0..batch.num_rows() {
                if stamps.is_valid(i) {
                    times.insert((ids.value(i).to_string(), lines.value(i)), stamps.value(i));
                }
            }
        }
        for hit in hits.iter_mut().filter(|h| h.corpus_order == order) {
            hit.timestamp_ms = times.get(&(hit.id.clone(), hit.line)).copied();
        }
    }
    Ok(())
}

/// Newest first; a hit with no timestamp sorts last. Hits of one
/// time keep their score order.
fn sort_hits_by_date(hits: &mut [Hit]) {
    hits.sort_by(|a, b| match (a.timestamp_ms, b.timestamp_ms) {
        (Some(x), Some(y)) => y.cmp(&x),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    });
}

/// The hits as a table: the source when more than one was searched,
/// the message as `<session>:<line>`, the target `gage session view`
/// opens, the message type, the message's age, and the snippet with
/// its matches emphasized.
fn render_hits(hits: &[Hit], show_source: bool, full_id: bool) {
    let mut header = Vec::new();
    if show_source {
        header.push("Source");
    }
    header.extend(["Message", "Type", "Date", "Snippet"]);
    let message_col = usize::from(show_source);
    let type_col = message_col + 1;
    let date_col = type_col + 1;
    let snippet_col = header.len() - 1;
    let rows = hits.iter().map(|h| {
        let shown = if full_id { &h.id } else { &h.id_display };
        let mut cells = Vec::new();
        if show_source {
            cells.push(h.corpus_label.clone());
        }
        cells.extend([
            styled_target(shown, &h.id_prefix, h.id_kind, &format!(":{}", h.line)),
            h.type_.clone(),
            h.timestamp_ms.map(format_elapsed_ms).unwrap_or_default(),
            emphasize_matches(&h.snippet),
        ]);
        cells
    });
    let header: Vec<String> = header.into_iter().map(String::from).collect();
    let mut table = Table::from_iter(std::iter::once(header).chain(rows));
    table
        .with(Style::rounded())
        .modify(Rows::first(), style::tty(Color::FG_BRIGHT_YELLOW))
        .modify(
            Columns::new(type_col..date_col + 1).not(Rows::first()),
            style::dim(),
        );
    // The message cell is the target a reader acts on; it is never cut
    style::truncate_to(
        &mut table,
        style::stdout_width(),
        style::IdAwarePriority::new(true)
            .id_column(message_col)
            .weight(snippet_col, 3),
    );
    println!("{table}");
}

/// The snippet on one line, each guillemet-marked match shown in the
/// match color when the output is a terminal.
fn emphasize_matches(snippet: &str) -> String {
    let flat = snippet.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::with_capacity(flat.len());
    let mut rest = flat.as_str();
    while let Some(start) = rest.find('«') {
        out.push_str(&rest[..start]);
        let after = &rest[start + '«'.len_utf8()..];
        match after.find('»') {
            Some(end) => {
                out.push_str(&console::style(&after[..end]).yellow().bold().to_string());
                rest = &after[end + '»'.len_utf8()..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// `gage session delete --stored`: remove stored sessions. Each
/// dataset and share that holds any of them is edited once to unlink
/// them, then each session is marked removed. The native sessions in
/// their sources are not touched.
fn delete_stored(args: SessionDeleteArgs) -> Result<(), CliError> {
    if args.empty {
        return Err(CliError::message(
            "gage session delete: --empty applies to native sessions, not with --stored",
        ));
    }
    if args.ids.is_empty() {
        return Err(CliError::message(
            "gage session delete: provide session IDs\n\n\
            Use 'gage session list --stored' to show sessions",
        ));
    }
    let store = Store::open(&gage_store::store_path()).context("gage session delete")?;
    let sessions = SessionStore::from(&store);

    // Resolve every argument before writing anything, so one bad
    // argument leaves the store untouched
    let mut records: Vec<SessionRecord> = Vec::with_capacity(args.ids.len());
    let mut errors = 0;
    for prefix in &args.ids {
        match sessions.get(prefix) {
            Ok(record) => {
                if !records.iter().any(|r| r.id == record.id) {
                    records.push(record);
                }
            }
            Err(e) => {
                eprintln!("gage session delete: {e}");
                errors += 1;
            }
        }
    }
    if errors > 0 {
        return Err(CliError::exit(1));
    }

    dialog::run("Delete stored sessions", || {
        let lines: Vec<SessionLine> = records.iter().map(SessionLine::from).collect();
        preview_sessions(&lines, IdKind::Gage, None)?;
        cli::log::remark("Native sessions in their sources are not affected")?;
        dialog::confirm_irreversible(args.yes)?;

        let ids: Vec<String> = records.iter().map(|r| r.id.clone()).collect();
        let outcome = sessions
            .remove(&ids)
            .map_err(|e| DialogError::Failed(e.to_string()))?;
        if !outcome.datasets.is_empty() {
            dialog::step_list(
                "Datasets",
                outcome.datasets.iter().map(|m| {
                    format!(
                        "{} ({} removed)",
                        short_uuid(&m.dataset_id),
                        count(m.session_ids.len(), "session")
                    )
                }),
            )?;
        }
        if !outcome.shares.is_empty() {
            dialog::step_list(
                "Shares",
                outcome.shares.iter().map(|m| {
                    format!(
                        "{} ({} removed)",
                        short_uuid(&m.share_id),
                        count(m.session_ids.len(), "session")
                    )
                }),
            )?;
        }
        Ok(format!("Deleted {}", count(outcome.sessions.len(), "session")).into())
    })
}

pub async fn delete(
    source: Option<String>,
    stored: bool,
    args: SessionDeleteArgs,
) -> Result<(), CliError> {
    if stored {
        if source.is_some() {
            return Err(CliError::message(
                "gage session delete: --native does not apply with --stored; sessions are \
                 deleted from the store",
            ));
        }
        return delete_stored(args);
    }
    if args.ids.is_empty() && !args.empty {
        return Err(CliError::message(
            "gage session delete: provide session IDs or --empty\n\n\
            Use 'gage session list' to show sessions",
        ));
    }

    let registry = source::driver_registry();
    let (driver, spec) = source::resolve_source(&registry, source.as_deref())
        .map_err(|e| anyhow!("gage session delete: {e}"))?;
    let source = driver
        .open_source(&SourceOptions::new(&spec))
        .with_context(|| format!("gage session delete: {spec}"))?;
    let outcome = dialog::run_async("Delete sessions", || {
        delete_dialog(&args, source.as_ref(), &spec)
    })
    .await;
    source
        .close()
        .with_context(|| format!("gage session delete: {spec}"))?;
    outcome
}

async fn delete_dialog(
    args: &SessionDeleteArgs,
    source: &dyn Source,
    spec: &str,
) -> Result<DialogResult, DialogError> {
    // The empty-session and id-resolution queries run against the
    // source's `session` table; the source handle stays only for the
    // driver deletes below.
    let ctx = ContextBuilder::new(None)
        .build_source(spec)
        .map_err(|e| DialogError::Other(anyhow!("{spec}: {e}")))?;

    let targets = if args.empty {
        progress::busy_async(
            "Looking for empty sessions",
            delete_targets(&ctx, "SELECT id, title FROM session WHERE is_empty IS TRUE"),
        )
        .await
        .map_err(|e| DialogError::Other(e.into()))?
    } else {
        let ids = progress::busy(RESOLVE_LABEL, || {
            find_delete_ids(&args.ids, |prefix| source.find_native(prefix))
        })?;
        let in_list = ids
            .iter()
            .map(|id| format!("'{}'", id.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!("SELECT id, title FROM session WHERE id IN ({in_list})");
        progress::busy_async(RESOLVE_LABEL, delete_targets(&ctx, &sql))
            .await
            .map_err(|e| DialogError::Other(e.into()))?
    };
    if targets.is_empty() {
        return Ok("Nothing to delete".into());
    }

    let total = targets.len();
    preview_sessions(&targets, IdKind::Native, None)?;

    dialog::confirm_irreversible(args.yes)?;

    let mut deleted = 0;
    for t in &targets {
        match source.delete_native(&t.id) {
            Ok(_) => deleted += 1,
            Err(e) => cli::log::warning(format!("{}: {e}", short_uuid(&t.id)))?,
        }
    }
    if deleted < total {
        return Err(dialog::partial("Deleted", deleted, total, "session"));
    }
    Ok(format!("Deleted {}", count(deleted, "session")).into())
}

/// The indicator label while a delete resolves its session arguments
const RESOLVE_LABEL: &str = "Resolving sessions";

pub fn move_(source: Option<String>, stored: bool, args: SessionMoveArgs) -> Result<(), CliError> {
    if stored {
        return Err(CliError::message(
            "gage session move: --stored does not apply; sessions are moved within a source",
        ));
    }
    let registry = source::driver_registry();
    let (driver, spec) = source::resolve_source(&registry, source.as_deref())
        .map_err(|e| anyhow!("gage session move: {e}"))?;
    let source = driver
        .open_source(&SourceOptions::new(&spec))
        .with_context(|| format!("gage session move: {spec}"))?;
    let outcome = dialog::run("Move session", || move_dialog(&args, source.as_ref()));
    source
        .close()
        .with_context(|| format!("gage session move: {spec}"))?;
    outcome
}

fn move_dialog(args: &SessionMoveArgs, source: &dyn Source) -> Result<DialogResult, DialogError> {
    let id = source
        .find_native(&args.session)
        .map_err(|e| DialogError::Failed(format!("{}: {e}", args.session)))?;
    let dir = fs::canonicalize(&args.dir)
        .map_err(|e| DialogError::Failed(format!("{}: {e}", args.dir.display())))?;
    if !args.force {
        match source.is_session_live(&id) {
            Ok(false) => {}
            Ok(true) => {
                return Err(DialogError::Failed(format!(
                    "Session {} is active. Close the session and run this command again.",
                    short_uuid(&id)
                )));
            }
            Err(SessionLiveError::Unknown(why)) => {
                cli::log::warning(format!("Cannot tell whether session is open: {why}"))?;
                return Err(DialogError::Failed(
                    "Confirm the session is not open and use --force to move it".to_string(),
                ));
            }
            Err(SessionLiveError::Driver(e)) => return Err(DialogError::Other(e.into())),
        }
    }

    cli::log::remark(format!("Session: {}", short_uuid(&id)))?;
    cli::log::remark(format!("To: {}", dir.display()))?;
    dialog::confirm(args.yes, false)?;

    source
        .move_native(&id, &dir)
        .map_err(|e| DialogError::Failed(e.to_string()))?;
    Ok(format!("Moved session {} to {}", short_uuid(&id), dir.display()).into())
}

/// Resolve every prefix before anything is deleted, so one bad
/// argument leaves the source untouched. The prefixes that match no
/// session fail the dialog as one list; any other lookup error is
/// reported on its own line first.
fn find_delete_ids(
    prefixes: &[String],
    find: impl Fn(&str) -> Result<String, NativeLookupError>,
) -> Result<Vec<String>, DialogError> {
    let mut ids: Vec<String> = Vec::with_capacity(prefixes.len());
    let mut missing: Vec<&str> = Vec::new();
    let mut errors = 0;
    for prefix in prefixes {
        match find(prefix) {
            Ok(id) => ids.push(id),
            Err(NativeLookupError::NoMatch(_)) => missing.push(prefix),
            Err(e) => {
                cli::log::error(format!("{prefix}: {e}"))?;
                errors += 1;
            }
        }
    }
    if !missing.is_empty() {
        return Err(DialogError::Failed(format!(
            "No sessions match: {}",
            missing.join(", ")
        )));
    }
    if errors > 0 {
        return Err(DialogError::Failed("Unknown sessions".to_string()));
    }
    Ok(ids)
}

/// Run `sql`, which selects `id` and `title`, as the delete targets
async fn delete_targets(
    ctx: &SessionContext,
    sql: &str,
) -> datafusion::error::Result<Vec<SessionLine>> {
    Ok(delete_lines(&run_query(ctx, sql).await?))
}

/// The sessions in `batches`, whose columns are `id` and `title`; a
/// null title is absent
fn delete_lines(batches: &[RecordBatch]) -> Vec<SessionLine> {
    let mut lines = Vec::new();
    for batch in batches {
        let ids = column::<StringArray>(batch, 0);
        let titles = column::<StringArray>(batch, 1);
        for i in 0..batch.num_rows() {
            lines.push(SessionLine {
                id: ids.value(i).to_string(),
                title: (!titles.is_null(i)).then(|| titles.value(i).to_string()),
            });
        }
    }
    lines
}

pub async fn view(
    source: Option<String>,
    stored: bool,
    stored_remote: Option<String>,
    args: SessionViewArgs,
) -> Result<(), CliError> {
    let command = "gage session view";
    let (prefix, line, options) =
        view_target(command, "gage query", args.session.as_deref(), &args.view)?;
    // No session arg: the view opens with its session picker dialog.
    let limits = PickerLimits {
        project: args.project.as_deref(),
        dataset: args.dataset.as_deref(),
    };
    if limits.dataset.is_some() {
        if source.is_some() {
            return Err(CliError::message(format!(
                "{command}: --native does not apply with --dataset; a dataset holds stored sessions"
            )));
        }
        if stored {
            eprintln!("warning: --stored is redundant with --dataset");
        }
    }
    let result = if stored || stored_remote.is_some() || limits.dataset.is_some() {
        view_stored(stored_remote.as_deref(), prefix, limits, line, options).await
    } else {
        view_native(source.as_deref(), prefix, limits.project, line, options).await
    };
    result.map_err(|e| anyhow!("{command}: {e}").into())
}

/// View a pending publish session, for `gage publish view`. A prefix
/// resolves against the pending publishes alone, and the picker lists
/// them alone.
pub async fn view_pending(session: Option<&str>, view: &ViewOptionArgs) -> Result<(), CliError> {
    let command = "gage publish view";
    let (prefix, line, options) = view_target(command, "gage publish query", session, view)?;
    let result = async {
        let (backend, id) = progress::busy_async(OPEN_LABEL, async {
            let store = Store::open(&gage_store::store_path())?;
            let staging = Staging::from(&store);
            let id = match prefix {
                Some(prefix) => Some(staging.get(prefix)?.id),
                None => None,
            };
            let sessions = staging.external()?;
            let backend = Backend::pending(Arc::new(Mutex::new(store)), sessions).await;
            Ok::<_, Box<dyn Error>>((backend, id))
        })
        .await?;
        session_view::run(backend, id.as_deref(), line, options).await
    }
    .await;
    result.map_err(|e: Box<dyn Error>| anyhow!("{command}: {e}").into())
}

/// What a view command opens: the session prefix, the first line of
/// its `:LINES` suffix, and the parsed view options. Fails when
/// standard output is not a terminal, naming `query_command` as the
/// way to read the same sessions.
fn view_target<'a>(
    command: &str,
    query_command: &str,
    session: Option<&'a str>,
    view: &ViewOptionArgs,
) -> Result<(Option<&'a str>, Option<u32>, ViewOptions), CliError> {
    if !io::stdout().is_terminal() {
        return Err(CliError::message(format!(
            "{command}: standard output is not a terminal; read sessions with {query_command} \
             (tables session, message, tool_use)"
        )));
    }
    let options = ViewOptions::parse(view.options.as_deref().unwrap_or_default())
        .map_err(|e| anyhow!("{command}: {e}"))?;
    let (prefix, line) = match session {
        Some(arg) => {
            let (prefix, line) = split_view_target(arg).map_err(|e| anyhow!("{command}: {e}"))?;
            (Some(prefix), line)
        }
        None => (None, None),
    };
    Ok((prefix, line, options))
}

/// Split a view target into its session prefix and the first line of
/// its `:LINES` suffix, when it has one.
fn split_view_target(arg: &str) -> Result<(&str, Option<u32>), Box<dyn Error>> {
    let Some((prefix, lines)) = arg.split_once(':') else {
        return Ok((arg, None));
    };
    let selection: LineSelection = lines.parse()?;
    let (first, _) = selection
        .ranges()
        .first()
        .copied()
        .expect("a parsed line selection should hold at least one range");
    let first = u32::try_from(first).map_err(|e| format!("line {first} is out of range: {e}"))?;
    Ok((prefix, Some(first)))
}

/// The backend with its picker limited to the projects the
/// `--project` value names, or as given without one. The value
/// resolves against the projects of the backend's sessions the way a
/// listing's does, and a value naming no recorded project is an error.
async fn limit_to_project(
    backend: Backend,
    project: Option<&str>,
) -> Result<Backend, Box<dyn Error>> {
    let Some(value) = project else {
        return Ok(backend);
    };
    let slugs = resolve_project_in(backend.context(), value).await?;
    Ok(backend.with_projects(slugs))
}

/// What limits the sessions a view's picker lists: the `--project`
/// and `--dataset` values, each as given.
#[derive(Clone, Copy)]
struct PickerLimits<'a> {
    project: Option<&'a str>,
    dataset: Option<&'a str>,
}

/// The backend over `store` with its picker limited by `limits`. A
/// `--dataset` value naming no dataset is an error, as is a
/// `--project` value naming no recorded project.
async fn limited_stored(store: Store, limits: PickerLimits<'_>) -> Result<Backend, Box<dyn Error>> {
    let dataset = match limits.dataset {
        Some(prefix) => {
            let dataset = DatasetStore::from(&store)
                .get(prefix)
                .map_err(|e| format!("--dataset {prefix}: {e}"))?;
            Some(dataset.id)
        }
        None => None,
    };
    let mut backend = Backend::stored(store).await;
    if let Some(id) = dataset {
        backend = backend.with_dataset(id);
    }
    limit_to_project(backend, limits.project).await
}

/// View a session of the store, or with `remote` a session fetched
/// from that remote. `limits` limits the picker's sessions.
async fn view_stored(
    remote: Option<&str>,
    prefix: Option<&str>,
    limits: PickerLimits<'_>,
    line: Option<u32>,
    options: ViewOptions,
) -> Result<(), Box<dyn Error>> {
    let (backend, id) = progress::busy_async(OPEN_LABEL, async {
        let store = source::open_stored(remote)?;
        let id = match prefix {
            Some(prefix) => Some(SessionStore::from(&store).get(prefix)?.id),
            None => None,
        };
        let backend = limited_stored(store, limits).await?;
        Ok::<_, Box<dyn Error>>((backend, id))
    })
    .await?;
    session_view::run(backend, id.as_deref(), line, options).await
}

/// View a session of a native source. `project` limits the picker's
/// sessions.
async fn view_native(
    source: Option<&str>,
    prefix: Option<&str>,
    project: Option<&str>,
    line: Option<u32>,
    options: ViewOptions,
) -> Result<(), Box<dyn Error>> {
    let registry = source::driver_registry();
    let (driver, spec) = source::resolve_source(&registry, source)?;
    let (backend, id) = progress::busy_async(OPEN_LABEL, async {
        let opened = driver.open_source(&SourceOptions::new(&spec))?;
        let id = match prefix {
            Some(prefix) => Some(opened.find_native(prefix)?),
            None => {
                // The picker's first page is prepared here, while the
                // indicator still has the terminal; the TUI takes it
                // next.
                opened.warm_summaries(picker_page_size())?;
                None
            }
        };
        opened.close()?;
        let backend = limit_to_project(Backend::native(&spec).open().await?, project).await?;
        Ok::<_, Box<dyn Error>>((backend, id))
    })
    .await?;
    session_view::run(backend, id.as_deref(), line, options).await
}

/// The indicator label while a view opens its sessions
const OPEN_LABEL: &str = "Opening sessions";

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use clap::Parser;
    use gage_core::uuid::new_uuid;
    use gage_session::SourceOptions;
    use gage_store::{PublishAttrs, SessionAttrsRecord, SessionDirLayout, ShareAttrs};

    use crate::{Cli, Command};

    use super::*;

    fn list_args(argv: &[&str]) -> SessionListArgs {
        let cli = Cli::try_parse_from([&["gage", "session", "list"], argv].concat()).unwrap();
        let Command::Session {
            command: SessionCommand::List(args),
            ..
        } = cli.command
        else {
            panic!("not a session list command");
        };
        args
    }

    /// Store a published copy of stored session `original_id` and
    /// return its id.
    fn add_published(store: &Store, root: &Path, original_id: &str) -> String {
        let sessions = SessionStore::from(store);
        let original = sessions.get(original_id).unwrap();
        let id = new_uuid();
        let dir = root.join(&id);
        let layout = SessionDirLayout::new(&dir);
        fs::create_dir_all(layout.files_dir()).unwrap();
        let attrs = SessionAttrsRecord {
            origin: format!("session:{}@{}", original.id, original.commit_sha),
            summary_version: None,
            publish: Some(PublishAttrs { filters: vec![] }),
            ..original.attrs
        };
        fs::write(layout.attrs_file(), serde_json::to_vec(&attrs).unwrap()).unwrap();
        fs::write(layout.changes_file(), "[]\n").unwrap();
        fs::write(layout.files_dir().join("session.jsonl"), "{}\n").unwrap();
        sessions.create_from_dir(&dir).unwrap();
        id
    }

    /// `session add --share` excludes `--dataset`. A share that names
    /// no filter is opened, and one that names filters is refused
    /// with the filters it requires.
    #[test]
    fn add_share_option_excludes_dataset_and_refuses_a_filtered_share() {
        let add = |argv: &[&str]| {
            Cli::try_parse_from([&["gage", "session", "add", "abc"], argv].concat())
        };
        assert!(add(&["--share", "work"]).is_ok());
        assert!(add(&["--share", "work", "--dataset", "d"]).is_err());

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &tmp.path().join("cache")).unwrap();
        let shares = ShareStore::from(&store);
        let open = shares.create(&ShareAttrs::default(), &[]).unwrap();
        let filtered = shares
            .create(
                &ShareAttrs {
                    description: None,
                    filters: vec!["gitleaks".into()],
                },
                &[],
            )
            .unwrap();
        let Ok(share) = open_share(&store, &open) else {
            panic!("a share with no filters was refused");
        };
        assert_eq!(share.id, open);
        let Err(DialogError::Failed(message)) = open_share(&store, &filtered) else {
            panic!("a filtered share was opened");
        };
        assert!(
            message.ends_with("share requires filters gitleaks; publish sessions to add them"),
            "{message}"
        );
    }

    /// A share listing holds the share's members and no other stored
    /// session, and the limit and the total apply to the members.
    #[tokio::test]
    async fn share_listing_filters_to_members_before_paging() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &tmp.path().join("cache")).unwrap();
        let claude_root = tmp.path().join("claude");
        let native_ids = [
            "11111111-2222-3333-4444-555555555555",
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
        ];
        for id in native_ids {
            add_stored(&store, &claude_root, "-w-proj", id);
        }
        let originals: Vec<String> = SessionStore::from(&store)
            .iter()
            .unwrap()
            .map(|record| record.unwrap().id)
            .collect();
        let published_root = tmp.path().join("published");
        let mut members: Vec<String> = originals
            .iter()
            .map(|id| add_published(&store, &published_root, id))
            .collect();
        let share_id = ShareStore::from(&store)
            .create(&ShareAttrs::default(), &members)
            .unwrap();
        let ctx = ContextBuilder::new(Some(Arc::new(Mutex::new(store))))
            .build()
            .await;

        let (rows, total) = share_sessions(&ctx, &list_args(&["--share", &share_id]), &share_id)
            .await
            .unwrap();
        let mut listed: Vec<String> = rows.into_iter().map(|row| row.id).collect();
        listed.sort();
        members.sort();
        assert_eq!(listed, members);
        assert_eq!(total, 2);

        let limited = list_args(&["--share", &share_id, "--limit", "1"]);
        let (rows, total) = share_sessions(&ctx, &limited, &share_id).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(members.contains(&rows[0].id));
        assert_eq!(total, 2);
    }

    /// `--share` takes no short form and excludes `--dataset`.
    #[test]
    fn share_option_conflicts_with_dataset() {
        assert_eq!(
            list_args(&["--share", "work"]).share.as_deref(),
            Some("work")
        );
        let parsed = Cli::try_parse_from([
            "gage",
            "session",
            "list",
            "--share",
            "work",
            "--dataset",
            "7zzz",
        ]);
        let Err(err) = parsed else {
            panic!("--share parsed with --dataset");
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    /// `--stored-remote` names one remote on the session commands and
    /// is given before or after the subcommand. It excludes `--native`
    /// and `--stored`. `find` takes it once per remote and beside the
    /// other two.
    #[test]
    fn stored_remote_scopes_the_session_commands() {
        let remote = |argv: &[&str]| {
            let cli = Cli::try_parse_from([&["gage", "session"], argv].concat()).unwrap();
            let Command::Session { stored_remote, .. } = cli.command else {
                panic!("expected a session command");
            };
            stored_remote
        };
        assert_eq!(remote(&["-R", "acme", "list"]).as_deref(), Some("acme"));
        assert_eq!(
            remote(&["view", "--stored-remote", "acme"]).as_deref(),
            Some("acme")
        );
        assert_eq!(remote(&["list"]), None);
        for argv in [
            vec!["list", "-R", "acme", "--stored"],
            vec!["list", "-R", "acme", "--native", "claude:"],
        ] {
            let parsed = Cli::try_parse_from([&["gage", "session"], &argv[..]].concat());
            let Err(err) = parsed else {
                panic!("{argv:?} parsed");
            };
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }

        let cli = Cli::try_parse_from([
            "gage", "session", "find", "quokka", "-R", "acme", "-R", "other", "--stored",
            "--native", "claude:",
        ])
        .unwrap();
        let Command::Session {
            command: SessionCommand::Find(args),
            ..
        } = cli.command
        else {
            panic!("expected session find");
        };
        assert_eq!(args.stored_remotes, ["acme", "other"]);
        assert!(args.stored);
        assert_eq!(args.sources, ["claude:"]);
    }

    /// Write a one-message Claude session `id` under `project` in
    /// `claude_root` and add it to `store`.
    fn add_stored(store: &Store, claude_root: &Path, project: &str, id: &str) {
        add_stored_at(store, claude_root, project, id, "2025-01-01T00:00:00Z");
    }

    /// As `add_stored`, with the message sent at `timestamp`.
    fn add_stored_at(store: &Store, claude_root: &Path, project: &str, id: &str, timestamp: &str) {
        let project_dir = claude_root.join("projects").join(project);
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(
            project_dir.join(format!("{id}.jsonl")),
            format!(
                r#"{{"type":"user","uuid":"u1","timestamp":"{timestamp}","message":{{"role":"user","content":"hello"}}}}"#
            ) + "\n",
        )
        .unwrap();
        let spec = format!("claude:{}", claude_root.display());
        let registry = DriverRegistry::builtin();
        let driver = registry.resolve_source(&spec).unwrap().0;
        let source = driver
            .open_source(SourceOptions::new(&spec).cache_root(claude_root.join("cache")))
            .unwrap();
        let mut native = source.open_native(id).unwrap();
        SessionStore::from(store)
            .add(driver.as_ref(), native.as_mut())
            .unwrap();
    }

    /// A stored listing's `--project` resolves against the store's own
    /// projects the way every session filter does: a slug as given, or
    /// the slug with its leading dash left off. A value naming no
    /// stored project is an error, and no value is no predicate.
    #[tokio::test]
    async fn stored_listing_resolves_project_against_the_store() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &tmp.path().join("cache")).unwrap();
        let claude_root = tmp.path().join("claude");
        add_stored(
            &store,
            &claude_root,
            "-w-proj",
            "11111111-2222-3333-4444-555555555555",
        );
        add_stored(
            &store,
            &claude_root,
            "-w-other",
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
        );
        let ctx = ContextBuilder::new(Some(Arc::new(Mutex::new(store))))
            .build()
            .await;
        let predicates = |value| project_predicates(&ctx, value);
        assert_eq!(
            predicates(Some("-w-proj")).await.unwrap(),
            ["project = '-w-proj'"]
        );
        assert_eq!(
            predicates(Some("w-proj")).await.unwrap(),
            ["project = '-w-proj'"]
        );
        assert!(predicates(None).await.unwrap().is_empty());
        let err = predicates(Some("nope")).await.unwrap_err().to_string();
        assert!(err.contains("no sessions for project 'nope'"), "{err}");
    }

    /// A stored listing orders sessions by their last activity, most
    /// recent first, and shows that time. The session stored last has
    /// the oldest last entry and comes last, where the order of the
    /// store's writes would put it first.
    #[tokio::test]
    async fn stored_listing_orders_by_and_shows_last_activity() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &tmp.path().join("cache")).unwrap();
        let claude_root = tmp.path().join("claude");
        let sessions = [
            (
                "22222222-2222-3333-4444-555555555555",
                "2025-02-01T00:00:00Z",
            ),
            (
                "33333333-2222-3333-4444-555555555555",
                "2025-03-01T00:00:00Z",
            ),
            (
                "11111111-2222-3333-4444-555555555555",
                "2025-01-01T00:00:00Z",
            ),
        ];
        for (id, timestamp) in sessions {
            add_stored_at(&store, &claude_root, "-w-proj", id, timestamp);
        }
        let ctx = ContextBuilder::new(Some(Arc::new(Mutex::new(store))))
            .build()
            .await;

        let (rows, total) = query_sessions(&ctx, &list_args(&[]), Listing::Stored, "session", &[])
            .await
            .unwrap();

        assert_eq!(total, 3);
        let times: Vec<Option<i64>> = rows.iter().map(|r| r.time_ms).collect();
        // 2025-03-01, 2025-02-01, and 2025-01-01 at 00:00 UTC
        assert_eq!(
            times,
            [
                Some(1_740_787_200_000),
                Some(1_738_368_000_000),
                Some(1_735_689_600_000)
            ]
        );
    }

    /// One placed native session names its stored id and its outcome;
    /// a dataset add names the dataset; more than one keeps the
    /// closing line. The color flag is process-wide, so the id's
    /// styling is stripped rather than disabled.
    #[test]
    fn add_outro_names_the_one_session_id_and_outcome() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &tmp.path().join("cache")).unwrap();
        let placed = |outcome| PlacedSession {
            id: "01k2h4t9aaaabbbbccccddddee".to_string(),
            outcome,
        };
        let dataset = Some("7zzzzzzzzzzzzzzzzzzzzzzzzz");
        let outro = |placed: &[PlacedSession], dataset, done| {
            console::strip_ansi_codes(&add_outro(&store, placed, dataset, done)).into_owned()
        };
        assert_eq!(
            outro(&[placed(SessionOutcome::Added)], None, "Added 1 session"),
            "Added session 01k2h4t9 to the store"
        );
        assert_eq!(
            outro(
                &[placed(SessionOutcome::Updated)],
                None,
                "Updated 1 session"
            ),
            "Updated session 01k2h4t9 in the store"
        );
        assert_eq!(
            outro(
                &[placed(SessionOutcome::Unchanged)],
                None,
                "1 session unchanged"
            ),
            "Session 01k2h4t9 is unchanged in the store"
        );
        assert_eq!(
            outro(
                &[placed(SessionOutcome::Older)],
                None,
                "1 session older than stored"
            ),
            "Kept stored session 01k2h4t9 in the store (native is older)"
        );
        assert_eq!(
            outro(
                &[placed(SessionOutcome::Added)],
                dataset,
                "Added 1 session to dataset 7zzzzzzz"
            ),
            "Added session 01k2h4t9 to dataset 7zzzzzzz"
        );
        assert_eq!(
            outro(
                &[placed(SessionOutcome::Unchanged)],
                dataset,
                "1 session unchanged in dataset 7zzzzzzz"
            ),
            "Session 01k2h4t9 is unchanged in dataset 7zzzzzzz"
        );
        let two = [
            placed(SessionOutcome::Added),
            PlacedSession {
                id: "01k2h4t9ffffbbbbccccddddee".to_string(),
                outcome: SessionOutcome::Updated,
            },
        ];
        assert_eq!(
            outro(&two, None, "Added 1 session, updated 1"),
            "Added 1 session, updated 1"
        );
    }

    /// Prefixes that match no session fail as one list; a full set
    /// of matches resolves in argument order.
    /// `--since` and the kind options restrict the search inside the
    /// function call, ahead of its `LIMIT`, so the cap counts admitted
    /// hits alone; the values are literals and the window is the
    /// listing's column.
    #[test]
    fn find_sql_restricts_the_search_ahead_of_its_cap() {
        let ids = ["b".to_string(), "a'".to_string(), "b".to_string()];
        let predicates = [
            in_list_predicate("session_id", &ids),
            in_list_predicate("type", &["user".to_string()]),
        ];
        let restricted = hits_sql("q", &predicates, 5);
        assert!(
            restricted.contains(
                "FROM (SELECT * FROM message_text('q') \
                 WHERE session_id IN ('a''', 'b') AND type IN ('user') LIMIT 5) t"
            ),
            "{restricted}"
        );
        assert!(hits_sql("q", &[], 5).contains("FROM (SELECT * FROM message_text('q') LIMIT 5) t"));
        assert_eq!(
            sessions_since_sql("modified", 1_000),
            "SELECT id FROM session WHERE modified >= to_timestamp_millis(1000)"
        );
        assert_eq!(
            sessions_since_sql(STORED_LAST_ACTIVE, 1_000),
            "SELECT id FROM session WHERE coalesce(to_timestamp_millis(\
             CAST(json_extract(summary, '$.last_timestamp_ms') AS BIGINT)), modified) \
             >= to_timestamp_millis(1000)"
        );
    }

    /// `--since` bounds a stored or dataset listing by a session's
    /// last activity and a native listing by its file's modification
    /// time.
    #[test]
    fn list_since_bounds_stored_sessions_by_last_activity() {
        let args = list_args(&["--since", "7d"]);
        let native = build_where_clause(&args, Listing::Native, &[]);
        assert!(
            native.starts_with(" WHERE modified >= to_timestamp_millis("),
            "{native}"
        );
        for listing in [Listing::Stored, Listing::Dataset] {
            let stored = build_where_clause(&args, listing, &[]);
            assert!(
                stored.starts_with(&format!(
                    " WHERE {STORED_LAST_ACTIVE} >= to_timestamp_millis("
                )),
                "{stored}"
            );
        }
    }

    /// --user and --assistant select typed text of either or both
    /// parties; --tool selects tool calls and results; no option
    /// leaves the kind unrestricted.
    #[test]
    fn kind_options_select_type_and_subtype() {
        let kinds = kind_predicates;
        assert_eq!(kinds(false, false, false), Vec::<String>::new());
        assert_eq!(
            kinds(true, false, false),
            ["type IN ('user')", "subtype IN ('text')"]
        );
        assert_eq!(
            kinds(false, true, false),
            ["type IN ('assistant')", "subtype IN ('text')"]
        );
        assert_eq!(
            kinds(true, true, false),
            ["type IN ('assistant', 'user')", "subtype IN ('text')"]
        );
        assert_eq!(
            kinds(false, false, true),
            ["subtype IN ('tool_result', 'tool_use')"]
        );
    }

    #[test]
    fn find_delete_ids_lists_every_unmatched_prefix_in_one_failure() {
        let find = |prefix: &str| match prefix {
            "a" => Ok("a-full".to_string()),
            "b" => Ok("b-full".to_string()),
            other => Err(NativeLookupError::NoMatch(other.to_string())),
        };
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let Ok(ids) = find_delete_ids(&args(&["a", "b"]), find) else {
            panic!("matched prefixes should resolve");
        };
        assert_eq!(ids, ["a-full", "b-full"]);
        let Err(DialogError::Failed(msg)) = find_delete_ids(&args(&["832", "a", "579"]), find)
        else {
            panic!("unmatched prefixes should fail the dialog");
        };
        assert_eq!(msg, "No sessions match: 832, 579");
    }

    /// A delete target carries the row's id and title; a null title
    /// is absent.
    #[test]
    fn delete_lines_read_id_and_optional_title() {
        let batch = RecordBatch::try_from_iter(vec![
            (
                "id",
                Arc::new(StringArray::from(vec!["a1", "b2"])) as Arc<dyn Array>,
            ),
            (
                "title",
                Arc::new(StringArray::from(vec![Some("Fix the duck"), None])),
            ),
        ])
        .unwrap();
        let lines = delete_lines(&[batch]);
        assert_eq!(
            lines
                .iter()
                .map(|l| (l.id.as_str(), l.title.as_deref()))
                .collect::<Vec<_>>(),
            [("a1", Some("Fix the duck")), ("b2", None)]
        );
    }

    fn hit(line: i64, score: f32, timestamp_ms: Option<i64>) -> Hit {
        Hit {
            corpus_order: 0,
            corpus_label: String::new(),
            id_kind: IdKind::Native,
            id: String::new(),
            id_display: String::new(),
            id_prefix: String::new(),
            line,
            type_: String::new(),
            snippet: String::new(),
            score,
            timestamp_ms,
        }
    }

    /// `--by-date` orders the hits newest first, keeps the score
    /// order among hits of one time, and puts hits without a
    /// timestamp last.
    #[test]
    fn by_date_sorts_newest_first_and_undated_last() {
        let mut hits = vec![
            hit(1, 0.9, None),
            hit(2, 0.8, Some(100)),
            hit(3, 0.7, Some(300)),
            hit(4, 0.6, Some(300)),
            hit(5, 0.5, Some(200)),
        ];
        sort_hits_by_date(&mut hits);
        let lines: Vec<i64> = hits.iter().map(|h| h.line).collect();
        assert_eq!(lines, [3, 4, 5, 2, 1]);
    }

    /// `--tag` is accepted with exactly one positional session and
    /// no filter flags.
    #[test]
    fn tag_requires_one_positional_session() {
        fn args(sessions: &[&str], filter: SessionFilterArgs) -> SessionAddArgs {
            SessionAddArgs {
                sessions: sessions.iter().map(|s| s.to_string()).collect(),
                dataset: None,
                share: None,
                filter,
                size: SizeLimitArgs { max_size: None },
                tag: Some("baseline".to_string()),
                force_tag: false,
                yes: true,
            }
        }
        let no_filter = || SessionFilterArgs {
            project: None,
            touches: None,
            since: None,
            all: false,
            limit: None,
            sample: None,
        };
        assert!(selects_one_session(&args(&["7260"], no_filter())));
        assert!(!selects_one_session(&args(&[], no_filter())));
        assert!(!selects_one_session(&args(&["7260", "2956"], no_filter())));
        let mut filtered = no_filter();
        filtered.all = true;
        assert!(!selects_one_session(&args(&["7260"], filtered)));
    }

    /// `session view` takes `--project` alone and with a session, and
    /// a project name may begin with a hyphen.
    #[test]
    fn view_takes_a_project_with_and_without_a_session() {
        let view = |argv: &[&str]| {
            let cli = Cli::try_parse_from([&["gage", "session", "view"], argv].concat()).unwrap();
            let Command::Session {
                command: SessionCommand::View(args),
                ..
            } = cli.command
            else {
                panic!("not a session view command");
            };
            assert_eq!(args.dataset, None);
            (args.session, args.project)
        };
        let cli = Cli::try_parse_from(["gage", "session", "view", "-d", "1abc", "-p", "proj"]);
        let Command::Session {
            command: SessionCommand::View(args),
            ..
        } = cli.unwrap().command
        else {
            panic!("not a session view command");
        };
        assert_eq!(args.dataset.as_deref(), Some("1abc"));
        assert_eq!(args.project.as_deref(), Some("proj"));
        assert_eq!(view(&[]), (None, None));
        assert_eq!(view(&["-p", "-w-proj"]), (None, Some("-w-proj".into())));
        assert_eq!(
            view(&["7260", "--project", "~/Code/gage"]),
            (Some("7260".into()), Some("~/Code/gage".into()))
        );
    }

    /// The view's picker is limited to the project a `--project` value
    /// resolves to, and a value naming no stored project is an error.
    #[tokio::test]
    async fn view_limits_its_backend_to_the_resolved_project() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &tmp.path().join("cache")).unwrap();
        let claude = tmp.path().join("claude");
        add_stored(
            &store,
            &claude,
            "-w-proj",
            "11111111-2222-3333-4444-555555555555",
        );
        add_stored(
            &store,
            &claude,
            "-w-other",
            "22222222-2222-3333-4444-555555555555",
        );
        let store = Arc::new(Mutex::new(store));

        let backend = Backend::shared(Arc::clone(&store)).await;
        assert_eq!(backend.list_recent(10, 0).await.unwrap().len(), 2);
        let backend = limit_to_project(backend, None).await.unwrap();
        assert_eq!(backend.list_recent(10, 0).await.unwrap().len(), 2);
        let backend = limit_to_project(backend, Some("-w-proj")).await.unwrap();
        assert_eq!(backend.list_recent(10, 0).await.unwrap().len(), 1);

        let backend = Backend::shared(store).await;
        let Err(err) = limit_to_project(backend, Some("nope")).await else {
            panic!("an unknown project was accepted");
        };
        assert_eq!(err.to_string(), "no sessions for project 'nope'");
    }

    /// The view's picker is limited to the members of the dataset a
    /// `--dataset` value names, in member order, and to the members
    /// in a `--project` given with it. A value naming no dataset is
    /// an error.
    #[tokio::test]
    async fn view_limits_its_backend_to_the_members_of_a_dataset() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        let cache = tmp.path().join("cache");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &cache).unwrap();
        let claude = tmp.path().join("claude");
        let add = |project, id, timestamp| add_stored_at(&store, &claude, project, id, timestamp);
        add(
            "-w-proj",
            "11111111-2222-3333-4444-555555555555",
            "2025-01-01T00:00:00Z",
        );
        add(
            "-w-other",
            "22222222-2222-3333-4444-555555555555",
            "2025-01-02T00:00:00Z",
        );
        add(
            "-w-proj",
            "33333333-2222-3333-4444-555555555555",
            "2025-01-03T00:00:00Z",
        );
        let open = || Store::open_with_cache_root(&path, &cache).unwrap();
        let ids = |backend: Backend| async move {
            let items = backend.list_recent(10, 0).await.unwrap();
            items.into_iter().map(|item| item.id).collect::<Vec<_>>()
        };
        let none = PickerLimits {
            project: None,
            dataset: None,
        };

        // Newest first without a dataset
        let newest_first = ids(limited_stored(open(), none).await.unwrap()).await;
        assert_eq!(newest_first.len(), 3);
        let (newest, middle, oldest) = (&newest_first[0], &newest_first[1], &newest_first[2]);

        // The members are linked oldest first, and the newest session
        // is not a member
        let datasets = DatasetStore::from(&store);
        let dataset = datasets.create().unwrap();
        datasets
            .sessions_link(&dataset, &[oldest.clone(), middle.clone()])
            .unwrap();
        drop(store);

        let limits = PickerLimits {
            dataset: Some(&dataset[..8]),
            ..none
        };
        let members = ids(limited_stored(open(), limits).await.unwrap()).await;
        assert_eq!(members, [oldest.clone(), middle.clone()]);
        assert!(!members.contains(newest));

        let limits = PickerLimits {
            project: Some("-w-proj"),
            ..limits
        };
        let members = ids(limited_stored(open(), limits).await.unwrap()).await;
        assert_eq!(members, std::slice::from_ref(oldest));

        let limits = PickerLimits {
            dataset: Some("nope"),
            ..none
        };
        let Err(err) = limited_stored(open(), limits).await else {
            panic!("an unknown dataset was accepted");
        };
        assert!(err.to_string().starts_with("--dataset nope: "), "{err}");
    }

    #[test]
    fn view_target_splits_prefix_and_first_line() {
        assert_eq!(split_view_target("7260").unwrap(), ("7260", None));
        assert_eq!(
            split_view_target("7260:2956").unwrap(),
            ("7260", Some(2956))
        );
        assert_eq!(
            split_view_target("7260:10-20,30").unwrap(),
            ("7260", Some(10))
        );
        assert_eq!(
            split_view_target("7260:30,10-20").unwrap(),
            ("7260", Some(30))
        );
    }

    #[test]
    fn view_target_rejects_a_malformed_line_suffix() {
        for bad in ["7260:", "7260:abc", "7260:0", "7260:20-10"] {
            let err = split_view_target(bad).unwrap_err().to_string();
            assert!(err.contains("line selection"), "{bad}: {err}");
        }
        let beyond = u64::from(u32::MAX) + 1;
        let err = split_view_target(&format!("7260:{beyond}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("out of range"), "{err}");
    }
}
