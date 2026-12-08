# Comparison, exclusions, and deletion

The local source is authoritative. A run creates missing directories, uploads missing or changed
files, carries renames and moves on the NAS (below), and preserves remote-only entries by default.
Mirror behavior is opt-in.

## Comparison modes

| Mode | Same-path file is unchanged when | Trade-off |
| --- | --- | --- |
| `content` | size and File Station's server-side MD5 match; the modification time is not consulted, so equal bytes whose time moved (a `touch`, a restore, a daylight-saving shift, a DSM that did not keep the time an upload sent) are not re-sent | Safest and default; one server-side MD5 per same-size file, with no transfer. |
| `metadata` | size and whole-second mtime match (floor or rounded) | Avoids remote content hashes but cannot detect equal-size changes within the same second. |
| `size-only` | size matches | Fastest and weakest; use only when that correspondence is explicitly acceptable. |

Content mode compares with File Station's server-side MD5 (`SYNO.FileStation.MD5`), which DSM computes
without sending the file to the client. The deletion and server-copy guards are stricter: they act on
remote data, so they require the complete MD5, IEEE CRC32 and SHA-256 fingerprint, which DSM does not
compute and the client obtains by streaming the file. That needs download permission, but only for
the remote-only files a deletion would remove and the files a server-side copy would duplicate, a set
that is empty when nothing is being deleted or copied. Include that read traffic in bandwidth,
reverse-proxy timeout, and scheduling estimates for a first mirror run against a populated
destination.

## Renames and moves

A file renamed or moved locally is a new local name the NAS lacks, and an old NAS name nothing local
pairs with. The run can move that NAS file to the new name instead of uploading the new file: one
File Station `Rename` in the same folder, one `CopyMove` with `remove_src` to another folder, or the
`CopyMove` and then the `Rename` for another folder and another name. No byte crosses the wire for
the move, and a move is never a deletion: `max-delete`, `--max-total-delete` and the empty-source
guard do not count it.

Content alone does not say a file was renamed. Small notes, text files and templates often share
their bytes, and without `--delete` a remote-only file is often an archive kept on purpose. So which
NAS file may be moved depends on the run:

- **Without `--delete`, a file that was already remote-only is never renamed away.** A NAS file is
  moved only when the [verified-pair index](../pair-index.md) shows that its own local copy was renamed
  or moved away since the last run: the index recorded that local copy when it last proved the pair,
  and it is gone now. Then either the new file is that very file (`rename-identity`: the same device
  and inode, size and modification time; a `rename(2)`), or it is a copy of it that kept its time
  (`copy-then-delete`: another inode, the same size and modification time to the second, as a copy
  across volumes, an SMB client or `mv` across filesystems leaves it), and the NAS file is still as the
  index verified it. Anything else is uploaded and the NAS file kept, and the plan and the result count
  why under `moves_declined`: `local-twin-present` (a file the source still holds has the content: a
  deliberate duplicate), `archived-remote-only` (no record: it was already remote-only),
  `fresh-copy` (its local copy went away, but the new file is another inode with another time, such as
  a new file from a template), `remote-changed-since-verified`, or `no-rename-evidence` (no index).
  One `info: moves-declined` line per run sums them; `-v` names each file.
- **The index is Unix only, and on only with `--pair-index`** (the DSM package's default daemon
  engine passes it). On Windows, without the index, and in `metadata` or `size-only` mode, which keep
  no index, nothing is moved without `--delete`: renamed files are uploaded as before, and a moved
  file of 8 MiB or more may still be a verified server-side copy.
- **With `--delete`**, a mirror deletes a remote-only file anyway, so content alone moves it (`content`).
  A file tied by the index still ranks first.

In every case the proof is File Station's server-side MD5 of the NAS file against the MD5 of the new
file's live local fingerprint; the index only selects, and nothing is downloaded for the proof.

- Candidates are NAS files of the new file's size that nothing local pairs with, outside every
  excluded, DSM-managed or skipped path. They rank by tier, then the same name, then an agreeing
  modification time, then the same folder; at most four are proven per file, and at most 4096 per run,
  every file's best candidate first. `metadata` and `size-only` also require the NAS time to agree, so
  the moved file compares unchanged next run. `force` moves nothing.
- Candidates proven equal hold the same bytes, so several of them are not an ambiguity; each NAS file
  is moved to one new file at most, and each new file takes one, a rename by identity first.
- Before it moves, the run checks the NAS file is still what it proved, the old name is still absent
  locally, and the new name (and the old name in a new folder, which a move to a new folder and name
  passes through) is still free. A move that cannot be made before any byte moves is uploaded instead,
  in the same run, and named with its cause in the plan and result (`move_fallbacks`) and the event log
  (`entry.move_fallback`). Under `--delete` its old NAS file is then kept for the next mirror run,
  which deletes it under the usual guard (`move-fell-back-delete-next-run`).
