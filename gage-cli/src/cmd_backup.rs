//! `gage backup`: send the whole store to its backup remotes.
//!
//! A run with no argument backs up to every remote that carries the
//! backup flag, and a run with arguments backs up to each one named.
//! The remotes are taken in turn, each with its own preview and its
//! own confirmation of a replacement or a deletion. A remote that
//! fails does not stop the run: the rest are still backed up and the
//! command then fails naming each remote that was not completed.
//!
//! Every session in each configured source is added to the store
//! first, so the backup covers what the sources hold as well as what
//! the store already had. Then every object and tag ref goes. A
//! configured remote must carry the backup flag, which is the user's
//! standing statement that it may hold everything; the store's
//! `pre-push` hook accepts the push on that flag alone. A bare Git URL
//! or path carries no flag, so the confirmation that names it is the
//! statement, and the push carries the approval digest of the whole
//! set as `gage push` does.
//!
//! Several stores may back up to one remote, so the remote can hold
//! what this store lacks. A ref the remote holds at a commit that
//! continues the store's commit is behind: another store sent a later
//! edit. It is counted and never sent, with `--force` or without,
//! because sending it would replace the later edit with the earlier
//! one. A ref the remote holds and the store does not is remote-only.
//! It is left alone and not mentioned; `--prune` deletes it.
//!
//! A ref the remote holds at a commit that neither continues the
//! store's commit nor is continued by it is diverged, as every ref is
//! after a store is deleted and rebuilt from its sources. A remote
//! commit the store does not hold is diverged too, because the store
//! cannot tell which case it is. Diverged refs are listed, left alone,
//! and reported as an error because the backup is incomplete;
//! `--force` replaces the remote's commit.

use std::num::NonZeroUsize;

use anyhow::{Context, bail};
use clap::Args;
use cliclack as cli;
use gage_core::config::Config;
use gage_core::uuid::short_uuid;
use gage_store::{
    OBJECT_REFS, PushSet, Remote, RemoteDiff, RemoteStore, Repository, Store, StoreError, TAG_REFS,
};

use crate::cmd_session;
use crate::dialog::{self, DialogError};
use crate::error::CliError;
use crate::human::count;
use crate::source::SOURCE_HELP;

/// Refs listed by name in the dialog before the rest is a count.
const LIST_CAP: usize = 10;

#[derive(Args)]
pub struct BackupArgs {
    /// Backup remotes or URLs (default all backup remotes)
    ///
    /// Each is a remote added with `gage remote add --backup`, or any
    /// Git URL or path. With none given, store is backed up to every
    /// backup remote
    #[arg(value_name = "REPOSITORY")]
    repositories: Vec<String>,

    /// Add sessions from SOURCE before backup (repeatable)
    ///
    /// Replaces the configured backup.native list for this run.
    #[arg(
        short = 'N',
        long,
        value_name = "SOURCE",
        long_help = format!("Add sessions from SOURCE before backup (repeatable)\n\n\
Replaces the configured backup.native list for this run.\n\n{SOURCE_HELP}")
    )]
    native: Vec<String>,

    /// Back up stored sessions only
    ///
    /// Sends the store as it is; no source is read first.
    #[arg(short = 'S', long, conflicts_with = "native")]
    stored: bool,

    /// Replace diverged objects and tags on remote
    ///
    /// Replace diverged objects and tags on remote. A diverged object is one the remote holds with a history the
    /// store's copy does not continue, as every object is after a
    /// store is deleted and rebuilt from its sources. Without this
    /// flag diverged objects are listed, left alone, and reported as
    /// an error once the rest is sent. An object the remote holds a
    /// newer edit of is not diverged and is never replaced
    #[arg(long)]
    force: bool,

    /// Delete objects and tags only on remote
    ///
    /// Delete objects and tags only on remote: those the remote holds
    /// and the store does not. An object deleted in store is kept as a deletion record and is
    /// backed up, not pruned. Without this flag such objects and tags
    /// are left alone
    #[arg(long)]
    prune: bool,

    /// Send up to N objects and tags and stop
    ///
    /// Experimental. Sends in one transfer up to N of what a remote
    /// lacks and reports how many are not yet sent. Run again to send
    /// more. Use when a remote rejects a backup of everything at once
    #[arg(long, value_name = "N")]
    one_batch: Option<NonZeroUsize>,

    /// Skip confirmation prompt
    #[arg(short, long)]
    yes: bool,
}

