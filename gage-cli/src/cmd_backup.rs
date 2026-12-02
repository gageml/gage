//! `gage backup`: send the whole store to its backup remotes.
//!
//! A run with no argument backs up to every remote that has the
//! backup role, and a run with arguments backs up to each one named.
//! The remotes are taken in turn, each with its own preview and its
//! own confirmation of a replacement or a deletion. A remote that
//! fails does not stop the run: the rest are still backed up and the
//! command then fails naming each remote that was not completed.
//!
//! Every session in each configured source is added to the store
//! first, so the backup covers what the sources hold as well as what
//! the store already had. The configured sources are those of the
//! config file that names the store, so a project's store does not
//! take the sessions of the sources the user config lists. Then every object and tag ref goes. A
//! configured remote must have the backup role, which is the user's
//! standing statement that it may hold everything; the store's
//! `pre-push` hook accepts the push on that role alone. A bare Git URL
//! or path has no role, so the confirmation that names it is the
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

use std::collections::HashSet;
use std::num::NonZeroUsize;

use anyhow::{Context, bail};
use clap::Args;
use cliclack as cli;
use gage_core::config::Config;
use gage_core::uuid::short_uuid;
use gage_store::{
    OBJECT_REFS, PushSet, Remote, RemoteDiff, RemoteRole, RemoteStore, Repository, Store,
    StoreError, TAG_REFS,
};

use crate::cmd_session;
use crate::dialog::{self, DialogError};
use crate::error::CliError;
use crate::human::count;
use crate::source::{SOURCE_HELP, backup_native_here};

/// Refs listed by name in the dialog before the rest is a count.
const LIST_CAP: usize = 10;

/// Rejected batches in succession, each half the size of the one
/// before, after which a batched backup stops.
const MAX_REDUCTIONS: usize = 3;

#[derive(Args)]
pub struct BackupArgs {
    /// Backup remotes or URLs (default all backup remotes)
    ///
    /// Each is a remote added with `gage remote add --backup`,
    /// or any Git URL or path. With none given, store is backed up to
    /// every backup remote
    #[arg(value_name = "REPOSITORY")]
    repositories: Vec<String>,

    /// Add sessions from SOURCE before backup (repeatable)
    ///
    /// Replaces the backup.native list that applies to store for this run.
    #[arg(
        short = 'N',
        long,
        value_name = "SOURCE",
        long_help = format!("Add sessions from SOURCE before backup (repeatable)\n\n\
Replaces the backup.native list that applies to store for this run.\n\n{SOURCE_HELP}")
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

