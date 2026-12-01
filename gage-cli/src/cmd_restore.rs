//! `gage restore`: take back everything a backup remote holds.
//!
//! The repository is a remote that has the backup role. Everything it
//! holds is fetched into its tracking refs and merged into the
//! store's objects in one run, as `gage pull --all` does for a remote
//! with no role, through the same preview, confirmation, fetch, and
//! merge. A backup remote is the one remote `gage fetch` and
//! `gage pull` refuse, so this command is the way back from a backup.
//!
//! With no argument the store's one backup remote is restored from. A
//! store with several has no one to choose, so the remote is named.
//!
//! A divergence the type can merge is merged; one it cannot is
//! reported as a conflict and left, and `--ours` or `--theirs` on a
//! later run settles every such conflict for one side.

use anyhow::Context;
use clap::Args;
use gage_store::{FetchSource, Remote, RemoteRole, RemoteStore, Repository, Side, Store};

use crate::cmd_fetch::{Objects, TransferPlan, plan_transfer, prefix_lines};
use crate::cmd_merge::{Run, print_report};
use crate::cmd_pull::pull;
use crate::dialog;
use crate::error::CliError;

#[derive(Args)]
pub struct RestoreArgs {
    /// Backup remote to restore from
    ///
    /// A remote added with `gage remote add --role backup`. Optional
    /// when store has one backup remote
    #[arg(value_name = "REPOSITORY")]
    repository: Option<String>,

    /// Keep local side on conflict
    #[arg(long, conflicts_with = "theirs")]
    ours: bool,

    /// Take remote side on conflict
    #[arg(long)]
    theirs: bool,

    /// Skip confirmation prompt
    #[arg(short, long)]
    yes: bool,
}

impl RestoreArgs {
    /// The side the options name, when either is given.
    fn side(&self) -> Option<Side> {
        match (self.ours, self.theirs) {
            (true, _) => Some(Side::Ours),
            (_, true) => Some(Side::Theirs),
            _ => None,
        }
    }
}

pub fn main(args: RestoreArgs) -> Result<(), CliError> {
    let store = Store::open(&gage_store::store_path()).context("gage restore")?;
    let remotes = RemoteStore::from(&store);
    let known = remotes.list().context("gage restore")?;
    let remote = backup_remote(args.repository.as_deref(), &known).context("gage restore")?;
    let source = FetchSource::from(Repository::from_remote(&remote));

    // The dialog previews and confirms; the fetch runs after it, so
    // git's own output lands outside the dialog
    let mut plan: Option<TransferPlan> = None;
    dialog::run(&format!("Restore from {remote}"), || {
        plan_transfer(&remotes, &source, &Objects::All, args.yes, &mut plan)
    })?;
    let Some(plan) = plan else {
        return Ok(());
    };

    let report = pull(&store, &source, &plan, args.side())
        .map_err(|message| CliError::message(prefix_lines("gage restore", &message)))?;
    print_report(Run::Restore, &remote, &report);
    if report.conflicts().next().is_some() {
        return Err(CliError::exit(1));
    }
    Ok(())
}

