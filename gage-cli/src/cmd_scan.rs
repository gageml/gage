use std::collections::HashMap;
use std::error::Error;
use std::fmt::{self, Write as _};
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use clap::{Args, Subcommand};
use cliclack as cli;
use console::style;
use datafusion::arrow::array::{
    Array, BooleanArray, Float64Array, Int64Array, StringArray, TimestampMillisecondArray,
};
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::prelude::SessionContext;
use gage_core::config::Config;
use gage_core::stopwatch::Stopwatch;
use gage_core::uuid::{new_uuid, short_uuid};
use gage_query::{ContextBuilder, ScanScope};
use gage_registry::driver::DriverRegistry;
use gage_registry::scanner::{Scanner, ScannerRegistry};
use gage_runtime::{LOG_TARGET, Output, TaskOutput};
use gage_scan::recover::{self, Recovered};
use gage_scan::scan_dir::scans_dir;
use gage_scan::{CompiledScanner, Event, ScanConfig, ScanError, ScanOutput, summary_line};
use gage_session::{HarnessSession, SkillSession};
use gage_store::ScanDirLayout;
use gage_store::{
    DatasetOrigin, DatasetStore, IssueStatus, IssueStore, SCAN_TYPE, ScanStore, SessionRecord,
    SessionStore, StatusReason, Store, StoreError, TagStore,
};
use gage_tui::scan_view::{
    self, AgentItem, AgentState, EventItem, EvidenceItem, IssueItem, IssueSessionItem,
    IssueStatusUpdate, NoteItem, RunningTask, ScanCost, ScanHost, ScanLogs, ScanModel, ScanPickRow,
    ScanSetup, SessionCounts, SessionEntry, SessionItem, TaskAgent, TaskCost, TaskId, TaskItem,
    TaskState,
};
use gage_tui::session::Backend;
use gage_tui::text::fmt_duration;
use tabled::{
    Table,
    settings::{
        Alignment, Color, Style,
        object::{Columns, Object, Rows},
    },
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_util::sync::CancellationToken;
use tracing::field::{Field, Visit};
use tracing_subscriber::field::RecordFields;
use tracing_subscriber::fmt::FormatFields;
use tracing_subscriber::fmt::format::Writer;

use crate::cmd_dataset::{self, AddView, link_fetched, link_stored};
use crate::cmd_issue::event_label;
use crate::cmd_note::{count_rows, target_cell, value_cell};
use crate::cmd_session::{column, run_query};
use crate::cmd_tag::TAG_HELP;
use crate::dialog::{self, DialogError};
use crate::error::CliError;
use crate::human::{count, format_duration, format_elapsed_ms};
use crate::scanner_attach;
use crate::scanner_spec::{self, ResolvedSpec};
use crate::session_filter::{
    FILTER_ARG_NAMES, SessionFilterArgs, SessionSelect, SessionSelectError, native_session_lines,
    preview_sessions, select_sessions, since_local_midnight, stored_session_lines,
};
use crate::source;
use crate::style::{self as s, IdKind};

/// Install the `tracing` subscriber for a scan: warnings and above to
/// stderr, and the records layer into the active scan's directory at
/// `info` and above for the Gage crates. `GAGE_LOG` (set by `--log`)
/// overrides both. A scanner's own `log` records reach stderr through
/// a second layer that renders their target as
/// `scanner::<scanner>::<task>`, the scanner code's counterpart of a
/// crate's module path.
pub fn init_logging() {
    use tracing_subscriber::filter::{FilterExt, filter_fn};
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{EnvFilter, Layer, fmt};

    let stderr_filter =
        || EnvFilter::try_from_env("GAGE_LOG").unwrap_or_else(|_| EnvFilter::new("warn"));
    let stderr = fmt::layer()
        .with_writer(io::stderr)
        .without_time()
        .with_filter(stderr_filter().and(filter_fn(|meta| meta.target() != LOG_TARGET)));
    let scanner_stderr = fmt::layer()
        .with_writer(io::stderr)
        .without_time()
        .with_target(false)
        .fmt_fields(ScannerFields)
        .with_filter(stderr_filter().and(filter_fn(|meta| meta.target() == LOG_TARGET)));
    let records =
        gage_scan::trace::layer().with_filter(EnvFilter::try_from_env("GAGE_LOG").unwrap_or_else(
            |_| EnvFilter::new("warn,gage_store=info,gage_scan=info,gage_runtime=info"),
        ));
    tracing_subscriber::registry()
        .with(stderr)
        .with(scanner_stderr)
        .with(records)
        .init();
}

/// Field formatter for a scanner's `log` events: the `scanner` and
/// `task` fields become the target, `scanner::<scanner>::<task>:`,
/// styled as the default formatter styles a target, followed by the
/// message and any other fields as `key=value`.
struct ScannerFields;

impl<'w> FormatFields<'w> for ScannerFields {
    fn format_fields<R: RecordFields>(&self, mut writer: Writer<'w>, fields: R) -> fmt::Result {
        let mut v = ScannerFieldsVisitor::default();
        fields.record(&mut v);
        let target = format!("{LOG_TARGET}::{}::{}", v.scanner, v.task);
        if writer.has_ansi_escapes() {
            write!(writer, "\x1b[2m{target}\x1b[0m\x1b[2m:\x1b[0m")?;
        } else {
            write!(writer, "{target}:")?;
        }
        write!(writer, " {}", v.message)?;
        if !v.rest.is_empty() {
            write!(writer, " {}", v.rest)?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct ScannerFieldsVisitor {
    scanner: String,
    task: String,
    message: String,
    rest: String,
}

impl Visit for ScannerFieldsVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        match field.name() {
            "scanner" => self.scanner = format!("{value:?}"),
            "task" => self.task = format!("{value:?}"),
            "message" => self.message = format!("{value:?}"),
            name => {
                if !self.rest.is_empty() {
                    self.rest.push(' ');
                }
                write!(self.rest, "{name}={value:?}").unwrap();
            }
        }
    }
}

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct ScanArgs {
    #[command(subcommand)]
    command: Option<ScanCommand>,

    #[command(flatten)]
    run_args: ScanRunArgs,
}

#[derive(Subcommand)]
enum ScanCommand {
    /// List scan runs
    List(ScanListArgs),
    /// View a scan run
    ///
    /// Opens the scan's tasks, sessions, issues, and notes. Without a
    /// scan the view opens with a picker.
    View(ScanViewArgs),
    /// Delete scan runs
    ///
    /// Deletes each scan run, the notes and issues it wrote, and the
    /// sessions of its agents. Notes carried from earlier scan runs are
    /// kept.
    Delete(ScanDeleteArgs),
}

#[derive(Args)]
pub struct ScanRunArgs {
    /// Session source
    #[arg(
        short = 'N',
        long,
        value_name = "SOURCE",
        long_help = format!("Session source\n\n{}", source::SOURCE_HELP),
        conflicts_with_all = ["stored", "stored_remote", "dataset", "no_dataset"],
    )]
    native: Option<String>,

    /// Scan stored sessions
    #[arg(short = 'S', long, conflicts_with_all = ["stored_remote", "dataset", "no_dataset"])]
    stored: bool,

    /// Scan sessions fetched from remote
    ///
    /// Scans sessions that gage fetch brought from the remote NAME and
    /// that are not merged into the store. Nothing is fetched. The
    /// dataset and notes of the scan are written to the store, and
    /// gage push and gage backup leave them out, since sending them
    /// would send the sessions of the remote
    #[arg(
        short = 'R',
        long,
        value_name = "NAME",
        conflicts_with_all = ["dataset", "no_dataset"],
    )]
    stored_remote: Option<String>,

    /// Scanner to run (name or path; repeatable)
    ///
    /// A scanner name, or when no scanner has that name, a path: a
    /// directory holding a scanner.rn, or a scanner file. A `#{...}`
    /// suffix overrides the scanner's params
    #[arg(short, long = "scanner", value_name = "SCANNER")]
    scanners: Vec<String>,

    /// Scanner group to run (repeatable)
    #[arg(short, long = "group", value_name = "NAME")]
    groups: Vec<String>,

    /// Sessions to scan (ID or prefix)
    #[arg(value_name = "SESSION", conflicts_with_all = FILTER_ARG_NAMES)]
    sessions: Vec<String>,

    /// Dataset to scan (ID or prefix)
    ///
    /// Runs the scan against an existing dataset instead of creating
    /// one from the session-selection options.
    #[arg(
        short,
        long,
        value_name = "DATASET",
        conflicts_with = "sessions",
        conflicts_with_all = FILTER_ARG_NAMES,
    )]
    dataset: Option<String>,

    #[command(flatten)]
    filter: SessionFilterArgs,

    /// Tasks to run at once (default 10)
    #[arg(
        short,
        long,
        value_name = "N",
        default_value_t = 10,
        hide_default_value = true
    )]
    jobs: usize,

    /// Agents to run at once (default 8)
    ///
    /// Bounds the agents running across every task of the scan. A task
    /// whose agents are all waiting for a slot shows as waiting.
    #[arg(long, value_name = "N", default_value_t = 8, hide_default_value = true)]
    agent_jobs: usize,

    /// Ignore prior work
    ///
    /// Every session is scanned in full regardless of earlier scans,
    /// and no notes from earlier scans are carried forward.
    #[arg(short, long)]
    invalidate: bool,

    /// Run when a required attachment is missing
    ///
    /// A task that needs an attachment the dataset does not have runs
    /// anyway and fails on its own. Without this option the scan does
    /// not start.
    #[arg(long)]
    ignore_missing_attachments: bool,

    /// Run when harness is missing
    ///
    /// A task that starts an agent on a harness that is not installed
    /// or not logged in runs anyway, and the agent fails on its own.
    /// Without this option the scan does not start.
    #[arg(long)]
    ignore_missing_harness: bool,

    /// Tag new scan run
    #[arg(short, long, value_name = "NAME", long_help = format!("Tag new scan run\n\n{TAG_HELP}"))]
    tag: Option<String>,

    /// Move tag if it exists
    #[arg(long, requires = "tag")]
    force_tag: bool,

    /// Don't show progress
    ///
    /// Task output and the scan's own lines print as they happen
    /// instead of the progress view. This is the output when stdout
    /// is not a terminal.
    #[arg(long)]
    no_progress: bool,

    /// Run scan without a dataset
    ///
    /// No dataset is created or selected; scanners run with no
    /// sessions to read.
    #[arg(
        long,
        conflicts_with_all = ["dataset", "sessions"],
        conflicts_with_all = FILTER_ARG_NAMES,
    )]
    no_dataset: bool,

    /// Skip prompts and confirmation
    ///
    /// Requires --scanner or --group, since no scanner runs unless it
    /// is selected. Fills an unspecified session selection with the
    /// past 30 days capped at 20 sessions when no session selection
    /// or dataset option is set.
    #[arg(short, long)]
    yes: bool,
}

#[derive(Args)]
pub struct ScanListArgs {
    #[command(flatten)]
    limit: crate::limit::LimitArgs,

    /// Show full scan run ID
    #[arg(long)]
    full_id: bool,
}

#[derive(Args)]
pub struct ScanViewArgs {
    /// Scan run to view (ID or prefix)
    scan: Option<String>,
}

#[derive(Args)]
pub struct ScanDeleteArgs {
    /// Scan runs to delete (ID or prefix)
    #[arg(required = true)]
    ids: Vec<String>,

    /// Skip confirmation prompt
    #[arg(short, long)]
    yes: bool,
}

pub async fn main(args: ScanArgs) -> Result<(), CliError> {
    recover_orphans()?;
    match args.command {
        Some(ScanCommand::List(a)) => list(a).await,
        Some(ScanCommand::View(a)) => view(a).await,
        Some(ScanCommand::Delete(a)) => delete(a),
        None => run_scan(args.run_args).await,
    }
}

