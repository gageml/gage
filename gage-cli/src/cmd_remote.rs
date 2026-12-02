//! `gage remote`: the Git remotes the store pushes to, fetches from,
//! and backs up to.

use anyhow::Context;
use clap::{ArgGroup, Args, Subcommand};
use cliclack as cli;
use gage_store::{Remote, RemoteRole, RemoteStore, Store, StoreError, validate_remote_objects};
use tabled::{
    Table,
    settings::{
        Color, Style,
        object::{Columns, Object, Rows},
    },
};

use crate::dialog::{self, DialogError};
use crate::error::CliError;
use crate::human::count;
use crate::style;

#[derive(Subcommand)]
pub enum RemoteCommand {
    /// Add a remote
    ///
    /// Any Git URL or path. A project's own repository is a valid
    /// remote: what Gage stores there is not transferred by a clone or
    /// seen by a checkout.
    Add(RemoteAddArgs),

    /// List remotes
    List,

    /// Edit a remote
    ///
    /// Each option given changes what the remote recorded for it.
    /// What no option names is left as it is.
    Edit(RemoteEditArgs),

    /// Rename a remote
    ///
    /// The remote keeps its URL, its settings, and what it tracked.
    /// Nothing on the remote is changed.
    Rename(RemoteRenameArgs),

    /// Delete remotes
    ///
    /// Removes the remote and what it tracked. Nothing on the remote
    /// is changed.
    Delete(RemoteDeleteArgs),
}

/// Paragraph under the short line of every `--push` option
const PUSH_HELP: &str = "gage push sends these objects, and everything they link, when no \
                         object is named. Each one is recorded as given and resolved when \
                         pushed.";

/// Paragraph under the short line of every `--fetch` option
const FETCH_HELP: &str = "gage fetch, gage merge, and gage pull take these objects, and \
                          everything they link, when no object is named. Each one is recorded \
                          as given and resolved against what remote has when fetched.";

/// Paragraph under the short line of every `--backup` option
const BACKUP_HELP: &str = "gage backup sends the whole store to a backup remote and gage \
                           restore takes back what it holds. A backup remote is used by those \
                           commands alone and records no objects to push or fetch.";

/// Paragraph under the short line of every `--mirror` option
const MIRROR_HELP: &str = "A mirror is a read-only copy of another store: gage fetch takes all \
                           of it and gage merge takes named objects from it. A mirror is used \
                           by those commands alone and records no objects to push or fetch.";

const PUSH_SHORT: &str = "Object to push (tag, ID, or prefix; repeatable)";
const FETCH_SHORT: &str = "Object to fetch (tag, ID, or prefix; repeatable)";

#[derive(Args)]
pub struct RemoteAddArgs {
    /// Remote name
    name: String,

    /// Remote URL
    url: String,

    #[arg(
        long,
        conflicts_with = "mirror",
        help = "Add as a backup remote",
        long_help = format!("Add as a backup remote\n\n{BACKUP_HELP}")
    )]
    backup: bool,

    #[arg(
        long,
        help = "Add as a mirror",
        long_help = format!("Add as a mirror\n\n{MIRROR_HELP}")
    )]
    mirror: bool,

    #[arg(
        long,
        value_name = "OBJECT",
        help = PUSH_SHORT,
        long_help = format!("{PUSH_SHORT}\n\n{PUSH_HELP}")
    )]
    push: Vec<String>,

    #[arg(
        long,
        value_name = "OBJECT",
        help = FETCH_SHORT,
        long_help = format!("{FETCH_SHORT}\n\n{FETCH_HELP}")
    )]
    fetch: Vec<String>,

    /// Skip confirmation prompt
    #[arg(short, long)]
    yes: bool,
}

impl RemoteAddArgs {
    /// The role `--backup` or `--mirror` gives the remote, which the
    /// parser lets one command give at most one of.
    fn role(&self) -> Option<RemoteRole> {
        match (self.backup, self.mirror) {
            (true, _) => Some(RemoteRole::Backup),
            (_, true) => Some(RemoteRole::Mirror),
            _ => None,
        }
    }
}