/// The backup remote a restore reads: the one named, or with none
/// named the only backup remote among `known`. A name that is not a
/// backup remote, and no name where the store has none or several,
/// are errors.
fn backup_remote(named: Option<&str>, known: &[Remote]) -> anyhow::Result<String> {
    let Some(name) = named else {
        let backups: Vec<&str> = known
            .iter()
            .filter(|r| r.role == Some(RemoteRole::Backup))
            .map(|r| r.name.as_str())
            .collect();
        return match backups.as_slice() {
            [one] => Ok(one.to_string()),
            [] => anyhow::bail!(
                "a backup remote is required; add one with gage remote add --role backup"
            ),
            several => anyhow::bail!(
                "store has {} backup remotes; name one to restore from: {}",
                several.len(),
                several.join(", ")
            ),
        };
    };
    match known.iter().find(|r| r.name == name).map(|r| r.role) {
        Some(Some(RemoteRole::Backup)) => Ok(name.to_string()),
        Some(Some(RemoteRole::Mirror)) => anyhow::bail!(
            "{name} is a mirror remote, which is not restored from; fetch it with \
             gage fetch {name} and merge named objects with gage merge {name} <OBJECT>..."
        ),
        Some(None) => anyhow::bail!(
            "remote {name} is not a backup remote; pull from it with gage pull {name}, \
             or give it the role with gage remote edit {name} --role backup"
        ),
        None => anyhow::bail!(
            "{name} is not a remote; restore takes a backup remote, and a URL or path \
             is fetched and merged with gage pull"
        ),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use gage_store::{Outcome, TagStore};

    use super::*;
    use crate::cmd_fetch::tests::{note, object_ref, open_store, plan};

    fn remote(name: &str, role: Option<RemoteRole>) -> Remote {
        Remote {
            name: name.to_string(),
            url: format!("/srv/{name}.git"),
            role,
            push: Vec::new(),
            fetch: Vec::new(),
        }
    }

    #[test]
    fn a_restore_with_no_name_takes_the_only_backup_remote() {
        let backup = Some(RemoteRole::Backup);
        let known = [
            remote("nas", backup),
            remote("site", Some(RemoteRole::Mirror)),
            remote("up", None),
            remote("offsite", backup),
        ];
        let message =
            |named, known: &[Remote]| backup_remote(named, known).unwrap_err().to_string();

        assert_eq!(backup_remote(None, &known[..3]).unwrap(), "nas");
        assert_eq!(backup_remote(Some("offsite"), &known).unwrap(), "offsite");
        assert_eq!(
            message(None, &known[1..3]),
            "a backup remote is required; add one with gage remote add --role backup"
        );
        assert_eq!(
            message(None, &known),
            "store has 2 backup remotes; name one to restore from: nas, offsite"
        );
    }

    #[test]
    fn a_restore_from_a_name_that_is_not_a_backup_remote_is_refused() {
        let known = [
            remote("nas", Some(RemoteRole::Backup)),
            remote("site", Some(RemoteRole::Mirror)),
            remote("up", None),
        ];
        let message = |name| backup_remote(Some(name), &known).unwrap_err().to_string();

        assert_eq!(
            message("site"),
            "site is a mirror remote, which is not restored from; fetch it with \
             gage fetch site and merge named objects with gage merge site <OBJECT>..."
        );
        assert_eq!(
            message("up"),
            "remote up is not a backup remote; pull from it with gage pull up, \
             or give it the role with gage remote edit up --role backup"
        );
        assert_eq!(
            message("/srv/nas.git"),
            "/srv/nas.git is not a remote; restore takes a backup remote, and a URL or path \
             is fetched and merged with gage pull"
        );
    }

    /// A restore into an empty store takes every object and tag the
    /// backup remote holds, each at the commit the remote has.
    #[test]
    fn a_restore_into_an_empty_store_reproduces_what_the_backup_remote_holds() {
        let tmp = tempfile::tempdir().unwrap();
        let held = open_store(tmp.path(), "held");
        let ids = [note(&held, "a"), note(&held, "b")];
        TagStore::from(&held).add("v1", &ids[0], false).unwrap();
        let empty = open_store(tmp.path(), "empty");
        RemoteStore::from(&empty)
            .add(
                "offsite",
                held.path().to_str().unwrap(),
                Some(RemoteRole::Backup),
            )
            .unwrap();
        let source = FetchSource::from(Repository::from_remote("offsite"));

        let plan = plan(&empty, &source, &Objects::All);
        let report = pull(&empty, &source, &plan, None).unwrap();

        assert_eq!(report.outcomes.len(), 3);
        assert!(
            report
                .outcomes
                .iter()
                .all(|o| o.outcome == Outcome::Created)
        );
        for id in &ids {
            assert_eq!(
                empty.rev_parse(&object_ref(id)).unwrap(),
                held.rev_parse(&object_ref(id)).unwrap()
            );
            assert_eq!(empty.resolve_id(id).unwrap().0, *id);
        }
        let tag = TagStore::from(&empty).resolve("v1").unwrap().unwrap();
        assert_eq!(tag.id, ids[0]);
    }

    /// The remote is optional, a side settles conflicts with no
    /// object named, and the two sides exclude each other.
    #[test]
    fn restore_takes_an_optional_remote_and_one_side() {
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            args: RestoreArgs,
        }
        let parse = |args: &[&str]| Cli::try_parse_from([&["restore"], args].concat());

        let args = parse(&[]).ok().unwrap().args;
        assert!(args.repository.is_none() && args.side().is_none() && !args.yes);
        let args = parse(&["offsite", "--theirs", "-y"]).ok().unwrap().args;
        assert_eq!(args.repository.as_deref(), Some("offsite"));
        assert_eq!(args.side(), Some(Side::Theirs));
        assert!(args.yes);
        assert_eq!(
            parse(&["--ours"]).ok().unwrap().args.side(),
            Some(Side::Ours)
        );
        assert!(parse(&["--ours", "--theirs"]).is_err());
        assert!(parse(&["offsite", "7zz"]).is_err());
        assert!(parse(&["--all"]).is_err());
    }
}