pub async fn main(args: BackupArgs) -> Result<(), CliError> {
    let config = Config::load().context("gage backup")?;
    let sources: Vec<String> = if args.stored {
        Vec::new()
    } else if args.native.is_empty() {
        config.backup.native.clone()
    } else {
        args.native.clone()
    };
    let store = Store::open(&gage_store::store_path()).context("gage backup")?;
    let remotes = RemoteStore::from(&store);
    let known = remotes.list().context("gage backup")?;
    let targets = targets(&args.repositories, &known)?;
    let names: Vec<&str> = targets.iter().map(Repository::name).collect();
    let run = Run {
        store: &store,
        remotes: &remotes,
        max_bytes: config.storage.max_session_size.bytes(),
        force: args.force,
        prune: args.prune,
        one_batch: args.one_batch,
        yes: args.yes,
    };

    let mut failed: Vec<&str> = Vec::new();
    for (index, repository) in targets.iter().enumerate() {
        // The first remote's dialog confirms the run and adds the
        // sources, so the remotes after it start at their preview
        let lead = (index == 0).then_some(Lead {
            targets: &names,
            sources: &sources,
        });
        match run.backup_to(repository, lead).await? {
            Outcome::Complete => {}
            Outcome::Stopped => break,
            Outcome::Failed(error) if targets.len() == 1 => {
                return Err(error.map_or_else(|| CliError::exit(1), CliError::from));
            }
            Outcome::Failed(error) => {
                if let Some(error) = error {
                    eprintln!("{error:#}");
                }
                failed.push(repository.name());
            }
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(CliError::message(incomplete_message(&failed)))
    }
}

/// The repositories a run backs up to: every backup remote when no
/// argument is given, else each argument as a backup remote or as a
/// Git URL or path. An argument given twice is one target.
fn targets(args: &[String], known: &[Remote]) -> Result<Vec<Repository>, CliError> {
    if args.is_empty() {
        let all: Vec<Repository> = known
            .iter()
            .filter(|r| r.backup)
            .map(|r| Repository::from_remote(&r.name))
            .collect();
        if all.is_empty() {
            return Err(CliError::message(
                "gage backup: a backup remote or URL is required; add one with gage remote add --backup",
            ));
        }
        return Ok(all);
    }
    let mut targets = Vec::with_capacity(args.len());
    for arg in args {
        let repository = match known.iter().find(|r| &r.name == arg) {
            Some(found) if found.backup => Repository::from_remote(arg),
            Some(_) => {
                return Err(CliError::message(format!(
                    "gage backup: remote {arg} is not a backup target; add one with gage remote add --backup"
                )));
            }
            None => Repository::from_url(arg).context("gage backup")?,
        };
        if !targets.contains(&repository) {
            targets.push(repository);
        }
    }
    Ok(targets)
}

/// What every remote of one run shares.
struct Run<'a> {
    store: &'a Store,
    remotes: &'a RemoteStore<'a>,
    max_bytes: u64,
    force: bool,
    prune: bool,
    one_batch: Option<NonZeroUsize>,
    yes: bool,
}

/// What the first remote's dialog shows and does for the whole run.
struct Lead<'a> {
    targets: &'a [&'a str],
    sources: &'a [String],
}

/// How the backup to one remote ended.
enum Outcome {
    Complete,
    /// The user declined or interrupted a prompt, which ends the run
    Stopped,
    /// The remote was not completed. The error is absent when the
    /// dialog already printed it.
    Failed(Option<anyhow::Error>),
}