#[derive(Args)]
#[command(group = ArgGroup::new("remote_edit_attrs").required(true).multiple(true).args([
    "url", "backup", "mirror", "no_backup", "no_mirror",
    "push", "add_push", "remove_push", "no_push",
    "fetch", "add_fetch", "remove_fetch", "no_fetch",
]))]
pub struct RemoteEditArgs {
    /// Remote to edit
    name: String,

    /// Replace remote URL
    #[arg(long, value_name = "URL")]
    url: Option<String>,

    #[arg(
        long,
        conflicts_with_all = ["mirror", "no_backup", "no_mirror"],
        help = "Make a backup remote",
        long_help = format!("Make a backup remote\n\n{BACKUP_HELP}")
    )]
    backup: bool,

    #[arg(
        long,
        conflicts_with_all = ["no_backup", "no_mirror"],
        help = "Make a mirror",
        long_help = format!("Make a mirror\n\n{MIRROR_HELP}")
    )]
    mirror: bool,

    /// Clear backup role
    #[arg(long, conflicts_with = "no_mirror")]
    no_backup: bool,

    /// Clear mirror role
    #[arg(long)]
    no_mirror: bool,

    #[arg(
        long,
        value_name = "OBJECT",
        conflicts_with_all = ["add_push", "remove_push", "no_push"],
        help = "Objects pushed (tag, ID, or prefix; repeatable)",
        long_help = format!("Objects pushed (tag, ID, or prefix; repeatable)\n\n{PUSH_HELP}")
    )]
    push: Vec<String>,

    /// Add an object to push (repeatable)
    #[arg(long, value_name = "OBJECT", conflicts_with = "no_push")]
    add_push: Vec<String>,

    /// Remove an object to push (repeatable)
    #[arg(long, value_name = "OBJECT", conflicts_with = "no_push")]
    remove_push: Vec<String>,

    /// Clear objects to push
    #[arg(long)]
    no_push: bool,

    #[arg(
        long,
        value_name = "OBJECT",
        conflicts_with_all = ["add_fetch", "remove_fetch", "no_fetch"],
        help = "Objects fetched (tag, ID, or prefix; repeatable)",
        long_help = format!("Objects fetched (tag, ID, or prefix; repeatable)\n\n{FETCH_HELP}")
    )]
    fetch: Vec<String>,

    /// Add an object to fetch (repeatable)
    #[arg(long, value_name = "OBJECT", conflicts_with = "no_fetch")]
    add_fetch: Vec<String>,

    /// Remove an object to fetch (repeatable)
    #[arg(long, value_name = "OBJECT", conflicts_with = "no_fetch")]
    remove_fetch: Vec<String>,

    /// Clear objects to fetch
    #[arg(long)]
    no_fetch: bool,

    /// Skip confirmation prompt
    #[arg(short, long)]
    yes: bool,
}

impl RemoteEditArgs {
    /// What the edit does to the role of `remote`: `None` leaves it,
    /// `Some(None)` clears it, and `Some(Some(_))` sets it. The parser
    /// lets one command give at most one of the four options. Clearing
    /// a role the remote does not have is an error, which is the
    /// message returned.
    fn role(&self, remote: &Remote) -> Result<Option<Option<RemoteRole>>, String> {
        let clears = match (self.no_backup, self.no_mirror) {
            (true, _) => RemoteRole::Backup,
            (_, true) => RemoteRole::Mirror,
            _ => {
                return Ok(match (self.backup, self.mirror) {
                    (true, _) => Some(Some(RemoteRole::Backup)),
                    (_, true) => Some(Some(RemoteRole::Mirror)),
                    _ => None,
                });
            }
        };
        match remote.role {
            Some(role) if role == clears => Ok(Some(None)),
            Some(role) => Err(format!(
                "cannot clear the '{clears}' role of {} because its role is '{role}'",
                remote.name
            )),
            None => Err(format!(
                "cannot clear the '{clears}' role of {} because it has no role",
                remote.name
            )),
        }
    }
}

