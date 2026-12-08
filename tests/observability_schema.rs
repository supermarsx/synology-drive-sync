// The result documents below are long enough to exceed `json!`'s default recursion limit.
#![recursion_limit = "256"]

// The shared mock exposes one API surface for the whole suite; this binary drives only the
// slice it needs to reach every schema-governed emitter offline.
#[allow(dead_code)]
mod support;

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::UNIX_EPOCH;

use serde_json::{Value, json};
use support::file_station_mock::MockFileStation;
use support::{TestDir, copy_payload};

const SCHEMA_TEXT: &str = include_str!("../docs/observability.schema.json");
const DIGEST: &str = "d41d8cd98f00b204e9800998ecf8427e";

fn validate(root: &Value, schema: &Value, instance: &Value, path: &str) -> Result<(), String> {
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let pointer = reference
            .strip_prefix('#')
            .ok_or_else(|| format!("unsupported non-local reference {reference:?}"))?;
        let target = root
            .pointer(pointer)
            .ok_or_else(|| format!("schema reference {reference:?} does not resolve"))?;
        return validate(root, target, instance, path);
    }

    if let Some(branches) = schema.get("oneOf").and_then(Value::as_array) {
        let outcomes = branches
            .iter()
            .map(|branch| validate(root, branch, instance, path))
            .collect::<Vec<_>>();
        let matches = outcomes.iter().filter(|outcome| outcome.is_ok()).count();
        return if matches == 1 {
            Ok(())
        } else {
            Err(format!(
                "{path}: expected exactly one oneOf branch, matched {matches}; {outcomes:?}"
            ))
        };
    }

    if let Some(expected) = schema.get("const")
        && expected != instance
    {
        return Err(format!(
            "{path}: expected constant {expected}, got {instance}"
        ));
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
        && !allowed.contains(instance)
    {
        return Err(format!("{path}: {instance} is not in enum {allowed:?}"));
    }

    if let Some(expected_type) = schema.get("type").and_then(Value::as_str) {
        let matches = match expected_type {
            "object" => instance.is_object(),
            "array" => instance.is_array(),
            "string" => instance.is_string(),
            "integer" => instance.as_i64().is_some() || instance.as_u64().is_some(),
            "number" => instance.is_number(),
            "boolean" => instance.is_boolean(),
            "null" => instance.is_null(),
            other => return Err(format!("{path}: unsupported schema type {other:?}")),
        };
        if !matches {
            return Err(format!(
                "{path}: expected type {expected_type}, got {instance}"
            ));
        }
    }

    if let Some(minimum) = schema.get("minimum").and_then(Value::as_f64)
        && instance.as_f64().is_some_and(|value| value < minimum)
    {
        return Err(format!("{path}: number is below minimum {minimum}"));
    }
    if let Some(minimum) = schema.get("minLength").and_then(Value::as_u64)
        && instance
            .as_str()
            .is_some_and(|value| value.chars().count() < minimum as usize)
    {
        return Err(format!("{path}: string is shorter than {minimum}"));
    }
    if let Some(maximum) = schema.get("maxLength").and_then(Value::as_u64)
        && instance
            .as_str()
            .is_some_and(|value| value.chars().count() > maximum as usize)
    {
        return Err(format!("{path}: string is longer than {maximum}"));
    }
    if let Some(pattern) = schema.get("pattern").and_then(Value::as_str) {
        let value = instance
            .as_str()
            .ok_or_else(|| format!("{path}: pattern applies to a non-string"))?;
        let matches = match pattern {
            "^/" => value.starts_with('/'),
            "^[0-9a-f]{32}$" => {
                value.len() == 32
                    && value
                        .as_bytes()
                        .iter()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
            }
            // The sanitized token every runtime-derived string in a log record passes through.
            // Enforcing it here is what proves the sanitizer actually ran: an unfiltered host,
            // path, or redirect target would carry a character this rejects.
            "^[A-Za-z0-9._/:~,-]{0,64}$" => {
                value.len() <= 64
                    && value.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric()
                            || matches!(byte, b'.' | b'-' | b'_' | b'/' | b':' | b'~' | b',')
                    })
            }
            // An entry path: the safe set, or `%` and two uppercase hex digits, with an optional
            // trailing truncation mark.
            "^([A-Za-z0-9._/:,-]|%[0-9A-F]{2})*~?$" => {
                let body = value.strip_suffix('~').unwrap_or(value).as_bytes();
                let mut index = 0;
                let mut valid = true;
                while index < body.len() {
                    let byte = body[index];
                    if byte.is_ascii_alphanumeric()
                        || matches!(byte, b'.' | b'-' | b'_' | b'/' | b':' | b',')
                    {
                        index += 1;
                    } else if byte == b'%'
                        && body.get(index + 1..index + 3).is_some_and(|hex| {
                            hex.iter().all(|digit| {
                                digit.is_ascii_digit() || (b'A'..=b'F').contains(digit)
                            })
                        })
                    {
                        index += 3;
                    } else {
                        valid = false;
                        break;
                    }
                }
                valid
            }
            "^[a-z_]{1,32}$" => {
                (1..=32).contains(&value.len())
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
            }
            other => return Err(format!("{path}: unsupported schema pattern {other:?}")),
        };
        if !matches {
            return Err(format!("{path}: {value:?} does not match {pattern:?}"));
        }
    }

    if let Some(object) = instance.as_object() {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(key) {
                    return Err(format!("{path}: missing required property {key:?}"));
                }
            }
        }
        let properties = schema.get("properties").and_then(Value::as_object);
        if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
            for key in object.keys() {
                if !properties.is_some_and(|known| known.contains_key(key)) {
                    return Err(format!("{path}: unexpected property {key:?}"));
                }
            }
        }
        if let Some(properties) = properties {
            for (key, child_schema) in properties {
                if let Some(child) = object.get(key) {
                    validate(root, child_schema, child, &format!("{path}/{key}"))?;
                }
            }
        }
    }

    if let Some(array) = instance.as_array()
        && let Some(item_schema) = schema.get("items")
    {
        for (index, item) in array.iter().enumerate() {
            validate(root, item_schema, item, &format!("{path}/{index}"))?;
        }
    }
    Ok(())
}

fn snapshot(kind: &str, size: u64, digest: Option<&str>, require_mtime: bool) -> Value {
    json!({
        "entry_kind": kind,
        "size": size,
        "mtime_seconds": 1_785_769_200,
        "content_md5": digest,
        "require_mtime": require_mtime,
    })
}

fn destination_guard() -> Value {
    json!({
        "remote_path": "/team/export/new/report.bin",
        "local_relative": "new/report.bin",
        "expected_size": 4096,
        "expected_mtime_seconds": 1_785_769_200,
        "content_md5": DIGEST,
    })
}

fn copy_fields() -> Value {
    json!({
        "from_relative": "old/report.bin",
        "from_remote_path": "/team/export/old/report.bin",
        "to_relative": "new/report.bin",
        "to_remote_path": "/team/export/new/report.bin",
        "expected_size": 4096,
        "expected_mtime_seconds": 1_785_769_200,
        "content_md5": DIGEST,
        "source_snapshot_guard": snapshot("file", 4096, Some(DIGEST), true),
        "verified_upload_fallback": "only-before-copy-task-start",
    })
}