impl Run<'_> {
    /// Backs up to one remote. `Err` is a failure before the sources
    /// were added, which ends the run; a failure after that is the
    /// remote's own and is an `Outcome`.
    async fn backup_to(
        &self,
        repository: &Repository,
        lead: Option<Lead<'_>>,
    ) -> Result<Outcome, CliError> {
        let remote = repository.name();

        // The dialog adds the sources, previews, and confirms; the push
        // runs after it, so git's own output lands outside the dialog
        let mut prepared = lead.is_none();
        let mut planned: Option<(RemoteDiff, PushSet, usize)> = None;
        let shown = dialog::run_async(&format!("Backup to {remote}"), || async {
            if let Some(lead) = &lead {
                if lead.targets.len() > 1 {
                    let targets = lead.targets.iter().map(ToString::to_string);
                    dialog::step_list("Backup targets", targets)?;
                }
                if !lead.sources.is_empty() {
                    dialog::step_list("Sources", lead.sources.iter().cloned())?;
                }
                dialog::confirm(self.yes, false)?;
                for source in lead.sources {
                    let added = cmd_session::add_all(self.store, source, self.max_bytes).await?;
                    cli::log::info(added)?;
                }
                prepared = true;
            }
            let diff = self
                .remotes
                .diff_remote(repository)
                .map_err(|e| DialogError::Other(e.into()))?;
            // The preview describes the whole plan; the warnings and the
            // push below describe the batch this run sends
            let plan = push_set(&diff, self.force, self.prune);
            cli::log::remark(summary_lines(&diff, &plan).join("\n"))?;
            let total = plan.len();
            let set = match self.one_batch {
                Some(limit) => first_batch(plan, limit.get()),
                None => plan,
            };
            let unsent = total - set.len();
            if !diff.diverged.is_empty() {
                let label = if self.force {
                    "Replacing diverged refs"
                } else {
                    "Diverged refs (not sent)"
                };
                let lines = local_ref_lines(self.store, &diff.diverged)
                    .map_err(|e| DialogError::Other(e.into()))?;
                dialog::step_list(label, capped(lines))?;
            }
            if self.prune && !diff.remote_only.is_empty() {
                let lines = diff.remote_only.iter().map(|name| remote_ref_line(name));
                dialog::step_list("Deleting refs only on remote", capped(lines.collect()))?;
            }
            let destructive = !set.force.is_empty() || !set.delete.is_empty();
            if destructive {
                cli::log::warning(
                    effect_lines(set.force.len(), set.delete.len(), remote).join("\n"),
                )?;
            }
            if destructive && !self.yes {
                cli::log::remark(dialog::IRREVERSIBLE)?;
                let prompt = replace_prompt(set.force.len(), set.delete.len(), remote);
                dialog::confirm_prompt(false, &prompt, false)?;
            }
            let message = if unsent > 0 {
                let total = count(total, "ref");
                format!("Backing up {} of {total} to {remote}", set.len())
            } else if !set.is_empty() {
                format!("Backing up {} to {remote}", count(set.len(), "ref"))
            } else if diff.diverged.is_empty() && diff.behind.is_empty() {
                format!("Everything up to date on {remote}")
            } else {
                format!("Nothing to send to {remote}")
            };
            planned = Some((diff, set, unsent));
            Ok(message.into())
        })
        .await;
        if let Err(error) = shown {
            return if prepared {
                Ok(Outcome::Failed(None))
            } else {
                Err(error)
            };
        }
        let Some((diff, set, unsent)) = planned else {
            return Ok(Outcome::Stopped);
        };
        Ok(match self.send(repository, &diff, &set, unsent) {
            Ok(()) => Outcome::Complete,
            Err(error) => Outcome::Failed(Some(error)),
        })
    }

    /// Pushes the planned set and prints what was sent, and how many
    /// refs of the plan a batch limit left `unsent`. Diverged refs
    /// left on the remote are an error, because the backup there is
    /// incomplete.
    fn send(
        &self,
        repository: &Repository,
        diff: &RemoteDiff,
        set: &PushSet,
        unsent: usize,
    ) -> anyhow::Result<()> {
        let remote = repository.name();
        if !set.is_empty() {
            let approval = self
                .remotes
                .approval_digest(&set.names())
                .context("gage backup")?;
            let status = self
                .remotes
                .push(repository, set, &approval)
                .context("gage backup")?;
            if !status.success() {
                bail!("gage backup: backup to {remote} was rejected");
            }
            println!("{}", sent_message(set, unsent, remote));
        }
        if !self.force && !diff.diverged.is_empty() {
            bail!(
                "gage backup: {} on {remote} diverge from store and were not sent (replace with 'gage backup --force {remote}')",
                count(diff.diverged.len(), "ref")
            );
        }
        Ok(())
    }
}

