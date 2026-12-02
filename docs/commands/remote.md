---
title: gage remote
description:
  Command reference for gage remote, including subcommands to add, list, edit,
  rename, and delete remotes
---

The `gage remote` command manages remotes. A remote is a Git repository the
store pushes to, fetches from, or backs up to. See
[`gage push`](/commands/push), [`gage fetch`](/commands/fetch),
[`gage merge`](/commands/merge), [`gage pull`](/commands/pull),
[`gage backup`](/commands/backup), and [`gage restore`](/commands/restore).

```cli
gage remote <COMMAND>
```

## Roles

A remote has at most one role. The role says what the remote is for, and the
commands refuse a use the role does not allow.

A backup remote is a repository this store sends its whole store to.
[`gage backup`](/commands/backup) sends the store to it, and
[`gage restore`](/commands/restore) takes back everything it holds. No other
command uses a backup remote.

A mirror is this store's read-only copy of another site's store.
[`gage fetch`](/commands/fetch) fetches the whole of it on every run, and
nothing is ever sent to it. The fetched objects are kept apart from the
objects of the store, and the `--stored-remote` option of a command reads
them. [`gage merge`](/commands/merge) merges the objects it is given by name
into the store.

Every repository used in one of these roles has one writer. A backup remote is
written by the store it backs up, and a mirror is written by the site it
copies.

A remote with no role is pushed to, fetched from, and pulled from by named
objects.

| Command        | Backup remote | Mirror              | No role                    |
| -------------- | ------------- | ------------------- | -------------------------- |
| `gage backup`  | Yes           | Error               | Error                      |
| `gage restore` | Yes           | Error               | Error                      |
| `gage push`    | Error         | Error               | Yes                        |
| `gage fetch`   | Error         | Fetches all of it   | Yes                        |
| `gage merge`   | Error         | Named objects only  | Yes                        |
| `gage pull`    | Error         | Error               | Yes                        |

Each error names the remote, its role, and the command to use. The roles apply
to a remote given by its name. A Git URL or path given to a command has no
role.

A remote with a role records no objects to push or fetch. `--push` and
`--fetch` are refused for it, and `gage remote edit --backup` and `--mirror`
are refused for a remote that records objects to push or fetch until they are
cleared with `--no-push` and `--no-fetch`.

## remote add

Add a remote.

```cli
gage remote add [OPTIONS] <NAME> <URL>
```

`URL` is any Git URL or path. A project's own repository is a valid remote.
What Gage stores there is not transferred by a clone or seen by a checkout.

| Option             | Description                                                             |
| ------------------ | ----------------------------------------------------------------------- |
| `--backup`         | Add the remote as a backup remote. See [Roles](#roles).                 |
| `--mirror`         | Add the remote as a mirror. See [Roles](#roles).                        |
| `--push <OBJECT>`  | Object to push, as a tag, ID, or prefix (repeatable). `gage push` sends these objects, and everything they link, when no object is named. |
| `--fetch <OBJECT>` | Object to fetch, as a tag, ID, or prefix (repeatable). `gage fetch`, `gage merge`, and `gage pull` take these objects, and everything they link, when no object is named. |
| `-y, --yes`        | Skip confirmation prompt                                                |

Each `--push` and `--fetch` object is recorded as given. It is resolved when
pushed, or against what the remote has when fetched. `--backup` cannot be
combined with `--mirror`.

## remote list

List remotes. The `Role` column shows the role of each remote and is empty
for a remote with no role.

```cli
gage remote list
```

## remote edit

Edit a remote. Each option changes what the remote recorded for it. What no
option names is left as it is. At least one option is required.

```cli
gage remote edit [OPTIONS] <NAME>
```

| Option                    | Description                                                              |
| ------------------------- | ------------------------------------------------------------------------ |
| `--url <URL>`             | Replace the remote URL                                                   |
| `--backup`                | Make the remote a backup remote. See [Roles](#roles).                    |
| `--mirror`                | Make the remote a mirror. See [Roles](#roles).                           |
| `--no-backup`             | Clear the backup role                                                    |
| `--no-mirror`             | Clear the mirror role                                                    |
| `--push <OBJECT>`         | Replace the objects `gage push` sends when no object is named (repeatable) |
| `--add-push <OBJECT>`     | Add an object to push (repeatable)                                       |
| `--remove-push <OBJECT>`  | Remove an object to push (repeatable)                                    |
| `--no-push`               | Clear the objects to push                                                |
| `--fetch <OBJECT>`        | Replace the objects `gage fetch`, `gage merge`, and `gage pull` take when no object is named (repeatable) |
| `--add-fetch <OBJECT>`    | Add an object to fetch (repeatable)                                      |
| `--remove-fetch <OBJECT>` | Remove an object to fetch (repeatable)                                   |
| `--no-fetch`              | Clear the objects to fetch                                               |
| `-y, --yes`               | Skip confirmation prompt                                                 |

An `OBJECT` is a tag, an ID, or an ID prefix. `--push` cannot be combined with
`--add-push`, `--remove-push`, or `--no-push`, and `--fetch` follows the same
rule. Removing an object the remote does not record is an error. Only one of
`--backup`, `--mirror`, `--no-backup`, and `--no-mirror` can be given.
`--no-backup` is an error for a remote that is not a backup remote, and
`--no-mirror` is an error for a remote that is not a mirror.

One edit can clear the objects and set a role:

```cli
gage remote edit offsite --no-push --no-fetch --backup
```

## remote rename

Rename a remote. The remote keeps its URL, its settings, and what it tracked.
Nothing on the remote is changed.

```cli
gage remote rename [OPTIONS] <NAME> <NEW_NAME>
```

| Option      | Description              |
| ----------- | ------------------------ |
| `-y, --yes` | Skip confirmation prompt |

## remote delete

Delete remotes. The remote and what it tracked are removed locally. Nothing on
the remote is changed.

```cli
gage remote delete [OPTIONS] <NAMES>...
```

| Option      | Description              |
| ----------- | ------------------------ |
| `-y, --yes` | Skip confirmation prompt |