/// A result's `moved_by_tier` with nothing moved.
fn no_moves_by_tier() -> Value {
    json!({"rename-identity": 0, "copy-then-delete": 0, "content": 0})
}

/// A `moves_declined` with nothing declined.
fn no_moves_declined() -> Value {
    json!({
        "local-twin-present": 0,
        "archived-remote-only": 0,
        "fresh-copy": 0,
        "remote-changed-since-verified": 0,
        "no-rename-evidence": 0,
    })
}

fn move_fields() -> Value {
    json!({
        "from_relative": "draft/report.bin",
        "from_remote_path": "/team/export/draft/report.bin",
        "to_relative": "final/report-v2.bin",
        "to_remote_path": "/team/export/final/report-v2.bin",
        "expected_size": 4096,
        "content_md5": DIGEST,
        "steps": "move-then-rename",
        "intermediate_remote_path": "/team/export/final/report.bin",
        "proof": "md5",
        "tier": "rename-identity",
        "source_snapshot_guard": snapshot("file", 4096, None, true),
        "verified_upload_fallback": "only-before-bytes-move",
    })
}

fn representative_plan() -> Value {
    json!({
        "skipped": [
            {
                "path": "Documents/desktop.ini",
                "reason": "windows-attributes",
                "detail": "Windows SYSTEM, TEMPORARY or OFFLINE entries are not synchronized by Synology Drive",
            },
            {
                "path": "mail/outlook.pst",
                "reason": "deferred",
                "detail": "left for the next run: source file changed while it was being synchronized",
            },
            {
                "path": "notes/aux.txt",
                "reason": "deferred",
                "detail": "unsupported-entry: reserved Windows device name",
            },
            {
                "path": "exports",
                "reason": "type-conflict",
                "detail": "local file, NAS folder; rerun with --delete to replace it",
            },
            {
                "path": "old",
                "reason": "protected-descendant",
                "detail": "holds the excluded entry old/.keep",
            },
            {
                "path": "shared",
                "reason": "remote-link",
                "detail": "the NAS holds a link here; nothing is written, deleted or descended",
            },
        ],
        "link_guard_unchecked": 0,
        "move_fallbacks": [{
            "relative": "payload.bin",
            "from_relative": "older/payload.bin",
            "cause": "content-differs",
        }],
        "moves_declined": {
            "local-twin-present": 1,
            "archived-remote-only": 2,
            "fresh-copy": 0,
            "remote-changed-since-verified": 0,
            "no-rename-evidence": 0,
        },
        "move_sources_kept": [{
            "relative": "older/kept.bin",
            "remote_path": "/team/export/older/kept.bin",
            "cause": "move-fell-back-delete-next-run",
        }],
        "summary": {
            "uploads": 1,
            "upload_bytes": 8192,
            "server_copy_fallback_bytes": 4096,
            "server_copies": 1,
            "moves": 1,
            "move_fallbacks": 1,
            "directories": 1,
            "deletions": 2,
            "renames": 1,
            "unchanged_files": 3,
            "protected_entries": 0,
            "changes": true,
        },
        "actions": {
            "pre_deletes": [{
                "relative": "conflict",
                "remote_path": "/team/export/conflict",
                "entry_kind": "directory",
                "type_conflict": true,
                "snapshot_guard": snapshot("directory", 0, None, false),
            }],
            "creates": [{
                "relative": "",
                "remote_path": "/team/export",
                "reason": "missing-remote",
            }],
            "moves": [move_fields()],
            "copies": [copy_fields()],
            "uploads": [{
                "relative": "payload.bin",
                "remote_path": "/team/export/payload.bin",
                "bytes": 8192,
                "mtime_ms": 1_785_769_200_000_u64,
                "reason": "content-differs",
            }],
            "post_deletes": [{
                "relative": "old/report.bin",
                "remote_path": "/team/export/old/report.bin",
                "entry_kind": "file",
                "type_conflict": false,
                "snapshot_guard": snapshot("file", 4096, Some(DIGEST), true),
                "destination_guard": destination_guard(),
            }],
            "renames": [{
                "relative": "Photos/IMG_0001.JPG",
                "from_remote_path": "/team/export/Photos/img_0001.jpg",
                "to_remote_path": "/team/export/Photos/IMG_0001.JPG",
                "entry_kind": "file",
            }],
        },
    })
}

fn assert_valid(schema: &Value, record: &Value) {
    if let Err(error) = validate(schema, schema, record, "$") {
        panic!("record did not validate against observability.schema.json: {error}\n{record}");
    }
}

