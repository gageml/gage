---
status: active
---

# Object-JSON serde scheme

## Problem

A scanner holds values in memory and Gage stores them as JSON. A value that is
written and then read back must be the same value. Gage must ensure lossless
round trip reproduction of any scanner value.

JSON has six kinds of value: `null`, `boolean`, `number`, `string`, `list`, and
`object`. A type outside those six has no JSON form of its own. It must be
written as one of the six, and a reader cannot tell what it was. A timestamp
written as a string is read back as a string.

## Decision

Every value that the runtime gives a scanner, and every value that a scanner
gives the runtime to store, is one of the six JSON kinds.

Any specialized values need to be encoded as strings and then manipulated using
helper functions or types.

For example, a timestamp is a string in RFC 3339 format.

A type that offers more than JSON does, such as a date with arithmetic, is a
Rune helper type. A scanner builds a helper from a JSON value, uses it, and
converts it back to a JSON value. Both conversions are explicit in the scanner's
code.

The runtime MUST NOT convert a specialized type to JSON on the scanner's behalf.
It rejects a value of a non-JSON type that a scanner tries to store.

### Null vs Rust Option

JSON `null` has one form in a scanner: `json::Null`. A value that can be absent
is either the value or `json::Null`.

An `Option` is not a JSON kind. `Some(5)` and `5` have the same JSON form, so a
reader cannot restore the `Some`. The runtime MUST NOT give a scanner an
`Option`, and it rejects one that a scanner tries to store.

A scanner may use `Option` in its own logic but must not attempt to write an
`Option` as a value and should not expect `Option` when reading values but
rather check for `json::Null` as needed.

### Rust tuples

A tuple is not a JSON kind. `(1, 2)` and `[1, 2]` have the same JSON form, so a
reader cannot restore the tuple. The runtime rejects a tuple that a scanner
tries to store. A scanner stores a list.

## Rationale

The goal is to maintain a serialized format that is as simple as possible, and
that means keeping within the limits of JSON types.

The temptation is to construct our own types and use some specialized encoding
format to make use of those. For example, to read a `DateTime` type from a
string value is a convenience to a scanner. This requires that `DateTime` be
encoded in a specialized format.

For example as a tagged object:

```json
{"type": "datetime", "value": "2026-11-30T16:08:40Z"}
```

Or as an encoded string:

```json
"2026-11-30T16:08:40Z"
```

The object form is fully typed and supports round trip encoding and decoding.
However, it cannot be used by applications outside Gage that would otherwise
prefer to read a string.

The string form is suitable for readers outside of Gage but cannot be
distinguished as `DateTime` (versus a string) without type annotation on the
Rune/Rust attribute owner.

Earlier versions of Gage gave scanners `DateTime` values in place of strings. A
helper type was then the data itself, and the value a scanner held differed from
the value Gage stored. Gage had to translate between the two.

The decision separates the two concerns. Data is JSON, and a scanner holds
exactly what Gage stores. Helper types provide behavior and are never data.

The decision that Rune objects are saved as standard JSON without additional
type information avoids this type annotation requirement at the expense of
making type conversion and utility functions the responsibility of the scanner
source code.

## Alternatives rejected

**Convert on write only.** The runtime writes a date as a string and reads it
back as a string. The scanner wrote one type and reads another, and nothing in
its code shows where the change happened.

**Tagged values.** The runtime writes a date as an object that names its type,
and rebuilds the date on read. The round trip is exact, but every other reader
of the store must know the tags, and the reader must tell a tagged value from
scanner data that has the same shape.

**Recognize by format.** The runtime reads any string that looks like a date as
a date. This changes strings that a scanner meant as strings.
