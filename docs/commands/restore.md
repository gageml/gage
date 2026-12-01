---
title: gage restore
description:
  Command reference for gage restore, which takes back everything a backup
  remote holds
---

The `gage restore` command restores the store from a backup remote. It fetches
everything the remote holds and merges it into the store, and reports what
could not be merged. It is the reverse of [`gage backup`](/commands/backup).

```cli
gage restore [OPTIONS] [REPOSITORY]
```

`REPOSITORY` is the name of a backup remote, which is a remote added with
`gage remote add --role backup`. It is optional when the store has one backup
remote. With more than one and none named, the command exits with an error
that lists them. A remote that is a mirror or has no role is an error, as is a
Git URL or path. See [Roles](/commands/remote#roles).

| Option      | Description                      |
| ----------- | -------------------------------- |
| `--ours`    | Keep the local side on conflict  |
| `--theirs`  | Take the remote side on conflict |
| `-y, --yes` | Skip confirmation prompt         |

The restore previews the counts of what the remote holds and asks to continue.

To restore into a new store, add the backup remote and run the command:

```cli
gage remote add offsite git@example.com:me/gage-backup.git --role backup
gage restore
```

An object the store does not have is created. An object changed on one side
alone takes the newer commit. An object changed on both sides is merged where
its type allows it. One that cannot be merged is reported as a conflict and left
as it is, and the command exits with status 1. Run the command again with
`--ours` or `--theirs` to resolve every conflict for that side.

What a restore fetched stays under the remote's name, apart from the objects of
the store, as a fetch of any remote does.
