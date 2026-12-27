# `rspc` Non-Goals

Two designs that `rspc` refuses permanently, with the reasons. [`PRINCIPLES.md`](PRINCIPLES.md)
defines what the library is. This file only records proposals that keep coming back.

## 1. No server-side coupling of mutations to queries

A mutation never names a query or supplies its result: no `deps.seed(query, input)`, no
`deps.seed_value(...)`, no `set(path, value)`.

- Every mutation would have to know the shape of every query that shows its data. With N mutations
  and M queries that is an N x M maintenance problem, and a forgotten pair is a silent stale read.
- A value supplied by a mutation skips the query's own resolver. That risks bypassing
  authorization the resolver performs, and loses the tags it records at run time, so nothing can
  invalidate the value later.

Mutations declare what changed (`deps.write`, `.writes([...])`). Which queries that affects is
decided by the queries' own tags. An application that needs a created row at once returns it from
the mutation, or uses a client-driven mechanism, where the client that needs a read asks for it.

## 2. No client-side serialization of RPC calls

The client never queues, locks or scopes calls to make its own behavior correct.

- Any other client may call the same procedures at the same time. An order that only one client
  enforces is not an invariant, and code that relies on it is wrong as soon as a second tab opens.
- It makes independent writes wait for each other.

Overlap is handled where it is visible instead: revisions and causal ordering decide what a read
contains. TanStack Query's `scope` remains available to applications that want a queue. `rspc`
neither requires it nor sets it.
