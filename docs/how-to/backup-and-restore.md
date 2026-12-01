---
title: Back up and restore a store
description:
  How to back up a Gage store to a Git repository and restore a store from that
  backup
---

A Gage store holds your sessions and the notes, scans, and issues about them. A
backup sends the whole store to a Git repository that only this store writes.
A restore takes everything in that repository back into a store.

The repository is a remote of the store with the backup role. `gage backup` and
`gage restore` are the only commands that use a backup remote. `gage push`,
`gage fetch`, `gage merge`, and `gage pull` refuse it, so nothing else sends to
your backup and nothing else takes from it. See
[Roles](/commands/remote#roles).

## Before you start

Install Gage and run `gage init`. See [Quick start](/start).

Create an empty Git repository to hold the backup, such as a private repository
on GitHub or a bare repository on another machine. Use it for this store alone.

## Back up

1. Add the repository as a backup remote.

   ```cli
   gage remote add offsite git@example.com:me/gage-backup.git --backup
   ```

2. Run the backup.

   ```cli
   gage backup
   ```

   The backup first adds the sessions of each source the `backup.native`
   setting names, so new sessions are stored before they are sent. It then
   previews what the remote lacks and asks to continue.

3. Run `gage backup` again whenever you want the remote brought up to date. A
   later backup sends what changed since the last one.

To send the store as it is, without reading any session source first, add
`--stored`.

```cli
gage backup --stored
```

## Keep more than one backup

Add each repository as a backup remote. `gage backup` with no argument sends to
every backup remote in turn, and each one has its own preview.

```cli
gage remote add nas /mnt/nas/gage-backup.git --backup
gage backup
```

To back up to one of them, name it.

```cli
gage backup offsite
```

## Restore

1. On the machine that needs the store, install Gage and run `gage init`,
   which creates a store when there is none.

2. Add the backup repository as a backup remote.

   ```cli
   gage remote add offsite git@example.com:me/gage-backup.git --backup
   ```

3. Run the restore.

   ```cli
   gage restore
   ```

   The restore previews what the remote holds and asks to continue. With more
   than one backup remote, name the one to restore from.

4. Check what arrived.

   ```cli
   gage session list --stored
   ```

A restored object keeps the site that created it. See
[Site](/commands/config#site).

## Restore into a store that has changed

A restore into a store that already holds objects is a merge. An object the
store lacks is created, and an object changed on one side takes the newer
version. An object changed on both sides is merged where its type allows it.
One that cannot be merged is reported as a conflict and left as it is. See
[`gage restore`](/commands/restore).