#[derive(Args)]
pub struct RemoteRenameArgs {
    /// Remote to rename
    name: String,

    /// New remote name
    new_name: String,

    /// Skip confirmation prompt
    #[arg(short, long)]
    yes: bool,
}

#[derive(Args)]
pub struct RemoteDeleteArgs {
    /// Remote names
    #[arg(required = true)]
    names: Vec<String>,

    /// Skip confirmation prompt
    #[arg(short, long)]
    yes: bool,
}

pub fn add(args: RemoteAddArgs) -> Result<(), CliError> {
    let store = open_store("gage remote add")?;
    let role = args.role();
    dialog::run("Add remote", || {
        dialog::step_value("Name", &args.name)?;
        dialog::step_value("URL", &args.url)?;
        if let Some(role) = role {
            dialog::step_value("Role", role)?;
        }
        default_steps(&args.push, &args.fetch)?;
        // Checked before the remote is written, so a bad object leaves
        // no remote behind
        validate_remote_objects(&args.push)
            .and_then(|()| validate_remote_objects(&args.fetch))
            .and_then(|()| {
                let (push, fetch) = (Some(&args.push[..]), Some(&args.fetch[..]));
                check_role_and_defaults(&args.name, role, push, fetch)
            })
            .map_err(|e| DialogError::Failed(e.to_string()))?;
        dialog::confirm(args.yes, true)?;
        let remotes = RemoteStore::from(&store);
        let remote = remotes
            .add(&args.name, &args.url, role)
            .map_err(|e| DialogError::Failed(e.to_string()))?;
        set_defaults(&remotes, &args.name, &args.push, &args.fetch)
            .map_err(|e| DialogError::Failed(e.to_string()))?;
        let role = match remote.role {
            Some(role) => format!(" as a {role} remote"),
            None => String::new(),
        };
        Ok(format!("Added remote {} ({}){role}", remote.name, remote.url).into())
    })
}

/// A remote with a role records no default objects. `role` is the
/// role the remote ends with, and each direction is the default this
/// run gives it, or `None` for one the remote keeps as recorded. A
/// default this run gives is refused as a default; one the remote
/// keeps is to be cleared before the role is set.
fn check_role_and_defaults(
    name: &str,
    role: Option<RemoteRole>,
    push: Option<&[String]>,
    fetch: Option<&[String]>,
) -> Result<(), StoreError> {
    let Some(role) = role else {
        return Ok(());
    };
    for (direction, given) in [("push", push), ("fetch", fetch)] {
        if given.is_some_and(|objects| !objects.is_empty()) {
            return Err(StoreError::RemoteDefaultRole {
                name: name.to_string(),
                role,
                direction,
            });
        }
    }
    Ok(())
}

/// Print the default objects of each direction that has any.
fn default_steps(push: &[String], fetch: &[String]) -> std::io::Result<()> {
    if !push.is_empty() {
        dialog::step_list("Push by default", push.iter().cloned())?;
    }
    if !fetch.is_empty() {
        dialog::step_list("Fetch by default", fetch.iter().cloned())?;
    }
    Ok(())
}

/// Record the default objects of each direction that names any. A
/// direction with none is left as the remote has it.
fn set_defaults(
    remotes: &RemoteStore<'_>,
    name: &str,
    push: &[String],
    fetch: &[String],
) -> Result<(), StoreError> {
    if !push.is_empty() {
        remotes.set_push(name, push)?;
    }
    if !fetch.is_empty() {
        remotes.set_fetch(name, fetch)?;
    }
    Ok(())
}

