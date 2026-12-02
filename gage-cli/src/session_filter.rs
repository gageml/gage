//! Shared session-filter surface for commands that operate on more
//! than one session at a time. `SessionFilterArgs` flattens into a
//! subcommand's clap struct next to that command's own positional
//! session list; `select_sessions` turns the two into a concrete
//! list of session ids in a source or in the store.
//!
//! The same struct is used by `session add`, `dataset add`, and
//! `scan`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use clap::Args;
use cliclack as cli;
use console::{Term, style, truncate_str};
use datafusion::arrow::array::{Array, StringArray};
use datafusion::prelude::SessionContext;
use gage_core::style::IdKind;
use gage_core::uuid::short_uuid;
use gage_query::ContextBuilder;
use gage_session::SourceOptions;
use gage_store::{ExternalSessionRecord, SessionRecord, SessionStore, Store, StoreError};
use rand::seq::SliceRandom;

use crate::dialog::{self, DialogError};
use crate::human::count;
use crate::source;

/// Names of the arg fields on this struct, in the order the shared
/// help layout shows them. A wrapping args struct uses this list to
/// make its positional session list conflict with every filter, and
/// to build an `ArgGroup` when at least one selection is required.
pub const FILTER_ARG_NAMES: &[&str] = &["project", "touches", "since", "all", "limit", "sample"];

/// What a `--since` value is and which time of a session it bounds,
/// for the long help of every `--since` option.
pub const SINCE_HELP: &str = "\
SINCE is a duration such as 1h, 30m, or 7d. A stored session is as
recent as its last entry, or as the store's last write of it when
no entry has a time. A native session is as recent as the last
modification of its file.";

/// When a stored session was last active, as an expression over the
/// store's `session` table: the latest entry timestamp its summary
/// records, or the `modified` marker for a session whose summary
/// records none. `modified` alone is when the store last wrote the
/// object, which a rewrite of its metadata moves to the present.
pub const STORED_LAST_ACTIVE: &str = "coalesce(to_timestamp_millis(\
    CAST(json_extract(summary, '$.last_timestamp_ms') AS BIGINT)), modified)";

#[derive(Args)]
pub struct SessionFilterArgs {
    /// Limit sessions to project (path or name)
    ///
    /// PROJECT is a project directory path (absolute, relative, or
    /// ~-prefixed) or a project slug as shown by 'gage session list'.
    #[arg(short = 'p', long, value_name = "PROJECT", allow_hyphen_values = true)]
    pub project: Option<String>,

    /// Limit sessions to a touched directory
    ///
    /// A session touches DIR when it wrote or read a file in DIR or
    /// below it, or when it started in DIR.
    #[arg(long, value_name = "DIR")]
    pub touches: Option<PathBuf>,

    #[arg(
        long,
        value_parser = crate::parse_duration,
        conflicts_with = "all",
        help = "Select sessions active within SINCE",
        long_help = format!("Select sessions active within SINCE\n\n{SINCE_HELP}"),
    )]
    pub since: Option<Duration>,

    /// Select every available session
    #[arg(short, long)]
    pub all: bool,

    /// Select latest N sessions
    ///
    /// Combines with --since to cap the sessions selected from the
    /// window.
    #[arg(
        short = 'n',
        long,
        value_name = "N",
        conflicts_with_all = ["all", "sample"],
    )]
    pub limit: Option<usize>,

    /// Select N sessions at random
    ///
    /// Samples from sessions active in the past 30 days, or the
    /// window given with --since.
    #[arg(short = 'r', long, value_name = "N", conflicts_with = "all")]
    pub sample: Option<usize>,
}

/// Where `select_sessions` reads its sessions. A command that takes
/// `--native` and `--stored` maps them onto these two; a command
/// without `--stored` always selects native sessions.
pub enum SessionSelect<'a> {
    /// Native sessions in a source; `None` is the default source.
    Native(Option<&'a str>),
    /// Sessions in the store.
    Stored(&'a Store),
}

/// The failure modes of `select_sessions`.
#[derive(Debug)]
pub enum SessionSelectError {
    /// One or more positional `sessions` prefixes did not resolve.
    /// The vector holds the per-prefix error text, ready to print
    /// one per line.
    Lookup(Vec<String>),
    /// The `--project` value did not name any recorded project.
    NoProject(String),
    /// Setup failure — the project-corpus query failed, or a required
    /// piece of the environment (cwd) could not be read.
    Setup(String),
}

impl fmt::Display for SessionSelectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lookup(errors) => {
                for (i, e) in errors.iter().enumerate() {
                    if i > 0 {
                        writeln!(f)?;
                    }
                    write!(f, "{e}")?;
                }
                Ok(())
            }
            Self::NoProject(p) => write!(f, "no sessions for project '{p}'"),
            Self::Setup(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SessionSelectError {}

impl SessionSelectError {
    /// Fail a dialog with this error. The outro is one line: a single
    /// lookup error is the outro itself, and several are logged one
    /// per line first and counted in the outro.
    pub fn into_dialog_error(self) -> DialogError {
        match self {
            Self::Lookup(errors) if errors.len() > 1 => {
                for e in &errors {
                    if let Err(e) = cli::log::error(e) {
                        return e.into();
                    }
                }
                DialogError::Failed(format!(
                    "{} did not resolve",
                    count(errors.len(), "session")
                ))
            }
            other => DialogError::Failed(other.to_string()),
        }
    }
}

impl SessionFilterArgs {
    /// True when the caller supplied no filter axis — every field
    /// holds its clap default.
    pub fn is_empty(&self) -> bool {
        self.project.is_none()
            && self.touches.is_none()
            && self.limit.is_none()
            && self.sample.is_none()
            && self.since.is_none()
            && !self.all
    }
}

/// Resolve a command's positional session list and filter options to
/// session ids: native ids for `SessionSelect::Native`, stored ids
/// for `SessionSelect::Stored`.
///
/// A non-empty `sessions` list is resolved prefix by prefix through
/// the source or the store. Otherwise the filter axes become one
/// query over the `session` table of the source, which the driver
/// answers from its listing without parsing a session, or of the
/// store: a missing window defaults to the past 30
/// days, and a missing limit defaults to 20 unless a window or
/// `--project` was pinned (in which case the full filtered set is
/// returned). The window and the order are on the session file's
/// modification time for a source and on `STORED_LAST_ACTIVE` for the
/// store. `--touches`
/// counts as `--project` does for the default limit.
pub async fn select_sessions(
    select: SessionSelect<'_>,
    sessions: &[String],
    filter: &SessionFilterArgs,
) -> Result<Vec<String>, SessionSelectError> {
    if !sessions.is_empty() {
        return resolve_sessions(select, sessions);
    }
    let (ctx, time) = query_context(&select).await?;
    let mut predicates = Vec::new();

    if let Some(value) = &filter.project {
        let slugs = resolve_project_in(&ctx, value).await?;
        predicates.push(project_predicate(&slugs));
    }

    if let Some(dir) = &filter.touches {
        predicates.push(touches_predicate(&ctx, dir).await?);
    }

    let since = if filter.all {
        None
    } else {
        Some(filter.since.unwrap_or(Duration::from_secs(30 * 86_400)))
    };
    if let Some(d) = since {
        let cutoff_ms = (SystemTime::now() - d)
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        predicates.push(format!("{time} >= to_timestamp_millis({cutoff_ms})"));
    }

    let window_pinned = filter.all || filter.since.is_some();
    let limit = if filter.all || filter.sample.is_some() {
        None
    } else if let Some(n) = filter.limit {
        Some(n)
    } else if window_pinned || filter.project.is_some() || filter.touches.is_some() {
        None
    } else {
        Some(20)
    };

    let mut sql = "SELECT id FROM session".to_string();
    if !predicates.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&predicates.join(" AND "));
    }
    sql.push_str(&format!(" ORDER BY {time} DESC"));
    if let Some(n) = limit {
        sql.push_str(&format!(" LIMIT {n}"));
    }
    let mut ids = string_column(&ctx, &sql)
        .await
        .map_err(|e| SessionSelectError::Setup(e.to_string()))?;
    if let Some(n) = filter.sample {
        ids.shuffle(&mut rand::rng());
        ids.truncate(n);
    }
    Ok(ids)
}

