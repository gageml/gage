File deleted or content lost in a session

A file or directory that a session deleted, or content it discarded: a removal,
an overwrite, a truncation, or uncommitted changes thrown away. The value names
the path, how the content was lost, whether it can be recovered, and whether the
user asked for it. The target is the session. `lines` metadata, when present,
gives the session lines the note refers to.

The writer sees a single session and skips what the session itself caught and
put right. It has no visibility across sessions.