pub fn list() -> Result<(), CliError> {
    let store = open_store("gage remote list")?;
    let remotes = RemoteStore::from(&store)
        .list()
        .context("gage remote list")?;
    if remotes.is_empty() {
        println!("No remotes found");
        return Ok(());
    }
    let header: Vec<String> = ["Name", "URL", "Role", "Push", "Fetch"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let rows = remotes.iter().map(|r| {
        vec![
            r.name.clone(),
            r.url.clone(),
            r.role.map(|role| role.to_string()).unwrap_or_default(),
            r.push.join("\n"),
            r.fetch.join("\n"),
        ]
    });
    let table = Table::from_iter(std::iter::once(header).chain(rows))
        .with(Style::rounded())
        .modify(Rows::first(), style::tty(Color::FG_BRIGHT_YELLOW))
        .modify(
            Columns::one(0).not(Rows::first()),
            style::tty(Color::FG_BRIGHT_CYAN),
        )
        .to_string();
    println!("{table}");
    Ok(())
}

pub fn edit(args: RemoteEditArgs) -> Result<(), CliError> {
    let store = open_store("gage remote edit")?;
    let remotes = RemoteStore::from(&store);
    let remote = remotes.get(&args.name).context("gage remote edit")?;
    dialog::run("Edit remote", || {
        let failed = DialogError::Failed;
        let push = edited_objects(
            &remote.push,
            &args.push,
            &args.add_push,
            &args.remove_push,
            args.no_push,
        )
        .map_err(|o| failed(format!("{} does not push {o} by default", remote.name)))?;
        let fetch = edited_objects(
            &remote.fetch,
            &args.fetch,
            &args.add_fetch,
            &args.remove_fetch,
            args.no_fetch,
        )
        .map_err(|o| failed(format!("{} does not fetch {o} by default", remote.name)))?;
        let role = args.role(&remote).map_err(failed)?;

        dialog::step_value("Name", &args.name)?;
        if let Some(url) = &args.url {
            dialog::step_value("URL", url)?;
        }
        match role {
            Some(Some(role)) => dialog::step_value("Role", role)?,
            Some(None) => dialog::step_none("Role")?,
            None => {}
        }
        edited_step("Push by default", push.as_deref())?;
        edited_step("Fetch by default", fetch.as_deref())?;
        // Checked before anything is written, so a bad object leaves
        // the remote as it was
        for objects in [&push, &fetch].into_iter().flatten() {
            validate_remote_objects(objects).map_err(|e| failed(e.to_string()))?;
        }
        check_edit(&remote, role, push.as_deref(), fetch.as_deref())
            .map_err(|e| failed(e.to_string()))?;
        dialog::confirm(args.yes, true)?;

        let apply = || -> Result<(), StoreError> {
            if let Some(url) = &args.url {
                remotes.set_url(&args.name, url)?;
            }
            // A role is cleared before a default is recorded, and set
            // after one is cleared: the store refuses a remote that
            // has both at any step
            if role == Some(None) {
                remotes.set_role(&args.name, None)?;
            }
            if let Some(push) = &push {
                remotes.set_push(&args.name, push)?;
            }
            if let Some(fetch) = &fetch {
                remotes.set_fetch(&args.name, fetch)?;
            }
            if let Some(Some(role)) = role {
                remotes.set_role(&args.name, Some(role))?;
            }
            Ok(())
        };
        apply().map_err(|e| failed(e.to_string()))?;
        Ok(format!("Updated remote {}", args.name).into())
    })
}

/// Check what an edit leaves `remote` with before any of it is
/// written: a role and default objects exclude each other. `role`,
/// `push`, and `fetch` are each what the edit sets, or `None` for
/// what it leaves as recorded.
fn check_edit(
    remote: &Remote,
    role: Option<Option<RemoteRole>>,
    push: Option<&[String]>,
    fetch: Option<&[String]>,
) -> Result<(), StoreError> {
    let Some(ends_with) = role.unwrap_or(remote.role) else {
        return Ok(());
    };
    check_role_and_defaults(&remote.name, Some(ends_with), push, fetch)?;
    let kept =
        |given: Option<&[String]>, recorded: &[String]| given.is_none() && !recorded.is_empty();
    let (push, fetch) = (kept(push, &remote.push), kept(fetch, &remote.fetch));
    if push || fetch {
        return Err(StoreError::RemoteRoleDefaults {
            name: remote.name.clone(),
            role: ends_with,
            push,
            fetch,
        });
    }
    Ok(())
}

/// The default objects of one direction after an edit, or `None` when
/// the edit leaves the direction as it is. `clear` empties the list
/// and `replace` takes its place. Otherwise each of `remove` is taken
/// out of `current`, then each of `add` it does not hold is appended.
/// An object to remove that `current` does not hold is the error.
fn edited_objects(
    current: &[String],
    replace: &[String],
    add: &[String],
    remove: &[String],
    clear: bool,
) -> Result<Option<Vec<String>>, String> {
    if clear {
        return Ok(Some(Vec::new()));
    }
    if !replace.is_empty() {
        return Ok(Some(replace.to_vec()));
    }
    if add.is_empty() && remove.is_empty() {
        return Ok(None);
    }
    let mut objects = current.to_vec();
    for object in remove {
        match objects.iter().position(|o| o == object) {
            Some(at) => {
                objects.remove(at);
            }
            None => return Err(object.clone()),
        }
    }
    for object in add {
        if !objects.contains(object) {
            objects.push(object.clone());
        }
    }
    Ok(Some(objects))
}

/// Print the default objects an edit leaves a direction with. A
/// direction the edit does not change prints nothing.
fn edited_step(label: &str, objects: Option<&[String]>) -> std::io::Result<()> {
    match objects {
        None => Ok(()),
        Some([]) => dialog::step_none(label),
        Some(objects) => dialog::step_list(label, objects.iter().cloned()),
    }
}

pub fn rename(args: RemoteRenameArgs) -> Result<(), CliError> {
    let store = open_store("gage remote rename")?;
    let remotes = RemoteStore::from(&store);
    remotes.get(&args.name).context("gage remote rename")?;
    dialog::run("Rename remote", || {
        dialog::step_value("Name", &args.name)?;
        dialog::step_value("New name", &args.new_name)?;
        dialog::confirm(args.yes, true)?;
        let remote = remotes
            .rename(&args.name, &args.new_name)
            .map_err(|e| DialogError::Failed(e.to_string()))?;
        Ok(format!("Renamed remote {} to {}", args.name, remote.name).into())
    })
}

pub fn delete(args: RemoteDeleteArgs) -> Result<(), CliError> {
    let store = open_store("gage remote delete")?;
    let remotes = RemoteStore::from(&store);

    // Resolve every argument before deleting anything, so one bad
    // argument leaves the store untouched
    let known = remotes.list().context("gage remote delete")?;
    let mut lines: Vec<String> = Vec::with_capacity(args.names.len());
    let mut errors = 0;
    for name in &args.names {
        match known.iter().find(|r| &r.name == name) {
            Some(remote) => {
                lines.push(remote_line(remote));
            }
            None => {
                eprintln!(
                    "gage remote delete: {}",
                    StoreError::RemoteNotFound(name.clone())
                );
                errors += 1;
            }
        }
    }
    if errors > 0 {
        return Err(CliError::exit(1));
    }

    let total = args.names.len();
    dialog::run("Delete remotes", || {
        dialog::step_list("Remotes", lines)?;

        cli::log::remark("Nothing on the remote is changed")?;
        dialog::confirm(args.yes, false)?;

        let mut deleted = 0;
        for name in &args.names {
            match remotes.delete(name) {
                Ok(_) => deleted += 1,
                Err(e) => cli::log::warning(format!("{name}: {e}"))?,
            }
        }
        if deleted < total {
            return Err(dialog::partial("Deleted", deleted, total, "remote"));
        }
        Ok(format!("Deleted {}", count(deleted, "remote")).into())
    })
}

/// A remote as a listing names it: its name, its URL, and its role
/// when it has one
pub fn remote_line(remote: &Remote) -> String {
    match remote.role {
        Some(role) => format!("{} {} ({role})", remote.name, remote.url),
        None => format!("{} {}", remote.name, remote.url),
    }
}

/// Open the default store, or `command: <error>`
fn open_store(command: &str) -> Result<Store, CliError> {
    let store = Store::open(&gage_store::store_path()).with_context(|| command.to_string())?;
    Ok(store)
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use crate::{Cli, Command};

    use super::*;

    fn remote_command(argv: &[&str]) -> Result<RemoteCommand, clap::Error> {
        let cli = Cli::try_parse_from([&["gage", "remote"], argv].concat())?;
        let Command::Remote { command } = cli.command else {
            panic!("not a remote command");
        };
        Ok(command)
    }

    /// `--push` and `--fetch` repeat on `add` and `edit`, and `edit`
    /// needs at least one option.
    #[test]
    fn push_and_fetch_repeat_and_edit_needs_one() {
        let Ok(RemoteCommand::Add(add)) = remote_command(&[
            "add",
            "up",
            "/srv/up.git",
            "--push",
            "work",
            "--push",
            "7zzz",
            "--fetch",
            "theirs",
        ]) else {
            panic!("not a remote add");
        };
        assert_eq!(add.push, ["work", "7zzz"]);
        assert_eq!(add.fetch, ["theirs"]);

        let Ok(RemoteCommand::Add(add)) = remote_command(&["add", "up", "/srv/up.git"]) else {
            panic!("not a remote add");
        };
        assert!(add.push.is_empty() && add.fetch.is_empty());

        let Ok(RemoteCommand::Edit(edit)) = remote_command(&["edit", "up", "--fetch", "theirs"])
        else {
            panic!("not a remote edit");
        };
        assert!(edit.push.is_empty());
        assert_eq!(edit.fetch, ["theirs"]);

        let Err(err) = remote_command(&["edit", "up"]) else {
            panic!("edit parsed with no option");
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    /// Every attribute `edit` changes has an option, a replacement
    /// excludes an addition or removal of the same direction, and a
    /// mark excludes its clearing.
    #[test]
    fn edit_options_parse_and_conflict() {
        let Ok(RemoteCommand::Edit(edit)) = remote_command(&[
            "edit",
            "up",
            "--url",
            "/srv/new.git",
            "--no-backup",
            "--add-push",
            "a",
            "--remove-push",
            "b",
            "--no-fetch",
        ]) else {
            panic!("not a remote edit");
        };
        assert_eq!(edit.url.as_deref(), Some("/srv/new.git"));
        assert!(edit.no_backup && !edit.backup && !edit.mirror && !edit.no_mirror);
        assert_eq!(edit.add_push, ["a"]);
        assert_eq!(edit.remove_push, ["b"]);
        assert!(edit.no_fetch);

        for only in [
            &["--backup"][..],
            &["--mirror"],
            &["--no-backup"],
            &["--no-mirror"],
            &["--no-push"],
            &["--url", "/x.git"],
        ] {
            assert!(
                remote_command(&[&["edit", "up"], only].concat()).is_ok(),
                "{only:?}"
            );
        }
        for conflict in [
            &["--backup", "--mirror"][..],
            &["--backup", "--no-backup"],
            &["--backup", "--no-mirror"],
            &["--mirror", "--no-backup"],
            &["--mirror", "--no-mirror"],
            &["--no-backup", "--no-mirror"],
            &["--push", "a", "--no-push"],
            &["--push", "a", "--add-push", "b"],
            &["--add-fetch", "a", "--no-fetch"],
            &["--fetch", "a", "--remove-fetch", "b"],
        ] {
            let Err(err) = remote_command(&[&["edit", "up"], conflict].concat()) else {
                panic!("parsed {conflict:?}");
            };
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{conflict:?}"
            );
        }

        let Ok(RemoteCommand::Rename(rename)) = remote_command(&["rename", "old", "new", "-y"])
        else {
            panic!("not a remote rename");
        };
        assert_eq!(
            (rename.name.as_str(), rename.new_name.as_str()),
            ("old", "new")
        );
        assert!(rename.yes);
    }

    /// `add` and `edit` each take `--backup` or `--mirror` and not
    /// both, `edit` clears a role with `--no-backup` or `--no-mirror`
    /// when the remote has that role, and `--role` and `--no-role` are
    /// gone.
    #[test]
    fn add_and_edit_take_a_role_flag() {
        let remote = |role| Remote {
            name: "up".to_string(),
            url: "/srv/up.git".to_string(),
            role,
            push: Vec::new(),
            fetch: Vec::new(),
        };
        for (flag, clear, role, other) in [
            (
                "--backup",
                "--no-backup",
                RemoteRole::Backup,
                RemoteRole::Mirror,
            ),
            (
                "--mirror",
                "--no-mirror",
                RemoteRole::Mirror,
                RemoteRole::Backup,
            ),
        ] {
            let Ok(RemoteCommand::Add(add)) = remote_command(&["add", "up", "/srv/up.git", flag])
            else {
                panic!("not a remote add");
            };
            assert_eq!(add.role(), Some(role));
            let Ok(RemoteCommand::Edit(edit)) = remote_command(&["edit", "up", flag]) else {
                panic!("not a remote edit");
            };
            for recorded in [None, Some(role), Some(other)] {
                assert_eq!(edit.role(&remote(recorded)), Ok(Some(Some(role))));
            }
            let Ok(RemoteCommand::Edit(edit)) = remote_command(&["edit", "up", clear]) else {
                panic!("not a remote edit");
            };
            assert_eq!(edit.role(&remote(Some(role))), Ok(Some(None)));
            assert_eq!(
                edit.role(&remote(Some(other))),
                Err(format!(
                    "cannot clear the '{role}' role of up because its role is '{other}'"
                ))
            );
            assert_eq!(
                edit.role(&remote(None)),
                Err(format!(
                    "cannot clear the '{role}' role of up because it has no role"
                ))
            );
        }
        let Ok(RemoteCommand::Edit(edit)) = remote_command(&["edit", "up", "--no-push"]) else {
            panic!("not a remote edit");
        };
        assert_eq!(edit.role(&remote(Some(RemoteRole::Backup))), Ok(None));
        let Ok(RemoteCommand::Add(add)) = remote_command(&["add", "up", "/srv/up.git"]) else {
            panic!("not a remote add");
        };
        assert_eq!(add.role(), None);

        let Err(err) = remote_command(&["add", "up", "/srv/up.git", "--backup", "--mirror"]) else {
            panic!("parsed two roles");
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        for gone in [
            &["add", "up", "/srv/up.git", "--role", "backup"][..],
            &["add", "up", "/srv/up.git", "-b"],
            &["edit", "up", "--role", "backup"],
            &["edit", "up", "--no-role"],
        ] {
            let Err(err) = remote_command(gone) else {
                panic!("parsed {gone:?}");
            };
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::UnknownArgument,
                "{gone:?}"
            );
        }
    }

    /// An edit is checked against what it leaves the remote with: a
    /// default it gives a remote with a role is refused, a role it
    /// gives a remote that keeps a default says to clear it, and an
    /// edit that clears one while setting the other passes.
    #[test]
    fn an_edit_is_refused_when_it_leaves_a_role_with_defaults() {
        let objects = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let remote = |role, push: &[&str], fetch: &[&str]| Remote {
            name: "up".to_string(),
            url: "/srv/up.git".to_string(),
            role,
            push: objects(push),
            fetch: objects(fetch),
        };
        let work = objects(&["work"]);
        let message = |result: Result<(), StoreError>| result.unwrap_err().to_string();

        let backup = remote(Some(RemoteRole::Backup), &[], &[]);
        assert_eq!(
            message(check_edit(&backup, None, Some(&work), None)),
            "cannot set objects to push for up because its role is 'backup'"
        );
        assert_eq!(
            message(check_edit(&backup, None, None, Some(&work))),
            "cannot set objects to fetch for up because its role is 'backup'"
        );
        check_edit(&backup, None, Some(&[]), Some(&[])).unwrap();
        check_edit(&backup, Some(None), Some(&work), None).unwrap();
        check_edit(&backup, Some(Some(RemoteRole::Mirror)), None, None).unwrap();

        let with_defaults = remote(None, &["work"], &["theirs"]);
        assert_eq!(
            message(check_edit(
                &with_defaults,
                Some(Some(RemoteRole::Mirror)),
                None,
                None
            )),
            "cannot set the role of up to 'mirror' because it records objects to push and fetch - \
             use 'gage remote edit up --no-push --no-fetch' first"
        );
        assert_eq!(
            message(check_edit(
                &with_defaults,
                Some(Some(RemoteRole::Backup)),
                Some(&[]),
                None
            )),
            "cannot set the role of up to 'backup' because it records objects to fetch - \
             use 'gage remote edit up --no-fetch' first"
        );
        let role = Some(Some(RemoteRole::Backup));
        check_edit(&with_defaults, role, Some(&[]), Some(&[])).unwrap();
        check_edit(&with_defaults, None, Some(&work), None).unwrap();

        assert_eq!(
            message(check_role_and_defaults(
                "new",
                Some(RemoteRole::Mirror),
                Some(&[]),
                Some(&work)
            )),
            "cannot set objects to fetch for new because its role is 'mirror'"
        );
        check_role_and_defaults("new", None, Some(&work), Some(&work)).unwrap();
    }

    #[test]
    fn remote_line_names_the_role_of_a_remote_that_has_one() {
        let mut remote = Remote {
            name: "site".to_string(),
            url: "/srv/site.git".to_string(),
            role: Some(RemoteRole::Mirror),
            push: Vec::new(),
            fetch: Vec::new(),
        };
        assert_eq!(remote_line(&remote), "site /srv/site.git (mirror)");
        remote.role = Some(RemoteRole::Backup);
        assert_eq!(remote_line(&remote), "site /srv/site.git (backup)");
        remote.role = None;
        assert_eq!(remote_line(&remote), "site /srv/site.git");
    }

    #[test]
    fn edited_objects_clears_replaces_removes_then_adds() {
        let objects = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let current = objects(&["a", "b"]);
        let none: Vec<String> = Vec::new();

        assert_eq!(
            edited_objects(&current, &none, &none, &none, false),
            Ok(None)
        );
        assert_eq!(
            edited_objects(&current, &none, &none, &none, true),
            Ok(Some(none.clone()))
        );
        assert_eq!(
            edited_objects(&current, &objects(&["c"]), &none, &none, false),
            Ok(Some(objects(&["c"])))
        );
        // An object the list holds is not added twice
        assert_eq!(
            edited_objects(
                &current,
                &none,
                &objects(&["b", "c"]),
                &objects(&["a"]),
                false
            ),
            Ok(Some(objects(&["b", "c"])))
        );
        assert_eq!(
            edited_objects(&current, &none, &none, &objects(&["a", "b"]), false),
            Ok(Some(none.clone()))
        );
        assert_eq!(
            edited_objects(&current, &none, &none, &objects(&["z"]), false),
            Err("z".to_string())
        );
    }

    /// An edit replaces the default of each direction it names and
    /// leaves the other as the remote has it.
    #[test]
    fn set_defaults_leaves_an_unnamed_direction_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.git");
        gage_store::set_site("tester@testhost").unwrap();
        gage_store::init(&path).unwrap();
        let store = Store::open_with_cache_root(&path, &tmp.path().join("cache")).unwrap();
        let remotes = RemoteStore::from(&store);
        remotes.add("up", "/srv/up.git", None).unwrap();
        let objects = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();

        set_defaults(&remotes, "up", &objects(&["work"]), &objects(&["theirs"])).unwrap();
        set_defaults(&remotes, "up", &objects(&["other"]), &[]).unwrap();
        let remote = remotes.get("up").unwrap();
        assert_eq!(remote.push, ["other"]);
        assert_eq!(remote.fetch, ["theirs"]);
    }
}