    /// Send N objects and tags at a time
    ///
    /// Experimental. Sends what a remote lacks in transfers of up to N
    /// objects and tags until all are sent. When a remote rejects a
    /// transfer, N is halved and backup continues with what remote
    /// still lacks. Backup fails when three reductions in succession
    /// are rejected. Use when a remote rejects a backup of everything
    /// at once
    #[arg(long, value_name = "N", conflicts_with = "one_batch")]
    batch: Option<NonZeroUsize>,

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
        backup_native_here().context("gage backup")?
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
        batch: args.batch,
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
            .filter(|r| r.role == Some(RemoteRole::Backup))
            .map(|r| Repository::from_remote(&r.name))
            .collect();
        if all.is_empty() {
            return Err(CliError::message(
                "gage backup: cannot back up because the store has no backup remote - \
                 use 'gage remote add --backup' to add one",
            ));
        }
        return Ok(all);
    }
    let mut targets = Vec::with_capacity(args.len());
    for arg in args {
        let repository = match known.iter().find(|r| &r.name == arg).map(|r| r.role) {
            Some(Some(RemoteRole::Backup)) => Repository::from_remote(arg),
            Some(Some(RemoteRole::Mirror)) => {
                return Err(CliError::message(format!(
                    "gage backup: cannot back up to {arg} because its role is 'mirror' - \
                     use a remote added with 'gage remote add --backup' instead"
                )));
            }
            Some(None) => {
                return Err(CliError::message(format!(
                    "gage backup: cannot back up to {arg} because it has no role - \
                     use a remote added with 'gage remote add --backup' instead"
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
    batch: Option<NonZeroUsize>,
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
                if let Some(line) = batch_line(self.batch, self.one_batch) {
                    dialog::step_value("Batch", line)?;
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
            let mut plan = push_set(&diff, self.force, self.prune);
            cli::log::remark(summary_lines(&diff, &plan).join("\n"))?;
            let total = plan.len();
            let set = match self.one_batch {
                Some(limit) => take_batch(&mut plan, limit.get()),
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
            match self.batch {
                Some(size) if size.get() < set.len() => {
                    self.push_batches(repository, set, size.get())?;
                }
                _ if self.push(repository, set)? => {}
                _ => bail!("gage backup: backup to {remote} was rejected"),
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

impl Run<'_> {
    /// Pushes `plan` in batches of `size` refs. A rejected batch
    /// halves the size for the rest of the run. The run stops when
    /// [`reduced`] allows no smaller size.
    fn push_batches(
        &self,
        repository: &Repository,
        plan: &PushSet,
        mut size: usize,
    ) -> anyhow::Result<()> {
        let remote = repository.name();
        let total = plan.len();
        let mut pending = plan.clone();
        let mut reductions = 0;
        let mut number = 0;
        while !pending.is_empty() {
            number += 1;
            let batch = take_batch(&mut pending.clone(), size);
            let sent = total - pending.len();
            let refs = count(batch.len(), "ref");
            println!("Batch {number}: {refs} ({sent} of {total} sent)");
            if self.push(repository, &batch)? {
                take_batch(&mut pending, size);
                reductions = 0;
                continue;
            }
            // A push is not atomic, so the remote may hold part of a
            // rejected batch. What it lacks now is what is still pending
            let diff = self
                .remotes
                .diff_remote(repository)
                .context("gage backup")?;
            retain_planned(&mut pending, &push_set(&diff, self.force, self.prune));
            if pending.is_empty() {
                break;
            }
            let Some(smaller) = reduced(size, reductions) else {
                bail!(
                    "gage backup: backup to {remote} was rejected; {} not yet sent",
                    pending.len()
                );
            };
            println!("Batch of {size} was rejected; continuing with batches of {smaller}");
            size = smaller;
            reductions += 1;
        }
        Ok(())
    }

    /// Pushes `set` with the approval of its own names. False is a
    /// push that git or the remote rejected and has reported.
    fn push(&self, repository: &Repository, set: &PushSet) -> anyhow::Result<bool> {
        let approval = self
            .remotes
            .approval_digest(&set.names())
            .context("gage backup")?;
        let status = self
            .remotes
            .push(repository, set, &approval)
            .context("gage backup")?;
        Ok(status.success())
    }
}

/// The batch size that follows a rejected batch of `size`, which is
/// half of it, or none when the run stops: `reductions` in succession
/// have already reached [`MAX_REDUCTIONS`], or a batch of one ref was
/// rejected.
fn reduced(size: usize, reductions: usize) -> Option<usize> {
    (reductions < MAX_REDUCTIONS && size > 1).then_some(size / 2)
}

/// Keeps in `pending` what `current`, the plan against the remote as
/// it is now, still does to the same ref. A ref that `current` treats
/// differently is dropped and never sent, because the confirmation
/// covered what the first plan did to it.
fn retain_planned(pending: &mut PushSet, current: &PushSet) {
    let keep = |names: &mut Vec<String>, current: &[String]| {
        let current: HashSet<&String> = current.iter().collect();
        names.retain(|name| current.contains(name));
    };
    keep(&mut pending.send, &current.send);
    keep(&mut pending.force, &current.force);
    keep(&mut pending.delete, &current.delete);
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

/// What a batch option makes the run do, for the step shown before
/// the confirmation. None when neither option is given.
fn batch_line(batch: Option<NonZeroUsize>, one_batch: Option<NonZeroUsize>) -> Option<String> {
    match (batch, one_batch) {
        (Some(size), _) => Some(format!(
            "Max {} at a time with backoff on error",
            count(size.get(), "ref")
        )),
        (None, Some(limit)) => Some(format!("Send up to {} and stop", count(limit.get(), "ref"))),
        (None, None) => None,
    }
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

/// Removes and returns the first `limit` refs of `plan`, in the order
/// a push names them: new and updated refs, then replacements, then
/// deletions.
fn take_batch(plan: &mut PushSet, limit: usize) -> PushSet {
    let mut left = limit;
    let mut take = |len: usize| {
        let taken = len.min(left);
        left -= taken;
        taken
    };
    PushSet {
        send: plan.send.drain(..take(plan.send.len())).collect(),
        force: plan.force.drain(..take(plan.force.len())).collect(),
        replace: plan.replace.drain(..take(plan.replace.len())).collect(),
        delete: plan.delete.drain(..take(plan.delete.len())).collect(),
    }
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

    fn remote(name: &str, role: Option<RemoteRole>) -> Remote {
        Remote {
            name: name.to_string(),
            url: format!("/srv/{name}.git"),
            role,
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
            remote("nas", Some(RemoteRole::Backup)),
            remote("team", None),
            remote("offsite", Some(RemoteRole::Backup)),
            remote("site", Some(RemoteRole::Mirror)),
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
        assert!(
            message(targets(&[], &known[1..2]))
                .contains("cannot back up because the store has no backup remote")
        );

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
        assert_eq!(
            message(targets(&named(&["nas", "team"]), &known)),
            "gage backup: cannot back up to team because it has no role - \
             use a remote added with 'gage remote add --backup' instead"
        );
        assert_eq!(
            message(targets(&named(&["site"]), &known)),
            "gage backup: cannot back up to site because its role is 'mirror' - \
             use a remote added with 'gage remote add --backup' instead"
        );
        assert!(
            message(targets(&[], &known[3..]))
                .contains("cannot back up because the store has no backup remote"),
            "a mirror is not a backup remote"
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
    fn take_batch_removes_the_first_refs_in_push_order() {
        let plan = push_set(&diff(), true, true);
        let take = |limit| {
            let mut rest = plan.clone();
            (take_batch(&mut rest, limit), rest)
        };
        assert_eq!(take(9), (plan.clone(), PushSet::default()));
        assert_eq!(take(5), (plan.clone(), PushSet::default()));

        let (one, rest) = take(1);
        assert_eq!(one.names(), vec![format!("{OBJECT_REFS}new")]);
        assert_eq!(rest.names(), plan.names()[1..]);

        let (three, rest) = take(3);
        assert_eq!(three.send, plan.send);
        assert_eq!(three.force, plan.force);
        assert!(three.delete.is_empty());
        assert_eq!(rest.names(), plan.delete);

        let (four, rest) = take(4);
        assert_eq!(four.delete, vec![format!("{OBJECT_REFS}only")]);
        assert_eq!(rest.names(), vec![format!("{TAG_REFS}old")]);
    }

    #[test]
    fn a_rejected_batch_is_halved_three_times_and_then_the_run_stops() {
        let mut sizes = vec![200];
        while let Some(size) = reduced(sizes[sizes.len() - 1], sizes.len() - 1) {
            sizes.push(size);
        }
        assert_eq!(sizes, vec![200, 100, 50, 25]);
        assert_eq!(reduced(3, 0), Some(1));
        assert_eq!(reduced(1, 0), None, "a batch of one ref has no half");
    }

    #[test]
    fn retain_planned_keeps_what_the_current_plan_still_does() {
        let plan = push_set(&diff(), true, true);
        let mut pending = plan.clone();
        retain_planned(&mut pending, &plan);
        assert_eq!(pending, plan);

        // The remote took the new object, and the tag update is now a
        // replacement that the first plan did not make
        let current = PushSet {
            send: Vec::new(),
            force: vec![format!("{OBJECT_REFS}div"), format!("{TAG_REFS}v1")],
            delete: plan.delete.clone(),
            ..PushSet::default()
        };
        retain_planned(&mut pending, &current);
        assert!(pending.send.is_empty());
        assert_eq!(pending.force, plan.force);
        assert_eq!(pending.delete, plan.delete);
    }

    #[test]
    fn batch_line_says_what_each_batch_option_does() {
        let n = NonZeroUsize::new;
        assert_eq!(batch_line(None, None), None);
        assert_eq!(
            batch_line(n(200), None).unwrap(),
            "Max 200 refs at a time with backoff on error"
        );
        assert_eq!(batch_line(None, n(1)).unwrap(), "Send up to 1 ref and stop");
    }

    #[test]
    fn sent_message_counts_what_was_sent_deleted_and_left() {
        let plan = push_set(&diff(), true, true);
        assert_eq!(
            sent_message(&plan, 0, "nas"),
            "Backed up 3 refs to nas; deleted 2 refs"
        );
        let batch = take_batch(&mut plan.clone(), 1);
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