- Each move names its tier in the plan (`tier`) and the result counts them (`moved_by_tier`).
- A renamed folder is carried file by file; without `--delete` its emptied old folder stays.
  Case-only renames are unchanged (see [Local and SMB sources](../local-and-smb-sources.md)).
- Without File Station `Rename` (or `CopyMove`, for another folder) a renamed file is uploaded, named
  `rename-unsupported`.

## Exclusions

Profile `excludes`, the source-root `.sdsyncignore`, and repeated `--exclude` rules use gitignore-style
matching. Rules are ordered, and `!` may re-include something excluded earlier:

```toml
excludes = ["target/", "*.tmp", ".cache/"]
```

```bash
synology-drive-sync plan --profile production \
  --exclude '*' \
  --exclude '!*.pdf'
```

Built-in default excludes come first, ahead of every rule above: `desktop.ini`, `Thumbs.db` and
`ehthumbs.db` (any case), `.DS_Store`, a macOS `Icon\r` file, and the lock and temporary files
office applications keep beside an open document: Office's `~$*` and `~*.tmp`, LibreOffice's
`.~lock.*#`, and Access's `*.laccdb` and `*.ldb` (extensions in any case). They are
never uploaded, and any copy already on the NAS is protected from `--delete`. Because they are ordinary
rules evaluated first, a rule of your own such as `!desktop.ini` re-includes one.

Command-line rules append to profile rules. Excluded local entries are outside the desired sync set;
review mirror plans carefully because a formerly included remote path can become remote-only.