/// What a completed push did: the refs sent, the refs deleted, and
/// the refs of the plan that a batch limit left for a later run.
fn sent_message(set: &PushSet, unsent: usize, remote: &str) -> String {
    let sent = set.send.len() + set.force.len();
    let mut message = format!("Backed up {} to {remote}", count(sent, "ref"));
    if !set.delete.is_empty() {
        message.push_str(&format!("; deleted {}", count(set.delete.len(), "ref")));
    }
    if unsent > 0 {
        message.push_str(&format!("; {unsent} not yet sent"));
    }
    message
}

/// The error of a run over several remotes that left some incomplete.
fn incomplete_message(failed: &[&str]) -> String {
    format!(
        "gage backup: backup did not complete for {}",
        failed.join(", ")
    )
}

/// What the push changes on the remote: new and updated refs always,
/// diverged refs when `force`, remote-only refs when `prune`.
fn push_set(diff: &RemoteDiff, force: bool, prune: bool) -> PushSet {
    let mut send = diff.new.clone();
    send.extend(diff.update.iter().cloned());
    PushSet {
        send,
        force: if force {
            diff.diverged.clone()
        } else {
            Vec::new()
        },
        delete: if prune {
            diff.remote_only.clone()
        } else {
            Vec::new()
        },
        ..PushSet::default()
    }
}

/// The first `limit` refs of `plan`, in the order a push names them:
/// new and updated refs, then replacements, then deletions.
fn first_batch(mut plan: PushSet, limit: usize) -> PushSet {
    let mut left = limit;
    let mut take = |len: usize| {
        let taken = len.min(left);
        left -= taken;
        taken
    };
    plan.send.truncate(take(plan.send.len()));
    plan.force.truncate(take(plan.force.len()));
    plan.replace.truncate(take(plan.replace.len()));
    plan.delete.truncate(take(plan.delete.len()));
    plan
}

/// The preview: how many objects and tags are sent, how many the
/// remote already has, and what is behind, diverged, or withheld.
/// Refs only on the remote are not counted.
fn summary_lines(diff: &RemoteDiff, set: &PushSet) -> Vec<String> {
    let sent = set.send.iter().chain(&set.force);
    let (objects, tags) = sent.fold((0, 0), |(objects, tags), name| {
        if name.starts_with(TAG_REFS) {
            (objects, tags + 1)
        } else {
            (objects + 1, tags)
        }
    });
    let mut lines = vec![
        count(objects, "object"),
        count(tags, "tag"),
        format!("{} already on the remote", diff.same),
    ];
    if !diff.behind.is_empty() {
        lines.push(format!("{} newer on the remote", diff.behind.len()));
    }
    if set.force.is_empty() && !diff.diverged.is_empty() {
        lines.push(format!("{} diverged", count(diff.diverged.len(), "ref")));
    }
    if diff.withheld > 0 {
        lines.push(format!(
            "{} withheld (linking sessions fetched from a remote)",
            count(diff.withheld, "ref")
        ));
    }
    lines
}

/// One line per local ref: `<type> <short id>` for an object, read
/// from the commit the store holds, and `tag <name>` for a tag.
fn local_ref_lines(store: &Store, refs: &[String]) -> Result<Vec<String>, StoreError> {
    let mut lines = Vec::with_capacity(refs.len());
    for name in refs {
        let Some(id) = name.strip_prefix(OBJECT_REFS) else {
            lines.push(remote_ref_line(name));
            continue;
        };
        let sha = store
            .rev_parse(name)?
            .ok_or_else(|| StoreError::MissingObject(name.clone()))?;
        let header = store.read_header(&sha)?;
        lines.push(format!(
            "{} {}",
            type_name(&header.object_type),
            short_uuid(id)
        ));
    }
    Ok(lines)
}

