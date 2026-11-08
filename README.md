<p align="center">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://static.convex.dev/logo/convex-logo-light.svg" width="600">
  <source media="(prefers-color-scheme: light)" srcset="https://static.convex.dev/logo/convex-logo.svg" width="600">
  <img alt="Convex logo" src="https://static.convex.dev/logo/convex-logo.svg" width="600">
</picture>
</p>

[Convex](https://convex.dev) is the open-source reactive database designed to
make life easy for web app developers, whether human or LLM. Fetch data and
perform business logic with strong consistency by writing pure TypeScript.

Convex provides a database, a place to write your server functions, and client
libraries. It makes it easy to build and scale dynamic live-updating apps.
[Read the docs to learn more](https://docs.convex.dev/understanding/).

Development of the Convex backend is led by the Convex team. We
[welcome small bug fixes](./CONTRIBUTING.md) and
[love receiving feedback](https://discord.gg/convex). We keep this repository
synced with any internal development work within a handful of days. Convex is a
well tested piece of software, with several well designed test frameworks
including randomized testing. Those tests are not provided as part of the open
source offering.

---
# This is a sloped up attempt at [this](https://ship.convex.dev/requests/js70w83fka3mn441j4hs6t45ch8ht0zz) feature by Opus 5.5
---

## Stamp and add without conflicts

This branch adds two writes to mutations, `ctx.db.stamp` and `ctx.db.add`. Neither
one reads the document it writes, so two mutations that only bump the same row
no longer conflict and rerun.

Convex runs mutations optimistically. Today `patch` and `replace` read the
document first, so every written document ends up in the read set. Two
mutations that both bump `changedAt` on one row will conflict, and one of them
retries. Under load that row becomes a bottleneck. The usual workarounds are an
append-only log that needs pruning, or a counter split across 8 rows.

Some writes don't need that check because they commute. Applying them in either
commit order gives the same result:

- `stamp` sets a field to the commit timestamp of the mutation. Commits apply in
  timestamp order, so the last one to land always holds the highest value.
- `add` adds a delta to a number. Addition commutes, so the committer can add
  the delta to whatever value is current at commit time.

FoundationDB's atomic mutations `ADD`, `MAX` and `SET_VERSIONSTAMPED_VALUE` work
the same way and add no read conflict range.

```ts
export const touchApp = mutation({
  args: { appId: v.id("apps") },
  handler: async (ctx, { appId }) => {
    // Moves the row in an index on [appId, changedAt] without reading it.
    await ctx.db.stamp("apps", appId, "changedAt");
  },
});

export const join = mutation({
  args: { teamId: v.id("teams") },
  handler: async (ctx, { teamId }) => {
    // One counter row instead of eight shards.
    await ctx.db.add("teams", teamId, "memberCount", 1n);
  },
});
```

`db.table("teams").add(id, field, delta)` and `.stamp(id, field)` work too.
There is no overload without the table name. `patch` keeps that form only for
backwards compatibility, so the new methods leave it out.

### Behavior

- Neither call records a read of the document, or of any index range the
  document moves through.
- The mutation records an operation, not a value. The committer applies it to
  the latest committed version of the document, in commit order, and updates
  every index on the field. Subscriptions and other mutations that read the old
  or new index position get invalidated as usual.
- `stamp` writes an int64. It reuses the commit timestamp placeholder that
  `db.vars.commitTs` already uses, and the committer fills it in the same way.
- `add` takes a `bigint` for an int64 field and a `number` for a float64 field.
  A missing field counts as zero. Int64 overflow is an error.
- If the document is gone at commit time, the write does nothing. It never
  brings a document back. If the document is already missing from the
  snapshot, the mutation records a read of that id. A concurrent insert then
  conflicts instead of being skipped. A deleted id never comes back, so that
  read never causes contention.
- Reading the document later in the same mutation shows the snapshot plus this
  mutation's own operations. The read gets recorded as usual. A stamped field
  reads back as the commit timestamp placeholder.
- A `patch`, `replace` or `delete` after a blind write turns it into an
  ordinary write with normal conflicts. Those calls read the document first, so
  the snapshot is pinned anyway. A blind write after an insert, patch or replace
  just applies to the staged document.
- Several adds to one field sum. Stamping twice is the same as stamping once.
  A stamp after an add wins. An add after a stamp is an error, since "commit
  timestamp plus delta" has no value until commit.
- Only top-level, non-system fields of user tables are allowed.

### Validation

The mutation checks the operation against its snapshot right away: the field's
type, overflow, and the schema. If one of these checks fails, it records the
read before it throws. A mutation that catches the error still can't commit
against a stale view.

The committer can't run schema validation, because validation can mark a
pending schema as failed, and that write has no place in the commit path. The
mutation instead requires every validator that is enforced or could become
enforced to accept every int64 or float64 for that field, in every branch of a
union. That covers the active schema, a schema being pushed, and staged
validators. `v.int64()`, `v.commitTs()`, `v.number()` and `v.any()` pass,
optional or not. `v.literal(5n)` fails. Once that holds, changing the one field
can't make a valid document invalid. The schema reads are recorded, so a schema
change still conflicts.

Some checks can only fail at commit. A concurrent write might have turned the
field into a string, or an add might overflow. In that case the committer
returns an ordinary retriable conflict and writes nothing. The retry runs the
eager checks on a fresh snapshot and reports a real error. The committer itself
never fails over this.

### How it works

In the transaction, a blind write reads the document without adding it to the
read set. It still counts toward usage and read limits. It then stages two
things. One is a speculative document, the snapshot version with the operation
applied, which is what later reads in the same mutation see. The other is the
operation itself, stored in a new `blind_ops` field on `PendingDocumentUpdate`.
That field also goes through protobuf, since writes cross from the function
runner to the backend.

After the conflict check, the committer looks for the newest version of the
document. It checks the newest pending commit that wrote it, then the write log
after the mutation's snapshot, then falls back to the snapshot version. Every
write log entry carries the full new document, so this lookup never touches
persistence. The committer applies the operations to that version and turns the
write into an ordinary update from that version. Document history, indexes, the
write log and subscriptions all see correct old and new positions.

Two invariants had to change:

- The pending-writes conflict index panicked when two pending commits wrote the
  same index key. That used to be impossible, because the second writer had
  read the document and would conflict. The index now keeps every writer of a
  key in commit order.
- Pending commits could reach persistence in any order. A blind write built on
  another pending commit now waits for that commit to be durable before its own
  write starts. Otherwise a crash could leave its result on disk without the
  commit it depends on.

If every write in a commit was a blind write to a document deleted in the
meantime, nothing is left to write. The committer answers like it does for a
read-only transaction and skips an empty persistence write.

### Files

- `crates/common/src/blind_ops.rs` is new. It defines the operations, how they
  combine and apply, and their unit tests.
- `crates/common/src/document.rs` adds `blind_ops` to `PendingDocumentUpdate`,
  plus rebasing and protobuf conversion.
- `crates/pb/protos/common.proto` adds `BlindFieldOp`.
- `crates/database/src/transaction.rs` adds the untracked read, the blind write
  entry point and its eager checks.
- `crates/database/src/writes.rs` stages blind writes and merges later writes
  into them.
- `crates/database/src/bootstrap_model/schema/mod.rs` adds the schema check.
- `crates/database/src/bootstrap_model/user_facing.rs` adds `blind_write`.
- `crates/database/src/write_log.rs` allows several pending writers per key and
  finds the latest version of a document. It also adds the durability signal
  and a unit test.
- `crates/database/src/committer.rs` rebases blind writes and makes them wait
  for the commits they depend on.
- `crates/database/benches/is_stale.rs` follows the new `push_back` signature.
- `crates/isolate/src/environment/udf/async_syscall.rs` adds the `1.0/stamp`
  and `1.0/add` syscalls.
- `npm-packages/convex/src/server/database.ts` and `impl/database_impl.ts`
  hold the API, its types and docs.
- `npm-packages/convex/CHANGELOG.md` has an entry under 1.50.0.
- `npm-packages/private-demos/commit-timestamp` has usage examples.

### Status

None of this has been compiled, type-checked or tested. The unit tests in
`blind_ops.rs` and `write_log.rs` were written but never run. This checkout
has no database test fixtures, so there is no end-to-end test of concurrent
stamp and add commits yet. That test matters more than any other.

Open questions:

- Should the methods accept the id-only overload after all?
- The schema rule is strict. A union branch that lacks the field rejects the
  call. A schema being pushed could instead be marked as failed.
- If the write log no longer covers the mutation's snapshot, the blind write
  becomes a retriable conflict. Short mutations should rarely hit this.
- Finding the latest version scans the pending commits and the table's `by_id`
  write log entries after the snapshot. On a very busy table that scan could
  show up in profiles.