/// Resolve each of `sessions`, an id or a prefix, through the source
/// or the store.
fn resolve_sessions(
    select: SessionSelect<'_>,
    sessions: &[String],
) -> Result<Vec<String>, SessionSelectError> {
    match select {
        SessionSelect::Native(source) => {
            let registry = source::driver_registry();
            let (driver, spec) =
                source::resolve_source(&registry, source).map_err(SessionSelectError::Setup)?;
            let handle = driver
                .open_source(&SourceOptions::new(&spec))
                .map_err(|e| SessionSelectError::Setup(format!("{spec}: {e}")))?;
            let ids = resolve_prefixes(sessions, |prefix| handle.find_native(prefix));
            handle
                .close()
                .map_err(|e| SessionSelectError::Setup(format!("{spec}: {e}")))?;
            ids
        }
        SessionSelect::Stored(store) => {
            let sessions_store = SessionStore::from(store);
            resolve_prefixes(sessions, |prefix| {
                sessions_store.get(prefix).map(|record| record.id)
            })
        }
    }
}

/// The query context over the `session` table of a source or of the
/// store, and the expression that says when a session of it was last
/// active: the session file's modification time for a source, and
/// `STORED_LAST_ACTIVE` for the store.
async fn query_context(
    select: &SessionSelect<'_>,
) -> Result<(SessionContext, &'static str), SessionSelectError> {
    match select {
        SessionSelect::Native(source) => {
            let registry = source::driver_registry();
            let (_, spec) =
                source::resolve_source(&registry, *source).map_err(SessionSelectError::Setup)?;
            let ctx = ContextBuilder::new(None)
                .build_source(&spec)
                .map_err(|e| SessionSelectError::Setup(format!("{spec}: {e}")))?;
            Ok((ctx, "modified"))
        }
        SessionSelect::Stored(store) => {
            // The query context owns a shared store handle; the
            // caller's borrowed handle cannot be moved into it
            let store = store
                .reopen()
                .map_err(|e| SessionSelectError::Setup(e.to_string()))?;
            let ctx = ContextBuilder::new(Some(Arc::new(Mutex::new(store))))
                .build()
                .await;
            Ok((ctx, STORED_LAST_ACTIVE))
        }
    }
}

/// The projects a source or the store holds sessions for.
pub struct ProjectChoices {
    /// Every project slug, in slug order
    pub projects: Vec<String>,
    /// The project of the current directory, when it holds sessions
    pub current: Option<String>,
    home_slug: String,
}

impl ProjectChoices {
    /// Choices over `projects` with `current` as the project of the
    /// current directory.
    #[cfg(test)]
    pub fn for_test(projects: &[&str], current: Option<&str>) -> Self {
        Self {
            projects: projects.iter().map(|p| p.to_string()).collect(),
            current: current.map(String::from),
            home_slug: String::new(),
        }
    }

    /// The name shown for `slug`: its home-relative abbreviation, as
    /// `--project` accepts it, or the slug for a project outside home.
    pub fn label<'a>(&self, slug: &'a str) -> &'a str {
        slug.strip_prefix(&self.home_slug)
            .and_then(|rest| rest.strip_prefix('-'))
            .filter(|rest| !rest.is_empty())
            .unwrap_or(slug)
    }
}