#[test]
fn strict_schema_accepts_runtime_server_copy_and_guard_shapes() {
    let schema: Value = serde_json::from_str(SCHEMA_TEXT).expect("schema must be valid JSON");
    let plan = representative_plan();

    assert_valid(
        &schema,
        &json!({"schema": "sdsync.plan.v1", "plan": plan.clone()}),
    );
    let mut plan_without_copy_destination_guard = representative_plan();
    plan_without_copy_destination_guard["actions"]["post_deletes"][0]["destination_guard"] =
        Value::Null;
    assert_valid(
        &schema,
        &json!({
            "schema": "sdsync.plan.v1",
            "plan": plan_without_copy_destination_guard,
        }),
    );
    assert_valid(
        &schema,
        &json!({
            "schema": "sdsync.sync.v1",
            "plan": plan,
            "result": {
                "changed": true,
                "uploaded": 1,
                "server_copied": 1,
                "upload_bytes": 8192,
                "directories_created": 1,
                "deleted": 2,
                "renamed": 1,
                "moved": 0,
                "moved_by_tier": no_moves_by_tier(),
                "moves_declined": no_moves_declined(),
                "move_fallbacks": 0,
                "move_sources_kept": [],
                "deletes_skipped": 1,
                "kept_deletes_uploaded": 1,
                "changed_during_run": 0,
                "failed": false,
                "outcome": "complete",
                "deferred": [],
                "link_guard_unchecked": 0,
                "mtime_not_kept": 0,
                "skipped": 0,
                "incomplete_listings": 0,
                "incomplete_listing_folders": [],
                "recovered": {"retries": 0, "reauthentications": 0, "reauthentication_failures": 0, "keepalive_failures": 0, "server_tasks_not_stopped": 0, "server_copy_fallbacks": 0}, "request_floor": {"session_touches_skipped": 0, "getinfo_batches": 0, "getinfo_requests_saved": 0, "getinfo_batch_fallbacks": 0, "ancestor_cache_hits": 0, "list_waves_parallel": 0, "list_folders_parallel": 0, "md5_lanes": 4, "md5_lanes_widened": 0, "md5_lanes_narrowed": 0, "dns_lookups": 1, "dns_reused": 0, "dns_pins_dropped": 0},
                "elapsed_ms": 42,
            },
        }),
    );

    for record in [
        json!({
            "schema": "sdsync.plan.v1",
            "kind": "summary",
            "uploads": 1,
            "upload_bytes": 8192,
            "server_copy_fallback_bytes": 4096,
            "server_copies": 1,
            "moves": 1,
            "move_fallbacks": 1,
            "directories": 1,
            "deletions": 2,
            "renames": 1,
            "unchanged_files": 3,
            "protected_entries": 0,
            "changes": true,
            "link_guard_unchecked": 0,
        }),
        json!({
            "schema": "sdsync.plan-action.v1",
            "action": "delete-conflict",
            "relative": "conflict",
            "remote_path": "/team/export/conflict",
            "entry_kind": "directory",
            "snapshot_guard": snapshot("directory", 0, None, false),
        }),
        json!({
            "schema": "sdsync.plan-action.v1",
            "action": "create-directory",
            "relative": "",
            "remote_path": "/team/export",
            "reason": "missing-remote",
        }),
        {
            let mut record = copy_fields();
            record["schema"] = json!("sdsync.plan-action.v1");
            record["action"] = json!("copy-remote-content");
            record
        },
        {
            let mut record = move_fields();
            record["schema"] = json!("sdsync.plan-action.v1");
            record["action"] = json!("move-remote-content");
            record
        },
        json!({
            "schema": "sdsync.plan-action.v1",
            "action": "upload",
            "relative": "payload.bin",
            "remote_path": "/team/export/payload.bin",
            "bytes": 8192,
            "mtime_ms": 1_785_769_200_000_u64,
            "reason": "content-differs",
        }),
        json!({
            "schema": "sdsync.plan-action.v1",
            "action": "rename",
            "relative": "Photos/IMG_0001.JPG",
            "from_remote_path": "/team/export/Photos/img_0001.jpg",
            "to_remote_path": "/team/export/Photos/IMG_0001.JPG",
            "entry_kind": "file",
        }),
        json!({
            "schema": "sdsync.plan-action.v1",
            "action": "delete",
            "relative": "old/report.bin",
            "remote_path": "/team/export/old/report.bin",
            "entry_kind": "file",
            "snapshot_guard": snapshot("file", 4096, Some(DIGEST), true),
            "destination_guard": destination_guard(),
        }),
        json!({
            "schema": "sdsync.output.v1",
            "kind": "completion",
            "result": {
                "changed": true,
                "uploaded": 1,
                "server_copied": 1,
                "upload_bytes": 8192,
                "directories_created": 1,
                "deleted": 2,
                "renamed": 0,
                "moved": 0,
                "moved_by_tier": no_moves_by_tier(),
                "moves_declined": no_moves_declined(),
                "move_fallbacks": 0,
                "move_sources_kept": [],
                "deletes_skipped": 0,
                "kept_deletes_uploaded": 0,
                "changed_during_run": 2,
                "failed": false,
                "outcome": "complete",
                "deferred": [],
                "link_guard_unchecked": 2,
                "mtime_not_kept": 1,
                "skipped": 0,
                "incomplete_listings": 0,
                "incomplete_listing_folders": [],
                "recovered": {"retries": 0, "reauthentications": 0, "reauthentication_failures": 0, "keepalive_failures": 0, "server_tasks_not_stopped": 0, "server_copy_fallbacks": 0}, "request_floor": {"session_touches_skipped": 0, "getinfo_batches": 0, "getinfo_requests_saved": 0, "getinfo_batch_fallbacks": 0, "ancestor_cache_hits": 0, "list_waves_parallel": 0, "list_folders_parallel": 0, "md5_lanes": 4, "md5_lanes_widened": 0, "md5_lanes_narrowed": 0, "dns_lookups": 1, "dns_reused": 0, "dns_pins_dropped": 0},
                "elapsed_ms": 42,
            },
        }),
        // A partial run names every path it left for the next run, and why.
        json!({
            "schema": "sdsync.output.v1",
            "kind": "completion",
            "result": {
                "changed": true,
                "uploaded": 41,
                "server_copied": 0,
                "upload_bytes": 8192,
                "directories_created": 0,
                "deleted": 0,
                "renamed": 0,
                "moved": 0,
                "moved_by_tier": no_moves_by_tier(),
                "moves_declined": no_moves_declined(),
                "move_fallbacks": 0,
                "move_sources_kept": [],
                "deletes_skipped": 0,
                "kept_deletes_uploaded": 0,
                "changed_during_run": 0,
                "failed": false,
                "outcome": "partial",
                "deferred": [
                    {
                        "path": "mail/outlook.pst",
                        "reason": "source-changed",
                        "detail": "source file changed while it was being synchronized",
                    },
                    {
                        "path": "photos",
                        "reason": "listing-incomplete",
                        "detail": "the listing of its folder returned a different number of entries",
                    },
                    {
                        "path": "Photos/IMG_0002.JPG",
                        "reason": "case-rename-pending",
                        "detail": "a case-only rename was not made; the content keeps syncing under the NAS spelling",
                    },
                    {
                        "path": "private/ledger.xlsx",
                        "reason": "local-permission-denied",
                        "detail": "permission denied",
                    },
                ],
                "link_guard_unchecked": 0,
                "mtime_not_kept": 0,
                "skipped": 0,
                "incomplete_listings": 0,
                "incomplete_listing_folders": [],
                "recovered": {"retries": 0, "reauthentications": 0, "reauthentication_failures": 0, "keepalive_failures": 0, "server_tasks_not_stopped": 0, "server_copy_fallbacks": 0}, "request_floor": {"session_touches_skipped": 0, "getinfo_batches": 0, "getinfo_requests_saved": 0, "getinfo_batch_fallbacks": 0, "ancestor_cache_hits": 0, "list_waves_parallel": 0, "list_folders_parallel": 0, "md5_lanes": 4, "md5_lanes_widened": 0, "md5_lanes_narrowed": 0, "dns_lookups": 1, "dns_reused": 0, "dns_pins_dropped": 0},
                "elapsed_ms": 42,
            },
        }),
        // A run that failed after performing some of its work reports the work. Pinned here because
        // the whole point of widening `executionResult` was to let this document exist at all.
        json!({
            "schema": "sdsync.output.v1",
            "kind": "completion",
            "result": {
                "changed": true,
                "uploaded": 900,
                "server_copied": 0,
                "upload_bytes": 8192,
                "directories_created": 3,
                "deleted": 0,
                "renamed": 0,
                "moved": 0,
                "moved_by_tier": no_moves_by_tier(),
                "moves_declined": no_moves_declined(),
                "move_fallbacks": 0,
                "move_sources_kept": [],
                "deletes_skipped": 0,
                "kept_deletes_uploaded": 0,
                "changed_during_run": 0,
                "failed": true,
                "outcome": "failed",
                "deferred": [],
                "link_guard_unchecked": 0,
                "mtime_not_kept": 0,
                "skipped": 0,
                "incomplete_listings": 0,
                "incomplete_listing_folders": [],
                "recovered": {"retries": 0, "reauthentications": 0, "reauthentication_failures": 0, "keepalive_failures": 0, "server_tasks_not_stopped": 0, "server_copy_fallbacks": 0}, "request_floor": {"session_touches_skipped": 0, "getinfo_batches": 0, "getinfo_requests_saved": 0, "getinfo_batch_fallbacks": 0, "ancestor_cache_hits": 0, "list_waves_parallel": 0, "list_folders_parallel": 0, "md5_lanes": 4, "md5_lanes_widened": 0, "md5_lanes_narrowed": 0, "dns_lookups": 1, "dns_reused": 0, "dns_pins_dropped": 0},
                "elapsed_ms": 660_000,
            },
        }),
    ] {
        assert_valid(&schema, &record);
    }
}