/// Apply the scan directories an interrupted run left behind before
/// the command reads or writes scans. A directory a live run owns is
/// left alone. Each recovery is reported on stderr; one that fails
/// stays for the next command to retry.
fn recover_orphans() -> Result<(), CliError> {
    let scans_dir = scans_dir();
    let orphans = match recover::find_orphans(&scans_dir) {
        Ok(orphans) => orphans,
        Err(e) => {
            eprintln!("gage scan: checking {}: {e}", scans_dir.display());
            return Ok(());
        }
    };
    if orphans.is_empty() {
        return Ok(());
    }
    let store = open_store("gage scan")?;
    for orphan in orphans {
        let shown = short_uuid(orphan.id()).to_string();
        match recover::recover(&store, orphan, crate::VERSION) {
            Ok(Recovered::Applied { attrs, .. }) => eprintln!(
                "gage scan: recovered an interrupted run. {}",
                gage_scan::summary_line(&shown, &attrs)
            ),
            Ok(Recovered::Removed) => {
                eprintln!("gage scan: removed the applied scan directory of {shown}")
            }
            Err(e) => eprintln!("gage scan: recovering scan {shown}: {e}"),
        }
    }
    Ok(())
}

async fn list(args: ScanListArgs) -> Result<(), CliError> {
    let store = open_store("gage scan list")?;
    let ctx = ContextBuilder::new(Some(Arc::new(Mutex::new(store))))
        .build()
        .await;
    let total = count_rows(&ctx, "SELECT COUNT(*) FROM scan")
        .await
        .context("gage scan list")?;
    if total == 0 {
        println!("No scan runs found");
        return Ok(());
    }
    let show = args.limit.show_count(total);
    let rows = list_rows(&ctx, show, args.full_id)
        .await
        .context("gage scan list")?;
    let shown = rows.len();

    let header: Vec<String> = [
        "Id", "Tasks", "Sessions", "Issues", "Notes", "Errors", "Cost", "Status", "Duration",
        "Tags", "Created",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();

    let mut table = Table::from_iter(std::iter::once(header).chain(rows));
    table.with(Style::rounded());
    s::truncate_to(&mut table, s::stdout_width(), s::IdAwarePriority::new(true));
    table
        .modify(Rows::first(), s::tty(Color::FG_BRIGHT_YELLOW))
        .modify(Columns::new(1..7), Alignment::right())
        .modify(Columns::one(7).not(Rows::first()), s::dim())
        .modify(
            Columns::one(9).not(Rows::first()),
            s::tty(Color::FG_BRIGHT_CYAN),
        )
        .modify(Columns::last().not(Rows::first()), s::dim());
    println!("{table}");

    args.limit.print_summary(shown, total, "scan run");
    Ok(())
}

/// The listing's cells for the `show` most recently modified scans.
/// Sessions and Notes are counts over the relation views. Cost sums
/// each scan's agent spend; an agent row without a recorded cost
/// marks the total incomplete.
async fn list_rows(
    ctx: &SessionContext,
    show: usize,
    full_id: bool,
) -> datafusion::error::Result<Vec<Vec<String>>> {
    let sql = format!(
        "SELECT s.id, s.id_prefix, s.tasks, s.failed, s.canceled, s.started, s.stopped, \
                ss.n, sn.n, sc.usd, sc.incomplete, \
                arrow_cast(COALESCE(t.names, ''), 'Utf8') AS tags \
         FROM scan s \
         LEFT JOIN (SELECT scan_id, COUNT(*) AS n FROM scan_session GROUP BY scan_id) ss \
              ON ss.scan_id = s.id \
         LEFT JOIN (SELECT scan_id, COUNT(*) AS n FROM scan_note GROUP BY scan_id) sn \
              ON sn.scan_id = s.id \
         LEFT JOIN (SELECT scan_id, SUM(cost_usd) AS usd, \
                           BOOL_OR(cost_usd IS NULL) AS incomplete \
                    FROM scan_task_agent GROUP BY scan_id) sc \
              ON sc.scan_id = s.id \
         LEFT JOIN (SELECT id, string_agg(name, ', ' ORDER BY name) AS names FROM tag \
                    GROUP BY id) t ON t.id = s.id \
         ORDER BY s.modified DESC LIMIT {show}"
    );
    let mut rows: Vec<Vec<String>> = Vec::new();
    for batch in &run_query(ctx, &sql).await? {
        let ids = column::<StringArray>(batch, 0);
        let prefixes = column::<StringArray>(batch, 1);
        let tasks = column::<Int64Array>(batch, 2);
        let failed = column::<Int64Array>(batch, 3);
        let canceled = column::<BooleanArray>(batch, 4);
        let started = column::<TimestampMillisecondArray>(batch, 5);
        let stopped = column::<TimestampMillisecondArray>(batch, 6);
        let sessions = column::<Int64Array>(batch, 7);
        let notes = column::<Int64Array>(batch, 8);
        let usd = column::<Float64Array>(batch, 9);
        let incomplete = column::<BooleanArray>(batch, 10);
        let tags = column::<StringArray>(batch, 11);
        for i in 0..batch.num_rows() {
            let id = ids.value(i);
            let shown = if full_id { id } else { short_uuid(id) };
            let count = |arr: &Int64Array| if arr.is_valid(i) { arr.value(i) } else { 0 };
            let elapsed = stopped.value(i).saturating_sub(started.value(i)).max(0) as u64;
            rows.push(vec![
                s::styled_id(shown, prefixes.value(i), s::IdKind::Gage),
                tasks.value(i).to_string(),
                count(sessions).to_string(),
                String::new(),
                count(notes).to_string(),
                failed.value(i).to_string(),
                cost_cell(
                    usd.is_valid(i).then(|| usd.value(i)),
                    incomplete.is_valid(i) && incomplete.value(i),
                ),
                if canceled.value(i) {
                    "canceled"
                } else {
                    "completed"
                }
                .to_string(),
                format_duration(Duration::from_millis(elapsed)),
                tags.value(i).to_string(),
                format_elapsed_ms(started.value(i)),
            ]);
        }
    }
    Ok(rows)
}

/// A stored scan's spend as `gage scan view` shows it: `$0.50`, with
/// a `+` suffix when an agent has no recorded cost, and `unknown`
/// when none has one. A scan with no agent rows is `$0.00`.
fn cost_cell(usd: Option<f64>, incomplete: bool) -> String {
    ScanCost { usd, incomplete }.label(true)
}

async fn view(args: ScanViewArgs) -> Result<(), CliError> {
    if !io::stdout().is_terminal() {
        return Err(CliError::message(
            "gage scan view: standard output is not a terminal; read scans with gage query \
             (tables scan, scan_session, scan_issue, scan_note)",
        ));
    }
    let store = Arc::new(Mutex::new(open_store("gage scan view")?));
    let host = Arc::new(StoreHost {
        store,
        registry: DriverRegistry::builtin(),
        live: None,
    });
    // No scan arg: the view opens with its scan picker dialog.
    let model = match args.scan.as_deref() {
        Some(prefix) => Some(
            host.load_model(prefix)
                .await
                .map_err(|e| anyhow!("gage scan view: {e}"))?,
        ),
        None => None,
    };
    scan_view::view(model, host)
        .await
        .context("gage scan view")?;
    Ok(())
}

/// The scan view's host over the store. `live` names the scan
/// directory of the scan being shown while it runs; the logs come
/// from there until the scan is applied and the directory removed.
struct StoreHost {
    store: Arc<Mutex<Store>>,
    registry: DriverRegistry,
    live: Option<ScanDirLayout>,
}

impl ScanHost for StoreHost {
    fn list_scans(&self) -> io::Result<Vec<ScanPickRow>> {
        block_on(self.list_rows()).map_err(|e| io::Error::other(e.to_string()))
    }

    fn load(&self, scan_id: &str) -> io::Result<ScanModel> {
        block_on(self.load_model(scan_id)).map_err(|e| io::Error::other(e.to_string()))
    }

    fn session_backend(&self) -> io::Result<Backend> {
        Ok(block_on(Backend::shared(Arc::clone(&self.store))))
    }

    fn read_logs(&self, log_key: &str) -> io::Result<ScanLogs> {
        if let Some(dir) = &self.live
            && dir.root().exists()
        {
            let logs_dir = dir.object_dir().join("logs");
            let read = |name: &str| match std::fs::read_to_string(logs_dir.join(name)) {
                Ok(content) => Ok(Some(content)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            };
            return Ok(ScanLogs {
                err: read("err")?,
                out: read("out")?,
                records: read("records")?,
            });
        }
        let store = self.lock();
        let scans = ScanStore::from(&*store);
        let commit = scans.get(log_key).map_err(io::Error::other)?.commit_sha;
        let read = |name: &str| {
            scans
                .scan_log(&commit, name)
                .map(|bytes| bytes.map(|b| String::from_utf8_lossy(&b).into_owned()))
                .map_err(io::Error::other)
        };
        Ok(ScanLogs {
            err: read("err")?,
            out: read("out")?,
            records: read("records")?,
        })
    }

    fn issue_status(&self, issue_id: &str) -> Result<IssueStatusUpdate, String> {
        let store = self.lock();
        let issue = IssueStore::from(&*store)
            .get(issue_id)
            .map_err(|e| e.to_string())?;
        let (status, status_cell) = status_cells(
            issue.status.as_str(),
            issue.status_reason.map(StatusReason::as_str),
        );
        Ok(IssueStatusUpdate {
            status,
            status_cell,
            closed: issue.status == IssueStatus::Closed,
            events: issue
                .changes
                .iter()
                .map(|c| EventItem {
                    kind: event_label(
                        c.event.as_str(),
                        c.from_status.map(IssueStatus::as_str),
                        c.to_status.map(IssueStatus::as_str),
                        c.reason.map(StatusReason::as_str),
                        c.duplicate_of.as_deref(),
                    ),
                    author: c.author.clone(),
                    timestamp: gage_core::datetime::ms_to_iso8601(c.timestamp_ms),
                    message: c.message.clone(),
                })
                .collect(),
        })
    }

    fn set_issue_status(
        &self,
        issue_id: &str,
        status: IssueStatus,
        reason: Option<StatusReason>,
        author: &str,
        message: Option<&str>,
    ) -> Result<(), String> {
        let store = self.lock();
        IssueStore::from(&*store)
            .set_status(issue_id, status, reason, author, message)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn add_issue_comment(&self, issue_id: &str, author: &str, message: &str) -> Result<(), String> {
        let store = self.lock();
        IssueStore::from(&*store)
            .comment(issue_id, author, message)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn start_resolve_session(&self, issue_ids: &[String]) -> io::Result<Box<dyn HarnessSession>> {
        let driver = self
            .registry
            .default()
            .ok_or_else(|| io::Error::other("no default session driver registered"))?;
        let session = SkillSession {
            name: "Resolve Gage issues",
            skill: "resolve",
            args: issue_ids,
            model: None,
            extra_args: &[],
        };
        driver
            .start_skill_session(&session)
            .map_err(|e| io::Error::other(e.to_string()))
    }
}

/// Run a future from the view's synchronous event loop, which lives
/// on a multi-threaded runtime.
fn block_on<T>(fut: impl std::future::Future<Output = T>) -> T {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(fut))
}

impl StoreHost {
    fn lock(&self) -> std::sync::MutexGuard<'_, Store> {
        self.store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Every live scan, newest first, with its counts.
    async fn list_rows(&self) -> Result<Vec<ScanPickRow>, Box<dyn Error>> {
        let ctx = ContextBuilder::new(Some(Arc::clone(&self.store)))
            .build()
            .await;
        let sql = "SELECT s.id, s.id_display, s.tasks, s.canceled, s.started, s.stopped, \
                          s.created, ss.n, si.n, sn.n, \
                          arrow_cast(COALESCE(t.names, ''), 'Utf8') AS tags \
                   FROM scan s \
                   LEFT JOIN (SELECT scan_id, COUNT(*) AS n FROM scan_session GROUP BY scan_id) ss \
                        ON ss.scan_id = s.id \
                   LEFT JOIN (SELECT scan_id, COUNT(*) AS n FROM scan_issue GROUP BY scan_id) si \
                        ON si.scan_id = s.id \
                   LEFT JOIN (SELECT scan_id, COUNT(*) AS n FROM scan_note GROUP BY scan_id) sn \
                        ON sn.scan_id = s.id \
                   LEFT JOIN (SELECT id, string_agg(name, ', ' ORDER BY name) AS names \
                              FROM tag GROUP BY id) t ON t.id = s.id \
                   ORDER BY s.modified DESC";
        let mut rows = Vec::new();
        for batch in &query(&ctx, sql).await? {
            let ids = column::<StringArray>(batch, 0);
            let displays = column::<StringArray>(batch, 1);
            let tasks = column::<Int64Array>(batch, 2);
            let canceled = column::<BooleanArray>(batch, 3);
            let started = column::<TimestampMillisecondArray>(batch, 4);
            let stopped = column::<TimestampMillisecondArray>(batch, 5);
            let created = column::<TimestampMillisecondArray>(batch, 6);
            let sessions = column::<Int64Array>(batch, 7);
            let issues = column::<Int64Array>(batch, 8);
            let notes = column::<Int64Array>(batch, 9);
            let tags = column::<StringArray>(batch, 10);
            for i in 0..batch.num_rows() {
                let count = |arr: &Int64Array| {
                    if arr.is_valid(i) {
                        arr.value(i) as usize
                    } else {
                        0
                    }
                };
                rows.push(ScanPickRow {
                    id: ids.value(i).to_string(),
                    id_display: displays.value(i).to_string(),
                    tasks: tasks.value(i) as usize,
                    sessions: count(sessions),
                    issues: count(issues),
                    notes: count(notes),
                    status: if canceled.value(i) {
                        "canceled"
                    } else {
                        "completed"
                    },
                    duration: elapsed(started, stopped, i),
                    tags: tags.value(i).to_string(),
                    created_ms: created.value(i),
                });
            }
        }
        Ok(rows)
    }

    /// The model of a stored scan, read through the scan's own scope:
    /// every table holds that scan's objects.
    async fn load_model(&self, prefix: &str) -> Result<ScanModel, Box<dyn Error>> {
        let id = {
            let store = self.lock();
            ScanStore::from(&*store).get(prefix)?.id
        };
        let ctx = self.scoped(ScanScope::stored(&id)).await;

        let (scan_elapsed, counts) = {
            let sql = "SELECT started, stopped, tasks, completed, failed FROM scan";
            let batches = query(&ctx, sql).await?;
            let batch = batches
                .iter()
                .find(|b| b.num_rows() > 0)
                .ok_or("scan row is missing")?;
            let started = column::<TimestampMillisecondArray>(batch, 0);
            let stopped = column::<TimestampMillisecondArray>(batch, 1);
            let n = |idx: usize| column::<Int64Array>(batch, idx).value(0) as usize;
            (elapsed(started, stopped, 0), (n(2), n(3) + n(4)))
        };

        let results = self.load_results(&ctx).await?;
        let mut agents: HashMap<TaskId, Vec<AgentItem>> = HashMap::new();
        for ta in results.agents {
            agents.entry(ta.task).or_default().push(ta.agent);
        }
        let task_costs: HashMap<TaskId, ScanCost> = results
            .task_costs
            .into_iter()
            .map(|tc| (tc.id, tc.cost))
            .collect();

        let mut tasks = Vec::new();
        for batch in &query(
            &ctx,
            "SELECT scanner, task, status, started, stopped, worked_ms \
             FROM scan_task ORDER BY num",
        )
        .await?
        {
            let scanners = column::<StringArray>(batch, 0);
            let names = column::<StringArray>(batch, 1);
            let statuses = column::<StringArray>(batch, 2);
            let started = column::<TimestampMillisecondArray>(batch, 3);
            let stopped = column::<TimestampMillisecondArray>(batch, 4);
            let worked = column::<Int64Array>(batch, 5);
            for i in 0..batch.num_rows() {
                let id = TaskId {
                    scanner: scanners.value(i).to_string(),
                    task: names.value(i).to_string(),
                };
                let elapsed = if worked.is_valid(i) {
                    Some(Duration::from_millis(worked.value(i).max(0) as u64))
                } else {
                    elapsed(started, stopped, i)
                };
                tasks.push(TaskItem {
                    cost: task_costs.get(&id).copied(),
                    agents: agents.remove(&id).unwrap_or_default(),
                    state: match statuses.value(i) {
                        "pending" => TaskState::Pending,
                        "started" => TaskState::Running,
                        "completed" => TaskState::Completed,
                        "failed" => TaskState::Error,
                        _ => TaskState::Canceled,
                    },
                    id,
                    elapsed,
                    progress: None,
                    pool_blocked: false,
                    stopwatch: Stopwatch::new(),
                });
            }
        }
        let errors = tasks.iter().filter(|t| t.state == TaskState::Error).count();

        let counts_by_session: HashMap<String, (usize, usize)> = results
            .sessions
            .into_iter()
            .map(|c| (c.id, (c.notes, c.issues)))
            .collect();
        let mut sessions: Vec<SessionItem> = self
            .scan_sessions(&ctx)
            .await?
            .into_iter()
            .map(|entry| {
                let (notes, issues) = counts_by_session.get(&entry.id).copied().unwrap_or((0, 0));
                SessionItem {
                    id: entry.id,
                    title: entry.title,
                    native_id: None,
                    notes,
                    issues,
                }
            })
            .collect();
        sessions.sort_by(|a, b| {
            b.issues
                .cmp(&a.issues)
                .then_with(|| b.notes.cmp(&a.notes))
                .then_with(|| a.id.cmp(&b.id))
        });

        Ok(ScanModel {
            scan_id: short_uuid(&id).to_string(),
            log_key: Some(id),
            total: counts.0,
            progress: counts.1,
            notes: results.notes,
            issues: results.issues,
            cost: results.cost,
            errors,
            finished: true,
            elapsed: scan_elapsed,
            tasks,
            sessions,
        })
    }

    /// A context over one scan's objects, active or stored.
    async fn scoped(&self, scope: ScanScope) -> SessionContext {
        ContextBuilder::new(Some(Arc::clone(&self.store)))
            .scope(scope)
            .build()
            .await
    }

    /// The scan's sessions in member order, with titles.
    async fn scan_sessions(
        &self,
        ctx: &SessionContext,
    ) -> Result<Vec<SessionEntry>, Box<dyn Error>> {
        let mut sessions = Vec::new();
        for batch in &query(
            ctx,
            "SELECT m.session_id, s.title \
             FROM scan_session m \
             JOIN session s ON s.id = m.session_id ORDER BY m.session_num",
        )
        .await?
        {
            let ids = column::<StringArray>(batch, 0);
            let titles = column::<StringArray>(batch, 1);
            for i in 0..batch.num_rows() {
                sessions.push(SessionEntry {
                    id: ids.value(i).to_string(),
                    title: string_or_empty(titles, i),
                });
            }
        }
        Ok(sessions)
    }

    /// Notes, issues, per-session counts, agents, and costs of the
    /// scan `ctx` is scoped to: the stored loader's results and the
    /// live view's refresh. Agent session time bounds come from the
    /// store scope, since agent sessions are not dataset members.
    async fn load_results(&self, ctx: &SessionContext) -> Result<ScanResults, Box<dyn Error>> {
        let mut agents = Vec::new();
        let mut task_costs: HashMap<TaskId, ScanCost> = HashMap::new();
        let mut agent_ids = Vec::new();
        for batch in &query(
            ctx,
            "SELECT scanner, task, session_id, native_id, is_error, cost_usd \
             FROM scan_task_agent",
        )
        .await?
        {
            let scanners = column::<StringArray>(batch, 0);
            let tasks = column::<StringArray>(batch, 1);
            let sessions = column::<StringArray>(batch, 2);
            let native_ids = column::<StringArray>(batch, 3);
            let is_errors = column::<BooleanArray>(batch, 4);
            let costs = column::<Float64Array>(batch, 5);
            for i in 0..batch.num_rows() {
                let task = TaskId {
                    scanner: scanners.value(i).to_string(),
                    task: tasks.value(i).to_string(),
                };
                let agent = agent_item(
                    sessions.value(i),
                    native_ids.is_valid(i).then(|| native_ids.value(i)),
                    is_errors.is_valid(i).then(|| is_errors.value(i)),
                    costs.is_valid(i).then(|| costs.value(i)),
                );
                task_costs.entry(task.clone()).or_default().add(agent.cost);
                agent_ids.push(agent.session_id.clone());
                agents.push(TaskAgent { task, agent });
            }
        }
        let times = self.agent_times(&agent_ids).await?;
        for ta in &mut agents {
            if let Some((started_ms, ended_ms)) = times.get(&ta.agent.session_id) {
                ta.agent.started_ms = Some(*started_ms);
                ta.agent.ended_ms = Some(*ended_ms);
            }
        }
        let cost = {
            let mut total = ScanCost::default();
            for cost in task_costs.values() {
                total.merge(*cost);
            }
            (total != ScanCost::default()).then_some(total)
        };
        let task_costs = task_costs
            .into_iter()
            .map(|(id, cost)| TaskCost { id, cost })
            .collect();

        let mut notes = Vec::new();
        let mut note_sessions: HashMap<String, usize> = HashMap::new();
        for batch in &query(
            ctx,
            "SELECT id, name, value, text, author, target, metadata, created \
             FROM note ORDER BY created",
        )
        .await?
        {
            let ids = column::<StringArray>(batch, 0);
            let names = column::<StringArray>(batch, 1);
            let values = column::<StringArray>(batch, 2);
            let texts = column::<StringArray>(batch, 3);
            let authors = column::<StringArray>(batch, 4);
            let targets = column::<StringArray>(batch, 5);
            let metadatas = column::<StringArray>(batch, 6);
            let createds = column::<TimestampMillisecondArray>(batch, 7);
            for i in 0..batch.num_rows() {
                let value_full = note_value(values, texts, i);
                let target = string_or_empty(targets, i);
                if let Some(session) = target_session(&target) {
                    *note_sessions.entry(session).or_default() += 1;
                }
                notes.push(NoteItem {
                    id: ids.value(i).to_string(),
                    name: names.value(i).to_string(),
                    value: value_cell(&value_full),
                    value_full,
                    target_cell: target_cell(&target),
                    target,
                    author: authors.value(i).to_string(),
                    created: timestamp_display(createds, i),
                    metadata: metadatas
                        .is_valid(i)
                        .then(|| metadatas.value(i).to_string()),
                });
            }
        }

        let mut evidence: HashMap<String, Vec<EvidenceItem>> = HashMap::new();
        for batch in &query(
            ctx,
            "SELECT e.issue_id, n.id, n.name, n.target, n.value, n.text \
             FROM issue_evidence e JOIN note n ON n.id = e.note_id",
        )
        .await?
        {
            let issues = column::<StringArray>(batch, 0);
            let ids = column::<StringArray>(batch, 1);
            let names = column::<StringArray>(batch, 2);
            let targets = column::<StringArray>(batch, 3);
            let values = column::<StringArray>(batch, 4);
            let texts = column::<StringArray>(batch, 5);
            for i in 0..batch.num_rows() {
                evidence
                    .entry(issues.value(i).to_string())
                    .or_default()
                    .push(EvidenceItem {
                        id: ids.value(i).to_string(),
                        name: names.value(i).to_string(),
                        target: string_or_empty(targets, i),
                        value: note_value(values, texts, i),
                    });
            }
        }

        let mut issue_sessions: HashMap<String, Vec<IssueSessionItem>> = HashMap::new();
        let mut session_issues: HashMap<String, usize> = HashMap::new();
        for batch in &query(
            ctx,
            "SELECT i.issue_id, i.session_id, s.project, s.driver, \
                    s.title \
             FROM session_issue i JOIN session s ON s.id = i.session_id",
        )
        .await?
        {
            let issues = column::<StringArray>(batch, 0);
            let sessions = column::<StringArray>(batch, 1);
            let projects = column::<StringArray>(batch, 2);
            let drivers = column::<StringArray>(batch, 3);
            let titles = column::<StringArray>(batch, 4);
            for i in 0..batch.num_rows() {
                let session = sessions.value(i).to_string();
                *session_issues.entry(session.clone()).or_default() += 1;
                issue_sessions
                    .entry(issues.value(i).to_string())
                    .or_default()
                    .push(IssueSessionItem {
                        project: self.project_display(drivers.value(i), projects, i),
                        title: string_or_empty(titles, i),
                        id: session,
                    });
            }
        }

        let mut events: HashMap<String, Vec<EventItem>> = HashMap::new();
        for batch in &query(
            ctx,
            "SELECT issue_id, timestamp, author, event, from_status, to_status, reason, duplicate_of, \
                    message \
             FROM issue_event ORDER BY timestamp",
        )
        .await?
        {
            let issues = column::<StringArray>(batch, 0);
            let timestamps = column::<TimestampMillisecondArray>(batch, 1);
            let authors = column::<StringArray>(batch, 2);
            let kinds = column::<StringArray>(batch, 3);
            let froms = column::<StringArray>(batch, 4);
            let tos = column::<StringArray>(batch, 5);
            let reasons = column::<StringArray>(batch, 6);
            let ofs = column::<StringArray>(batch, 7);
            let messages = column::<StringArray>(batch, 8);
            for i in 0..batch.num_rows() {
                let opt = |arr: &StringArray| arr.is_valid(i).then(|| arr.value(i).to_string());
                events
                    .entry(issues.value(i).to_string())
                    .or_default()
                    .push(EventItem {
                        kind: event_label(
                            kinds.value(i),
                            opt(froms).as_deref(),
                            opt(tos).as_deref(),
                            opt(reasons).as_deref(),
                            opt(ofs).as_deref(),
                        ),
                        author: authors.value(i).to_string(),
                        timestamp: timestamp_display(timestamps, i),
                        message: opt(messages),
                    });
            }
        }

        let mut issues = Vec::new();
        for batch in &query(
            ctx,
            "SELECT id, name, title, description, status, status_reason, author, created \
             FROM issue ORDER BY created",
        )
        .await?
        {
            let ids = column::<StringArray>(batch, 0);
            let names = column::<StringArray>(batch, 1);
            let titles = column::<StringArray>(batch, 2);
            let descriptions = column::<StringArray>(batch, 3);
            let statuses = column::<StringArray>(batch, 4);
            let reasons = column::<StringArray>(batch, 5);
            let authors = column::<StringArray>(batch, 6);
            let createds = column::<TimestampMillisecondArray>(batch, 7);
            for i in 0..batch.num_rows() {
                let id = ids.value(i).to_string();
                let (status, status_cell) = status_cells(
                    statuses.value(i),
                    reasons.is_valid(i).then(|| reasons.value(i)),
                );
                issues.push(IssueItem {
                    name: names.value(i).to_string(),
                    title: titles.value(i).lines().next().unwrap_or("").to_string(),
                    status,
                    status_cell,
                    closed: statuses.value(i) == IssueStatus::Closed.as_str(),
                    author: authors.value(i).to_string(),
                    created: timestamp_display(createds, i),
                    description: descriptions
                        .is_valid(i)
                        .then(|| descriptions.value(i).to_string()),
                    sessions: issue_sessions.remove(&id).unwrap_or_default(),
                    evidence: evidence.remove(&id).unwrap_or_default(),
                    events: events.remove(&id).unwrap_or_default(),
                    id,
                });
            }
        }

        let mut session_ids: Vec<&String> =
            note_sessions.keys().chain(session_issues.keys()).collect();
        session_ids.sort();
        session_ids.dedup();
        let sessions = session_ids
            .into_iter()
            .map(|id| SessionCounts {
                id: id.clone(),
                notes: note_sessions.get(id).copied().unwrap_or(0),
                issues: session_issues.get(id).copied().unwrap_or(0),
            })
            .collect();

        Ok(ScanResults {
            notes,
            issues,
            sessions,
            cost,
            task_costs,
            agents,
        })
    }

    /// First and last message timestamps per agent session, from the
    /// store scope.
    async fn agent_times(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, (i64, i64)>, Box<dyn Error>> {
        let mut times = HashMap::new();
        if ids.is_empty() {
            return Ok(times);
        }
        let ctx = ContextBuilder::new(Some(Arc::clone(&self.store)))
            .build()
            .await;
        let in_list = ids
            .iter()
            .map(|id| format!("'{}'", id.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT session_id, MIN(timestamp), MAX(timestamp) FROM message \
             WHERE session_id IN ({in_list}) GROUP BY session_id"
        );
        for batch in &query(&ctx, &sql).await? {
            let sessions = column::<StringArray>(batch, 0);
            let firsts = column::<TimestampMillisecondArray>(batch, 1);
            let lasts = column::<TimestampMillisecondArray>(batch, 2);
            for i in 0..batch.num_rows() {
                if firsts.is_valid(i) && lasts.is_valid(i) {
                    times.insert(
                        sessions.value(i).to_string(),
                        (firsts.value(i), lasts.value(i)),
                    );
                }
            }
        }
        Ok(times)
    }

    /// A session's project as its driver displays it; the stored
    /// name when the driver is unknown.
    fn project_display(&self, driver: &str, projects: &StringArray, i: usize) -> String {
        if !projects.is_valid(i) {
            return String::new();
        }
        let name = driver.split_once(' ').map_or(driver, |(name, _)| name);
        match self.registry.for_name(name) {
            Some(driver) => driver.format_project(projects.value(i), 60),
            None => projects.value(i).to_string(),
        }
    }
}

/// Notes, issues, per-session counts, agents, and costs of a scan,
/// as the stored loader and the live refresh read them.
struct ScanResults {
    notes: Vec<NoteItem>,
    issues: Vec<IssueItem>,
    sessions: Vec<SessionCounts>,
    cost: Option<ScanCost>,
    task_costs: Vec<TaskCost>,
    agents: Vec<TaskAgent>,
}

impl ScanResults {
    fn into_event(self) -> scan_view::Event {
        scan_view::Event::Results {
            notes: self.notes,
            issues: self.issues,
            sessions: self.sessions,
            cost: self.cost,
            task_costs: self.task_costs,
            agents: self.agents,
        }
    }
}

/// Show the progress view over a running scan. Runner events arrive
/// on `events`; the first, `Started`, names the scan and its tasks
/// and is what the view's model is built from. Task starts, stops,
/// and progress become status snapshots; task output becomes log
/// lines; notes, issues, and agents are re-read from the scan
/// directory once a second and from the store once the scan is
/// applied. Closing the view mid-scan cancels the run.
async fn drive_view(
    mut events: UnboundedReceiver<Event>,
    store: Arc<Mutex<Store>>,
    cancel: CancellationToken,
) -> io::Result<()> {
    let Some(Event::Started { id, tasks }) = events.recv().await else {
        // The runner failed before planning; the caller reports it
        return Ok(());
    };
    let layout = ScanDirLayout::new(scans_dir().join(&id));
    let host = Arc::new(StoreHost {
        store,
        registry: DriverRegistry::builtin(),
        live: Some(layout.clone()),
    });
    let sessions = {
        let ctx = host.scoped(ScanScope::scan_dir(layout.root())).await;
        host.scan_sessions(&ctx)
            .await
            .map_err(|e| io::Error::other(format!("reading the scan's sessions: {e}")))?
    };
    let task_ids: Vec<TaskId> = tasks
        .into_iter()
        .map(|(scanner, task)| TaskId { scanner, task })
        .collect();
    let mut model = ScanModel::new(ScanSetup {
        tasks: task_ids,
        sessions,
    });
    model.scan_id = short_uuid(&id).to_string();
    model.log_key = Some(id.clone());

    let (view_tx, view_rx) = unbounded_channel();
    let done = Arc::new(AtomicBool::new(false));
    let poll = tokio::spawn({
        let host = Arc::clone(&host);
        let tx = view_tx.clone();
        let done = Arc::clone(&done);
        let root = layout.root().to_path_buf();
        async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if done.load(Ordering::Relaxed) {
                    return;
                }
                let ctx = host.scoped(ScanScope::scan_dir(&root)).await;
                let event = match host.load_results(&ctx).await {
                    Ok(results) => results.into_event(),
                    Err(e) => scan_view::Event::Log(format!("results refresh failed: {e}")),
                };
                send_view_event(&tx, event);
            }
        }
    });

    let total = model.total;
    let forward_host = Arc::clone(&host);
    let forward = async {
        let mut status = LiveStatus::new(total);
        while let Some(event) = events.recv().await {
            match event {
                Event::Started { .. } => {}
                Event::TaskStarted { scanner, task } => {
                    status.start(TaskId { scanner, task });
                    send_view_event(&view_tx, status.snapshot());
                }
                Event::TaskFinished {
                    scanner,
                    task,
                    status: task_status,
                    error,
                } => {
                    let id = TaskId { scanner, task };
                    if task_status == gage_store::TaskStatus::Failed {
                        send_view_event(
                            &view_tx,
                            scan_view::Event::Failed {
                                scanner: id.scanner.clone(),
                                task: id.task.clone(),
                                message: error.unwrap_or_default(),
                            },
                        );
                    }
                    status.finish(&id);
                    send_view_event(&view_tx, status.snapshot());
                }
                Event::TaskWaiting {
                    scanner,
                    task,
                    waiting,
                } => {
                    status.waiting(&TaskId { scanner, task }, waiting);
                    send_view_event(&view_tx, status.snapshot());
                }
                Event::Output(TaskOutput {
                    scanner,
                    task,
                    output,
                }) => match output {
                    Output::Progress { pos, total } => {
                        status.progress(&TaskId { scanner, task }, pos, total);
                        send_view_event(&view_tx, status.snapshot());
                    }
                    Output::Print(text) | Output::Println(text) => send_view_event(
                        &view_tx,
                        scan_view::Event::Log(format!("{scanner}:{task}: {text}")),
                    ),
                    // Log records are in the scan's `records`, shown by `l`
                    Output::Log { .. } => {}
                    // Folded by the runner into `TaskWaiting`
                    Output::AgentPool(_) => {}
                },
                Event::Scan(ScanOutput::Out(text) | ScanOutput::Err(text)) => {
                    send_view_event(&view_tx, scan_view::Event::Log(text.trim_end().to_string()));
                }
                Event::Warning {
                    scanner,
                    task,
                    message,
                } => send_view_event(
                    &view_tx,
                    scan_view::Event::Warning {
                        scanner,
                        task,
                        message,
                    },
                ),
                // Every task is terminal; the apply that follows moves
                // the scan directory into the store, so the poll stops
                // reading it
                Event::Summary { .. } => done.store(true, Ordering::Relaxed),
            }
        }
        // The runner returned: the scan is applied, or it failed. One
        // final read from the store makes the view current.
        done.store(true, Ordering::Relaxed);
        poll.abort();
        if let Err(e) = poll.await
            && !e.is_cancelled()
        {
            panic!("results poll joined cleanly: {e}");
        }
        let ctx = forward_host.scoped(ScanScope::stored(&id)).await;
        let event = match forward_host.load_results(&ctx).await {
            Ok(results) => results.into_event(),
            Err(e) => scan_view::Event::Log(format!("results refresh failed: {e}")),
        };
        send_view_event(&view_tx, event);
        send_view_event(&view_tx, scan_view::Event::Finished);
    };
    let run_cancel = cancel.clone();
    let view = scan_view::run(model, view_rx, move || run_cancel.cancel(), host);
    let ((), view_result) = tokio::join!(forward, view);
    // Closing the view mid-scan stops the run; after the scan
    // completes this is a no-op
    cancel.cancel();
    view_result.map_err(|e| io::Error::other(format!("progress view: {e}")))
}

/// The tasks on workers and the counts the view's status snapshot
/// carries, kept in step with the runner's events.
struct LiveStatus {
    total: usize,
    finished: usize,
    running: Vec<RunningTask>,
}

impl LiveStatus {
    fn new(total: usize) -> Self {
        Self {
            total,
            finished: 0,
            running: Vec::new(),
        }
    }

    fn start(&mut self, id: TaskId) {
        self.running.push(RunningTask {
            id,
            progress: None,
            pool_blocked: false,
            stopwatch: Stopwatch::started(),
        });
    }

    fn finish(&mut self, id: &TaskId) {
        self.running.retain(|r| r.id != *id);
        self.finished += 1;
    }

    fn progress(&mut self, id: &TaskId, pos: u64, total: u64) {
        if let Some(task) = self.running.iter_mut().find(|r| r.id == *id) {
            task.progress = Some((pos, total));
        }
    }

    /// The task is blocked on the agent pool, or has resumed. The
    /// working stopwatch stops over a blocked spell.
    fn waiting(&mut self, id: &TaskId, waiting: bool) {
        if let Some(task) = self.running.iter_mut().find(|r| r.id == *id) {
            task.pool_blocked = waiting;
            task.stopwatch.set_running(!waiting);
        }
    }

    fn snapshot(&self) -> scan_view::Event {
        scan_view::Event::Status {
            total: self.total,
            progress: self.finished,
            running: self.running.clone(),
        }
    }
}

/// Deliver a runner event to the view bridge. A send fails only once
/// the bridge has dropped its receiver, which happens after the view
/// has closed; an event then has no reader.
fn send_runner_event(tx: &UnboundedSender<Event>, event: Event) {
    if tx.send(event).is_err() {}
}

/// Deliver an event to the view. A send fails only once the view has
/// closed its receiver, after which an event has no reader.
fn send_view_event(tx: &UnboundedSender<scan_view::Event>, event: scan_view::Event) {
    if tx.send(event).is_err() {}
}

/// An agent's view entry from its record.
/// An agent row as the view shows it. A row without a result is an
/// agent still running.
fn agent_item(
    session_id: &str,
    native_id: Option<&str>,
    is_error: Option<bool>,
    cost: Option<f64>,
) -> AgentItem {
    AgentItem {
        session_id: session_id.to_string(),
        native_id: native_id.map(str::to_string),
        state: match is_error {
            None => AgentState::Running,
            Some(true) => AgentState::Error,
            Some(false) => AgentState::Done,
        },
        cost,
        started_ms: None,
        ended_ms: None,
    }
}

/// Status display strings: the long form `closed (completed)` and
/// the table cell, which is the reason when there is one.
fn status_cells(status: &str, reason: Option<&str>) -> (String, String) {
    match reason {
        Some(r) => (format!("{status} ({r})"), r.to_string()),
        None => (status.to_string(), status.to_string()),
    }
}

/// A note's value text: the text value, or the JSON value pretty
/// printed.
fn note_value(values: &StringArray, texts: &StringArray, i: usize) -> String {
    if texts.is_valid(i) {
        return texts.value(i).to_string();
    }
    match serde_json::from_str::<serde_json::Value>(values.value(i)) {
        Ok(v) => serde_json::to_string_pretty(&v).unwrap(),
        Err(_) => values.value(i).to_string(),
    }
}

/// The session id a `session:` target URL names
fn target_session(target: &str) -> Option<String> {
    let parsed = gage_store::url::parse(target).ok()?;
    (parsed.scheme == "session").then(|| parsed.body.to_string())
}

fn elapsed(
    started: &TimestampMillisecondArray,
    stopped: &TimestampMillisecondArray,
    i: usize,
) -> Option<Duration> {
    (started.is_valid(i) && stopped.is_valid(i)).then(|| {
        Duration::from_millis(stopped.value(i).saturating_sub(started.value(i)).max(0) as u64)
    })
}

fn timestamp_display(col: &TimestampMillisecondArray, i: usize) -> String {
    if col.is_valid(i) {
        gage_core::datetime::ms_to_iso8601(col.value(i))
    } else {
        String::new()
    }
}

fn string_or_empty(col: &StringArray, i: usize) -> String {
    if col.is_valid(i) {
        col.value(i).to_string()
    } else {
        String::new()
    }
}

async fn query(ctx: &SessionContext, sql: &str) -> Result<Vec<RecordBatch>, Box<dyn Error>> {
    Ok(ctx.sql(sql).await?.collect().await?)
}

fn delete(args: ScanDeleteArgs) -> Result<(), CliError> {
    let store = open_store("gage scan delete")?;
    let scans = ScanStore::from(&store);

    // Resolve every argument before writing anything, so one bad
    // argument leaves the store untouched
    let mut ids: Vec<String> = Vec::with_capacity(args.ids.len());
    let mut errors = 0;
    for prefix in &args.ids {
        match scans.get(prefix) {
            Ok(record) => ids.push(record.id),
            Err(e) => {
                eprintln!("gage scan delete: {e}");
                errors += 1;
            }
        }
    }
    if errors > 0 {
        return Err(CliError::exit(1));
    }

    let total = ids.len();
    dialog::run("Delete scan runs", || {
        dialog::step_list("Scan runs", ids.iter().map(|id| short_uuid(id).to_string()))?;

        cli::log::remark("Notes and issues that no other scan run or issue uses are deleted")?;
        cli::log::remark("Agent sessions that no dataset or share holds are deleted")?;
        dialog::confirm_irreversible(args.yes)?;

        let mut deleted = 0;
        let mut counts = CascadeCounts::default();
        for id in &ids {
            match scans.delete_cascade(id) {
                Ok(d) => {
                    deleted += 1;
                    counts.notes += d.notes.len();
                    counts.issues += d.issues.len();
                    counts.notes_kept += d.notes_kept.len();
                    counts.issues_kept += d.issues_kept.len();
                    counts.agent_sessions += d.agent_sessions.len();
                    counts.agent_sessions_kept += d.agent_sessions_kept.len();
                }
                Err(e) => cli::log::warning(format!("{}: {e}", short_uuid(id)))?,
            }
        }
        if deleted < total {
            return Err(dialog::partial("Deleted", deleted, total, "scan run"));
        }
        Ok(delete_outro(deleted, &counts).into())
    })
}

/// The notes, issues, and agent sessions a delete of scan runs
/// tombstoned and kept.
#[derive(Default)]
struct CascadeCounts {
    notes: usize,
    issues: usize,
    notes_kept: usize,
    issues_kept: usize,
    agent_sessions: usize,
    agent_sessions_kept: usize,
}

fn delete_outro(deleted: usize, counts: &CascadeCounts) -> String {
    let mut outro = format!(
        "Deleted {}, {}, {}, {}",
        count(deleted, "scan run"),
        count(counts.notes, "note"),
        count(counts.issues, "issue"),
        count(counts.agent_sessions, "agent session")
    );
    if counts.notes_kept + counts.issues_kept > 0 {
        outro.push_str(&format!(
            "; kept {}, {} used by other scan runs or issues",
            count(counts.notes_kept, "note"),
            count(counts.issues_kept, "issue")
        ));
    }
    if counts.agent_sessions_kept > 0 {
        outro.push_str(&format!(
            "; kept {} held by datasets or shares",
            count(counts.agent_sessions_kept, "agent session")
        ));
    }
    outro
}

async fn run_scan(args: ScanRunArgs) -> Result<(), CliError> {
    let registry = ScannerRegistry::load();
    let store = open_store("gage scan")?;
    let config = Config::load().context("gage scan")?;

    // The dialog settles the inputs and builds the dataset; the scan
    // itself runs after it, under the progress view or headless
    let mut prep: Option<ScanPrep> = None;
    dialog::run_async("Scan sessions", || {
        prepare_scan_dialog(args, &registry, &config, &store, &mut prep)
    })
    .await?;
    // A declined confirmation leaves nothing to run
    let Some(prep) = prep else {
        return Ok(());
    };
    run_prepared(prep, &store).await
}

/// Everything the dialog settled for the run.
struct ScanPrep {
    compiled: Vec<CompiledScanner>,
    scan_id: String,
    /// The commit of the dataset to scan; `None` for a run without one
    dataset_sha: Option<String>,
    jobs: usize,
    agent_jobs: usize,
    invalidate: bool,
    ignore_missing_attachments: bool,
    ignore_missing_harness: bool,
    /// The tag for the scan run, checked before the run starts
    tag: Option<String>,
    force_tag: bool,
    /// The progress view is shown; headless otherwise
    progress_ui: bool,
}

/// A chosen session set for the scan: an existing dataset, a new
/// dataset to be built from the resolved sessions, or none. `Reuse`
/// and `None` carry everything needed to preview the plan; `New`
/// carries the sessions resolved from `select_sessions` before any
/// dataset is written.
enum DatasetPlan {
    Reuse {
        id: String,
        commit_sha: String,
        session_count: usize,
    },
    New {
        selected: Selected,
    },
    None,
}

/// The sessions a new dataset is built from.
enum Selected {
    /// Native ids in a source; `None` is the default source
    Native {
        source: Option<String>,
        ids: Vec<String>,
    },
    /// Ids of sessions in the store
    Stored { ids: Vec<String> },
    /// Ids of sessions the store holds as fetched from a remote
    StoredRemote { remote: String, ids: Vec<String> },
}

impl Selected {
    fn ids(&self) -> &[String] {
        match self {
            Selected::Native { ids, .. }
            | Selected::Stored { ids }
            | Selected::StoredRemote { ids, .. } => ids,
        }
    }
}

/// Session-axis window prompt choices.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Window {
    Today,
    Days(u32),
    All,
}

async fn prepare_scan_dialog(
    mut args: ScanRunArgs,
    registry: &ScannerRegistry,
    config: &Config,
    store: &Store,
    prep: &mut Option<ScanPrep>,
) -> Result<dialog::DialogResult, DialogError> {
    // Scanner selection: -s (a registry name or a path), -g, or an
    // interactive multi-select when the user supplied neither. No
    // scanner runs unless it is selected, so -y requires one of them.
    // The resolved specs borrow the values, which must outlive the
    // dataset prompt's mutable use of `args`
    let scanner_specs = args.scanners.clone();
    let selected = scanner_spec::resolve(registry, &scanner_specs).map_err(DialogError::Failed)?;
    let (group_names, prompted) = resolve_group_names(&args, &selected, registry, config)?;
    let mut scanners: Vec<Scanner<'_>> = Vec::new();
    for resolved in &selected {
        scanners.push(
            resolved
                .scanner(&config.scanners)
                .map_err(DialogError::Failed)?,
        );
    }
    for name in &group_names {
        let def = registry
            .get_def(name)
            .expect("group members come from the registry");
        let scanner = Scanner::from_spec(def, &config.scanners, None, name)
            .map_err(|e| DialogError::Failed(format!("{e}")))?;
        scanners.push(scanner);
    }
    // The multi-select has already displayed the user's choice;
    // the preview is for pinned/defaulted selections only.
    if !prompted {
        preview_scanners(&scanners)?;
    }

    // Session / dataset axis: either reuse, mint from a selection,
    // or none. The plan is a preview only; nothing is written until
    // after the confirmation.
    let plan = resolve_dataset_plan(&mut args, store).await?;
    preview_dataset(&plan, store).await?;

    // A tag that cannot be added is reported before anything is
    // written
    if let Some(name) = &args.tag {
        TagStore::from(store)
            .check_available(name, args.force_tag)
            .map_err(|e| match e {
                StoreError::TagExists { .. } => {
                    DialogError::Failed(format!("{e} (use --force-tag to move it)"))
                }
                e => DialogError::Failed(e.to_string()),
            })?;
        cli::log::step(format!("Tag\n{}", style(name).dim()))?;
    }

    // Preflight: compile every selected scanner before any task runs.
    let mut compiled: Vec<CompiledScanner> = Vec::new();
    let mut errors = 0;
    for result in scanners.iter().map(gage_scan::compile) {
        match result {
            Ok(c) => compiled.push(c),
            Err(e) => {
                cli::log::error(format!("{e}"))?;
                errors += 1;
            }
        }
    }
    if errors > 0 {
        return Err(DialogError::Failed(
            "Scan not started due to scanner errors".to_string(),
        ));
    }

    // Confirmation.
    dialog::confirm(args.yes, true)?;

    if let DatasetPlan::New { selected } = &plan
        && selected.ids().is_empty()
    {
        return Err(DialogError::Failed(
            "No sessions matched the selection".to_string(),
        ));
    }
    let progress_ui = !args.no_progress && io::stdout().is_terminal();
    // Minted before the dataset so the dataset can record its scan
    let scan_id = new_uuid();
    let (dataset_sha, outro) =
        materialize_dataset(plan, &scan_id, store, &compiled, progress_ui).await?;
    *prep = Some(ScanPrep {
        compiled,
        scan_id,
        dataset_sha,
        jobs: args.jobs,
        agent_jobs: args.agent_jobs,
        invalidate: args.invalidate,
        ignore_missing_attachments: args.ignore_missing_attachments,
        ignore_missing_harness: args.ignore_missing_harness,
        tag: args.tag,
        force_tag: args.force_tag,
        progress_ui,
    });
    Ok(outro.into())
}

/// Run the prepared scan, headless or under the progress view, and
/// print its summary line. A canceled scan or one with a failed task
/// exits with status 1.
async fn run_prepared(prep: ScanPrep, store: &Store) -> Result<(), CliError> {
    // Ctrl+C cancels the run; the scan applies what ran. Once tokio
    // has taken the signal, a second Ctrl+C during apply has no
    // effect.
    let cancel = crate::panic_token().child_token();
    let signal_task = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => cancel.cancel(),
                _ = cancel.cancelled() => {}
            }
        })
    };

    let scan_config = ScanConfig {
        id: &prep.scan_id,
        scans_dir: &scans_dir(),
        gage_version: crate::VERSION,
        dataset: prep.dataset_sha.as_deref(),
        jobs: prep.jobs,
        agent_jobs: prep.agent_jobs,
        drivers: Arc::new(source::driver_registry()),
        cache_root: None,
        invalidate: prep.invalidate,
        ignore_missing_attachments: prep.ignore_missing_attachments,
        ignore_missing_harness: prep.ignore_missing_harness,
    };
    let result = if !prep.progress_ui {
        // Headless: scanner output streams to stdout as it happens,
        // unprefixed. Gage's own status lines — scan start, each task's
        // start and end — go to stderr, the stream the dialog outro used.
        let mut task_starts: HashMap<String, Instant> = HashMap::new();
        gage_scan::scan(
            store,
            &scan_config,
            &prep.compiled,
            &cancel,
            |event| match event {
                Event::Output(TaskOutput { output, .. }) => match output {
                    Output::Print(s) => print!("{s}"),
                    Output::Println(s) => println!("{s}"),
                    Output::Log { .. } | Output::Progress { .. } | Output::AgentPool(_) => {}
                },
                Event::Scan(ScanOutput::Out(s)) => print!("{s}"),
                Event::Scan(ScanOutput::Err(s)) => eprint!("{s}"),
                Event::Started { id, tasks } => {
                    eprintln!(
                        "Scan {} started: {}",
                        short_uuid(&id),
                        count(tasks.len(), "task")
                    );
                }
                // A snapshot for the progress view
                Event::TaskWaiting { .. } | Event::Summary { .. } => {}
                Event::Warning {
                    scanner,
                    task,
                    message,
                } => eprintln!("warning: task {scanner}:{task} {message}"),
                Event::TaskStarted { scanner, task } => {
                    task_starts.insert(format!("{scanner}:{task}"), Instant::now());
                    eprintln!("Task {scanner}:{task} started");
                }
                Event::TaskFinished {
                    scanner,
                    task,
                    status,
                    ..
                } => {
                    let label = format!("{scanner}:{task}");
                    match task_starts.remove(&label) {
                        Some(started) => eprintln!(
                            "Task {label} {} in {}",
                            status.as_str(),
                            fmt_duration(started.elapsed())
                        ),
                        None => eprintln!("Task {label} {}", status.as_str()),
                    }
                }
            },
        )
        .await
    } else {
        // The progress view reads the scan through its own store
        // handle: the runner's stays free for the tasks and the apply
        let view_store = Store::open(&gage_store::store_path()).context("gage scan")?;
        let (tx, rx) = unbounded_channel();
        let scan_fut =
            gage_scan::scan(store, &scan_config, &prep.compiled, &cancel, move |event| {
                send_runner_event(&tx, event)
            });
        let view_fut = drive_view(rx, Arc::new(Mutex::new(view_store)), cancel.clone());
        let (result, view_result) = tokio::join!(scan_fut, view_fut);
        view_result.context("gage scan")?;
        result
    };
    io::stdout().flush().unwrap();
    cancel.cancel();
    signal_task.await.unwrap();

    let outcome = result.map_err(|e| match e {
        ScanError::MissingAttachments(_) => CliError::message(format!(
            "gage scan: {e}\ngage scan: use --ignore-missing-attachments to run anyway"
        )),
        e => CliError::from(anyhow::Error::new(e).context("gage scan")),
    })?;
    let shown_id = styled_scan_id(store, &outcome.id);
    eprintln!("{}", summary_line(&shown_id, &outcome.attrs));
    if let Some(name) = &prep.tag {
        let added = TagStore::from(store)
            .add(name, &outcome.id, prep.force_tag)
            .context("gage scan")?;
        match added.previous_id {
            Some(previous) => eprintln!(
                "Moved tag {name} from {} to scan {shown_id}",
                short_uuid(&previous)
            ),
            None => eprintln!("Tagged scan {shown_id} as {name}"),
        }
    }
    if outcome.attrs.canceled || outcome.attrs.tasks.failed > 0 {
        return Err(CliError::exit(1));
    }
    Ok(())
}

