# Observability and machine output

`synology-drive-sync` keeps three output channels separate:

- command results go to standard output and follow `--output`;
- diagnostics and structured log events go to standard error, an optional rotating file, and an optional HTTPS collector;
- live progress goes to standard error only when its terminal policy allows it.

This separation makes stdout safe to pipe into a parser without losing durable diagnostics. The
log, progress, and single-profile plan/sync machine contracts are described by
[`observability.schema.json`](observability.schema.json). Doctor and credential results, plus
configuration path, starter-creation, and validation results, use their own schema tags
(`sdsync.config-path.v1`, `sdsync.config-init.v1`, `sdsync.config-validation.v1`); `config show` emits the
non-secret effective-profile object directly. Diagnostic and aggregate batch records are described
in [Diagnostics and multi-profile batches](diagnostics-and-batch.md).

## Defaults

| Setting | Default | Notes |
| --- | --- | --- |
| Log level | `info` | `debug` with `-v`/`--verbose`, trace when repeated |
| Log format | `human` | `json` is one complete object per line |
| Standard-error log sink | enabled | disabled by `--quiet` or `--log-level off` |
| Log file | disabled | enabled with `--log-file FILE` |
| File rotation | 10 MiB, 3 backups | active file plus `.1`, `.2`, and `.3`; `.1` is newest |
| Remote collector | disabled | enabled with `--remote-log-url URL` |
| Remote queue | 1,024 events | bounded; it cannot grow with an unavailable collector |
| Remote request timeout | 10 seconds | connect and whole-request timeout |
| Remote failure policy | `best-effort` | select `required` when logs are part of the run's success criteria |
| Shutdown/flush deadline | 5 seconds | bounds the explicit remote drain attempt |
| Progress | `auto` | interactive human terminal only |
| Command output | `human` | alternatives are `json` and `ndjson` |

`--quiet` disables the standard-error log sink and progress, but it does not silently disable a
configured file or remote sink. `--log-level off` disables structured event emission to every
sink. Command results on stdout and final error reporting are separate from structured logging. (The
DSM package's per-category thresholds are a different mechanism and do not hide `error` records; see
[DSM security](dsm/security.md).)

## Configuration and precedence

All observability options are global, so they may appear before or after a subcommand:

```console
synology-drive-sync sync ./export /team/export \
  --profile production \
  --log-level debug \
  --log-format json \
  --log-file ./logs/sync.log \
  --progress never \
  --output json
```

The general value precedence is command line, `SDSYNC_*` environment variable, selected profile,
then built-in default. Log-level resolution is deliberately more specific:

1. `--log-level LEVEL` (or `SDSYNC_LOG_LEVEL` when the flag is absent);
2. repeated command-line `-v`/`--verbose` (`trace`) or one occurrence (`debug`);
3. profile `log-level`;
4. profile `verbose` (`2` means `trace`, `1` means `debug`);
5. `info`.

An explicit log level therefore wins over verbosity. Levels are `trace`, `debug`, `info`, `warn`,
`error`, and `off`. `-v` and `--quiet` are independent: `--quiet` only governs the standard-error
sink and progress, so `-v --quiet` raises the file/remote log level while keeping the terminal
silent.

The corresponding non-secret profile fields are:

```toml
[profiles.production]
log-level = "info"
log-format = "json"
log-file = "logs/sync.log"
remote-log-url = "https://logs.example.com/v1/sdsync/events"
remote-log-token-file = "secrets/log-token"
remote-log-mode = "best-effort"
progress = "auto"
output = "human"
```

Relative `log-file` and token-file paths are resolved relative to the configuration file. A
profile may use `remote-log-token-env = "MY_SDSYNC_LOG_TOKEN"` instead of a token file. It may
never contain the token value itself.

| CLI option | Environment setting | Profile field |
| --- | --- | --- |
| `-v`, `--verbose` | none | `verbose` |
| `--quiet` | `SDSYNC_QUIET` | `quiet` |
| `--log-level` | `SDSYNC_LOG_LEVEL` | `log-level` |
| `--log-format` | `SDSYNC_LOG_FORMAT` | `log-format` |
| `--log-file` | `SDSYNC_LOG_FILE` | `log-file` |
| `--remote-log-url` | `SDSYNC_REMOTE_LOG_URL` | `remote-log-url` |
| `--remote-log-token-file` | `SDSYNC_REMOTE_LOG_TOKEN_FILE` | `remote-log-token-file` |
| `--remote-log-token-env` | `SDSYNC_REMOTE_LOG_TOKEN_ENV` | `remote-log-token-env` |
| `--remote-log-mode` | `SDSYNC_REMOTE_LOG_MODE` | `remote-log-mode` |
| `--progress` | `SDSYNC_PROGRESS` | `progress` |
| `--output` | `SDSYNC_OUTPUT` | `output` |

`SDSYNC_REMOTE_LOG_TOKEN_ENV` contains an environment-variable *name*, not a bearer token. If a
remote URL is configured without either token-source option, the named source defaults to
`SDSYNC_REMOTE_LOG_TOKEN`; that latter variable contains the actual secret.

## Logs

`--log-format human` produces timestamped, single-line diagnostics. For example:

```text
1785769200120 INFO  build synology-drive-sync 0.1.0 (43cc1d26b27a) x86_64-unknown-linux-gnu release
1785769200123 INFO  sync run completed operations=14 files=10 bytes=5242880 elapsed_ms=8421
```

Every run that logs at all opens with a `run.build` banner naming the binary, its version, the
target triple, the cargo profile, and the commit it was built from, so a pasted log or a rotated
log file always identifies the build that produced it. It is a log record, so it goes to standard
error and to any file or remote sink — never to standard output, and never at `--log-level off`.
The target diagnostic repeats the same identity at the top of its own report, which is the block
users actually paste.

`--log-format json` emits one `sdsync.log.v1` object per line to each enabled local sink:

```json
{"schema":"sdsync.log.v1","timestamp_ms":1785769200123,"level":"info","event":"run.completed","operation_id":null,"attempt":null,"metrics":{"operations":14,"files":10,"bytes":5242880,"elapsed_ms":8421,"throughput_bytes_per_second":622600,"eta_ms":null}}
```

The timestamp is Unix time in milliseconds. Event names are a closed set:

```text
run.build
run.started                    run.completed                  run.failed
local_scan.started             local_scan.completed
connection.established
api_discovery.started          api_discovery.completed
authentication.started         session.established             authentication.completed
remote_scan.started            remote_scan.completed
remote_scan.link_guard_unchecked
plan.ready
api_call.started               api_call.completed              api_call.redirected
upload.started                 upload.attempt_started          upload.progress
upload.completed               upload.failed
directory.created              entry.deleted
retry.scheduled                cancellation.requested
getinfo.batch_fallback         dns.pin_dropped
run.partial                    entry.skipped                   entry.deferred
entry.move_fallback            entry.moved                     result_record.failed
reconcile.evidence             reconcile.carry_canary_mismatch
pair_index.served              pair_index.canary_mismatch      pair_index.unusable
pair_index.store_failed
memory.tree_too_large          memory.budget_unchecked
session.borrowed               session.borrowed_rejected       session.handover_unused
session.channel_unusable       session.handback_failed
deposit.recovered              deposit.warning
```

Every JSON log record has the same seven base fields. `operation_id` and `attempt` are `null` when
not applicable, and unused numeric metrics are zero. This stable shape is preferable to parsing
human messages.

Seven optional members carry structured detail, and are **omitted entirely** from records that do
not have them, so every record listed before this release renders byte for byte as it always did:

| Member | Present on | Contents |
| --- | --- | --- |
| `build` | `run.build` | Name, version, target triple, cargo profile, and commit. |
| `connection` | `connection.established` | Scheme, host, port, base path, redirect policy, certificate policy. |
| `session` | `session.established` | SID length, whether a token was issued, the requested login format, and whether the server set a cookie. |
| `call` | `api_call.*`, `retry.scheduled`, `getinfo.batch_fallback` | One HTTP round trip: see below. |
| `reason` | `dns.pin_dropped`, `run.failed`, `run.partial`, `upload.failed`, `entry.skipped`, `entry.deferred`, `entry.move_fallback`, `result_record.failed` | The class of the failure, skip or deferral: one token from the closed list below. Never error text. |
| `from`, `tier` | `entry.moved` | The source NAS path, sanitised as `path` is, and the tier that tied the new file to it: `rename-identity`, `copy-then-delete` or `content`. |
| `profile` | records attributable to one profile | The profile name (`[A-Za-z0-9_-]`). Every record of a profile's sync or plan job carries it, including the transport's `api_call.*` and `retry.scheduled`. |
| `path` | `upload.failed`, `entry.skipped`, `entry.deferred`, `entry.move_fallback`, `entry.moved` (the destination NAS path), `result_record.failed`, `deposit.recovered`, `deposit.warning`, and `run.failed` when the failure concerns one entry | Relative path of the entry concerned, percent-encoded so it stays one safe token and decodes exactly: every byte outside `A-Z a-z 0-9 . - _ / : ,` (non-ASCII, space and `%` included) is written `%XX`. Cut at 255 characters with a trailing `~`, which never splits an escape. Never on authentication or connection records. |

`run.partial` replaces `run.completed` for a run that finished without error but left entries for
the next run (changed during the run, a kept deletion, a refused server-side copy); the entries
themselves are `entry.deferred` or `entry.skipped` records. The `reason` vocabulary is closed and
pinned to the core by a test (`$defs/eventReason` in `observability.schema.json`):

```text
authentication            network                   http_status               timeout
remote_response_invalid   dsm_api_error             dsm_api_unsupported       share_not_writable
remote_path_refused       type_conflict             protected_conflict        empty_source_guard
delete_limit              source_invalid            local_entry_unsupported   local_io
source_changed            resync_ticket_stale       content_verification_failed
remote_changed            server_copy_unavailable   server_copy_failed        reconciliation_pending
credential_unavailable    config_invalid            https_required            scope_not_found
cancelled                 remote_refused_share_wide remote_real_path_unusable
unclassified
changed_during_run        delete_bound              server_copy_fallback      excluded
upload_failed
evidence_canary_mismatch  pair_index_unusable       pair_index_store_failed   tree_too_large_for_memory
entropy_unavailable
deposit_journal_unavailable deposit_not_atomic_unavailable deposit_recovery
move_content_differs      move_md5_unavailable      move_proof_budget         move_rename_unsupported
move_intermediate_taken   move_candidate_taken      move_comma_ambiguous      move_old_name_back
move_source_changed       move_failed               move_fell_back_delete_next_run
```

`entry.move_fallback` (info) names, with its `path`, a renamed or moved file that was uploaded
instead of moved on the NAS, and why (`move_*`, one per cause of the plan's and the result's move
fallbacks), or a NAS file a mirror run kept because the move planned from it fell back
(`move_fell_back_delete_next_run`: the next mirror run deletes it). A server-side copy that falls back
to an upload is an `entry.move_fallback` too, with reason `server_copy_fallback`. None of them is a
failure or a deferral: the file synced either way.

`entry.moved` (info) is written once per rename or move carried on the NAS by File Station Rename or
CopyMove instead of an upload: `path` is the destination NAS path, `from` the source and `tier` what
tied the two. It is the only per-file record of a move in the event log.

`reconcile.evidence` counts the pairs post-run reconciliation carried from the plan pass
(`operations`) and verified live (`files`); `reconcile.carry_canary_mismatch` names a canary that
disagreed. `pair_index.*` reports the [verified-pair index](pair-index.md): `served` with the pairs
served and verified live, the others with the path and one of the reasons above.
The result's `pair_index` object (and the plan's) carries the pairs the index holds after the run in
`entries`, or `null` when it was never opened; the DSM package shows it as the `index:` line of
a profile. `deposit.recovered` (info) and `deposit.warning` (warning) name, with reason
`deposit_recovery` and the NAS path, every action and condition of the
[crash-atomic deposit](deposit.md): what recovery settled of an interrupted run, a previous version
kept beside another writer's file, a temporary copy that could not be removed, a run in direct mode.
The result's `deposit` object carries the mode, the journal, how many files were `published` and
`replaced`, how many interrupted deposits recovery acted on (`recovered`) and left (`unsettled`),
and each condition in `issues` (`code`, `severity`, `path`, `cause`); it is `null` for a run that
wrote nothing. `memory.tree_too_large` carries the entry count and the estimate in bytes;
`memory.budget_unchecked` says the host exposed no limits to check against.

A failed HTTP request is classified by its cause: one that timed out at the transport is `timeout`,
any other is `network`. Its message leads with the innermost cause, then the chain, for example
`HTTP request failed during <op>: operation timed out (error sending request for url (…): …)`, so the
cause survives the 160-byte cut that Activity and `run.state` apply. The SDK and FFI error code for
the same failure is still `network`.

