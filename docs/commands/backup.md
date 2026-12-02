---
title: gage backup
description:
  Command reference for gage backup, which sends the whole store to a backup
  remote
---

The `gage backup` command backs up the store. It adds every session from each
configured native source to the store, then sends every object, tag, and key to
each remote added with `gage remote add --backup`.
[`gage restore`](/commands/restore) takes back what a backup remote holds.

```cli
gage backup [OPTIONS] [REPOSITORY]...
```

`REPOSITORY` is a backup remote, or any Git URL or path. More than one may be
given. With none given, the store is backed up to every backup remote. A
remote that is a mirror or has no role is an error. See
[Roles](/commands/remote#roles).

The remotes are backed up one after another. The sources are read once, before
the first remote. Each remote has its own preview, and a replacement or a
deletion is confirmed for each remote. When a remote fails, the remaining
remotes are still backed up, and the command then exits with an error that
names each remote it did not complete.

| Option                  | Description                                                        |
| ----------------------- | ------------------------------------------------------------------ |
| `-N, --native <SOURCE>`     | Add sessions from this source before the backup (repeatable). Replaces the `backup.native` list that applies to the store for this run. |
| `-S, --stored`          | Back up stored sessions only. No source is read first.            |
| `--force`               | Replace diverged objects and tags on each remote                   |
| `--prune`               | Delete objects and tags that are only on a remote                  |
| `--batch <N>`           | Send `N` objects and tags at a time (experimental)                 |
| `--one-batch <N>`       | Send up to `N` objects and tags and stop (experimental)            |
| `-y, --yes`             | Skip confirmation prompt                                           |

A source is `SCHEME:PATH` or a configured name, as described in
[`gage session`](/commands/session). The sources read by default are the
`backup.native` setting; see [`gage config`](/commands/config#settings).

The `backup.native` list is read from the config file that names the store in
use, or from a project config nearer the current directory. The user config
names the store under the Gage home. A store that a project config names with
`store.path` is therefore backed up without the sources that the user config
lists, and a store that `GAGE_STORE` names is backed up with no sources. Such a
backup sends the store as it is, as `--stored` does. See
[Backup sources](/commands/config#backup-sources).

A diverged object is one the remote holds with a history the store's copy does
not continue, as every object is after a store is deleted and rebuilt from its
sources. Without `--force`, diverged objects are listed, left alone, and
reported as an error once the rest is sent.

An object the remote holds a newer edit of is not diverged. It happens when
another store backs up to the same remote after a session there has grown. The
backup counts such objects as newer on the remote and never sends or replaces
them, with `--force` or without. The store must hold the newer edit to
recognize it, as it does after a `gage fetch` from the store that wrote it.
Otherwise the object is reported as diverged.

An object that links a session fetched from a remote and not merged is
withheld, as is a tag that names it. A backup leaves withheld objects and tags
out and reports their count. See
[`gage scan --stored-remote`](/commands/scan).

`--prune` deletes the objects and tags that the remote holds and the store does
not. An object deleted in the store is kept as a deletion record and is backed
up, not pruned. Without `--prune`, such objects and tags are left alone and
are not reported. A remote that several stores back up to holds objects that
each store lacks.

`--batch` is experimental. It sends what a remote lacks in transfers of up to
`N` objects and tags until all are sent. New and updated objects and tags go
first, then the replacements of `--force`, then the deletions of `--prune`. The
preview and the confirmation cover the whole backup, before the first transfer.
When a remote rejects a transfer, the backup halves `N` and continues with what
the remote still lacks. It does not raise `N` again. The backup fails when
three reductions in succession are rejected, or when a transfer of one object
or tag is rejected, and the error reports how many are not yet sent. Use
`--batch` when a remote rejects a backup of the whole store in one transfer.
The size applies to each remote of the run.

`--one-batch` is experimental. It sends up to `N` of the objects and tags that
a remote lacks in one transfer, then reports how many are not yet sent and
exits without an error. New and updated objects and tags go first, then the
replacements of `--force`, then the deletions of `--prune`. The next run sends
what the remote still lacks, so repeated runs complete the backup. Use it to
find a size that a remote accepts. The limit applies to each remote of the run.
`--one-batch` and `--batch` cannot be given together.
