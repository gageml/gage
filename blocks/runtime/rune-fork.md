---
status: active
---

# Rune fork

## Problem

Gage runs scanners on its own fork of Rune. We change the fork whenever Gage
needs something that Rune does not provide. Upstream Rune also keeps improving,
and we want those improvements.

Both sets of changes touch the same code. They must be reconciled again and
again, and we must always be able to say which changes are ours.

## Decision

The fork is upstream Rune followed by a short series of our own commits. Each of
our commits holds one coherent change.

We sync with upstream routinely by rebasing. Upstream's history is taken
unchanged and our commits are reapplied after it. A commit that conflicts with
upstream is rewritten. A commit that upstream has made unnecessary is dropped.

## Rationale

The difference between the fork and upstream is always exactly our commits. A
person can read that list and know what we changed and why.

A conflict falls in a commit whose purpose is known. It is resolved by asking
what that change is for.

Each change stands alone against current upstream. It can be dropped when
upstream adopts it, or offered to upstream later, without untangling it from the
others.

Conflicts grow with the time between syncs. Routine syncs keep each one small.

## Alternatives rejected

**Merge upstream into the fork.** The work of reconciling is recorded in merge
commits, apart from the changes it belongs to. Over time our changes can no
longer be told apart from the reconciling.

**Copy upstream commits into the fork.** The copies are new commits that no
longer match upstream's. Each later sync must work out again what the fork
already has.

**Contribute every change upstream.** The fork would not be needed. Every change
would wait on upstream's agreement, and some of ours, such as formatting style,
are preferences that upstream has no reason to accept.