Exclusion is decided **before** a name is checked for portability, so a rule can exclude a name the
tool would otherwise refuse to carry — a name such as `~scratch.txt`, a Windows device
stem such as `aux.h`, a trailing dot, a component over the length limit, or even a name that is not
valid UTF-8. Without a matching rule such a name no longer fails the run: it is set aside by name as an
`unsupported-entry` deferral (see [Partial runs, deferrals and skips](../observability.md#partial-runs-deferrals-and-skips)).
It is never uploaded, the NAS copy of it is never deleted, the rest of the tree syncs, and the run
exits `0` with a warning that names the path and the rule, on every run until the name is changed or
excluded. The same applies to a path that is too long once the destination prefix is prepended, a name
over 255 bytes, a FIFO, socket or device, and a modification time before 1970.

Rules always compare the pattern and the path Unicode-normalised (NFC), on every source: a rule typed
with a composed `é` excludes a decomposed `é` folder on a Linux or case-sensitive source, and the reverse.
Letter case is folded only when the source resolves names that way. The tool asks the filesystem rather
than assuming the platform: it first asks inside the root, looking up one of the root's own entries with
its letters' case swapped, because the root may be a mount point (a USB or CIFS volume) whose parent is
another filesystem. Only an empty root is answered by its own name in its parent directory, and only a
root neither can ask falls back to the platform default (folding on Windows and macOS). The first answer
decides; answers are never combined. An SMB share mounted on Linux can therefore fold, and a
case-sensitive macOS volume does not. The
matching applies to **both** walks. Under `--exclude report.pdf` on a folding source, a NAS-only
`Report.pdf` is excluded (never deleted, never overwritten) and a local `Report.pdf` is never uploaded,
whichever spelling either side uses. On a case-sensitive source the rules stay case-sensitive.

A rule also covers **both spellings of a pair** the run has matched: when a local folder was renamed
(`Reports` to `reports`) or differs from its NAS folder only by normalisation, a rule that excludes the
local spelling protects the NAS spelling from deletion and replacement, and a rule written against the
NAS spelling excludes the local content under the new one.

**What protects a NAS-only name from `--delete`.** On every source, including case- and
normalisation-folding ones (Windows NTFS, macOS APFS, most SMB mounts), a NAS-only name is protected when
either of two readings of your rules excludes it: the rules matched Unicode-normalised, with case folded
where the source folds (the reading the walks use), **or** the patterns exactly as typed, case-sensitive and
as spelled, against the NAS path. Protection only widens, so a negation (`!rule`) can never make deletable
a NAS-only name that the typed patterns exclude. For example, with `*.txt` and `!Report.txt`, a NAS-only
`report.txt` is kept on Windows even though the folding reading re-includes it, and with `*.txt` and
`!café.txt` (composed) a NAS-only decomposed `café.txt` is kept on macOS. Such names are reported as
protected, not deleted. Before this release those two cases were deleted on a folding source, because only
the folded reading protected there. Uploads, comparison and the two walks still use the folded reading
only: the negation still re-includes the local `Report.txt` for upload.
Content an exclude newly covers is left on the NAS exactly as it is. A file that an earlier release
uploaded before the rule matched it is **not** removed by this release or by a later `--delete`; delete it
by hand in File Station.

Both walks apply the same rules. On the destination side an excluded directory, and every DSM-managed
directory (`@eaDir`, `#recycle`, `#snapshot`, `@tmp`), is recorded but not descended into: nothing
under it can be compared, copied or deleted, so listing its contents would cost round trips and scan
budget for entries the planner discards. Case-portability checking skips them for the same reason — a
recycle bin holding both `Report.pdf` and `report.pdf` is not a reason to refuse a run.

The destination walk also sets aside, by name, what it cannot safely carry. A NAS name this tool
cannot address (a control character such as a stray `Icon
`, or a backslash) is never descended into,
compared, overwritten or deleted, and its folder and ancestors are kept: it is a lasting `remote-skipped`
warning rather than a failed run. A folder whose DSM `real_path` is somewhere else (a symbolic link
out of the destination) or one already walked is treated like a mount point: never descended, never
deleted through. The walk asks DSM for `real_path` on every listing and compares each child's real path
with its parent's relatively, so a volume prefix or an encrypted share's prefix does not make ordinary
folders look like links. If DSM reports no `real_path` at all for the destination, the link guard cannot
run; sync and plan print a warning and carry on, and the guard stays unverified until a real NAS answers
the [link questions](../production-acceptance.md#questions-only-a-real-nas-can-answer). When a
majority of the folders listed (and at least three) look like links, or the same holds for the files
checked, the run fails with the named cause `remote-real-path-unusable` instead of silently syncing
nothing there. Folders DSM listed without any real path are counted as `link_guard_unchecked` in the
result.

## Enabling mirror deletion

Deletion requires all applicable layers:

1. profile, environment, or CLI selects `delete`;
2. a per-profile `max-delete` permits the planned count;
3. a batch aggregate `max-total-delete` permits the total;
4. the execution path explicitly authorizes destructive operation;
5. fresh inventory/replan checks still match the reviewed safety conditions.

`--no-delete` can disable a profile or environment setting for one invocation. It also disarms
`allow-empty-source`, which exists only to authorise deletions: with deletion off there is nothing
for it to guard, so `--no-delete` alongside `allow-empty-source` from any source is valid and simply
deletes nothing.

The planner refuses deletion when the source contains no payload files unless
`allow-empty-source` is explicitly enabled alongside deletion. `/` can never be a destination, and
every removed path must remain a strict child of the configured root. Protected DSM-managed paths
remain out of scope.

## Failure ordering

Uploads, copies, directory creation, source stability checks, and required log delivery must succeed
before the later remote-only deletion phase. A changed source file, missing remote digest, stale
destination snapshot, cancellation request, or failed verification stops the run before unsafe
cleanup can continue.

Type conflicts that require replacing a remote entry (a local file where the NAS holds a folder, or
the reverse) are destructive and therefore follow the same deletion authorization and caps. A
conflict the run cannot carry no longer fails it. Without `--delete`, or when the NAS folder holds an
excluded, DSM-managed or mounted entry, only that path is set aside as a lasting `type-conflict`
skip: both sides are left as they are, nothing beneath it is written, and the run exits `0` with a
warning. A local entry whose NAS counterpart is a link (a symlink or a folder DSM resolves
elsewhere) is the lasting `remote-link` skip: nothing is written, deleted or descended at or beneath it.
A `--scope` that is, or lies beneath, a NAS link is not skipped but **refused**, exit `1`, before
anything is listed: a scoped run never writes or deletes through a link (see
[Partial runs, deferrals and skips](../observability.md#partial-runs-deferrals-and-skips)).

`sync` and `plan` take a scope set: `--scope` may be repeated, and `--scope-shallow FOLDER` (also
repeatable, `/` for the source root) names a folder whose direct files only are in scope. The realtime
daemon sends one element per folder that changed. A shallow folder's subfolders are left exactly as
they are on both sides: they are not listed, compared, created, replaced or deleted, and no
verified-pair record beneath them is pruned. The shallow folder itself may be created and is never
deleted, because what its subfolders hold was not read. With `--delete`, only remote-only files
directly inside it are deletion candidates. A local file where the NAS holds such a subfolder (or
the reverse) is the lasting `type-conflict` skip, and a whole-tree run settles it, as is a shallow
folder that is a file on the other side; nothing in that folder is deleted. A `--scope-shallow` that
names a file is that file alone. A path beneath a
`--scope` is dropped, and `--scope` wins over `--scope-shallow` of the same folder. A path that
leaves the source (`..`), a DSM-managed name, or more than 1024 paths in all is refused before
anything runs, and a link where an element should be is refused or never followed as for a single
scope. An element that exists on neither side is named (`scope_element_absent`); the run fails with
`scope_not_found` only when every element is absent. `status` and `resync` take one `--scope`.

A file or folder the NAS refuses by name or permission (DSM codes such as 418, 414, 407 or 105 once the
session is proven alive) is named and left out, and its siblings continue; see
[Partial runs, deferrals and skips](../observability.md#partial-runs-deferrals-and-skips). A refusal
that is really about the share is not hidden by that rule: when at least three refusals share one class
(permission, name, size, clash, folder-limit or create-failed) and they are more than half of what the
run considered (every planned folder, copy and upload plus the files already in sync), the run fails
once and names the class, DSM's answers and the paths, so a share that refuses everything cannot read
as a green run. On a large share that is already in sync, a new share-wide refusal can read amber with
every path named instead; that is the price of not blaming the share for three bad names.

A planned mirror deletion re-checks that the local path is still absent immediately before it
deletes the remote copy. If the local file reappeared in the meantime, the remote copy is kept and
the refusal is reported rather than the file being deleted. When a kept deletion is a directory's
child, the directory's own deletion is kept too, because a non-recursive delete of a directory that
still has a child could only fail. Neither fails the run, and the run then **uploads** the files it
kept, in a follow-up phase with the same preflight and verification as any other upload -- so the
mirror converges within the run rather than waiting for a later one. The counts are reported as
`deletes_skipped` and `kept_deletes_uploaded`.

Post-run reconciliation rebuilds the plan from live state and requires it to describe no remaining
work. It re-lists both sides in full, which is what proves nothing else moved, and verifies live
every pair the run touched (uploaded, copied, created, renamed, deleted or deferred) plus a canary
of 25 untouched pairs (2 on a run scoped below the source root with `--scope`). Every other pair
whose local size, times, device and inode and whose NAS size and times are exactly what the plan
pass saw keeps the digests the plan pass proved. A canary that disagrees makes the same pass verify
every pair live and is named (`reconcile-carry-canary-mismatch`).
What this gives up is a NAS content change during the run that leaves size, mtime and change time all
unchanged, which a write through the kernel cannot do; when the NAS reports no change time, a
same-size, same-mtime rewrite by another writer during the run is seen by the next run instead.
`--reconcile full` (command line only) restores the exhaustive pass.

Reconciliation judges what is left against the run's **first scan**, never against a clock. A path
the first walk did not hold (written, or moved or copied in while the run worked, which keeps an old
modification time), a path whose local kind, size, modification time or file identity moved since
the first walk, a path deleted locally while the run worked, and a NAS entry that appeared, vanished
or changed since the first listing where this run did not write, delete or rename it (and both
listings were whole there) changed while the run worked. Each is counted in `changed_during_run`
and named as a transient deferral (`source-changed`, `source-vanished` or `remote-changed`): the run
is partial (exit `3`), no alert is raised, and the next run carries it. Anything else is still a
failure (exit `1`), because it means the run did not do what it planned: a deletion this run made
that did not take, a write this run made that the NAS still disagrees with, a path in the first scan,
unchanged since, whose NAS copy still differs, a type conflict or case-only rename left unresolved,
and a missing destination root. With `--pair-index`, a path deferred this way in three consecutive runs
(a file always being written) is named `file-keeps-changing` instead: lasting, so the run is not partial,
still tried on every run, and cleared the first run it syncs. The same holds, under their own names,
for a file that stays unreadable (`source-stays-unreadable`), a checksum the NAS keeps failing
(`remote-digest-keeps-failing`) and a deletion DSM keeps refusing for a reason other than permission
(`delete-keeps-failing`). The failure names the first five operations with their action, path
and cause (`upload docs/a.pdf (in the first scan, unchanged since, and the NAS still differs)`),
counts only those that nothing excused, and puts the first path in the result record's `error.path`;
each named path is also logged as an `entry.skipped` warning with reason `reconciliation_pending`.

A run that fails after performing some of its work still reports that work. The plan and the counts
of what completed are printed before the failure is returned, and the machine-readable result carries
`failed: true` alongside them. With `--pair-index`, a failed run still stores the pairs it proved;
only those it planned to change on the NAS, and those reconciliation found unconverged, are left out
and named (`pair-index-failed-run`).

## Safe rollout

Keep `delete = false` until you have:

- externally verified uploaded bytes and Synology Drive indexing;
- enabled and manually tested an independent restore layer;
- exercised retry and interruption behavior;
- confirmed alerts and logs reach their owner;
- completed the disposable deletion-containment step in the
  [live-NAS acceptance runbook](../production-acceptance.md).

Start with a deliberately tiny deletion cap and inspect every plan. A mirror sync is not an
independent backup.
