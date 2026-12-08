# Cancellation, progress, and errors

## Cooperative cancellation

`cancel::CancellationToken` is cloneable. Calling `cancel()` makes future `check()` calls return the
shared `Error::Cancelled`; long reads and uploads observe the token at bounded safe boundaries.

Cancellation is not thread termination. Keep the token alive, request cancellation, and wait for the
worker to return so locks, network sessions, and caller-owned resources remain authoritative until
the operation actually ends.

## Progress

The supported SDK emits secret-free `SdkEvent` values for phase boundaries, plan readiness, and
completed mutations. Returning `EventControl::Cancel` requests cancellation. Lower-level upload byte
tracking remains available in the `progress`/`sync` modules for specialist integrations.

An observer or renderer must never expose passwords, OTP material, bearer tokens, raw DSM responses,
or secret file contents. Remote paths and filenames can still be sensitive operational data; apply
your application's privacy policy before exporting them.

## Partial outcomes, deferrals, and skips

A successful `SyncOutcome` is not necessarily a complete one. A path whose check fails for its own
reason (a file that changed or vanished while it was read, a destination that moved after planning,
a refused server-side copy or deletion, a name the NAS or Synology Drive refuses) is deferred rather
than failing the run: it is neither uploaded nor deleted, and `SyncOutcome::deferred()` lists each as a
`DeferredPath` with a `DeferredReason` (kebab-case, the same seventeen tokens as the CLI result).
`SyncOutcome::partial()` is true when any deferral is transient, which is the case where the CLI exits
`3`; check it before treating the run as converged. `DeferredReason::is_lasting()` says which are
lasting, and it answers from the engine's own list, so it cannot drift from the CLI. Lasting deferrals
(`unrepresentable-name`, `unsupported-local-entry`, `remote-unreadable`, `listing-incomplete`,
`local-permission-denied`, `delete-not-permitted`, `remote-refused`, `remote-skipped`,
`unsupported-entry` and `case-rename-pending`) are listed but do not make the outcome partial: the
application should still show them, because they stay until someone renames, excludes or re-permissions
the path. A deferral also raises `MutationEvent::PathDeferred` (`"path-deferred"`). A case-only rename
made with File Station `Rename` raises `MutationEvent::Renamed` and is counted in
`ExecutionSummary::renamed()`.

A refusal confined to one path (`remote-refused`) no longer fails the run, but a share-wide one still
does: three or more refusals of one class (permission, name, size, clash, folder-limit or
create-failed) that are more than half of what the run considered, counting the files already in
sync, fail it with an error (`ErrorCode::Remote`) that names the class, DSM's answers and the paths.
A scoped run whose scope is, or lies beneath, a NAS link fails before planning with
`ErrorCode::Safety`.

`PlanSummary::link_guard_unchecked()`, `SyncOutcome::link_guard_unchecked()` and
`SdkError::link_guard_unchecked()` (for a part-way failure) return how many NAS folders DSM listed
without a real path, so the symbolic-link guard could not check them. It is a lasting warning:
surface it, but it does not make the outcome partial.

`PlanSummary::skipped()` returns the paths the plan declines to carry (links and reparse points,
SYSTEM files, dehydrated placeholders, case and normalisation collisions, and the `type-conflict`,
`remote-link` and `protected-descendant` tags) as `SkippedPath` values
with `relative`, a reason tag, `detail`, and `is_lasting()`. They no longer fail the run, so an
embedding application must read them to know what was left out.

`ExecutionSummary` carries the same counters as the command-line result: `deleted()`, `created()`,
`copied()`, `uploaded()`, `uploaded_bytes()`, `mtime_not_kept()` (destinations whose modification time
the NAS did not keep, so a `metadata` comparison will see them changed next run),
`copy_fallbacks()`, `deletes_skipped()`, `kept_deletes_uploaded()`, `renamed()`, `moved()` (renames
and moves carried on the NAS instead of uploaded), `move_fallbacks()` (planned moves uploaded instead,
also in `uploaded()`) and `move_sources_kept()` (sources a mirror run kept because their move fell
back; the next run deletes them). Each move is a `MutationEvent::Moved` with its `tier`, each fallback a
`MutationEvent::MoveFallbackUploaded` with its cause, each kept source a `MutationEvent::MoveSourceKept`.
`MutationEvent` and `PlanOperation` are `#[non_exhaustive]`: match them with a wildcard arm. The SDK
keeps no verified-pair index, so it cannot tell a renamed file from an archive: without deletion it
uploads and counts the file in `PlanSummary::moves_declined()` (`no-rename-evidence`), and only a run
that deletes moves a file, on content proof alone (`tier` `content`).
`SyncOutcome::incomplete_listings()` names the NAS folders DSM listed short, where no deletion was
made. `SyncOutcome::recovered()` reports the
retries, re-authentications, keepalive failures and unconfirmed server tasks the engine absorbed; the
SDK does not install a re-authenticator, so an expired session is not re-established there (the
keepalive and the pre-mutation touch still run). A server-side copy that never started, or that
failed leaving the destination empty, is uploaded instead in the same run (`copy_fallbacks()`); one
that failed leaving an entry at the destination is the transient `server-copy-failed` deferral, and
the next run replaces that entry with an upload.

When a run fails part-way through execution, mutations that already happened are not lost:
`SdkError::completed()` returns the `ExecutionSummary` of what was done, or `None` when nothing had
executed, and `SdkError::deferred()` lists the paths the run had already deferred. Report them with
the error.

## Error model

`SdkError::code()` returns the non-exhaustive broad `ErrorCode` categories `InvalidRequest`,
`CredentialUnavailable`, `OtpRequired`, `Authentication`, `LocalFilesystem`, `Network`, `Remote`,
`Safety`, `Cancelled`, `Reconciliation`, or `Internal`. `message()` returns bounded secret-free operator
text. Match the code for program logic; do not parse messages.

Treat missing metadata, verification failure, stale snapshots, deletion-cap breach, required-log
delivery failure, and cancellation as unsuccessful operations. A prior mutation is not automatically
rolled back, so report partial completion accurately and stop later jobs when required.

## Panic and thread policy

Public callbacks should not panic across worker boundaries. The release profile aborts on panic for
the shipped binary; a Rust library consumer's final panic strategy is determined by its build graph.
Use explicit error propagation and ensure logout/cleanup is attempted without hiding the original
failure.
