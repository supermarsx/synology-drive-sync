# ABI surface

`include/sdsync.h` is the source of truth for the C ABI. Include it rather than copying declarations
into an application. The header supplies visibility/calling-convention macros for C and C++, an
`extern "C"` guard, ABI/status constants, opaque handle declarations, callback types, and the
size-versioned callback table.

## Exported functions

| Function | Purpose and ownership |
| --- | --- |
| `sdsync_abi_version_v1()` | Return numeric ABI major `1`; it cannot fail or allocate. |
| `sdsync_build_version_v1(data, length)` | Borrow the non-NUL-terminated calendar build-version bytes until the library unloads. |
| `sdsync_cancellation_new_v1(out)` | Allocate one cancellation handle. |
| `sdsync_cancellation_cancel_v1(handle)` | Signal cooperative cancellation; repeated calls and calls from another thread are allowed. |
| `sdsync_cancellation_free_v1(handle)` | Free once after all runs using the handle return; `NULL` is accepted. |
| `sdsync_run_v1(request, length, callbacks, cancellation, out_result)` | Run one complete blocking plan/apply operation and return both a status and an owned JSON result. |
| `sdsync_result_bytes_v1(result, data, length)` | Borrow immutable, non-NUL-terminated JSON bytes until the result is freed. |
| `sdsync_result_free_v1(result)` | Free one result exactly once; `NULL` is accepted. |

Except when `out_result` itself is `NULL`, `sdsync_run_v1` writes an owned result handle on every
return, including request validation and callback failures. Read that result for the structured
diagnostic and free it even when the numeric status is non-zero.

## Request document

The request is valid UTF-8 JSON, at most 16 MiB, with no unknown top-level or deletion fields. The
following fields are accepted:

| Field | Type | Required/default | Meaning |
| --- | --- | --- | --- |
| `schema` | string | required; exactly `sdsync.request.v1` | Input contract version. |
| `endpoint` | string | required | DSM base URL; HTTPS is required unless `allow_http` is true. |
| `username` | string | required | Non-empty DSM account name with no control characters. |
| `source` | string | required | Non-empty local source path. |
| `remote` | string | required | Logical File Station remote root. |
| `allow_http` | boolean | `false` | Permit plain HTTP for an explicitly trusted test/LAN endpoint. |
| `danger_accept_invalid_certificates` | boolean | `false` | Disable certificate validation. |
| `ca_certificate` | string or null | none | Path to an additional PEM CA certificate. |
| `connect_timeout_seconds` | unsigned integer or null | `15` | Positive connection timeout. |
| `request_timeout_seconds` | unsigned integer or null | `7200` | Positive request timeout. For an upload it is the no-progress window (at most 300 s) and the wait for DSM's answer after the last byte (plus an allowance, at most 1024 s, for the bytes the connection was still carrying); a transfer that keeps moving is not cut by it, but one attempt may not average below 16 KiB/s. It also bounds one background operation. |
| `retries` | unsigned integer or null | `2` | Retries after the first request, from `0` through `5`. |
| `max_upload_rate` | unsigned integer or null | unlimited | Shared positive upload limit in bytes per second. |
| `exclusions` | string array | `[]` | Gitignore-style exclusion patterns; they match Unicode-normalised (NFC) on every source, fold case when the source filesystem does, and protect matching NAS entries (under either spelling of a renamed or normalisation-paired folder) from deletion. |
| `comparison` | string or null | `content` | `content`, `metadata`, or `size-only`. |
| `deletion` | object or null | disabled | Explicit bounded mirror-deletion policy. |
| `jobs` | unsigned integer or null | `2` | Concurrent mutation-worker count, from `1` through `16`. |
| `deposit` | string or null | `atomic` | `atomic`: each file is uploaded to a temporary name, verified, and renamed into place, journalled so the next run settles whatever an interrupted one left (see [Crash-atomic deposit](../deposit.md)); a DSM without File Station Rename gets nothing written. `direct`: straight to the final name, named `deposit-not-atomic` in the outcome. |
| `deposit_journal` | string or null | per-user state directory | Private directory for the atomic deposit's journal. If it cannot be used the run fails with `local_filesystem` and nothing is uploaded. |

When `deletion.enabled` is `true`, `deletion.max_delete` is required and must be positive.
`deletion.allow_empty_source` defaults to `false`. When deletion is disabled, neither a maximum nor
the empty-source override may be supplied.

```json
{
  "schema": "sdsync.request.v1",
  "endpoint": "https://files.example.com",
  "username": "mirror-bot",
  "source": "./export",
  "remote": "/TeamShare/Project",
  "exclusions": ["*.tmp", ".cache/"],
  "comparison": "content",
  "jobs": 2,
  "deletion": {
    "enabled": false
  }
}
```

## Callback table

Initialize `sdsync_callbacks_v1.struct_size` to `sizeof(sdsync_callbacks_v1)`, set `reserved` to
zero, and set unused callbacks to `NULL`. The implementation rejects a table smaller than the v1
prefix or a non-zero reserved field.

| Callback | Input | Return values |
| --- | --- | --- |
| `secret` | secret kind plus a two-pass output buffer | `SDSYNC_CALLBACK_OK`, `_UNAVAILABLE`, or `_CANCELLED` |
| `plan` | borrowed `sdsync.plan.v1` JSON | `SDSYNC_PLAN_PREVIEW_ONLY`, `_APPLY`, or `_CANCEL` |
| `event` | borrowed `sdsync.event.v1` JSON | `SDSYNC_EVENT_CONTINUE` or `_CANCEL` |