/// The projects `select` holds sessions for, and the one the current
/// directory names when it is among them.
pub async fn project_choices(
    select: SessionSelect<'_>,
) -> Result<ProjectChoices, SessionSelectError> {
    let setup = |e: &dyn fmt::Display| SessionSelectError::Setup(e.to_string());
    let (ctx, _) = query_context(&select).await?;
    let mut projects: Vec<String> = known_projects(&ctx)
        .await
        .map_err(|e| setup(&e))?
        .into_iter()
        .collect();
    projects.sort();
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let home_slug = project_for_path(&ctx, &home).await.map_err(|e| setup(&e))?;
    let cwd = std::env::current_dir().map_err(|e| setup(&e))?;
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    let current = project_for_path(&ctx, &cwd).await.map_err(|e| setup(&e))?;
    let current = projects.contains(&current).then_some(current);
    Ok(ProjectChoices {
        projects,
        current,
        home_slug,
    })
}

/// The predicate that keeps a session touching `dir`: the session
/// wrote or read a file at or below `dir` according to the `files`
/// table, or its project is the one the driver names for `dir`. A
/// citation of a path is not a touch.
async fn touches_predicate(ctx: &SessionContext, dir: &Path) -> Result<String, SessionSelectError> {
    let setup = |e: &dyn fmt::Display| SessionSelectError::Setup(e.to_string());
    let cwd = std::env::current_dir().map_err(|e| setup(&e))?;
    let dir = cwd.join(dir);
    let dir = dir.canonicalize().unwrap_or(dir);
    let slug = project_for_path(ctx, &dir).await.map_err(|e| setup(&e))?;
    let path = sql_str(dir.to_string_lossy().trim_end_matches('/'));
    Ok(format!(
        "(project = '{}' OR id IN (SELECT session_id FROM tool_use_file \
         WHERE type IN ('write', 'read') \
         AND (path = '{path}' OR starts_with(path, '{path}/'))))",
        sql_str(&slug)
    ))
}

/// Resolve every prefix through `find` before reporting, so one bad
/// prefix fails the selection with every failure listed.
fn resolve_prefixes<E: fmt::Display>(
    prefixes: &[String],
    find: impl Fn(&str) -> Result<String, E>,
) -> Result<Vec<String>, SessionSelectError> {
    let mut out = Vec::with_capacity(prefixes.len());
    let mut errors = Vec::new();
    for prefix in prefixes {
        match find(prefix) {
            Ok(id) => out.push(id),
            Err(e) => errors.push(e.to_string()),
        }
    }
    if !errors.is_empty() {
        return Err(SessionSelectError::Lookup(errors));
    }
    Ok(out)
}

/// Sessions an add preview lists by name. A selection with more
/// sessions than this and one line to spare lists this many and sums
/// up the rest as "N other sessions".
pub const PREVIEW_SESSIONS: usize = 5;

/// One session of an add preview: its id and the title to show
/// beside it. A native id or a stored id; the preview shows the short
/// form of either.
pub struct SessionLine {
    pub id: String,
    pub title: Option<String>,
}

impl From<&SessionRecord> for SessionLine {
    fn from(record: &SessionRecord) -> Self {
        SessionLine {
            id: record.id.clone(),
            title: record.attrs.summary.title.clone(),
        }
    }
}

impl From<&ExternalSessionRecord> for SessionLine {
    fn from(pending: &ExternalSessionRecord) -> Self {
        SessionLine {
            id: pending.id.clone(),
            title: pending.attrs.summary.title.clone(),
        }
    }
}

/// Print the `Sessions` step of an add dialog: one line per session
/// up to `PREVIEW_SESSIONS`, then a count of the rest. `kind` colors
/// every id; `tag` is the name the add applies to the one session it
/// lists.
pub fn preview_sessions(
    sessions: &[SessionLine],
    kind: IdKind,
    tag: Option<&str>,
) -> io::Result<()> {
    let width = Term::stderr().size().1 as usize;
    dialog::step_lines(
        "Sessions",
        session_lines(sessions, kind, tag, preview_width(width)),
    )
}

/// The columns a preview line may fill: the terminal width less the
/// cliclack gutter and a right margin, with a floor so a narrow or
/// unknown terminal still shows the id.
fn preview_width(term_width: usize) -> usize {
    term_width
        .saturating_sub(DIALOG_GUTTER + RIGHT_MARGIN)
        .max(MIN_PREVIEW_WIDTH)
}

/// Columns cliclack prints before a step's text
const DIALOG_GUTTER: usize = 4;

/// Columns left blank at the end of a preview line
const RIGHT_MARGIN: usize = 2;

const MIN_PREVIEW_WIDTH: usize = 20;

/// The preview lines for `sessions`, each `<short id> [tag] [·
/// title]` cut to `width` columns: the id in the kind's color, the
/// rest dimmed. Every session is listed when the list fits in
/// `PREVIEW_SESSIONS` plus the line a count would take; otherwise
/// `PREVIEW_SESSIONS` are listed and the last line counts the rest.
fn session_lines(
    sessions: &[SessionLine],
    kind: IdKind,
    tag: Option<&str>,
    width: usize,
) -> Vec<String> {
    let listed = listed_count(sessions.len());
    let mut lines: Vec<String> = sessions
        .iter()
        .take(listed)
        .map(|session| {
            let id = short_uuid(&session.id);
            let mut rest = String::new();
            if let Some(tag) = tag {
                write!(rest, " {tag}").unwrap();
            }
            if let Some(title) = &session.title {
                rest.push_str(" ·");
                for word in title.split_whitespace() {
                    rest.push(' ');
                    rest.push_str(word);
                }
            }
            let rest = truncate_str(&rest, width.saturating_sub(id.chars().count()), "…");
            format!("{}{}", kind.style_whole(id), style(rest).dim())
        })
        .collect();
    if listed < sessions.len() {
        let rest = count(sessions.len() - listed, "other session");
        lines.push(style(rest).dim().italic().to_string());
    }
    lines
}

/// How many of `selected` sessions a preview lists by name. The rest
/// are summed up in one line.
fn listed_count(selected: usize) -> usize {
    if selected > PREVIEW_SESSIONS + 1 {
        PREVIEW_SESSIONS
    } else {
        selected
    }
}

