# Planning and execution

`sdk::Engine::run` treats planning and execution as one safety protocol rather than two independent
conveniences.

## Client construction

`SyncRequest::builder` requires endpoint, username, source, and logical remote root. Its defaults are
HTTPS-only, certificate-validating, MD5/CRC32/SHA-256 content comparison, two workers, bounded timeouts/retries, and
additive/update-only behavior. Optional builder methods add a private CA, rate cap, exclusions,
comparison mode, worker count, or explicit `DeletionPolicy`.

The engine is blocking. Place it on an appropriate worker thread when integrating into an async or UI
application, and keep secrets and callbacks away from diagnostic formatting.

## Inventory and digest selection

The engine builds local ignore rules/inventory and remote inventory beneath a validated `RemoteRoot`.
Content-mode planning intentionally selects the minimum remote files needed for same-path comparison,
safe server-copy candidates, and deletion guards, then streams those files once to compute MD5,
IEEE CRC32, and SHA-256 together. The candidates of a move (a renamed or moved local file) need File
Station's server-side MD5 alone, never a download; a deletion guard is not downloaded for a NAS file
that is about to be moved.

Never replace an unavailable digest with a zero, empty string, or assumed mismatch. The planner and
executor fail closed when the safety decision depends on missing remote metadata: the affected path
is deferred (neither uploaded nor deleted) and named in the outcome, never decided on a guess.

## Build a plan

The frozen request controls:

- deletion enablement and per-plan cap;
- empty-source permission;
- content, metadata, or size-only comparison;
- availability of verified server-side copy, and of File Station Rename, which every move needs.

The engine presents an immutable `PlanSummary` exactly once after current inventories/hashes and before
mutation. It exposes ordered `PlannedChange` entries, operation, remote path, optional source, bytes,
and reason plus aggregate create/copy/upload/delete/protected/unchanged counts. A move is a
`PlanOperation::MoveRemoteContent` change whose source is the NAS file moved and whose reason is its
steps and tier, as `rename (content)`; `PlanSummary::moves()` counts them,
`PlanSummary::move_fallbacks()` names the new files uploaded instead, with their cause, and
`PlanSummary::moves_declined()` counts those no NAS file was tied to. Without deletion the SDK moves
nothing: it keeps no verified-pair index to tell a rename from an archive. The plan-decision
callback returns `PreviewOnly` or `Apply`.

## Execute and observe

The event callback receives:

- phase start/completion events for scan, discovery, authentication, inventory, hashing, planning,
  execution, reconciliation, and logout;
- the immutable plan-ready event;
- structured successful mutation events;
- `EventControl::Cancel` for cooperative cancellation before the next safe operation.

Callbacks must be fast, non-panicking, and non-blocking. The separate `CancellationToken` may also be
cancelled from another thread.

## Required caller-owned controls

The engine provides single-run ordering, plan approval, bounded per-run deletion, final reconciliation,
and logout. Integrators remain responsible for:

- credential source order and redaction;
- aggregate deletion authorization across multiple engine runs;
- all-job preflight before a batch mutates;
- single-writer coordination across processes/hosts;
- source quiescence and scheduler deadlines;
- durable result/event storage and alert delivery;
- production acceptance against the exact NAS/reverse-proxy/scheduler path.

Use separate preview runs carefully: a later apply run rebuilds the plan and calls the decision callback
again; do not assume a previously displayed plan is still current.