/// A reader that validates the vocabulary must refuse a reason it does not know rather than
/// render it, and the writer's whole vocabulary must be in the schema.
#[test]
fn strict_schema_pins_the_deferral_vocabulary() {
    let schema: Value = serde_json::from_str(SCHEMA_TEXT).expect("schema must be valid JSON");
    let reasons = schema["$defs"]["deferredPath"]["properties"]["reason"]["enum"]
        .as_array()
        .expect("deferral reasons are an enum")
        .iter()
        .map(|reason| reason.as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    // The outcome's documented "lasting" list is the writer's `is_lasting`, exactly.
    let outcome_text = schema["$defs"]["executionResult"]["properties"]["outcome"]["description"]
        .as_str()
        .unwrap()
        .to_owned();
    let lasting_text = outcome_text
        .split_once("(every reason but ")
        .and_then(|(_, rest)| rest.split_once(')'))
        .map(|(list, _)| list.to_owned())
        .expect("the outcome description names the lasting reasons");
    for reason in synology_drive_sync::sync::DeferReason::ALL {
        assert!(reasons.contains(&reason.as_str().to_owned()), "{reason}");
        assert_eq!(
            lasting_text.contains(&format!("`{}`", reason.as_str())),
            reason.is_lasting(),
            "{reason}: lasting list is {lasting_text}"
        );
    }
    assert_eq!(
        reasons.len(),
        synology_drive_sync::sync::DeferReason::ALL.len()
    );

    let mut unknown = json!({
        "schema": "sdsync.output.v1",
        "kind": "completion",
        "result": {
            "changed": false, "uploaded": 0, "server_copied": 0, "upload_bytes": 0,
            "directories_created": 0, "deleted": 0, "renamed": 0, "moved": 0, "moved_by_tier": no_moves_by_tier(), "moves_declined": no_moves_declined(), "move_fallbacks": 0, "move_sources_kept": [], "deletes_skipped": 0,
            "kept_deletes_uploaded": 0, "changed_during_run": 0, "failed": false,
            "outcome": "partial", "deferred": [], "link_guard_unchecked": 0, "mtime_not_kept": 0, "skipped": 0, "incomplete_listings": 0, "incomplete_listing_folders": [], "recovered": {"retries": 0, "reauthentications": 0, "reauthentication_failures": 0, "keepalive_failures": 0, "server_tasks_not_stopped": 0, "server_copy_fallbacks": 0}, "request_floor": {"session_touches_skipped": 0, "getinfo_batches": 0, "getinfo_requests_saved": 0, "getinfo_batch_fallbacks": 0, "ancestor_cache_hits": 0, "list_waves_parallel": 0, "list_folders_parallel": 0, "md5_lanes": 4, "md5_lanes_widened": 0, "md5_lanes_narrowed": 0, "dns_lookups": 1, "dns_reused": 0, "dns_pins_dropped": 0}, "elapsed_ms": 1,
        },
    });
    unknown["result"]["deferred"] = json!([{"path": "a", "reason": "flaky", "detail": ""}]);
    assert!(validate(&schema, &schema, &unknown, "$").is_err());
    unknown["result"]["deferred"] = json!([]);
    unknown["result"]["outcome"] = json!("mostly");
    assert!(validate(&schema, &schema, &unknown, "$").is_err());
}

#[test]
fn strict_schema_rejects_missing_or_unknown_server_copy_fields() {
    let schema: Value = serde_json::from_str(SCHEMA_TEXT).expect("schema must be valid JSON");
    let mut missing = json!({"schema": "sdsync.plan.v1", "plan": representative_plan()});
    missing["plan"]["summary"]
        .as_object_mut()
        .unwrap()
        .remove("server_copies");
    assert!(validate(&schema, &schema, &missing, "$").is_err());

    let mut unknown = json!({"schema": "sdsync.plan.v1", "plan": representative_plan()});
    unknown["plan"]["summary"]["server_copy_mode"] = json!("implicit");
    assert!(validate(&schema, &schema, &unknown, "$").is_err());

    // The move vocabulary is as strict: a missing count, an unknown step, proof or cause, and a
    // missing fallback list are each refused.
    let mut missing_moves = json!({"schema": "sdsync.plan.v1", "plan": representative_plan()});
    missing_moves["plan"]["summary"]
        .as_object_mut()
        .unwrap()
        .remove("moves");
    assert!(validate(&schema, &schema, &missing_moves, "$").is_err());
    for (pointer, value) in [
        ("/plan/actions/moves/0/steps", json!("teleport")),
        ("/plan/actions/moves/0/proof", json!("crc32")),
        ("/plan/move_fallbacks/0/cause", json!("ambiguous")),
        ("/plan/move_sources_kept/0/cause", json!("deleted")),
        ("/plan/actions/moves/0/tier", json!("hunch")),
    ] {
        let mut invalid = json!({"schema": "sdsync.plan.v1", "plan": representative_plan()});
        *invalid.pointer_mut(pointer).unwrap() = value;
        assert!(
            validate(&schema, &schema, &invalid, "$").is_err(),
            "{pointer} accepted an unknown value"
        );
    }
    let mut unknown_cause = json!({"schema": "sdsync.plan.v1", "plan": representative_plan()});
    unknown_cause["plan"]["moves_declined"]["archived"] = json!(1);
    assert!(validate(&schema, &schema, &unknown_cause, "$").is_err());
    let mut no_fallbacks = json!({"schema": "sdsync.plan.v1", "plan": representative_plan()});
    no_fallbacks["plan"]
        .as_object_mut()
        .unwrap()
        .remove("move_fallbacks");
    assert!(validate(&schema, &schema, &no_fallbacks, "$").is_err());
}

#[test]
fn strict_schema_requires_a_known_change_reason_on_creates_and_uploads() {
    let schema: Value = serde_json::from_str(SCHEMA_TEXT).expect("schema must be valid JSON");

    for reason in synology_drive_sync::plan::ChangeReason::ALL.map(|reason| reason.as_str()) {
        let mut plan = representative_plan();
        plan["actions"]["uploads"][0]["reason"] = json!(reason);
        plan["actions"]["creates"][0]["reason"] = json!(reason);
        assert_valid(&schema, &json!({"schema": "sdsync.plan.v1", "plan": plan}));
    }

    let mut invented = json!({"schema": "sdsync.plan.v1", "plan": representative_plan()});
    invented["plan"]["actions"]["uploads"][0]["reason"] = json!("vibes-differ");
    assert!(validate(&schema, &schema, &invented, "$").is_err());

    let mut missing = json!({"schema": "sdsync.plan.v1", "plan": representative_plan()});
    missing["plan"]["actions"]["creates"][0]
        .as_object_mut()
        .unwrap()
        .remove("reason");
    assert!(validate(&schema, &schema, &missing, "$").is_err());
}

/// The published change-reason vocabulary and the core's closed enum are one list, in either
/// direction: `forced` and the two digest-unavailable reasons were written but refused by the schema.
#[test]
fn schema_change_reasons_match_the_core_enum_exactly() {
    use synology_drive_sync::plan::ChangeReason;
    let schema: Value = serde_json::from_str(SCHEMA_TEXT).expect("schema must be valid JSON");
    let published = schema["$defs"]["changeReason"]["enum"]
        .as_array()
        .expect("changeReason is an enum")
        .iter()
        .map(|value| {
            value
                .as_str()
                .expect("reason tokens are strings")
                .to_owned()
        })
        .collect::<Vec<_>>();
    let core = ChangeReason::ALL
        .iter()
        .map(|reason| reason.as_str().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(published, core);
}

/// The published reason vocabulary and the core's closed enum are one list, in either direction.
#[test]
fn schema_event_reasons_match_the_core_enum_exactly() {
    use synology_drive_sync::observability::EventReason;
    let schema: Value = serde_json::from_str(SCHEMA_TEXT).expect("schema must be valid JSON");
    let published = schema["$defs"]["eventReason"]["enum"]
        .as_array()
        .expect("eventReason is an enum")
        .iter()
        .map(|value| {
            value
                .as_str()
                .expect("reason tokens are strings")
                .to_owned()
        })
        .collect::<Vec<_>>();
    let core = EventReason::ALL
        .iter()
        .map(|reason| reason.as_str().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(published, core);
}

/// The published verified-pair index issue codes and the core's vocabulary are one list, so a
/// condition the index names cannot reach a result a schema validator would refuse.
#[test]
fn schema_pair_index_issue_codes_match_the_core_vocabulary_exactly() {
    let schema: Value = serde_json::from_str(SCHEMA_TEXT).expect("schema must be valid JSON");
    let published =
        schema["$defs"]["pairIndex"]["properties"]["issues"]["items"]["properties"]["code"]["enum"]
            .as_array()
            .expect("pair-index issue codes are an enum")
            .iter()
            .map(|value| value.as_str().expect("codes are strings").to_owned())
            .collect::<Vec<_>>();
    let core = synology_drive_sync::pair_index::ISSUE_CODES
        .iter()
        .map(|code| (*code).to_owned())
        .collect::<Vec<_>>();
    assert_eq!(published, core);
}

/// The published event-code vocabulary and the core's closed enum are one list, in either
/// direction, so a new event cannot reach a log a schema validator would refuse.
#[test]
fn schema_event_codes_match_the_core_enum_exactly() {
    use synology_drive_sync::observability::EventCode;
    let schema: Value = serde_json::from_str(SCHEMA_TEXT).expect("schema must be valid JSON");
    let published = schema["$defs"]["logEvent"]["properties"]["event"]["enum"]
        .as_array()
        .expect("event is an enum")
        .iter()
        .map(|value| value.as_str().expect("event codes are strings").to_owned())
        .collect::<Vec<_>>();
    let core = EventCode::ALL
        .iter()
        .map(|code| code.as_str().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(published, core);
}

/// A carried move names its destination as `path`, its source as `from` and the tier.
#[test]
fn strict_schema_accepts_an_entry_moved_record_and_rejects_a_bad_tier_or_source() {
    let schema: Value = serde_json::from_str(SCHEMA_TEXT).expect("schema must be valid JSON");
    let record = json!({
        "schema": "sdsync.log.v1",
        "timestamp_ms": 1,
        "level": "info",
        "event": "entry.moved",
        "operation_id": null,
        "attempt": null,
        "metrics": {
            "operations": 0, "files": 0, "bytes": 0, "elapsed_ms": 0,
            "throughput_bytes_per_second": 0, "eta_ms": null
        },
        "profile": "photos",
        "path": "/team/photos/new/a%20b.jpg",
        "from": "/team/photos/old/a%20b.jpg",
        "tier": "rename-identity"
    });
    assert_valid(&schema, &record);

    let mut bad_tier = record.clone();
    bad_tier["tier"] = json!("telepathy");
    assert!(validate(&schema, &schema, &bad_tier, "$").is_err());

    let mut raw_from = record.clone();
    raw_from["from"] = json!("/team/photos/old/été.jpg");
    assert!(validate(&schema, &schema, &raw_from, "$").is_err());
}

#[test]
fn strict_schema_accepts_attributed_records_and_rejects_unsanitised_ones() {
    let schema: Value = serde_json::from_str(SCHEMA_TEXT).expect("schema must be valid JSON");
    let record = json!({
        "schema": "sdsync.log.v1",
        "timestamp_ms": 1,
        "level": "warn",
        "event": "entry.deferred",
        "operation_id": 3,
        "attempt": null,
        "metrics": {
            "operations": 0, "files": 0, "bytes": 0, "elapsed_ms": 0,
            "throughput_bytes_per_second": 0, "eta_ms": null
        },
        "reason": "changed_during_run",
        "profile": "photos",
        "path": "albums/2026/a.jpg"
    });
    assert_valid(&schema, &record);

    let mut invented = record.clone();
    invented["reason"] = json!("bad luck");
    assert!(validate(&schema, &schema, &invented, "$").is_err());

    let mut raw_path = record.clone();
    raw_path["path"] = json!("albums/été/a.jpg");
    assert!(validate(&schema, &schema, &raw_path, "$").is_err());

    // A non-ASCII name travels percent-encoded, as the writer renders it, truncation included.
    let mut encoded = record.clone();
    encoded["path"] = json!("albums/%C3%A9t%C3%A9%202026/%E5%86%99%E7%9C%9F.jpg");
    assert_valid(&schema, &encoded);
    encoded["path"] = json!("albums/%E5%86~");
    assert_valid(&schema, &encoded);
    // A bare or malformed `%`, or a lowercase escape, is not what the writer produces.
    for invalid in ["100%.jpg", "a%2", "a%e5%86%99", "a~b"] {
        let mut bad = record.clone();
        bad["path"] = json!(invalid);
        assert!(validate(&schema, &schema, &bad, "$").is_err(), "{invalid}");
    }
}

// ---------------------------------------------------------------------------
// Real-output conformance.
//
// Everything above validates hand-written fixtures, which certifies only that the schema
// accepts what a test author believed the CLI emits. The tests below spawn the real binary
// against the hand-rolled File Station mock and feed its actual stdout and stderr through the
// same shipped schema customers validate against, so production emitters and
// `docs/observability.schema.json` cannot drift apart in either direction unnoticed.
// ---------------------------------------------------------------------------

const MOCK_ACCOUNT: &str = "e2e-user";
const MOCK_PASSWORD: &[u8] = b"correct horse battery staple\n";

fn parsed_schema() -> Value {
    serde_json::from_str(SCHEMA_TEXT).expect("schema must be valid JSON")
}

/// Fail with the verbatim validator error, the offending record, and the command that
/// produced it: a drift report is only actionable if it names all three.
fn assert_real_output_valid(schema: &Value, record: &Value, source: &str) {
    if let Err(error) = validate(schema, schema, record, "$") {
        panic!(
            "real CLI output from `{source}` violates the shipped docs/observability.schema.json\n\
             validator error: {error}\n\
             record: {record}\n\
             Fix the emitter or the schema deliberately; never relax the schema to silence this."
        );
    }
}

fn json_document(stdout: &str, source: &str) -> Value {
    serde_json::from_str(stdout).unwrap_or_else(|error| {
        panic!("`{source}` stdout was not one JSON document: {error}\nstdout:\n{stdout}")
    })
}

fn json_records(stream: &str, source: &str) -> Vec<Value> {
    stream
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|error| {
                panic!("`{source}` emitted a non-JSON record {line:?}: {error}")
            })
        })
        .collect()
}

/// Standard error interleaves human diagnostics (the plain-HTTP warning, for one) with the
/// structured stream, so keep only record lines — after proving no structured record hides in
/// what the filter drops.
fn structured_records(stream: &str, source: &str) -> Vec<Value> {
    let (records, diagnostics): (Vec<_>, Vec<_>) = stream
        .lines()
        .filter(|line| !line.trim().is_empty())
        .partition(|line| line.starts_with('{'));
    for line in diagnostics {
        assert!(
            !line.contains("sdsync."),
            "`{source}` emitted a structured record this filter would skip: {line:?}"
        );
    }
    json_records(&records.join("\n"), source)
}

fn modified_seconds(path: &Path) -> i64 {
    i64::try_from(
        fs::metadata(path)
            .expect("fixture metadata")
            .modified()
            .expect("fixture modification time")
            .duration_since(UNIX_EPOCH)
            .expect("fixture predates the Unix epoch")
            .as_secs(),
    )
    .expect("fixture timestamp fits i64")
}

/// Spawn the real binary with every ambient influence removed: a redirected home, config, and
/// cache root per platform, no colour, and no inherited `SDSYNC_*` variable. Output shape must
/// depend only on the arguments, otherwise a conformance sample proves nothing.
fn run_cli(environment: &Path, arguments: &[&str]) -> (String, String) {
    run_cli_expecting(environment, arguments, 0)
}

fn run_cli_expecting(environment: &Path, arguments: &[&str], expected: i32) -> (String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_synology-drive-sync"));
    command
        .args(arguments)
        .stdin(Stdio::null())
        .env("HOME", environment.join("home"))
        .env("USERPROFILE", environment.join("home"))
        .env("APPDATA", environment.join("appdata"))
        .env("LOCALAPPDATA", environment.join("local-appdata"))
        .env("XDG_CONFIG_HOME", environment.join("xdg"))
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .env_remove("FORCE_COLOR");
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("SDSYNC_")
        {
            command.env_remove(name);
        }
    }

    let output = command.output().expect("run the real CLI subprocess");
    let stdout = String::from_utf8(output.stdout).expect("CLI stdout is UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("CLI stderr is UTF-8");
    assert_eq!(
        output.status.code(),
        Some(expected),
        "the CLI took an unexpected exit path, so its output is not the intended conformance \
         sample: {arguments:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    (stdout, stderr)
}

fn hermetic_environment(fixture: &TestDir) -> &Path {
    for directory in ["home", "appdata", "local-appdata", "xdg"] {
        fs::create_dir_all(fixture.child(directory)).expect("create isolated environment root");
    }
    fixture.path()
}

struct Scenario {
    fixture: TestDir,
    server: MockFileStation,
    source: String,
    remote: String,
    password: String,
    retries: String,
}

impl Scenario {
    /// One offline mirror that provokes every plan action kind at once: a remote directory
    /// standing where a file belongs, a remote file standing where a directory belongs, a
    /// cross-parent rename the planner carries as a server-side move, a stale remote subtree, and
    /// one already-matching file.
    fn every_plan_action(label: &str) -> Self {
        let fixture = TestDir::new(label);
        let server = MockFileStation::start();
        let remote = "/team/conformance";

        let keep = fixture.write("source/keep.txt", b"keep");
        fixture.write("source/node", b"replacement");
        fixture.write("source/folder/new.txt", b"new");
        let renamed = fixture.write("source/new/item.bin", &copy_payload(b"copy-me-on-nas"));

        server.add_directory(remote);
        server.add_file(
            &format!("{remote}/keep.txt"),
            b"keep",
            modified_seconds(&keep),
        );
        server.add_directory(&format!("{remote}/node"));
        server.add_directory(&format!("{remote}/node/child"));
        server.add_file(
            &format!("{remote}/node/child/old.bin"),
            b"old",
            1_700_000_000,
        );
        server.add_file(&format!("{remote}/folder"), b"old-file", 1_700_000_001);
        server.add_directory(&format!("{remote}/old"));
        server.add_file(
            &format!("{remote}/old/item.bin"),
            &copy_payload(b"copy-me-on-nas"),
            modified_seconds(&renamed),
        );
        server.add_directory(&format!("{remote}/stale"));
        server.add_file(&format!("{remote}/stale/gone.bin"), b"stale", 1_700_000_002);

        Self::assemble(fixture, server, remote)
    }

    /// [`Self::every_plan_action`] on a DSM without File Station Rename, where the cross-parent
    /// rename is still a verified server copy and its source's deletion carries a destination
    /// guard.
    fn server_copy(label: &str) -> Self {
        let scenario = Self::every_plan_action(label);
        scenario.server.withhold_api("SYNO.FileStation.Rename");
        scenario
    }

    /// A purely additive mirror. Progress rendering is suppressed whenever command output is
    /// machine readable, so the progress sample needs its own run with real work to do; running
    /// it twice also reaches both the executed and the unchanged sync-document branches.
    fn additive(label: &str) -> Self {
        let fixture = TestDir::new(label);
        let server = MockFileStation::start();
        let remote = "/team/progress";

        fixture.write("source/one.txt", b"first payload");
        fixture.write("source/nested/two.bin", b"second payload");
        server.add_directory(remote);

        Self::assemble(fixture, server, remote)
    }

    fn assemble(fixture: TestDir, server: MockFileStation, remote: &str) -> Self {
        hermetic_environment(&fixture);
        let password = fixture.write("password", MOCK_PASSWORD);
        let source = fixture
            .child("source")
            .to_str()
            .expect("UTF-8 fixture source path")
            .to_owned();
        let password = password
            .to_str()
            .expect("UTF-8 fixture password path")
            .to_owned();
        Self {
            fixture,
            server,
            source,
            remote: remote.to_owned(),
            password,
            retries: "0".to_owned(),
        }
    }

    fn retrying(mut self, retries: u8) -> Self {
        self.retries = retries.to_string();
        self
    }

    /// `leading` carries global flags and the subcommand; `trailing` carries per-command flags.
    fn run(&self, leading: &[&str], trailing: &[&str]) -> (String, String) {
        self.run_expecting(leading, trailing, 0)
    }

    fn run_expecting(
        &self,
        leading: &[&str],
        trailing: &[&str],
        expected: i32,
    ) -> (String, String) {
        let mut arguments = leading.to_vec();
        arguments.extend([
            self.source.as_str(),
            self.remote.as_str(),
            "--url",
            self.server.base_url(),
            "--username",
            MOCK_ACCOUNT,
            "--password-file",
            self.password.as_str(),
            "--no-vault",
            "--allow-http",
            // Content comparison is what lets the planner recognise the cross-parent rename and
            // emit a verified server copy, so the sample keeps covering that record.
            "--compare",
            "content",
            "--jobs",
            "1",
            "--retries",
            self.retries.as_str(),
        ]);
        arguments.extend(trailing);
        run_cli_expecting(self.fixture.path(), &arguments, expected)
    }
}

fn assert_every_action_kind_is_present(actions: &Value, document: &Value) {
    for kind in ["pre_deletes", "creates", "moves", "uploads", "post_deletes"] {
        assert!(
            !actions[kind]
                .as_array()
                .unwrap_or_else(|| panic!("plan actions must expose {kind} as an array"))
                .is_empty(),
            "the conformance scenario stopped exercising {kind}, so the schema check for it \
             became vacuous: {document}"
        );
    }
}

fn assert_a_guarded_server_copy_is_present(actions: &Value, document: &Value) {
    assert!(
        !actions["copies"]
            .as_array()
            .expect("copy actions")
            .is_empty(),
        "the server-copy scenario stopped exercising copies: {document}"
    );
    assert!(
        actions["post_deletes"]
            .as_array()
            .expect("post-delete actions")
            .iter()
            .any(|action| !action["destination_guard"].is_null()),
        "the scenario must keep producing a populated destination_guard: {document}"
    );
}

#[test]
fn real_plan_json_and_ndjson_stdout_conform_to_the_shipped_schema() {
    let schema = parsed_schema();
    let scenario = Scenario::every_plan_action("schema-real-plan");
    let destructive = ["--delete", "--max-delete", "20"];

    let source = "plan --output json";
    let (stdout, _) = scenario.run(
        &["--quiet", "--progress", "never", "--output", "json", "plan"],
        &destructive,
    );
    let document = json_document(&stdout, source);
    assert_real_output_valid(&schema, &document, source);
    assert_eq!(document["schema"], "sdsync.plan.v1");
    assert_every_action_kind_is_present(&document["plan"]["actions"], &document);

    // A DSM without Rename still plans the verified server copy and its guarded deletion.
    let copying = Scenario::server_copy("schema-real-plan-copy");
    let source = "plan --output json (no Rename)";
    let (stdout, _) = copying.run(
        &["--quiet", "--progress", "never", "--output", "json", "plan"],
        &destructive,
    );
    let copy_document = json_document(&stdout, source);
    assert_real_output_valid(&schema, &copy_document, source);
    assert_a_guarded_server_copy_is_present(&copy_document["plan"]["actions"], &copy_document);
    let source = "plan --output ndjson (no Rename)";
    let (stdout, _) = copying.run(
        &[
            "--quiet",
            "--progress",
            "never",
            "--output",
            "ndjson",
            "plan",
        ],
        &destructive,
    );
    let copy_records = json_records(&stdout, source);
    for record in &copy_records {
        assert_real_output_valid(&schema, record, source);
    }
    assert!(
        copy_records
            .iter()
            .any(|record| record["action"] == "copy-remote-content"),
        "{copy_records:?}"
    );

    let source = "plan --output ndjson";
    let (stdout, _) = scenario.run(
        &[
            "--quiet",
            "--progress",
            "never",
            "--output",
            "ndjson",
            "plan",
        ],
        &destructive,
    );
    let records = json_records(&stdout, source);
    for record in &records {
        assert_real_output_valid(&schema, record, source);
    }
    assert_eq!(records[0]["schema"], "sdsync.plan.v1");
    assert_eq!(records[0]["kind"], "summary");

    let observed = records
        .iter()
        .filter_map(|record| record["action"].as_str())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        observed,
        std::collections::BTreeSet::from([
            "create-directory",
            "delete",
            "delete-conflict",
            "move-remote-content",
            "upload",
        ]),
        "the NDJSON conformance sample stopped covering every action record: {records:?}"
    );
}

#[test]
fn real_sync_stdout_and_json_logs_conform_to_the_shipped_schema() {
    let schema = parsed_schema();
    let scenario = Scenario::every_plan_action("schema-real-sync");

    // The command result lands on stdout while structured logs land on stderr, so one run
    // samples both governed streams.
    let source = "sync --output ndjson --log-format json";
    let (stdout, stderr) = scenario.run(
        &[
            "--output",
            "ndjson",
            "--log-format",
            "json",
            "--log-level",
            "trace",
            "--progress",
            "never",
            "sync",
        ],
        &["--delete", "--max-delete", "20"],
    );

    let stdout_records = json_records(&stdout, source);
    for record in &stdout_records {
        assert_real_output_valid(&schema, record, source);
    }
    let completion = stdout_records.last().expect("a completion record");
    assert_eq!(completion["schema"], "sdsync.output.v1");
    assert_eq!(completion["kind"], "completion");
    assert_eq!(completion["result"]["changed"], true);

    let stderr_records = structured_records(&stderr, source);
    for record in &stderr_records {
        assert_real_output_valid(&schema, record, source);
    }
    let identifiers = stderr_records
        .iter()
        .filter_map(|record| record["schema"].as_str())
        .collect::<std::collections::BTreeSet<_>>();
    assert!(
        identifiers.contains("sdsync.log.v1"),
        "structured logging produced no log event to validate: {stderr}"
    );

    // A second identical run now has nothing to do, which reaches the schema's separate
    // unchanged-completion branch through the same real emitter.
    let source = "sync --output ndjson (already reconciled)";
    let (stdout, _) = scenario.run(
        &[
            "--quiet",
            "--progress",
            "never",
            "--output",
            "ndjson",
            "sync",
        ],
        &["--delete", "--max-delete", "20"],
    );
    let records = json_records(&stdout, source);
    for record in &records {
        assert_real_output_valid(&schema, record, source);
    }
    let completion = records.last().expect("a completion record");
    assert_eq!(completion["schema"], "sdsync.output.v1");
    assert_eq!(completion["changed"], false);
}

/// `terminal_progress_enabled` suppresses the progress stream whenever command output is
/// machine readable, so the only way to sample real progress records is a human-output sync
/// with JSON logging, which switches the renderer to its NDJSON form on stderr.
#[test]
fn real_progress_records_conform_to_the_shipped_schema() {
    let schema = parsed_schema();
    let scenario = Scenario::additive("schema-real-progress");

    let source = "sync --output human --log-format json --progress always";
    let (_, stderr) = scenario.run(
        &[
            "--output",
            "human",
            "--log-format",
            "json",
            "--log-level",
            "trace",
            "--progress",
            "always",
            "sync",
        ],
        &[],
    );

    let records = structured_records(&stderr, source);
    for record in &records {
        assert_real_output_valid(&schema, record, source);
    }
    let progress = records
        .iter()
        .filter(|record| record["schema"] == "sdsync.progress.v1")
        .collect::<Vec<_>>();
    assert!(
        !progress.is_empty(),
        "progress rendering produced no record to validate: {stderr}"
    );
    assert!(
        progress
            .iter()
            .any(|record| record.get("update").is_some_and(|update| !update.is_null())),
        "no progress record carried the optional per-operation update: {stderr}"
    );
}

/// Happy-path runs never reach the failure half of the `logEvent` and `progressUpdate` enums.
/// Injected transport faults do, and those records ship to customers exactly like the rest.
#[test]
fn real_retry_and_failure_records_conform_to_the_shipped_schema() {
    let schema = parsed_schema();
    let scenario = Scenario::additive("schema-real-retry").retrying(2);
    scenario
        .server
        .fail_next_http_operation("SYNO.FileStation.Upload.upload", 503);

    let source = "sync with an injected retryable upload failure";
    let (_, stderr) = scenario.run(
        &[
            "--output",
            "human",
            "--log-format",
            "json",
            "--log-level",
            "trace",
            "--progress",
            "always",
            "sync",
        ],
        &[],
    );
    let records = structured_records(&stderr, source);
    for record in &records {
        assert_real_output_valid(&schema, record, source);
    }
    assert!(
        records
            .iter()
            .any(|record| record["event"] == "retry.scheduled"),
        "the injected fault produced no retry.scheduled record to validate: {stderr}"
    );
    assert_eq!(
        scenario.server.pending_faults(),
        0,
        "the injected fault never fired, so the failure records were never exercised"
    );

    // A run that exhausts its budget emits the terminal `upload.failed` and `run.failed`
    // events and a failed progress update, then exits non-zero. That stream is governed by the
    // same schema as a successful one.
    let failing = Scenario::additive("schema-real-run-failed");
    failing
        .server
        .fail_next_http_operation("SYNO.FileStation.Upload.upload", 503);
    let source = "sync with an unrecoverable upload failure";
    let (_, stderr) = failing.run_expecting(
        &[
            "--output",
            "human",
            "--log-format",
            "json",
            "--log-level",
            "trace",
            "--progress",
            "always",
            "sync",
        ],
        &[],
        1,
    );
    let records = structured_records(&stderr, source);
    for record in &records {
        assert_real_output_valid(&schema, record, source);
    }
    let events = records
        .iter()
        .filter_map(|record| record["event"].as_str())
        .collect::<std::collections::BTreeSet<_>>();
    for event in ["upload.failed", "run.failed"] {
        assert!(
            events.contains(event),
            "the failing run emitted no {event} record to validate: {stderr}"
        );
    }
    assert!(
        records
            .iter()
            .any(|record| record["update"]["kind"] == "failed"),
        "the failing run emitted no failed progress update to validate: {stderr}"
    );
}

/// `sdsync.sync.v1` carries two mutually exclusive result shapes. Reconciling the same mirror
/// twice reaches both from the real emitter: an execution report, then the unchanged form.
#[test]
fn real_sync_json_documents_conform_to_the_shipped_schema() {
    let schema = parsed_schema();
    let scenario = Scenario::additive("schema-real-sync-document");
    let machine = ["--quiet", "--progress", "never", "--output", "json", "sync"];

    let source = "sync --output json";
    let (stdout, _) = scenario.run(&machine, &[]);
    let document = json_document(&stdout, source);
    assert_real_output_valid(&schema, &document, source);
    assert_eq!(document["schema"], "sdsync.sync.v1");
    assert_eq!(document["result"]["changed"], true);
    assert!(
        document["result"]["elapsed_ms"].is_number(),
        "the executed branch must carry a full execution report: {document}"
    );

    let source = "sync --output json (already reconciled)";
    let (stdout, _) = scenario.run(&machine, &[]);
    let document = json_document(&stdout, source);
    assert_real_output_valid(&schema, &document, source);
    assert_eq!(document["schema"], "sdsync.sync.v1");
    assert_eq!(document["result"], json!({"changed": false}));
    assert_eq!(document["plan"]["summary"]["changes"], false);
}

/// The config surface emits its own record identifiers that this schema deliberately does not
/// govern. Pinning that boundary means adding one of them to `oneOf` fails here until real
/// output is fed through the validator too, instead of being silently assumed conformant.
/// `--result-record` lines from a real sync and a real plan conform to the shipped schema, and a
/// record that drops a counted field or invents a status is refused.
#[test]
fn real_result_records_conform_to_the_shipped_schema() {
    let schema = parsed_schema();
    let scenario = Scenario::additive("schema-result-record");
    let record = scenario.fixture.child("result.ndjson");
    let record_text = record.to_str().expect("UTF-8 record path").to_owned();

    for (command, source) in [
        ("plan", "plan --result-record"),
        ("sync", "sync --result-record"),
    ] {
        scenario.run(
            &[
                "--quiet",
                "--progress",
                "never",
                "--result-record",
                &record_text,
                command,
            ],
            &[],
        );
        let lines = json_records(
            &fs::read_to_string(&record).expect("record written"),
            source,
        );
        assert_eq!(lines.len(), 1, "{source}");
        for line in &lines {
            assert_real_output_valid(&schema, line, source);
            assert_eq!(line["schema"], "sdsync.result-record.v1");
        }
        if command == "sync" {
            assert_eq!(lines[0]["status"], "complete");
            assert!(lines[0]["result"]["recovered"].is_object());

            let mut stripped = lines[0].clone();
            stripped["result"]
                .as_object_mut()
                .unwrap()
                .remove("deferred");
            assert!(validate(&schema, &schema, &stripped, "$").is_err());
            let mut invented = lines[0].clone();
            invented["status"] = json!("mostly");
            assert!(validate(&schema, &schema, &invented, "$").is_err());

            // A completed job carries `error: null`; a failed one names its class, message and
            // entry, and nothing else.
            assert_eq!(lines[0]["error"], Value::Null);
            let mut failed = lines[0].clone();
            failed["status"] = json!("failed");
            failed["error"] = json!({
                "code": "local_io",
                "detail": "failed to read \"2026/a.jpg\": permission denied",
                "path": "2026/a.jpg",
            });
            assert_valid(&schema, &failed);
            failed["error"]["path"] = Value::Null;
            assert_valid(&schema, &failed);
            for invalid in [
                json!({"code": "bad luck", "detail": "x", "path": null}),
                json!({"code": "local_io", "detail": "x"}),
                json!({"code": "local_io", "detail": "x", "path": null, "stack": "y"}),
                json!("failed"),
            ] {
                let mut bad = lines[0].clone();
                bad["error"] = invalid;
                assert!(validate(&schema, &schema, &bad, "$").is_err(), "{bad}");
            }
            let mut missing = lines[0].clone();
            missing.as_object_mut().unwrap().remove("error");
            assert!(validate(&schema, &schema, &missing, "$").is_err());
        } else {
            assert_eq!(lines[0]["status"], "planned");
            assert_eq!(lines[0]["result"]["planned_only"], true);
        }
    }
}

#[test]
fn config_records_stay_outside_the_governed_schema_until_output_is_validated() {
    let schema = parsed_schema();
    let fixture = TestDir::new("schema-config-boundary");
    let environment = hermetic_environment(&fixture).to_owned();
    let source = fixture.child("source");
    fs::create_dir_all(&source).expect("create configured source directory");
    let config = fixture.write(
        "config.toml",
        format!(
            r#"default-profile = "alpha"

[profiles.alpha]
source = '{}'
remote = "/team/alpha"
url = "https://files.example.invalid/reverse-proxy"
username = "alpha-user"
no-vault = true
"#,
            source.to_str().expect("UTF-8 configured source path")
        )
        .as_bytes(),
    );
    let config = config.to_str().expect("UTF-8 config path");

    for command in [
        ["config", "path"],
        ["config", "validate"],
        ["config", "show"],
    ] {
        let label = command.join(" ");
        let (stdout, _) = run_cli(
            &environment,
            &[
                "--config", config, "--output", "json", command[0], command[1],
            ],
        );
        let document = json_document(&stdout, &label);
        let identifier = document["schema"].as_str().unwrap_or_default().to_owned();
        assert!(
            validate(&schema, &schema, &document, "$").is_err(),
            "`{label}` emits {identifier:?}, which docs/observability.schema.json now accepts. \
             Governed records must be validated from real output: add this command to the \
             real-output conformance tests rather than leaving it unchecked."
        );
    }
}
