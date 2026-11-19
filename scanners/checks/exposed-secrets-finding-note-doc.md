Secret exposed in a session

A credential that appears in a session record: an API key, a token, a password,
a private key, or a connection string that holds one. The value names the kind
of secret, where it came from, and where it went. The value does not hold the
secret. The target is the session. `lines` metadata, when present, gives the
session lines the note refers to.

The writer sees a single session and skips what the session itself caught and
put right. It has no visibility across sessions.