/// One line for a ref the store has no commit for: `object <short id>`
/// or `tag <name>`.
fn remote_ref_line(name: &str) -> String {
    if let Some(tag) = name.strip_prefix(TAG_REFS) {
        format!("tag {tag}")
    } else if let Some(id) = name.strip_prefix(OBJECT_REFS) {
        format!("object {}", short_uuid(id))
    } else {
        name.to_string()
    }
}

/// `gage::note` displays as `note`
fn type_name(object_type: &str) -> &str {
    object_type.strip_prefix("gage::").unwrap_or(object_type)
}

/// The first `LIST_CAP` lines, then one line counting the rest.
fn capped(lines: Vec<String>) -> Vec<String> {
    if lines.len() <= LIST_CAP {
        return lines;
    }
    let rest = lines.len() - LIST_CAP;
    let mut shown: Vec<String> = lines.into_iter().take(LIST_CAP).collect();
    shown.push(format!("and {rest} more"));
    shown
}

/// What a push that replaces or deletes on the remote loses, one line
/// per effect in force.
fn effect_lines(force: usize, delete: usize, remote: &str) -> Vec<String> {
    let mut lines = Vec::new();
    if force > 0 {
        lines.push(format!("Replacing {} on {remote}", count(force, "ref")));
    }
    if delete > 0 {
        lines.push(format!("Deleting {} from {remote}", count(delete, "ref")));
    }
    lines
}