`remote_refused_share_wide` is the refusal breaker and `remote_real_path_unusable` is the link-shape
breaker (see [Partial runs, deferrals and skips](#partial-runs-deferrals-and-skips)). A scope that is,
or lies beneath, a NAS link fails with `remote_path_refused`.

The DSM package surfaces these on the dashboard as the reason a run failed or is partial. It adds
reasons of its own to `run.state` for what happens around the core, which are not core reasons and not
in this list: `core_oom_killed` and `core_killed` for an exit `137` (the first when the cgroup's
out-of-memory counter moved), and, under the daemon engine, `run_stalled`, `launch_failed`,
`state_unwritable`, `consumer_timeout` and `lasting_state_unreadable`
(see [Troubleshooting](dsm/troubleshooting.md#a-run-failed-died-or-was-refused)).

## Request-level diagnostics

`--log-level debug` and `--log-level trace` report every HTTP round trip the client makes. This is
the difference between a failing run that can be diagnosed from one pasted log and one that needs
another round of questions.

| Level | What it adds |
| --- | --- |
| `debug` | The endpoint identity, the session shape after login, **every failed request** with its DSM code and latency, refused redirects, and each retry with the backoff it is about to sleep. |
| `trace` | Additionally, every *successful* request, and a `api_call.started` line before each one so a hang is attributable to a specific call. |

A failed call is reported at `debug` rather than `trace` deliberately: diagnosing a live failure
must not require a second run at a higher verbosity.

```text
1788730847267 DEBUG connection established scheme=https host=nas.example.test port=5001 base_path=/ redirects=refused certificate_verification=enabled
1788730847290 DEBUG session established sid_length=24 token=present login_format=sid server_set_cookie=absent
1788730847294 TRACE API call completed SYNO.FileStation.List.list_share v2 route=/webapi/entry.cgi attempt=1/1 session=cookie+token-header+sid-field+token-field status=200 dsm=ok bytes=189 elapsed_ms=3
1788730847299 DEBUG API call completed SYNO.FileStation.List.getinfo v2 route=/webapi/entry.cgi attempt=1/3 session=cookie+token-header+sid-field+token-field status=200 dsm=119 outcome=dsm-error bytes=88 elapsed_ms=4 detail="session is invalid; rerun to authenticate again"
```

`set_cookie=` names the cookies the **response** set, and is absent when it set none. Whether DSM
rotates the session on a *successful* response is what distinguishes a session the client may keep
reusing from one it has already invalidated by continuing to send the previous identifier, so this
field is the one to read first when a later call returns `106`, `107`, or `119`. It is read from the
response headers before the body is consumed, and only the names survive.

The `session=` field names which credential channels were attached to that request — a synthesized
`Cookie` header, the `X-SYNO-TOKEN` header, the `_sid` form field, and the `SynoToken` form field —
as four booleans. It never contains a value. Together with `server_set_cookie` on
`session.established`, it is what distinguishes a rejected credential from a session the client is
carrying in a way the server does not expect.

### What these records deliberately cannot contain

The record types are closed. Every member is an enum, an integer, a boolean, a compile-time string,
or a bounded token that has passed a sanitizer retaining only `A-Z a-z 0-9 . - _ / :` (a path keeps its other bytes as `%XX` escapes). There is no
member capable of holding a password, an OTP code, a SID, a SynoToken, a cookie, a header value, a
request-field value, or a response body — not because a filter removes them, but because no type in
the record can represent them.

Specifically:

- form fields are reported as a **count**, never as names or values;
- session identifiers appear only as a **length**, and no digest or fingerprint of one is emitted;
- the DSM account name is never logged;
- `Set-Cookie` is reduced to a **count** and the cookie **names** — the text before each header's
  first `=` — so a rotated session identifier is never representable; `Location` is reduced to a
  **host**;
- response bodies are reduced to a byte count and the DSM error code, and the existing
  withheld-response-body rule for authenticated APIs is unchanged;
- a call whose outcome is `decode` carries a `decode` object describing the disagreement in schema
  terms only: a classification (`missing-field`, `type-mismatch`, …), a dotted member path built
  from the object keys and array indices walked to reach it (`data.files.0.name`), the member name
  the deserializer named, the deserializer's own description of what it wanted, and the JSON
  **type** it found. serde's own message is not forwarded, because `invalid type: string "…"`
  quotes the value it rejected.

Two `info` records name a change in how the run talks to the NAS, once each and never per request.
`getinfo.batch_fallback` says DSM did not accept the one-request `getinfo` that names every ancestor
of the destination (the `call` member gives the DSM code or the decode outcome), so the serial form
ran for the rest of the run. `dns.pin_dropped` says a connect failed and the name looked up earlier
in the run is looked up again (`reason` is `network`). Neither carries a host or a WebAPI path.

> **`--log-level debug` with `--remote-log-url` discloses the NAS hostname.** The
> `connection.established` record contains the endpoint host and port, and `api_call.*` records
> contain the WebAPI path. No record below `debug` contains either, so a default-level run ships
> exactly what it always shipped. Review this before raising the level on a host that forwards logs
> to a collector you do not control.

### Rotating file sink

`--log-file FILE` appends records in the selected `--log-format`. Before a write that would take a
non-empty active file past 10 MiB, the logger rotates it:

```text
sync.log      active
sync.log.1    newest backup
sync.log.2
sync.log.3    oldest backup
```

Rotation is local, uncompressed, and limited to three backups. A newly created log file requests
mode `0600` on Unix. An existing file retains its permissions, and Windows files inherit the
directory's ACL, so provision the log directory for the service account rather than relying only
on the file-creation default.

## Command output: human, JSON, and NDJSON

`--output` controls command-result records on stdout independently of `--log-format`:

- `human` prints concise result sentences;
- `json` writes one complete command result object;
- `ndjson` writes deterministic command-specific records, one complete JSON object per line.

For example, a single-profile `plan --output json` returns the full plan in one
`sdsync.plan.v1` object:

```json
{"schema":"sdsync.plan.v1","plan":{"summary":{"uploads":1,"upload_bytes":5242880,"server_copy_fallback_bytes":0,"server_copies":0,"moves":1,"move_fallbacks":0,"directories":1,"deletions":0,"renames":0,"unchanged_files":41,"protected_entries":0,"changes":true},"link_guard_unchecked":0,"move_fallbacks":[],"moves_declined":{"local-twin-present":0,"archived-remote-only":0,"fresh-copy":0,"remote-changed-since-verified":0,"no-rename-evidence":0},"move_sources_kept":[],"actions":{"pre_deletes":[],"creates":[{"relative":"releases","remote_path":"/team/export/releases","reason":"missing-remote"}],"moves":[{"from_relative":"draft/notes.txt","from_remote_path":"/team/export/draft/notes.txt","to_relative":"releases/notes.txt","to_remote_path":"/team/export/releases/notes.txt","expected_size":2048,"content_md5":"d41d8cd98f00b204e9800998ecf8427e","steps":"move","intermediate_remote_path":null,"proof":"md5","tier":"rename-identity","source_snapshot_guard":{"entry_kind":"file","size":2048,"mtime_seconds":1785769200,"content_md5":null,"require_mtime":true},"verified_upload_fallback":"only-before-bytes-move"}],"copies":[],"uploads":[{"relative":"release.bin","remote_path":"/team/export/release.bin","bytes":5242880,"mtime_ms":1785769200000,"reason":"content-differs"}],"post_deletes":[],"renames":[]}}}
```

### Change reasons

Every `upload` and `create-directory` action carries the comparison that scheduled it. The human
plan renders the reason and its explanation after the action line:

```text
  UPLOAD release.bin -> /team/export/release.bin (content-differs: size equal, MD5 content digests differ)
```

| `reason` | Meaning | Emitted by |
| --- | --- | --- |
| `missing-remote` | No remote entry exists at the mapped path | every compare mode |
| `size-differs` | Local and remote sizes differ | every compare mode |
| `mtime-differs` | Sizes agree and the modification times differ at File Station's whole-second resolution: the remote second is neither the floor nor the rounded value of the local time | `metadata`; `content` only for an empty file or when no usable fingerprint pair exists |
| `content-differs` | Sizes agree and the content digests did not compare equal | `content` |
| `local-digest-unavailable` | Sizes and times agree, but the local file carries no MD5, so no content comparison happened and the file is uploaded rather than assumed equal | `content` |
| `remote-digest-unavailable` | Sizes and times agree, but File Station produced no MD5 for the NAS file, so no content comparison happened and the file is uploaded rather than assumed equal | `content` |
| `type-replaced` | A remote entry of the other kind occupies the path and is replaced | every compare mode |
| `forced` | No comparison was made: the run asked for an unconditional re-upload (`--compare force`) | `force` |

The reason never claims a comparison the selected mode did not make. `--compare size-only`
therefore reports only `missing-remote`, `size-differs`, and `type-replaced`, and only
`--compare content` can report `content-differs`. Equality requires matching size and MD5: the
comparison uses File Station's server-side MD5, and a pair whose strong digests are both known and
disagree is a difference even when the MD5s match. The complete MD5, IEEE CRC32 and SHA-256
fingerprint is required only where a digest authorises a mutation, namely a deletion guard and the
source of a server-side copy. A move destroys no bytes, so it is proven like a comparison: File
Station's MD5 of the old NAS file against the new file's live local fingerprint. When content mode has
no usable digest pair but the modification times differ, it reports the difference it did observe,
`mtime-differs`.

### Moves

A renamed or moved local file whose content a remote-only NAS file is proven to hold is a `moves`
action instead of an upload: `from_relative`/`from_remote_path` is the NAS file, `to_relative`/
`to_remote_path` the new name, exactly where an upload would have written. `steps` is `rename` (the same
folder, one File Station `Rename`), `move` (another folder, the same name, one `CopyMove` with
`remove_src`) or `move-then-rename` (another folder and a new name: the `CopyMove` to
`intermediate_remote_path`, the old name in the new folder, then the `Rename`). `proof` is `md5` (File
Station's server-side MD5), or `strong` when the NAS file's full fingerprint happened to be known. `tier`
is what tied the new file to the NAS file beyond the proof: `rename-identity` (the verified-pair index
recorded the NAS file's local copy at its old name, which is gone, and the new file is that very file:
the same device, inode, size and modification time), `copy-then-delete` (the same record, and the new
file is another inode with its size and time to the second) or `content` (content alone, only on a run
that deletes). Without `--delete` only the first two move a file, so a file that was already
remote-only is never renamed away. A move is never a deletion and never counted as one.
`source_snapshot_guard` is what the NAS file must still be when the move runs.

`moves_declined` counts, by cause, the new files uploaded rather than moved because nothing tied a NAS
file to them: `local-twin-present` (a file the source still holds has the content: a deliberate
duplicate), `archived-remote-only` (the remote-only files of its size were already remote-only),
`fresh-copy` (one lost its local copy this run, but the new file is another inode with another time),
`remote-changed-since-verified` and `no-rename-evidence` (no index: Windows, `metadata` and `size-only`,
or no `--pair-index`). Every cause is present, zero or not. They are counted, not named per path: one
`info: moves-declined` line per run on standard error, and `-v` names each file.

The plan's `move_fallbacks` lists the new files that had a candidate and are uploaded instead, with the
best-ranked candidate (`from_relative`, or `null`) and the `cause`: `content-differs`,
`md5-unavailable`, `move-proof-budget`, `rename-unsupported`, `intermediate-taken`, `candidate-taken` or
`comma-ambiguous`. `move_sources_kept` lists the NAS files a mirror plan keeps for its next run with
cause `move-fell-back-delete-next-run`. In human output a move is a `MOVE <from> -> <to>` line, a
fallback a `MOVE-FALLBACK` line and a kept source a `KEPT-SOURCE` line; the last two are always shown.

`sync --output json` uses `sdsync.sync.v1`, retains the complete `plan`, and adds `result`. A changed
sync result contains `changed`, `uploaded`, `server_copied`, `upload_bytes`,
`directories_created`, `deleted`, `renamed`, `moved`, `moved_by_tier`, `moves_declined`,
`move_fallbacks`, `move_sources_kept`,
`deletes_skipped`, `kept_deletes_uploaded`, `changed_during_run`,
`failed`, `outcome`, `deferred`, `mtime_not_kept`, `skipped`, `incomplete_listings`,
`incomplete_listing_folders`, `recovered`, `request_floor`, and `elapsed_ms`; an already-synchronized run uses
`"result":{"changed":false}`. [Partial runs, deferrals and skips](#partial-runs-deferrals-and-skips)
defines the verdict fields. In human output a case-only rename is a `RENAME <from> -> <to>` line of the
plan, and a sync that made any closes with `N case-only rename(s) were made on the NAS with File Station
Rename.`

`moved` counts the renames and moves carried on the NAS, and `moved_by_tier` splits them by tier
(`rename-identity`, `copy-then-delete`, `content`); `moves_declined` is the plan's count by cause.
`move_fallbacks` counts the renamed or moved
files uploaded instead, at planning and at execution (`old-name-back`, `source-changed`, `move-failed`
or `comma-ambiguous`), each also an `entry.move_fallback` record with its path and cause; those uploaded
are in `uploaded` too. `move_sources_kept` names, as `{path, cause}`, each NAS file a mirror run kept
because the move planned from it fell back: a notice that does not change the outcome, and the next
mirror run deletes it.

`deletes_skipped` counts planned mirror deletions the run kept rather than performed: the local path
exists again, or a kept deletion beneath a directory left it non-empty. `kept_deletes_uploaded` counts
the files among those that the same run then uploaded, so the mirror converged rather than deferring
to a later run; their bytes are included in `upload_bytes`. `changed_during_run` counts entries the
post-run reconciliation pass still found that the run's first scan proves changed while the run
worked; each is also among `deferred`, by name, as a transient deferral, so the run is partial. `failed` is `true` when the run failed *after* performing the work these counts describe;
the document is emitted either way, because a run that uploaded nine hundred files and then could not
reconcile has nine hundred uploads worth reporting. `server_copy_fallback_bytes` is the amount that may still be uploaded
only when a planned server copy cannot be started; it is deliberately separate from
`upload_bytes`.

### Result records

The global `--result-record FILE` option writes one NDJSON line per job, atomically, with mode `0600`
on Unix, for `sync` and `plan` in single-profile and batch runs. It is independent of `--output`, so
a wrapper can keep human output and still read the verdict:

```json
{"schema":"sdsync.result-record.v1","profile":"photos","status":"partial","result":{"outcome":"partial","deferred":[]}}
```

`status` is `complete`, `partial`, `failed` or `planned` for a single run; a batch uses its existing
job statuses. `result` is the execution result object described below, a small plan verdict, or
`null`. A failure to write the record is a warning on standard error and a warning event in `sync.log`
naming the file and the cause; the exit code is unchanged. The line shape is defined by the
`$defs/resultRecord` in `observability.schema.json` (its `result` verdict is `$defs/planVerdict`
for a plan). The failure is logged as a `warn` `result_record.failed` event with reason `local_io`, the
record's file name as `path`, and the profile. The DSM runner uses it to record deferred and skipped counts for every run.

### Partial runs, deferrals and skips

A check that used to fail the whole run now sets aside only the path it concerns, on both sides. A
set-aside path is never uploaded and never deleted, nothing is deleted on its account (its ancestors
and every other spelling of its name are protected too), and the rest of the run proceeds. Two
vocabularies result, and both are always named, never silent.

`result.outcome` is the run's verdict in one word: `complete`, `partial` or `failed`. The process
exits `3` and the outcome is `partial` only when `result.deferred` holds at least one **transient**
reason; the log then carries `run.partial` in place of `run.completed`. `plan` follows the same
rule: it exits `3` and names a file it could not fingerprint in `plan.skipped` (tag `deferred`) and in
an `entry.deferred` record. Failure (`1`) and cancellation (`130`) keep their own codes. Lasting items
are reported, logged and warned about, but exit `0` with `outcome: "complete"`.

`result.deferred[]` is `{path, reason, detail}` per path left for a later run (a deletion withheld because of a deferred partner carries that partner's reason). `plan` exits `0` when every deferral is lasting. The SDK `DeferredReason` has the same seventeen tokens and `is_lasting()`, which asks the engine rather than keeping its own list.

**Lasting means exit `0`.** A condition only a person can clear (a name the NAS or Synology Drive refuses,
a permission, a file type, a spelling to rename) is *lasting*: the run completes, `outcome` is
`complete`, and the path is named with its reason in `deferred` or `skipped`, logged as a warning, and
shown by the DSM dashboard as amber "synced with warnings" rather than green. Making such a run
`partial` would only make it re-run forever under a realtime trigger and bury the warning. A condition
that clears by itself (a file still changing, a lock, a checksum the NAS could not compute) is
*transient*: the run is `partial` and exits `3`.

| `reason` | Meaning and what to do | Lasting |
| --- | --- | --- |
| `source-changed` | The local file changed while it was hashed or sent. It is never sent torn: the transfer is aborted and the destination left as it was. Re-run once the writer is done. | no |
| `source-vanished` | Deleted locally during the run. Re-run; the deletion is then planned normally. | no |
| `source-unreadable` | Locked or otherwise briefly unreadable (a sharing violation, a transient I/O error). Release the lock and re-run. A permission refusal is `local-permission-denied` instead. | no |
| `remote-digest-unavailable` | The NAS could not compute the checksum of this one file. Only per-file DSM or HTTP outcomes defer; transport, session, permission and busy errors still fail the run once, with that cause. | no |
| `remote-changed` | The NAS entry changed after planning, an upload destination had appeared, or a NAS folder that the parent listing showed was deleted (DSM `408`) before the walk reached it. Left as found, never overwritten; deletions near it are withheld. | no |
| `server-copy-failed` | A NAS-side copy ended with an error **and left an entry at the destination**. The file is not uploaded over it in this run; the next run replaces that entry with an upload. A copy that never started, or that failed leaving the destination empty, does not defer: the file is uploaded in the same run (counted in `recovered.server_copy_fallbacks`), and a refused fallback upload counts toward the refusal breaker. | no |
| `delete-failed` | The NAS failed the deletion for a reason other than permission (for example code 900); it is retried next run. | no |
| `unrepresentable-name` | A NAS name this host's filesystem cannot hold (a trailing dot or space, a reserved device name, characters NTFS refuses). Never deleted on that account. | yes |
| `unsupported-local-entry` | Not a regular file or directory the sync carries, including a Windows file whose open fails with error 1920 or 1921. | yes |
| `remote-unreadable` | The NAS does not let this account read the file or list the folder (for example DSM code 105 or 407), so it is never compared or deleted until its permissions change. Local content beneath a NAS folder this account cannot list is reported with this reason and never uploaded. Exit `0` with a warning. | yes |
| `listing-incomplete` | The NAS folder listed fewer entries than it counted on two stable reads, typically Advanced Permission hiding items, or its listing changed on both reads (a folder that keeps changing while it is walked). Deletions among its direct children, the folder itself and its ancestors are withheld; other folders are unaffected. | yes |
| `remote-refused` | DSM refused this one path: its name (code 418, 414, 1100, 1101), its size for the destination filesystem (1804), or this account's permissions (105 once the session is proven alive, 407). The detail reads `NAS refused <api.method> of "<path>" with code N: ...`. A refused folder also withholds its own subtree; its siblings carry on. Rename it or change the permission. If three or more refusals share one class and are more than half of what the run considered, the run **fails** instead, naming the class and the paths (see the breakers below). | yes |
| `remote-skipped` | A NAS entry the walk will not carry: a name this tool cannot address (a control character, a backslash), a link out of the destination, a folder already walked, a folder this account may not list (`remote-folder-unlistable`), or a deletion or rename that is withheld because a comma in its path could make DSM address a different, existing entry (see below). Never deleted, overwritten or descended, and its folder and ancestors are kept. Rename or remove it on the NAS. | yes |
| `unsupported-entry` | A local name, path or entry kind Synology Drive cannot hold: a refused name (leading `~`, a control character, one of `* : ? " < >` or a pipe, a trailing dot or space, a reserved device name), a path over 247 characters once the destination prefix is prepended, a name over 255 bytes, a non-UTF-8 name, a FIFO, socket or device, or a modification time before 1970. In a `plan` it appears in `plan.skipped` with the tag `deferred` and a detail starting `unsupported-entry:`. Never uploaded, and the NAS copy is never deleted. Rename or exclude it. | yes |
| `local-permission-denied` | This account may not read the local file or list the folder (permission denied). A folder that cannot be listed is withheld whole: nothing beneath it is deleted on the NAS. Change the permission. | yes |
| `delete-not-permitted` | DSM refused to delete the entry for permission (105 once the session is proven alive, or 407). The entry stays until the folder's rights change. Any other refused deletion (for example code 900) is `delete-failed`. | yes |
| `case-rename-pending` | A case-only rename on the NAS was not made or did not finish: File Station refused it, the DSM has no `Rename` v2, the old spelling holds entries a rename must not move (excluded, DSM-managed, mounted or set-aside ones, or anything deferred in this run), or the NAS still holds the old spelling beside the new one. Nothing is deleted on its account and the content keeps syncing under the NAS spelling. A leftover second spelling is never touched and is always reported. Rename or remove it in File Station. | yes |
| `file-keeps-changing` | The path changed while each of the last three runs worked (`source-changed`, `source-vanished` or `remote-changed` three runs in a row): an Office lock file, an open mailbox or database, a log. It is still tried on every run and named, with `file_keeps_changing path=<path> runs=<n>` and the last cause in its detail, but no longer makes the run `partial`, so a realtime routine stops re-running for it. The name clears the first run it syncs. Counted in a small record beside the profile's index (`<profile>.redb.unsettled` in the `--pair-index` directory); without `--pair-index` such a path stays `source-changed`. A record that cannot be read or written is `pair-index-unsettled-unusable`. Exclude it if it should never sync. | yes |
| `source-stays-unreadable` | `source-unreadable` for the same path in three consecutive runs: a file locked for good, or one whose reads keep failing. Tried on every run and named, with `keeps_failing path=<path> runs=<n> cause=source-unreadable` and the last error in its detail; cleared the first run it is read. Counted as `file-keeps-changing` is. | yes |
| `remote-digest-keeps-failing` | `remote-digest-unavailable` for the same path in three consecutive runs: the NAS keeps failing to checksum it. Compared again on every run and named (`keeps_failing ...`); cleared the first run it can be compared. | yes |
| `delete-keeps-failing` | `delete-failed` (a DSM code other than permission) for the same path in three consecutive runs. Tried on every run and named (`keeps_failing ...`); cleared the first run the deletion takes. | yes |
| `deposit-not-atomic-unavailable` | Atomic deposit is on (the default) and this DSM offers no `SYNO.FileStation.Rename`, which publishing a verified copy needs. Nothing of the run was written: no upload, server copy, folder, deletion or rename. Every planned path is named until the DSM offers Rename or the profile sets `deposit = "direct"`. See [Crash-atomic deposit](deposit.md). | yes |

`result.skipped` is a count and `plan.skipped[]` is `{path, reason, detail}` for paths the plan
declines to carry for a lasting reason. The scan no longer aborts on them:

| `reason` | Meaning |
| --- | --- |
| `windows-attributes` | A Windows SYSTEM or TEMPORARY entry the default exclusions did not cover. |
| `link-or-reparse-point` | A symlink, junction or volume mount point. Reparse points that hold their own data (deduplicated files, hydrated or pinned cloud files) are ordinary files and are carried. |
| `dehydrated-placeholder` | A cloud or HSM placeholder (`RECALL_ON_DATA_ACCESS`, `RECALL_ON_OPEN` or `OFFLINE`). Reading it would start a download, so it is not read; hydrate it to sync it. |
| `local-case-collision` | Two local names differ only by case or Unicode normalisation; both are named and neither is sent. |
| `remote-case-collision` | The destination already holds two such spellings; both are named and nothing is deleted. |
| `case-rename-needs-delete` | A case-only rename, which needs `--delete`. Under `--delete` it is one File Station `Rename` (listed in `plan.actions.renames`, counted in `summary.renames` and `result.renamed`, executed last and deepest first); it uploads and deletes nothing. Without `--delete` the old spelling is kept. See `case-rename-pending` when a rename cannot be made. |
| `type-conflict` | A local file where the NAS holds a folder (or the reverse), or a local entry at a NAS mount point, that this run may not replace: no `--delete`, or the NAS folder holds an excluded, DSM-managed or mounted entry. Both sides are left as they are. Not a run failure. |
| `remote-link` | A local entry where the NAS holds a link to somewhere else (`mount_point_type` `link`, or a real path that is not the folder's own). Nothing is written, deleted or descended at or beneath it, so local content there is not backed up until the link is replaced by a folder. |
| `protected-descendant` | A NAS-only folder a mirror would delete, kept because it holds an excluded or DSM-managed entry, named once at the topmost such folder. Remove that entry in File Station to let the folder go. |
| `deferred` | A deferral named in the plan; `detail` reads `<reason>: <cause>`. Unlike the other tags it is transient and, in a `plan`, makes the exit code `3`. A deletion withheld on a deferred path's account carries that path's reason. |

A skipped path's remote copies are protected, not deleted. Skips appear as `SKIPPED` lines in human
plan output and as one `entry.skipped` warning each.

The remaining fields say what the run recovered from, so nothing is silent:

- `mtime_not_kept` counts destinations whose modification time the NAS did not keep (see
  [how modification times are compared](diagnostics-and-batch.md#how-modification-times-are-compared)).
  Their content was verified; a `metadata` comparison reports them changed next run. A warning only.
- `incomplete_listing_folders` names each folder behind `incomplete_listings` (`.` is the destination
  root); each is also logged as an `entry.skipped` warning with reason `remote_response_invalid`.
- `recovered` counts `retries`, `reauthentications`, `reauthentication_failures`,
  `keepalive_failures`, `server_tasks_not_stopped` and `server_copy_fallbacks`. Human output prints a
  `Recovered:` line when any is non-zero.
- `request_floor` counts what the run's request-saving shortcuts did, so a shortcut that did not
  engage is visible rather than a quiet absence of requests: `getinfo_batches` (one `getinfo`
  naming several paths) and `getinfo_requests_saved` (the single ones it replaced),
  `getinfo_batch_fallbacks` (DSM did not answer the multi-path form, so the serial form ran; also
  logged as `getinfo.batch_fallback`), `ancestor_cache_hits`, `session_touches_skipped`,
  `list_waves_parallel` and `list_folders_parallel` (folders listed several at once),
  `md5_lanes` with `md5_lanes_widened` and `md5_lanes_narrowed`, and `dns_lookups`, `dns_reused`
  and `dns_pins_dropped` (a failed connect ended the reuse of a looked-up name; also logged as
  `dns.pin_dropped`). Nothing here is a fault and healthy runs are non-zero, which is why it is not
  part of `recovered` or the human `Recovered:` line. A run that found nothing to do prints
  `{"changed":false}` but its `--result-record` line carries the same object as `request_floor`.

The `reason` on `entry.deferred` and `entry.skipped` is the closed event vocabulary, not the result
token. Deferrals map as follows: `source-changed`, `source-vanished` and `file-keeps-changing` to
`changed_during_run`,
`source-unreadable`, `source-stays-unreadable` and `local-permission-denied` to `local_io`, `unsupported-local-entry`,
`unsupported-entry` and `unrepresentable-name` to `local_entry_unsupported`,
`remote-digest-unavailable`, `remote-digest-keeps-failing`, `remote-unreadable`, `delete-failed`,
`delete-keeps-failing` and `case-rename-pending` to `dsm_api_error`, `remote-refused`, `remote-skipped` and `delete-not-permitted` to
`remote_path_refused`, `remote-changed` to `remote_changed`, `listing-incomplete` to
`remote_response_invalid`, `server-copy-failed` to `server_copy_failed`, and
`deposit-not-atomic-unavailable` to `deposit_not_atomic_unavailable`. Skips map to
`local_entry_unsupported` (attributes, links, placeholders), `changed_during_run` (`deferred`) or
`protected_conflict` (collisions, the case rename, `type-conflict`, `remote-link` and
`protected-descendant`). The NDJSON plan stream carries no `skipped` records; read them from the JSON plan or
the log.

Two breakers turn a share-wide condition into one named failure instead of a wall of per-path warnings:

- **Refusals.** Refusals are grouped by **class**, not by DSM code: `permission`, `name`, `size`,
  `clash`, `folder-limit` and `create-failed` (a folder-create `1100` is classed by its inner code).
  When at least three refusals share one class and are more than half of what the run considered, the
  run fails once with a message starting `remote-refused-share-wide: <class>:` that tallies DSM's
  answers (`<operation>:<code> xN`), says how many planned writes were not attempted, and names at most
  ten paths and then "and N more". What the run considered is every planned folder create, server copy
  and upload plus the files already in sync (a refused server-copy fallback counts). Residual: on a
  large share that is already in sync, a new share-wide refusal can therefore read amber, with every
  path named, rather than red; a small first run that is mostly refused still fails. The breaker
  settles each write once and is checked after every settlement, after the folder phase (so it can
  trip before any upload) and before mirror deletions; writes beneath a refused folder are counted
  neither way. With `--jobs` above 1 the verdict is taken by the worker that receives the deciding
  refusal, before any worker starts another upload: at most one request per other worker is already in
  flight, and the rest of the queue is counted as not attempted. It never runs in `plan`. Every
  refused path stays in `result.deferred` as `remote-refused`. A `105` counts only once the session is proven alive.
- **Link boundaries.** Right after the remote walk (and again after the reconciliation walk), when at
  least three **folders**, or at least three **files**, look like links and they are more than half of
  that kind which the guard actually checked, the run fails with a message starting
  `remote-real-path-unusable:`. That pattern means DSM's `real_path` answers do not have the shape the
  link guard compares, not that the share is made of links; nothing is uploaded or deleted. If the
  links are real, exclude them by name. Where DSM reports no real path, the guard could not run: see
  `link_guard_unchecked` below.
- **Unlistable folders.** A NAS folder this account may not list (`105` on a live session, or `407`)
  is its own lasting `remote-skipped` warning (`remote-folder-unlistable`) and the rest of the share
  syncs, exit `0`. When at least three such folders are more than half of the folders found, the run
  fails by name instead: the account's rights on the share are the likely problem.

A **scope** (`--scope`, a profile scope, a `resync` scope) whose path is a NAS link, or lies beneath
one, is refused before anything is listed or planned: exit `1`, event reason `remote_path_refused`,
with a message that names the link and says a scoped run never writes or deletes through one ("run
without --scope, or replace the link with a folder"). A real path that differs from its listing only
in letter case counts as a link. A link *below* the scope is skipped and named as `remote-link`, as in
an unscoped run.

`link_guard_unchecked` is the number of NAS folders (and scope-chain elements) that DSM listed without
a real path, so the link guard could not check for symbolic links inside them; a link there is walked
like a folder. It is in every sync result, in the plan object and in the NDJSON plan summary record
(0 for a file scope or no scope), is printed as a `Warning:` line and on stderr (hidden only by
`--quiet`), is emitted as the `remote_scan.link_guard_unchecked` warning event, and is shown by the DSM
dashboard as the `link_guard_unchecked` warning. It is lasting: the exit code does not change.

A deletion or rename of a NAS path whose text **before the first comma** is itself an existing entry
is withheld (`remote-skipped`, naming that entry), and
so are the folders above it. File Station's path arguments are JSON arrays, and it is not yet known
whether DSM splits an element on commas; deleting `/team/a,b` must not be able to delete `/team/a`.
A server copy or a move of such a path (its source, or the name a two-step move passes through)
falls back to an upload, the move named `comma-ambiguous`. See the NAS question in
[production acceptance](production-acceptance.md#questions-only-a-real-nas-can-answer).

When a remote checksum fails with the same cause for three files in a row (or three before any
succeeds; DSM `408` and `105` do not count), the run fails once instead of deferring every file: "N
remote checksums failed with the same cause, so the NAS rather than these files is the likely
problem: <cause>; files: a, b, c", with the cause's own event reason. A fatal digest error names the
remote file as a `(file "<remote path>")` suffix.

Post-run reconciliation excuses anything related to a deferred path and an mtime-only difference on
a file this run wrote. It names, as `changed_during_run` and as transient deferrals, only what the
run's first scan proves changed while the run worked: a path the first walk did not hold (a file moved
in keeps an old modification time), one whose local facts moved, one deleted locally, and a NAS entry
that appeared, vanished or changed where the run did not write it. Everything else fails the run as
`reconciliation_pending`, naming the first five operations with their action, path and cause; the
first path is the failure's `path`.

NDJSON uses a streaming contract rather than splitting the JSON object mechanically. Records are
ordered as follows:

1. one `sdsync.plan.v1` record with `kind: "summary"`;
2. zero or more `sdsync.plan-action.v1` records in execution order—`delete-conflict`,
   `create-directory`, `move-remote-content` (the fields of a plan's `moves` action),
   `copy-remote-content`, `upload`, `delete`, then `rename` (a case-only File Station
   rename, carried last, with `relative`, `from_remote_path`, `to_remote_path` and `entry_kind`);
3. for `sync` only, one `sdsync.output.v1` record with `kind: "completion"`.

```ndjson
{"schema":"sdsync.plan.v1","kind":"summary","uploads":1,"upload_bytes":5242880,"server_copy_fallback_bytes":4096,"server_copies":1,"moves":0,"move_fallbacks":0,"directories":1,"deletions":0,"renames":0,"unchanged_files":41,"protected_entries":0,"changes":true,"link_guard_unchecked":0}
{"schema":"sdsync.plan-action.v1","action":"create-directory","relative":"releases","remote_path":"/team/export/releases","reason":"missing-remote"}
{"schema":"sdsync.plan-action.v1","action":"copy-remote-content","from_relative":"old/report.bin","from_remote_path":"/team/export/old/report.bin","to_relative":"new/report.bin","to_remote_path":"/team/export/new/report.bin","expected_size":4096,"expected_mtime_seconds":1785769200,"content_md5":"d41d8cd98f00b204e9800998ecf8427e","source_snapshot_guard":{"entry_kind":"file","size":4096,"mtime_seconds":1785769200,"content_md5":"d41d8cd98f00b204e9800998ecf8427e","require_mtime":true},"verified_upload_fallback":"only-before-copy-task-start"}
{"schema":"sdsync.plan-action.v1","action":"upload","relative":"release.bin","remote_path":"/team/export/release.bin","bytes":5242880,"mtime_ms":1785769200000,"reason":"content-differs"}
{"schema":"sdsync.output.v1","kind":"completion","result":{"changed":true,"uploaded":1,"server_copied":1,"upload_bytes":5242880,"directories_created":1,"deleted":0,"renamed":0,"moved":0,"moved_by_tier":{"rename-identity":0,"copy-then-delete":0,"content":0},"moves_declined":{"local-twin-present":0,"archived-remote-only":0,"fresh-copy":0,"remote-changed-since-verified":0,"no-rename-evidence":0},"move_fallbacks":0,"move_sources_kept":[],"deletes_skipped":0,"kept_deletes_uploaded":0,"changed_during_run":0,"failed":false,"outcome":"complete","deferred":[],"link_guard_unchecked":0,"mtime_not_kept":0,"skipped":0,"incomplete_listings":0,"incomplete_listing_folders":[],"recovered":{"retries":0,"reauthentications":0,"reauthentication_failures":0,"keepalive_failures":0,"server_tasks_not_stopped":0,"server_copy_fallbacks":0},"request_floor":{"session_touches_skipped":2,"getinfo_batches":1,"getinfo_requests_saved":3,"getinfo_batch_fallbacks":0,"ancestor_cache_hits":1,"list_waves_parallel":1,"list_folders_parallel":4,"md5_lanes":4,"md5_lanes_widened":0,"md5_lanes_narrowed":0,"dns_lookups":1,"dns_reused":2,"dns_pins_dropped":0},"elapsed_ms":8421}}
```

A plan-only NDJSON stream ends after its last action. An unchanged sync emits the summary followed
by `{"schema":"sdsync.output.v1","kind":"completion","changed":false}`. Guarded delete records
include their exact `snapshot_guard`; a post-delete also includes nullable `destination_guard`.
The linked JSON Schema defines every single-profile plan/action/result variant strictly.

`content_md5` remains the compatibility-stable digest field in existing `sdsync.*.v1` documents.
Internally, comparison uses the MD5 and the safety guards that authorise a deletion or a server-side
copy require MD5, IEEE CRC32, and SHA-256 together; the
additional proof is deliberately not added to the strict v1 JSON shape because old consumers may
reject unknown properties. A future negotiated schema version can expose those fields without
silently breaking v1 parsers.

Plan results intentionally contain relative local paths and File Station logical remote paths so
automation can review exact work. Treat stdout as path-sensitive operational data even though it
never contains file contents or authentication secrets.

JSON logs are not command output: `--log-format json` never changes stdout, and `--output json`
never changes the log sinks. This makes combinations such as human results plus JSON file logs, or
NDJSON results plus human diagnostics, explicit and predictable.

### Diagnostic and batch records

A single local source diagnostic uses `sdsync.source-doctor.v1`. A source-diagnostic batch uses
`sdsync.source-doctor-job.v1` records and an `sdsync.source-doctor-batch.v1` summary. A single
target diagnostic uses `sdsync.doctor.v1`. It includes `level`, overall `status`, pass/warn/fail/skip
counts, total `elapsed_ms`, a `build` identity, and sixteen fixed `sections`; every section has an
ID, label, execution `step`, status, bounded detail, `elapsed_ms`, `timing_scope`, the `calls` it
made, and a `remediation` hint when it failed. Shared routing/discovery timing is explicitly marked
`shared_connection`, a section that reached its verdict without contacting the server is marked
`local_only` rather than reporting a bare zero, and a section that summarises other sections'
requests is marked `derived`.

The same document also carries `capabilities` (what DSM advertises, folded into the three tiers the
report prints, plus the requirement matrix), `session_channels` (one record per ablation variant:
the channels it presented, the outcome, the DSM code, the latency, and whether the variant `ran` at
all with a compile-time `skipped_reason` when it did not), `session_concurrency` (the
fan-out counts and whether the sequential follow-up survived), `capability_diagnosis` (the
per-capability verdicts, the File Station host identity, and whether the host name changed mid-run),
and `path_resolution` (the destination walked one component at a time). No session identifier,
cookie value, or token value is representable in any of them.

The same document carries a `transport` object: `probe_method` (always `tcp-connect`, so "ping" is
never read as ICMP), `reachability` with the DNS, TCP, and HTTP phase timings, `intermediary` with
the proxy fingerprint and the QuickConnect relay/direct classification, and `cookies` with the
run-wide cookie ledger. Cookie values appear nowhere in it: a cookie is identified by name, by a
salted per-process digest of its value, and by which attributes were present.

Standard and Extensive include bounded `remote_inventory` evidence after authentication. Without a
resolved remote, scope `visible_shared_folders` reports at most five File Station-visible
shared-folder roots and never selects or descends into one. With a CLI or profile remote, scope
`direct_children` reports at most five non-recursive folder/file entries beneath that exact root.
For `visible_shared_folders`, a File Station-reported root is retained even when child listing is
disabled; discovery alone does not assert browse, read, or write permission.
Both scopes contain the reported total, sample count/limit, truncation state/count/reason, and a
five-second page/depth/deadline budget. A successful zero-item result remains explicit as
`sample_count: 0` and `sample: []`. Entry text is bounded and carries its own truncation flags. File
payloads, remote content digests, ACL documents, absolute local volume paths, credentials, cookies,
tokens, session identifiers, and unbounded server detail are excluded.

This path-bearing Doctor evidence is not added to the generic `sdsync.log.v1` stream. When Doctor
runs through the DSM package manager, that package writes a separate local/private history record
with the same maximum-five structure for troubleshooting; the core CLI does not generally create
this extra history. DSM Activity/Logs reads the private on-NAS evidence, and the package never
forwards it through the remote log sink. Configuring a remote collector therefore does not disclose
the discovered logical names or relative paths.

The `write_test` member distinguishes `not-requested`, `preflighted`, `success`, and `failed` and
retains the disposable-probe report, full MD5/CRC32/SHA-256 proof, cleanup state, and any leftover
probe path. Target-diagnostic batches use `sdsync.doctor-job.v1` and
`sdsync.doctor-batch.v1`. A target job marked `partial` may have mutated before its probe failed;
the report must be inspected even when cleanup appears complete. Completed/skipped Doctor evidence
is emitted before an operational failure returns nonzero; configuration rejection can happen before
a section document exists.

Multi-profile plan and sync use one `sdsync.batch-job.v1` result per selected profile and one
`sdsync.batch.v1` summary. JSON nests the ordered job objects under the summary. NDJSON writes the
ordered job objects first and the summary last. A job may be `preflighted`, `success`, `partial`,
`failed`, or `not-run`; aggregate status is `success`, `partial`, or `failed`.

Each sync job keeps `preflight_plan` (the first non-mutating plan) separate from `execution_plan`
(the fresh plan produced when that job reaches execution). `mutation_authorized` is true only when
a non-empty execution plan passed its aggregate deletion reservation and remote operations were
allowed to start. A `failed` job did not cross that boundary; a `partial` job did and therefore may
have changed the target. A converged successful job can legitimately report
`mutation_authorized: false`.

The aggregate exposes `max_total_delete`, the accepted initial `preflight_deletions`, and the
`execution_reserved_deletions` accumulated from fresh plans. The two counts are intentionally
distinct and may be `null` before or outside their phase. Its
`all_targets_preflighted_before_mutation` value is calculated from observed per-job evidence and is
false after a failed or interrupted preflight. Individual plans retain their own deletion counts.

Batch output is emitted before a nonzero result is returned for a preflight or execution failure.
An initial aggregate-cap breach and a fresh-plan cap breach both return operational exit `1`. The
initial breach authorizes no selected mutation; a fresh breach authorizes no mutation for the
blocked job but does not roll back earlier successes. If a mutating job otherwise fails, earlier
successful jobs remain committed; a sync batch still runs the remaining targets unless it was
cancelled or the aggregate deletion cap refused a reservation, and those later jobs are `not-run`. Preserve both stdout and stderr,
and treat nested paths and error strings as path-sensitive operational data. Use an explicit common
`--output json` or `--output ndjson` when selected profiles otherwise resolve different output
defaults.

## Progress

Progress is enabled only for human command output and when `--quiet` is absent:

- `--progress auto` (default) renders a single updating line only when stderr is a terminal and
  logs are human-readable;
- `--progress always` renders progress even when stderr is redirected;
- `--progress never` disables progress.

With `--output human --log-format json --progress always`, progress is emitted as
`sdsync.progress.v1` NDJSON on stderr so the diagnostic stream stays entirely structured. `auto`
remains suppressed with JSON logs.

Machine result modes (`--output json` and `--output ndjson`) suppress progress even if `always` is
configured. This guarantees that automation receives deterministic output. Structured logs remain
available for unattended status reporting.

The tracker is safe for parallel uploads and reports aggregate files, logical bytes, bytes sent on
the wire, throughput, active operations, and ETA. On an upload retry, the current file's logical
position resets before the new attempt so overall completion never exceeds the plan. Wire bytes
remain cumulative across attempts and are used for throughput. Per-operation records contain only
a numeric ID, operation kind, attempt, and byte counters—never a local or remote path.

The library also defines `sdsync.progress.v1` NDJSON records for callers that route progress to a
dedicated stream. The CLI deliberately does not mix those records into stdout or a JSON log stream.

## Remote HTTPS logging

Remote logging sends each `sdsync.log.v1` event as one HTTPS request:

```http
POST /v1/sdsync/events HTTP/1.1
Content-Type: application/json
Authorization: Bearer <token>

{"schema":"sdsync.log.v1", ...}
```

Any 2xx response accepts the event. Other statuses are rejected deliveries. The configured URL
must:

- use `https`;
- contain a host;
- contain no username or password;
- contain no query string or fragment.

Redirect following is disabled. This pins the event and bearer header to the exact configured
endpoint rather than forwarding them to another origin. Configure the collector's final URL and a
certificate trusted by the host running `synology-drive-sync`.

Bearer tokens are loaded at startup from `--remote-log-token-file FILE` or the environment variable
named by `--remote-log-token-env NAME`. A profile that sets both `remote-log-token-file` and
`remote-log-token-env` is rejected; on the command line or through `SDSYNC_REMOTE_LOG_TOKEN_FILE` /
`SDSYNC_REMOTE_LOG_TOKEN_ENV`, the file source silently takes precedence when both are given. The
token is limited to 16 KiB, must be visible ASCII without quotes, has trailing CR/LF removed, and is
held in zeroizing memory.
The token is never accepted directly as a command-line or TOML value. Provision token files with
service-account-only permissions.

### Backpressure and failure policy

The remote sender has a bounded 1,024-event queue and never makes upload workers perform the HTTPS
request themselves.

In `best-effort` mode:

- a full queue drops the new remote event without stopping the sync;
- transport failures and rejected responses are counted;
- if the delivery worker exits (normally, on a shutdown command, or by a panic), every event it had
  accepted but not finished, including the one it died sending and everything still queued, is added to
  `remote_events_dropped`, so the counter is exact rather than missing the events the worker discarded;
- local stderr/file logging continues;
- shutdown reports drop/failure counters but remote delivery does not determine command success.

In `required` mode:

- a full queue is an observability error;
- the first transport failure or rejection is surfaced on a subsequent event, flush, or shutdown;
- a missing `--remote-log-url` is a configuration error;
- inability to satisfy the remote logging contract can fail the command.

Each connect and request is bounded to 10 seconds. Normal explicit shutdown stops accepting remote
events, places a barrier after already queued events, and waits up to 5 seconds for delivery and
worker termination. If the deadline expires, shutdown returns a timeout and detaches the unfinished
worker rather than blocking indefinitely. Ordinary object destruction is also non-blocking; callers
that need a delivery result must use explicit shutdown.

### Minimal collector example

The following standard-library Python receiver validates a bearer token and the schema tag. It
listens on loopback HTTP; terminate TLS in a real reverse proxy in front of it. It intentionally
does not log request headers.

```python
import json
import os
import secrets
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

EXPECTED = os.environ["COLLECTOR_TOKEN"].encode("ascii")
MAX_EVENT_BYTES = 64 * 1024


class Handler(BaseHTTPRequestHandler):
    def log_message(self, _format, *_args):
        pass

    def reply(self, status):
        self.send_response(status)
        self.end_headers()

    def do_POST(self):
        if self.path != "/v1/sdsync/events":
            return self.reply(404)

        supplied = self.headers.get("Authorization", "").encode("ascii", "ignore")
        if not secrets.compare_digest(supplied, b"Bearer " + EXPECTED):
            return self.reply(401)

        try:
            size = int(self.headers.get("Content-Length", ""))
        except ValueError:
            return self.reply(411)
        if size < 1 or size > MAX_EVENT_BYTES:
            return self.reply(413)

        try:
            event = json.loads(self.rfile.read(size))
        except (json.JSONDecodeError, UnicodeDecodeError):
            return self.reply(400)
        if not isinstance(event, dict) or event.get("schema") != "sdsync.log.v1":
            return self.reply(422)

        sys.stdout.write(json.dumps(event, separators=(",", ":")) + "\n")
        sys.stdout.flush()
        self.reply(204)


ThreadingHTTPServer(("127.0.0.1", 9080), Handler).serve_forever()
```

An illustrative Caddy front end is:

```caddyfile
logs.example.com {
    reverse_proxy 127.0.0.1:9080
}
```

Run the receiver with `COLLECTOR_TOKEN` supplied by the collector host's secret manager, then point
the client at `https://logs.example.com/v1/sdsync/events`. Do not put the token in the URL, Caddyfile,
process arguments, or access logs.

## Privacy and redaction guarantees

Generic logging is redacted by construction rather than by searching arbitrary strings after
formatting:

- event codes are a closed enum;
- event metadata is numeric only;
- progress uses numeric operation IDs and counters;
- no generic `sdsync.log.v1` or progress record accepts usernames, URLs, headers, bearer
  tokens, passwords, OTP codes, TOTP seeds, free-form messages, or arbitrary key/value fields;
- the one path a log record can carry is the opt-in `path` member of a failure, skip or deferral
  record: the entry's path relative to the profile source, sanitised and bounded as described
  under [Logs](#logs). It names a file the operator synchronises, never a credential, and is never
  set on authentication or connection records;
- remote transport errors are reduced to fixed categories and never include response bodies;
- endpoint validation errors and token errors do not echo the offending value;
- redirects are disabled so a bearer header cannot be forwarded by the client.

Generic logs still disclose operational metadata: timestamps, event types, counts, byte volumes,
durations, throughput, retry attempts, and numeric operation IDs. Treat them according to that
metadata's sensitivity. This redaction-by-construction guarantee applies to the generic log and
progress schemas, not all command output or the explicitly local/private Doctor history described
above. That history discloses at most five bounded logical names/relative paths and never an
absolute local volume path; protect access to the package's Activity/Logs accordingly. Plan/sync
output deliberately identifies relative and remote paths; the effective configuration view likewise
contains non-secret connection and path settings. None of these machine-output contracts includes
password, OTP, TOTP-seed, bearer-token, session, or file-content fields. Operating-system errors,
reverse-proxy access logs, crash dumps, and third-party collector software are outside the
observability boundary. In particular, configure every proxy and collector to redact or omit the
`Authorization` header.
