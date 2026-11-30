---
status: active
---

# Open-ended values are plain JSON

## Scope

Gage has two kinds of data, and this block covers one of them.

A **typed field** has a type that Rust declares. A message's `timestamp` is a
typed field, and its type is `DateTime`. Gage knows the type when it writes the
field and when it reads it. This block does not cover typed fields. A typed
field may have any type.

An **open-ended value** has no declared type. A scanner supplies whatever
structure it chooses. There are exactly two open-ended values: a note's value
and a note's metadata. No other value is open-ended, whatever structure it
accepts. This block covers open-ended values and nothing else.

This block does not cover runtime objects such as `Message`, `Entry`, and
`Note`. It does not govern how a scanner uses `Option`, tuples, or any other
type of the scanner language outside an open-ended value. It MUST NOT be used as
a reason to change them or to change a typed field.

## Problem

Gage stores an open-ended value as JSON. A value that is written and then read
back must be the same value.

JSON has six kinds of value: `null`, `boolean`, `number`, `string`, `list`, and
`object`. A type outside those six has no JSON form of its own. It must be
written as one of the six, and a reader cannot tell what it was.

A typed field does not have this problem, because the declared type tells the
reader what the value is. An open-ended value has no declared type. A `DateTime`
written into one as a string is read back as a string.

## Decision

An open-ended value is made only of the six JSON kinds, nested to any depth. A
scanner builds one from those kinds and reads one back as those kinds.

The runtime MUST NOT convert types in an open-ended value. It stores the value
that the scanner gives it and returns the same value.

A scanner that puts a typed value into an open-ended value converts it
explicitly. For example, a scanner stores a `DateTime` as a string in RFC 3339
format, and it builds a `DateTime` from that string when it reads the value
back. Both conversions are in the scanner's code.

The runtime MUST reject an open-ended value that contains anything other than
the six JSON kinds, at any depth. A `DateTime`, an `Option`, and a tuple are
such values.

## Rationale

The goal is to maintain a serialized format that is as simple as possible, and
that means keeping within the limits of JSON types.

A runtime that accepted a `DateTime` in an open-ended value would have to encode
its type in the stored JSON, or lose the type on read.

Earlier versions of Gage converted a `DateTime` to a string when a scanner
stored one in a note. The scanner wrote a `DateTime` and read back a string. The
conversion also had to find a `DateTime` wherever a scanner nested one, and each
structure that it did not search was a bug.

The decision keeps the two kinds of data separate. A typed field has the full
support of its Rust type. An open-ended value is JSON, and a scanner holds
exactly what Gage stores.

The cost is that type conversion is the responsibility of the scanner's code.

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