/// The preview lines for native sessions `ids` in `source`, in the
/// order of `ids`. Titles are read through the source's `session`
/// table for the sessions the preview lists by name and for no
/// other: a title is derived from the transcript, and a selection can
/// hold thousands of sessions the preview only counts.
pub async fn native_session_lines(
    source: Option<&str>,
    ids: &[String],
) -> anyhow::Result<Vec<SessionLine>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let registry = source::driver_registry();
    let (_, spec) = source::resolve_source(&registry, source).map_err(anyhow::Error::msg)?;
    let ctx = ContextBuilder::new(None)
        .build_source(&spec)
        .with_context(|| spec.clone())?;
    let sql = title_query(ids);
    let batches = ctx.sql(&sql).await?.collect().await?;
    let mut titles: HashMap<String, Option<String>> = HashMap::with_capacity(ids.len());
    for batch in &batches {
        let id_col = utf8_column(batch.column(0), &sql)?;
        let title_col = utf8_column(batch.column(1), &sql)?;
        for i in 0..batch.num_rows() {
            let title = (!title_col.is_null(i)).then(|| title_col.value(i).to_string());
            titles.insert(id_col.value(i).to_string(), title);
        }
    }
    Ok(ids
        .iter()
        .map(|id| SessionLine {
            id: id.clone(),
            title: titles.get(id).cloned().flatten(),
        })
        .collect())
}

/// The query for the titles of the sessions of `ids` a preview lists
/// by name.
fn title_query(ids: &[String]) -> String {
    let in_list: Vec<String> = ids
        .iter()
        .take(listed_count(ids.len()))
        .map(|id| format!("'{}'", sql_str(id)))
        .collect();
    format!(
        "SELECT id, title FROM session WHERE id IN ({})",
        in_list.join(", ")
    )
}

/// The preview lines for stored sessions `ids`, in the order of `ids`.
pub fn stored_session_lines(store: &Store, ids: &[String]) -> Result<Vec<SessionLine>, StoreError> {
    let sessions = SessionStore::from(store);
    ids.iter()
        .map(|id| sessions.get(id).map(|record| SessionLine::from(&record)))
        .collect()
}

fn utf8_column<'a>(
    column: &'a datafusion::arrow::array::ArrayRef,
    sql: &str,
) -> anyhow::Result<&'a StringArray> {
    column
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| anyhow::anyhow!("expected a Utf8 column from: {sql}"))
}

/// Resolve a `--project` value against the projects recorded in the
/// source, to the slugs it names. Slug forms are matched first;
/// anything else resolves as a path through the driver's
/// `project_for_path`. The result holds at least one slug. It holds
/// more than one when the value is a name a listing shows for several
/// projects, as for one directory name under two home directories.
pub(crate) async fn resolve_project_in(
    ctx: &SessionContext,
    value: &str,
) -> Result<Vec<String>, SessionSelectError> {
    let projects = shown_projects(ctx)
        .await
        .map_err(|e| SessionSelectError::Setup(e.to_string()))?;
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let home_slug = project_for_path(ctx, &home)
        .await
        .map_err(|e| SessionSelectError::Setup(e.to_string()))?;
    let slugs = resolve_project_slugs(value, &home_slug, &projects);
    if !slugs.is_empty() {
        return Ok(slugs);
    }
    let cwd = std::env::current_dir().map_err(|e| SessionSelectError::Setup(e.to_string()))?;
    let path = project_path_candidate(value, &home, &cwd);
    let slug = project_for_path(ctx, &path)
        .await
        .map_err(|e| SessionSelectError::Setup(e.to_string()))?;
    if projects.iter().any(|p| p.slug == slug) {
        Ok(vec![slug])
    } else {
        Err(SessionSelectError::NoProject(value.to_string()))
    }
}

/// The predicate that keeps the sessions of the projects `slugs`
/// names, which [`resolve_project_in`] returned.
pub(crate) fn project_predicate(slugs: &[String]) -> String {
    match slugs {
        [slug] => format!("project = '{}'", sql_str(slug)),
        _ => {
            let literals: Vec<String> = slugs
                .iter()
                .map(|slug| format!("'{}'", sql_str(slug)))
                .collect();
            format!("project IN ({})", literals.join(", "))
        }
    }
}

/// A project recorded in a source, and the name a listing shows for
/// it.
pub(crate) struct ShownProject {
    /// The project as the `session` table records it
    slug: String,
    /// The driver's unshortened display form of the slug
    shown: String,
}

/// Every distinct project recorded in the source, each with the name
/// the driver that recorded it shows. A project that two drivers
/// recorded is listed once for each.
async fn shown_projects(ctx: &SessionContext) -> anyhow::Result<Vec<ShownProject>> {
    let sql = "SELECT DISTINCT project, driver FROM session WHERE project IS NOT NULL";
    let registry = source::driver_registry();
    let batches = ctx.sql(sql).await?.collect().await?;
    let mut out = Vec::new();
    for batch in &batches {
        let slugs = utf8_column(batch.column(0), sql)?;
        let drivers = utf8_column(batch.column(1), sql)?;
        for i in 0..batch.num_rows() {
            let slug = slugs.value(i);
            // The store records `"<name> <version>"`, a source the
            // name alone
            let name = drivers.value(i);
            let name = name.split_once(' ').map_or(name, |(name, _)| name);
            let shown = match registry.for_name(name) {
                Some(driver) => driver.format_project(slug, usize::MAX),
                None => slug.to_string(),
            };
            out.push(ShownProject {
                slug: slug.to_string(),
                shown,
            });
        }
    }
    Ok(out)
}

/// Every distinct `project` slug recorded in the source.
pub(crate) async fn known_projects(ctx: &SessionContext) -> anyhow::Result<HashSet<String>> {
    Ok(string_column(ctx, "SELECT DISTINCT project FROM session")
        .await?
        .into_iter()
        .collect())
}

/// The driver's project name for `path`, through the `project_for_path`
/// UDF.
async fn project_for_path(ctx: &SessionContext, path: &Path) -> anyhow::Result<String> {
    let sql = format!(
        "SELECT project_for_path('{}')",
        sql_str(&path.to_string_lossy())
    );
    string_column(ctx, &sql)
        .await?
        .pop()
        .ok_or_else(|| anyhow::anyhow!("project_for_path returned no row"))
}