/// The registry scanners selected by group: `-g`, or an interactive
/// multi-select when the user supplied no scanner input at all, which
/// `-y` cannot answer. A scanner already selected by `-s` is left out.
/// Returns `(names, prompted)` where `prompted` is true when the
/// selection came from the multi-select so the caller can skip its
/// own preview.
fn resolve_group_names(
    args: &ScanRunArgs,
    selected: &[ResolvedSpec<'_>],
    registry: &ScannerRegistry,
    config: &Config,
) -> Result<(Vec<String>, bool), DialogError> {
    let s_bare: Vec<&str> = selected
        .iter()
        .map(|r| r.source.def().name.as_str())
        .collect();

    let mut group_names: Vec<String> = Vec::new();
    for group in &args.groups {
        let members: Vec<&str> = registry
            .group_members(group)
            .into_iter()
            .filter(|d| config.is_scanner_enabled(&d.name))
            .map(|d| d.name.as_str())
            .collect();
        if members.is_empty() {
            return Err(DialogError::Failed(format!(
                "No scanners for group '{group}'"
            )));
        }
        for name in members {
            if !group_names.iter().any(|n| n == name) {
                group_names.push(name.to_string());
            }
        }
    }

    let no_scanner_input = args.scanners.is_empty() && args.groups.is_empty();
    let mut prompted = false;
    if no_scanner_input {
        if registry.list_enabled(config).is_empty() {
            return Err(DialogError::Failed(NO_SCANNERS.to_string()));
        }
        if args.yes {
            return Err(DialogError::Failed(NO_SCANNER_SELECTED.to_string()));
        } else {
            let selected = prompt_scanner_multiselect(registry, config)?;
            if selected.is_empty() {
                return Err(DialogError::Failed("No scanners selected".to_string()));
            }
            for name in selected {
                group_names.push(name);
            }
            prompted = true;
        }
    }

    // -s wins over -g on name collision.
    let group_names: Vec<String> = group_names
        .into_iter()
        .filter(|g| !s_bare.contains(&g.as_str()))
        .collect();
    Ok((group_names, prompted))
}

/// The failure of a scan that names no scanner when Gage finds none
const NO_SCANNERS: &str = "No scanners found. Install one with `gage scanner install`; \
     `gage scanner search` shows what can be installed";

/// The failure of a scan under `--yes` that names no scanner
const NO_SCANNER_SELECTED: &str = "No scanner selected; use --scanner or --group";

/// Multi-select over enabled scanners, none selected to begin with.
/// The hint shown for each item is the first line of the scanner's
/// description.
fn prompt_scanner_multiselect(
    registry: &ScannerRegistry,
    config: &Config,
) -> Result<Vec<String>, DialogError> {
    let mut defs = registry.list_enabled(config);
    defs.sort_by_key(|def| def.display_name());
    let mut prompt = cli::multiselect("Scanners");
    for (i, def) in defs.iter().enumerate() {
        let hint = def.description.lines().next().unwrap_or("").to_string();
        prompt = prompt.item(i, def.display_name().to_string(), hint);
    }
    let indices: Vec<usize> = prompt.interact()?;
    Ok(indices
        .into_iter()
        .map(|i| {
            defs.get(i)
                .expect("selected index points into defs")
                .name
                .clone()
        })
        .collect())
}

fn preview_scanners(scanners: &[Scanner<'_>]) -> Result<(), DialogError> {
    let lines: String = scanners
        .iter()
        .map(|s| format!("\n{}", style(s.def.display_name()).dim()))
        .collect();
    cli::log::step(format!("Scanners{lines}"))?;
    Ok(())
}

/// Decide what the scan's dataset will be. Reuses `--dataset`,
/// honors `--no-dataset`, otherwise prompts the session axis under
/// an empty-and-not-`-y` call and runs `select_sessions` for the
/// final session list: stored sessions under `--stored`, native
/// sessions in `--native` otherwise.
async fn resolve_dataset_plan(
    args: &mut ScanRunArgs,
    store: &Store,
) -> Result<DatasetPlan, DialogError> {
    if args.no_dataset {
        return Ok(DatasetPlan::None);
    }
    if let Some(prefix) = args.dataset.as_deref() {
        let record = DatasetStore::from(store)
            .get(prefix)
            .map_err(|e| DialogError::Failed(format!("--dataset {prefix}: {e}")))?;
        let members = DatasetStore::from(store)
            .sessions_list(&record.id)
            .map_err(|e| DialogError::Failed(format!("--dataset {prefix}: {e}")))?;
        return Ok(DatasetPlan::Reuse {
            id: record.id,
            commit_sha: record.commit_sha,
            session_count: members.len(),
        });
    }

    if args.sessions.is_empty() && args.filter.is_empty() && !args.yes {
        prompt_session_axis(&mut args.filter)?;
    }
    let remote_store = match args.stored_remote.as_deref() {
        Some(remote) => Some(open_stored_remote(store, remote)?),
        None => None,
    };
    let select = match &remote_store {
        Some(remote_store) => SessionSelect::Stored(remote_store),
        None if args.stored => SessionSelect::Stored(store),
        None => SessionSelect::Native(args.native.as_deref()),
    };
    let ids = select_sessions(select, &args.sessions, &args.filter)
        .await
        .map_err(SessionSelectError::into_dialog_error)?;
    let selected = match &args.stored_remote {
        Some(remote) => Selected::StoredRemote {
            remote: remote.clone(),
            ids,
        },
        None if args.stored => Selected::Stored { ids },
        None => Selected::Native {
            source: args.native.clone(),
            ids,
        },
    };
    Ok(DatasetPlan::New { selected })
}

/// What `store` holds of the remote `remote`, opened as a store of
/// its own that is read and never written.
fn open_stored_remote(store: &Store, remote: &str) -> Result<Store, DialogError> {
    Store::open_stored_remote(store.path(), store.cache_root(), remote)
        .map_err(|e| DialogError::Failed(format!("--stored-remote {remote}: {e}")))
}

fn prompt_session_axis(filter: &mut SessionFilterArgs) -> Result<(), DialogError> {
    let window = cli::select("Timeframe")
        .item(Window::Today, "Today", "")
        .item(Window::Days(7), "This week", "")
        .item(Window::Days(30), "30 days", "")
        .item(Window::All, "All available", "")
        .initial_value(Window::Days(30))
        .interact()?;
    match window {
        Window::Today => filter.since = Some(since_local_midnight()),
        Window::Days(n) => filter.since = Some(Duration::from_secs(u64::from(n) * 86_400)),
        Window::All => {
            // "All available" implies no session cap; the limit
            // prompt is skipped.
            filter.all = true;
            return Ok(());
        }
    }
    let limit = cli::select("Session limit")
        .item(Some(20_usize), "20", "")
        .item(Some(50_usize), "50", "")
        .item(Some(100_usize), "100", "")
        .item(None, "All available", "")
        .initial_value(Some(20_usize))
        .interact()?;
    filter.limit = limit;
    Ok(())
}

async fn preview_dataset(plan: &DatasetPlan, store: &Store) -> Result<(), DialogError> {
    match plan {
        DatasetPlan::Reuse {
            id, session_count, ..
        } => {
            let line = format!("{} ({})", short_uuid(id), count(*session_count, "session"));
            cli::log::step(format!("Dataset\n{}", style(line).dim()))?;
        }
        DatasetPlan::New {
            selected: Selected::Native { source, ids },
        } => {
            let registry = source::driver_registry();
            let (driver, spec) = source::resolve_source(&registry, source.as_deref())
                .map_err(DialogError::Failed)?;
            dialog::step_value("Source", source::describe_source(driver.as_ref(), &spec))?;
            let lines = native_session_lines(source.as_deref(), ids)
                .await
                .map_err(|e| DialogError::Failed(format!("{e}")))?;
            preview_sessions(&lines, IdKind::Native, None)?;
        }
        DatasetPlan::New {
            selected: Selected::Stored { ids },
        } => {
            let lines =
                stored_session_lines(store, ids).map_err(|e| DialogError::Failed(e.to_string()))?;
            preview_sessions(&lines, IdKind::Gage, None)?;
        }
        DatasetPlan::New {
            selected: Selected::StoredRemote { remote, ids },
        } => {
            dialog::step_value("Remote", remote)?;
            let lines = stored_session_lines(&open_stored_remote(store, remote)?, ids)
                .map_err(|e| DialogError::Failed(e.to_string()))?;
            preview_sessions(&lines, IdKind::Gage, None)?;
        }
        DatasetPlan::None => {
            dialog::step_none("Dataset")?;
        }
    }
    Ok(())
}

/// The commit of the dataset to scan: the reused dataset's, or that
/// of a new dataset built from the selected sessions and prepared by
/// the attach tasks of `scanners`, so the scan links a commit that
/// holds the attachments. A new dataset records `scan_id` as its
/// origin. The build renders through an `AddView`: a progress bar
/// under `progress`, every outcome line otherwise. Returns the commit
/// with the dialog's closing line, which announces the scan.
async fn materialize_dataset(
    plan: DatasetPlan,
    scan_id: &str,
    store: &Store,
    scanners: &[CompiledScanner],
    progress: bool,
) -> Result<(Option<String>, String), DialogError> {
    match plan {
        DatasetPlan::None => Ok((None, "Starting scan without a dataset".to_string())),
        DatasetPlan::Reuse {
            id,
            commit_sha,
            session_count,
        } => Ok((
            Some(commit_sha),
            format!(
                "Starting scan of dataset {} ({})",
                short_uuid(&id),
                count(session_count, "session")
            ),
        )),
        DatasetPlan::New { selected } => {
            let origin = DatasetOrigin::Scan(scan_id.to_string());
            let id = cmd_dataset::create_dataset(store, Some(&origin))
                .map_err(|e| DialogError::Failed(e.to_string()))?;
            let mut view = AddView::with_progress(progress);
            match selected {
                Selected::Native { source, ids } => {
                    cmd_dataset::add_native_to_dataset(
                        store,
                        &id,
                        source.as_deref(),
                        &ids,
                        None,
                        &mut |event| view.on(event),
                    )
                    .map_err(DialogError::Failed)?;
                }
                Selected::Stored { ids } => {
                    let sessions = SessionStore::from(store);
                    let records = ids
                        .iter()
                        .map(|id| sessions.get(id))
                        .collect::<Result<Vec<SessionRecord>, _>>()
                        .map_err(|e| DialogError::Failed(e.to_string()))?;
                    link_stored(store, &id, &records, &mut |event| view.on(event))?;
                }
                Selected::StoredRemote { remote, ids } => {
                    let fetched = open_stored_remote(store, &remote)?;
                    let sessions = SessionStore::from(&fetched);
                    let records = ids
                        .iter()
                        .map(|id| sessions.get(id))
                        .collect::<Result<Vec<SessionRecord>, _>>()
                        .map_err(|e| DialogError::Failed(e.to_string()))?;
                    link_fetched(store, &id, &records, &mut |event| view.on(event))?;
                }
            }
            let placed = view.finish()?;
            scanner_attach::attach_for_scanners(store, &id, scanners).await?;
            let commit_sha = DatasetStore::from(store)
                .get(&id)
                .map_err(|e| DialogError::Failed(e.to_string()))?
                .commit_sha;
            Ok((
                Some(commit_sha),
                format!(
                    "Starting scan of dataset {} ({})",
                    short_uuid(&id),
                    count(placed, "session")
                ),
            ))
        }
    }
}

/// The scan's short id, highlighted against the same set a scan id
/// argument resolves against. The summary it appears in prints to
/// stderr, so color is gated on stderr. When the set cannot be read the
/// id is shown plain and the failure goes to stderr.
fn styled_scan_id(store: &Store, id: &str) -> String {
    match store.short_prefix_ids(Some(SCAN_TYPE)) {
        Ok(peers) => s::IdHighlighter::new(peers).for_stderr().short(id),
        Err(e) => {
            eprintln!("warning: reading scan ids: {e}");
            short_uuid(id).to_string()
        }
    }
}

fn open_store(command: &str) -> Result<Store, CliError> {
    let store = Store::open(&gage_store::store_path()).with_context(|| command.to_string())?;
    Ok(store)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use clap::Parser;
    use gage_core::uuid::new_uuid;
    use gage_session::SourceOptions;
    use gage_store::{RemoteRole, RemoteStore, ScanStore, Store};

    use super::*;
    use crate::{Cli, Command};

    /// `--native` and `--stored` select the sessions a scan's dataset
    /// is built from. Each excludes the other and the options that
    /// name an existing dataset or no dataset; the subcommands are
    /// unaffected.
    /// No scanner runs unless it is selected: `--yes` with no scanner
    /// option fails naming the options, and with no scanner to select
    /// the failure names the command that installs one.
    #[test]
    fn a_scan_under_yes_requires_a_scanner_selection() {
        let run_args = |argv: &[&str]| {
            let cli = Cli::try_parse_from([&["gage", "scan"], argv].concat()).unwrap();
            let Command::Scan(ScanArgs { run_args, .. }) = cli.command else {
                panic!("expected a scan run");
            };
            run_args
        };
        let failure = |args: &ScanRunArgs, registry: &ScannerRegistry| match resolve_group_names(
            args,
            &[],
            registry,
            &Config::default(),
        ) {
            Err(DialogError::Failed(message)) => message,
            _ => panic!("the scanner selection did not fail"),
        };
        let tmp = tempfile::tempdir().unwrap();
        let installed = tmp.path().join("installed");
        let none = ScannerRegistry::load_from_roots(&installed, vec![installed.clone()]);
        assert_eq!(failure(&run_args(&["-y"]), &none), NO_SCANNERS);

        let dir = installed.join("ns/one");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("scanner.rn"),
            "pub const SCANNER = #{ name: \"one\", description: \"d\", \
             groups: [\"default\", \"mine\"], tasks: #{} };",
        )
        .unwrap();
        let registry = ScannerRegistry::load_from_roots(&installed, vec![installed.clone()]);
        // The `default` group selects nothing by itself
        assert_eq!(failure(&run_args(&["-y"]), &registry), NO_SCANNER_SELECTED);
        let Ok((names, prompted)) = resolve_group_names(
            &run_args(&["-y", "-g", "mine"]),
            &[],
            &registry,
            &Config::default(),
        ) else {
            panic!("the group did not resolve");
        };
        assert_eq!(names, ["ns/one"]);
        assert!(!prompted);
    }

    #[test]
    fn source_and_stored_scope_the_session_selection() {
        let run_args = |argv: &[&str]| {
            let cli = Cli::try_parse_from([&["gage", "scan"], argv].concat()).unwrap();
            let Command::Scan(ScanArgs {
                command: None,
                run_args,
            }) = cli.command
            else {
                panic!("expected a scan run");
            };
            run_args
        };
        let args = run_args(&["--stored", "abc", "def"]);
        assert!(args.stored);
        assert_eq!(args.sessions, ["abc", "def"]);
        let args = run_args(&["--native", "claude:/tmp/claude", "--since", "7d"]);
        assert_eq!(args.native.as_deref(), Some("claude:/tmp/claude"));
        assert_eq!(args.filter.since, Some(Duration::from_secs(7 * 86_400)));
        let args = run_args(&["-S", "--all"]);
        assert!(args.stored && args.filter.all);
        let args = run_args(&["-N", "codex:", "--all"]);
        assert_eq!(args.native.as_deref(), Some("codex:"));
        let args = run_args(&["--stored-remote", "acme", "abc"]);
        assert_eq!(args.stored_remote.as_deref(), Some("acme"));
        assert_eq!(args.sessions, ["abc"]);
        let args = run_args(&["-R", "acme", "--all"]);
        assert_eq!(args.stored_remote.as_deref(), Some("acme"));
        Cli::try_parse_from(["gage", "scan", "list"]).unwrap();
        for argv in [
            vec!["--native", "claude:/tmp/claude", "--stored"],
            vec!["--native", "claude:/tmp/claude", "--stored-remote", "acme"],
            vec!["--stored", "--stored-remote", "acme"],
            vec!["--stored-remote", "acme", "--dataset", "abc"],
            vec!["--stored-remote", "acme", "--no-dataset", "-y"],
            vec!["--stored", "--dataset", "abc"],
            vec!["--stored", "--no-dataset", "-y"],
            vec!["--native", "claude:/tmp/claude", "--no-dataset"],
            vec!["--native", "claude:/tmp/claude", "--dataset", "abc"],
        ] {
            assert!(
                Cli::try_parse_from([&["gage", "scan"], &argv[..]].concat()).is_err(),
                "{argv:?} parsed"
            );
        }
    }

    /// Write a one-message Claude session `id` under `claude_root` and
    /// add it to `store`.
    fn add_stored(store: &Store, claude_root: &Path, id: &str) -> SessionRecord {
        let project_dir = claude_root.join("projects").join("-w-proj");
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(
            project_dir.join(format!("{id}.jsonl")),
            concat!(
                r#"{"type":"user","uuid":"u1","timestamp":"2025-01-01T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
                "\n",
            ),
        )
        .unwrap();
        let spec = format!("claude:{}", claude_root.display());
        let drivers = source::driver_registry();
        let driver = drivers.resolve_source(&spec).unwrap().0;
        let native_source = driver
            .open_source(SourceOptions::new(&spec).cache_root(claude_root.join("cache")))
            .unwrap();
        let mut native = native_source.open_native(id).unwrap();
        let sessions = SessionStore::from(store);
        let outcome = sessions.add(driver.as_ref(), native.as_mut()).unwrap();
        sessions.at_commit(&outcome.commit_sha).unwrap()
    }

    /// `--stored-remote` selects among the sessions fetched from the
    /// remote and none of the store's own. The scan's dataset is
    /// written to the store, links each selected session at the
    /// commit the remote's tracking ref names, and is withheld from
    /// push and backup. The session gains no ref in the store.
    #[tokio::test]
    async fn a_stored_remote_scan_links_fetched_sessions_into_a_withheld_dataset() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let claude_root = tmp.path().join("claude");
        let theirs = tmp.path().join("theirs.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&theirs).unwrap();
        let fetched = add_stored(
            &Store::open_with_cache_root(&theirs, &cache).unwrap(),
            &claude_root,
            "11111111-2222-3333-4444-555555555555",
        );
        let ours = tmp.path().join("ours.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&ours).unwrap();
        let store = Store::open_with_cache_root(&ours, &cache).unwrap();
        let own = add_stored(&store, &claude_root, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
        RemoteStore::from(&store)
            .add("acme", theirs.to_str().unwrap(), Some(RemoteRole::Mirror))
            .unwrap();

        let run_args = |argv: &[&str]| {
            let cli = Cli::try_parse_from([&["gage", "scan"], argv].concat()).unwrap();
            let Command::Scan(ScanArgs { run_args, .. }) = cli.command else {
                panic!("expected a scan run");
            };
            run_args
        };
        let mut args = run_args(&["--stored-remote", "acme", "--all", "-y"]);
        let Err(DialogError::Failed(unfetched)) = resolve_dataset_plan(&mut args, &store).await
        else {
            panic!("a remote nothing was fetched from was scanned");
        };
        assert!(unfetched.contains("gage fetch acme"), "{unfetched}");

        let fetch = std::process::Command::new("git")
            .arg("-C")
            .arg(&ours)
            .args(["fetch", "--quiet", "acme"])
            .status()
            .unwrap();
        assert!(fetch.success());
        let Ok(plan) = resolve_dataset_plan(&mut args, &store).await else {
            panic!("the fetched sessions were not selected");
        };
        let DatasetPlan::New {
            selected: Selected::StoredRemote { remote, ids },
        } = &plan
        else {
            panic!("expected a selection of fetched sessions");
        };
        assert_eq!(remote, "acme");
        assert_eq!(ids, std::slice::from_ref(&fetched.id));

        let Ok((commit, _)) = materialize_dataset(plan, "SCAN1", &store, &[], false).await else {
            panic!("the dataset was not written");
        };
        let datasets = DatasetStore::from(&store);
        let members = datasets.sessions_at(&commit.unwrap()).unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].commit_sha, fetched.commit_sha);
        let sessions = SessionStore::from(&store);
        assert!(sessions.get(&fetched.id).is_err());
        assert!(sessions.get(&own.id).is_ok());
        let dataset = datasets.query().tips().unwrap().remove(0).id;
        let withheld: Vec<String> = store.withheld_ids().unwrap().into_iter().collect();
        assert_eq!(withheld, [dataset]);
    }

    /// Write a stored scan whose one task ran one agent per entry of
    /// `agents`: the agent's id and its recorded cost, `None` for an
    /// agent record without one.
    fn store_scan(store: &Store, home: &Path, id: &str, agents: &[(&str, Option<f64>)]) {
        let scan = home.join(id).join("scan");
        let write = |path: &str, content: &str| {
            let path = scan.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "attrs.json",
            r#"{"runtime":"gage 1","started":1000,"stopped":1500,"canceled":false,"tasks":{"total":1,"completed":1,"failed":0}}"#,
        );
        write(
            "plan.json",
            r#"{"tasks":[{"task":"local/hello:greet","selected":"explicit","after":[],"unmatched_note_wants":[]}]}"#,
        );
        write(
            "tasks/local/hello/greet/attrs.json",
            r#"{"status":"completed","started":1000,"stopped":1200}"#,
        );
        for (agent, cost) in agents {
            let cost = match cost {
                Some(usd) => format!(r#","cost_usd":{usd}"#),
                None => String::new(),
            };
            write(
                &format!("tasks/local/hello/greet/agents/{agent}/attrs.json"),
                &format!(
                    r#"{{"exit_code":0,"is_error":false,"stop_reason":"end_turn","turns":1,"duration_ms":10{cost}}}"#
                ),
            );
        }
        ScanStore::from(store)
            .create_from_dir(&home.join(id))
            .unwrap();
    }

    /// The Cost column sums a scan's agent spend, marks a total with
    /// an unrecorded agent cost with `+`, shows `unknown` when no
    /// agent has a cost, and shows `$0.00` for a scan that ran no
    /// agent.
    #[tokio::test]
    async fn list_rows_show_each_scans_agent_cost() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &tmp.path().join("cache")).unwrap();
        let ids: Vec<String> = (0..4).map(|_| new_uuid()).collect();
        store_scan(
            &store,
            tmp.path(),
            &ids[0],
            &[("AGENT1", Some(0.5)), ("AGENT2", Some(0.25))],
        );
        store_scan(
            &store,
            tmp.path(),
            &ids[1],
            &[("AGENT3", Some(1.0)), ("AGENT4", None)],
        );
        store_scan(&store, tmp.path(), &ids[2], &[]);
        store_scan(
            &store,
            tmp.path(),
            &ids[3],
            &[("AGENT5", None), ("AGENT6", None)],
        );
        let ctx = ContextBuilder::new(Some(Arc::new(Mutex::new(store))))
            .build()
            .await;

        let rows = list_rows(&ctx, 10, true).await.unwrap();
        let mut costs: Vec<(String, String)> = rows
            .iter()
            .map(|row| {
                (
                    console::strip_ansi_codes(&row[0]).into_owned(),
                    row[6].clone(),
                )
            })
            .collect();
        costs.sort();
        let mut expected = [
            (ids[0].clone(), "$0.75".to_string()),
            (ids[1].clone(), "$1.00+".to_string()),
            (ids[2].clone(), "$0.00".to_string()),
            (ids[3].clone(), "unknown".to_string()),
        ];
        expected.sort();
        assert_eq!(costs, expected);
    }

    /// The Tags column and the picker's tags hold a scan's tag names
    /// in name order, and are empty for a scan without a tag.
    #[tokio::test]
    async fn list_rows_show_each_scans_tags() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &tmp.path().join("cache")).unwrap();
        let tagged = new_uuid();
        let untagged = new_uuid();
        store_scan(&store, tmp.path(), &tagged, &[]);
        store_scan(&store, tmp.path(), &untagged, &[]);
        let tags = TagStore::from(&store);
        tags.add("nightly", &tagged, false).unwrap();
        tags.add("baseline", &tagged, false).unwrap();
        let store = Arc::new(Mutex::new(store));
        let ctx = ContextBuilder::new(Some(Arc::clone(&store))).build().await;

        let rows = list_rows(&ctx, 10, true).await.unwrap();
        let mut listed: Vec<(String, String)> = rows
            .iter()
            .map(|row| {
                (
                    console::strip_ansi_codes(&row[0]).into_owned(),
                    row[9].clone(),
                )
            })
            .collect();
        listed.sort();
        let mut expected = [
            (tagged.clone(), "baseline, nightly".to_string()),
            (untagged.clone(), String::new()),
        ];
        expected.sort();
        assert_eq!(listed, expected);

        let host = StoreHost {
            store,
            registry: source::driver_registry(),
            live: None,
        };
        let mut picked: Vec<(String, String)> = host
            .list_rows()
            .await
            .unwrap()
            .into_iter()
            .map(|row| (row.id, row.tags))
            .collect();
        picked.sort();
        assert_eq!(picked, expected);
    }

    /// The scan view reads a stored scan through SQL the compiler
    /// does not check against the schema. Loading the model runs
    /// every statement of the stored loader.
    #[tokio::test]
    async fn the_view_model_of_a_stored_scan_has_its_tasks_agents_and_cost() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &tmp.path().join("cache")).unwrap();
        let id = new_uuid();
        store_scan(
            &store,
            tmp.path(),
            &id,
            &[("AGENT1", Some(0.5)), ("AGENT2", None)],
        );
        let host = StoreHost {
            store: Arc::new(Mutex::new(store)),
            registry: source::driver_registry(),
            live: None,
        };

        let model = host.load_model(&id).await.unwrap();
        assert_eq!(model.scan_id, short_uuid(&id));
        assert_eq!(model.log_key.as_deref(), Some(id.as_str()));
        assert_eq!((model.total, model.progress, model.errors), (1, 1, 0));
        assert!(model.finished);
        assert_eq!(model.elapsed, Some(Duration::from_millis(500)));
        assert!(model.notes.is_empty() && model.issues.is_empty());
        assert!(model.sessions.is_empty());
        assert_eq!(model.tasks.len(), 1);
        let task = &model.tasks[0];
        assert_eq!(
            (task.id.scanner.as_str(), task.id.task.as_str()),
            ("local/hello", "greet")
        );
        assert!(task.state == TaskState::Completed);
        assert_eq!(task.elapsed, Some(Duration::from_millis(200)));
        let mut agents: Vec<&str> = task.agents.iter().map(|a| a.session_id.as_str()).collect();
        agents.sort();
        assert_eq!(agents, ["AGENT1", "AGENT2"]);
        assert!(task.cost == model.cost && model.cost.is_some());

        let picks = host.list_rows().await.unwrap();
        assert_eq!(picks.len(), 1);
        assert_eq!(picks[0].id, id);
        assert_eq!((picks[0].tasks, picks[0].sessions), (1, 0));
        assert_eq!(picks[0].status, "completed");
    }

    #[test]
    fn delete_outro_reports_what_was_kept_only_when_something_was() {
        let none_kept = CascadeCounts {
            notes: 2,
            issues: 1,
            ..CascadeCounts::default()
        };
        assert_eq!(
            delete_outro(1, &none_kept),
            "Deleted 1 scan run, 2 notes, 1 issue, 0 agent sessions"
        );
        let some_kept = CascadeCounts {
            notes: 2,
            issues: 0,
            notes_kept: 1,
            issues_kept: 3,
            agent_sessions: 4,
            agent_sessions_kept: 1,
        };
        assert_eq!(
            delete_outro(2, &some_kept),
            "Deleted 2 scan runs, 2 notes, 0 issues, 4 agent sessions; kept 1 note, 3 issues used by other scan runs or issues; kept 1 agent session held by datasets or shares"
        );
    }
}