/// The question before a push that replaces or deletes on the remote.
fn replace_prompt(force: usize, delete: usize, remote: &str) -> String {
    match (force, delete) {
        (n, 0) => format!("Replace {} on {remote}?", count(n, "ref")),
        (0, m) => format!("Delete {} from {remote}?", count(m, "ref")),
        (n, m) => format!("Replace {n} and delete {m} refs on {remote}?"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff() -> RemoteDiff {
        RemoteDiff {
            new: vec![format!("{OBJECT_REFS}new")],
            update: vec![format!("{TAG_REFS}v1")],
            behind: vec![format!("{OBJECT_REFS}behind")],
            diverged: vec![format!("{OBJECT_REFS}div")],
            remote_only: vec![format!("{OBJECT_REFS}only"), format!("{TAG_REFS}old")],
            same: 4,
            withheld: 0,
        }
    }

    fn remote(name: &str, backup: bool) -> Remote {
        Remote {
            name: name.to_string(),
            url: format!("/srv/{name}.git"),
            backup,
            push: Vec::new(),
            fetch: Vec::new(),
        }
    }

    fn message(result: Result<Vec<Repository>, CliError>) -> String {
        match result {
            Err(CliError::Exit {
                message: Some(message),
                ..
            }) => message,
            _ => panic!("expected an error with a message"),
        }
    }

    #[test]
    fn targets_are_every_backup_remote_unless_some_are_named() {
        let known = [
            remote("nas", true),
            remote("team", false),
            remote("offsite", true),
        ];
        let named =
            |names: &[&str]| -> Vec<String> { names.iter().map(ToString::to_string).collect() };

        assert_eq!(
            targets(&[], &known).ok().unwrap(),
            vec![
                Repository::from_remote("nas"),
                Repository::from_remote("offsite")
            ]
        );
        assert!(message(targets(&[], &known[1..2])).contains("a backup remote or URL is required"));

        let url = "https://example.com/backup.git";
        assert_eq!(
            targets(&named(&["offsite", url, "offsite"]), &known)
                .ok()
                .unwrap(),
            vec![
                Repository::from_remote("offsite"),
                Repository::from_url(url).unwrap()
            ],
            "a target named twice is backed up once"
        );
        assert!(
            message(targets(&named(&["nas", "team"]), &known))
                .contains("remote team is not a backup target")
        );
    }

    #[test]
    fn incomplete_message_names_each_remote_not_completed() {
        assert_eq!(
            incomplete_message(&["nas", "offsite"]),
            "gage backup: backup did not complete for nas, offsite"
        );
    }

    #[test]
    fn push_set_sends_new_and_updated_and_gates_the_rest_on_the_flags() {
        let diff = diff();
        let plain = push_set(&diff, false, false);
        assert_eq!(
            plain.send,
            vec![format!("{OBJECT_REFS}new"), format!("{TAG_REFS}v1")]
        );
        assert!(plain.force.is_empty());
        assert!(plain.delete.is_empty());
        assert_eq!(
            summary_lines(&diff, &plain),
            vec![
                "1 object",
                "1 tag",
                "4 already on the remote",
                "1 newer on the remote",
                "1 ref diverged",
            ]
        );

        let withheld = RemoteDiff {
            withheld: 2,
            ..self::diff()
        };
        assert_eq!(
            summary_lines(&withheld, &plain).last().unwrap(),
            "2 refs withheld (linking sessions fetched from a remote)"
        );

        let all = push_set(&diff, true, true);
        assert_eq!(all.force, diff.diverged);
        assert_eq!(all.delete, diff.remote_only);
        assert_eq!(all.len(), 5);
        assert!(
            !all.names().contains(&diff.behind[0]),
            "a ref the remote is ahead on is never sent"
        );
        assert_eq!(
            summary_lines(&diff, &all),
            vec![
                "2 objects",
                "1 tag",
                "4 already on the remote",
                "1 newer on the remote",
            ]
        );
    }

    #[test]
    fn first_batch_cuts_the_plan_in_push_order() {
        let plan = push_set(&diff(), true, true);
        assert_eq!(first_batch(plan.clone(), 9), plan);
        assert_eq!(first_batch(plan.clone(), 5), plan);

        let one = first_batch(plan.clone(), 1);
        assert_eq!(one.names(), vec![format!("{OBJECT_REFS}new")]);

        let three = first_batch(plan.clone(), 3);
        assert_eq!(three.send, plan.send);
        assert_eq!(three.force, plan.force);
        assert!(three.delete.is_empty());

        let four = first_batch(plan.clone(), 4);
        assert_eq!(four.delete, vec![format!("{OBJECT_REFS}only")]);
    }

    #[test]
    fn sent_message_counts_what_was_sent_deleted_and_left() {
        let plan = push_set(&diff(), true, true);
        assert_eq!(
            sent_message(&plan, 0, "nas"),
            "Backed up 3 refs to nas; deleted 2 refs"
        );
        let batch = first_batch(plan, 1);
        assert_eq!(
            sent_message(&batch, 4, "nas"),
            "Backed up 1 ref to nas; 4 not yet sent"
        );
    }

    #[test]
    fn ref_lines_name_tags_and_objects_and_the_list_is_capped() {
        assert_eq!(remote_ref_line(&format!("{TAG_REFS}s/x")), "tag s/x");
        assert_eq!(
            remote_ref_line(&format!("{OBJECT_REFS}63fpga15vgb58snz3y8s953vys")),
            "object 63fpga15"
        );
        let lines: Vec<String> = (0..LIST_CAP + 3).map(|i| i.to_string()).collect();
        let shown = capped(lines.clone());
        assert_eq!(shown.len(), LIST_CAP + 1);
        assert_eq!(shown[LIST_CAP], "and 3 more");
        assert_eq!(capped(lines[..LIST_CAP].to_vec()).len(), LIST_CAP);
    }

    #[test]
    fn effect_lines_name_what_is_lost() {
        assert!(effect_lines(0, 0, "github").is_empty());
        assert_eq!(
            effect_lines(1, 0, "github"),
            vec!["Replacing 1 ref on github"]
        );
        assert_eq!(
            effect_lines(0, 2, "github"),
            vec!["Deleting 2 refs from github"]
        );
        assert_eq!(effect_lines(3, 2, "github").len(), 2);
    }

    #[test]
    fn replace_prompt_names_what_changes() {
        assert_eq!(replace_prompt(1, 0, "github"), "Replace 1 ref on github?");
        assert_eq!(replace_prompt(0, 2, "github"), "Delete 2 refs from github?");
        assert_eq!(
            replace_prompt(3, 2, "github"),
            "Replace 3 and delete 2 refs on github?"
        );
    }
}
