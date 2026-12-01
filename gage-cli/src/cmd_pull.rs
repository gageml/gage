//! `gage pull`: fetch from a repository and merge what was fetched.
//!
//! The repository is a configured remote or a bare Git URL or path.
//! The objects are selected as `gage fetch` selects them, fetched
//! into the repository's tracking refs, and merged as `gage merge`
//! merges them, in one run.
//!
//! A remote with a role is not pulled from. What a backup remote
//! holds is taken back whole by `gage restore`, which fetches and
//! merges through [`pull`] as this command does. A mirror is fetched
//! whole and merged from by named objects, as two steps.
//!
//! A URL is fetched into a transient namespace that is deleted before
//! the command exits, so the store keeps no record of the URL. The
//! namespace is deleted on the error path too; a run that ends another
//! way leaves one behind, and the next URL pull clears it.

use anyhow::Context;
use clap::Args;
use gage_store::{FetchSource, MergeReport, RemoteStore, Side, Store};

use crate::cmd_fetch::{TransferPlan, plan_transfer, prefix_lines, selected_objects, transfer};
use crate::cmd_merge::{ResolveArgs, Run, merge, print_report};
use crate::dialog;
use crate::error::CliError;
use crate::remote_role::{Transfer, served_role};

#[derive(Args)]
pub struct PullArgs {
    /// Remote or URL to pull from
    ///
    /// A remote name from `gage remote add`, or any Git URL or path.
    /// A URL is pulled without adding a remote, and nothing of it
    /// stays in the store but the merged objects
    repository: String,

    /// Objects to pull (tag, ID, or prefix)
    ///
    /// Tag names, object IDs, or unique ID prefixes as the remote
    /// has them. Everything an object links is pulled with it. With
    /// none, objects that remote records as its fetch default are
    /// pulled; pass --all to pull the whole remote
    objects: Vec<String>,

    /// Pull every object and tag from remote
    ///
    /// Required when no object is named and remote records no fetch
    /// default. The pull still previews the
    /// counts and asks to continue
    #[arg(short, long, conflicts_with = "objects")]
    all: bool,

    #[command(flatten)]
    resolve: ResolveArgs,

    /// Skip confirmation prompt
    #[arg(short, long)]
    yes: bool,
}

pub fn main(args: PullArgs) -> Result<(), CliError> {
    let store = Store::open(&gage_store::store_path()).context("gage pull")?;
    let remotes = RemoteStore::from(&store);
    let repository = remotes.resolve(&args.repository).context("gage pull")?;
    served_role(&remotes, &repository, Transfer::Pull).context("gage pull")?;
    let source = FetchSource::from(repository);
    let objects = selected_objects(
        &remotes,
        source.repository(),
        args.objects,
        args.all,
        "pull",
    )
    .context("gage pull")?;

    if source.is_transient() {
        remotes.clear_transient().context("gage pull")?;
    }
    let remote = source.repository().name().to_string();
    // The dialog previews and confirms; the fetch runs after it, so
    // git's own output lands outside the dialog
    let mut plan: Option<TransferPlan> = None;
    dialog::run(&format!("Pull from {remote}"), || {
        plan_transfer(&remotes, &source, &objects, args.yes, &mut plan)
    })?;
    let Some(plan) = plan else {
        return Ok(());
    };

    let result = pull(&store, &source, &plan, args.resolve.side());
    let discarded = remotes.discard(&source);
    let report = match result {
        Ok(report) => report,
        Err(message) => {
            let mut lines = prefix_lines("gage pull", &message);
            if let Err(e) = discarded {
                lines.push_str(&format!("\ngage pull: {e}"));
            }
            return Err(CliError::message(lines));
        }
    };
    print_report(Run::Pull, &remote, &report);
    discarded.context("gage pull")?;
    if report.conflicts().next().is_some() {
        return Err(CliError::exit(1));
    }
    Ok(())
}

/// Fetch what `plan` settled and merge exactly what the fetch took.
/// An error is the lines to show.
pub fn pull(
    store: &Store,
    source: &FetchSource,
    plan: &TransferPlan,
    choose: Option<Side>,
) -> Result<MergeReport, String> {
    let fetched = transfer(store, source, plan)?;
    merge(store, source, fetched.as_ref(), choose)
}

#[cfg(test)]
mod tests {
    use gage_store::{Outcome, Repository, TagStore};

    use super::*;
    use crate::cmd_fetch::Objects;
    use crate::cmd_fetch::tests::{note, object_ref, pair, plan};

    fn pull_objects(store: &Store, source: &FetchSource, objects: &Objects) -> MergeReport {
        pull(store, source, &plan(store, source, objects), None).unwrap()
    }

    /// A pull of a remote fetches and merges in one run, as a fetch
    /// followed by a merge would.
    #[test]
    fn a_pull_fetches_and_merges() {
        let (_tmp, up, down) = pair();
        let id = note(&up, "n");
        let source = FetchSource::from(Repository::from_remote("up"));

        let report = pull_objects(&down, &source, &Objects::All);

        assert_eq!(
            down.rev_parse(&object_ref(&id)).unwrap(),
            up.rev_parse(&object_ref(&id)).unwrap()
        );
        assert_eq!(report.outcomes.len(), 1);
        assert_eq!(report.outcomes[0].outcome, Outcome::Created);
        assert!(
            down.tracking_refs(&source)
                .unwrap()
                .contains_key(&object_ref(&id))
        );
    }

    /// A named pull merges the named object and what it links and
    /// nothing else the remote has.
    #[test]
    fn a_named_pull_merges_only_what_the_names_reach() {
        let (_tmp, up, down) = pair();
        let id = note(&up, "n");
        let other = note(&up, "other");
        TagStore::from(&up).add("v1", &id, false).unwrap();
        let source = FetchSource::from(Repository::from_remote("up"));

        pull_objects(&down, &source, &Objects::Named(vec!["v1".to_string()]));

        assert!(down.rev_parse(&object_ref(&id)).unwrap().is_some());
        assert_eq!(down.rev_parse(&object_ref(&other)).unwrap(), None);
        assert_eq!(TagStore::from(&down).resolve("v1").unwrap().unwrap().id, id);
    }

    /// A side for conflicts goes with named objects, and is refused
    /// with --all. The option that selected objects by type is gone.
    #[test]
    fn a_side_is_refused_without_named_objects() {
        use clap::Parser;

        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            args: PullArgs,
        }
        let parse = |args: &[&str]| Cli::try_parse_from([&["pull", "up"], args].concat());

        for side in ["--ours", "--theirs"] {
            assert!(parse(&["7zz", side]).is_ok(), "{side}");
            assert!(parse(&["--all", side]).is_err(), "--all {side}");
        }
        let Err(err) = parse(&["--type", "issue"]) else {
            panic!("parsed --type");
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    /// A pull of a URL merges through a transient namespace, and
    /// discarding it leaves no tracking ref of the URL behind.
    #[test]
    fn a_pull_of_a_url_merges_and_keeps_no_tracking_refs() {
        let (_tmp, up, down) = pair();
        let id = note(&up, "n");
        let remotes = RemoteStore::from(&down);
        let source = FetchSource::from(remotes.resolve(up.path().to_str().unwrap()).unwrap());
        assert!(source.is_transient());

        pull_objects(&down, &source, &Objects::All);
        assert_eq!(remotes.discard(&source).unwrap(), 1);

        assert!(down.rev_parse(&object_ref(&id)).unwrap().is_some());
        assert!(down.tracking_refs(&source).unwrap().is_empty());
    }
}