The secret kinds are password, OTP-required, and OTP-rejected. On the first secret call, `buffer` is
`NULL` and `capacity` is zero; write the required UTF-8 byte length to `*written`. On the second,
copy exactly the first-pass queried byte length into `buffer` and write that same length to `*written`.
A secret must be between 1 byte and 64 KiB.

The plan payload is shaped as `{ "schema": "sdsync.plan.v1", "plan": ... }`. Event payloads use
`{ "schema": "sdsync.event.v1", "event": ... }`; their tagged event kinds cover phase start/end,
plan readiness, and completed mutations. All callback byte views are valid only during that callback.

## Status and result documents

Function statuses are deliberately coarse:

| Constant | Value | Meaning |
| --- | ---: | --- |
| `SDSYNC_STATUS_OK` | 0 | The run returned a normal outcome, including preview-only. |
| `SDSYNC_STATUS_INVALID_ARGUMENT` | 1 | A pointer, table, request document, or request value was invalid. |
| `SDSYNC_STATUS_CALLBACK_FAILED` | 2 | A callback returned an unknown/failing response. |
| `SDSYNC_STATUS_CANCELLED` | 3 | Cancellation was requested. |
| `SDSYNC_STATUS_OPERATION_FAILED` | 4 | Authentication, filesystem, network, remote, safety, or reconciliation failed. |
| `SDSYNC_STATUS_PANIC` | 255 | The ABI boundary caught an internal Rust panic. |

A successful result is:

```json
{
  "schema": "sdsync.ffi-result.v1",
  "ok": true,
  "outcome": {
    "plan": { "changes": [], "creates": 0, "copies": 0, "uploads": 0, "deletes": 0, "unchanged_files": 0, "protected_entries": 0, "upload_bytes": 0, "renames": 0, "moves": 0, "move_fallbacks": [], "moves_declined": {}, "skipped": [], "link_guard_unchecked": 0 },
    "applied": false,
    "reconciled": false,
    "execution": null,
    "deferred": [],
    "recovered": { "retries": 0, "reauthentications": 0, "reauthentication_failures": 0, "keepalive_failures": 0, "server_tasks_not_stopped": 0 },
    "request_floor": { "session_touches_skipped": 0, "getinfo_batches": 1, "getinfo_requests_saved": 2, "getinfo_batch_fallbacks": 0, "ancestor_cache_hits": 1, "list_waves_parallel": 0, "list_folders_parallel": 0, "md5_lanes": 4, "md5_lanes_widened": 0, "md5_lanes_narrowed": 0, "dns_lookups": 1, "dns_reused": 0, "dns_pins_dropped": 0 },
    "incomplete_listings": [],
    "link_guard_unchecked": 0
  }
}
```

The `outcome` object also carries `deferred` (each path left for a later run, with its kebab-case
reason and detail), `recovered` (the retries, re-authentications and other recoveries the run absorbed,
under the same key names as the command-line result), `request_floor` (counts of what the run's
request-saving shortcuts did: batched `getinfo`, skipped session touches, parallel listing waves, MD5
lanes and name lookups; see [the result fields](../observability.md#partial-runs-deferrals-and-skips))
and `incomplete_listings` (NAS folders DSM listed
short). When `execution` is not `null` it holds `deleted`, `created`, `copied`, `uploaded`,
`uploaded_bytes`, `mtime_not_kept`, `copy_fallbacks`, `deletes_skipped`, `kept_deletes_uploaded`,
`renamed`, `moved` (renames and moves carried on the NAS instead of uploaded), `move_fallbacks` (planned
moves uploaded instead) and `move_sources_kept` (sources a mirror run kept because their move fell
back). In `plan`, a move is a change with `operation` `move-remote-content`, `moves` counts them, and
`move_fallbacks` lists each new file uploaded instead (`relative`, `from_relative`, `cause`), and
`moves_declined` counts by cause the new files no NAS file was tied to (the FFI, like the SDK, keeps no
verified-pair index, so without deletion nothing is moved). The
`operation` vocabulary of plan changes and mutation events can grow: ignore one you do not know. `link_guard_unchecked` (in `outcome` and in `outcome.plan`) counts NAS folders DSM listed
without a real path, so the link guard could not check them for symbolic links; it is a lasting warning
and `0` means the guard ran everywhere. `plan.skipped` lists the paths the plan declines to carry. The reason names and which of
them are lasting are in [Partial runs, deferrals and skips](../observability.md#partial-runs-deferrals-and-skips).

A failure uses the same envelope with `ok: false` and an `error` object:

```json
{
  "schema": "sdsync.ffi-result.v1",
  "ok": false,
  "error": {
    "code": "invalid-argument",
    "message": "request schema must be exactly sdsync.request.v1"
  }
}
```

A run that fails after it already changed the NAS adds two optional members to `error`: `completed`
(the same counters as `execution`, for the work that did happen) and `deferred` (the paths it had
already left for a later run). They are absent when nothing had executed. Read them before retrying,
because the mutations they count are not rolled back.

Application error codes include `invalid-request`, `credential-unavailable`, `otp-required`,
`authentication`, `local-filesystem`, `network`, `remote`, `safety`, `cancelled`, `reconciliation`,
and `internal`. Treat unknown future strings as an extensible error category and use the message for
operator diagnostics, not control flow.