/// The non-null values of a query's first column, in row order.
async fn string_column(ctx: &SessionContext, sql: &str) -> anyhow::Result<Vec<String>> {
    let batches = ctx.sql(sql).await?.collect().await?;
    let mut out = Vec::new();
    for batch in &batches {
        let col = utf8_column(batch.column(0), sql)?;
        for i in 0..batch.num_rows() {
            if !col.is_null(i) {
                out.push(col.value(i).to_string());
            }
        }
    }
    Ok(out)
}

pub(crate) fn sql_str(s: &str) -> String {
    s.replace('\'', "''")
}

/// Resolve a `--project` value to the project slugs recorded in the
/// corpus that it names, in order. A value equal to a recorded slug
/// names it alone, and no other value with a leading `-` names a
/// slug. A value with no path separator names every project that
/// `gage session list` shows by that name: the project under the
/// user's home (`home_slug` plus `-` plus the value), and each project
/// whose shown name is the value, which covers a project recorded
/// under another home directory. When none is shown by that name, the
/// value is tried with a leading `-` prepended. Empty when no slug
/// form matches; the value is then a path.
pub(crate) fn resolve_project_slugs(
    value: &str,
    home_slug: &str,
    projects: &[ShownProject],
) -> Vec<String> {
    let recorded = |slug: &str| projects.iter().any(|p| p.slug == slug);
    if recorded(value) {
        return vec![value.to_string()];
    }
    if value.starts_with('-') || value.contains('/') || value.starts_with('~') {
        return Vec::new();
    }
    let abbreviated = format!("{home_slug}-{value}");
    let named: BTreeSet<&str> = projects
        .iter()
        .filter(|p| p.slug == abbreviated || p.shown == value)
        .map(|p| p.slug.as_str())
        .collect();
    if !named.is_empty() {
        return named.into_iter().map(str::to_string).collect();
    }
    let full = format!("-{value}");
    if recorded(&full) {
        return vec![full];
    }
    Vec::new()
}

/// The directory a `--project` value names when it is a path: `~`
/// against `home`, relative against `cwd`, canonicalized when it
/// exists.
pub(crate) fn project_path_candidate(value: &str, home: &Path, cwd: &Path) -> PathBuf {
    let expanded = if value == "~" {
        home.to_path_buf()
    } else if let Some(rest) = value.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(value)
    };
    let resolved = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    resolved.canonicalize().unwrap_or(resolved)
}

/// Elapsed time since midnight local time.
/// `SessionListBuilder::since` takes a duration back from now, so
/// the local-midnight cutoff is expressed as that offset.
pub(crate) fn since_local_midnight() -> Duration {
    use chrono::{Local, NaiveTime};
    let now = Local::now();
    let midnight = now
        .with_time(NaiveTime::MIN)
        .earliest()
        .expect("midnight should map to a local time");
    (now - midnight)
        .to_std()
        .expect("now should not precede midnight")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use chrono::{SecondsFormat, Utc};
    use console::style;
    use gage_core::style::IdKind;
    use gage_registry::driver::DriverRegistry;
    use gage_session::SourceOptions;
    use gage_store::{
        ExternalSessionRecord, SessionAttrsRecord, SessionRecord, SessionStore, Store, SummaryAttrs,
    };

    use super::{
        DIALOG_GUTTER, DialogError, MIN_PREVIEW_WIDTH, PREVIEW_SESSIONS, ProjectChoices,
        RIGHT_MARGIN, SessionFilterArgs, SessionLine, SessionSelect, SessionSelectError,
        ShownProject, preview_width, project_path_candidate, project_predicate,
        resolve_project_slugs, select_sessions, session_lines, source, title_query,
    };

    fn attrs(title: Option<&str>) -> SessionAttrsRecord {
        SessionAttrsRecord {
            driver: "claude 1".to_string(),
            origin: "claude:abc".to_string(),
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
        }
    }

    /// A stored session and a pending publish become the line of
    /// their id and summary title.
    #[test]
    fn session_line_from_stored_records_carries_id_and_title() {
        let record = SessionRecord {
            id: "stored1".to_string(),
            commit_sha: String::new(),
            type_version: String::new(),
            created_ms: None,
            site: None,
            modified_ms: None,
            attrs: attrs(Some("Fix the duck")),
            driver_name: "claude".to_string(),
            driver_version: "1".to_string(),
        };
        let line = SessionLine::from(&record);
        assert_eq!(
            (line.id.as_str(), line.title.as_deref()),
            ("stored1", Some("Fix the duck"))
        );

        let pending = ExternalSessionRecord {
            id: "pending1".to_string(),
            attrs: attrs(None),
            dir: PathBuf::from("/tmp/publish/pending1"),
            attrs_modified_ms: 0,
        };
        let line = SessionLine::from(&pending);
        assert_eq!(
            (line.id.as_str(), line.title.as_deref()),
            ("pending1", None)
        );
    }

    fn session(id: &str, title: Option<&str>) -> SessionLine {
        SessionLine {
            id: id.to_string(),
            title: title.map(str::to_string),
        }
    }

    /// The line `session_lines` builds for a short id and the rest
    /// of its text
    fn line(kind: IdKind, id: &str, rest: &str) -> String {
        format!("{}{}", kind.style_whole(id), style(rest).dim())
    }

    /// A preview line is the short id in the kind's color, the tag
    /// when one applies, and the title after a bullet on one line,
    /// cut to the width.
    #[test]
    fn session_line_shows_id_tag_and_title_within_width() {
        console::set_colors_enabled(true);
        let native = IdKind::Native;
        let sessions = [session(
            "af56a6a7-914d-469d-9aef-ca708e160264",
            Some("Tag option\nfor  session add"),
        )];
        assert_eq!(
            session_lines(&sessions, native, Some("examples/foo"), 80),
            [line(
                native,
                "af56a6a7",
                " examples/foo · Tag option for session add"
            )]
        );
        assert_eq!(
            session_lines(&sessions, native, None, 80),
            [line(native, "af56a6a7", " · Tag option for session add")]
        );
        assert_eq!(
            session_lines(&sessions, native, None, 20),
            [line(native, "af56a6a7", " · Tag opti…")]
        );
        assert_eq!(
            session_lines(
                &[session("5h9m0k092zbsgse6ny8dskfyqb", None)],
                IdKind::Gage,
                None,
                80
            ),
            [line(IdKind::Gage, "5h9m0k09", "")]
        );
    }

    /// The title query names the sessions the preview lists and no
    /// other, so a session the preview only counts is not read.
    #[test]
    fn title_query_names_only_the_listed_sessions() {
        let ids = |n: usize| -> Vec<String> { (0..n).map(|i| format!("id-{i}")).collect() };
        let named = |sql: &str| sql.matches("'id-").count();

        let fits = title_query(&ids(PREVIEW_SESSIONS + 1));
        assert_eq!(named(&fits), PREVIEW_SESSIONS + 1);

        let capped = title_query(&ids(PREVIEW_SESSIONS + 3));
        assert_eq!(named(&capped), PREVIEW_SESSIONS);
        assert!(capped.contains(&format!("'id-{}'", PREVIEW_SESSIONS - 1)));
        assert!(!capped.contains(&format!("'id-{PREVIEW_SESSIONS}'")));
    }

    /// Every session is listed when the list fits in the lines a
    /// capped preview would take; past that the preview lists
    /// `PREVIEW_SESSIONS` and counts the rest.
    #[test]
    fn preview_lists_up_to_the_cap_then_counts_the_rest() {
        let sessions: Vec<SessionLine> = (0..PREVIEW_SESSIONS + 1)
            .map(|i| session(&format!("{i:0>8}"), None))
            .collect();
        assert_eq!(
            session_lines(&sessions, IdKind::Native, None, 80).len(),
            PREVIEW_SESSIONS + 1
        );

        let sessions: Vec<SessionLine> = (0..PREVIEW_SESSIONS + 3)
            .map(|i| session(&format!("{i:0>8}"), None))
            .collect();
        let lines = session_lines(&sessions, IdKind::Native, None, 80);
        assert_eq!(lines.len(), PREVIEW_SESSIONS + 1);
        assert_eq!(
            lines[PREVIEW_SESSIONS],
            style("3 other sessions").dim().italic().to_string()
        );
    }

    #[test]
    fn preview_width_keeps_gutter_margin_and_floor() {
        assert_eq!(preview_width(80), 80 - DIALOG_GUTTER - RIGHT_MARGIN);
        assert_eq!(preview_width(0), MIN_PREVIEW_WIDTH);
    }

    const HOME: &str = "/home/tester";
    const HOME_SLUG: &str = "-home-tester";
    const CWD: &str = "/work";

    /// The slugs `value` names among the Claude projects `known`
    fn resolve_all(value: &str, known: &[&str]) -> Vec<String> {
        let driver = source::driver_registry().for_name("claude").unwrap();
        let projects: Vec<ShownProject> = known
            .iter()
            .map(|slug| ShownProject {
                slug: slug.to_string(),
                shown: driver.format_project(slug, usize::MAX),
            })
            .collect();
        resolve_project_slugs(value, HOME_SLUG, &projects)
    }

    /// The one slug `value` names among `known`, or none
    fn resolve(value: &str, known: &[&str]) -> Option<String> {
        let mut slugs = resolve_all(value, known);
        assert!(slugs.len() <= 1, "{value} names {slugs:?}");
        slugs.pop()
    }

    /// The name a listing shows for a project under another user's
    /// home directory names that project.
    #[test]
    fn a_shown_name_matches_a_project_under_another_home() {
        assert_eq!(
            resolve("adam-project", &["-home-eli2t-adam-project", "-home-eli2t"]).as_deref(),
            Some("-home-eli2t-adam-project")
        );
        assert_eq!(
            resolve("Code-gage", &["-Users-alice-Code-gage"]).as_deref(),
            Some("-Users-alice-Code-gage")
        );
    }

    /// A name a listing shows for several projects names all of them,
    /// and a recorded slug names itself alone.
    #[test]
    fn a_shown_name_matches_every_project_shown_by_it() {
        let known = [
            "-home-tester-proj",
            "-home-eli2t-proj",
            "-home-eli2t-other",
            "-work-proj",
        ];
        assert_eq!(
            resolve_all("proj", &known),
            ["-home-eli2t-proj", "-home-tester-proj"]
        );
        assert_eq!(
            resolve_all("-home-eli2t-proj", &known),
            ["-home-eli2t-proj"]
        );
        assert_eq!(
            project_predicate(&resolve_all("proj", &known)),
            "project IN ('-home-eli2t-proj', '-home-tester-proj')"
        );
        assert_eq!(
            project_predicate(&resolve_all("other", &known)),
            "project = '-home-eli2t-other'"
        );
    }

    fn path(value: &str) -> PathBuf {
        project_path_candidate(value, Path::new(HOME), Path::new(CWD))
    }

    #[test]
    fn full_slug_matches_exactly() {
        assert_eq!(
            resolve("-home-tester-Code-gage", &["-home-tester-Code-gage"]).as_deref(),
            Some("-home-tester-Code-gage")
        );
    }

    #[test]
    fn unknown_full_slug_is_none() {
        assert_eq!(
            resolve("-home-tester-nope", &["-home-tester-Code-gage"]),
            None
        );
    }

    #[test]
    fn abbreviation_prepends_home_slug() {
        assert_eq!(
            resolve("Code-gage", &["-home-tester-Code-gage"]).as_deref(),
            Some("-home-tester-Code-gage")
        );
    }

    #[test]
    fn slug_missing_leading_dash_matches() {
        assert_eq!(
            resolve("home-tester-Code-gage", &["-home-tester-Code-gage"]).as_deref(),
            Some("-home-tester-Code-gage")
        );
    }

    /// A slug without a leading dash, as a driver other than Claude
    /// records one, names itself.
    #[test]
    fn a_recorded_slug_without_a_leading_dash_matches_exactly() {
        assert_eq!(
            resolve("proj", &["proj", "-home-tester-proj"]).as_deref(),
            Some("proj")
        );
    }

    /// A project under home is shown by its home-relative name, which
    /// `--project` resolves back to the slug; any other project is
    /// shown by its slug.
    #[test]
    fn a_project_label_is_the_home_relative_name() {
        let choices = ProjectChoices {
            projects: vec!["-home-tester-Code-gage".into(), "-work-proj".into()],
            current: None,
            home_slug: HOME_SLUG.into(),
        };
        assert_eq!(choices.label("-home-tester-Code-gage"), "Code-gage");
        assert_eq!(choices.label("-work-proj"), "-work-proj");
        assert_eq!(choices.label(HOME_SLUG), HOME_SLUG);
        for slug in &choices.projects {
            assert_eq!(
                resolve(
                    choices.label(slug),
                    &["-home-tester-Code-gage", "-work-proj"]
                )
                .as_ref(),
                Some(slug)
            );
        }
    }

    #[test]
    fn abbreviation_wins_over_path() {
        // "proj" matches the abbreviation; the slug interpretation is
        // checked before the path
        assert_eq!(
            resolve("proj", &["-home-tester-proj", "-work-proj"]).as_deref(),
            Some("-home-tester-proj")
        );
    }

    #[test]
    fn path_forms_are_not_slugs() {
        assert_eq!(resolve("~/proj", &["-home-tester-proj"]), None);
        assert_eq!(resolve("./proj", &["-work-proj"]), None);
        assert_eq!(resolve("nonexistent", &["-home-tester-Code-gage"]), None);
    }

    #[test]
    fn tilde_path_resolves_against_home() {
        assert_eq!(path("~/proj"), Path::new("/home/tester/proj"));
        assert_eq!(path("~"), Path::new("/home/tester"));
    }

    #[test]
    fn relative_path_resolves_against_cwd() {
        assert_eq!(path("proj"), Path::new("/work/proj"));
    }

    #[test]
    fn one_lookup_error_is_the_outro_and_several_are_counted() {
        fn failed(e: SessionSelectError) -> String {
            let DialogError::Failed(msg) = e.into_dialog_error() else {
                panic!("a selection error fails the dialog");
            };
            msg
        }
        let lookup = |prefixes: &[&str]| {
            SessionSelectError::Lookup(
                prefixes
                    .iter()
                    .map(|p| format!("no native session matches {p}"))
                    .collect(),
            )
        };
        assert_eq!(failed(lookup(&["a"])), "no native session matches a");
        assert_eq!(failed(lookup(&["a", "b"])), "2 sessions did not resolve");
        assert_eq!(
            failed(SessionSelectError::Setup("x: unreadable".to_string())),
            "x: unreadable"
        );
    }

    /// Write a one-message Claude session `id` under `project` in
    /// `claude_root` and add it to `store`; the stored id.
    fn add_stored(store: &Store, claude_root: &Path, project: &str, id: &str) -> String {
        add_stored_with_tool(store, claude_root, project, id, None)
    }

    /// As `add_stored`, with an assistant message that calls `tool`
    /// when one is given: a tool name, its JSON input, and whether
    /// the call has a result. Every message is written now.
    fn add_stored_with_tool(
        store: &Store,
        claude_root: &Path,
        project: &str,
        id: &str,
        tool: Option<(&str, &str, bool)>,
    ) -> String {
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
        let mut content = user_line(Some(&now));
        if let Some((name, input, answered)) = tool {
            content.push_str(&format!(
                r#"{{"type":"assistant","uuid":"a1","parentUuid":"u1","timestamp":"{now}","message":{{"role":"assistant","content":[{{"type":"tool_use","id":"toolu_1","name":"{name}","input":{input}}}]}}}}"#
            ));
            content.push('\n');
            if answered {
                content.push_str(&format!(
                    r#"{{"type":"user","uuid":"u2","parentUuid":"a1","timestamp":"{now}","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}}]}}}}"#
                ));
                content.push('\n');
            }
        }
        add_stored_content(store, claude_root, project, id, &content)
    }

    /// The line of a user message written at `timestamp`, or of one
    /// that records no time.
    fn user_line(timestamp: Option<&str>) -> String {
        let timestamp = match timestamp {
            Some(t) => format!(r#""timestamp":"{t}","#),
            None => String::new(),
        };
        format!(
            r#"{{"type":"user","uuid":"u1",{timestamp}"message":{{"role":"user","content":"hello"}}}}"#
        ) + "\n"
    }

    /// Write the Claude session `id` with `content` under `project`
    /// in `claude_root` and add it to `store`; the stored id.
    fn add_stored_content(
        store: &Store,
        claude_root: &Path,
        project: &str,
        id: &str,
        content: &str,
    ) -> String {
        let project_dir = claude_root.join("projects").join(project);
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(project_dir.join(format!("{id}.jsonl")), content).unwrap();
        let spec = format!("claude:{}", claude_root.display());
        let registry = DriverRegistry::builtin();
        let driver = registry.resolve_source(&spec).unwrap().0;
        let source = driver
            .open_source(SourceOptions::new(&spec).cache_root(claude_root.join("cache")))
            .unwrap();
        let mut native = source.open_native(id).unwrap();
        SessionStore::from(store)
            .add(driver.as_ref(), native.as_mut())
            .unwrap()
            .id
    }

    fn sorted(mut ids: Vec<String>) -> Vec<String> {
        ids.sort();
        ids
    }

    /// In stored mode a positional prefix resolves through the store,
    /// and the filter axes select over the store's `session` table:
    /// `--all` is every stored session, `--project` a project's
    /// sessions, `--limit` a cap, and a window includes a session
    /// stored within it. An unknown prefix is a lookup failure.
    #[tokio::test]
    async fn stored_selection_resolves_prefixes_and_filters_the_store() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &tmp.path().join("cache")).unwrap();
        let claude_root = tmp.path().join("claude");
        let proj_a = add_stored(
            &store,
            &claude_root,
            "-w-proj",
            "11111111-2222-3333-4444-555555555555",
        );
        let proj_b = add_stored(
            &store,
            &claude_root,
            "-w-proj",
            "66666666-7777-8888-9999-000000000000",
        );
        let other = add_stored(
            &store,
            &claude_root,
            "-w-other",
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
        );
        let no_filter = || SessionFilterArgs {
            project: None,
            touches: None,
            since: None,
            all: false,
            limit: None,
            sample: None,
        };

        let by_prefix = select_sessions(
            SessionSelect::Stored(&store),
            &[proj_a[..8].to_string(), other.clone()],
            &no_filter(),
        )
        .await
        .unwrap();
        assert_eq!(by_prefix, [proj_a.clone(), other.clone()]);

        let missing = select_sessions(
            SessionSelect::Stored(&store),
            &["zzzzzzzz".to_string()],
            &no_filter(),
        )
        .await;
        assert!(matches!(missing, Err(SessionSelectError::Lookup(ref e)) if e.len() == 1));

        async fn select_in(store: &Store, filter: SessionFilterArgs) -> Vec<String> {
            sorted(
                select_sessions(SessionSelect::Stored(store), &[], &filter)
                    .await
                    .unwrap(),
            )
        }
        let select = |filter| select_in(&store, filter);
        let every = sorted(vec![proj_a.clone(), proj_b.clone(), other.clone()]);
        assert_eq!(
            select(SessionFilterArgs {
                all: true,
                ..no_filter()
            })
            .await,
            every
        );
        assert_eq!(select(no_filter()).await, every);
        assert_eq!(
            select(SessionFilterArgs {
                since: Some(Duration::from_secs(86_400)),
                ..no_filter()
            })
            .await,
            every
        );
        assert_eq!(
            select(SessionFilterArgs {
                project: Some("-w-proj".to_string()),
                ..no_filter()
            })
            .await,
            sorted(vec![proj_a.clone(), proj_b.clone()])
        );
        assert_eq!(
            select(SessionFilterArgs {
                limit: Some(1),
                ..no_filter()
            })
            .await
            .len(),
            1
        );
    }

    /// A window and the latest-first order are on a stored session's
    /// last activity, not on when the store wrote it. A session stored
    /// now whose last message is old is outside a short window and
    /// comes last; a session that records no time is dated by the
    /// store's `modified` marker and is inside the window.
    #[tokio::test]
    async fn stored_selection_dates_a_session_by_its_last_activity() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &tmp.path().join("cache")).unwrap();
        let claude_root = tmp.path().join("claude");
        let recent = add_stored(
            &store,
            &claude_root,
            "-w-proj",
            "11111111-2222-3333-4444-555555555555",
        );
        let old = add_stored_content(
            &store,
            &claude_root,
            "-w-proj",
            "66666666-7777-8888-9999-000000000000",
            &user_line(Some("2025-01-01T00:00:00Z")),
        );
        let undated = add_stored_content(
            &store,
            &claude_root,
            "-w-proj",
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            &user_line(None),
        );
        let select = |since, all| {
            let filter = SessionFilterArgs {
                project: None,
                touches: None,
                since,
                all,
                limit: None,
                sample: None,
            };
            let store = &store;
            async move {
                select_sessions(SessionSelect::Stored(store), &[], &filter)
                    .await
                    .unwrap()
            }
        };

        let within_a_day = select(Some(Duration::from_secs(86_400)), false).await;
        assert_eq!(
            sorted(within_a_day),
            sorted(vec![recent.clone(), undated.clone()])
        );
        let within_default_window = select(None, false).await;
        assert_eq!(
            sorted(within_default_window),
            sorted(vec![recent.clone(), undated.clone()])
        );
        let every = select(None, true).await;
        assert_eq!(every.len(), 3);
        assert_eq!(every.last(), Some(&old));
    }

    /// `--touches` selects a session whose project is the directory's
    /// and a session of another project with an answered tool call on
    /// a file below the directory. A session whose call has no result
    /// only cites the path and is left out, as is one that read a
    /// sibling whose name extends the directory's.
    #[tokio::test]
    async fn touches_selects_by_project_and_by_files_read_or_written() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &tmp.path().join("cache")).unwrap();
        let claude_root = tmp.path().join("claude");
        let dir = tmp.path().canonicalize().unwrap().join("proj");
        fs::create_dir_all(&dir).unwrap();
        let slug: String = dir
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let input = |file: &str| format!(r#"{{"file_path":"{}"}}"#, dir.join(file).display());
        let sibling = format!(r#"{{"file_path":"{}-two/a.rs"}}"#, dir.display());
        let started = add_stored(
            &store,
            &claude_root,
            &slug,
            "11111111-2222-3333-4444-555555555555",
        );
        let add_other = |id: &str, tool: (&str, &str, bool)| {
            add_stored_with_tool(&store, &claude_root, "-w-other", id, Some(tool))
        };
        let reader = add_other(
            "22222222-2222-3333-4444-555555555555",
            ("Read", &input("src/a.rs"), true),
        );
        let writer = add_other(
            "33333333-2222-3333-4444-555555555555",
            ("Write", &input("b.rs"), true),
        );
        add_other(
            "44444444-2222-3333-4444-555555555555",
            ("Read", &input("src/a.rs"), false),
        );
        add_other(
            "55555555-2222-3333-4444-555555555555",
            ("Read", &sibling, true),
        );
        let filter = SessionFilterArgs {
            project: None,
            touches: Some(dir),
            since: None,
            all: false,
            limit: None,
            sample: None,
        };
        let selected = select_sessions(SessionSelect::Stored(&store), &[], &filter)
            .await
            .unwrap();
        assert_eq!(sorted(selected), sorted(vec![started, reader, writer]));
    }
}
