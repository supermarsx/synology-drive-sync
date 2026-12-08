use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use crate::api::{RemoteEntry, RemoteInventory};
use crate::cancel::CancellationToken;
use crate::integrity::{ContentMatch, ContentMd5};
use crate::local::{
    EntryKind, IgnoreRules, LocalEntry, LocalInventory, SkipReason, SkippedEntry,
    fold_has_ancestor_in,
};
use crate::path::{RemoteRoot, depth, is_dsm_managed, nfc, portable_fold, validate_relative};
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompareMode {
    Content,
    Metadata,
    SizeOnly,
    /// Skip the comparison entirely and schedule every in-scope file for upload.
    ///
    /// This is destructive-adjacent: it replaces remote file content that may be identical or
    /// newer. It is never a default, is never implied by [`Scope`], and cannot be set from a
    /// configuration profile. It does not delete on its own; mirror deletion remains behind the
    /// separate delete option.
    Force,
}

impl CompareMode {
    /// Whether this mode requires plan-time content digests for the entries it may delete.
    ///
    /// [`Self::Force`] answers `true` alongside [`Self::Content`]. A deletion guard must never
    /// weaken as a side effect of a flag that was about uploading rather than about guarding:
    /// were `Force` merely "not `Content`", a forced mirror run would silently drop from
    /// digest-guarded deletion to size/mtime-guarded deletion with nothing in the output saying so.
    pub fn requires_deletion_digest(self) -> bool {
        matches!(self, Self::Content | Self::Force)
    }
}

/// The most elements a scope set may hold: the daemon's dirty-directory cap, past which it syncs
/// the whole tree instead.
pub const MAX_SCOPE_ELEMENTS: usize = 1024;

/// How deep one element of a [`Scope`] reaches.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ScopeDepth {
    /// The folder's direct children only (`--scope-shallow`). A child *directory* is not in scope:
    /// its contents are never listed, so nothing may be decided about it, not even whether to
    /// delete or replace it. Neither is the folder itself, for the same reason: it is walked and
    /// listed like an ancestor, and may be created, never deleted.
    Shallow,
    /// The path and everything beneath it (`--scope`).
    Recursive,
}

/// One element of a [`Scope`]: a source-relative path and how deep it reaches.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ScopeElement {
    pub path: String,
    pub depth: ScopeDepth,
}

/// A source-relative restriction: a set of folders or files, each either a whole subtree or one
/// folder's direct children (perf-design section 2). A single recursive element is the original
/// scope: one directory subtree, or one single file.
///
/// The same prefix predicate covers both: a file's relative path simply has no descendants. This
/// is what makes "resync exactly this file" expressible, which pointing the source and destination
/// at a subfolder cannot do.
///
/// Deliberately not a glob. A pattern language here would inherit the fragility that rules out
/// building a UI action on gitignore negation.
///
/// Normalised on construction, so two spellings of one set compare equal: elements are sorted, a
/// path at or beneath a recursive element is dropped (recursive wins), duplicates collapse, and a
/// recursive root is the whole tree. Never empty.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Scope(Vec<ScopeElement>);

impl Default for Scope {
    fn default() -> Self {
        Self::root()
    }
}

/// Whether `relative` is `path` or lies beneath it, `/`-delimited (`""` holds everything).
fn within(path: &str, relative: &str) -> bool {
    path.is_empty()
        || relative == path
        || relative
            .strip_prefix(path)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether `relative` is a strict ancestor of `path` (`""` is an ancestor of every other path).
fn strictly_above(relative: &str, path: &str) -> bool {
    if path.is_empty() || relative == path {
        return false;
    }
    relative.is_empty()
        || path
            .strip_prefix(relative)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The parent of a relative path (`""` for a top-level name).
fn parent_of(relative: &str) -> &str {
    relative.rsplit_once('/').map_or("", |(parent, _)| parent)
}

impl Scope {
    /// The unrestricted scope: the whole tree.
    pub fn root() -> Self {
        Self(vec![ScopeElement {
            path: String::new(),
            depth: ScopeDepth::Recursive,
        }])
    }

    /// Normalize and validate one caller-supplied recursive scope.
    pub fn parse(value: &str) -> Result<Self> {
        Self::from_parts(&[value.to_owned()], &[])
    }

    /// The set `--scope` (recursive) and `--scope-shallow` name, validated and normalised. Both
    /// empty is the whole tree.
    pub fn from_parts(recursive: &[String], shallow: &[String]) -> Result<Self> {
        let count = recursive.len().saturating_add(shallow.len());
        if count > MAX_SCOPE_ELEMENTS {
            return Err(Error::Configuration(format!(
                "a run takes at most {MAX_SCOPE_ELEMENTS} --scope and --scope-shallow paths, not \
                 {count}; sync the whole tree instead"
            )));
        }
        if count == 0 {
            return Ok(Self::root());
        }
        let mut elements = Vec::with_capacity(count);
        for (values, depth) in [
            (recursive, ScopeDepth::Recursive),
            (shallow, ScopeDepth::Shallow),
        ] {
            for value in values {
                elements.push(ScopeElement {
                    path: validated_scope_path(value)?,
                    depth,
                });
            }
        }
        Ok(Self::normalised(elements))
    }

    fn normalised(mut elements: Vec<ScopeElement>) -> Self {
        elements.sort();
        elements.dedup();
        let recursive: Vec<String> = elements
            .iter()
            .filter(|element| element.depth == ScopeDepth::Recursive)
            .map(|element| element.path.clone())
            .collect();
        if recursive.iter().any(String::is_empty) {
            return Self::root();
        }
        elements.retain(|element| {
            !recursive.iter().any(|path| {
                within(path, &element.path)
                    && !(element.depth == ScopeDepth::Recursive && *path == element.path)
            })
        });
        Self(elements)
    }

    /// The set's elements, sorted.
    pub fn elements(&self) -> &[ScopeElement] {
        &self.0
    }

    /// The one recursive path this scope is, when it is exactly one (`""` for the root). The
    /// commands that take a single scope (`status`, `resync`) refuse anything else.
    pub fn single(&self) -> Option<&str> {
        match self.0.as_slice() {
            [
                ScopeElement {
                    path,
                    depth: ScopeDepth::Recursive,
                },
            ] => Some(path),
            _ => None,
        }
    }

    /// The scope as one line for output: `docs`, or `2026/03 (shallow), 2026/11`.
    pub fn describe(&self) -> String {
        self.0
            .iter()
            .map(|element| match element.depth {
                ScopeDepth::Recursive if element.path.is_empty() => "/".to_owned(),
                ScopeDepth::Recursive => element.path.clone(),
                ScopeDepth::Shallow if element.path.is_empty() => "/ (shallow)".to_owned(),
                ScopeDepth::Shallow => format!("{} (shallow)", element.path),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The single path where there is one (`""` for the root, so existing records and tickets
    /// keep their spelling), and [`Self::describe`] otherwise.
    pub fn label(&self) -> Cow<'_, str> {
        match self.single() {
            Some(path) => Cow::Borrowed(path),
            None => Cow::Owned(self.describe()),
        }
    }

    pub fn is_root(&self) -> bool {
        self.single() == Some("")
    }

    /// Whether a *file* at `relative` is in scope: beneath a recursive element, or a direct child
    /// of a shallow one (or the shallow element itself, when it names a file). Status listings and
    /// the index's prune ask this; a decision about a directory asks [`Self::contains`].
    ///
    /// The comparison is `/`-delimited, so a scope of `docs` matches `docs/a` but never `docsets`.
    pub fn matches(&self, relative: &str) -> bool {
        self.0.iter().any(|element| match element.depth {
            ScopeDepth::Recursive => within(&element.path, relative),
            ScopeDepth::Shallow => {
                relative == element.path
                    || (!relative.is_empty() && parent_of(relative) == element.path)
            }
        })
    }

    /// Whether an entry of this kind at `relative` is in scope: may be compared, written,
    /// replaced or deleted. A file is in scope by [`Self::matches`]. A directory only beneath a
    /// recursive element: a shallow element's child directories and the shallow folder itself
    /// were never listed below their first level, so nothing about them is in this run's hands.
    pub fn contains(&self, relative: &str, is_dir: bool) -> bool {
        if !is_dir {
            return self.matches(relative);
        }
        self.0.iter().any(|element| {
            element.depth == ScopeDepth::Recursive && within(&element.path, relative)
        })
    }

    /// Whether `relative` is a directory the walks pass through without it being in scope: a
    /// strict ancestor of an element, or a shallow element's own folder.
    ///
    /// Ancestors are walked and inventoried so a scoped plan can still create the parent
    /// directories a scoped upload needs, but they are not themselves in scope, are never
    /// deleted, and never appear in a status listing.
    pub fn is_ancestor_of_scope(&self, relative: &str) -> bool {
        self.0.iter().any(|element| {
            strictly_above(relative, &element.path)
                || (element.depth == ScopeDepth::Shallow && relative == element.path)
        })
    }

    /// Whether an entry of this kind at `relative` may be in an inventory a plan of this scope is
    /// built from: in scope by its kind, or a directory the walks pass through.
    pub fn admits(&self, relative: &str, kind: EntryKind) -> bool {
        relative.is_empty()
            || self.contains(relative, kind == EntryKind::Directory)
            || (kind == EntryKind::Directory && self.is_ancestor_of_scope(relative))
    }

    /// Keep in both inventories only what this scope admits ([`Self::admits`]). A name either
    /// side holds as something the scope does not admit leaves both, so a shallow folder's child
    /// directory is never deleted, replaced or written over by a file of the same name: its
    /// contents were never listed. A no-op for the whole tree.
    ///
    /// A name that is in scope on one side only because the other side holds it as a folder (a
    /// local file where the NAS has a subfolder of a shallow folder, or the reverse) is not
    /// silently dropped: it is recorded as a skipped `type-conflict`, as a run without `--delete`
    /// records any such conflict, and a whole-tree run settles it.
    ///
    /// Called on every pair of inventories a scoped plan is built from, the plan pass's and
    /// reconciliation's alike, before anything is compared. [`build_plan`] refuses an inventory
    /// this was not applied to.
    pub fn confine(&self, local: &mut LocalInventory, remote: &mut RemoteInventory) {
        if self.is_root() {
            return;
        }
        // A name both sides hold as different kinds, where the folder was not listed whole: a
        // shallow element's own path that is a file on one side. Replacing either would decide
        // about what lies beneath the folder, which nobody listed.
        let unlisted_clash = |relative: &str, kind: EntryKind| {
            remote
                .entries
                .get(relative)
                .is_some_and(|entry| entry.kind != kind)
                && !self.contains(relative, true)
        };
        let out: BTreeSet<String> = local
            .entries
            .values()
            .filter(|entry| {
                !self.admits(&entry.relative, entry.kind)
                    || unlisted_clash(&entry.relative, entry.kind)
            })
            .map(|entry| entry.relative.clone())
            .chain(
                remote
                    .entries
                    .values()
                    .filter(|entry| !self.admits(&entry.relative, entry.kind))
                    .map(|entry| entry.relative.clone()),
            )
            .collect();
        for relative in &out {
            let local_kind = local.entries.remove(relative).map(|entry| entry.kind);
            let remote_kind = remote.entries.remove(relative).map(|entry| entry.kind);
            if let (Some(local_kind), Some(remote_kind)) = (local_kind, remote_kind)
                && local_kind != remote_kind
            {
                local.skipped.push(SkippedEntry {
                    relative: relative.clone(),
                    reason: SkipReason::TypeConflict {
                        detail: format!(
                            "the source holds a {} and the NAS a {} here, inside a folder this run \
                            reads shallow ({}); the folder's contents were not read, so neither is \
                            replaced, and a whole-tree run settles it",
                            local_kind.as_str(),
                            remote_kind.as_str(),
                            self.describe()
                        ),
                    },
                });
            }
        }
    }
}

/// One caller-supplied scope path, normalised and validated.
///
/// Accepts the same shape as any other relative path in this codebase, so a scope can never
/// name something the planner would refuse to map. Surrounding slashes are trimmed for
/// convenience; everything else that `validate_relative` rejects is rejected here. A path that
/// leaves the source (`..`) is refused here; one that leaves it through a link is never followed
/// by either walk (the local walk skips links, the remote one refuses them by name).
fn validated_scope_path(value: &str) -> Result<String> {
    let trimmed = value.trim_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.contains('\\') {
        return Err(Error::Configuration(format!(
            "scope {value:?} must use forward slashes, not backslashes"
        )));
    }
    validate_relative(trimmed)?;
    if trimmed.split('/').any(|part| part == "." || part == "..") {
        return Err(Error::Configuration(format!(
            "scope {value:?} must not contain . or .. components"
        )));
    }
    if is_dsm_managed(trimmed) {
        return Err(Error::Configuration(format!(
            "scope {value:?} names a DSM-managed directory, which is never synchronized"
        )));
    }
    Ok(trimmed.to_owned())
}

/// The smallest file a server-side copy may replace an upload for.
///
/// A copy is planned only on a strong fingerprint of its source, which the client reads by
/// downloading the remote file, and executing it costs a non-overwriting CopyMove task, its polls
/// and a live MD5 of the destination. Below this size those requests and the download outweigh
/// sending the bytes: on a DS416, a 10-file folder move of 2.5 MB is about 13 s as copies and about
/// 5 s as uploads (perf-design section 7.1). A smaller file is uploaded and verified, which is the
/// baseline every copy already falls back to, and no remote-only file that small is downloaded to
/// make it a copy source. Deletion guards are unaffected: they keep their strong fingerprint at
/// any size.
pub const SERVER_COPY_MIN_BYTES: u64 = 8 * 1024 * 1024;

/// The most NAS files whose server-side MD5 one new local file may ask for, to prove a move.
///
/// The best-ranked ones: the same name first, then an agreeing modification time, then the same
/// folder. Any candidate that proves equal holds the same bytes, so four is plenty for a rename and
/// bounds what a new file that merely shares its size with many remote-only files costs.
pub const MOVE_PROOF_CANDIDATES_PER_FILE: usize = 4;

/// The most move-proof MD5 tasks one run asks File Station for, over every new local file.
///
/// Spent on every new file's best candidate first, then on the others' second to fourth, so a
/// renamed folder of this many files is carried whole. A new file whose candidates did not fit is
/// uploaded, named `move-proof-budget`. Each task is a few requests and a read on the NAS, never a
/// transfer, and content mode already asks one per same-size pair it compares; the cap keeps a
/// first run against a destination full of remote-only files of common sizes from spending its time
/// on proofs.
pub const MOVE_PROOF_MD5_BUDGET: usize = 4096;

/// Why a source a mirror run planned to move is kept for its next run instead of deleted.
pub const MOVE_SOURCE_KEPT_CAUSE: &str = "move-fell-back-delete-next-run";

#[derive(Clone, Debug)]
pub struct PlanOptions {
    pub delete: bool,
    pub allow_empty_source: bool,
    pub max_delete: usize,
    pub compare: CompareMode,
    pub server_copy: bool,
    /// Whether this DSM offers File Station Rename, which every move needs: a move to another
    /// folder also needs CopyMove ([`Self::server_copy`]). Without it a renamed file is uploaded
    /// under its new name, named `rename-unsupported`.
    pub server_rename: bool,
    /// What the verified-pair index recorded about the local twins of remote-only files, read
    /// before planning. Under `delete = false` it is the only way a remote-only file becomes the
    /// source of a move; empty (unavailable), nothing is moved there. See [`RenameEvidence`].
    pub rename_evidence: RenameEvidence,
    /// Restricts which remote entries mirror deletion may consider.
    ///
    /// A scoped inventory also carries the directories between the destination root and the
    /// scope, so that a scoped upload's parents are known to exist and are not re-created. Those
    /// ancestors are outside the scope and have no local counterpart to match, which without this
    /// restriction would present the scope's own parent directories as remote-only and therefore
    /// deletable. Deletion is confined to the scope here rather than left to the empty-source
    /// fuse to catch by accident.
    pub scope: Scope,
}

impl PlanOptions {
    /// What move planning reads of these options.
    pub fn moves(&self) -> MoveOptions<'_> {
        MoveOptions {
            compare: self.compare,
            delete: self.delete,
            server_copy: self.server_copy,
            server_rename: self.server_rename,
            scope: &self.scope,
            evidence: &self.rename_evidence,
        }
    }
}

/// What move planning, and the digest pass that proves a move, need to know about the run.
#[derive(Clone, Copy, Debug)]
pub struct MoveOptions<'a> {
    pub compare: CompareMode,
    /// Decides the spelling resolution, as everywhere else in planning.
    pub delete: bool,
    /// CopyMove is available: a move to another folder.
    pub server_copy: bool,
    /// Rename is available: every move.
    pub server_rename: bool,
    pub scope: &'a Scope,
    /// The local twins the verified-pair index recorded. See [`RenameEvidence`].
    pub evidence: &'a RenameEvidence,
}

/// Why the planner scheduled an action. Every variant names what the planner actually observed:
/// either a comparison it performed, or a comparison it could not perform. A mode that never
/// reads content cannot report a content difference, and an uncompared digest is never one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChangeReason {
    /// No remote entry exists at the mapped path.
    MissingRemote,
    /// Sizes differ. This is the only comparison `--compare size-only` makes.
    SizeDiffers,
    /// Sizes agree and the File Station-resolution modification times differ.
    MtimeDiffers,
    /// Sizes agree and the content digests were both present and did not compare equal. The
    /// comparison is by MD5: File Station's server-side digest is the only one the NAS computes
    /// without a transfer. The full MD5/CRC32/SHA-256 fingerprint guards deletions and server copies.
    ContentDiffers,
    /// Sizes and modification times agree but the local file carries no digest, so no content
    /// comparison happened. The file is scheduled rather than assumed equal.
    LocalDigestUnavailable,
    /// Sizes and modification times agree but File Station produced no MD5 digest for the remote
    /// file, so no content comparison happened. The file is scheduled rather than assumed equal.
    RemoteDigestUnavailable,
    /// A remote entry of the other kind occupies the path and is replaced.
    TypeReplaced,
    /// No comparison was performed because the run asked for an unconditional re-upload.
    Forced,
}

impl ChangeReason {
    /// Every reason, in declaration order: the published schema's `changeReason` enum is this list.
    pub const ALL: [Self; 8] = [
        Self::MissingRemote,
        Self::SizeDiffers,
        Self::MtimeDiffers,
        Self::ContentDiffers,
        Self::LocalDigestUnavailable,
        Self::RemoteDigestUnavailable,
        Self::TypeReplaced,
        Self::Forced,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingRemote => "missing-remote",
            Self::SizeDiffers => "size-differs",
            Self::MtimeDiffers => "mtime-differs",
            Self::ContentDiffers => "content-differs",
            Self::LocalDigestUnavailable => "local-digest-unavailable",
            Self::RemoteDigestUnavailable => "remote-digest-unavailable",
            Self::TypeReplaced => "type-replaced",
            Self::Forced => "forced",
        }
    }

    /// The comparison behind the reason, phrased for a human plan line.
    pub fn detail(self) -> &'static str {
        match self {
            Self::MissingRemote => "no remote entry at this path",
            Self::SizeDiffers => "local and remote sizes differ",
            Self::MtimeDiffers => "size equal, modification time differs",
            Self::ContentDiffers => "size equal, MD5 content digests differ",
            Self::LocalDigestUnavailable => {
                "size and time equal, no local MD5 content digest, uploading unverified"
            }
            Self::RemoteDigestUnavailable => {
                "size and time equal, no MD5 content digest from the NAS, uploading unverified"
            }
            Self::TypeReplaced => "remote entry has the conflicting kind",
            Self::Forced => "comparison skipped, forced re-upload overwrites the remote copy",
        }
    }
}

#[derive(Clone, Debug)]
pub struct CreateAction {
    pub relative: String,
    pub remote_path: String,
    pub reason: ChangeReason,
}

#[derive(Clone, Debug)]
pub struct UploadAction {
    pub local: LocalEntry,
    pub remote_path: String,
    pub reason: ChangeReason,
    /// What the destination held at plan time, when this upload overwrites a file.
    ///
    /// `None` when nothing was there (or a directory that a pre-delete removes first). The executor
    /// re-checks it immediately before writing, so an upload never overwrites a remote file that
    /// changed after the plan compared it.
    pub expected_remote: Option<RemoteSnapshot>,
}

#[derive(Clone, Debug)]
pub struct CopyAction {
    pub from_relative: String,
    pub from_remote_path: String,
    pub to_relative: String,
    pub to_remote_path: String,
    pub local: LocalEntry,
    pub expected_size: u64,
    pub content_md5: ContentMd5,
    pub source_snapshot: RemoteSnapshot,
}

#[derive(Clone, Debug)]
pub struct DestinationGuard {
    pub remote_path: String,
    pub local: LocalEntry,
    pub expected_size: u64,
    pub expected_mtime_seconds: i64,
    pub content_md5: ContentMd5,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteSnapshot {
    pub kind: EntryKind,
    pub size: u64,
    pub mtime_seconds: i64,
    pub content_md5: Option<ContentMd5>,
    /// Deleting descendants changes a directory's mtime. Such directories are instead
    /// guarded by their kind, size, observed emptiness, and File Station's nonrecursive delete.
    pub require_mtime: bool,
}

#[derive(Clone, Debug)]
pub struct DeleteAction {
    pub relative: String,
    /// Where the entry's local counterpart would be: [`Self::relative`] through the plan's
    /// pairing, so spelled the local way under a case-renamed or a normalisation-paired folder.
    ///
    /// Recorded at plan time, from the one pairing the plan used to decide that the entry is
    /// absent locally, so execution re-checks the path the planner checked. Derived again at
    /// execution from the renames alone, a file recreated under an NFD folder paired with the NAS's
    /// NFC one read as absent, and its NAS copy was deleted beside it (D3-6); a kept deletion under
    /// a renamed folder was looked up by its NAS spelling and never uploaded (D3-7).
    pub local_relative: String,
    pub remote_path: String,
    pub kind: EntryKind,
    pub type_conflict: bool,
    pub snapshot: RemoteSnapshot,
    /// Present only when this mirror deletion removes the source of a verified server copy.
    pub destination_guard: Option<DestinationGuard>,
}

/// A case-only rename, carried by File Station Rename rather than by an upload and a deletion.
///
/// The NAS entry keeps its content, its DSM-managed children (`@eaDir` thumbnails) and its Drive
/// version history. Everything else the plan does to that entry is planned against its current
/// spelling, and the rename runs after every other operation, deepest first, so each one names its
/// parent by the spelling the parent still has.
#[derive(Clone, Debug)]
pub struct RenameAction {
    /// The local spelling the entry takes.
    pub relative: String,
    /// The entry as the plan found it.
    pub from_relative: String,
    pub from_remote_path: String,
    /// The new final component.
    pub new_name: String,
    /// Where the entry is once renamed, under its parent's current spelling.
    pub to_remote_path: String,
    pub kind: EntryKind,
}

/// A local rename or move carried on the NAS, instead of uploading the file under its new name.
///
/// Planned only on proof: the NAS file `from` is remote-only, has the new local file's size, and
/// File Station's server-side MD5 of it equals the MD5 of the new file's live local fingerprint.
/// Nothing is downloaded for the proof, and the move destroys no bytes: they keep existing under
/// the new name. A move is never a deletion. It is outside [`SyncPlan::delete_count`], so
/// `max_delete`, `--max-total-delete` and the empty-source fuse do not count it, under `delete =
/// false` as under `delete = true`.
///
/// Every failure before bytes move falls back to a verified upload in the same run, named with its
/// cause; the source is then kept (and, under a mirror run, deleted by the next one).
#[derive(Clone, Debug)]
pub struct MoveAction {
    /// The NAS file carried, as the plan found it.
    pub from_relative: String,
    pub from_remote_path: String,
    /// Where the NAS file's local counterpart would be (its old local spelling). The executor
    /// re-checks it is still absent: a file back at its old name is not moved away from it.
    pub from_local_relative: String,
    /// The new local file.
    pub to_relative: String,
    /// The NAS path an upload of the new file would have written, verbatim.
    pub to_remote_path: String,
    pub local: LocalEntry,
    pub expected_size: u64,
    /// The new file's MD5, which File Station's MD5 of the source equalled.
    pub content_md5: ContentMd5,
    /// What the comparison established: MD5 (the server-side digest) or every digest.
    pub proof: ContentMatch,
    /// What ties the new file to the NAS file beyond their content.
    pub tier: MoveTier,
    /// The source as listed: kind, size and modification time, re-checked before the move.
    pub source_snapshot: RemoteSnapshot,
    pub steps: MoveSteps,
    /// The run deletes remote-only entries. A move that falls back to an upload then keeps its
    /// source for the next mirror run, named [`MOVE_SOURCE_KEPT_CAUSE`], instead of deleting it.
    pub mirror: bool,
}

/// The File Station requests one move takes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MoveSteps {
    /// The same folder: one Rename to the new name.
    Rename { new_name: String },
    /// Another folder, the same name: one CopyMove with `remove_src`.
    Move { destination_folder: String },
    /// Another folder and a new name: the CopyMove first, to `intermediate` (the new folder, the
    /// old name), then the Rename. The step with the most ways to fail runs while nothing has
    /// changed yet, and what a failed Rename leaves is in the folder the user is looking at, where
    /// the next run pairs it as a same-folder rename.
    MoveThenRename {
        destination_folder: String,
        intermediate: String,
        new_name: String,
    },
}

impl MoveSteps {
    /// The wire name, as the plan document publishes it.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Rename { .. } => "rename",
            Self::Move { .. } => "move",
            Self::MoveThenRename { .. } => "move-then-rename",
        }
    }

    /// Where the first step of a two-step move leaves the file.
    pub fn intermediate(&self) -> Option<&str> {
        match self {
            Self::MoveThenRename { intermediate, .. } => Some(intermediate),
            Self::Rename { .. } | Self::Move { .. } => None,
        }
    }
}

/// Why a new local file with a move candidate was uploaded instead of carried by a move.
///
/// The wire names ([`Self::as_str`]) are part of the plan and result documents.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum MoveFallbackCause {
    /// Every candidate's server-side MD5 differs from the new file's.
    ContentDiffers,
    /// No MD5 could be had for a candidate (the NAS has no MD5 API, or could not compute it).
    Md5Unavailable,
    /// The run's move-proof MD5 budget ([`MOVE_PROOF_MD5_BUDGET`]) was spent before this file.
    ProofBudget,
    /// The NAS lacks the File Station API the move needs (Rename, or CopyMove for another folder).
    RenameUnsupported,
    /// A move to another folder and a new name passes through the old name in the new folder,
    /// and that name is taken, or another file of the plan is written there.
    IntermediateTaken,
    /// Every candidate proven equal was already carried to another new file.
    CandidateTaken,
    /// A path of the move has a comma whose part before it is another NAS entry (NAS question N1).
    CommaAmbiguous,
    /// The old name exists locally again, or its absence could not be established.
    OldNameBack,
    /// The NAS file is no longer what the plan proved.
    SourceChanged,
    /// File Station did not carry the move (the task did not start, or failed with nothing at the
    /// destination).
    MoveFailed,
}

impl MoveFallbackCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ContentDiffers => "content-differs",
            Self::Md5Unavailable => "md5-unavailable",
            Self::ProofBudget => "move-proof-budget",
            Self::RenameUnsupported => "rename-unsupported",
            Self::IntermediateTaken => "intermediate-taken",
            Self::CandidateTaken => "candidate-taken",
            Self::CommaAmbiguous => "comma-ambiguous",
            Self::OldNameBack => "old-name-back",
            Self::SourceChanged => "source-changed",
            Self::MoveFailed => "move-failed",
        }
    }

    /// One phrase for an operator.
    pub fn describe(self) -> &'static str {
        match self {
            Self::ContentDiffers => "no NAS file of its size has its content",
            Self::Md5Unavailable => "the NAS gave no MD5 to prove a candidate equal",
            Self::ProofBudget => "the run's move-proof budget was spent",
            Self::RenameUnsupported => "this DSM lacks the File Station API the move needs",
            Self::IntermediateTaken => "the name the move passes through is taken",
            Self::CandidateTaken => "every NAS file proven equal was carried to another file",
            Self::CommaAmbiguous => "a comma in its NAS path makes the move unsafe",
            Self::OldNameBack => "its old name exists locally again",
            Self::SourceChanged => "the NAS file changed after planning",
            Self::MoveFailed => "File Station did not carry the move",
        }
    }

    /// Every cause, so readers can be checked against the whole vocabulary.
    pub const ALL: [Self; 10] = [
        Self::ContentDiffers,
        Self::Md5Unavailable,
        Self::ProofBudget,
        Self::RenameUnsupported,
        Self::IntermediateTaken,
        Self::CandidateTaken,
        Self::CommaAmbiguous,
        Self::OldNameBack,
        Self::SourceChanged,
        Self::MoveFailed,
    ];
}

impl std::fmt::Display for MoveFallbackCause {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A new local file the plan uploads although a NAS file could have been moved to it, and why.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MoveFallback {
    /// The new local file, uploaded instead.
    pub relative: String,
    /// The best-ranked NAS file the move would have carried, when one was asked about.
    pub from_relative: Option<String>,
    pub cause: MoveFallbackCause,
}

/// A NAS file a mirror run keeps instead of deleting, because it was planned as the source of a
/// move that fell back to an upload. Named [`MOVE_SOURCE_KEPT_CAUSE`]; the next mirror run deletes
/// it under its usual guard. Nothing was downloaded to guard its deletion in this run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeptMoveSource {
    pub relative: String,
    pub remote_path: String,
}

/// What ties a move's new local file to the NAS file it carries, beyond their content.
///
/// Content equality alone does not say a file was renamed: small notes and templates often share
/// their bytes, and under `delete = false` a remote-only file is often an archive the user means
/// to keep. So under `delete = false` a remote-only file is a move source only on evidence that
/// its own local twin was renamed or moved away since the last run (the first two tiers); under
/// `delete = true` a mirror deletes it anyway, so content alone is enough, the tiers ranking first.
/// The proof is always File Station's MD5 of the NAS file against the new file's live
/// fingerprint: the tier selects, it never proves.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum MoveTier {
    /// `rename(2)`: the verified-pair index recorded the NAS file's local twin at its old name,
    /// which is gone, and the new file is that very file: the same device and inode, size and
    /// modification time. The NAS file is as the index verified it.
    RenameIdentity,
    /// A copy and a delete (a copy across volumes, an SMB client, `mv` across filesystems): the
    /// recorded twin is gone, and the new file, another inode, has its size and modification time
    /// (to the second). The NAS file is as the index verified it.
    CopyThenDelete,
    /// Content alone, under `delete = true` only.
    Content,
}

impl MoveTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RenameIdentity => "rename-identity",
            Self::CopyThenDelete => "copy-then-delete",
            Self::Content => "content",
        }
    }

    pub const ALL: [Self; 3] = [Self::RenameIdentity, Self::CopyThenDelete, Self::Content];
}

impl std::fmt::Display for MoveTier {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Why a new local file was uploaded although a remote-only NAS file of its size, or a file the
/// source still holds, might have held its content: under `delete = false` no remote-only file is
/// a move source without evidence it was renamed or moved away. Counted, not named per path.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum MoveDeclineCause {
    /// A file the source still holds has the new file's content on the NAS: a deliberate
    /// duplicate, which is never a move.
    LocalTwinPresent,
    /// The remote-only files of its size were already remote-only before the last run: archives,
    /// never renamed away under `delete = false`.
    ArchivedRemoteOnly,
    /// A remote-only file of its size lost its local twin since the last run, but the new file is
    /// another inode with another modification time: a new file from a template, or the same
    /// content by chance.
    FreshCopy,
    /// The remote-only files of its size that lost their local twin changed on the NAS since the
    /// index verified them.
    RemoteChangedSinceVerified,
    /// The verified-pair index is off, unusable or not bound to this source, so no remote-only file
    /// can be told from an archive: nothing is moved under `delete = false`.
    NoRenameEvidence,
}

impl MoveDeclineCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalTwinPresent => "local-twin-present",
            Self::ArchivedRemoteOnly => "archived-remote-only",
            Self::FreshCopy => "fresh-copy",
            Self::RemoteChangedSinceVerified => "remote-changed-since-verified",
            Self::NoRenameEvidence => "no-rename-evidence",
        }
    }

    /// One phrase for an operator.
    pub fn describe(self) -> &'static str {
        match self {
            Self::LocalTwinPresent => "a file the source still holds has its content",
            Self::ArchivedRemoteOnly => {
                "the remote-only files of its size were already remote-only"
            }
            Self::FreshCopy => "it is not the file whose local copy went away",
            Self::RemoteChangedSinceVerified => {
                "the remote-only file it could be changed on the NAS since it was verified"
            }
            Self::NoRenameEvidence => "the verified-pair index is not available to tell a rename",
        }
    }

    pub const ALL: [Self; 5] = [
        Self::LocalTwinPresent,
        Self::ArchivedRemoteOnly,
        Self::FreshCopy,
        Self::RemoteChangedSinceVerified,
        Self::NoRenameEvidence,
    ];
}

impl std::fmt::Display for MoveDeclineCause {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A new local file uploaded rather than moved, for a [`MoveDeclineCause`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MoveDecline {
    pub relative: String,
    /// The file the source still holds, for [`MoveDeclineCause::LocalTwinPresent`].
    pub from_relative: Option<String>,
    pub cause: MoveDeclineCause,
}

/// What the verified-pair index recorded for one local path when it last proved it paired with
/// its NAS file: the facts both sides had.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TwinRecord {
    pub size: u64,
    pub local_mtime_ns: i64,
    pub device: u64,
    pub inode: u64,
    pub remote_mtime: i64,
    pub remote_ctime: Option<i64>,
    pub remote_crtime: Option<i64>,
}

impl TwinRecord {
    /// Whether the NAS file is still as the index verified it.
    fn matches_remote(&self, entry: &RemoteEntry) -> bool {
        entry.kind == EntryKind::File
            && entry.size == self.size
            && entry.mtime_seconds == self.remote_mtime
            && self
                .remote_ctime
                .is_none_or(|ctime| entry.ctime_seconds == Some(ctime))
            && self
                .remote_crtime
                .is_none_or(|crtime| entry.crtime_seconds == Some(crtime))
    }

    fn local_mtime_ms(&self) -> i64 {
        self.local_mtime_ns.div_euclid(1_000_000)
    }

    /// The tier a new local file has against this record, when it has one.
    fn tier_for(&self, local: &LocalEntry) -> Option<MoveTier> {
        if local.size != self.size {
            return None;
        }
        let same_mtime = if local.times.is_known() {
            local.times.mtime_ns == self.local_mtime_ns
        } else {
            local.mtime_ms == self.local_mtime_ms()
        };
        if same_mtime
            && local.identity.is_known()
            && local.identity.device == self.device
            && local.identity.inode == self.inode
        {
            return Some(MoveTier::RenameIdentity);
        }
        local_times_agree(local.mtime_ms, self.local_mtime_ms()).then_some(MoveTier::CopyThenDelete)
    }
}

/// Whether two local modification times describe the same moment to the second: a copy keeps the
/// time it copies, at the precision the destination holds.
fn local_times_agree(left_ms: i64, right_ms: i64) -> bool {
    left_ms.abs_diff(right_ms) < 1000 || left_ms.div_euclid(1000) == right_ms.div_euclid(1000)
}

/// The evidence the verified-pair index holds about the local twins of remote-only NAS files: for
/// each one, the record at its local spelling, when the index has one.
///
/// The index is keyed by local path, and a record whose local file is gone is dropped only when a
/// run commits, so the run that first sees a rename still finds the record of the old name. A
/// remote-only file with no record was already remote-only at an earlier run. Read before planning
/// ([`rename_evidence_wanted`]); never served as content proof.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RenameEvidence {
    /// The index could be read for this run: on, bound to this source, and sound.
    pub available: bool,
    /// Keyed by the remote relative of a remote-only file: the record at its local spelling.
    pub records: BTreeMap<String, TwinRecord>,
}

#[derive(Clone, Debug)]
pub struct SyncPlan {
    /// The local tree this plan was derived from.
    ///
    /// Carried because execution has to re-ask a question planning already asked: a mirror
    /// deletion's precondition is that the path is absent *locally*, and the only thing that can
    /// re-check it at delete time is the root the inventory was walked from. Every other input to
    /// the plan is either remote or already recorded per action.
    pub source_root: PathBuf,
    /// The part of the destination this plan describes.
    ///
    /// Carried for the same reason as `source_root`: execution takes its own fresh inventories to
    /// re-verify every snapshot it is about to act on, and those inventories have to cover exactly
    /// what the plan covers. Taken at the root instead, a `--scope docs/q3` run paid a full
    /// unscoped recursive walk of a 100,000-entry destination per snapshot batch — up to four per
    /// run, and the very expense `--scope` exists to avoid — and could be failed *after its uploads
    /// had landed* by a subtree it was explicitly told to ignore returning a permission error.
    pub scope: Scope,
    /// The exclusion rules this plan was built under.
    ///
    /// Carried so the executor's inventories prune what the planner's pruned. A walk that descends
    /// into `@eaDir` when the planning walk did not is not merely slower: it answers a different
    /// question about which entries exist.
    pub rules: IgnoreRules,
    pub pre_deletes: Vec<DeleteAction>,
    pub creates: Vec<CreateAction>,
    /// Local renames and moves carried on the NAS. Executed after folder creates, before copies
    /// and uploads.
    pub moves: Vec<MoveAction>,
    pub copies: Vec<CopyAction>,
    pub uploads: Vec<UploadAction>,
    pub post_deletes: Vec<DeleteAction>,
    /// Case-only renames, deepest first. Executed last.
    pub renames: Vec<RenameAction>,
    /// New local files with a move candidate that are uploaded instead, each with its cause.
    pub move_fallbacks: Vec<MoveFallback>,
    /// NAS files a mirror run keeps for its next run, because a move planned from them fell back
    /// to an upload (see [`KeptMoveSource`]).
    pub move_sources_kept: Vec<KeptMoveSource>,
    /// New local files uploaded rather than moved because nothing showed a remote-only file was
    /// theirs, renamed or moved away (see [`MoveDeclineCause`]). Counted by cause in the plan and
    /// result documents.
    pub moves_declined: Vec<MoveDecline>,
    pub unchanged_files: usize,
    pub protected_entries: usize,
    pub upload_bytes: u64,
    /// Paths this plan neither carries nor deletes, and why, sorted by path.
    ///
    /// The local walk's skips, plus the spelling conflicts the planner could not resolve. Each one
    /// used to fail the whole run; now only its own path is left alone, on both sides, and the run
    /// reports it.
    pub skipped: Vec<SkippedEntry>,
    /// NAS folders the remote walk listed, or passed through on the way to the scope, without a
    /// real path to check their entries against, so a link there was walked like a folder (G-11).
    ///
    /// Not the planner's to know: the caller sets it from the walk the plan was built on
    /// ([`crate::api::ScopedRemoteInventory::link_guard_unchecked`]). Zero means the link guard ran
    /// everywhere it was needed; more is a lasting, named warning.
    pub link_guard_unchecked: usize,
    /// What the verified-pair index did for this plan's digest pass, when one was asked for.
    /// Not the planner's to know: the caller sets it (`--pair-index`).
    pub pair_index: Option<crate::pair_index::IndexReport>,
    /// What the request-floor shortcuts did for the run this plan belongs to, when the caller knows
    /// (the run's own client counts them). Not the planner's to know: the caller sets it, so a run
    /// with nothing to do, which has no completion, still reports it in its result record.
    pub request_floor: Option<crate::api::RequestFloorCounters>,
}

impl SyncPlan {
    /// A plan that does nothing, for a run refused before anything was compared.
    pub fn nothing(source_root: PathBuf, scope: Scope, rules: IgnoreRules) -> Self {
        Self {
            source_root,
            scope,
            rules,
            pre_deletes: Vec::new(),
            creates: Vec::new(),
            moves: Vec::new(),
            copies: Vec::new(),
            uploads: Vec::new(),
            post_deletes: Vec::new(),
            renames: Vec::new(),
            move_fallbacks: Vec::new(),
            move_sources_kept: Vec::new(),
            moves_declined: Vec::new(),
            unchanged_files: 0,
            protected_entries: 0,
            upload_bytes: 0,
            skipped: Vec::new(),
            link_guard_unchecked: 0,
            pair_index: None,
            request_floor: None,
        }
    }

    /// Deletions only: a move is never one.
    pub fn delete_count(&self) -> usize {
        self.pre_deletes.len() + self.post_deletes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pre_deletes.is_empty()
            && self.creates.is_empty()
            && self.moves.is_empty()
            && self.copies.is_empty()
            && self.uploads.is_empty()
            && self.post_deletes.is_empty()
            && self.renames.is_empty()
    }
}

/// Select the minimum remote files whose content is needed to build a content-mode plan.
/// Same-path equal-size files need a digest for comparison. Remote-only files are considered
/// only when CopyMove is available, they are at least [`SERVER_COPY_MIN_BYTES`], and their
/// size/basename can satisfy a supported copy action.
pub fn select_remote_content_hashes(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    server_copy: bool,
) -> BTreeSet<String> {
    select_remote_content_hashes_for_plan(local, remote, rules, server_copy, false)
}

/// Select the remote files whose digests guard a mirror deletion, and nothing else.
///
/// This is the subset [`select_remote_content_hashes_for_plan`] adds for `delete = true`. It is
/// exposed separately for [`CompareMode::Force`], which performs no comparison and therefore needs
/// no comparison digests, but must still guard every entry it could delete exactly as content mode
/// does. The cost is bounded by the delete-candidate set rather than by the whole scope.
pub fn select_deletion_guard_hashes(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
) -> BTreeSet<String> {
    select_deletion_guard_hashes_excluding(local, remote, rules, &[])
}

/// [`select_deletion_guard_hashes`], leaving out the deletions a short listing of one of
/// `incomplete` withholds anyway.
pub fn select_deletion_guard_hashes_excluding(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    incomplete: &[String],
) -> BTreeSet<String> {
    let resolution = resolve(local, remote, rules, true, Vec::new());
    deletion_guard_candidates(local, remote, rules, &resolution, incomplete)
}

/// The remote files a mirror deletion could actually remove, which are the only ones whose
/// deletion guard is worth a download.
///
/// A file the plan can never delete -- shielded because the local walk skipped its counterpart
/// (a OneDrive placeholder, a SYSTEM file, a link), because its spelling could not be resolved, or
/// because the listing of its folder came back short -- used to be selected anyway. Its strong
/// digest is a full download, paid on every run (and again for reconciliation), for a deletion the
/// plan then declined. The same shield and the same short-listing rule that decide the deletion
/// now decide the download.
fn deletion_guard_candidates(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    resolution: &Resolution,
    incomplete: &[String],
) -> BTreeSet<String> {
    let mut selected = BTreeSet::new();
    for entry in remote.entries.values() {
        // An empty file's content is known without reading it, so its deletion is guarded by its
        // size alone. See `deletion_snapshot`.
        if entry.kind != EntryKind::File
            || entry.size == 0
            || is_protected(entry, rules, &resolution.pairs)
            || resolution.shield.covers(&entry.relative)
            || resolution.is_leftover(&entry.relative)
        {
            continue;
        }
        let is_delete_candidate = resolution
            .pairs
            .local_of(local, &entry.relative)
            .is_none_or(|local_entry| local_entry.kind != EntryKind::File);
        // A type-conflict pre-delete (a local file above it) is not withheld by a short listing;
        // only a mirror deletion is.
        if is_delete_candidate
            && (!listing_withholds(&entry.relative, incomplete)
                || has_local_file_ancestor(&entry.relative, local))
        {
            selected.insert(entry.relative.clone());
        }
    }
    selected
}

/// The remote files whose deletion guard [`select_deletion_guard_hashes_excluding`] left out
/// because a short listing withholds their deletion anyway.
///
/// Their deletion is planned before it is withheld, and a content-mode deletion without its
/// digest fails the plan closed. So the caller takes each one out of the run up front, by name,
/// as the listing-incomplete deferral it would have become.
pub fn deletions_withheld_by_listing(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    incomplete: &[String],
) -> BTreeSet<String> {
    if incomplete.is_empty() {
        return BTreeSet::new();
    }
    let resolution = resolve(local, remote, rules, true, Vec::new());
    let everything = deletion_guard_candidates(local, remote, rules, &resolution, &[]);
    let selected = deletion_guard_candidates(local, remote, rules, &resolution, incomplete);
    everything.difference(&selected).cloned().collect()
}

/// Whether a short listing of one of `incomplete` withholds a mirror deletion of `relative`.
///
/// The folder itself, its direct children and every folder above it are withheld: an entry missing
/// from a short listing may simply be one DSM did not return.
pub fn listing_withholds(relative: &str, incomplete: &[String]) -> bool {
    if incomplete.is_empty() {
        return false;
    }
    let parent = relative.rfind('/').map_or("", |slash| &relative[..slash]);
    incomplete.iter().any(|directory| {
        parent == directory
            || relative == directory
            || directory
                .strip_prefix(relative)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Select the remote files a same-path comparison needs a digest for, and nothing else.
///
/// These are the entries where local and remote agree on size, so only a digest can separate
/// "identical" from "changed". A size difference short-circuits before any digest is read.
///
/// A modification time difference does not. Content mode used to upload every same-size file whose
/// time had moved without looking at its content: every file on a FAT32 volume after a daylight
/// saving change, every file after a restore or a `touch`, and every file on every run on a DSM that
/// does not keep the time an upload sends. One server-side MD5 now settles each of those instead of
/// a full transfer. Metadata mode never asks for these, so its cost is unchanged.
///
/// This set is the whole tree in the steady state, which is exactly why its digests must be cheap
/// to obtain. Nothing here guards a mutation -- the answer only decides whether to upload -- so an
/// MD5 comparison is sufficient and [`select_strong_remote_digests`] carries the rest.
///
/// `delete` is the run's own: it decides whether a case-only rename pairs the two spellings, and
/// so which remote file a local one is compared with.
pub fn select_comparison_remote_digests(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    delete: bool,
) -> BTreeSet<String> {
    let resolution = resolve(local, remote, rules, delete, Vec::new());
    comparison_candidates(local, remote, rules, &resolution)
}

fn comparison_candidates(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    resolution: &Resolution,
) -> BTreeSet<String> {
    comparison_candidates_spelled(local, remote, rules, resolution, None)
}

/// [`comparison_candidates`], recording into `spellings` the local relative of every selected
/// pair whose local spelling differs from its remote one (a case or normalisation re-pair).
///
/// Only the differing ones are recorded: in the steady state there are none, and a map naming
/// every pair would hold the whole tree's paths a third time.
fn comparison_candidates_spelled(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    resolution: &Resolution,
    mut spellings: Option<&mut BTreeMap<String, String>>,
) -> BTreeSet<String> {
    let mut selected = BTreeSet::new();
    for local_entry in local.entries.values() {
        // Two empty files are identical by definition, so `compare_files` never asks for their
        // digests. Asking DSM to hash one anyway costs a background task per empty file, and its
        // answer for an empty file is exactly the behaviour nobody has verified.
        if local_entry.kind != EntryKind::File
            || local_entry.size == 0
            || resolution.shield.covers(&local_entry.relative)
        {
            continue;
        }
        let Some(remote_entry) = resolution.pairs.remote_of(remote, &local_entry.relative) else {
            continue;
        };
        if remote_entry.kind == EntryKind::File
            && remote_entry.size == local_entry.size
            && !is_excluded_from_comparison(remote_entry, rules, &resolution.pairs)
        {
            selected.insert(remote_entry.relative.clone());
            if let Some(spellings) = spellings.as_deref_mut()
                && remote_entry.relative != local_entry.relative
            {
                spellings.insert(remote_entry.relative.clone(), local_entry.relative.clone());
            }
        }
    }
    selected
}

/// The digest selections of [`select_plan_digests`], plus the local spelling of each comparison
/// pair whose local relative differs from its remote one (keyed by the remote relative).
///
/// For a caller that must know exactly which local file each comparison digest is paired with:
/// evidence carried or stored for a pair is only valid for the pairing it was taken under
/// (perf-design §2.9, P2).
pub fn select_plan_digests_paired(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    server_copy: bool,
    delete: bool,
    incomplete: &[String],
) -> (BTreeSet<String>, BTreeSet<String>, BTreeMap<String, String>) {
    let resolution = resolve(local, remote, rules, delete, Vec::new());
    let mut spellings = BTreeMap::new();
    let comparison =
        comparison_candidates_spelled(local, remote, rules, &resolution, Some(&mut spellings));
    let strong = strong_candidates(
        local,
        remote,
        rules,
        &StrongSelection {
            server_copy,
            delete,
            incomplete,
        },
        &resolution,
    );
    (comparison, strong, spellings)
}

/// Select the remote files whose digest guards a mutation and must therefore be strong.
///
/// Deletion guards and server-copy sources are grouped because they share the property that
/// separates them from comparison: the digest does not decide whether to upload, it authorises
/// destroying or duplicating remote data. Acting on an MD5 agreement alone would be a weaker claim
/// than this code makes today, so these keep requiring a full MD5/CRC32/SHA-256 fingerprint.
///
/// Obtaining one means downloading the file, which is affordable here and not for comparison
/// because of what the two sets contain. Both halves of this one are remote entries with **no
/// local file counterpart**, which makes it disjoint from the comparison set and near-empty in the
/// steady state this cost matters in: nothing is deleted and nothing is server-copied when nothing
/// has changed. Its cost is therefore proportional to how much is actually being deleted or
/// copied, not to how much exists -- with the honest exception of a first mirror run against an
/// already-populated destination, where everything really is a deletion candidate and downloading
/// it is the price of deleting it on strong evidence.
pub fn select_strong_remote_digests(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    server_copy: bool,
    delete: bool,
) -> BTreeSet<String> {
    let resolution = resolve(local, remote, rules, delete, Vec::new());
    strong_candidates(
        local,
        remote,
        rules,
        &StrongSelection {
            server_copy,
            delete,
            incomplete: &[],
        },
        &resolution,
    )
}

struct StrongSelection<'a> {
    server_copy: bool,
    delete: bool,
    incomplete: &'a [String],
}

fn strong_candidates(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    selection: &StrongSelection<'_>,
    resolution: &Resolution,
) -> BTreeSet<String> {
    let mut selected = BTreeSet::new();
    if selection.delete {
        selected.extend(deletion_guard_candidates(
            local,
            remote,
            rules,
            resolution,
            selection.incomplete,
        ));
    }
    if !selection.server_copy {
        return selected;
    }

    let pairs = &resolution.pairs;
    let mut missing_by_size_name_and_mtime: BTreeMap<(u64, String, i64), BTreeSet<String>> =
        BTreeMap::new();
    for entry in local.entries.values() {
        if entry.kind != EntryKind::File
            || entry.size < SERVER_COPY_MIN_BYTES
            || pairs.remote_of(remote, &entry.relative).is_some()
            || resolution.shield.covers(&entry.relative)
        {
            continue;
        }
        let (parent, name) = relative_parent_and_name(&entry.relative);
        missing_by_size_name_and_mtime
            .entry((entry.size, name.to_owned(), local_mtime_seconds(entry)))
            .or_default()
            .insert(parent.to_owned());
    }

    for entry in remote.entries.values() {
        if entry.kind != EntryKind::File
            || entry.size < SERVER_COPY_MIN_BYTES
            || pairs.local_of(local, &entry.relative).is_some()
            || is_protected(entry, rules, pairs)
            || resolution.shield.covers(&entry.relative)
            || resolution.is_leftover(&entry.relative)
            || has_local_file_ancestor(&entry.relative, local)
        {
            continue;
        }
        let (parent, name) = relative_parent_and_name(&entry.relative);
        let Some(target_parents) =
            missing_by_size_name_and_mtime.get(&(entry.size, name.to_owned(), entry.mtime_seconds))
        else {
            continue;
        };
        if target_parents.iter().any(|target| target != parent) {
            selected.insert(entry.relative.clone());
        }
    }
    selected
}

/// Both digest selections a content-mode plan needs, from one spelling resolution.
///
/// `(comparison, strong)`: MD5-only comparison digests and strong mutation guards, as
/// [`select_comparison_remote_digests`] and [`select_strong_remote_digests`] return them, except
/// that a deletion a short listing of one of `incomplete` withholds is not paid for either.
pub fn select_plan_digests(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    server_copy: bool,
    delete: bool,
    incomplete: &[String],
) -> (BTreeSet<String>, BTreeSet<String>) {
    let resolution = resolve(local, remote, rules, delete, Vec::new());
    (
        comparison_candidates(local, remote, rules, &resolution),
        strong_candidates(
            local,
            remote,
            rules,
            &StrongSelection {
                server_copy,
                delete,
                incomplete,
            },
            &resolution,
        ),
    )
}

/// Select remote content needed for comparison, optional server-copy reuse, and deletion guards.
/// A content-mode mirror must pass `delete = true` so every file that could be removed has a
/// plan-time digest. `build_plan` fails closed if such a digest is absent.
///
/// The union of the two selections above, kept for callers that want one set regardless of how
/// each digest will be obtained.
pub fn select_remote_content_hashes_for_plan(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    server_copy: bool,
    delete: bool,
) -> BTreeSet<String> {
    let (mut selected, strong) =
        select_plan_digests(local, remote, rules, server_copy, delete, &[]);
    selected.extend(strong);
    selected
}

/// Raise every planned upload's fingerprint to full strength before anything is written.
///
/// The other half of [`crate::local::populate_content_md5_selective`]. Comparison-set files are
/// hashed MD5-only because their remote counterpart carries nothing stronger to compare against;
/// a file that turns out to *differ* leaves that set and becomes an upload, and uploads verify
/// against a strong digest — `preflight_upload_source` re-hashes before writing and `upload_file`
/// re-hashes after, both comparing with `full_match`, which cannot succeed unless both sides carry
/// SHA-256.
///
/// Must therefore run after the plan is built and before it is executed. Skipping it would not
/// fail loudly at the point of the mistake: those checks are `if let Some(expected)` guarded, so a
/// weak digest turns a verified upload into a rejected one rather than an unverified one — noisy
/// rather than silent, but wrong either way, and only because `full_match` refuses to answer on
/// partial evidence. The strength is asserted here rather than assumed downstream.
///
/// Costs one extra read of each file that actually changed, which is about to be read again to be
/// uploaded. In the steady state that motivated the narrowing, nothing has changed and this does
/// nothing at all.
pub fn promote_upload_fingerprints(
    plan: &mut SyncPlan,
    cancellation: &CancellationToken,
) -> Result<()> {
    for upload in &mut plan.uploads {
        cancellation.check()?;
        crate::local::promote_to_full_fingerprint(&mut upload.local, cancellation)?;
    }
    Ok(())
}

pub fn build_plan(
    root: &RemoteRoot,
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    options: &PlanOptions,
) -> Result<SyncPlan> {
    require_confined(&options.scope, local, remote)?;
    // The selected destination prefix is part of every Synology Drive-visible path. Validate the
    // complete mapping even for entries that may ultimately compare as unchanged. A path that is
    // only too long once the destination is prepended used to fail the whole plan, so one deep
    // `node_modules` file meant nothing synced; it is now that path's skip.
    let refused = paths_the_destination_refuses(root, local);
    let mut resolution = resolve(local, remote, rules, options.delete, refused);
    let mut skipped = std::mem::take(&mut resolution.skipped);
    skipped.extend(local.skipped.iter().cloned());

    let mut plan = SyncPlan {
        source_root: local.root.clone(),
        scope: options.scope.clone(),
        rules: rules.clone(),
        pre_deletes: Vec::new(),
        creates: Vec::new(),
        moves: Vec::new(),
        copies: Vec::new(),
        uploads: Vec::new(),
        post_deletes: Vec::new(),
        renames: Vec::new(),
        move_fallbacks: Vec::new(),
        move_sources_kept: Vec::new(),
        moves_declined: Vec::new(),
        unchanged_files: 0,
        protected_entries: 0,
        upload_bytes: 0,
        skipped,
        link_guard_unchecked: 0,
        pair_index: None,
        request_floor: None,
    };
    let pairs = &resolution.pairs;
    let shield = &resolution.shield;

    if !remote.root_exists {
        if root.as_str() == root.share_path() {
            return Err(Error::ShareNotWritable(root.share_name().to_owned()));
        }
        plan.creates.push(CreateAction {
            relative: String::new(),
            remote_path: root.as_str().to_owned(),
            reason: ChangeReason::MissingRemote,
        });
    }

    // File Station can expose CIFS/NFS/ISO mounts, and links, as directories. Their contents belong
    // to another filesystem or folder, so nothing is ever written at or beneath one: `resolve`
    // shields such a path as a `type-conflict`. This stays as the fail-closed backstop.
    for mount in remote
        .entries
        .values()
        .filter(|entry| entry.mount_point_type.is_some())
    {
        let prefix = format!("{}/", mount.relative);
        if local
            .entries
            .keys()
            .filter(|relative| !shield.covers(relative))
            .any(|relative| pairs.remote_relative(relative).starts_with(&prefix))
        {
            return Err(Error::ProtectedConflict(mount.remote_path.clone()));
        }
    }

    let mut predeleted = BTreeSet::new();
    for entry in local.entries.values() {
        if shield.covers(&entry.relative) {
            continue;
        }
        // The remote spelling of this path: the local one, unless the destination already holds
        // the same name under a different Unicode normalisation, or under the case a rename is
        // about to change. Writing to the local spelling then would create a second entry beside it.
        let remote_relative = pairs.remote_relative(&entry.relative);
        let Some(remote_entry) = remote.entries.get(remote_relative.as_ref()) else {
            schedule_missing(root, &mut plan, entry, &remote_relative)?;
            continue;
        };

        match (entry.kind, remote_entry.kind) {
            (EntryKind::Directory, EntryKind::Directory) => {}
            (EntryKind::File, EntryKind::File) => {
                match compare_files(entry, remote_entry, options.compare) {
                    None => plan.unchanged_files += 1,
                    Some(reason) => schedule_upload(
                        root,
                        &mut plan,
                        entry,
                        &remote_relative,
                        reason,
                        Some(overwritten_snapshot(remote_entry)),
                    )?,
                }
            }
            // Without `--delete`, and over an entry nothing may delete, the conflict is skipped
            // and shielded by `resolve`, so neither guard below can fire. They stay as the fail-
            // closed backstop: a deletion is never planned on the strength of that shield alone.
            (local_kind, remote_kind) if !options.delete => {
                return Err(Error::TypeConflict {
                    path: remote_entry.remote_path.clone(),
                    local_kind: local_kind.as_str(),
                    remote_kind: remote_kind.as_str(),
                });
            }
            (EntryKind::Directory, EntryKind::File) => {
                push_predelete(
                    &mut plan,
                    pairs,
                    remote_entry,
                    &remote.entries,
                    options.compare,
                    &mut predeleted,
                )?;
                schedule_create(
                    root,
                    &mut plan,
                    entry,
                    &remote_relative,
                    ChangeReason::TypeReplaced,
                )?;
            }
            (EntryKind::File, EntryKind::Directory) => {
                // Replacing a folder deletes everything beneath it, so it must have been listed
                // whole. `Scope::confine` keeps a shallow folder out of here; this is the backstop.
                if !options.scope.contains(&remote_entry.relative, true) {
                    return Err(Error::Message(format!(
                        "scope_unconfined: {:?} is a folder on the NAS this run did not list whole \
                        ({}); nothing was planned",
                        remote_entry.relative,
                        options.scope.describe()
                    )));
                }
                let subtree = remote_subtree(&remote.entries, &remote_entry.relative);
                if subtree.iter().any(|candidate| {
                    is_protected(candidate, rules, pairs) || shield.covers(&candidate.relative)
                }) {
                    return Err(Error::ProtectedConflict(remote_entry.remote_path.clone()));
                }
                for candidate in subtree {
                    push_predelete(
                        &mut plan,
                        pairs,
                        candidate,
                        &remote.entries,
                        options.compare,
                        &mut predeleted,
                    )?;
                }
                // The directory is pre-deleted first, so the path is expected to be empty.
                schedule_upload(
                    root,
                    &mut plan,
                    entry,
                    &remote_relative,
                    ChangeReason::TypeReplaced,
                    None,
                )?;
            }
        }
    }

    // Before server copies: a proven move carries a rename without duplicating it, and its
    // source is never a copy source.
    let moved = replace_uploads_with_moves(&mut plan, local, remote, rules, options, &resolution)?;
    if options.compare == CompareMode::Content {
        replace_uploads_with_server_copies(
            &mut plan,
            local,
            remote,
            rules,
            options,
            &resolution,
            &moved,
        )?;
        // A new file a server copy carries after all is not uploaded: it is no move fallback.
        if !plan.copies.is_empty() && !plan.move_fallbacks.is_empty() {
            let copied: HashSet<&str> = plan
                .copies
                .iter()
                .map(|action| action.to_relative.as_str())
                .collect();
            plan.move_fallbacks
                .retain(|fallback| !copied.contains(fallback.relative.as_str()));
            plan.moves_declined
                .retain(|decline| !copied.contains(decline.relative.as_str()));
        }
    }

    // Deepest first: each rename names its parent by the spelling the parent still has, because
    // the parent's own rename runs after it.
    for (local_spelling, remote_spelling) in &resolution.renames {
        let Some(remote_entry) = remote.entries.get(remote_spelling) else {
            continue;
        };
        if !options
            .scope
            .contains(local_spelling, remote_entry.kind == EntryKind::Directory)
        {
            continue;
        }
        // Renamed only when nothing beneath the old spelling is excluded, DSM-managed, mounted or
        // shielded: a rename would move those too, and they are not this run's to move. The
        // content still syncs into the spelling the NAS has, and the rename is named as not
        // finished, a warning on every run until someone renames it in File Station.
        if let Some(kept) = remote_subtree(&remote.entries, remote_spelling)
            .into_iter()
            .find(|candidate| {
                is_protected(candidate, rules, pairs) || shield.covers(&candidate.relative)
            })
        {
            plan.skipped.push(SkippedEntry {
                relative: local_spelling.clone(),
                reason: SkipReason::Deferred {
                    detail: format!(
                        "case-rename-pending: the source spells it {local_spelling:?} and the NAS \
                         {remote_spelling:?}, which holds {:?}, an excluded, DSM-managed, \
                         mounted or skipped entry this run does not move; the content is kept in \
                         sync under {remote_spelling:?}, and renaming it in File Station finishes \
                         the rename",
                        kept.relative
                    ),
                },
            });
            continue;
        }
        let (parent, _) = crate::path::parent_and_name(&remote_entry.remote_path)?;
        let (_, local_name) = relative_parent_and_name(local_spelling);
        // Composed, the form Synology Drive clients write: a decomposed local name then pairs with
        // it by normalisation on the next run instead of looking like another rename.
        let new_name = nfc(local_name).into_owned();
        plan.renames.push(RenameAction {
            relative: local_spelling.clone(),
            from_relative: remote_spelling.clone(),
            from_remote_path: remote_entry.remote_path.clone(),
            to_remote_path: format!("{parent}/{new_name}"),
            new_name,
            kind: remote_entry.kind,
        });
    }

    let mut protected_by: HashMap<String, String> = HashMap::new();
    let mut protected_dirs = HashSet::new();
    for entry in remote.entries.values().filter(|_| options.delete) {
        if is_protected(entry, rules, pairs) {
            plan.protected_entries += 1;
            add_ancestor_directories(&entry.relative, &mut protected_dirs);
            let mut current = entry.relative.as_str();
            while let Some((parent, _)) = current.rsplit_once('/') {
                protected_by
                    .entry(parent.to_owned())
                    .or_insert_with(|| entry.relative.clone());
                current = parent;
            }
        } else if shield.covers(&entry.relative) {
            // Kept, so its ancestors stay non-empty and must be kept too: a non-recursive
            // delete of one would only be refused by DSM, failing the run.
            add_ancestor_directories(&entry.relative, &mut protected_dirs);
        }
    }

    // A second spelling the NAS holds beside the one the source holds. It is never touched: not
    // deleted (its DSM-managed or excluded children would go with it, and the only proof the two
    // are the same is their names), not written, not renamed. The source's spelling syncs as
    // usual, and the old one is named as not finished, a warning on every run until someone
    // removes it. It used to be a collision that froze both spellings: every later edit was
    // silently never uploaded.
    for (old, kept) in &resolution.leftovers {
        let is_dir = remote
            .entries
            .get(old)
            .is_some_and(|entry| entry.kind == EntryKind::Directory);
        if !options.scope.contains(old, is_dir) {
            continue;
        }
        plan.skipped.push(SkippedEntry {
            relative: old.clone(),
            reason: SkipReason::Deferred {
                detail: format!(
                    "case-rename-pending: the NAS holds {old:?} beside {kept:?}, two spellings \
                     Synology Drive clients cannot hold together; {old:?} is left as it is, so \
                     remove it in File Station once its contents are in {kept:?}"
                ),
            },
        });
    }

    if options.delete {
        let mut reported_kept: Vec<&str> = Vec::new();
        for entry in remote.entries.values() {
            if pairs.local_of(local, &entry.relative).is_some()
                || predeleted.contains(&entry.relative)
            {
                continue;
            }
            // Never propose deleting something the run was told not to look at, nor a directory
            // whose contents it did not list (a shallow element's folder and its subfolders).
            if !options
                .scope
                .contains(&entry.relative, entry.kind == EntryKind::Directory)
            {
                continue;
            }
            if is_protected(entry, rules, pairs) {
                continue;
            }
            // A path the local walk skipped, or whose spelling the plan could not resolve, is
            // not absent locally. Its state is unknown, and unknown is never grounds to delete.
            if shield.covers(&entry.relative) || resolution.is_leftover(&entry.relative) {
                continue;
            }
            // A move is never a deletion: the file goes on existing under its new name.
            if moved.contains(&entry.relative) {
                continue;
            }
            // Its digest is the server-side MD5 alone: the digest pass read it to prove a move and,
            // because it was about to be moved, did not download its deletion guard. The move was
            // not planned after all (its new file was left out of the run), so the file is kept for
            // the next mirror run, which deletes it under its usual guard, and named.
            if options.compare.requires_deletion_digest()
                && entry.kind == EntryKind::File
                && entry.size > 0
                && entry
                    .content_md5
                    .is_some_and(|digest| !digest.has_full_proof())
            {
                plan.move_sources_kept.push(KeptMoveSource {
                    relative: entry.relative.clone(),
                    remote_path: entry.remote_path.clone(),
                });
                continue;
            }
            if entry.kind == EntryKind::Directory && protected_dirs.contains(&entry.relative) {
                // Kept because an excluded or DSM-managed entry beneath it is never deleted. Named
                // once, at the topmost such folder, so a folder deleted locally does not survive on
                // the NAS with the run reporting nothing about it.
                if let Some(protected) = protected_by.get(&entry.relative)
                    && !reported_kept.iter().any(|reported| {
                        entry
                            .relative
                            .strip_prefix(reported)
                            .is_some_and(|rest| rest.starts_with('/'))
                    })
                {
                    reported_kept.push(&entry.relative);
                    plan.skipped.push(SkippedEntry {
                        relative: entry.relative.clone(),
                        reason: SkipReason::ProtectedDescendant {
                            entry: protected.clone(),
                        },
                    });
                }
                continue;
            }
            plan.post_deletes.push(DeleteAction {
                relative: entry.relative.clone(),
                local_relative: pairs.local_relative(&entry.relative).into_owned(),
                remote_path: entry.remote_path.clone(),
                kind: entry.kind,
                type_conflict: false,
                snapshot: deletion_snapshot(entry, &remote.entries, options.compare)?,
                destination_guard: None,
            });
        }
        // A folder holding a kept move source is not empty, and a non-recursive delete of it could
        // only be refused: kept with it. The source is named; the folder goes with it next run.
        if !plan.move_sources_kept.is_empty() {
            let kept: BTreeSet<&str> = plan
                .move_sources_kept
                .iter()
                .map(|source| source.relative.as_str())
                .collect();
            plan.post_deletes.retain(|action| {
                let prefix = format!("{}/", action.relative);
                action.kind != EntryKind::Directory
                    || !kept
                        .range::<str, _>((
                            std::ops::Bound::Included(prefix.as_str()),
                            std::ops::Bound::Unbounded,
                        ))
                        .next()
                        .is_some_and(|candidate| candidate.starts_with(&prefix))
            });
        }
        // One index of the copies by source, rather than a scan of every copy per deletion: a
        // directory move under `--delete` is exactly the plan with as many copies as deletions.
        if !plan.copies.is_empty() {
            let copies_by_source: HashMap<&str, &CopyAction> = plan
                .copies
                .iter()
                .map(|copy| (copy.from_relative.as_str(), copy))
                .collect();
            for action in &mut plan.post_deletes {
                action.destination_guard =
                    copies_by_source
                        .get(action.relative.as_str())
                        .map(|copy| DestinationGuard {
                            remote_path: copy.to_remote_path.clone(),
                            local: copy.local.clone(),
                            expected_size: copy.expected_size,
                            expected_mtime_seconds: local_mtime_seconds(&copy.local),
                            content_md5: copy.content_md5,
                        });
            }
        }
    }

    plan.skipped
        .sort_by(|left, right| left.relative.cmp(&right.relative));
    sort_plan(&mut plan);
    let delete_count = plan.delete_count();
    if options.delete && local.files() == 0 && delete_count > 0 && !options.allow_empty_source {
        return Err(Error::EmptySourceDeletion);
    }
    if delete_count > options.max_delete {
        return Err(Error::DeleteLimit {
            planned: delete_count,
            maximum: options.max_delete,
        });
    }
    Ok(plan)
}

/// Local paths the destination cannot hold once its prefix is prepended, as skips, topmost only.
fn paths_the_destination_refuses(root: &RemoteRoot, local: &LocalInventory) -> Vec<SkippedEntry> {
    let mut refused: Vec<SkippedEntry> = Vec::new();
    for relative in local.entries.keys() {
        // Keys sort a folder before everything beneath it, so a refused folder is always seen
        // first, and what is beneath it is already covered.
        if refused.last().is_some_and(|parent| {
            relative
                .strip_prefix(parent.relative.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        }) {
            continue;
        }
        if let Err(error) = root.join(relative) {
            let reason = match error {
                Error::UnsafeRemotePath { path, reason } => {
                    format!("the destination path {path:?} is refused: {reason}")
                }
                other => other.to_string(),
            };
            refused.push(SkippedEntry {
                relative: relative.clone(),
                reason: crate::local::unsupported_entry(reason),
            });
        }
    }
    refused
}

// How local spellings pair with remote ones whose bytes differ but whose name does not.
///
/// Exact byte equality pairs almost everything, and then this holds nothing and costs one
/// `is_ascii` per key. What it adds is the pair whose spellings differ only by Unicode
/// normalisation: macOS writes `café` decomposed (NFD), Windows and Synology Drive write it composed
/// (NFC), and DSM stores whichever bytes it was given. Keyed by bytes alone, the two were planned
/// as an upload of the NFD name -- a second, visually identical remote entry -- and, under
/// `--delete`, a deletion of the NFC one. On APFS the executor's local re-check then found the
/// "deleted" name present, kept it and re-uploaded it, and every later run repeated the cycle and
/// failed reconciliation.
///
/// Each side keeps its own bytes for I/O. Only the pairing is normalisation-insensitive: a local
/// entry is read from its local spelling and written to its partner's remote spelling.
#[derive(Debug, Default)]
pub(crate) struct Correspondence {
    /// Local spelling to remote spelling, for pairs that differ.
    to_remote: BTreeMap<String, String>,
    /// The reverse.
    to_local: BTreeMap<String, String>,
}

impl Correspondence {
    pub(crate) fn build(local: &LocalInventory, remote: &RemoteInventory) -> Self {
        let mut pairs = Self::default();
        let local_odd = non_nfc_by_nfc(local.entries.keys());
        let remote_odd = non_nfc_by_nfc(remote.entries.keys());
        if local_odd.is_empty() && remote_odd.is_empty() {
            return pairs;
        }
        // Only an unambiguous one-to-one pairing is made. Anything else is a collision, which
        // `resolve_spellings` reports and shields, so leaving it unpaired here is never acted on.
        for (composed, spellings) in &local_odd {
            let [local_spelling] = spellings.as_slice() else {
                continue;
            };
            if remote.entries.contains_key(*local_spelling) {
                continue;
            }
            let mut candidates: Vec<&str> = remote_odd.get(composed).cloned().unwrap_or_default();
            if remote.entries.contains_key(composed.as_str()) {
                candidates.push(composed);
            }
            let [remote_spelling] = candidates.as_slice() else {
                continue;
            };
            if local.entries.contains_key(*remote_spelling) {
                continue;
            }
            pairs.insert(local_spelling, remote_spelling);
        }
        for (composed, spellings) in &remote_odd {
            let [remote_spelling] = spellings.as_slice() else {
                continue;
            };
            if pairs.to_local.contains_key(*remote_spelling)
                || local.entries.contains_key(*remote_spelling)
                || local_odd.contains_key(composed)
                || remote.entries.contains_key(composed.as_str())
                || !local.entries.contains_key(composed.as_str())
            {
                continue;
            }
            pairs.insert(composed, remote_spelling);
        }
        pairs
    }

    fn insert(&mut self, local: &str, remote: &str) {
        self.to_remote.insert(local.to_owned(), remote.to_owned());
        self.to_local.insert(remote.to_owned(), local.to_owned());
    }

    /// The remote spelling of a local path.
    ///
    /// A path inside a paired directory takes the directory's remote spelling even when it has no
    /// remote partner of its own yet. Otherwise a new file in the NFD `café/` would be uploaded to
    /// an NFD parent, and DSM would create that second directory to hold it.
    pub(crate) fn remote_relative<'a>(&self, local_relative: &'a str) -> Cow<'a, str> {
        if self.to_remote.is_empty() {
            return Cow::Borrowed(local_relative);
        }
        if let Some(remote) = self.to_remote.get(local_relative) {
            return Cow::Owned(remote.clone());
        }
        let mut current = local_relative;
        while let Some((parent, _)) = current.rsplit_once('/') {
            if let Some(remote) = self.to_remote.get(parent) {
                return Cow::Owned(format!("{remote}{}", &local_relative[parent.len()..]));
            }
            current = parent;
        }
        Cow::Borrowed(local_relative)
    }

    pub(crate) fn remote_of<'r>(
        &self,
        remote: &'r RemoteInventory,
        local_relative: &str,
    ) -> Option<&'r RemoteEntry> {
        remote
            .entries
            .get(self.remote_relative(local_relative).as_ref())
    }

    /// The local spelling of a remote path, through the same pairing in reverse.
    ///
    /// A path inside a paired directory takes the directory's local spelling. For a case-only
    /// rename the directory is the only pair there is: `Photos/a.jpg` on the NAS is `photos/a.jpg`
    /// locally, and asked by its own spelling it read as remote-only -- a deletion candidate. The
    /// part of the path beneath the paired directory keeps the NAS bytes, because no other local
    /// spelling of it is known.
    pub(crate) fn local_relative<'a>(&self, remote_relative: &'a str) -> Cow<'a, str> {
        if self.to_local.is_empty() {
            return Cow::Borrowed(remote_relative);
        }
        if let Some(local_relative) = self.to_local.get(remote_relative) {
            return Cow::Owned(local_relative.clone());
        }
        let mut current = remote_relative;
        while let Some((parent, _)) = current.rsplit_once('/') {
            if let Some(local_parent) = self.to_local.get(parent) {
                return Cow::Owned(format!(
                    "{local_parent}{}",
                    &remote_relative[parent.len()..]
                ));
            }
            current = parent;
        }
        Cow::Borrowed(remote_relative)
    }

    /// The local counterpart of a remote path, at its [`Self::local_relative`] spelling.
    pub(crate) fn local_of<'l>(
        &self,
        local: &'l LocalInventory,
        remote_relative: &str,
    ) -> Option<&'l LocalEntry> {
        local
            .entries
            .get(self.local_relative(remote_relative).as_ref())
    }

    /// True for a remote spelling that is the partner of a differently spelled local entry.
    pub(crate) fn is_paired_remote(&self, remote_relative: &str) -> bool {
        self.to_local.contains_key(remote_relative)
    }
}

/// The keys that are not already NFC, grouped by their NFC form.
fn non_nfc_by_nfc<'a>(keys: impl Iterator<Item = &'a String>) -> BTreeMap<String, Vec<&'a str>> {
    let mut odd: BTreeMap<String, Vec<&'a str>> = BTreeMap::new();
    for key in keys {
        if let Cow::Owned(composed) = nfc(key) {
            odd.entry(composed).or_default().push(key);
        }
    }
    odd
}

/// Paths a plan must neither carry nor delete: what the local walk skipped, and spelling classes
/// the plan could not resolve.
///
/// Held as portable folds, so a skipped `Docs/` also shields a remote `DOCS/` beneath it. On a
/// case-insensitive source those are one directory, and the walk never looked inside it.
#[derive(Debug, Default)]
pub(crate) struct Shield {
    folds: BTreeSet<String>,
}

impl Shield {
    /// True for `relative` itself and everything beneath a shielded path.
    pub(crate) fn covers(&self, relative: &str) -> bool {
        if self.folds.is_empty() {
            return false;
        }
        let fold = portable_fold(relative);
        self.folds.contains(&fold) || fold_has_ancestor_in(&fold, &self.folds)
    }
}

/// Up to two distinct spellings per side of one portable fold.
#[derive(Debug, Default)]
struct Spellings<'a> {
    local: Option<&'a str>,
    local_other: Option<&'a str>,
    remote: Option<&'a str>,
    remote_other: Option<&'a str>,
}

fn note_spelling<'a>(first: &mut Option<&'a str>, other: &mut Option<&'a str>, spelling: &'a str) {
    match first {
        None => *first = Some(spelling),
        Some(existing) if *existing == spelling => {}
        Some(_) => {
            if other.is_none() {
                *other = Some(spelling);
            }
        }
    }
}

/// What a plan decided about spellings, computed once and shared by digest selection and
/// planning, so the files a run pays to fingerprint are the files it can act on.
#[derive(Debug, Default)]
pub(crate) struct Resolution {
    pub(crate) pairs: Correspondence,
    pub(crate) shield: Shield,
    pub(crate) skipped: Vec<SkippedEntry>,
    /// Case-only renames this plan carries, as (local spelling, remote spelling), deepest first.
    pub(crate) renames: Vec<(String, String)>,
    /// Spellings the NAS holds beside the one the source holds, as (old remote spelling, kept
    /// remote spelling).
    pub(crate) leftovers: Vec<(String, String)>,
}

impl Resolution {
    /// Whether `relative` is a leftover old spelling, or lies beneath one. Compared by exact
    /// spelling: the kept spelling folds to the same key and must stay untouched by this.
    pub(crate) fn is_leftover(&self, relative: &str) -> bool {
        self.leftovers.iter().any(|(old, _)| {
            relative == old
                || relative
                    .strip_prefix(old.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    }
}

/// Resolve every spelling and every type conflict of one local/remote pair of inventories.
///
/// `refused` are local paths the caller found the destination cannot hold; they are shielded and
/// reported like the walk's own skips.
pub(crate) fn resolve(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    delete: bool,
    refused: Vec<SkippedEntry>,
) -> Resolution {
    let mut resolution = resolve_spellings(local, remote, rules, delete, refused);
    let mut pairs = Correspondence::build(local, remote);
    for (local_spelling, remote_spelling) in &resolution.renames {
        pairs.insert(local_spelling, remote_spelling);
    }
    resolution.pairs = pairs;
    shield_paired_exclusions(local, rules, &mut resolution);
    shield_type_conflicts(local, remote, rules, delete, &mut resolution);
    resolution
}

/// Keep out of the plan every local entry whose paired NAS spelling the rules exclude.
///
/// The rules exclude an entry under either spelling of its pair, on both sides. A case-only rename
/// pairs the local `photos/raw/x` with the NAS `Photos/raw/x`. An exclude of `Photos/raw/` kept the
/// remote walk out of the NAS folder, but the local walk, matching the local spelling, carried the
/// local content, and the plan uploaded it into the excluded NAS folder; the upload's precondition
/// refused it as `remote-changed`, on every run (V3-1). The entry is now shielded, so it is neither
/// uploaded, compared nor counted as present or absent, and is not reported, as excluded content
/// never is. The rename above it waits as the named `case-rename-pending`, because the excluded NAS
/// entry beneath the old spelling is protected.
fn shield_paired_exclusions(
    local: &LocalInventory,
    rules: &IgnoreRules,
    resolution: &mut Resolution,
) {
    if resolution.pairs.to_remote.is_empty() {
        return;
    }
    for entry in local.entries.values() {
        if resolution.shield.covers(&entry.relative) {
            continue;
        }
        let remote_relative = resolution.pairs.remote_relative(&entry.relative);
        if remote_relative == entry.relative.as_str() {
            continue;
        }
        if is_dsm_managed(&remote_relative)
            || rules.is_ignored(&remote_relative, entry.kind == EntryKind::Directory)
        {
            resolution
                .shield
                .folds
                .insert(portable_fold(&entry.relative));
        }
    }
}

/// Skip, and shield, every local/remote kind conflict this run cannot carry.
///
/// Without `--delete` nothing may replace the remote entry, and a remote folder that holds an
/// excluded, DSM-managed, mounted or shielded entry cannot be emptied by any run. Both used to fail
/// the whole run, on every run: a `.DS_Store` or an `@eaDir` in a folder the user had replaced with
/// a file stopped every other upload. The conflict is now that path's skip, and both sides of it are
/// left as they are.
fn shield_type_conflicts(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    delete: bool,
    resolution: &mut Resolution,
) {
    for entry in local.entries.values() {
        if resolution.shield.covers(&entry.relative) {
            continue;
        }
        let remote_relative = resolution.pairs.remote_relative(&entry.relative);
        let Some(remote_entry) = remote.entries.get(remote_relative.as_ref()) else {
            continue;
        };
        // A mount point or a link on the NAS where the source holds an entry: nothing is written
        // at or beneath it, whatever the kinds. It used to fail every run (a whole-run
        // `ProtectedConflict`) as soon as one local file sat beneath a symlinked NAS folder.
        if let Some(mount_type) = &remote_entry.mount_point_type {
            resolution
                .shield
                .folds
                .insert(portable_fold(&entry.relative));
            let reason = if mount_type == crate::api::LINKED_ENTRY_MOUNT_TYPE {
                SkipReason::RemoteLink {
                    remote_path: remote_entry.remote_path.clone(),
                }
            } else if mount_type == crate::api::UNLISTABLE_ENTRY_MOUNT_TYPE {
                // Its contents are unknown, not absent: planned as new files, the local content
                // would be uploaded over whatever the account may not see (ADV3-P-3). A lasting
                // `remote-unreadable`, named on every run until someone changes the rights.
                SkipReason::Deferred {
                    detail: format!(
                        "remote-unreadable: {:?} cannot be listed by this account; nothing is \
                         uploaded, compared or deleted beneath it; grant this account list \
                         permission on it or exclude it",
                        remote_entry.remote_path
                    ),
                }
            } else {
                SkipReason::TypeConflict {
                    detail: format!(
                        "the NAS entry {:?} is a mount point ({mount_type}); nothing is written at \
                         or beneath it, and nothing there is deleted",
                        remote_entry.remote_path
                    ),
                }
            };
            resolution.skipped.push(SkippedEntry {
                relative: entry.relative.clone(),
                reason,
            });
            continue;
        }
        if entry.kind == remote_entry.kind {
            continue;
        }
        let detail = if !delete {
            Some(format!(
                "the source holds a {} where the NAS holds a {}; run with --delete to replace the \
                 NAS {}",
                entry.kind.as_str(),
                remote_entry.kind.as_str(),
                remote_entry.kind.as_str()
            ))
        } else if remote_entry.kind == EntryKind::Directory {
            remote_subtree(&remote.entries, &remote_entry.relative)
                .into_iter()
                .find(|candidate| {
                    is_protected(candidate, rules, &resolution.pairs)
                        || resolution.shield.covers(&candidate.relative)
                })
                .map(|kept| {
                    format!(
                        "the source holds a file where the NAS folder holds {:?}, which is \
                         excluded, DSM-managed, mounted or skipped and is never deleted, so the \
                         folder cannot be replaced; remove that entry in File Station",
                        kept.relative
                    )
                })
        } else {
            None
        };
        if let Some(detail) = detail {
            resolution
                .shield
                .folds
                .insert(portable_fold(&entry.relative));
            resolution.skipped.push(SkippedEntry {
                relative: entry.relative.clone(),
                reason: SkipReason::TypeConflict { detail },
            });
        }
    }
}

/// The final component of a `/`-separated path.
fn final_name(relative: &str) -> &str {
    relative.rsplit_once('/').map_or(relative, |(_, name)| name)
}

/// Whether two spellings of one fold differ in their own name, rather than only in a folder above
/// them, whose own class decides for them.
fn names_differ(left: &str, right: &str) -> bool {
    nfc(final_name(left)) != nfc(final_name(right))
}

/// Decide, for every path, whether its spelling can be carried, and shield the ones that cannot.
///
/// Synology Drive clients cannot hold two names that differ only by case or Unicode normalisation.
/// This used to be enforced by failing the whole run at the first such pair, which made a case-only
/// rename -- `Report.pdf` to `report.pdf`, `Photos/` to `photos/`, an ordinary action on Windows and
/// macOS -- a permanent failure that not even `--delete` could get past. Each fold class is now
/// decided on its own, and only where the spellings differ in the class's own name (a difference in
/// a folder above it is that folder's class to decide):
///
/// * one spelling on each side, the same bytes: the ordinary case, nothing to do;
/// * one spelling on each side, equal after NFC: the same name, paired by [`Correspondence`];
/// * one spelling on each side, differing by case: a rename. A mirror run carries it with File
///   Station Rename, which keeps the entry's content, its `@eaDir` thumbnails and its Drive version
///   history, and deletes nothing. The two spellings are paired, so the run compares and uploads
///   against the spelling the NAS still has, and renames it last. Without `--delete` the class is
///   skipped and reported, as the rename is a change to the destination's names;
/// * two spellings on the NAS, one of which the source holds: the other is left over from a rename
///   (an earlier version's upload and deletion, a third party). The source's spelling syncs as
///   usual; the old one is an ordinary remote-only entry, removed by a mirror run, and reported as
///   not finished while it stands. It used to freeze both spellings as a lasting collision;
/// * two spellings on one side otherwise: a genuine collision. Skipped and reported, both spellings
///   untouched;
/// * a NAS spelling of a name the source holds but excludes: kept and reported. On a
///   case-insensitive source the two are one file, and excluding it must not make it deletable.
///
/// A skipped class shields its whole subtree on both sides, and every other path is planned as
/// usual. Protected remote entries take no part, because the plan never touches them: a recycle bin
/// holding `Report.pdf` and `report.pdf` from different days is not a conflict.
fn resolve_spellings(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    delete: bool,
    refused: Vec<SkippedEntry>,
) -> Resolution {
    let mut classes: BTreeMap<String, Spellings<'_>> = BTreeMap::new();
    let considered = local
        .entries
        .keys()
        .map(|relative| (relative.as_str(), true))
        .chain(
            remote
                .entries
                .values()
                .filter(|entry| !is_protected_as_spelled(entry, rules))
                .map(|entry| (entry.relative.as_str(), false)),
        );
    for (relative, is_local) in considered {
        let fold = portable_fold(relative);
        // Every ancestor is decided as well as the path itself. The fold of a prefix is the same
        // prefix of the fold, cut at the same `/`, so one fold per path serves all of them.
        let fold_cuts = fold
            .match_indices('/')
            .map(|(index, _)| index)
            .chain(std::iter::once(fold.len()));
        let spelling_cuts = relative
            .match_indices('/')
            .map(|(index, _)| index)
            .chain(std::iter::once(relative.len()));
        for (fold_cut, spelling_cut) in fold_cuts.zip(spelling_cuts) {
            let key = &fold[..fold_cut];
            if !classes.contains_key(key) {
                classes.insert(key.to_owned(), Spellings::default());
            }
            let class = classes.get_mut(key).expect("inserted above");
            let spelling = &relative[..spelling_cut];
            if is_local {
                note_spelling(&mut class.local, &mut class.local_other, spelling);
            } else {
                note_spelling(&mut class.remote, &mut class.remote_other, spelling);
            }
        }
    }

    // The walk's own skips come first: they are reported already, and anything under them is
    // covered without a second report.
    let mut blocked: BTreeSet<String> = local
        .skipped
        .iter()
        .chain(&refused)
        .map(|skip| portable_fold(&skip.relative))
        .collect();
    let mut skipped = refused;
    let mut renames = Vec::new();
    let mut leftovers = Vec::new();
    // Folds sort every ancestor before its descendants, so a blocked class is always seen before
    // anything beneath it, which it already covers and does not report again.
    for (fold, class) in &classes {
        if blocked.contains(fold) || fold_has_ancestor_in(fold, &blocked) {
            continue;
        }
        let mut reports: Vec<(&str, SkipReason)> = Vec::new();
        if let (Some(first), Some(second)) = (class.local, class.local_other) {
            if names_differ(first, second) {
                reports.push((
                    first,
                    SkipReason::LocalCaseCollision {
                        other: second.to_owned(),
                    },
                ));
                reports.push((
                    second,
                    SkipReason::LocalCaseCollision {
                        other: first.to_owned(),
                    },
                ));
            }
        } else if let (Some(first), Some(second)) = (class.remote, class.remote_other) {
            if names_differ(first, second) {
                let kept = class.local.and_then(|local_spelling| {
                    [first, second]
                        .into_iter()
                        .find(|remote_spelling| nfc(remote_spelling) == nfc(local_spelling))
                });
                match kept {
                    Some(kept) => {
                        let old = if kept == first { second } else { first };
                        leftovers.push((old.to_owned(), kept.to_owned()));
                    }
                    None => {
                        reports.push((
                            first,
                            SkipReason::RemoteCaseCollision {
                                other: second.to_owned(),
                            },
                        ));
                        reports.push((
                            second,
                            SkipReason::RemoteCaseCollision {
                                other: first.to_owned(),
                            },
                        ));
                        if let Some(local_spelling) = class
                            .local
                            .filter(|spelling| *spelling != first && *spelling != second)
                        {
                            reports.push((
                                local_spelling,
                                SkipReason::RemoteCaseCollision {
                                    other: first.to_owned(),
                                },
                            ));
                        }
                    }
                }
            }
        } else if let (Some(local_spelling), Some(remote_spelling)) = (class.local, class.remote)
            && local_spelling != remote_spelling
            && nfc(local_spelling) != nfc(remote_spelling)
            && names_differ(local_spelling, remote_spelling)
        {
            if !delete {
                reports.push((
                    local_spelling,
                    SkipReason::CaseRenameNeedsDelete {
                        remote: remote_spelling.to_owned(),
                    },
                ));
            } else if local.entries.get(local_spelling).map(|entry| entry.kind)
                == remote.entries.get(remote_spelling).map(|entry| entry.kind)
            {
                renames.push((local_spelling.to_owned(), remote_spelling.to_owned()));
            }
            // A rename that also changes the kind is a type replacement under another name: the
            // new spelling is written and the old one is an ordinary mirror deletion.
        }
        if reports.is_empty() {
            continue;
        }
        blocked.insert(fold.clone());
        skipped.extend(reports.into_iter().map(|(relative, reason)| SkippedEntry {
            relative: relative.to_owned(),
            reason,
        }));
    }
    // A rename beneath a blocked folder never happens: the folder's class shields it.
    renames.retain(|(local_spelling, _): &(String, String)| {
        !fold_has_ancestor_in(&portable_fold(local_spelling), &blocked)
    });
    renames.sort_by(|(left, _), (right, _)| {
        depth(right).cmp(&depth(left)).then_with(|| left.cmp(right))
    });

    Resolution {
        pairs: Correspondence::default(),
        shield: Shield { folds: blocked },
        skipped,
        renames,
        leftovers,
    }
}

fn schedule_missing(
    root: &RemoteRoot,
    plan: &mut SyncPlan,
    entry: &LocalEntry,
    remote_relative: &str,
) -> Result<()> {
    match entry.kind {
        EntryKind::Directory => schedule_create(
            root,
            plan,
            entry,
            remote_relative,
            ChangeReason::MissingRemote,
        ),
        EntryKind::File => schedule_upload(
            root,
            plan,
            entry,
            remote_relative,
            ChangeReason::MissingRemote,
            None,
        ),
    }
}

fn schedule_create(
    root: &RemoteRoot,
    plan: &mut SyncPlan,
    entry: &LocalEntry,
    remote_relative: &str,
    reason: ChangeReason,
) -> Result<()> {
    plan.creates.push(CreateAction {
        relative: entry.relative.clone(),
        remote_path: root.join(remote_relative)?,
        reason,
    });
    Ok(())
}

fn schedule_upload(
    root: &RemoteRoot,
    plan: &mut SyncPlan,
    entry: &LocalEntry,
    remote_relative: &str,
    reason: ChangeReason,
    expected_remote: Option<RemoteSnapshot>,
) -> Result<()> {
    plan.upload_bytes = plan.upload_bytes.saturating_add(entry.size);
    plan.uploads.push(UploadAction {
        local: entry.clone(),
        remote_path: root.join(remote_relative)?,
        reason,
        expected_remote,
    });
    Ok(())
}

/// Upload over these NAS files whatever the comparison found, so none is adopted unverified:
/// what an interrupted server copy left, which recovery could not prove whole (`relatives` are
/// destination-relative). A path already written, deleted or copied by the plan, or with no local
/// file of the same spelling, is left to the plan. Returns how many uploads were added.
pub fn force_uploads(
    root: &RemoteRoot,
    plan: &mut SyncPlan,
    local: &LocalInventory,
    remote: &RemoteInventory,
    relatives: &BTreeSet<String>,
) -> Result<usize> {
    let mut forced = 0;
    for relative in relatives {
        let planned =
            plan.uploads
                .iter()
                .any(|action| action.local.relative == *relative)
                || plan
                    .copies
                    .iter()
                    .any(|action| action.to_relative == *relative)
                || plan.moves.iter().any(|action| {
                    action.to_relative == *relative || action.from_relative == *relative
                })
                || plan
                    .pre_deletes
                    .iter()
                    .chain(&plan.post_deletes)
                    .any(|action| action.relative == *relative);
        if planned {
            continue;
        }
        let (Some(entry), Some(remote_entry)) =
            (local.entries.get(relative), remote.entries.get(relative))
        else {
            continue;
        };
        if entry.kind != EntryKind::File || remote_entry.kind != EntryKind::File {
            continue;
        }
        schedule_upload(
            root,
            plan,
            entry,
            relative,
            ChangeReason::Forced,
            Some(overwritten_snapshot(remote_entry)),
        )?;
        plan.unchanged_files = plan.unchanged_files.saturating_sub(1);
        forced += 1;
    }
    Ok(forced)
}

/// The plan-time state of a remote file an upload is about to overwrite.
fn overwritten_snapshot(remote: &RemoteEntry) -> RemoteSnapshot {
    RemoteSnapshot {
        kind: remote.kind,
        size: remote.size,
        mtime_seconds: remote.mtime_seconds,
        content_md5: remote.content_md5,
        require_mtime: true,
    }
}

fn push_predelete(
    plan: &mut SyncPlan,
    pairs: &Correspondence,
    remote: &RemoteEntry,
    remote_entries: &BTreeMap<String, RemoteEntry>,
    compare: CompareMode,
    predeleted: &mut BTreeSet<String>,
) -> Result<()> {
    if predeleted.insert(remote.relative.clone()) {
        plan.pre_deletes.push(DeleteAction {
            relative: remote.relative.clone(),
            local_relative: pairs.local_relative(&remote.relative).into_owned(),
            remote_path: remote.remote_path.clone(),
            kind: remote.kind,
            type_conflict: true,
            snapshot: deletion_snapshot(remote, remote_entries, compare)?,
            destination_guard: None,
        });
    }
    Ok(())
}

/// Compare a same-path file pair under `mode`, returning `None` when the mode considers them
/// equal and otherwise the single observation that decided the difference. The reason is limited
/// to what the mode actually inspects: `SizeOnly` can only ever report a size difference, and
/// content mode reports a missing digest as such rather than as a digest mismatch.
fn compare_files(
    local: &LocalEntry,
    remote: &RemoteEntry,
    mode: CompareMode,
) -> Option<ChangeReason> {
    // Checked before the size comparison: a forced run performs no comparison at all, so it must
    // not report a size difference it never consulted.
    if mode == CompareMode::Force {
        return Some(ChangeReason::Forced);
    }
    if local.size != remote.size {
        return Some(ChangeReason::SizeDiffers);
    }
    let mtime_differs = !mtimes_agree(local.mtime_ms, remote.mtime_seconds);
    match mode {
        CompareMode::Force => Some(ChangeReason::Forced),
        CompareMode::SizeOnly => None,
        CompareMode::Metadata => mtime_differs.then_some(ChangeReason::MtimeDiffers),
        // Two empty files are identical by definition. Their digests are never selected, so
        // without this the pair would read as an unverifiable difference and upload every run.
        CompareMode::Content if local.size == 0 => {
            mtime_differs.then_some(ChangeReason::MtimeDiffers)
        }
        CompareMode::Content => match (local.content_md5, remote.content_md5) {
            (Some(local_digest), Some(remote_digest)) => {
                // `Md5Only` is the normal outcome now, not a degraded one: remote
                // comparison digests come from File Station's server-side MD5, which is
                // the only digest it computes without transferring the file. Treating it
                // as equality is the whole point of the change -- and is a decision about
                // *comparison* only. Deletion and server-copy still require strong proof
                // and obtain it separately; see `select_remote_digests`.
                //
                // Equal content is equal whatever the modification times say. A time that moved
                // alone (a daylight saving shift on FAT32, a `touch`, a restore, a DSM that does not
                // keep the time an upload sends) used to re-send every byte of the file.
                match local_digest.compare_content(&remote_digest) {
                    ContentMatch::Strong | ContentMatch::Md5Only => None,
                    ContentMatch::Differs => Some(ChangeReason::ContentDiffers),
                }
            }
            // A digest is unavailable, so content equality was never established. Name the
            // metadata difference when there is one rather than an unperformed content check.
            _ if mtime_differs => Some(ChangeReason::MtimeDiffers),
            // Nothing distinguishes the pair except an absent digest. Upload anyway, and name
            // the side that could not be hashed instead of claiming the fingerprints disagreed. A local
            // digest is the precondition for the remote lookup, so it is named first.
            (None, _) => Some(ChangeReason::LocalDigestUnavailable),
            (Some(_), None) => Some(ChangeReason::RemoteDigestUnavailable),
        },
    }
}

/// Fail closed on an inventory [`Scope::confine`] was not applied to. Every local entry is
/// something the plan may write, and a remote entry at the same path is something it may replace:
/// each must be in scope by its kind or be a folder the walks pass through. For a shallow
/// folder's child directory that would be a replacement of whatever lies beneath it, which nobody
/// listed. A remote-only entry outside the scope is left to the deletion gate, which skips it by
/// its kind ([`Scope::contains`]).
fn require_confined(scope: &Scope, local: &LocalInventory, remote: &RemoteInventory) -> Result<()> {
    if scope.is_root() {
        return Ok(());
    }
    let unconfined = local
        .entries
        .values()
        .map(|entry| (entry.relative.as_str(), entry.kind))
        .chain(
            remote
                .entries
                .values()
                .filter(|entry| local.entries.contains_key(&entry.relative))
                .map(|entry| (entry.relative.as_str(), entry.kind)),
        )
        .find(|(relative, kind)| !scope.admits(relative, *kind));
    match unconfined {
        Some((relative, kind)) => Err(Error::Message(format!(
            "scope_unconfined: {relative:?} ({}) reached the planner outside the scope {}; nothing \
            was planned",
            kind.as_str(),
            scope.describe()
        ))),
        None => Ok(()),
    }
}

fn replace_uploads_with_server_copies(
    plan: &mut SyncPlan,
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    options: &PlanOptions,
    resolution: &Resolution,
    moved: &BTreeSet<String>,
) -> Result<()> {
    let pairs = &resolution.pairs;
    let shield = &resolution.shield;
    if !options.server_copy {
        return Ok(());
    }

    let predeleted: BTreeSet<&str> = plan
        .pre_deletes
        .iter()
        .map(|action| action.relative.as_str())
        .collect();
    let mut local_by_content: BTreeMap<(u64, ContentMd5, i64), Vec<usize>> = BTreeMap::new();
    for (index, upload) in plan.uploads.iter().enumerate() {
        if upload.local.size == 0 || pairs.remote_of(remote, &upload.local.relative).is_some() {
            continue;
        }
        let digest = upload.local.content_md5.ok_or_else(|| {
            Error::Message("content comparison requires every local file digest".to_owned())
        })?;
        if !digest.has_full_proof() {
            return Err(Error::Message(
                "content comparison requires every local MD5/CRC32/SHA-256 fingerprint".to_owned(),
            ));
        }
        // Checked after the fingerprint so the fail-closed rule above still covers every upload.
        if upload.local.size < SERVER_COPY_MIN_BYTES {
            continue;
        }
        local_by_content
            .entry((
                upload.local.size,
                digest,
                local_mtime_seconds(&upload.local),
            ))
            .or_default()
            .push(index);
    }

    let mut remote_by_content: BTreeMap<(u64, ContentMd5, i64), Vec<&RemoteEntry>> =
        BTreeMap::new();
    for entry in remote.entries.values() {
        if entry.kind != EntryKind::File
            || entry.size < SERVER_COPY_MIN_BYTES
            || pairs.local_of(local, &entry.relative).is_some()
            || is_protected(entry, rules, pairs)
            || predeleted.contains(entry.relative.as_str())
            || moved.contains(&entry.relative)
            || shield.covers(&entry.relative)
            || resolution.is_leftover(&entry.relative)
        {
            continue;
        }
        let Some(digest) = entry.content_md5 else {
            continue;
        };
        if !digest.has_full_proof() {
            continue;
        }
        remote_by_content
            .entry((entry.size, digest, entry.mtime_seconds))
            .or_default()
            .push(entry);
    }

    let mut replacements = BTreeMap::new();
    for ((expected_size, digest, expected_mtime_seconds), local_candidates) in local_by_content {
        let Some(remote_candidates) =
            remote_by_content.get(&(expected_size, digest, expected_mtime_seconds))
        else {
            continue;
        };
        // Ambiguity is not an integrity failure: retain each independently verified upload.
        if local_candidates.len() != 1 || remote_candidates.len() != 1 {
            continue;
        }

        let upload_index = local_candidates[0];
        let upload = &plan.uploads[upload_index];
        let source = remote_candidates[0];
        let (source_parent, source_name) = crate::path::parent_and_name(&source.remote_path)?;
        let (target_parent, target_name) = crate::path::parent_and_name(&upload.remote_path)?;
        // CopyMove can copy without removing the source, but it cannot assign a new basename.
        // Only optimize a parent change whose final name is already exact; every other rename
        // safely keeps the verified-upload path.
        if source_parent == target_parent || source_name != target_name {
            continue;
        }
        replacements.insert(
            upload_index,
            CopyAction {
                from_relative: source.relative.clone(),
                from_remote_path: source.remote_path.clone(),
                to_relative: upload.local.relative.clone(),
                to_remote_path: upload.remote_path.clone(),
                local: upload.local.clone(),
                expected_size,
                content_md5: digest,
                source_snapshot: RemoteSnapshot {
                    kind: EntryKind::File,
                    size: source.size,
                    mtime_seconds: source.mtime_seconds,
                    content_md5: Some(digest),
                    require_mtime: true,
                },
            },
        );
    }

    if replacements.is_empty() {
        return Ok(());
    }
    let mut kept = Vec::with_capacity(plan.uploads.len() - replacements.len());
    for (index, upload) in plan.uploads.drain(..).enumerate() {
        if let Some(copy) = replacements.remove(&index) {
            plan.upload_bytes = plan.upload_bytes.saturating_sub(upload.local.size);
            plan.copies.push(copy);
        } else {
            kept.push(upload);
        }
    }
    plan.uploads = kept;
    Ok(())
}

// ---------------------------------------------------------------------------
// Rename and move carry
//
// A local rename is a new local name the NAS lacks (`U`, a missing-remote upload) and an old NAS
// name nothing local pairs with (`R`, a remote-only file). Without this, `U` was uploaded in full
// and `R` stayed under `delete = false`, a duplicate. When File Station's server-side MD5 of `R`
// equals the MD5 of `U`'s live local fingerprint, `R` is moved to `U`'s name instead.
//
// Candidates are keyed on size alone: whether this NAS keeps the modification time an upload
// sends is not known, so the time and the name only rank candidates. The metadata modes also
// require the time to agree, because a moved entry whose time disagrees would be uploaded by the
// next run as `mtime-differs`. Every rule here is pure and shared by the digest pass, which asks
// File Station for exactly the MD5s this matching reads, and by `build_plan`.
// ---------------------------------------------------------------------------

/// The move-proof digests a plan needs, beside the comparison and strong selections.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MoveProofSelection {
    /// NAS files whose server-side MD5 may prove a move. Never downloaded for it.
    pub remote: BTreeSet<String>,
    /// New local files whose live fingerprint the proof compares with. Content mode fingerprints
    /// them anyway; the metadata modes read nothing else.
    pub local: BTreeSet<String>,
}

/// The digests a move proof reads: for each new local file, the MD5 of its best-ranked candidates
/// ([`MOVE_PROOF_CANDIDATES_PER_FILE`]), within the run's budget ([`MOVE_PROOF_MD5_BUDGET`]).
pub fn select_move_proof_digests(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    options: MoveOptions<'_>,
) -> MoveProofSelection {
    let resolution = resolve(local, remote, rules, options.delete, Vec::new());
    let mut selection = MoveProofSelection::default();
    for file in move_candidates(local, remote, rules, &resolution, options) {
        if file.selected.is_empty() {
            continue;
        }
        selection.local.insert(file.local.relative.clone());
        selection.remote.extend(
            file.selected
                .iter()
                .map(|(source, _)| source.relative.clone()),
        );
    }
    selection
}

/// The NAS files the digests already read make move sources: the matching [`build_plan`] makes
/// from the same inputs.
///
/// Content mode asks this before it downloads deletion guards: a file about to be moved is not
/// deleted, so its guard is never downloaded. One that is not moved after all keeps the MD5 only,
/// and `build_plan` keeps it for the next mirror run ([`KeptMoveSource`]).
pub fn planned_move_sources(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    options: MoveOptions<'_>,
) -> BTreeSet<String> {
    let resolution = resolve(local, remote, rules, options.delete, Vec::new());
    let candidates = move_candidates(local, remote, rules, &resolution, options);
    match_moves(local, remote, &resolution.pairs, &candidates)
        .matched
        .into_iter()
        .map(|matched| matched.source.relative.clone())
        .collect()
}

/// The remote-only NAS files that could be the source of a move, each with its local spelling:
/// where the verified-pair index may hold the record of its local twin ([`RenameEvidence`]).
///
/// Only files of a new local file's size, so a run with nothing new reads nothing. The caller
/// reads these records before the digest pass and passes them in [`PlanOptions::rename_evidence`].
pub fn rename_evidence_wanted(
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    delete: bool,
    compare: CompareMode,
    scope: &Scope,
) -> Vec<(String, String)> {
    if compare == CompareMode::Force {
        return Vec::new();
    }
    let resolution = resolve(local, remote, rules, delete, Vec::new());
    let sizes: HashSet<u64> = local
        .entries
        .values()
        .filter(|entry| is_new_file(entry, remote, &resolution))
        .map(|entry| entry.size)
        .collect();
    if sizes.is_empty() {
        return Vec::new();
    }
    remote
        .entries
        .values()
        .filter(|entry| {
            sizes.contains(&entry.size) && is_move_source(entry, local, rules, &resolution, scope)
        })
        .map(|entry| {
            (
                entry.relative.clone(),
                resolution
                    .pairs
                    .local_relative(&entry.relative)
                    .into_owned(),
            )
        })
        .collect()
}

/// Whether a local entry is a new file a move could carry: an unpaired, unshielded, non-empty file.
/// An empty file has one possible content and costs nothing to upload, so it is never a candidate:
/// every empty NAS file would prove equal to it.
fn is_new_file(entry: &LocalEntry, remote: &RemoteInventory, resolution: &Resolution) -> bool {
    entry.kind == EntryKind::File
        && entry.size > 0
        && !resolution.shield.covers(&entry.relative)
        && resolution
            .pairs
            .remote_of(remote, &entry.relative)
            .is_none()
}

/// One new local file a move could carry, and the NAS files ranked for it.
struct CandidateFile<'a> {
    local: &'a LocalEntry,
    /// Its NAS spelling: where an upload of it writes.
    remote_relative: String,
    /// Its best-ranked candidates whose MD5 the run asks for, best first, each with what ties it to
    /// the new file beyond its content.
    selected: Vec<(&'a RemoteEntry, MoveTier)>,
    /// The run's budget left out one of its ranked candidates.
    cut: bool,
    /// This DSM lacks the API every one of its candidates would need.
    unsupported: bool,
    /// Under `delete = false`: remote-only files of its size exist, and nothing shows one of them is
    /// this file renamed or moved. Uploaded, and counted.
    declined: Option<MoveDeclineCause>,
}

/// The new local files with a move candidate, in local order, each with its ranked selection.
///
/// Under `delete = false` a candidate must be tied to the new file by the index's record of its
/// local twin ([`MoveTier::RenameIdentity`] or [`MoveTier::CopyThenDelete`]): a remote-only file
/// with no such tie is kept as the archive it may be. Under `delete = true` every remote-only file
/// of the size is a candidate, the tied ones ranking first.
fn move_candidates<'a>(
    local: &'a LocalInventory,
    remote: &'a RemoteInventory,
    rules: &IgnoreRules,
    resolution: &Resolution,
    options: MoveOptions<'_>,
) -> Vec<CandidateFile<'a>> {
    // A forced run promises an unconditional upload of every file.
    if options.compare == CompareMode::Force {
        return Vec::new();
    }
    let pairs = &resolution.pairs;
    let mut files = Vec::new();
    let mut sizes = HashSet::new();
    for entry in local.entries.values() {
        if !is_new_file(entry, remote, resolution) {
            continue;
        }
        sizes.insert(entry.size);
        files.push(entry);
    }
    if files.is_empty() {
        return Vec::new();
    }
    let index = SourceIndex::build(
        local,
        remote,
        rules,
        resolution,
        options.scope,
        &sizes,
        options.evidence,
    );
    let mtime_required = options.compare != CompareMode::Content;
    let mut candidates = Vec::new();
    let mut ranked_all = Vec::new();
    for entry in files {
        let seconds = agreeing_seconds(entry.mtime_ms);
        let remote_relative = pairs.remote_relative(&entry.relative).into_owned();
        let (parent, name) = relative_parent_and_name(&remote_relative);
        let beside = |source: &RemoteEntry| relative_parent_and_name(&source.relative).0 == parent;
        // The files the index ties to this one. The metadata modes also need the NAS time to
        // agree, or the moved file would be uploaded by the next run as `mtime-differs`.
        let tiered = index
            .tiered(entry, name)
            .into_iter()
            .filter(|(source, _)| {
                !mtime_required || mtimes_agree(entry.mtime_ms, source.mtime_seconds)
            })
            .collect::<Vec<_>>();
        let mut file = CandidateFile {
            local: entry,
            remote_relative: remote_relative.clone(),
            selected: Vec::new(),
            cut: false,
            unsupported: false,
            declined: None,
        };
        let ranked = if options.delete {
            if tiered.is_empty() && !index.has_any(entry.size, &seconds, mtime_required) {
                continue;
            }
            // Every move needs Rename; one to another folder also needs CopyMove.
            if options.server_rename {
                let tiered = tiered
                    .into_iter()
                    .filter(|(source, _)| options.server_copy || beside(source))
                    .collect::<Vec<_>>();
                let seeded = tiered
                    .iter()
                    .take(MOVE_PROOF_CANDIDATES_PER_FILE)
                    .map(|(source, _)| *source)
                    .collect();
                index
                    .ranked(
                        &NewFileKey {
                            size: entry.size,
                            name,
                            parent,
                            seconds: &seconds,
                        },
                        mtime_required,
                        !options.server_copy,
                        seeded,
                    )
                    .into_iter()
                    .map(|source| {
                        let tier = tiered
                            .iter()
                            .find(|(tied, _)| std::ptr::eq(*tied, source))
                            .map_or(MoveTier::Content, |(_, tier)| *tier);
                        (source, tier)
                    })
                    .collect()
            } else {
                Vec::new()
            }
        } else if tiered.is_empty() {
            if !index.by_size.contains_key(&entry.size) {
                continue;
            }
            file.declined = Some(if !options.evidence.available {
                MoveDeclineCause::NoRenameEvidence
            } else if index.recorded_sizes.contains(&entry.size) {
                MoveDeclineCause::FreshCopy
            } else if index.changed_sizes.contains(&entry.size) {
                MoveDeclineCause::RemoteChangedSinceVerified
            } else {
                MoveDeclineCause::ArchivedRemoteOnly
            });
            candidates.push(file);
            ranked_all.push(Vec::new());
            continue;
        } else if options.server_rename {
            tiered
                .into_iter()
                .filter(|(source, _)| options.server_copy || beside(source))
                .take(MOVE_PROOF_CANDIDATES_PER_FILE)
                .collect()
        } else {
            Vec::new()
        };
        file.unsupported = ranked.is_empty();
        candidates.push(file);
        ranked_all.push(ranked);
    }
    // The budget goes to every new file's best candidate first, then to the rest, so it carries as
    // many renames as it can. A NAS file already selected costs nothing more.
    let mut budget: HashSet<&str> = HashSet::new();
    for rank in 0..MOVE_PROOF_CANDIDATES_PER_FILE {
        for (file, ranked) in candidates.iter_mut().zip(&ranked_all) {
            let Some((source, tier)) = ranked.get(rank) else {
                continue;
            };
            if budget.contains(source.relative.as_str()) || budget.len() < MOVE_PROOF_MD5_BUDGET {
                budget.insert(&source.relative);
                file.selected.push((source, *tier));
            } else {
                file.cut = true;
            }
        }
    }
    candidates
}

/// The NAS seconds a local modification time agrees with ([`mtimes_agree`]): its floor and its
/// rounding, one value when they coincide.
fn agreeing_seconds(mtime_ms: i64) -> Vec<i64> {
    let floored = mtime_ms.div_euclid(1000);
    let rounded = mtime_ms.saturating_add(500).div_euclid(1000);
    if floored == rounded {
        vec![floored]
    } else {
        vec![floored, rounded]
    }
}

/// Whether a remote file may be the source of a move: remote-only, and nothing the plan must leave
/// as it is. The union of a server copy source's filters and the mirror deletion gate's.
fn is_move_source(
    entry: &RemoteEntry,
    local: &LocalInventory,
    rules: &IgnoreRules,
    resolution: &Resolution,
    scope: &Scope,
) -> bool {
    entry.kind == EntryKind::File
        && entry.size > 0
        && resolution.pairs.local_of(local, &entry.relative).is_none()
        && !is_protected(entry, rules, &resolution.pairs)
        && !resolution.shield.covers(&entry.relative)
        && !resolution.is_leftover(&entry.relative)
        && !has_local_file_ancestor(&entry.relative, local)
        && scope.contains(&entry.relative, false)
}

/// The possible move sources of the sizes a new local file has, indexed so that the best-ranked
/// candidates of each new file are found without scanning every file of its size: planning stays
/// linear when thousands of files share one size (a renamed folder of equal-sized files).
///
/// Each list is in path order, which is remote-path order, the ranking's last key.
#[derive(Default)]
struct SourceIndex<'a> {
    by_size: HashMap<u64, Vec<&'a RemoteEntry>>,
    by_name: HashMap<(u64, &'a str), Vec<&'a RemoteEntry>>,
    by_name_second: HashMap<(u64, &'a str, i64), Vec<&'a RemoteEntry>>,
    by_second: HashMap<(u64, i64), Vec<&'a RemoteEntry>>,
    by_parent: HashMap<(u64, &'a str), Vec<&'a RemoteEntry>>,
    by_parent_second: HashMap<(u64, &'a str, i64), Vec<&'a RemoteEntry>>,
    /// The record of each source's local twin, when the index has one and the NAS file is still as
    /// it verified it.
    twins: HashMap<&'a str, TwinRecord>,
    /// Sources with such a record, by size and the twin's device and inode.
    by_twin_identity: HashMap<(u64, u64, u64), Vec<&'a RemoteEntry>>,
    /// Sources with such a record, by size and the twin's modification second.
    by_twin_second: HashMap<(u64, i64), Vec<&'a RemoteEntry>>,
    by_twin_second_name: HashMap<(u64, i64, &'a str), Vec<&'a RemoteEntry>>,
    /// Sizes holding a source with such a record.
    recorded_sizes: HashSet<u64>,
    /// Sizes holding a source whose twin was recorded and which changed on the NAS since.
    changed_sizes: HashSet<u64>,
}

impl<'a> SourceIndex<'a> {
    fn build(
        local: &LocalInventory,
        remote: &'a RemoteInventory,
        rules: &IgnoreRules,
        resolution: &Resolution,
        scope: &Scope,
        sizes: &HashSet<u64>,
        evidence: &RenameEvidence,
    ) -> Self {
        let mut index = Self::default();
        for entry in remote.entries.values() {
            if !sizes.contains(&entry.size)
                || !is_move_source(entry, local, rules, resolution, scope)
            {
                continue;
            }
            let size = entry.size;
            let second = entry.mtime_seconds;
            let (parent, name) = relative_parent_and_name(&entry.relative);
            match evidence.records.get(&entry.relative) {
                Some(record) if record.matches_remote(entry) => {
                    let twin_second = record.local_mtime_ms().div_euclid(1000);
                    index.twins.insert(&entry.relative, *record);
                    index.recorded_sizes.insert(size);
                    index
                        .by_twin_identity
                        .entry((size, record.device, record.inode))
                        .or_default()
                        .push(entry);
                    index
                        .by_twin_second
                        .entry((size, twin_second))
                        .or_default()
                        .push(entry);
                    index
                        .by_twin_second_name
                        .entry((size, twin_second, name))
                        .or_default()
                        .push(entry);
                }
                Some(_) => {
                    index.changed_sizes.insert(size);
                }
                None => {}
            }
            index.by_size.entry(size).or_default().push(entry);
            index.by_name.entry((size, name)).or_default().push(entry);
            index
                .by_name_second
                .entry((size, name, second))
                .or_default()
                .push(entry);
            index
                .by_second
                .entry((size, second))
                .or_default()
                .push(entry);
            index
                .by_parent
                .entry((size, parent))
                .or_default()
                .push(entry);
            index
                .by_parent_second
                .entry((size, parent, second))
                .or_default()
                .push(entry);
        }
        index
    }

    /// The sources the index ties to a new file, best first: [`MoveTier::RenameIdentity`] before
    /// [`MoveTier::CopyThenDelete`], then the same name, then path order. At most
    /// [`MOVE_PROOF_CANDIDATES_PER_FILE`] of each tier, read from the index without scanning.
    fn tiered(&self, local: &LocalEntry, name: &str) -> Vec<(&'a RemoteEntry, MoveTier)> {
        let wanted = MOVE_PROOF_CANDIDATES_PER_FILE;
        let size = local.size;
        let named = |source: &RemoteEntry| relative_parent_and_name(&source.relative).1 == name;
        let tier = |source: &RemoteEntry| {
            self.twins
                .get(source.relative.as_str())
                .and_then(|record| record.tier_for(local))
        };
        let mut tiered: Vec<(&'a RemoteEntry, MoveTier)> = Vec::new();
        if local.identity.is_known() {
            let mut same = listed(self.by_twin_identity.get(&(
                size,
                local.identity.device,
                local.identity.inode,
            )))
            .iter()
            .copied()
            .filter(|source| tier(source) == Some(MoveTier::RenameIdentity))
            .take(wanted)
            .collect::<Vec<_>>();
            same.sort_by_key(|source| !named(source));
            tiered.extend(
                same.into_iter()
                    .map(|source| (source, MoveTier::RenameIdentity)),
            );
        }
        // A copy keeps the time to the second: the twin's second, or one either side of it.
        let base = local.mtime_ms.div_euclid(1000);
        let seconds = [base.saturating_sub(1), base, base.saturating_add(1)];
        let mut copies: Vec<&'a RemoteEntry> = Vec::new();
        for named_only in [true, false] {
            let mut found: Vec<&'a RemoteEntry> = Vec::new();
            for second in seconds {
                let bucket = if named_only {
                    listed(self.by_twin_second_name.get(&(size, second, name)))
                } else {
                    listed(self.by_twin_second.get(&(size, second)))
                };
                found.extend(
                    bucket
                        .iter()
                        .copied()
                        .filter(|source| named_only || !named(source))
                        .filter(|source| tier(source) == Some(MoveTier::CopyThenDelete))
                        .take(wanted),
                );
            }
            found.sort_by(|left, right| left.relative.cmp(&right.relative));
            copies.extend(found);
        }
        tiered.extend(
            copies
                .into_iter()
                .take(wanted)
                .map(|source| (source, MoveTier::CopyThenDelete)),
        );
        tiered
    }

    fn has_any(&self, size: u64, seconds: &[i64], mtime_required: bool) -> bool {
        if mtime_required {
            seconds
                .iter()
                .any(|second| self.by_second.contains_key(&(size, *second)))
        } else {
            self.by_size.contains_key(&size)
        }
    }

    /// The best [`MOVE_PROOF_CANDIDATES_PER_FILE`] candidates of a new file, best first: the same
    /// name first, then an agreeing modification time, then the same folder, then path order.
    ///
    /// The six classes this ranking defines are read in order from the index, and each class is
    /// read only while fewer candidates than wanted were found. A class's filter skips only members
    /// of an earlier class, each of which was read whole and so holds fewer than wanted: the work
    /// per new file is bounded however many files share its size.
    fn ranked(
        &self,
        file: &NewFileKey<'_>,
        mtime_required: bool,
        same_folder_only: bool,
        seeded: Vec<&'a RemoteEntry>,
    ) -> Vec<&'a RemoteEntry> {
        let NewFileKey {
            size,
            name,
            parent,
            seconds,
        } = *file;
        // The sources the index ties to the new file come first; the classes below skip them.
        let mut ranked = seeded;
        let agrees = |entry: &RemoteEntry| seconds.contains(&entry.mtime_seconds);
        let named = |entry: &RemoteEntry| relative_parent_and_name(&entry.relative).1 == name;
        let beside = |entry: &RemoteEntry| relative_parent_and_name(&entry.relative).0 == parent;
        let floor = seconds[0];
        let round = seconds.last().copied().unwrap_or(floor);
        let second = round != floor;
        // The same name and an agreeing time, in another folder (the same folder and the same name
        // is the new file's own path, which the NAS lacks).
        if !same_folder_only {
            take_ranked(
                &mut ranked,
                merged(
                    listed(self.by_name_second.get(&(size, name, floor))),
                    listed(
                        second
                            .then(|| self.by_name_second.get(&(size, name, round)))
                            .flatten(),
                    ),
                ),
            );
            // The same name, another time.
            if !mtime_required {
                take_ranked(
                    &mut ranked,
                    listed(self.by_name.get(&(size, name)))
                        .iter()
                        .copied()
                        .filter(|entry| !agrees(entry)),
                );
            }
        }
        // Another name and an agreeing time, in the same folder.
        take_ranked(
            &mut ranked,
            merged(
                listed(self.by_parent_second.get(&(size, parent, floor))),
                listed(
                    second
                        .then(|| self.by_parent_second.get(&(size, parent, round)))
                        .flatten(),
                ),
            ),
        );
        // Another name and an agreeing time, in another folder.
        if !same_folder_only {
            take_ranked(
                &mut ranked,
                merged(
                    listed(self.by_second.get(&(size, floor))),
                    listed(second.then(|| self.by_second.get(&(size, round))).flatten()),
                )
                .filter(|entry| !named(entry) && !beside(entry)),
            );
        }
        if !mtime_required {
            // Another name and another time, in the same folder.
            take_ranked(
                &mut ranked,
                listed(self.by_parent.get(&(size, parent)))
                    .iter()
                    .copied()
                    .filter(|entry| !agrees(entry)),
            );
            // Everything else of the size.
            if !same_folder_only {
                take_ranked(
                    &mut ranked,
                    listed(self.by_size.get(&size))
                        .iter()
                        .copied()
                        .filter(|entry| !named(entry) && !beside(entry) && !agrees(entry)),
                );
            }
        }
        ranked
    }
}

/// What ranks a new file's move candidates: its size, name and folder, and the listing seconds its
/// modification time agrees with.
#[derive(Clone, Copy)]
struct NewFileKey<'q> {
    size: u64,
    name: &'q str,
    parent: &'q str,
    seconds: &'q [i64],
}

/// Append a ranking class to `ranked` until it holds [`MOVE_PROOF_CANDIDATES_PER_FILE`].
///
/// Checked before each element is drawn: a class's filter may have to skip every remaining member
/// of its size to find nothing, which only a ranking that still wants a candidate may pay for.
fn take_ranked<'a>(
    ranked: &mut Vec<&'a RemoteEntry>,
    mut class: impl Iterator<Item = &'a RemoteEntry>,
) {
    while ranked.len() < MOVE_PROOF_CANDIDATES_PER_FILE {
        let Some(entry) = class.next() else {
            return;
        };
        if !ranked.iter().any(|present| std::ptr::eq(*present, entry)) {
            ranked.push(entry);
        }
    }
}

/// An index list, or none.
fn listed<'s, 'a>(list: Option<&'s Vec<&'a RemoteEntry>>) -> &'s [&'a RemoteEntry] {
    list.map_or(&[], Vec::as_slice)
}

/// Two lists in path order, merged in path order.
fn merged<'s, 'a: 's>(
    mut first: &'s [&'a RemoteEntry],
    mut second: &'s [&'a RemoteEntry],
) -> impl Iterator<Item = &'a RemoteEntry> + 's {
    std::iter::from_fn(move || match (first.split_first(), second.split_first()) {
        (Some((left, rest)), Some((right, _))) if left.relative <= right.relative => {
            first = rest;
            Some(*left)
        }
        (_, Some((right, rest))) => {
            second = rest;
            Some(*right)
        }
        (Some((left, rest)), None) => {
            first = rest;
            Some(*left)
        }
        (None, None) => None,
    })
}

/// The steps of a move, between root-relative NAS spellings.
#[derive(Clone, Debug, Eq, PartialEq)]
enum RelativeSteps {
    Rename,
    Move,
    MoveThenRename { intermediate: String },
}

fn relative_steps(to_relative: &str, from_relative: &str) -> RelativeSteps {
    let (to_parent, to_name) = relative_parent_and_name(to_relative);
    let (from_parent, from_name) = relative_parent_and_name(from_relative);
    if to_parent == from_parent {
        RelativeSteps::Rename
    } else if to_name == from_name {
        RelativeSteps::Move
    } else if to_parent.is_empty() {
        RelativeSteps::MoveThenRename {
            intermediate: from_name.to_owned(),
        }
    } else {
        RelativeSteps::MoveThenRename {
            intermediate: format!("{to_parent}/{from_name}"),
        }
    }
}

/// What a comparison of a new file with a candidate established; `None` when a digest is missing.
fn move_proof(local: &LocalEntry, source: &RemoteEntry) -> Option<ContentMatch> {
    let (Some(local_digest), Some(remote_digest)) = (local.content_md5, source.content_md5) else {
        return None;
    };
    Some(local_digest.compare_content(&remote_digest))
}

/// A new file matched with the NAS file a move carries to it.
struct MatchedMove<'a> {
    /// Index into the candidate list.
    file: usize,
    source: &'a RemoteEntry,
    steps: RelativeSteps,
    proof: ContentMatch,
    tier: MoveTier,
}

/// What [`match_moves`] decided, in the candidate list's order.
struct Matching<'a> {
    matched: Vec<MatchedMove<'a>>,
    fallbacks: Vec<MoveFallback>,
    declines: Vec<MoveDecline>,
}

/// Match new files with proven sources, each source at most once and each new file at most once:
/// every rename tied by identity first, then every copy-then-delete, then content alone, each pass
/// over the new files in local order and each one's candidates best first.
///
/// Candidates proven equal hold identical bytes, so moving any of them is correct: several proven
/// candidates are not an ambiguity. A new file with a candidate falls back to an upload only when
/// none of its candidates proves equal and is still free, each named with its cause.
fn match_moves<'a>(
    local: &LocalInventory,
    remote: &RemoteInventory,
    pairs: &Correspondence,
    candidates: &[CandidateFile<'a>],
) -> Matching<'a> {
    // The name a two-step move passes through must be free on the NAS and in the plan: a local
    // entry there is written, created or kept there by this run.
    let taken = |relative: &str| {
        remote.entries.contains_key(relative)
            || local
                .entries
                .contains_key(pairs.local_relative(relative).as_ref())
    };
    /// What the passes saw of one new file's candidates.
    #[derive(Default)]
    struct Seen<'a> {
        matched: bool,
        used_up: bool,
        intermediate_taken: bool,
        /// The first candidate with no MD5: named, as the one the proof could not read.
        missing: Option<&'a RemoteEntry>,
    }
    let mut seen: Vec<Seen<'a>> = candidates.iter().map(|_| Seen::default()).collect();
    let mut used: HashSet<&str> = HashSet::new();
    let mut matched = Vec::new();
    for pass in MoveTier::ALL {
        for (index, file) in candidates.iter().enumerate() {
            if seen[index].matched {
                continue;
            }
            for (source, tier) in &file.selected {
                if *tier != pass {
                    continue;
                }
                let proof = match move_proof(file.local, source) {
                    None => {
                        seen[index].missing = seen[index].missing.or(Some(*source));
                        continue;
                    }
                    Some(ContentMatch::Differs) => continue,
                    Some(proof) => proof,
                };
                if used.contains(source.relative.as_str()) {
                    seen[index].used_up = true;
                    continue;
                }
                let steps = relative_steps(&file.remote_relative, &source.relative);
                if let RelativeSteps::MoveThenRename { intermediate } = &steps
                    && taken(intermediate)
                {
                    seen[index].intermediate_taken = true;
                    continue;
                }
                used.insert(&source.relative);
                seen[index].matched = true;
                matched.push(MatchedMove {
                    file: index,
                    source,
                    steps,
                    proof,
                    tier: *tier,
                });
                break;
            }
        }
    }
    let mut fallbacks = Vec::new();
    let mut declines = Vec::new();
    for (file, seen) in candidates.iter().zip(&seen) {
        if seen.matched {
            continue;
        }
        if let Some(cause) = file.declined {
            declines.push(MoveDecline {
                relative: file.local.relative.clone(),
                from_relative: None,
                cause,
            });
            continue;
        }
        if file.unsupported {
            fallbacks.push(MoveFallback {
                relative: file.local.relative.clone(),
                from_relative: None,
                cause: MoveFallbackCause::RenameUnsupported,
            });
            continue;
        }
        let (cause, named) = if seen.intermediate_taken {
            (MoveFallbackCause::IntermediateTaken, None)
        } else if seen.used_up {
            (MoveFallbackCause::CandidateTaken, None)
        } else if file.cut {
            (MoveFallbackCause::ProofBudget, None)
        } else if let Some(source) = seen.missing {
            (MoveFallbackCause::Md5Unavailable, Some(source))
        } else {
            (MoveFallbackCause::ContentDiffers, None)
        };
        fallbacks.push(MoveFallback {
            relative: file.local.relative.clone(),
            from_relative: named
                .or(file.selected.first().map(|(source, _)| *source))
                .map(|source| source.relative.clone()),
            cause,
        });
    }
    Matching {
        matched,
        fallbacks,
        declines,
    }
}

/// Replace each missing-remote upload a proven move carries with that move, and name every other
/// new file that had a candidate, or count it when nothing tied a candidate to it. Returns the NAS
/// files moved, which are not deleted.
fn replace_uploads_with_moves(
    plan: &mut SyncPlan,
    local: &LocalInventory,
    remote: &RemoteInventory,
    rules: &IgnoreRules,
    options: &PlanOptions,
    resolution: &Resolution,
) -> Result<BTreeSet<String>> {
    let candidates = move_candidates(local, remote, rules, resolution, options.moves());
    let Matching {
        matched,
        fallbacks,
        declines,
    } = match_moves(local, remote, &resolution.pairs, &candidates);
    let uploads: HashMap<&str, usize> = plan
        .uploads
        .iter()
        .enumerate()
        .filter(|(_, upload)| {
            upload.reason == ChangeReason::MissingRemote && upload.expected_remote.is_none()
        })
        .map(|(index, upload)| (upload.local.relative.as_str(), index))
        .collect();
    let mut replacements: BTreeMap<usize, MoveAction> = BTreeMap::new();
    for matched in matched {
        let file = &candidates[matched.file];
        // Every candidate is an unpaired, unshielded local file, which the loop above scheduled
        // as a missing-remote upload. Anything else is a planner defect: fail closed.
        let index = *uploads.get(file.local.relative.as_str()).ok_or_else(|| {
            Error::Message(format!(
                "move planning found no missing-remote upload of {:?}; nothing was planned",
                file.local.relative
            ))
        })?;
        let upload = &plan.uploads[index];
        let source = matched.source;
        let content_md5 = upload.local.content_md5.ok_or_else(|| {
            Error::Message(format!(
                "move planning proved {:?} without its local digest; nothing was planned",
                file.local.relative
            ))
        })?;
        let (to_folder, to_name) = crate::path::parent_and_name(&upload.remote_path)?;
        let (_, from_name) = crate::path::parent_and_name(&source.remote_path)?;
        let steps = match matched.steps {
            RelativeSteps::Rename => MoveSteps::Rename {
                new_name: to_name.to_owned(),
            },
            RelativeSteps::Move => MoveSteps::Move {
                destination_folder: to_folder.to_owned(),
            },
            RelativeSteps::MoveThenRename { .. } => MoveSteps::MoveThenRename {
                destination_folder: to_folder.to_owned(),
                intermediate: format!("{to_folder}/{from_name}"),
                new_name: to_name.to_owned(),
            },
        };
        replacements.insert(
            index,
            MoveAction {
                from_relative: source.relative.clone(),
                from_remote_path: source.remote_path.clone(),
                from_local_relative: resolution
                    .pairs
                    .local_relative(&source.relative)
                    .into_owned(),
                to_relative: upload.local.relative.clone(),
                to_remote_path: upload.remote_path.clone(),
                local: upload.local.clone(),
                expected_size: upload.local.size,
                content_md5,
                proof: matched.proof,
                tier: matched.tier,
                source_snapshot: RemoteSnapshot {
                    kind: EntryKind::File,
                    size: source.size,
                    mtime_seconds: source.mtime_seconds,
                    content_md5: None,
                    require_mtime: true,
                },
                steps,
                mirror: options.delete,
            },
        );
    }
    plan.move_fallbacks.extend(fallbacks);
    plan.moves_declined.extend(declines);
    let moved: BTreeSet<String> = replacements
        .values()
        .map(|action| action.from_relative.clone())
        .collect();
    if !replacements.is_empty() {
        let mut kept = Vec::with_capacity(plan.uploads.len() - replacements.len());
        for (index, upload) in plan.uploads.drain(..).enumerate() {
            if let Some(action) = replacements.remove(&index) {
                plan.upload_bytes = plan.upload_bytes.saturating_sub(upload.local.size);
                plan.moves.push(action);
            } else {
                kept.push(upload);
            }
        }
        plan.uploads = kept;
    }
    decline_local_twins(plan, local, remote, resolution);
    Ok(moved)
}

/// Count every new file whose content a file the source still holds already has on the NAS: a
/// deliberate duplicate, never a move ([`MoveDeclineCause::LocalTwinPresent`]). Known where both
/// digests were read: content mode, for the same-size pairs it compares.
fn decline_local_twins(
    plan: &mut SyncPlan,
    local: &LocalInventory,
    remote: &RemoteInventory,
    resolution: &Resolution,
) {
    let named: HashSet<&str> = plan
        .move_fallbacks
        .iter()
        .map(|fallback| fallback.relative.as_str())
        .collect();
    let new_files = plan
        .uploads
        .iter()
        .filter(|upload| {
            upload.reason == ChangeReason::MissingRemote
                && upload.expected_remote.is_none()
                && upload.local.size > 0
                && !named.contains(upload.local.relative.as_str())
        })
        .filter_map(|upload| {
            upload
                .local
                .content_md5
                .map(|digest| (upload.local.relative.clone(), upload.local.size, digest))
        })
        .collect::<Vec<_>>();
    if new_files.is_empty() {
        return;
    }
    let mut twins: HashMap<(u64, [u8; 16]), &str> = HashMap::new();
    for entry in remote.entries.values() {
        if entry.kind != EntryKind::File {
            continue;
        }
        let Some(digest) = entry.content_md5 else {
            continue;
        };
        if resolution.pairs.local_of(local, &entry.relative).is_some() {
            twins
                .entry((entry.size, *digest.as_bytes()))
                .or_insert(&entry.relative);
        }
    }
    let declined: HashMap<String, usize> = plan
        .moves_declined
        .iter()
        .enumerate()
        .map(|(index, decline)| (decline.relative.clone(), index))
        .collect();
    for (relative, size, digest) in new_files {
        let Some(twin) = twins.get(&(size, *digest.as_bytes())) else {
            continue;
        };
        let decline = MoveDecline {
            relative: relative.clone(),
            from_relative: Some((*twin).to_owned()),
            cause: MoveDeclineCause::LocalTwinPresent,
        };
        match declined.get(&relative) {
            Some(index) => plan.moves_declined[*index] = decline,
            None => plan.moves_declined.push(decline),
        }
    }
}

fn remote_subtree<'a>(
    entries: &'a std::collections::BTreeMap<String, RemoteEntry>,
    relative: &str,
) -> Vec<&'a RemoteEntry> {
    // Range queries on the ordered map: the entry itself, then its descendants, which sort
    // contiguously after `relative/`. Filtering every entry instead cost the whole inventory per
    // type-conflict candidate.
    let prefix = format!("{relative}/");
    entries
        .get(relative)
        .into_iter()
        .chain(
            entries
                .range::<str, _>((
                    std::ops::Bound::Included(prefix.as_str()),
                    std::ops::Bound::Unbounded,
                ))
                .take_while(|(candidate, _)| candidate.starts_with(&prefix))
                .map(|(_, entry)| entry),
        )
        .collect()
}

/// Whether the plan must leave `entry` as it is: never delete it, replace it, or rename what holds
/// it. The one predicate every deletion, replacement and rename decision asks.
///
/// A mount point or link, a DSM-managed entry, or one the rules exclude under either spelling of
/// its pair: its NAS spelling, or the local spelling a case-only rename or a Unicode normalisation
/// pair gives it. Asked of the NAS spelling alone, an exclude written the way the source now spells
/// a renamed folder (`photos/raw/`) did not cover the folder's NAS spelling (`Photos/raw/`), and
/// the run that renamed the folder first deleted its NAS-only content (D3-2). The rules answer as
/// they do for deletion ([`IgnoreRules::excludes_for_deletion`]), so no entry protected before the
/// rules were composed became deletable.
fn is_protected(entry: &RemoteEntry, rules: &IgnoreRules, pairs: &Correspondence) -> bool {
    if is_protected_as_spelled(entry, rules) {
        return true;
    }
    let local = pairs.local_relative(&entry.relative);
    local != entry.relative.as_str()
        && (is_dsm_managed(&local)
            || rules.excludes_for_deletion(&local, entry.kind == EntryKind::Directory))
}

/// [`is_protected`] by the NAS spelling alone: for the spelling resolution, which decides the
/// pairing and so cannot consult it. Every later decision asks [`is_protected`].
fn is_protected_as_spelled(entry: &RemoteEntry, rules: &IgnoreRules) -> bool {
    entry.mount_point_type.is_some()
        || is_dsm_managed(&entry.relative)
        || rules.excludes_for_deletion(&entry.relative, entry.kind == EntryKind::Directory)
}

/// Whether a comparison or a status row treats `entry` as excluded: [`is_protected`], with the
/// rules as both walks apply them ([`IgnoreRules::is_ignored`]).
///
/// Narrower than [`is_protected`] on purpose. An entry only the rules as typed exclude is walked,
/// compared and written as payload, and never deleted; comparing it as excluded while its local
/// partner is payload would upload into a path this side calls excluded, on every run.
fn is_excluded_from_comparison(
    entry: &RemoteEntry,
    rules: &IgnoreRules,
    pairs: &Correspondence,
) -> bool {
    let is_dir = entry.kind == EntryKind::Directory;
    if entry.mount_point_type.is_some()
        || is_dsm_managed(&entry.relative)
        || rules.is_ignored(&entry.relative, is_dir)
    {
        return true;
    }
    let local = pairs.local_relative(&entry.relative);
    local != entry.relative.as_str() && (is_dsm_managed(&local) || rules.is_ignored(&local, is_dir))
}

/// Whether a folder in `folders` holds `relative`, at any depth.
fn is_beneath_any(relative: &str, folders: &HashSet<&str>) -> bool {
    let mut current = relative;
    while let Some((parent, _)) = current.rsplit_once('/') {
        if folders.contains(parent) {
            return true;
        }
        current = parent;
    }
    false
}

fn local_mtime_seconds(local: &LocalEntry) -> i64 {
    local.mtime_ms.div_euclid(1000)
}

/// Whether a local modification time and a File Station one describe the same moment, given the
/// precision each side actually carries.
///
/// File Station reports whole seconds. The local side carries milliseconds, which an upload sends
/// as they are. Whether DSM floors or rounds them is unverified (audit U-1). So this asks whether the
/// remote second is what DSM would have stored for this local time under either convention:
///
/// * the local time has a non-zero sub-second part: it agrees with its floor (DSM truncates) or its
///   half-up rounding (DSM rounds) and with nothing else. `3.2 s` agrees with `3` only, `3.7 s` with
///   `3` or `4`;
/// * the local time is a whole second (no sub-second part, as on FAT, many SMB servers, or a time
///   that itself came back from File Station): floor and round coincide, so only that exact second
///   agrees. Whole-second against whole-second one second apart is a change.
///
/// Anything beyond that granularity counts as changed. A blanket +/-1 s tolerance was tried and
/// rejected: it made every same-size edit that moved the mtime by up to a second invisible in
/// `--compare metadata`.
///
/// The residual is inherent, not a choice: an edit that keeps the size and lands in the same second
/// (or the same rounding bucket) as the previous version is undetectable in `--compare metadata`,
/// because File Station cannot say anything finer. `--compare content` compares digests for every
/// same-size pair, whether or not this accepts their times, because
/// `select_comparison_remote_digests` selects every one of them.
///
/// Copy-candidate matching stays exact on purpose -- it authorises a server copy and a guarded
/// delete -- and remote-to-remote snapshot checks never use this.
///
/// The one definition every local-to-remote comparison uses -- the planner's re-upload decision,
/// the post-upload "did DSM keep the time" latch and the executor's destination checks -- so no
/// two of them can disagree about whether a file changed.
pub fn mtimes_agree(local_mtime_ms: i64, remote_mtime_seconds: i64) -> bool {
    let floored = local_mtime_ms.div_euclid(1000);
    let rounded = local_mtime_ms.saturating_add(500).div_euclid(1000);
    remote_mtime_seconds == floored || remote_mtime_seconds == rounded
}

fn deletion_snapshot(
    entry: &RemoteEntry,
    remote_entries: &BTreeMap<String, RemoteEntry>,
    compare: CompareMode,
) -> Result<RemoteSnapshot> {
    // An empty file has exactly one possible content, so the size guard the executor re-checks
    // before deleting already proves it. Requiring a digest on top meant one DSM hash task per empty
    // remote file, and a mirror run that failed outright if DSM declines to hash an empty file.
    let content_md5 = if compare.requires_deletion_digest()
        && entry.kind == EntryKind::File
        && entry.size > 0
    {
        let fingerprint = entry.content_md5.ok_or_else(|| {
            Error::Message(format!(
                "content-mode deletion requires a plan-time MD5/CRC32/SHA-256 fingerprint for {:?}",
                entry.remote_path
            ))
        })?;
        if !fingerprint.has_full_proof() {
            return Err(Error::Message(format!(
                "content-mode deletion requires a complete plan-time MD5/CRC32/SHA-256 fingerprint for {:?}",
                entry.remote_path
            )));
        }
        Some(fingerprint)
    } else {
        None
    };
    // A range query: descendants sort contiguously after `relative/`, so the first key at or after
    // the prefix answers the question. Scanning every key -- with a fresh `format!` per key -- made
    // a first mirror run with D remote-only directories cost D x N allocations.
    let has_descendants = entry.kind == EntryKind::Directory && {
        let prefix = format!("{}/", entry.relative);
        remote_entries
            .range::<str, _>((
                std::ops::Bound::Included(prefix.as_str()),
                std::ops::Bound::Unbounded,
            ))
            .next()
            .is_some_and(|(relative, _)| relative.starts_with(&prefix))
    };
    Ok(RemoteSnapshot {
        kind: entry.kind,
        size: entry.size,
        mtime_seconds: entry.mtime_seconds,
        content_md5,
        require_mtime: !has_descendants,
    })
}

fn relative_parent_and_name(relative: &str) -> (&str, &str) {
    relative.rsplit_once('/').unwrap_or(("", relative))
}

fn has_local_file_ancestor(relative: &str, local: &LocalInventory) -> bool {
    let mut current = relative;
    while let Some((parent, _)) = current.rsplit_once('/') {
        if local
            .entries
            .get(parent)
            .is_some_and(|entry| entry.kind == EntryKind::File)
        {
            return true;
        }
        current = parent;
    }
    false
}

fn add_ancestor_directories(relative: &str, output: &mut HashSet<String>) {
    let mut current = relative;
    while let Some((parent, _)) = current.rsplit_once('/') {
        output.insert(parent.to_owned());
        current = parent;
    }
}

fn sort_plan(plan: &mut SyncPlan) {
    plan.pre_deletes.sort_by(|left, right| {
        depth(&right.relative)
            .cmp(&depth(&left.relative))
            .then_with(|| left.relative.cmp(&right.relative))
    });
    plan.creates.sort_by(|left, right| {
        depth(&left.relative)
            .cmp(&depth(&right.relative))
            .then_with(|| left.relative.cmp(&right.relative))
    });
    plan.moves
        .sort_by(|left, right| left.to_relative.cmp(&right.to_relative));
    plan.move_fallbacks
        .sort_by(|left, right| left.relative.cmp(&right.relative));
    plan.move_sources_kept
        .sort_by(|left, right| left.relative.cmp(&right.relative));
    plan.moves_declined
        .sort_by(|left, right| left.relative.cmp(&right.relative));
    plan.copies
        .sort_by(|left, right| left.to_relative.cmp(&right.to_relative));
    plan.uploads
        .sort_by(|left, right| left.local.relative.cmp(&right.local.relative));
    plan.post_deletes.sort_by(|left, right| {
        depth(&right.relative)
            .cmp(&depth(&left.relative))
            .then_with(|| left.relative.cmp(&right.relative))
    });
}

// ---------------------------------------------------------------------------
// Scoped status query
//
// A live query, never an index. Nothing here is written to disk and nothing is cached between
// calls: the answer is rebuilt from the two inventories on every request, exactly as `build_plan`
// rebuilds content correspondence on every run. There is therefore nothing to go stale.
//
// Per-entry outcomes come from `compare_files`, the same function `build_plan` uses, so a status
// row can never disagree with what a sync would actually do.
// ---------------------------------------------------------------------------

/// Default rows per page when a caller does not choose.
pub const STATUS_PAGE_SIZE_DEFAULT: usize = 100;

/// Hard ceiling on rows per page.
///
/// Enforced in [`build_status_page`] rather than in an argument parser, so no caller on any
/// surface can obtain a larger page. The target hardware is armv7; a page is a per-request
/// allocation on a device that cannot absorb an unbounded one.
pub const STATUS_PAGE_SIZE_MAX: usize = 200;

/// Why an entry is excluded from synchronization.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExclusionCause {
    /// Matched an ignore rule or `--exclude` pattern.
    IgnoreRule,
    /// A DSM administrative directory, which is never payload.
    DsmManaged,
    /// A File Station mount point. Its contents belong to another filesystem.
    MountBoundary,
}

impl ExclusionCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::IgnoreRule => "ignore-rule",
            Self::DsmManaged => "dsm-managed",
            Self::MountBoundary => "mount-boundary",
        }
    }
}

/// The comparison outcome for one entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StatusState {
    /// Present on both sides and equal under the active compare mode.
    InSync,
    /// Present on both sides and scheduled for upload. Carries the planner's own reason.
    Differs(ChangeReason),
    /// Present locally, absent remotely.
    MissingRemote,
    /// Present remotely, absent locally. Removed only by a mirror run, or moved to a renamed
    /// local file's name when a sync proves it holds that file's content.
    RemoteOnly,
    /// Both sides exist but disagree about file versus directory.
    TypeConflict {
        local_kind: EntryKind,
        remote_kind: EntryKind,
    },
    /// Never synchronized, and why.
    Excluded(ExclusionCause),
    /// Present on one side, and the other side's walk stopped before it could say.
    ///
    /// Absence is what decides [`Self::RemoteOnly`] and [`Self::MissingRemote`], and a walk the scan
    /// budget truncated cannot tell an entry it never reached from one that does not exist. The two
    /// walks truncate at different points — the local one is a sorted depth-first recursion, the
    /// remote one a LIFO stack — so past the budget the two sets diverge structurally rather than
    /// agreeing on a prefix.
    ///
    /// Reported as its own state because the alternative was worse than silence: six identical
    /// in-sync pairs with the local side truncated to three produced three `remote-only` rows, and
    /// `RemoteOnly` documents itself as *"Present remotely, absent locally. Removed only by a mirror
    /// run"* — so the dashboard told the operator a mirror run would delete files that were present
    /// locally and identical, and counted all three as needing attention. Truncation makes
    /// `in_sync_files` a floor and `remote_only_entries` and `missing_remote_files` *over*counts,
    /// and one notice claiming every total was a lower bound was false for exactly the two it
    /// inflated.
    ///
    /// Not in [`StateKind::ATTENTION`]: nothing here needs a person to act, and putting it there
    /// would keep inflating the attention count this exists to stop inflating.
    NotCompared,
}

impl StatusState {
    pub fn kind(self) -> StateKind {
        match self {
            Self::InSync => StateKind::InSync,
            Self::Differs(_) => StateKind::Differs,
            Self::MissingRemote => StateKind::MissingRemote,
            Self::RemoteOnly => StateKind::RemoteOnly,
            Self::TypeConflict { .. } => StateKind::TypeConflict,
            Self::Excluded(_) => StateKind::Excluded,
            Self::NotCompared => StateKind::NotCompared,
        }
    }

    /// The planner's reason, when one applies.
    pub fn reason(self) -> Option<ChangeReason> {
        match self {
            Self::Differs(reason) => Some(reason),
            Self::MissingRemote => Some(ChangeReason::MissingRemote),
            _ => None,
        }
    }
}

/// The filterable name of a [`StatusState`], without its payload.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum StateKind {
    TypeConflict,
    MissingRemote,
    Differs,
    RemoteOnly,
    InSync,
    Excluded,
    /// One side's walk was truncated by the scan budget before it could say.
    NotCompared,
}

impl StateKind {
    /// The states that need a person's attention, newest concern first.
    ///
    /// This is the canonical set behind the `attention` filter. It is defined once, here, so that
    /// a caller selecting the default view cannot hand-roll a set that drifts from this one.
    ///
    /// `TypeConflict` is included even though it is not a difference: it is the one state that
    /// makes a sync *fail* rather than proceed, so a view that hid it would hide the thing most
    /// likely to be blocking the user.
    pub const ATTENTION: &'static [Self] = &[
        Self::TypeConflict,
        Self::MissingRemote,
        Self::Differs,
        Self::RemoteOnly,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TypeConflict => "type-conflict",
            Self::MissingRemote => "missing-remote",
            Self::Differs => "differs",
            Self::RemoteOnly => "remote-only",
            Self::InSync => "in-sync",
            Self::Excluded => "excluded",
            Self::NotCompared => "not-compared",
        }
    }

    pub fn needs_attention(self) -> bool {
        Self::ATTENTION.contains(&self)
    }
}

/// Which states a listing returns.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StateFilter {
    /// Every state.
    All,
    /// Only the named states. [`StateKind::ATTENTION`] is the set behind the default UI view.
    Only(Vec<StateKind>),
}

impl Default for StateFilter {
    /// Items needing attention, which is the view a caller wants unless it says otherwise.
    ///
    /// The command line opts into [`Self::All`] explicitly instead: an exhaustive listing is the
    /// better default for a shell, where the caller sees the whole answer at once.
    fn default() -> Self {
        Self::attention()
    }
}

impl StateFilter {
    /// The set a caller showing "only items needing attention" should ask for.
    pub fn attention() -> Self {
        Self::Only(StateKind::ATTENTION.to_vec())
    }

    fn admits(&self, kind: StateKind) -> bool {
        match self {
            Self::All => true,
            Self::Only(kinds) => kinds.contains(&kind),
        }
    }
}

/// One side's metadata for a compared entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SideInfo {
    pub size: u64,
    pub mtime_seconds: i64,
}

/// One row of a status listing.
///
/// Deliberately small: a caller renders a full page of these without a follow-up request per row.
/// Whether an entry would transfer, and how many bytes, is derivable from `state` and `local`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatusEntry {
    /// Source-relative path. The stable identity a caller passes back to scope an action.
    pub relative: String,
    /// Full File Station path, so a caller never has to join paths itself.
    pub remote_path: String,
    pub kind: EntryKind,
    pub state: StatusState,
    pub local: Option<SideInfo>,
    pub remote: Option<SideInfo>,
}

/// Whole-scope totals.
///
/// These describe the entire scope, not the returned page, and filters never narrow them. That is
/// what lets a caller showing 200 attention rows still say how many files are in sync behind them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StatusStats {
    /// The comparison the answer was actually produced with.
    ///
    /// Echoed so a caller can label how strict its own answer is. A view that deliberately asks
    /// for a cheap comparison over a broad scope is being economical; one that cannot tell which
    /// comparison it received is guessing.
    pub compare: CompareMode,
    pub in_sync_files: usize,
    pub differing_files: usize,
    pub missing_remote_files: usize,
    pub remote_only_entries: usize,
    pub type_conflicts: usize,
    pub excluded_entries: usize,
    /// Entries neither walk could compare, because the scan budget truncated the other side.
    ///
    /// Non-zero only when `complete` is false. While it is non-zero, `in_sync_files`,
    /// `differing_files` and `type_conflicts` are floors and `remote_only_entries` and
    /// `missing_remote_files` are unusable rather than merely low: presence alone cannot decide
    /// either of them.
    pub not_compared_entries: usize,
    pub directories: usize,
    pub in_sync_bytes: u64,
    /// Bytes that would transfer, accumulated exactly as `SyncPlan::upload_bytes` is.
    pub transfer_bytes: u64,
    pub total_entries: usize,
    /// Entries in [`StateKind::ATTENTION`]; the row count of the default view.
    pub attention_entries: usize,
    /// False when a scan budget stopped the walk, making every count a lower bound.
    pub complete: bool,
}

impl StatusStats {
    /// Zeroed totals for `compare`.
    ///
    /// Public so a consumer that persists or renders these can construct the same shape the engine
    /// produces, rather than inventing a parallel one whose fields could drift from these.
    pub fn empty(compare: CompareMode) -> Self {
        Self::new(compare)
    }

    fn new(compare: CompareMode) -> Self {
        Self {
            compare,
            in_sync_files: 0,
            differing_files: 0,
            missing_remote_files: 0,
            remote_only_entries: 0,
            type_conflicts: 0,
            excluded_entries: 0,
            not_compared_entries: 0,
            directories: 0,
            in_sync_bytes: 0,
            transfer_bytes: 0,
            total_entries: 0,
            attention_entries: 0,
            complete: true,
        }
    }
}

/// A position in a listing. Not a snapshot, and not stored anywhere.
///
/// Resuming re-derives the answer from live state, so a cursor naming a path that has since been
/// deleted still resumes correctly: the comparison is ordering, not lookup.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatusCursor(String);

impl StatusCursor {
    pub fn new(relative: impl Into<String>) -> Self {
        Self(relative.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A bounded page plus the totals for the whole scope.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatusPage {
    pub scope: String,
    pub entries: Vec<StatusEntry>,
    /// The limit actually applied, after clamping to [`STATUS_PAGE_SIZE_MAX`].
    pub limit: usize,
    pub next_cursor: Option<StatusCursor>,
    pub truncated: bool,
    pub stats: StatusStats,
}

/// Inputs to one status listing.
#[derive(Clone, Debug)]
pub struct StatusQuery<'a> {
    pub scope: &'a Scope,
    pub compare: CompareMode,
    /// Case-insensitive substring matched against the final path component.
    pub filter: Option<&'a str>,
    pub states: StateFilter,
    pub include_excluded: bool,
    pub limit: usize,
    pub cursor: Option<&'a StatusCursor>,
    /// Whether the local walk saw the whole scope, or stopped at the scan budget.
    ///
    /// When it did not, absence on the local side proves nothing, so an entry present only remotely
    /// is [`StatusState::NotCompared`] rather than [`StatusState::RemoteOnly`].
    pub local_complete: bool,
    /// The same, for the remote walk and [`StatusState::MissingRemote`].
    pub remote_complete: bool,
}

/// Answer a scoped status query from live inventories.
///
/// `excluded` carries paths the scoped scan pruned; it is empty unless the caller asked for them.
/// Ordering is lexicographic over the merged local/remote key set, which makes the cursor a plain
/// path and paging stateless.
pub fn build_status_page(
    root: &RemoteRoot,
    local: &LocalInventory,
    remote: &RemoteInventory,
    excluded: &BTreeSet<String>,
    rules: &IgnoreRules,
    query: &StatusQuery<'_>,
) -> Result<StatusPage> {
    let limit = query.limit.clamp(1, STATUS_PAGE_SIZE_MAX);

    // Rows are keyed by the local spelling. A remote entry that is the same name under another
    // Unicode normalisation is that row's remote side, exactly as `build_plan` pairs it, rather
    // than a second row claiming the file is missing on one side and extra on the other.
    let pairs = Correspondence::build(local, remote);
    let mut keys: BTreeSet<&str> = BTreeSet::new();
    for relative in local.entries.keys() {
        if query.scope.matches(relative) {
            keys.insert(relative.as_str());
        }
    }
    for relative in remote.entries.keys() {
        if query.scope.matches(relative) && !pairs.is_paired_remote(relative) {
            keys.insert(relative.as_str());
        }
    }
    if query.include_excluded {
        for relative in excluded {
            if query.scope.matches(relative) {
                keys.insert(relative.as_str());
            }
        }
    }

    let mut stats = StatusStats::new(query.compare);
    let mut entries = Vec::new();
    let mut next_cursor = None;
    let after = query.cursor.map(StatusCursor::as_str);

    // NAS mount points and links. What the source holds beneath one is never compared or written
    // (`resolve` shields it in a plan), so a status row must not call it missing on the NAS and
    // offer to upload it there (L-1).
    let mounts: HashSet<&str> = remote
        .entries
        .values()
        .filter(|entry| entry.mount_point_type.is_some())
        .map(|entry| entry.relative.as_str())
        .collect();
    for relative in keys {
        let local_entry = local.entries.get(relative);
        let remote_entry = match local_entry {
            Some(_) => pairs.remote_of(remote, relative),
            None => remote.entries.get(relative),
        };
        let beneath_mount =
            !mounts.is_empty() && is_beneath_any(&pairs.remote_relative(relative), &mounts);
        let entry = classify(
            root,
            local_entry,
            remote_entry,
            excluded,
            rules,
            &pairs,
            beneath_mount,
            query,
            relative,
        )?;
        accumulate(&mut stats, &entry);

        if !query.states.admits(entry.state.kind()) || !matches_filter(relative, query.filter) {
            continue;
        }
        if after.is_some_and(|cursor| relative <= cursor) {
            continue;
        }
        if entries.len() == limit {
            // The page is full, but the walk continues so the stats still describe the whole
            // scope. The first row that does not fit fixes the cursor for the next page.
            if next_cursor.is_none() {
                next_cursor = entries
                    .last()
                    .map(|last: &StatusEntry| StatusCursor::new(last.relative.clone()));
            }
            continue;
        }
        entries.push(entry);
    }

    Ok(StatusPage {
        scope: query.scope.label().into_owned(),
        entries,
        limit,
        truncated: next_cursor.is_some(),
        next_cursor,
        stats,
    })
}

/// Length of a resync ticket, in hex characters.
const RESYNC_TICKET_LENGTH: usize = 16;

/// Where a forced re-upload would write, as the ticket describes it.
///
/// Both halves are part of the confirmation because both decide which bytes are destroyed. A
/// ticket that covered only the local overwrite set would be replayable against any destination
/// reachable with the same source, which is the one thing a confirmation exists to prevent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResyncTarget<'a> {
    /// The destination root, as the remote path it maps to.
    pub remote_root: &'a str,
    /// The DSM endpoint the root lives on, normalized as the client received it.
    pub endpoint: &'a str,
}

/// Derive the ticket that identifies exactly what a forced re-upload would overwrite.
///
/// A confirmation has to prove the caller saw *this* set of files on *this* destination, not
/// merely that the command was run twice. The ticket is a digest over the endpoint, the remote
/// root, the scope, the comparison, the sorted list of paths that would be overwritten, and the
/// byte total — so any change to what is about to happen produces a different ticket and the
/// confirmation is refused.
///
/// The endpoint and the root are what made version 2 of the encoding. Under version 1 the upload
/// set was a function of local state alone (in `Force` mode every in-scope file is scheduled
/// without consulting the destination), so two profiles pointing one source at two different
/// destinations — or at two different NAS units — produced byte-identical tickets, and a ticket
/// printed for one confirmed an overwrite of the other.
///
/// Each upload's **content digest** is what makes version 3, and it closes the scenario the other two
/// left open: the same destination, the same path, the same length, different bytes. The operator is
/// shown "overwrite `summary.pdf`, 1,024,000 bytes" and given a ticket; before confirming, the file
/// is replaced by a regenerated report, a restored older revision, or the wrong file dropped in by a
/// colleague, at the same length. The ticket still matched, and `resync` — the one command that
/// destroys remote revisions unconditionally — overwrote the remote copy with content nobody
/// reviewed. Both `RESYNC_LONG_ABOUT` and `--confirm`'s help say a ticket stops matching "if either
/// side has changed since", which was true of every property except the bytes. The digest is already
/// in hand at ticket time: `promote_upload_fingerprints` runs before the plan guard, and in `Force`
/// mode it is what computes the digest at all.
///
/// The domain tag is part of the hashed string, so a version 1 or 2 ticket simply fails to match and
/// is reported stale with the refreshed plan and its new ticket.
///
/// Deliberately carries no clock. Nothing here is stored, so there is no expiry to enforce and no
/// business inventing one: a ticket stops being valid when what it describes changes, and stays
/// valid indefinitely when it does not.
pub fn resync_ticket(
    target: ResyncTarget<'_>,
    scope: &Scope,
    compare: CompareMode,
    plan: &SyncPlan,
) -> String {
    let mut canonical = String::from("sdsync.resync-ticket.v3\n");
    canonical.push_str(target.endpoint);
    canonical.push('\n');
    canonical.push_str(target.remote_root);
    canonical.push('\n');
    canonical.push_str(&scope.label());
    canonical.push('\n');
    canonical.push_str(match compare {
        CompareMode::Content => "content",
        CompareMode::Metadata => "metadata",
        CompareMode::SizeOnly => "size-only",
        CompareMode::Force => "force",
    });
    canonical.push('\n');
    canonical.push_str(&plan.upload_bytes.to_string());
    canonical.push('\n');
    // `sort_plan` already orders uploads by relative path, so the encoding is stable across runs
    // that would do the same work.
    for action in &plan.uploads {
        canonical.push_str(&action.local.relative);
        canonical.push('\0');
        canonical.push_str(&action.local.size.to_string());
        canonical.push('\0');
        // The SHA-256 of the bytes that would be written, when one is in hand. A digest-less upload
        // encodes as "none", which is a *different* string from any digest rather than an absence
        // that could be forged into one -- and on the `resync` path it cannot occur, because the
        // promotion that computes it runs before the guard that calls this.
        canonical.push_str(
            &action
                .local
                .content_md5
                .and_then(|digest| digest.sha256_hex())
                .unwrap_or_else(|| "none".to_owned()),
        );
        canonical.push('\n');
    }

    let mut ticket = ContentMd5::from_content(canonical.as_bytes())
        .sha256_hex()
        .expect("a freshly computed fingerprint carries its SHA-256");
    ticket.truncate(RESYNC_TICKET_LENGTH);
    ticket
}

fn matches_filter(relative: &str, filter: Option<&str>) -> bool {
    let Some(filter) = filter.map(str::trim).filter(|value| !value.is_empty()) else {
        return true;
    };
    let (_, name) = relative_parent_and_name(relative);
    name.to_lowercase().contains(&filter.to_lowercase())
}

fn accumulate(stats: &mut StatusStats, entry: &StatusEntry) {
    stats.total_entries += 1;
    if entry.state.kind().needs_attention() {
        stats.attention_entries += 1;
    }
    if entry.kind == EntryKind::Directory && !matches!(entry.state, StatusState::Excluded(_)) {
        stats.directories += 1;
    }
    let size = entry.local.map_or(0, |side| side.size);
    match entry.state {
        StatusState::InSync => {
            if entry.kind == EntryKind::File {
                stats.in_sync_files += 1;
                stats.in_sync_bytes = stats.in_sync_bytes.saturating_add(size);
            }
        }
        StatusState::Differs(_) => {
            stats.differing_files += 1;
            stats.transfer_bytes = stats.transfer_bytes.saturating_add(size);
        }
        StatusState::MissingRemote => {
            if entry.kind == EntryKind::File {
                stats.missing_remote_files += 1;
                stats.transfer_bytes = stats.transfer_bytes.saturating_add(size);
            }
        }
        StatusState::RemoteOnly => stats.remote_only_entries += 1,
        StatusState::TypeConflict { .. } => {
            stats.type_conflicts += 1;
            stats.transfer_bytes = stats.transfer_bytes.saturating_add(size);
        }
        StatusState::Excluded(_) => stats.excluded_entries += 1,
        StatusState::NotCompared => stats.not_compared_entries += 1,
    }
}

#[allow(clippy::too_many_arguments)]
fn classify(
    root: &RemoteRoot,
    local_entry: Option<&LocalEntry>,
    remote_entry: Option<&RemoteEntry>,
    excluded: &BTreeSet<String>,
    rules: &IgnoreRules,
    pairs: &Correspondence,
    beneath_mount: bool,
    query: &StatusQuery<'_>,
    relative: &str,
) -> Result<StatusEntry> {
    let compare = query.compare;

    let kind = local_entry
        .map(|entry| entry.kind)
        .or_else(|| remote_entry.map(|entry| entry.kind))
        .unwrap_or(EntryKind::Directory);

    let remote_path = match remote_entry {
        Some(entry) => entry.remote_path.clone(),
        None => root.join(relative)?,
    };

    let state = if beneath_mount {
        StatusState::Excluded(ExclusionCause::MountBoundary)
    } else if let Some(entry) =
        remote_entry.filter(|entry| is_excluded_from_comparison(entry, rules, pairs))
    {
        StatusState::Excluded(if entry.mount_point_type.is_some() {
            ExclusionCause::MountBoundary
        } else if is_dsm_managed(&entry.relative) {
            ExclusionCause::DsmManaged
        } else {
            ExclusionCause::IgnoreRule
        })
    } else if local_entry.is_none() && remote_entry.is_none() && excluded.contains(relative) {
        StatusState::Excluded(if is_dsm_managed(relative) {
            ExclusionCause::DsmManaged
        } else {
            ExclusionCause::IgnoreRule
        })
    } else {
        match (local_entry, remote_entry) {
            (Some(local_entry), Some(remote_entry)) => {
                match (local_entry.kind, remote_entry.kind) {
                    (EntryKind::Directory, EntryKind::Directory) => StatusState::InSync,
                    (EntryKind::File, EntryKind::File) => {
                        match compare_files(local_entry, remote_entry, compare) {
                            None => StatusState::InSync,
                            Some(reason) => StatusState::Differs(reason),
                        }
                    }
                    (local_kind, remote_kind) => StatusState::TypeConflict {
                        local_kind,
                        remote_kind,
                    },
                }
            }
            // Absence is only evidence when the walk that would have found it finished. A budget
            // that stopped the remote walk cannot distinguish "not on the NAS" from "not reached".
            (Some(_), None) if !query.remote_complete => StatusState::NotCompared,
            (None, Some(_)) if !query.local_complete => StatusState::NotCompared,
            (Some(_), None) => StatusState::MissingRemote,
            (None, Some(_)) => StatusState::RemoteOnly,
            (None, None) => StatusState::Excluded(ExclusionCause::IgnoreRule),
        }
    };

    Ok(StatusEntry {
        relative: relative.to_owned(),
        remote_path,
        kind,
        state,
        local: local_entry.map(|entry| SideInfo {
            size: entry.size,
            mtime_seconds: local_mtime_seconds(entry),
        }),
        remote: remote_entry.map(|entry| SideInfo {
            size: entry.size,
            mtime_seconds: entry.mtime_seconds,
        }),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    /// A file size a server-side copy is planned for.
    const COPY: u64 = SERVER_COPY_MIN_BYTES;

    fn local(entries: &[(&str, EntryKind, u64, i64)]) -> LocalInventory {
        LocalInventory {
            root: PathBuf::from("/source"),
            entries: entries
                .iter()
                .map(|(relative, kind, size, mtime_ms)| {
                    (
                        (*relative).to_owned(),
                        LocalEntry {
                            relative: (*relative).to_owned(),
                            full_path: PathBuf::from(relative),
                            kind: *kind,
                            size: *size,
                            mtime_ms: *mtime_ms,
                            identity: Default::default(),
                            times: Default::default(),
                            content_md5: None,
                        },
                    )
                })
                .collect(),
            skipped: Vec::new(),
        }
    }

    fn remote(entries: &[(&str, EntryKind, u64, i64)]) -> RemoteInventory {
        RemoteInventory {
            root_exists: true,
            entries: entries
                .iter()
                .map(|(relative, kind, size, mtime_seconds)| {
                    (
                        (*relative).to_owned(),
                        RemoteEntry {
                            relative: (*relative).to_owned(),
                            remote_path: format!("/share/root/{relative}"),
                            kind: *kind,
                            size: *size,
                            mtime_seconds: *mtime_seconds,
                            ctime_seconds: None,
                            crtime_seconds: None,
                            digest_nas_time: None,
                            mount_point_type: None,
                            content_md5: None,
                        },
                    )
                })
                .collect::<BTreeMap<_, _>>(),
        }
    }

    fn rules(patterns: &[&str]) -> IgnoreRules {
        let root = std::env::temp_dir().join(format!("sdsync-plan-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        IgnoreRules::build(
            &root,
            &patterns
                .iter()
                .map(|value| (*value).to_owned())
                .collect::<Vec<_>>(),
        )
        .unwrap()
    }

    fn options(delete: bool) -> PlanOptions {
        PlanOptions {
            delete,
            allow_empty_source: false,
            max_delete: 100,
            compare: CompareMode::Metadata,
            server_copy: false,
            server_rename: false,
            rename_evidence: Default::default(),
            scope: Scope::root(),
        }
    }

    fn digest(value: u8) -> ContentMd5 {
        ContentMd5::from_digests([value; 16], u32::from(value), [value; 32])
    }

    fn content_options(delete: bool, server_copy: bool) -> PlanOptions {
        PlanOptions {
            compare: CompareMode::Content,
            server_copy,
            server_rename: false,
            rename_evidence: Default::default(),
            scope: Scope::root(),
            ..options(delete)
        }
    }

    /// The same options on a DSM that offers Rename, as every DSM 7 does: renames and moves are
    /// carried on the NAS.
    fn with_rename(options: PlanOptions) -> PlanOptions {
        PlanOptions {
            server_rename: true,
            rename_evidence: Default::default(),
            ..options
        }
    }

    /// What deposit recovery kept but could not prove whole is uploaded over even when the
    /// comparison calls it unchanged; a path the plan already writes is not scheduled twice.
    #[test]
    fn a_file_recovery_could_not_prove_is_uploaded_over_whatever_the_comparison_said() {
        let local = local(&[
            ("copied.bin", EntryKind::File, 4, 3_500),
            ("changed.txt", EntryKind::File, 4, 5_000),
            ("gone.txt", EntryKind::File, 4, 3_500),
        ]);
        let remote = remote(&[
            ("copied.bin", EntryKind::File, 4, 3),
            ("changed.txt", EntryKind::File, 4, 4),
        ]);
        let root = RemoteRoot::parse("/share/root").unwrap();
        let mut plan = build_plan(&root, &local, &remote, &rules(&[]), &options(false)).unwrap();
        assert_eq!(plan.unchanged_files, 1, "the comparison adopted copied.bin");
        let suspect = BTreeSet::from([
            "copied.bin".to_owned(),
            "changed.txt".to_owned(),
            "absent.bin".to_owned(),
        ]);

        let forced = force_uploads(&root, &mut plan, &local, &remote, &suspect).unwrap();

        assert_eq!(forced, 1);
        assert_eq!(plan.unchanged_files, 0);
        let copied = plan
            .uploads
            .iter()
            .find(|action| action.local.relative == "copied.bin")
            .expect("forced");
        assert_eq!(copied.reason, ChangeReason::Forced);
        assert_eq!(copied.expected_remote.as_ref().map(|s| s.size), Some(4));
        assert_eq!(
            plan.uploads
                .iter()
                .filter(|action| action.local.relative == "changed.txt")
                .count(),
            1
        );
    }

    #[test]
    fn plans_create_upload_change_and_unchanged() {
        let local = local(&[
            ("empty", EntryKind::Directory, 0, 0),
            ("new.txt", EntryKind::File, 3, 2_000),
            ("same.txt", EntryKind::File, 4, 3_500),
            ("changed.txt", EntryKind::File, 4, 5_000),
        ]);
        let remote = remote(&[
            ("same.txt", EntryKind::File, 4, 3),
            ("changed.txt", EntryKind::File, 4, 4),
            ("extra.txt", EntryKind::File, 1, 1),
        ]);
        let plan = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &local,
            &remote,
            &rules(&[]),
            &options(false),
        )
        .unwrap();
        assert_eq!(plan.creates.len(), 1);
        assert_eq!(plan.uploads.len(), 2);
        assert_eq!(plan.unchanged_files, 1);
        assert!(plan.post_deletes.is_empty());
        assert_eq!(plan.creates[0].reason, ChangeReason::MissingRemote);
        assert_eq!(
            plan.uploads
                .iter()
                .map(|action| (action.local.relative.as_str(), action.reason))
                .collect::<Vec<_>>(),
            [
                ("changed.txt", ChangeReason::MtimeDiffers),
                ("new.txt", ChangeReason::MissingRemote),
            ]
        );
    }

    #[test]
    fn change_reasons_name_only_the_comparison_each_mode_performs() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let grown = local(&[("payload.bin", EntryKind::File, 5, 1_000)]);
        let touched = local(&[("payload.bin", EntryKind::File, 4, 9_000)]);
        let remote_entry = remote(&[("payload.bin", EntryKind::File, 4, 1)]);

        for mode in [
            options(false),
            PlanOptions {
                compare: CompareMode::SizeOnly,
                ..options(false)
            },
            content_options(false, false),
        ] {
            let plan = build_plan(&root, &grown, &remote_entry, &rules(&[]), &mode).unwrap();
            assert_eq!(
                plan.uploads[0].reason,
                ChangeReason::SizeDiffers,
                "a size difference outranks every other comparison in {:?} mode",
                mode.compare
            );
        }

        // Size-only never inspects a timestamp, so an mtime change is not a change at all.
        let size_only = PlanOptions {
            compare: CompareMode::SizeOnly,
            ..options(false)
        };
        let unchanged =
            build_plan(&root, &touched, &remote_entry, &rules(&[]), &size_only).unwrap();
        assert!(unchanged.uploads.is_empty());
        assert_eq!(unchanged.unchanged_files, 1);

        let metadata =
            build_plan(&root, &touched, &remote_entry, &rules(&[]), &options(false)).unwrap();
        assert_eq!(metadata.uploads[0].reason, ChangeReason::MtimeDiffers);
    }

    #[test]
    fn content_mode_names_the_missing_digest_instead_of_a_comparison_it_never_made() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        // Metadata identical, so only a digest pair could decide equality.
        let matched_remote = || remote(&[("payload.bin", EntryKind::File, 4, 1)]);
        let plan_for = |local: &LocalInventory, remote: &RemoteInventory| {
            build_plan(
                &root,
                local,
                remote,
                &rules(&[]),
                &content_options(false, false),
            )
            .unwrap()
        };

        // Remote digests are fetched only for equal size and mtime, so a same-size mtime change
        // has no digest pair to compare and must not be reported as a content difference.
        let mut moved = local(&[("payload.bin", EntryKind::File, 4, 9_000)]);
        moved.entries.get_mut("payload.bin").unwrap().content_md5 = Some(digest(1));
        assert_eq!(
            plan_for(&moved, &matched_remote()).uploads[0].reason,
            ChangeReason::MtimeDiffers
        );

        // A local file left unhashed - hashing skipped or cancelled - was never compared, so the
        // conservative upload must say the local fingerprint was missing, not that the hashes disagreed.
        let unhashed = local(&[("payload.bin", EntryKind::File, 4, 1_000)]);
        let mut hashed_remote = matched_remote();
        hashed_remote
            .entries
            .get_mut("payload.bin")
            .unwrap()
            .content_md5 = Some(digest(1));
        assert_eq!(
            plan_for(&unhashed, &hashed_remote).uploads[0].reason,
            ChangeReason::LocalDigestUnavailable
        );

        // Neither side hashed: the local digest is the precondition for the remote lookup, so it
        // is the side named.
        assert_eq!(
            plan_for(&unhashed, &matched_remote()).uploads[0].reason,
            ChangeReason::LocalDigestUnavailable
        );

        // The mirror image: the local file was hashed but the remote entry carries no fingerprint,
        // as happens when digest selection skipped it - a protected path, say.
        let mut hashed = local(&[("payload.bin", EntryKind::File, 4, 1_000)]);
        hashed.entries.get_mut("payload.bin").unwrap().content_md5 = Some(digest(1));
        assert_eq!(
            plan_for(&hashed, &matched_remote()).uploads[0].reason,
            ChangeReason::RemoteDigestUnavailable
        );

        // The regression guard that matters: two present, differing digests are still a genuine
        // content difference.
        let mut differing_remote = matched_remote();
        differing_remote
            .entries
            .get_mut("payload.bin")
            .unwrap()
            .content_md5 = Some(digest(2));
        assert_eq!(
            plan_for(&hashed, &differing_remote).uploads[0].reason,
            ChangeReason::ContentDiffers
        );

        // Two present, equal digests remain no change at all.
        let unchanged = plan_for(&hashed, &hashed_remote);
        assert!(unchanged.uploads.is_empty());
        assert_eq!(unchanged.unchanged_files, 1);
    }

    #[test]
    fn unverified_content_details_report_the_missing_digest_not_a_mismatch() {
        assert_eq!(
            ChangeReason::LocalDigestUnavailable.detail(),
            "size and time equal, no local MD5 content digest, uploading unverified"
        );
        assert_eq!(
            ChangeReason::RemoteDigestUnavailable.detail(),
            "size and time equal, no MD5 content digest from the NAS, uploading unverified"
        );
        assert_eq!(
            ChangeReason::ContentDiffers.detail(),
            "size equal, MD5 content digests differ"
        );
    }

    #[test]
    fn content_mode_requires_crc32_and_sha256_even_when_md5_and_crc32_match() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let mut local = local(&[("payload.bin", EntryKind::File, 4, 1_000)]);
        let mut remote = remote(&[("payload.bin", EntryKind::File, 4, 1)]);
        let shared_md5 = [0x55; 16];
        let shared_crc32 = 0xaabb_ccdd;
        local.entries.get_mut("payload.bin").unwrap().content_md5 = Some(ContentMd5::from_digests(
            shared_md5,
            shared_crc32,
            [0x11; 32],
        ));
        remote.entries.get_mut("payload.bin").unwrap().content_md5 = Some(
            ContentMd5::from_digests(shared_md5, shared_crc32, [0x22; 32]),
        );

        let plan = build_plan(
            &root,
            &local,
            &remote,
            &rules(&[]),
            &content_options(false, false),
        )
        .unwrap();
        assert_eq!(plan.uploads.len(), 1);
        assert_eq!(plan.uploads[0].reason, ChangeReason::ContentDiffers);
    }

    /// An MD5-only fingerprint on one side establishes equality, deliberately.
    ///
    /// This test asserted the opposite until content mode stopped downloading. A fingerprint
    /// without CRC32 and SHA-256 could not establish equality, which was the right rule while
    /// every remote digest came from reading the whole file back. Remote comparison digests now
    /// come from File Station's server-side MD5 — the only digest it will compute without
    /// transferring the file — so an MD5-only remote value is the *normal* case, and continuing to
    /// treat it as "cannot tell" would re-upload the entire tree on every scheduled run.
    ///
    /// The weakening is scoped to comparison, which only ever decides whether to upload. Digests
    /// that authorise a deletion or a server-side copy still require full strength; see
    /// `select_strong_remote_digests`.
    ///
    /// What must not change, and is the second half of this test: a difference is still a
    /// difference. An MD5 disagreement is reported as differing content whichever side is the
    /// MD5-only one.
    #[test]
    fn content_mode_accepts_an_md5_only_match_and_still_reports_an_md5_difference() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let legacy = ContentMd5::from_bytes([0x33; 16]);
        let complete = ContentMd5::from_digests([0x33; 16], 0x1122_3344, [0x44; 32]);
        let other_legacy = ContentMd5::from_bytes([0x99; 16]);
        let other_complete = ContentMd5::from_digests([0x99; 16], 0x5566_7788, [0xaa; 32]);
        let plan_for = |local_digest, remote_digest| {
            let mut local = local(&[("payload.bin", EntryKind::File, 4, 1_000)]);
            let mut remote = remote(&[("payload.bin", EntryKind::File, 4, 1)]);
            local.entries.get_mut("payload.bin").unwrap().content_md5 = Some(local_digest);
            remote.entries.get_mut("payload.bin").unwrap().content_md5 = Some(remote_digest);
            build_plan(
                &root,
                &local,
                &remote,
                &rules(&[]),
                &content_options(false, false),
            )
            .unwrap()
        };

        assert!(
            plan_for(complete, legacy).uploads.is_empty(),
            "a server-side MD5 agreeing with a complete local fingerprint means in sync"
        );
        assert!(
            plan_for(legacy, complete).uploads.is_empty(),
            "the same holds whichever side carries the strong digests"
        );

        assert_eq!(
            plan_for(complete, other_legacy).uploads[0].reason,
            ChangeReason::ContentDiffers
        );
        assert_eq!(
            plan_for(legacy, other_complete).uploads[0].reason,
            ChangeReason::ContentDiffers
        );
    }

    /// A digest that is absent entirely is still reported as absent, on the side that lacks it.
    ///
    /// Distinct from the MD5-only case above: "compared by MD5 alone" is an answer, while "no
    /// digest at all" is not one, and the two must not collapse into each other now that one of
    /// them has become the normal path. These reasons are part of the rendered output, so the
    /// distinction is visible to callers and not merely internal.
    #[test]
    fn content_mode_still_names_the_side_whose_digest_is_missing_entirely() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let complete = ContentMd5::from_digests([0x33; 16], 0x1122_3344, [0x44; 32]);
        let plan_for = |local_digest, remote_digest| {
            let mut local = local(&[("payload.bin", EntryKind::File, 4, 1_000)]);
            let mut remote = remote(&[("payload.bin", EntryKind::File, 4, 1)]);
            local.entries.get_mut("payload.bin").unwrap().content_md5 = local_digest;
            remote.entries.get_mut("payload.bin").unwrap().content_md5 = remote_digest;
            build_plan(
                &root,
                &local,
                &remote,
                &rules(&[]),
                &content_options(false, false),
            )
            .unwrap()
        };

        assert_eq!(
            plan_for(None, Some(complete)).uploads[0].reason,
            ChangeReason::LocalDigestUnavailable
        );
        assert_eq!(
            plan_for(Some(complete), None).uploads[0].reason,
            ChangeReason::RemoteDigestUnavailable
        );
    }

    #[test]
    fn type_replacement_is_reported_in_both_directions() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let file_over_directory = build_plan(
            &root,
            &local(&[("node", EntryKind::File, 1, 1_000)]),
            &remote(&[("node", EntryKind::Directory, 0, 0)]),
            &rules(&[]),
            &options(true),
        )
        .unwrap();
        assert_eq!(
            file_over_directory.uploads[0].reason,
            ChangeReason::TypeReplaced
        );

        // A source holding at least one file keeps the empty-source deletion guard out of the way.
        let directory_over_file = build_plan(
            &root,
            &local(&[
                ("keep.txt", EntryKind::File, 1, 1_000),
                ("node", EntryKind::Directory, 0, 0),
            ]),
            &remote(&[
                ("keep.txt", EntryKind::File, 1, 1),
                ("node", EntryKind::File, 1, 1),
            ]),
            &rules(&[]),
            &options(true),
        )
        .unwrap();
        assert_eq!(
            directory_over_file.creates[0].reason,
            ChangeReason::TypeReplaced
        );
    }

    #[test]
    fn every_change_reason_has_a_distinct_tag_and_explanation() {
        let reasons = [
            ChangeReason::MissingRemote,
            ChangeReason::SizeDiffers,
            ChangeReason::MtimeDiffers,
            ChangeReason::ContentDiffers,
            ChangeReason::LocalDigestUnavailable,
            ChangeReason::RemoteDigestUnavailable,
            ChangeReason::TypeReplaced,
        ];
        assert_eq!(
            reasons.map(ChangeReason::as_str),
            [
                "missing-remote",
                "size-differs",
                "mtime-differs",
                "content-differs",
                "local-digest-unavailable",
                "remote-digest-unavailable",
                "type-replaced",
            ]
        );
        assert_eq!(
            reasons
                .iter()
                .map(|reason| reason.detail())
                .collect::<BTreeSet<_>>()
                .len(),
            reasons.len()
        );
    }

    fn skips(plan: &SyncPlan) -> Vec<(&str, &'static str)> {
        plan.skipped
            .iter()
            .map(|skip| (skip.relative.as_str(), skip.reason.as_str()))
            .collect()
    }

    fn deleted(plan: &SyncPlan) -> Vec<&str> {
        plan.pre_deletes
            .iter()
            .chain(&plan.post_deletes)
            .map(|action| action.relative.as_str())
            .collect()
    }

    fn uploaded(plan: &SyncPlan) -> Vec<(&str, &str)> {
        plan.uploads
            .iter()
            .map(|action| (action.local.relative.as_str(), action.remote_path.as_str()))
            .collect()
    }

    /// N-2 without `--delete`: a case-only rename cannot be carried, because the old spelling may
    /// not be removed and the new one may not be written beside it. It is skipped and reported,
    /// with its subtree on both sides, and every other path still syncs. It used to fail the run.
    #[test]
    fn a_case_only_rename_without_delete_is_skipped_and_the_rest_still_syncs() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let local_inventory = local(&[
            ("folder", EntryKind::Directory, 0, 0),
            ("folder/local.bin", EntryKind::File, 1, 1_000),
            ("other.txt", EntryKind::File, 2, 2_000),
        ]);
        let remote_inventory = remote(&[
            ("Folder", EntryKind::Directory, 0, 0),
            ("Folder/remote.bin", EntryKind::File, 1, 1),
        ]);
        let plan = build_plan(
            &root,
            &local_inventory,
            &remote_inventory,
            &rules(&[]),
            &options(false),
        )
        .unwrap();
        assert_eq!(skips(&plan), [("folder", "case-rename-needs-delete")]);
        assert!(plan.skipped[0].reason.detail().contains("\"Folder\""));
        assert_eq!(
            uploaded(&plan),
            [("other.txt", "/share/root/other.txt")],
            "the renamed subtree is left alone and nothing else is held back"
        );
        assert!(plan.creates.is_empty());
    }

    /// N-2 under `--delete`, ADV-E-1: a case-only rename is one File Station Rename, planned last
    /// and deepest first. Everything else is compared against the spelling the NAS still has, and
    /// nothing on either spelling is deleted. A folder holding an excluded or DSM-managed entry is
    /// not renamed (a rename would move it too): its content keeps syncing under the NAS spelling
    /// and the rename is named as not finished.
    #[test]
    fn a_case_only_rename_under_delete_is_a_rename_and_deletes_nothing() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let plan = build_plan(
            &root,
            &local(&[
                ("report.pdf", EntryKind::File, 5, 5_000),
                ("photos", EntryKind::Directory, 0, 0),
                ("photos/a.jpg", EntryKind::File, 3, 3_000),
                ("photos/new.jpg", EntryKind::File, 2, 2_000),
                ("photos/sub", EntryKind::Directory, 0, 0),
            ]),
            &remote(&[
                ("Report.pdf", EntryKind::File, 5, 5),
                ("Photos", EntryKind::Directory, 0, 0),
                ("Photos/a.jpg", EntryKind::File, 3, 3),
                ("Photos/gone.jpg", EntryKind::File, 1, 1),
                ("Photos/Sub", EntryKind::Directory, 0, 0),
                ("Photos/@eaDir", EntryKind::Directory, 0, 0),
                ("Photos/@eaDir/a.jpg", EntryKind::Directory, 0, 0),
            ]),
            &rules(&[]),
            &options(true),
        )
        .unwrap();
        assert_eq!(skips(&plan), [("photos", "deferred")]);
        assert!(!crate::sync::skip_is_transient_deferral(&plan.skipped[0]));
        assert!(plan.skipped[0].reason.detail().contains("@eaDir"));
        assert!(plan.creates.is_empty(), "{:?}", plan.creates);
        // Unchanged files stay; new ones land under the spelling the NAS has now.
        assert_eq!(
            uploaded(&plan),
            [("photos/new.jpg", "/share/root/Photos/new.jpg")]
        );
        // Only the genuinely remote-only file, never a spelling of a local one.
        assert_eq!(deleted(&plan), ["Photos/gone.jpg"]);
        assert_eq!(
            plan.renames
                .iter()
                .map(|rename| (
                    rename.from_remote_path.as_str(),
                    rename.to_remote_path.as_str()
                ))
                .collect::<Vec<_>>(),
            [
                ("/share/root/Photos/Sub", "/share/root/Photos/sub"),
                ("/share/root/Report.pdf", "/share/root/report.pdf"),
            ]
        );
    }

    /// Two remote spellings of one name are a genuine collision when the source holds neither.
    /// Neither is changed or deleted, both are named, and the rest of the tree syncs.
    #[test]
    fn a_remote_case_collision_is_skipped_on_both_sides_and_never_deleted() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        for delete in [false, true] {
            let plan = build_plan(
                &root,
                &local(&[
                    ("keep.txt", EntryKind::File, 1, 1_000),
                    ("REPORT.pdf", EntryKind::File, 9, 9_000),
                ]),
                &remote(&[
                    ("keep.txt", EntryKind::File, 1, 1),
                    ("Report.pdf", EntryKind::File, 1, 1),
                    ("report.pdf", EntryKind::File, 1, 1),
                    ("Archive", EntryKind::Directory, 0, 0),
                    ("archive", EntryKind::Directory, 0, 0),
                    ("stale.txt", EntryKind::File, 1, 1),
                ]),
                &rules(&[]),
                &options(delete),
            )
            .unwrap();
            assert_eq!(
                skips(&plan),
                [
                    ("Archive", "remote-case-collision"),
                    ("REPORT.pdf", "remote-case-collision"),
                    ("Report.pdf", "remote-case-collision"),
                    ("archive", "remote-case-collision"),
                    ("report.pdf", "remote-case-collision"),
                ]
            );
            assert!(
                plan.uploads.is_empty(),
                "the changed REPORT.pdf is held back"
            );
            if delete {
                assert_eq!(deleted(&plan), ["stale.txt"]);
            } else {
                assert!(deleted(&plan).is_empty());
            }
        }
    }

    /// ADV-E-1: the NAS holds a second spelling beside the one the source holds. The source's
    /// spelling keeps syncing; the old one is never touched -- not deleted, not written -- and is
    /// named `case-rename-pending`, a lasting warning on every run until someone removes it. It
    /// used to freeze both spellings as a lasting collision.
    #[test]
    fn a_leftover_spelling_does_not_freeze_the_kept_one() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let local_inventory = local(&[
            ("photos", EntryKind::Directory, 0, 0),
            ("photos/a.jpg", EntryKind::File, 9, 9_000),
            ("photos/b.jpg", EntryKind::File, 2, 2_000),
            ("report.pdf", EntryKind::File, 5, 5_000),
        ]);
        let remote_inventory = remote(&[
            ("Photos", EntryKind::Directory, 0, 0),
            ("Photos/a.jpg", EntryKind::File, 3, 3),
            ("Photos/@eaDir", EntryKind::Directory, 0, 0),
            ("photos", EntryKind::Directory, 0, 0),
            ("photos/a.jpg", EntryKind::File, 3, 3),
            ("Report.pdf", EntryKind::File, 5, 5),
            ("report.pdf", EntryKind::File, 5, 5),
            ("stale.txt", EntryKind::File, 1, 1),
        ]);
        for delete in [true, false] {
            let plan = build_plan(
                &root,
                &local_inventory,
                &remote_inventory,
                &rules(&[]),
                &options(delete),
            )
            .unwrap();
            assert_eq!(
                uploaded(&plan),
                [
                    ("photos/a.jpg", "/share/root/photos/a.jpg"),
                    ("photos/b.jpg", "/share/root/photos/b.jpg"),
                ]
            );
            if delete {
                assert_eq!(
                    deleted(&plan),
                    ["stale.txt"],
                    "the old spellings are never deleted"
                );
            } else {
                assert!(deleted(&plan).is_empty());
            }
            assert!(plan.renames.is_empty());
            assert_eq!(
                skips(&plan),
                [("Photos", "deferred"), ("Report.pdf", "deferred")]
            );
            assert!(
                plan.skipped
                    .iter()
                    .all(|skip| !crate::sync::skip_is_transient_deferral(skip))
            );
            assert!(
                plan.skipped[0]
                    .reason
                    .detail()
                    .contains("case-rename-pending")
            );
        }
    }

    /// ADV-E-1, delete safety: whatever the rename's fate, the plan deletes no spelling of a path
    /// the source holds, so a failed rename can never leave the NAS with neither; and a folder
    /// holding DSM's `@eaDir` is not renamed at all.
    #[test]
    fn a_rename_plan_deletes_no_spelling_of_a_local_path() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let plan = build_plan(
            &root,
            &local(&[
                ("photos", EntryKind::Directory, 0, 0),
                ("photos/a.jpg", EntryKind::File, 9, 9_000),
            ]),
            &remote(&[
                ("Photos", EntryKind::Directory, 0, 0),
                ("Photos/a.jpg", EntryKind::File, 3, 3),
                ("Photos/@eaDir", EntryKind::Directory, 0, 0),
                ("Photos/@eaDir/thumb.jpg", EntryKind::File, 1, 1),
            ]),
            &rules(&[]),
            &options(true),
        )
        .unwrap();
        assert!(deleted(&plan).is_empty(), "{:?}", deleted(&plan));
        assert_eq!(
            uploaded(&plan),
            [("photos/a.jpg", "/share/root/Photos/a.jpg")]
        );
        assert!(plan.renames.is_empty());
        assert_eq!(skips(&plan), [("photos", "deferred")]);
    }

    /// A local entry where the NAS holds a mount point or a link is that path's skip: nothing is
    /// written at or beneath it, nothing there is deleted, and the rest of the run proceeds. It used
    /// to fail every run.
    #[test]
    fn a_local_entry_at_a_remote_mount_or_link_is_a_skip() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let mut remote_inventory = remote(&[
            ("keep.txt", EntryKind::File, 1, 1),
            ("linked", EntryKind::Directory, 0, 0),
        ]);
        remote_inventory
            .entries
            .get_mut("linked")
            .unwrap()
            .mount_point_type = Some("link".to_owned());
        for delete in [false, true] {
            let plan = build_plan(
                &root,
                &local(&[
                    ("keep.txt", EntryKind::File, 1, 1_000),
                    ("linked", EntryKind::Directory, 0, 0),
                    ("linked/x.txt", EntryKind::File, 1, 1_000),
                    ("other.txt", EntryKind::File, 1, 1_000),
                ]),
                &remote_inventory,
                &rules(&[]),
                &options(delete),
            )
            .unwrap();
            assert_eq!(skips(&plan), [("linked", "remote-link")]);
            assert!(
                plan.skipped[0]
                    .reason
                    .detail()
                    .contains("/share/root/linked")
            );
            assert_eq!(uploaded(&plan), [("other.txt", "/share/root/other.txt")]);
            assert!(plan.creates.is_empty());
            assert!(deleted(&plan).is_empty());
        }
    }

    /// ADV-E-4: a type conflict this run cannot carry is that path's skip, not the run's failure.
    #[test]
    fn a_type_conflict_that_cannot_be_carried_is_skipped_and_shielded() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let local_inventory = local(&[
            ("photos", EntryKind::File, 4, 4_000),
            ("other.txt", EntryKind::File, 1, 1_000),
        ]);
        let remote_inventory = remote(&[
            ("photos", EntryKind::Directory, 0, 0),
            ("photos/a.jpg", EntryKind::File, 3, 3),
            ("photos/.DS_Store", EntryKind::File, 3, 3),
        ]);
        let ignore = IgnoreRules::build(&std::env::temp_dir(), &[]).unwrap();
        for delete in [false, true] {
            let plan = build_plan(
                &root,
                &local_inventory,
                &remote_inventory,
                &ignore,
                &options(delete),
            )
            .unwrap();
            assert_eq!(skips(&plan), [("photos", "type-conflict")]);
            assert_eq!(uploaded(&plan), [("other.txt", "/share/root/other.txt")]);
            assert!(deleted(&plan).is_empty(), "{:?}", deleted(&plan));
        }
    }

    /// ADV-E-5: a remote-only folder kept because it holds an excluded or DSM-managed entry is
    /// named, once, at the topmost such folder.
    #[test]
    fn a_folder_kept_for_a_protected_entry_is_named_once() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let ignore = IgnoreRules::build(&std::env::temp_dir(), &[]).unwrap();
        let plan = build_plan(
            &root,
            &local(&[("keep.txt", EntryKind::File, 1, 1_000)]),
            &remote(&[
                ("keep.txt", EntryKind::File, 1, 1),
                ("Old", EntryKind::Directory, 0, 0),
                ("Old/a.jpg", EntryKind::File, 1, 1),
                ("Old/sub", EntryKind::Directory, 0, 0),
                ("Old/sub/.DS_Store", EntryKind::File, 1, 1),
            ]),
            &ignore,
            &options(true),
        )
        .unwrap();
        assert_eq!(skips(&plan), [("Old", "protected-descendant")]);
        assert!(
            plan.skipped[0]
                .reason
                .detail()
                .contains("Old/sub/.DS_Store")
        );
        assert_eq!(deleted(&plan), ["Old/a.jpg"]);
    }

    /// ADV-E-10: on a source that resolves names regardless of case, an exclude covers every
    /// spelling of the name, on both sides. The NAS `Report.pdf` under `--exclude report.pdf` is
    /// excluded, so it is neither deleted nor overwritten; on a case-sensitive source it is a
    /// different name and mirrors as one.
    #[test]
    fn an_exclude_covers_every_spelling_on_a_folding_source() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let ignore = rules(&["report.pdf", "build/"]);
        let plan = build_plan(
            &root,
            &local(&[("keep.txt", EntryKind::File, 1, 1_000)]),
            &remote(&[
                ("keep.txt", EntryKind::File, 1, 1),
                ("Report.pdf", EntryKind::File, 1, 1),
                ("Build", EntryKind::Directory, 0, 0),
                ("Build/out.o", EntryKind::File, 1, 1),
                ("stale.txt", EntryKind::File, 1, 1),
            ]),
            &ignore,
            &options(true),
        )
        .unwrap();
        assert!(plan.skipped.is_empty(), "{:?}", plan.skipped);
        if ignore.folds_names() {
            assert_eq!(deleted(&plan), ["stale.txt"]);
        } else {
            assert_eq!(
                deleted(&plan),
                ["Build/out.o", "Build", "Report.pdf", "stale.txt"]
            );
        }
    }

    /// The case-rename-pending deferrals a plan names, by path.
    fn renames_pending(plan: &SyncPlan) -> Vec<&str> {
        plan.skipped
            .iter()
            .filter(|skip| {
                matches!(&skip.reason, SkipReason::Deferred { detail }
                    if detail.starts_with("case-rename-pending"))
            })
            .map(|skip| skip.relative.as_str())
            .collect()
    }

    /// D3-2 (S1): an exclude spelled the way the source now spells a case-renamed folder protects
    /// the NAS-only content beneath the folder's old NAS spelling, on either kind of source. Nothing
    /// there is deleted, and the rename waits, named, because it would move excluded content.
    #[test]
    fn an_exclude_on_the_local_spelling_protects_the_nas_spelling_of_a_renamed_folder() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        for fold in [false, true] {
            let plan = build_plan(
                &root,
                &local(&[
                    ("photos", EntryKind::Directory, 0, 0),
                    ("photos/keep.jpg", EntryKind::File, 1, 1_000),
                ]),
                &remote(&[
                    ("Photos", EntryKind::Directory, 0, 0),
                    ("Photos/keep.jpg", EntryKind::File, 1, 1),
                    ("Photos/raw", EntryKind::Directory, 0, 0),
                    ("Photos/raw/IMG_0001.CR2", EntryKind::File, 9, 1),
                ]),
                &IgnoreRules::for_source(fold, &["photos/raw/"]),
                &options(true),
            )
            .unwrap();
            assert!(
                deleted(&plan).is_empty(),
                "fold={fold}: {:?}",
                deleted(&plan)
            );
            assert!(plan.renames.is_empty(), "fold={fold}");
            assert_eq!(renames_pending(&plan), ["photos"], "fold={fold}");
            assert_eq!(plan.protected_entries, 2, "fold={fold}");
        }
    }

    /// V3-1: the inverse. The exclude names the NAS spelling; the local content under the new
    /// spelling is excluded with it, so the plan writes nothing into the NAS folder the remote walk
    /// excluded, deletes nothing, and names the rename as waiting.
    #[test]
    fn an_exclude_on_the_nas_spelling_excludes_the_local_content_of_a_renamed_folder() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let plan = build_plan(
            &root,
            &local(&[
                ("photos", EntryKind::Directory, 0, 0),
                ("photos/keep.jpg", EntryKind::File, 1, 1_000),
                ("photos/raw", EntryKind::Directory, 0, 0),
                ("photos/raw/IMG_0001.CR2", EntryKind::File, 5, 1_000),
                ("photos/raw/new", EntryKind::Directory, 0, 0),
            ]),
            // The remote walk records the excluded folder and does not descend into it.
            &remote(&[
                ("Photos", EntryKind::Directory, 0, 0),
                ("Photos/keep.jpg", EntryKind::File, 1, 1),
                ("Photos/raw", EntryKind::Directory, 0, 0),
            ]),
            &IgnoreRules::for_source(false, &["Photos/raw/"]),
            &options(true),
        )
        .unwrap();
        assert!(uploaded(&plan).is_empty(), "{:?}", uploaded(&plan));
        assert!(plan.creates.is_empty(), "{:?}", plan.creates);
        assert!(deleted(&plan).is_empty(), "{:?}", deleted(&plan));
        assert!(plan.renames.is_empty());
        assert_eq!(renames_pending(&plan), ["photos"]);
        // Excluded, not skipped: nothing else is reported about it.
        assert_eq!(plan.skipped.len(), 1, "{:?}", plan.skipped);
    }

    /// F-3: a local file where the NAS holds a folder whose child is excluded only under its local
    /// spelling is that path's `type-conflict` skip, with nothing deleted. With the type-conflict
    /// shield and the planner's own backstop asking different questions, the backstop failed the
    /// whole run instead (`ProtectedConflict`).
    #[test]
    fn a_folder_protected_under_its_local_spelling_is_a_type_conflict_skip() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let plan = build_plan(
            &root,
            &local(&[
                ("photos", EntryKind::Directory, 0, 0),
                ("photos/raw", EntryKind::File, 1, 1_000),
            ]),
            &remote(&[
                ("Photos", EntryKind::Directory, 0, 0),
                ("Photos/raw", EntryKind::Directory, 0, 0),
                ("Photos/raw/x.CR2", EntryKind::File, 9, 1),
            ]),
            &IgnoreRules::for_source(false, &["photos/raw/x.CR2"]),
            &options(true),
        )
        .expect("a type conflict over protected content is a skip, never a run failure");
        assert!(
            skips(&plan).contains(&("photos/raw", "type-conflict")),
            "{:?}",
            plan.skipped
        );
        assert!(deleted(&plan).is_empty(), "{:?}", deleted(&plan));
        assert!(uploaded(&plan).is_empty());
        assert_eq!(renames_pending(&plan), ["photos"]);
    }

    /// I-1, monotone: a negation must not expose a NAS-only name the rules as typed exclude, on a
    /// case-sensitive or a folding source alike. `*.txt` with `!café.txt` typed composed against a
    /// NAS-only decomposed `café.txt`, and `*.txt` with `!Report.txt` against a NAS-only
    /// `report.txt`: both stay protected, whatever the source does with case.
    #[test]
    fn a_composed_negation_never_makes_a_protected_entry_deletable() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        for fold in [false, true] {
            for (negation, remote_only) in [
                ("!caf\u{e9}.txt", "cafe\u{301}.txt"),
                ("!Report.txt", "report.txt"),
            ] {
                let rules = IgnoreRules::for_source(fold, &["*.txt", negation]);
                assert!(
                    !rules.is_ignored(remote_only, false) || !fold,
                    "on a folding source the walks re-include {remote_only:?}"
                );
                assert!(rules.excludes_for_deletion(remote_only, false));
                let plan = build_plan(
                    &root,
                    &local(&[("keep.bin", EntryKind::File, 1, 1_000)]),
                    &remote(&[
                        ("keep.bin", EntryKind::File, 1, 1),
                        (remote_only, EntryKind::File, 9, 1),
                        ("stale.bin", EntryKind::File, 1, 1),
                    ]),
                    &rules,
                    &options(true),
                )
                .unwrap();
                assert_eq!(
                    deleted(&plan),
                    ["stale.bin"],
                    "fold={fold} {negation} {remote_only}"
                );
                assert_eq!(plan.protected_entries, 1, "fold={fold} {negation}");
            }
        }
    }

    /// F-5: every deletion carries the local spelling the plan checked for absence, under a
    /// case-renamed and under a normalisation-paired folder alike.
    #[test]
    fn a_deletion_records_the_local_spelling_it_was_planned_on() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let plan = build_plan(
            &root,
            &local(&[
                ("cafe\u{301}", EntryKind::Directory, 0, 0),
                ("cafe\u{301}/keep.txt", EntryKind::File, 1, 1_000),
                ("photos", EntryKind::Directory, 0, 0),
                ("photos/keep.jpg", EntryKind::File, 1, 1_000),
                ("plain", EntryKind::Directory, 0, 0),
            ]),
            &remote(&[
                ("caf\u{e9}", EntryKind::Directory, 0, 0),
                ("caf\u{e9}/keep.txt", EntryKind::File, 1, 1),
                ("caf\u{e9}/gone.txt", EntryKind::File, 1, 1),
                ("Photos", EntryKind::Directory, 0, 0),
                ("Photos/keep.jpg", EntryKind::File, 1, 1),
                ("Photos/gone.jpg", EntryKind::File, 1, 1),
                ("plain", EntryKind::Directory, 0, 0),
                ("plain/gone.bin", EntryKind::File, 1, 1),
            ]),
            &rules(&[]),
            &options(true),
        )
        .unwrap();
        let recorded: BTreeMap<&str, &str> = plan
            .post_deletes
            .iter()
            .map(|action| (action.relative.as_str(), action.local_relative.as_str()))
            .collect();
        assert_eq!(
            recorded.get("caf\u{e9}/gone.txt").copied(),
            Some("cafe\u{301}/gone.txt")
        );
        assert_eq!(
            recorded.get("Photos/gone.jpg").copied(),
            Some("photos/gone.jpg")
        );
        assert_eq!(
            recorded.get("plain/gone.bin").copied(),
            Some("plain/gone.bin")
        );
    }

    /// A remote inventory whose folder `relative` DSM refused to list to this account, as the
    /// remote walk records it: kept, marked, and with nothing beneath it.
    fn with_unlistable(mut remote: RemoteInventory, relative: &str) -> RemoteInventory {
        remote
            .entries
            .get_mut(relative)
            .expect("the unlistable folder is in its parent's listing")
            .mount_point_type = Some(crate::api::UNLISTABLE_ENTRY_MOUNT_TYPE.to_owned());
        remote
    }

    /// ADV3-P-3: a refusal is never absence. Local content at or beneath a NAS folder the account
    /// may not list is not uploaded as new files over whatever is there; it is the lasting
    /// `remote-unreadable`, named. Everything else syncs.
    #[test]
    fn local_content_beneath_an_unlistable_nas_folder_is_named_and_never_planned() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let plan = build_plan(
            &root,
            &local(&[
                ("new.txt", EntryKind::File, 1, 1_000),
                ("secret", EntryKind::Directory, 0, 0),
                ("secret/x.txt", EntryKind::File, 1, 1_000),
                ("secret/sub", EntryKind::Directory, 0, 0),
            ]),
            &with_unlistable(
                remote(&[
                    ("secret", EntryKind::Directory, 0, 0),
                    ("stale.txt", EntryKind::File, 1, 1),
                ]),
                "secret",
            ),
            &rules(&[]),
            &options(true),
        )
        .unwrap();
        assert_eq!(uploaded(&plan), [("new.txt", "/share/root/new.txt")]);
        assert!(plan.creates.is_empty(), "{:?}", plan.creates);
        assert_eq!(deleted(&plan), ["stale.txt"]);
        let named: Vec<&SkippedEntry> = plan
            .skipped
            .iter()
            .filter(|skip| skip.relative == "secret")
            .collect();
        assert!(
            matches!(named.as_slice(), [SkippedEntry { reason: SkipReason::Deferred { detail }, .. }]
                if detail.starts_with("remote-unreadable: ")),
            "{:?}",
            plan.skipped
        );
        assert!(!crate::sync::skip_is_transient_deferral(named[0]));
    }

    /// ADV3-P-3: a NAS folder the account may not list, absent locally, is kept under `--delete`
    /// with its ancestors, and a case-only rename above it waits, named, rather than moving it.
    #[test]
    fn an_unlistable_nas_folder_is_never_deleted_or_moved() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let plan = build_plan(
            &root,
            &local(&[("keep.txt", EntryKind::File, 1, 1_000)]),
            &with_unlistable(
                remote(&[
                    ("keep.txt", EntryKind::File, 1, 1),
                    ("a", EntryKind::Directory, 0, 0),
                    ("a/locked", EntryKind::Directory, 0, 0),
                ]),
                "a/locked",
            ),
            &rules(&[]),
            &options(true),
        )
        .unwrap();
        assert!(deleted(&plan).is_empty(), "{:?}", deleted(&plan));
        assert_eq!(plan.protected_entries, 1);

        let plan = build_plan(
            &root,
            &local(&[
                ("photos", EntryKind::Directory, 0, 0),
                ("photos/keep.jpg", EntryKind::File, 1, 1_000),
            ]),
            &with_unlistable(
                remote(&[
                    ("Photos", EntryKind::Directory, 0, 0),
                    ("Photos/keep.jpg", EntryKind::File, 1, 1),
                    ("Photos/locked", EntryKind::Directory, 0, 0),
                ]),
                "Photos/locked",
            ),
            &rules(&[]),
            &options(true),
        )
        .unwrap();
        assert!(plan.renames.is_empty());
        assert_eq!(renames_pending(&plan), ["photos"]);
        assert!(deleted(&plan).is_empty(), "{:?}", deleted(&plan));
    }

    /// ADV-E-3: a path the destination cannot hold once its prefix is prepended is that path's
    /// lasting `unsupported-entry` deferral (a named warning), reported once at its topmost folder, and
    /// never deleted on the NAS.
    #[test]
    fn a_path_too_long_for_the_destination_is_skipped_not_fatal() {
        let root = RemoteRoot::parse("/share/Backups/Laptop-2026").unwrap();
        let top = "a".repeat(120);
        let deep = format!("{top}/{}", "b".repeat(120));
        let file = format!("{deep}/report.pdf");
        let plan = build_plan(
            &root,
            &local(&[
                ("keep.txt", EntryKind::File, 1, 1_000),
                (top.as_str(), EntryKind::Directory, 0, 0),
                (deep.as_str(), EntryKind::Directory, 0, 0),
                (file.as_str(), EntryKind::File, 1, 1_000),
            ]),
            &remote(&[(file.as_str(), EntryKind::File, 1, 1)]),
            &rules(&[]),
            &options(true),
        )
        .unwrap();
        assert_eq!(skips(&plan), [(deep.as_str(), "deferred")]);
        assert!(!crate::sync::skip_is_transient_deferral(&plan.skipped[0]));
        assert!(
            plan.skipped[0]
                .reason
                .detail()
                .contains("unsupported-entry: ")
        );
        assert_eq!(
            uploaded(&plan),
            [("keep.txt", "/share/Backups/Laptop-2026/keep.txt")]
        );
        assert!(deleted(&plan).is_empty());
    }

    /// ADV-E-2: a remote file the plan can never delete -- its local counterpart skipped, its
    /// spelling unresolved, or its folder listed short -- is never downloaded for a deletion guard.
    #[test]
    fn deletion_guards_are_not_selected_for_files_the_plan_cannot_delete() {
        let mut local_inventory = local(&[("keep.txt", EntryKind::File, 1, 1_000)]);
        local_inventory.skipped.push(SkippedEntry {
            relative: "vault.bin".to_owned(),
            reason: SkipReason::WindowsAttributes,
        });
        local_inventory.skipped.push(SkippedEntry {
            relative: "Online".to_owned(),
            reason: SkipReason::DehydratedPlaceholder,
        });
        let remote_inventory = remote(&[
            ("keep.txt", EntryKind::File, 1, 1),
            ("vault.bin", EntryKind::File, 9, 9),
            ("online", EntryKind::Directory, 0, 0),
            ("online/big.bin", EntryKind::File, 9, 9),
            ("abe", EntryKind::Directory, 0, 0),
            ("abe/hidden-sibling.bin", EntryKind::File, 9, 9),
            ("gone.bin", EntryKind::File, 9, 9),
        ]);
        let ignore = rules(&[]);
        assert_eq!(
            select_deletion_guard_hashes_excluding(
                &local_inventory,
                &remote_inventory,
                &ignore,
                &["abe".to_owned()]
            ),
            BTreeSet::from(["gone.bin".to_owned()])
        );
        let (_, strong) = select_plan_digests(
            &local_inventory,
            &remote_inventory,
            &ignore,
            false,
            true,
            &["abe".to_owned()],
        );
        assert_eq!(strong, BTreeSet::from(["gone.bin".to_owned()]));
    }

    /// ADV-E-8: content mode compares a same-size pair whose time moved by content, and does not
    /// re-upload identical bytes.
    #[test]
    fn content_mode_compares_a_time_only_change_by_content() {
        let mut local_inventory = local(&[
            ("same.bin", EntryKind::File, 4, 9_000_000),
            ("edited.bin", EntryKind::File, 4, 9_000_000),
        ]);
        let mut remote_inventory = remote(&[
            ("same.bin", EntryKind::File, 4, 5_400),
            ("edited.bin", EntryKind::File, 4, 5_400),
        ]);
        let ignore = rules(&[]);
        assert_eq!(
            select_comparison_remote_digests(&local_inventory, &remote_inventory, &ignore, false),
            BTreeSet::from(["edited.bin".to_owned(), "same.bin".to_owned()])
        );
        for (relative, local_digest, remote_digest) in [("same.bin", 1, 1), ("edited.bin", 2, 3)] {
            local_inventory
                .entries
                .get_mut(relative)
                .unwrap()
                .content_md5 = Some(digest(local_digest));
            remote_inventory
                .entries
                .get_mut(relative)
                .unwrap()
                .content_md5 = Some(digest(remote_digest));
        }
        let plan = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &local_inventory,
            &remote_inventory,
            &ignore,
            &content_options(false, false),
        )
        .unwrap();
        assert_eq!(
            plan.uploads
                .iter()
                .map(|action| (action.local.relative.as_str(), action.reason))
                .collect::<Vec<_>>(),
            [("edited.bin", ChangeReason::ContentDiffers)]
        );
        assert_eq!(plan.unchanged_files, 1);
    }

    /// ADV-E-7: a directory move under `--delete` with server copy plans in time linear in its
    /// size. Each copy used to be looked up by scanning every copy per deletion.
    #[test]
    fn planning_a_large_directory_move_is_not_quadratic() {
        fn moved(count: usize) -> (LocalInventory, RemoteInventory) {
            let mut local_entries = vec![("new".to_owned(), EntryKind::Directory, 0, 0)];
            let mut remote_entries = vec![("old".to_owned(), EntryKind::Directory, 0, 0)];
            for index in 0..count {
                local_entries.push((
                    format!("new/photo-{index:07}.jpg"),
                    EntryKind::File,
                    SERVER_COPY_MIN_BYTES,
                    1_700_000_000_000,
                ));
                remote_entries.push((
                    format!("old/photo-{index:07}.jpg"),
                    EntryKind::File,
                    SERVER_COPY_MIN_BYTES,
                    1_700_000_000,
                ));
            }
            let borrow = |entries: &[(String, EntryKind, u64, i64)]| {
                entries
                    .iter()
                    .map(|(relative, kind, size, mtime)| (relative.clone(), *kind, *size, *mtime))
                    .collect::<Vec<_>>()
            };
            let local_entries = borrow(&local_entries);
            let remote_entries = borrow(&remote_entries);
            let mut local_inventory = local(
                &local_entries
                    .iter()
                    .map(|(relative, kind, size, mtime)| (relative.as_str(), *kind, *size, *mtime))
                    .collect::<Vec<_>>(),
            );
            let mut remote_inventory = remote(
                &remote_entries
                    .iter()
                    .map(|(relative, kind, size, mtime)| (relative.as_str(), *kind, *size, *mtime))
                    .collect::<Vec<_>>(),
            );
            // A distinct digest per file, the same on both sides, so every copy is unambiguous.
            let unique = |index: usize| {
                let mut md5 = [0_u8; 16];
                md5[..8].copy_from_slice(&(index as u64).to_le_bytes());
                let mut sha256 = [0_u8; 32];
                sha256[..8].copy_from_slice(&(index as u64).to_le_bytes());
                ContentMd5::from_digests(md5, index as u32, sha256)
            };
            for (index, entry) in local_inventory.entries.values_mut().enumerate() {
                if entry.kind == EntryKind::File {
                    entry.content_md5 = Some(unique(index));
                }
            }
            for (index, entry) in remote_inventory.entries.values_mut().enumerate() {
                if entry.kind == EntryKind::File {
                    entry.content_md5 = Some(unique(index));
                }
            }
            (local_inventory, remote_inventory)
        }
        let root = RemoteRoot::parse("/share/root").unwrap();
        let ignore = IgnoreRules::none();
        let options = PlanOptions {
            max_delete: usize::MAX,
            ..content_options(true, true)
        };
        let mut timings = Vec::new();
        for count in [4_000, 16_000] {
            let (local_inventory, remote_inventory) = moved(count);
            let started = std::time::Instant::now();
            let plan = build_plan(
                &root,
                &local_inventory,
                &remote_inventory,
                &ignore,
                &options,
            )
            .unwrap();
            timings.push(started.elapsed().as_secs_f64());
            assert_eq!(plan.post_deletes.len(), count + 1);
            assert_eq!(plan.copies.len(), count);
            // With Rename the same folder is moved, file by file, as far as the proof budget
            // reaches, and nothing moved is deleted.
            let moved = build_plan(
                &root,
                &local_inventory,
                &remote_inventory,
                &ignore,
                &with_rename(options.clone()),
            )
            .unwrap();
            assert_eq!(moved.moves.len(), count.min(MOVE_PROOF_MD5_BUDGET));
            assert_eq!(
                moved.copies.len() + moved.moves.len(),
                count,
                "the rest are copies"
            );
        }
        // Linear is 4x for 4x the entries; quadratic is 16x. 10x leaves room for a noisy runner.
        let ratio = timings[1] / timings[0].max(1e-6);
        assert!(
            ratio < 10.0,
            "4x the entries took {ratio:.1}x as long: {timings:?}"
        );
    }
    /// Two local spellings are still never carried, whichever inventory reached the planner. The
    /// walk normally removes them first; the planner refuses them independently.
    #[test]
    fn a_local_case_collision_is_skipped_and_its_remote_spellings_are_never_deleted() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let plan = build_plan(
            &root,
            &local(&[
                ("Data.bin", EntryKind::File, 1, 1_000),
                ("data.bin", EntryKind::File, 2, 2_000),
                ("keep.txt", EntryKind::File, 1, 1_000),
            ]),
            &remote(&[
                ("DATA.BIN", EntryKind::File, 1, 1),
                ("keep.txt", EntryKind::File, 1, 1),
            ]),
            &rules(&[]),
            &options(true),
        )
        .unwrap();
        assert_eq!(
            skips(&plan),
            [
                ("Data.bin", "local-case-collision"),
                ("data.bin", "local-case-collision"),
            ]
        );
        assert!(plan.uploads.is_empty());
        assert!(deleted(&plan).is_empty());
    }

    /// N-1's safety half: a path the walk skipped exists locally, so neither it, nor anything
    /// beneath it, nor any case spelling of it is a mirror deletion candidate -- and its ancestors
    /// stay too, because they are not empty.
    #[test]
    fn paths_the_walk_skipped_are_never_deleted_and_are_reported() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let mut local_inventory = local(&[
            ("keep.txt", EntryKind::File, 1, 1_000),
            ("dir", EntryKind::Directory, 0, 0),
        ]);
        local_inventory.skipped = vec![
            SkippedEntry {
                relative: "Linked".to_owned(),
                reason: SkipReason::LinkOrReparsePoint,
            },
            SkippedEntry {
                relative: "dir/system.dat".to_owned(),
                reason: SkipReason::WindowsAttributes,
            },
        ];
        let remote_inventory = remote(&[
            ("keep.txt", EntryKind::File, 1, 1),
            ("Linked", EntryKind::Directory, 0, 0),
            ("Linked/inner.txt", EntryKind::File, 1, 1),
            ("LINKED", EntryKind::Directory, 0, 0),
            ("dir", EntryKind::Directory, 0, 0),
            ("dir/system.dat", EntryKind::File, 1, 1),
            ("dir/SYSTEM.DAT", EntryKind::File, 1, 1),
            ("gone", EntryKind::Directory, 0, 0),
            ("gone/system.dat", EntryKind::File, 1, 1),
            ("stale.txt", EntryKind::File, 1, 1),
        ]);
        let plan = build_plan(
            &root,
            &local_inventory,
            &remote_inventory,
            &rules(&[]),
            &options(true),
        )
        .unwrap();
        assert_eq!(deleted(&plan), ["gone/system.dat", "gone", "stale.txt"]);
        assert_eq!(
            skips(&plan),
            [
                ("Linked", "link-or-reparse-point"),
                ("dir/system.dat", "windows-attributes"),
            ]
        );
    }

    /// N-5: an NFD local name and its NFC remote spelling are one entry. Nothing is uploaded beside
    /// the remote spelling, nothing is deleted, and a change is written to the spelling the
    /// destination already holds -- including for a new file inside a paired directory.
    #[test]
    fn unicode_normalisation_variants_pair_instead_of_upload_and_delete() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let composed = "caf\u{e9}";
        let decomposed = "cafe\u{301}";
        for (local_name, remote_name) in [(decomposed, composed), (composed, decomposed)] {
            let file = |name: &str| format!("{name}.txt");
            let inner = |name: &str, child: &str| format!("{name}/{child}");
            let local_inventory = local(&[
                (&file(local_name), EntryKind::File, 4, 4_000),
                (local_name, EntryKind::Directory, 0, 0),
                (&inner(local_name, "same.txt"), EntryKind::File, 2, 2_000),
                (&inner(local_name, "new.txt"), EntryKind::File, 3, 3_000),
            ]);
            let remote_inventory = remote(&[
                (&file(remote_name), EntryKind::File, 4, 1),
                (remote_name, EntryKind::Directory, 0, 0),
                (&inner(remote_name, "same.txt"), EntryKind::File, 2, 2),
                (&inner(remote_name, "stale.txt"), EntryKind::File, 1, 1),
            ]);
            let plan = build_plan(
                &root,
                &local_inventory,
                &remote_inventory,
                &rules(&[]),
                &options(true),
            )
            .unwrap();
            assert!(plan.skipped.is_empty(), "{:?}", plan.skipped);
            assert!(
                plan.creates.is_empty(),
                "the directory already exists remotely"
            );
            assert_eq!(plan.unchanged_files, 1);
            let new_inner = inner(local_name, "new.txt");
            let changed = file(local_name);
            let new_target = format!("/share/root/{}", inner(remote_name, "new.txt"));
            let changed_target = format!("/share/root/{}", file(remote_name));
            let mut expected = vec![
                (new_inner.as_str(), new_target.as_str()),
                (changed.as_str(), changed_target.as_str()),
            ];
            expected.sort();
            assert_eq!(uploaded(&plan), expected);
            assert_eq!(
                deleted(&plan),
                [inner(remote_name, "stale.txt").as_str()],
                "only the genuinely remote-only entry is deleted"
            );

            // The status listing pairs the same way: one row per name, not missing + remote-only.
            let page = build_status_page(
                &root,
                &local_inventory,
                &remote_inventory,
                &BTreeSet::new(),
                &rules(&[]),
                &StatusQuery {
                    scope: &Scope::root(),
                    compare: CompareMode::Metadata,
                    filter: None,
                    states: StateFilter::All,
                    include_excluded: false,
                    limit: 50,
                    cursor: None,
                    local_complete: true,
                    remote_complete: true,
                },
            )
            .unwrap();
            assert_eq!(page.stats.remote_only_entries, 1);
            assert_eq!(page.stats.missing_remote_files, 1);
            assert_eq!(page.stats.in_sync_files, 1);
        }
    }

    /// The digest selections pair the same way the planner does, so a paired file gets the remote
    /// digest its comparison needs and is not taken for a deletion candidate.
    #[test]
    fn digest_selection_follows_unicode_pairing() {
        let local_inventory = local(&[("cafe\u{301}.txt", EntryKind::File, 4, 4_000)]);
        let remote_inventory = remote(&[("caf\u{e9}.txt", EntryKind::File, 4, 4)]);
        assert_eq!(
            select_comparison_remote_digests(
                &local_inventory,
                &remote_inventory,
                &rules(&[]),
                false
            ),
            BTreeSet::from(["caf\u{e9}.txt".to_owned()])
        );
        assert!(
            select_deletion_guard_hashes(&local_inventory, &remote_inventory, &rules(&[]))
                .is_empty()
        );
    }

    /// N-7: two empty files are equal without a digest, so content mode neither asks DSM to hash
    /// them nor uploads them every run, and an empty remote-only file is deleted on its size guard.
    #[test]
    fn empty_files_need_no_digest_to_compare_or_to_delete() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let local_inventory = local(&[
            ("empty.txt", EntryKind::File, 0, 1_000),
            ("keep.txt", EntryKind::File, 1, 1_000),
        ]);
        let mut remote_inventory = remote(&[
            ("empty.txt", EntryKind::File, 0, 1),
            ("keep.txt", EntryKind::File, 1, 1),
            ("gone.txt", EntryKind::File, 0, 1),
        ]);
        remote_inventory
            .entries
            .get_mut("keep.txt")
            .unwrap()
            .content_md5 = Some(digest(1));
        let mut local_inventory = local_inventory;
        local_inventory
            .entries
            .get_mut("keep.txt")
            .unwrap()
            .content_md5 = Some(digest(1));

        assert_eq!(
            select_comparison_remote_digests(
                &local_inventory,
                &remote_inventory,
                &rules(&[]),
                false
            ),
            BTreeSet::from(["keep.txt".to_owned()])
        );
        assert!(
            select_deletion_guard_hashes(&local_inventory, &remote_inventory, &rules(&[]))
                .is_empty()
        );
        let plan = build_plan(
            &root,
            &local_inventory,
            &remote_inventory,
            &rules(&[]),
            &content_options(true, false),
        )
        .unwrap();
        assert!(plan.uploads.is_empty());
        assert_eq!(plan.unchanged_files, 2);
        assert_eq!(deleted(&plan), ["gone.txt"]);
        assert_eq!(plan.post_deletes[0].snapshot.size, 0);
        assert_eq!(plan.post_deletes[0].snapshot.content_md5, None);
    }

    /// A file withheld after the walk (it changed while being hashed) is shielded on every
    /// spelling: its NFC remote partner is neither deleted nor overwritten, and it is reported.
    #[test]
    fn a_withheld_path_is_never_deleted_on_any_spelling() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let mut local_inventory = local(&[
            ("cafe\u{301}.txt", EntryKind::File, 4, 4_000),
            ("keep.txt", EntryKind::File, 1, 1_000),
        ]);
        local_inventory.withhold(
            "cafe\u{301}.txt",
            SkipReason::Deferred {
                detail: "changed while hashing".to_owned(),
            },
        );
        let plan = build_plan(
            &root,
            &local_inventory,
            &remote(&[
                ("caf\u{e9}.txt", EntryKind::File, 9, 9),
                ("keep.txt", EntryKind::File, 1, 1),
            ]),
            &rules(&[]),
            &options(true),
        )
        .unwrap();
        assert!(deleted(&plan).is_empty());
        assert!(plan.uploads.is_empty());
        assert_eq!(skips(&plan), [("cafe\u{301}.txt", "deferred")]);
    }

    /// An overwrite carries the remote state it was planned against; a new file carries none.
    #[test]
    fn an_overwrite_records_the_remote_file_it_replaces() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let plan = build_plan(
            &root,
            &local(&[
                ("changed.txt", EntryKind::File, 4, 5_000),
                ("new.txt", EntryKind::File, 3, 2_000),
            ]),
            &remote(&[("changed.txt", EntryKind::File, 7, 3)]),
            &rules(&[]),
            &options(false),
        )
        .unwrap();
        let expected: Vec<_> = plan
            .uploads
            .iter()
            .map(|upload| {
                (
                    upload.local.relative.as_str(),
                    upload
                        .expected_remote
                        .as_ref()
                        .map(|snapshot| (snapshot.kind, snapshot.size, snapshot.mtime_seconds)),
                )
            })
            .collect();
        assert_eq!(
            expected,
            [
                ("changed.txt", Some((EntryKind::File, 7, 3))),
                ("new.txt", None),
            ]
        );
    }

    #[test]
    fn mtimes_agree_under_floor_or_round_and_nothing_wider() {
        // A DSM that floors: 3.7 s is stored as 3.
        assert!(mtimes_agree(3_700, 3));
        // A DSM that rounds: 3.7 s is stored as 4, and 3.5 s rounds half-up to 4.
        assert!(mtimes_agree(3_700, 4));
        assert!(mtimes_agree(3_500, 4));
        // Below .5 both conventions give the same second, so the next one is a change.
        assert!(mtimes_agree(3_200, 3));
        assert!(!mtimes_agree(3_200, 4));
        // 1.2 s apart is a change even though both readings are fine-grained locally.
        assert!(!mtimes_agree(4_200, 3));
        assert!(!mtimes_agree(1_800, 3));
        // Whole second against whole second: exact, so one second apart is a change.
        assert!(mtimes_agree(3_000, 3));
        assert!(!mtimes_agree(3_000, 2));
        assert!(!mtimes_agree(3_000, 4));
        // Before the epoch, floor and round still mean what they mean.
        assert!(mtimes_agree(-1, -1));
        assert!(mtimes_agree(-1, 0));
        assert!(mtimes_agree(-1_500, -2));
        assert!(mtimes_agree(-1_500, -1));
        assert!(!mtimes_agree(-1_000, 0));
        assert!(!mtimes_agree(i64::MIN, i64::MAX));
        assert!(!mtimes_agree(i64::MAX, i64::MIN));
    }

    /// N-8: the descendant test is a range query. Siblings that sort between a directory and its
    /// children (`a-b` sorts between `a` and `a/`) must not be mistaken for descendants.
    #[test]
    fn descendant_queries_respect_component_boundaries() {
        let inventory = remote(&[
            ("a", EntryKind::Directory, 0, 0),
            ("a-b", EntryKind::Directory, 0, 0),
            ("a-b/x", EntryKind::File, 1, 1),
            ("a/x", EntryKind::File, 1, 1),
            ("b", EntryKind::Directory, 0, 0),
            ("b-c", EntryKind::File, 1, 1),
        ]);
        let snapshot = |relative: &str| {
            deletion_snapshot(
                &inventory.entries[relative],
                &inventory.entries,
                CompareMode::Metadata,
            )
            .unwrap()
        };
        assert!(!snapshot("a").require_mtime, "a has a descendant");
        assert!(!snapshot("a-b").require_mtime);
        assert!(snapshot("b").require_mtime, "b-c is a sibling, not a child");
        assert_eq!(
            remote_subtree(&inventory.entries, "a")
                .iter()
                .map(|entry| entry.relative.as_str())
                .collect::<Vec<_>>(),
            ["a", "a/x"]
        );
        assert_eq!(
            remote_subtree(&inventory.entries, "b")
                .iter()
                .map(|entry| entry.relative.as_str())
                .collect::<Vec<_>>(),
            ["b"]
        );
    }

    /// A case collision the plan will never touch must not fail the run.
    ///
    /// A photo share keeps one `@eaDir` thumbnail directory per image, so a volume that has held
    /// both `Photo.JPG` and `photo.jpg` has two of them; a recycle bin accumulates `Report.pdf` and
    /// `report.pdf` deleted on different days. Every `sync`, `plan`, `status` and `resync` then
    /// failed with `UnsafeRemotePath` naming a path the tool documents as never synchronized, and
    /// `--exclude '#recycle/'` did not help because the check ran before and independently of the
    /// rules. The operator's only remedy was to empty the NAS recycle bin or delete thumbnails.
    #[test]
    fn a_case_collision_among_paths_the_plan_never_touches_is_not_refused() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        for collision in [
            &[
                ("@eaDir", EntryKind::Directory, 0, 0),
                ("@eaDir/Photo.JPG", EntryKind::Directory, 0, 0),
                ("@eaDir/photo.jpg", EntryKind::Directory, 0, 0),
            ][..],
            &[
                ("#recycle", EntryKind::Directory, 0, 0),
                ("#recycle/Report.pdf", EntryKind::File, 1, 1),
                ("#recycle/report.pdf", EntryKind::File, 1, 1),
            ][..],
            // Excluded by an ordinary `--exclude`, which must work here for the same reason.
            &[
                ("cache", EntryKind::Directory, 0, 0),
                ("cache/Data.bin", EntryKind::File, 1, 1),
                ("cache/data.bin", EntryKind::File, 1, 1),
            ][..],
        ] {
            let plan = build_plan(
                &root,
                &local(&[("keep.txt", EntryKind::File, 1, 1_000)]),
                &remote(collision),
                &rules(&["cache/"]),
                &options(false),
            )
            .unwrap_or_else(|error| panic!("{collision:?}: {error}"));
            assert_eq!(plan.uploads.len(), 1);
            assert!(plan.skipped.is_empty(), "{collision:?}");
        }

        // A collision between two paths the plan *would* touch is reported, and left alone.
        let plan = build_plan(
            &root,
            &local(&[]),
            &remote(&[
                ("Payload", EntryKind::Directory, 0, 0),
                ("payload", EntryKind::Directory, 0, 0),
            ]),
            &rules(&["cache/"]),
            &options(false),
        )
        .unwrap();
        assert_eq!(
            skips(&plan),
            [
                ("Payload", "remote-case-collision"),
                ("payload", "remote-case-collision"),
            ]
        );
    }

    #[test]
    fn delete_mode_preserves_excluded_and_managed_paths() {
        let local = local(&[("keep.txt", EntryKind::File, 1, 1_000)]);
        let remote = remote(&[
            ("keep.txt", EntryKind::File, 1, 1),
            ("remove.txt", EntryKind::File, 1, 1),
            ("cache", EntryKind::Directory, 0, 0),
            ("cache/data.bin", EntryKind::File, 1, 1),
            ("@eaDir", EntryKind::Directory, 0, 0),
        ]);
        let plan = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &local,
            &remote,
            &rules(&["cache/data.bin"]),
            &options(true),
        )
        .unwrap();
        assert_eq!(
            plan.post_deletes
                .iter()
                .map(|action| action.relative.as_str())
                .collect::<Vec<_>>(),
            ["remove.txt"]
        );
    }

    #[test]
    fn type_conflict_requires_delete_and_is_ordered_deepest_first() {
        let local = local(&[("node", EntryKind::File, 1, 1_000)]);
        let remote = remote(&[
            ("node", EntryKind::Directory, 0, 0),
            ("node/child", EntryKind::Directory, 0, 0),
            ("node/child/file", EntryKind::File, 1, 1),
        ]);
        let root = RemoteRoot::parse("/share/root").unwrap();
        // ADV-E-4: without `--delete` the conflict is that path's skip, not the run's failure.
        let additive = build_plan(&root, &local, &remote, &rules(&[]), &options(false)).unwrap();
        assert_eq!(skips(&additive), [("node", "type-conflict")]);
        assert!(additive.uploads.is_empty());
        assert!(deleted(&additive).is_empty());
        let plan = build_plan(&root, &local, &remote, &rules(&[]), &options(true)).unwrap();
        assert_eq!(
            plan.pre_deletes
                .iter()
                .map(|action| action.relative.as_str())
                .collect::<Vec<_>>(),
            ["node/child/file", "node/child", "node"]
        );
        assert_eq!(plan.uploads.len(), 1);
    }

    #[test]
    fn refuses_unbounded_or_empty_source_deletion() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let empty_local = local(&[]);
        let remote = remote(&[("only.txt", EntryKind::File, 1, 1)]);
        assert!(matches!(
            build_plan(&root, &empty_local, &remote, &rules(&[]), &options(true)),
            Err(Error::EmptySourceDeletion)
        ));

        let directory_only = local(&[("keep", EntryKind::Directory, 0, 0)]);
        assert!(matches!(
            build_plan(&root, &directory_only, &remote, &rules(&[]), &options(true)),
            Err(Error::EmptySourceDeletion)
        ));

        let local_inventory = local(&[("keep.txt", EntryKind::File, 1, 1_000)]);
        let mut strict = options(true);
        strict.max_delete = 0;
        assert!(matches!(
            build_plan(&root, &local_inventory, &remote, &rules(&[]), &strict),
            Err(Error::DeleteLimit { .. })
        ));
    }

    #[test]
    fn protects_remote_mount_boundaries() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let local_inventory = local(&[("keep.txt", EntryKind::File, 1, 1_000)]);
        let mut remote = remote(&[
            ("keep.txt", EntryKind::File, 1, 1),
            ("archive", EntryKind::Directory, 0, 0),
        ]);
        remote.entries.get_mut("archive").unwrap().mount_point_type = Some("cifs".to_owned());

        let plan = build_plan(
            &root,
            &local_inventory,
            &remote,
            &rules(&[]),
            &options(true),
        )
        .unwrap();
        assert!(plan.post_deletes.is_empty());
        assert_eq!(plan.protected_entries, 1);

        let local_below_mount = local(&[
            ("keep.txt", EntryKind::File, 1, 1_000),
            ("archive/new.txt", EntryKind::File, 1, 1_000),
        ]);
        assert!(matches!(
            build_plan(
                &root,
                &local_below_mount,
                &remote,
                &rules(&[]),
                &options(false)
            ),
            Err(Error::ProtectedConflict(_))
        ));
    }

    #[test]
    fn content_mode_detects_same_size_same_mtime_changes() {
        let mut local = local(&[("same-metadata.bin", EntryKind::File, 4, 3_000)]);
        let mut remote = remote(&[("same-metadata.bin", EntryKind::File, 4, 3)]);
        local
            .entries
            .get_mut("same-metadata.bin")
            .unwrap()
            .content_md5 = Some(digest(1));
        remote
            .entries
            .get_mut("same-metadata.bin")
            .unwrap()
            .content_md5 = Some(digest(2));

        let plan = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &local,
            &remote,
            &rules(&[]),
            &content_options(false, false),
        )
        .unwrap();
        assert_eq!(plan.uploads.len(), 1);
        assert_eq!(plan.unchanged_files, 0);
        assert_eq!(plan.uploads[0].reason, ChangeReason::ContentDiffers);
    }

    /// 3.499 s floors and rounds to 3, so a remote 4 is a change of time. (3.5 s or later would
    /// round to 4 and agree: DSM may have stored it that way.) Content mode settles it by content
    /// (ADV-E-8): equal digests are unchanged; without a remote digest the time difference is named.
    #[test]
    fn content_mode_detects_mtime_only_changes_at_file_station_resolution() {
        let mut local = local(&[("mtime-only.bin", EntryKind::File, 4, 3_499)]);
        let mut remote = remote(&[("mtime-only.bin", EntryKind::File, 4, 4)]);
        local.entries.get_mut("mtime-only.bin").unwrap().content_md5 = Some(digest(6));
        remote
            .entries
            .get_mut("mtime-only.bin")
            .unwrap()
            .content_md5 = Some(digest(6));

        let plan = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &local,
            &remote,
            &rules(&[]),
            &content_options(false, false),
        )
        .unwrap();
        assert!(plan.uploads.is_empty());
        assert_eq!(plan.unchanged_files, 1);

        remote
            .entries
            .get_mut("mtime-only.bin")
            .unwrap()
            .content_md5 = None;
        let plan = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &local,
            &remote,
            &rules(&[]),
            &content_options(false, false),
        )
        .unwrap();
        assert_eq!(plan.uploads.len(), 1);
        assert_eq!(plan.unchanged_files, 0);
        assert_eq!(plan.uploads[0].reason, ChangeReason::MtimeDiffers);
    }

    #[test]
    fn unique_cross_parent_content_match_becomes_non_destructive_server_copy() {
        let mut local = local(&[("new/report.bin", EntryKind::File, COPY, 3_000)]);
        let mut remote = remote(&[("old/report.bin", EntryKind::File, COPY, 3)]);
        local.entries.get_mut("new/report.bin").unwrap().content_md5 = Some(digest(7));
        remote
            .entries
            .get_mut("old/report.bin")
            .unwrap()
            .content_md5 = Some(digest(7));

        let root = RemoteRoot::parse("/share/root").unwrap();
        let additive = build_plan(
            &root,
            &local,
            &remote,
            &rules(&[]),
            &content_options(false, true),
        )
        .unwrap();
        assert!(additive.uploads.is_empty());
        assert_eq!(additive.copies.len(), 1);
        assert!(additive.post_deletes.is_empty());
        assert_eq!(additive.upload_bytes, 0);

        let mirror = build_plan(
            &root,
            &local,
            &remote,
            &rules(&[]),
            &content_options(true, true),
        )
        .unwrap();
        assert_eq!(mirror.copies.len(), 1);
        assert_eq!(mirror.post_deletes.len(), 1);
        assert_eq!(mirror.post_deletes[0].relative, "old/report.bin");
        let guard = mirror.post_deletes[0].destination_guard.as_ref().unwrap();
        assert_eq!(guard.remote_path, "/share/root/new/report.bin");
        assert_eq!(guard.expected_size, COPY);
        assert_eq!(guard.expected_mtime_seconds, 3);
        assert_eq!(guard.local.relative, "new/report.bin");

        // With Rename but nothing showing the old file's local copy was moved away, a run without
        // `--delete` keeps the old file as the archive it may be: still the verified copy.
        let kept = build_plan(
            &root,
            &local,
            &remote,
            &rules(&[]),
            &with_rename(content_options(false, true)),
        )
        .unwrap();
        assert_eq!(kept.copies.len(), 1);
        assert!(kept.moves.is_empty());
        // A mirror deletes the old path anyway: the move replaces the copy and the deletion.
        let moved = build_plan(
            &root,
            &local,
            &remote,
            &rules(&[]),
            &with_rename(content_options(true, true)),
        )
        .unwrap();
        assert!(moved.copies.is_empty());
        assert!(moved.uploads.is_empty());
        assert!(moved.post_deletes.is_empty());
        assert_eq!(moved.moves.len(), 1);
        assert_eq!(moved.moves[0].from_relative, "old/report.bin");
        assert_eq!(moved.moves[0].steps.as_str(), "move");
        assert_eq!(moved.moves[0].tier, MoveTier::Content);
    }

    #[test]
    fn a_small_cross_parent_move_is_uploaded_without_reading_its_old_copy() {
        let small = COPY - 1;
        let mut local = local(&[("new/report.bin", EntryKind::File, small, 3_000)]);
        let mut remote = remote(&[("old/report.bin", EntryKind::File, small, 3)]);
        local.entries.get_mut("new/report.bin").unwrap().content_md5 = Some(digest(7));

        // The remote-only file is not downloaded for a copy it could only make slower.
        let (comparison, strong) =
            select_plan_digests(&local, &remote, &rules(&[]), true, false, &[]);
        assert!(comparison.is_empty());
        assert!(strong.is_empty());

        // Even with its strong fingerprint in hand, the plan uploads.
        remote
            .entries
            .get_mut("old/report.bin")
            .unwrap()
            .content_md5 = Some(digest(7));
        let plan = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &local,
            &remote,
            &rules(&[]),
            &content_options(false, true),
        )
        .unwrap();
        assert_eq!(plan.uploads.len(), 1);
        assert_eq!(plan.upload_bytes, small);
        assert!(plan.copies.is_empty());

        // A mirror still guards the deletion of the old path with a strong fingerprint.
        let (_, strong) = select_plan_digests(&local, &remote, &rules(&[]), true, true, &[]);
        assert_eq!(strong, BTreeSet::from(["old/report.bin".to_owned()]));

        // A mirror with Rename moves a small file too: proven by the server-side MD5 alone, which
        // is the one digest asked for it, and never downloaded.
        let moving = with_rename(content_options(true, true));
        let proof = select_move_proof_digests(&local, &remote, &rules(&[]), moving.moves());
        assert_eq!(proof.remote, BTreeSet::from(["old/report.bin".to_owned()]));
        let moved = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &local,
            &remote,
            &rules(&[]),
            &moving,
        )
        .unwrap();
        assert!(moved.uploads.is_empty());
        assert_eq!(moved.moves.len(), 1);
        assert_eq!(moved.upload_bytes, 0);
    }

    #[test]
    fn server_copy_candidate_with_wrong_mtime_keeps_upload_fallback() {
        let mut local = local(&[("new/report.bin", EntryKind::File, COPY, 3_000)]);
        let mut remote = remote(&[("old/report.bin", EntryKind::File, COPY, 2)]);
        local.entries.get_mut("new/report.bin").unwrap().content_md5 = Some(digest(7));
        remote
            .entries
            .get_mut("old/report.bin")
            .unwrap()
            .content_md5 = Some(digest(7));

        let plan = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &local,
            &remote,
            &rules(&[]),
            &content_options(false, true),
        )
        .unwrap();
        assert_eq!(plan.uploads.len(), 1);
        assert!(plan.copies.is_empty());

        // With Rename, content mode proves the content and the time only ranks: a move. The
        // metadata modes require an agreeing time, so there the file is uploaded.
        let root = RemoteRoot::parse("/share/root").unwrap();
        let moved = build_plan(
            &root,
            &local,
            &remote,
            &rules(&[]),
            &with_rename(content_options(true, true)),
        )
        .unwrap();
        assert_eq!(moved.moves.len(), 1);
        let metadata = build_plan(
            &root,
            &local,
            &remote,
            &rules(&[]),
            &with_rename(PlanOptions {
                server_copy: true,
                ..options(true)
            }),
        )
        .unwrap();
        assert!(metadata.moves.is_empty());
        assert!(metadata.move_fallbacks.is_empty(), "no candidate at all");
        assert_eq!(metadata.uploads.len(), 1);
    }

    #[test]
    fn basename_change_keeps_verified_upload_fallback() {
        let mut local = local(&[("folder/new.bin", EntryKind::File, COPY, 3_000)]);
        let mut remote = remote(&[("folder/old.bin", EntryKind::File, COPY, 3)]);
        local.entries.get_mut("folder/new.bin").unwrap().content_md5 = Some(digest(4));
        remote
            .entries
            .get_mut("folder/old.bin")
            .unwrap()
            .content_md5 = Some(digest(4));

        let plan = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &local,
            &remote,
            &rules(&[]),
            &content_options(false, true),
        )
        .unwrap();
        assert_eq!(plan.uploads.len(), 1);
        assert!(plan.copies.is_empty());

        // A copy cannot change the basename; with Rename, a mirror carries the rename in place.
        let renamed = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &local,
            &remote,
            &rules(&[]),
            &with_rename(content_options(true, true)),
        )
        .unwrap();
        assert!(renamed.uploads.is_empty());
        assert_eq!(
            renamed.moves[0].steps,
            MoveSteps::Rename {
                new_name: "new.bin".to_owned()
            }
        );
    }

    #[test]
    fn duplicate_content_matches_keep_verified_upload_fallback() {
        let mut local = local(&[("new/report.bin", EntryKind::File, COPY, 3_000)]);
        let mut remote = remote(&[
            ("old-a/report.bin", EntryKind::File, COPY, 3),
            ("old-b/report.bin", EntryKind::File, COPY, 3),
        ]);
        local.entries.get_mut("new/report.bin").unwrap().content_md5 = Some(digest(9));
        for entry in remote.entries.values_mut() {
            entry.content_md5 = Some(digest(9));
        }

        let plan = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &local,
            &remote,
            &rules(&[]),
            &content_options(false, true),
        )
        .unwrap();
        assert_eq!(plan.uploads.len(), 1);
        assert!(plan.copies.is_empty());

        // Two candidates proven equal hold the same bytes, so a mirror's move is not ambiguous: the
        // first in path order is moved, and the other is deleted.
        let moved = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &local,
            &remote,
            &rules(&[]),
            &with_rename(content_options(true, true)),
        )
        .unwrap();
        assert!(moved.uploads.is_empty());
        assert_eq!(moved.moves.len(), 1);
        assert_eq!(moved.moves[0].from_relative, "old-a/report.bin");
    }

    #[test]
    fn same_digest_with_different_size_is_never_reused() {
        let mut local = local(&[("new/report.bin", EntryKind::File, COPY + 1, 3_000)]);
        let mut remote = remote(&[("old/report.bin", EntryKind::File, COPY, 3)]);
        local.entries.get_mut("new/report.bin").unwrap().content_md5 = Some(digest(3));
        remote
            .entries
            .get_mut("old/report.bin")
            .unwrap()
            .content_md5 = Some(digest(3));

        let plan = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &local,
            &remote,
            &rules(&[]),
            &content_options(false, true),
        )
        .unwrap();
        assert_eq!(plan.uploads.len(), 1);
        assert!(plan.copies.is_empty());

        // Nor moved: a candidate has the new file's size.
        let moving = with_rename(content_options(false, true));
        assert!(
            select_move_proof_digests(&local, &remote, &rules(&[]), moving.moves())
                .remote
                .is_empty()
        );
        let unmoved = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &local,
            &remote,
            &rules(&[]),
            &moving,
        )
        .unwrap();
        assert!(unmoved.moves.is_empty());
        assert!(unmoved.move_fallbacks.is_empty());
    }

    #[test]
    fn unavailable_copy_api_does_not_require_remote_only_hashes() {
        let mut local = local(&[("new/report.bin", EntryKind::File, COPY, 3_000)]);
        let remote = remote(&[("old/report.bin", EntryKind::File, COPY, 1)]);
        local.entries.get_mut("new/report.bin").unwrap().content_md5 = Some(digest(4));

        let plan = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &local,
            &remote,
            &rules(&[]),
            &content_options(false, false),
        )
        .unwrap();
        assert_eq!(plan.uploads.len(), 1);
        assert!(plan.copies.is_empty());
    }

    #[test]
    fn remote_hash_selection_is_minimal_and_protection_aware() {
        let local = local(&[
            ("same.bin", EntryKind::File, COPY, 1_000),
            ("new/report.bin", EntryKind::File, COPY, 1_000),
            ("ignored.bin", EntryKind::File, COPY, 1_000),
        ]);
        let remote = remote(&[
            ("same.bin", EntryKind::File, COPY, 1),
            ("old/report.bin", EntryKind::File, COPY, 1),
            ("ignored.bin", EntryKind::File, COPY, 1),
            ("other/report.bin", EntryKind::File, 9, 1),
            ("@eaDir/report.bin", EntryKind::File, COPY, 1),
        ]);
        let ignore = rules(&["ignored.bin"]);

        assert_eq!(
            select_remote_content_hashes(&local, &remote, &ignore, false),
            BTreeSet::from(["same.bin".to_owned()])
        );
        assert_eq!(
            select_remote_content_hashes(&local, &remote, &ignore, true),
            BTreeSet::from(["old/report.bin".to_owned(), "same.bin".to_owned()])
        );
        assert_eq!(
            select_remote_content_hashes_for_plan(&local, &remote, &ignore, false, true),
            BTreeSet::from([
                "old/report.bin".to_owned(),
                "other/report.bin".to_owned(),
                "same.bin".to_owned()
            ])
        );
    }

    #[test]
    fn missing_share_root_is_not_created_but_a_missing_subdirectory_is() {
        let local = local(&[("payload.bin", EntryKind::File, 4, 1_000)]);
        let mut missing_remote = remote(&[]);
        missing_remote.root_exists = false;

        assert!(matches!(
            build_plan(
                &RemoteRoot::parse("/share").unwrap(),
                &local,
                &missing_remote,
                &rules(&[]),
                &options(false),
            ),
            Err(Error::ShareNotWritable(share)) if share == "share"
        ));

        let plan = build_plan(
            &RemoteRoot::parse("/share/new-root").unwrap(),
            &local,
            &missing_remote,
            &rules(&[]),
            &options(false),
        )
        .unwrap();
        assert_eq!(
            plan.creates
                .iter()
                .map(|action| (action.relative.as_str(), action.remote_path.as_str()))
                .collect::<Vec<_>>(),
            [("", "/share/new-root")]
        );
        assert_eq!(plan.creates[0].reason, ChangeReason::MissingRemote);
        assert_eq!(plan.uploads[0].remote_path, "/share/new-root/payload.bin");
    }

    #[test]
    fn content_mode_mirror_delete_requires_a_plan_time_remote_digest() {
        let mut local = local(&[("keep.bin", EntryKind::File, 4, 1_000)]);
        local.entries.get_mut("keep.bin").unwrap().content_md5 = Some(digest(1));
        let mut remote = remote(&[
            ("extra.bin", EntryKind::File, 4, 1),
            ("keep.bin", EntryKind::File, 4, 1),
        ]);
        remote.entries.get_mut("keep.bin").unwrap().content_md5 = Some(digest(1));

        let error = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &local,
            &remote,
            &rules(&[]),
            &content_options(true, false),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            Error::Message(message)
                if message.contains("plan-time MD5/CRC32/SHA-256 fingerprint")
                    && message.contains("/share/root/extra.bin")
        ));
    }

    #[test]
    fn server_copy_planning_fails_closed_without_a_local_digest() {
        let local = local(&[("new/report.bin", EntryKind::File, 4, 1_000)]);

        assert!(matches!(
            build_plan(
                &RemoteRoot::parse("/share/root").unwrap(),
                &local,
                &remote(&[]),
                &rules(&[]),
                &content_options(false, true),
            ),
            Err(Error::Message(message))
                if message == "content comparison requires every local file digest"
        ));
    }
}

#[cfg(test)]
mod status_tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    fn root() -> RemoteRoot {
        RemoteRoot::parse("/share/root").unwrap()
    }

    fn local(entries: &[(&str, EntryKind, u64, i64)]) -> LocalInventory {
        LocalInventory {
            root: PathBuf::from("/source"),
            entries: entries
                .iter()
                .map(|(relative, kind, size, mtime_ms)| {
                    (
                        (*relative).to_owned(),
                        LocalEntry {
                            relative: (*relative).to_owned(),
                            full_path: PathBuf::from(relative),
                            kind: *kind,
                            size: *size,
                            mtime_ms: *mtime_ms,
                            identity: Default::default(),
                            times: Default::default(),
                            content_md5: None,
                        },
                    )
                })
                .collect(),
            skipped: Vec::new(),
        }
    }

    fn remote(entries: &[(&str, EntryKind, u64, i64)]) -> RemoteInventory {
        RemoteInventory {
            root_exists: true,
            entries: entries
                .iter()
                .map(|(relative, kind, size, mtime_seconds)| {
                    (
                        (*relative).to_owned(),
                        RemoteEntry {
                            relative: (*relative).to_owned(),
                            remote_path: format!("/share/root/{relative}"),
                            kind: *kind,
                            size: *size,
                            mtime_seconds: *mtime_seconds,
                            ctime_seconds: None,
                            crtime_seconds: None,
                            digest_nas_time: None,
                            mount_point_type: None,
                            content_md5: None,
                        },
                    )
                })
                .collect::<BTreeMap<_, _>>(),
        }
    }

    fn rules(patterns: &[&str]) -> IgnoreRules {
        let root = std::env::temp_dir().join(format!("sdsync-status-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        IgnoreRules::build(
            &root,
            &patterns
                .iter()
                .map(|value| (*value).to_owned())
                .collect::<Vec<_>>(),
        )
        .unwrap()
    }

    fn query(scope: &Scope) -> StatusQuery<'_> {
        StatusQuery {
            local_complete: true,
            remote_complete: true,
            scope,
            compare: CompareMode::Metadata,
            filter: None,
            states: StateFilter::All,
            include_excluded: false,
            limit: STATUS_PAGE_SIZE_DEFAULT,
            cursor: None,
        }
    }

    fn page(
        local: &LocalInventory,
        remote: &RemoteInventory,
        query: &StatusQuery<'_>,
    ) -> StatusPage {
        build_status_page(&root(), local, remote, &BTreeSet::new(), &rules(&[]), query).unwrap()
    }

    fn states(page: &StatusPage) -> Vec<(&str, StateKind)> {
        page.entries
            .iter()
            .map(|entry| (entry.relative.as_str(), entry.state.kind()))
            .collect()
    }

    fn names(page: &StatusPage) -> Vec<&str> {
        page.entries
            .iter()
            .map(|entry| entry.relative.as_str())
            .collect()
    }

    /// A truncated local walk must not turn in-sync files into `remote-only` rows.
    ///
    /// Six identical in-sync pairs with the local side truncated to three produced three
    /// `remote-only` rows and counted all three as needing attention — and `RemoteOnly` documents
    /// itself as "present remotely, absent locally; removed only by a mirror run", so the dashboard
    /// told the operator that a mirror run would delete files that were present locally and
    /// identical. Truncation makes `in_sync_files` a floor and `remote_only_entries` an *over*count,
    /// which is why one notice claiming every total was a lower bound was false for exactly the
    /// totals truncation inflates.
    #[test]
    fn a_truncated_local_walk_produces_no_remote_only_rows() {
        // The local side records milliseconds and the remote side whole seconds, so an in-sync
        // pair is 1_000 against 1.
        let locals = [
            ("a.txt", EntryKind::File, 1_u64, 1_000_i64),
            ("b.txt", EntryKind::File, 1, 1_000),
            ("c.txt", EntryKind::File, 1, 1_000),
        ];
        let remotes = [
            ("a.txt", EntryKind::File, 1_u64, 1_i64),
            ("b.txt", EntryKind::File, 1, 1),
            ("c.txt", EntryKind::File, 1, 1),
        ];
        // The local walk stopped after the first entry; the remote walk saw all three.
        let truncated_local = local(&locals[..1]);
        let whole_remote = remote(&remotes);
        let scope = Scope::root();

        let page = page(
            &truncated_local,
            &whole_remote,
            &StatusQuery {
                local_complete: false,
                ..query(&scope)
            },
        );

        assert!(
            !states(&page)
                .iter()
                .any(|(_, kind)| *kind == StateKind::RemoteOnly),
            "presence alone cannot decide remote-only when the local walk was truncated: {:?}",
            states(&page)
        );
        assert_eq!(page.stats.remote_only_entries, 0);
        assert_eq!(page.stats.not_compared_entries, 2);
        assert_eq!(page.stats.in_sync_files, 1);
        // The two unclassifiable entries are not counted as needing attention, which is the number
        // the dashboard renders with a "+" after it.
        assert_eq!(page.stats.attention_entries, 0);
    }

    /// The mirror image: a truncated remote walk must not turn in-sync files into `missing-remote`.
    #[test]
    fn a_truncated_remote_walk_produces_no_missing_remote_rows() {
        let whole_local = local(&[
            ("a.txt", EntryKind::File, 1, 1_000),
            ("b.txt", EntryKind::File, 1, 1_000),
        ]);
        let truncated_remote = remote(&[("a.txt", EntryKind::File, 1, 1)]);
        let scope = Scope::root();

        let page = page(
            &whole_local,
            &truncated_remote,
            &StatusQuery {
                remote_complete: false,
                ..query(&scope)
            },
        );

        assert_eq!(page.stats.missing_remote_files, 0);
        assert_eq!(page.stats.not_compared_entries, 1);
        assert_eq!(page.stats.attention_entries, 0);
    }

    /// With both walks complete, absence is evidence again and nothing changes.
    #[test]
    fn a_complete_pair_of_walks_still_reports_remote_only_and_missing_remote() {
        let scope = Scope::root();
        let page = page(
            &local(&[("only-local.txt", EntryKind::File, 1, 1)]),
            &remote(&[("only-remote.txt", EntryKind::File, 1, 1)]),
            &query(&scope),
        );

        assert_eq!(page.stats.not_compared_entries, 0);
        assert_eq!(page.stats.missing_remote_files, 1);
        assert_eq!(page.stats.remote_only_entries, 1);
        assert_eq!(page.stats.attention_entries, 2);
    }

    // --- Scope ------------------------------------------------------------

    #[test]
    fn scope_parse_normalizes_surrounding_slashes_and_accepts_the_empty_root() {
        assert!(Scope::parse("").unwrap().is_root());
        assert!(Scope::parse("/").unwrap().is_root());
        assert_eq!(Scope::parse("docs").unwrap().single().unwrap(), "docs");
        assert_eq!(Scope::parse("/docs/").unwrap().single().unwrap(), "docs");
        assert_eq!(
            Scope::parse("docs/q3/a.txt").unwrap().single().unwrap(),
            "docs/q3/a.txt"
        );
    }

    #[test]
    fn scope_parse_rejects_traversal_backslashes_and_dsm_managed_names() {
        for value in [
            "../escape",
            "docs/../..",
            "docs/./here",
            "a\\b",
            "@eaDir",
            "#recycle/x",
        ] {
            assert!(
                Scope::parse(value).is_err(),
                "scope {value:?} should have been rejected"
            );
        }
    }

    #[test]
    fn scope_matches_only_on_component_boundaries() {
        let scope = Scope::parse("docs").unwrap();
        assert!(scope.matches("docs"));
        assert!(scope.matches("docs/a.txt"));
        assert!(scope.matches("docs/deep/b.txt"));
        // Component-wise: a sibling that merely starts with the same letters is out of scope.
        assert!(!scope.matches("docsets"));
        assert!(!scope.matches("docsets/a.txt"));
        assert!(!scope.matches("other"));
    }

    #[test]
    fn a_file_scope_matches_itself_and_nothing_else() {
        let scope = Scope::parse("docs/a.txt").unwrap();
        assert!(scope.matches("docs/a.txt"));
        assert!(!scope.matches("docs"));
        assert!(!scope.matches("docs/b.txt"));
    }

    #[test]
    fn the_root_scope_matches_everything() {
        let scope = Scope::root();
        assert!(scope.matches(""));
        assert!(scope.matches("anything/at/all"));
        assert!(!scope.is_ancestor_of_scope("anything"));
    }

    #[test]
    fn ancestors_of_a_scope_are_recognized_but_are_not_in_scope() {
        let scope = Scope::parse("a/b/c.txt").unwrap();
        for ancestor in ["", "a", "a/b"] {
            assert!(
                scope.is_ancestor_of_scope(ancestor),
                "{ancestor:?} should be an ancestor of the scope"
            );
            assert!(
                !scope.matches(ancestor),
                "{ancestor:?} is an ancestor and must not be in scope"
            );
        }
        assert!(!scope.is_ancestor_of_scope("a/b/c.txt"));
        assert!(!scope.is_ancestor_of_scope("a/z"));
    }

    // --- Force ------------------------------------------------------------

    #[test]
    fn force_reports_forced_without_consulting_size_or_time() {
        let identical_local = LocalEntry {
            relative: "a.txt".to_owned(),
            full_path: PathBuf::from("a.txt"),
            kind: EntryKind::File,
            size: 10,
            mtime_ms: 5_000,
            identity: Default::default(),
            times: Default::default(),
            content_md5: None,
        };
        let identical_remote = RemoteEntry {
            relative: "a.txt".to_owned(),
            remote_path: "/share/root/a.txt".to_owned(),
            kind: EntryKind::File,
            size: 10,
            mtime_seconds: 5,
            ctime_seconds: None,
            crtime_seconds: None,
            digest_nas_time: None,
            mount_point_type: None,
            content_md5: None,
        };
        // Byte-for-byte identical under every other mode.
        assert_eq!(
            compare_files(&identical_local, &identical_remote, CompareMode::Metadata),
            None
        );
        assert_eq!(
            compare_files(&identical_local, &identical_remote, CompareMode::Force),
            Some(ChangeReason::Forced)
        );

        // A differing pair still reports Forced, never a difference force never looked for.
        let bigger = LocalEntry {
            size: 99,
            ..identical_local.clone()
        };
        assert_eq!(
            compare_files(&bigger, &identical_remote, CompareMode::Force),
            Some(ChangeReason::Forced)
        );
    }

    #[test]
    fn force_keeps_content_grade_deletion_guards() {
        // The guard must not weaken as a side effect of a flag that was about uploading.
        assert!(CompareMode::Content.requires_deletion_digest());
        assert!(CompareMode::Force.requires_deletion_digest());
        assert!(!CompareMode::Metadata.requires_deletion_digest());
        assert!(!CompareMode::SizeOnly.requires_deletion_digest());
    }

    #[test]
    fn a_forced_mirror_refuses_to_delete_without_a_plan_time_digest() {
        let local = local(&[("keep.txt", EntryKind::File, 1, 1_000)]);
        let remote = remote(&[
            ("keep.txt", EntryKind::File, 1, 1),
            ("gone.txt", EntryKind::File, 4, 2),
        ]);
        let error = build_plan(
            &root(),
            &local,
            &remote,
            &rules(&[]),
            &PlanOptions {
                delete: true,
                allow_empty_source: false,
                max_delete: 100,
                compare: CompareMode::Force,
                server_copy: false,
                server_rename: false,
                rename_evidence: Default::default(),
                scope: Scope::root(),
            },
        )
        .unwrap_err();
        assert!(
            matches!(&error, Error::Message(message) if message.contains("fingerprint")),
            "forced mirror deletion must fail closed without a digest, got {error:?}"
        );
    }

    #[test]
    fn the_deletion_guard_selection_covers_only_delete_candidates() {
        let local = local(&[("keep.txt", EntryKind::File, 1, 1_000)]);
        let remote = remote(&[
            ("keep.txt", EntryKind::File, 1, 1),
            ("gone.txt", EntryKind::File, 4, 2),
            ("also-gone.txt", EntryKind::File, 4, 2),
        ]);
        let selected = select_deletion_guard_hashes(&local, &remote, &rules(&[]));
        assert_eq!(
            selected.iter().map(String::as_str).collect::<Vec<_>>(),
            ["also-gone.txt", "gone.txt"]
        );
    }

    #[test]
    fn forced_uploads_carry_a_reason_that_names_the_overwrite() {
        assert_eq!(ChangeReason::Forced.as_str(), "forced");
        assert!(ChangeReason::Forced.detail().contains("overwrites"));

        let local = local(&[("a.txt", EntryKind::File, 10, 5_000)]);
        let remote = remote(&[("a.txt", EntryKind::File, 10, 5)]);
        let plan = build_plan(
            &root(),
            &local,
            &remote,
            &rules(&[]),
            &PlanOptions {
                delete: false,
                allow_empty_source: false,
                max_delete: 100,
                compare: CompareMode::Force,
                server_copy: false,
                server_rename: false,
                rename_evidence: Default::default(),
                scope: Scope::root(),
            },
        )
        .unwrap();
        assert_eq!(plan.uploads.len(), 1);
        assert_eq!(plan.uploads[0].reason, ChangeReason::Forced);
        assert_eq!(plan.unchanged_files, 0);
        assert_eq!(plan.upload_bytes, 10);
    }

    // --- Per-entry classification ----------------------------------------

    #[test]
    fn every_status_state_is_reported_from_the_same_comparison_the_planner_uses() {
        let local = local(&[
            ("dir", EntryKind::Directory, 0, 0),
            ("same.txt", EntryKind::File, 4, 3_500),
            ("changed.txt", EntryKind::File, 4, 5_000),
            ("new.txt", EntryKind::File, 3, 2_000),
            ("conflict", EntryKind::Directory, 0, 0),
        ]);
        let remote = remote(&[
            ("dir", EntryKind::Directory, 0, 0),
            ("same.txt", EntryKind::File, 4, 3),
            ("changed.txt", EntryKind::File, 4, 4),
            ("extra.txt", EntryKind::File, 1, 1),
            ("conflict", EntryKind::File, 7, 9),
        ]);
        let scope = Scope::root();
        let page = page(&local, &remote, &query(&scope));

        assert_eq!(
            states(&page),
            [
                ("changed.txt", StateKind::Differs),
                ("conflict", StateKind::TypeConflict),
                ("dir", StateKind::InSync),
                ("extra.txt", StateKind::RemoteOnly),
                ("new.txt", StateKind::MissingRemote),
                ("same.txt", StateKind::InSync),
            ]
        );

        let changed = page
            .entries
            .iter()
            .find(|entry| entry.relative == "changed.txt")
            .unwrap();
        assert_eq!(
            changed.state,
            StatusState::Differs(ChangeReason::MtimeDiffers)
        );
        assert_eq!(changed.local.unwrap().size, 4);
        assert_eq!(changed.remote.unwrap().mtime_seconds, 4);
        assert_eq!(changed.remote_path, "/share/root/changed.txt");
    }

    #[test]
    fn a_type_conflict_names_both_sides() {
        let local = local(&[("conflict", EntryKind::Directory, 0, 0)]);
        let remote = remote(&[("conflict", EntryKind::File, 7, 9)]);
        let scope = Scope::root();
        let page = page(&local, &remote, &query(&scope));
        assert_eq!(
            page.entries[0].state,
            StatusState::TypeConflict {
                local_kind: EntryKind::Directory,
                remote_kind: EntryKind::File,
            }
        );
        assert_eq!(page.stats.type_conflicts, 1);
    }

    #[test]
    fn a_missing_remote_entry_still_carries_the_path_it_would_occupy() {
        let local = local(&[("deep/new.txt", EntryKind::File, 3, 2_000)]);
        let remote = remote(&[]);
        let scope = Scope::root();
        let page = page(&local, &remote, &query(&scope));
        let entry = page
            .entries
            .iter()
            .find(|entry| entry.relative == "deep/new.txt")
            .unwrap();
        assert_eq!(entry.remote_path, "/share/root/deep/new.txt");
        assert_eq!(entry.state, StatusState::MissingRemote);
        assert!(entry.remote.is_none());
    }

    #[test]
    fn the_reported_reason_tracks_the_compare_mode() {
        let local = local(&[("a.txt", EntryKind::File, 4, 5_000)]);
        let remote = remote(&[("a.txt", EntryKind::File, 4, 4)]);
        let scope = Scope::root();

        // Size-only never inspects the differing mtime, so it reports equality.
        let size_only = page(
            &local,
            &remote,
            &StatusQuery {
                compare: CompareMode::SizeOnly,
                ..query(&scope)
            },
        );
        assert_eq!(size_only.entries[0].state, StatusState::InSync);

        let metadata = page(&local, &remote, &query(&scope));
        assert_eq!(
            metadata.entries[0].state,
            StatusState::Differs(ChangeReason::MtimeDiffers)
        );
    }

    #[test]
    fn a_protected_remote_entry_reports_why_it_is_excluded() {
        let local = local(&[]);
        let mut remote = remote(&[("mounted", EntryKind::Directory, 0, 0)]);
        remote.entries.get_mut("mounted").unwrap().mount_point_type = Some("cifs".to_owned());
        let scope = Scope::root();
        let page = page(&local, &remote, &query(&scope));
        assert_eq!(
            page.entries[0].state,
            StatusState::Excluded(ExclusionCause::MountBoundary)
        );
        assert_eq!(page.stats.excluded_entries, 1);
    }

    /// L-1: a local file beneath a NAS link or mount point is never compared or written, so its
    /// row says so (`mount-boundary`) rather than `missing-remote`, which offered a Re-upload
    /// through the link.
    #[test]
    fn a_local_entry_beneath_a_nas_link_is_excluded_not_missing() {
        let local = local(&[
            ("backup-link", EntryKind::Directory, 0, 0),
            ("backup-link/sub", EntryKind::Directory, 0, 0),
            ("backup-link/sub/file.txt", EntryKind::File, 1, 1_000),
            ("plain.txt", EntryKind::File, 1, 1_000),
        ]);
        let mut remote = remote(&[("backup-link", EntryKind::Directory, 0, 0)]);
        remote
            .entries
            .get_mut("backup-link")
            .unwrap()
            .mount_point_type = Some(crate::api::LINKED_ENTRY_MOUNT_TYPE.to_owned());
        let scope = Scope::root();
        let page = page(&local, &remote, &query(&scope));
        assert_eq!(
            states(&page),
            [
                ("backup-link", StateKind::Excluded),
                ("backup-link/sub", StateKind::Excluded),
                ("backup-link/sub/file.txt", StateKind::Excluded),
                ("plain.txt", StateKind::MissingRemote),
            ]
        );
        assert!(
            page.entries[..3]
                .iter()
                .all(|entry| entry.state == StatusState::Excluded(ExclusionCause::MountBoundary))
        );
        assert_eq!(page.stats.missing_remote_files, 1);
    }

    #[test]
    fn requested_excluded_paths_are_listed_with_their_cause() {
        let excluded: BTreeSet<String> = ["cache/big.tmp".to_owned(), "@eaDir".to_owned()]
            .into_iter()
            .collect();
        let scope = Scope::root();
        let page = build_status_page(
            &root(),
            &local(&[]),
            &remote(&[]),
            &excluded,
            &rules(&[]),
            &StatusQuery {
                include_excluded: true,
                ..query(&scope)
            },
        )
        .unwrap();
        assert_eq!(
            states(&page),
            [
                ("@eaDir", StateKind::Excluded),
                ("cache/big.tmp", StateKind::Excluded),
            ]
        );
        assert_eq!(
            page.entries[0].state,
            StatusState::Excluded(ExclusionCause::DsmManaged)
        );
        assert_eq!(
            page.entries[1].state,
            StatusState::Excluded(ExclusionCause::IgnoreRule)
        );
    }

    #[test]
    fn excluded_paths_stay_hidden_unless_they_are_requested() {
        let excluded: BTreeSet<String> = ["cache/big.tmp".to_owned()].into_iter().collect();
        let scope = Scope::root();
        let page = build_status_page(
            &root(),
            &local(&[]),
            &remote(&[]),
            &excluded,
            &rules(&[]),
            &query(&scope),
        )
        .unwrap();
        assert!(page.entries.is_empty());
    }

    // --- Scoping the listing ---------------------------------------------

    #[test]
    fn a_directory_scope_lists_only_its_subtree() {
        let local = local(&[
            ("docs", EntryKind::Directory, 0, 0),
            ("docs/a.txt", EntryKind::File, 1, 1_000),
            ("docs/deep/b.txt", EntryKind::File, 1, 1_000),
            ("other/c.txt", EntryKind::File, 1, 1_000),
        ]);
        let remote = remote(&[]);
        let scope = Scope::parse("docs").unwrap();
        let page = page(&local, &remote, &query(&scope));
        assert_eq!(names(&page), ["docs", "docs/a.txt", "docs/deep/b.txt"]);
        assert_eq!(page.scope, "docs");
    }

    #[test]
    fn a_file_scope_lists_exactly_one_row_and_omits_its_parents() {
        let local = local(&[
            ("docs", EntryKind::Directory, 0, 0),
            ("docs/a.txt", EntryKind::File, 1, 1_000),
            ("docs/b.txt", EntryKind::File, 1, 1_000),
        ]);
        let remote = remote(&[]);
        let scope = Scope::parse("docs/a.txt").unwrap();
        let page = page(&local, &remote, &query(&scope));
        assert_eq!(names(&page), ["docs/a.txt"]);
        // The parent was scanned so a scoped plan could create it, but it is not in scope and
        // must not appear in the listing or the totals.
        assert_eq!(page.stats.total_entries, 1);
        assert_eq!(page.stats.directories, 0);
    }

    #[test]
    fn a_scoped_listing_ignores_remote_entries_outside_the_scope() {
        let local = local(&[("docs/a.txt", EntryKind::File, 1, 1_000)]);
        let remote = remote(&[
            ("docs/a.txt", EntryKind::File, 1, 1),
            ("elsewhere/orphan.txt", EntryKind::File, 5, 5),
        ]);
        let scope = Scope::parse("docs").unwrap();
        let page = page(&local, &remote, &query(&scope));
        assert_eq!(names(&page), ["docs/a.txt"]);
        assert_eq!(page.stats.remote_only_entries, 0);
    }

    // --- Stats ------------------------------------------------------------

    #[test]
    fn stats_agree_with_the_plan_built_from_the_same_inventories() {
        let local = local(&[
            ("dir", EntryKind::Directory, 0, 0),
            ("same.txt", EntryKind::File, 4, 3_500),
            ("changed.txt", EntryKind::File, 40, 5_000),
            ("new.txt", EntryKind::File, 300, 2_000),
        ]);
        let remote = remote(&[
            ("dir", EntryKind::Directory, 0, 0),
            ("same.txt", EntryKind::File, 4, 3),
            ("changed.txt", EntryKind::File, 40, 4),
            ("extra.txt", EntryKind::File, 1, 1),
        ]);
        let scope = Scope::root();
        let page = page(&local, &remote, &query(&scope));
        let plan = build_plan(
            &root(),
            &local,
            &remote,
            &rules(&[]),
            &PlanOptions {
                delete: true,
                allow_empty_source: false,
                max_delete: 100,
                compare: CompareMode::Metadata,
                server_copy: false,
                server_rename: false,
                rename_evidence: Default::default(),
                scope: Scope::root(),
            },
        )
        .unwrap();

        // The two must never drift: they answer the same question from the same comparison.
        assert_eq!(page.stats.in_sync_files, plan.unchanged_files);
        assert_eq!(page.stats.transfer_bytes, plan.upload_bytes);
        assert_eq!(
            page.stats.differing_files + page.stats.missing_remote_files,
            plan.uploads.len()
        );
        assert_eq!(page.stats.remote_only_entries, plan.delete_count());
        assert_eq!(page.stats.transfer_bytes, 340);
        assert_eq!(page.stats.in_sync_bytes, 4);
    }

    #[test]
    fn filters_narrow_the_rows_but_never_the_totals() {
        let local = local(&[
            ("same.txt", EntryKind::File, 4, 3_500),
            ("changed.txt", EntryKind::File, 40, 5_000),
        ]);
        let remote = remote(&[
            ("same.txt", EntryKind::File, 4, 3),
            ("changed.txt", EntryKind::File, 40, 4),
        ]);
        let scope = Scope::root();
        let page = page(
            &local,
            &remote,
            &StatusQuery {
                states: StateFilter::Only(vec![StateKind::Differs]),
                ..query(&scope)
            },
        );
        assert_eq!(states(&page), [("changed.txt", StateKind::Differs)]);
        // A caller showing only the differing row still learns what sits behind it.
        assert_eq!(page.stats.in_sync_files, 1);
        assert_eq!(page.stats.differing_files, 1);
        assert_eq!(page.stats.total_entries, 2);
    }

    #[test]
    fn the_attention_set_is_the_states_that_need_action() {
        assert_eq!(
            StateKind::ATTENTION,
            &[
                StateKind::TypeConflict,
                StateKind::MissingRemote,
                StateKind::Differs,
                StateKind::RemoteOnly,
            ]
        );
        assert!(StateKind::TypeConflict.needs_attention());
        assert!(StateKind::MissingRemote.needs_attention());
        assert!(StateKind::Differs.needs_attention());
        assert!(StateKind::RemoteOnly.needs_attention());
        assert!(!StateKind::InSync.needs_attention());
        assert!(!StateKind::Excluded.needs_attention());
    }

    #[test]
    fn the_attention_filter_returns_exactly_the_attention_states() {
        let local = local(&[
            ("same.txt", EntryKind::File, 4, 3_500),
            ("changed.txt", EntryKind::File, 4, 5_000),
            ("new.txt", EntryKind::File, 3, 2_000),
        ]);
        let remote = remote(&[
            ("same.txt", EntryKind::File, 4, 3),
            ("changed.txt", EntryKind::File, 4, 4),
            ("extra.txt", EntryKind::File, 1, 1),
        ]);
        let scope = Scope::root();
        let page = page(
            &local,
            &remote,
            &StatusQuery {
                states: StateFilter::attention(),
                ..query(&scope)
            },
        );
        assert_eq!(
            states(&page),
            [
                ("changed.txt", StateKind::Differs),
                ("extra.txt", StateKind::RemoteOnly),
                ("new.txt", StateKind::MissingRemote),
            ]
        );
        assert_eq!(page.stats.attention_entries, 3);
        assert_eq!(page.stats.in_sync_files, 1);
    }

    #[test]
    fn the_name_filter_matches_the_last_component_case_insensitively() {
        let local = local(&[
            ("docs/Invoice-1.pdf", EntryKind::File, 1, 1_000),
            ("invoices/other.txt", EntryKind::File, 1, 1_000),
            ("docs/report.pdf", EntryKind::File, 1, 1_000),
        ]);
        let remote = remote(&[]);
        let scope = Scope::root();
        let page = page(
            &local,
            &remote,
            &StatusQuery {
                filter: Some("invoice"),
                ..query(&scope)
            },
        );
        // Matches the file name, not the directory that happens to contain the word.
        assert_eq!(names(&page), ["docs/Invoice-1.pdf"]);
        assert_eq!(page.stats.total_entries, 3);
    }

    #[test]
    fn an_empty_filter_is_ignored_rather_than_matching_nothing() {
        let local = local(&[("a.txt", EntryKind::File, 1, 1_000)]);
        let remote = remote(&[]);
        let scope = Scope::root();
        let page = page(
            &local,
            &remote,
            &StatusQuery {
                filter: Some("   "),
                ..query(&scope)
            },
        );
        assert_eq!(page.entries.len(), 1);
    }

    // --- Pagination -------------------------------------------------------

    fn numbered(count: usize) -> LocalInventory {
        let owned: Vec<String> = (0..count).map(|index| format!("f{index:04}.txt")).collect();
        let entries: Vec<(&str, EntryKind, u64, i64)> = owned
            .iter()
            .map(|relative| (relative.as_str(), EntryKind::File, 1, 1_000))
            .collect();
        local(&entries)
    }

    #[test]
    fn the_page_size_is_capped_no_matter_what_the_caller_asks_for() {
        let local = numbered(250);
        let remote = remote(&[]);
        let scope = Scope::root();
        let page = page(
            &local,
            &remote,
            &StatusQuery {
                limit: usize::MAX,
                ..query(&scope)
            },
        );
        assert_eq!(page.limit, STATUS_PAGE_SIZE_MAX);
        assert_eq!(page.entries.len(), STATUS_PAGE_SIZE_MAX);
        assert!(page.truncated);
        // The totals still describe the whole scope, not the capped page.
        assert_eq!(page.stats.total_entries, 250);
    }

    #[test]
    fn a_zero_limit_still_returns_a_usable_page() {
        let local = numbered(3);
        let remote = remote(&[]);
        let scope = Scope::root();
        let page = page(
            &local,
            &remote,
            &StatusQuery {
                limit: 0,
                ..query(&scope)
            },
        );
        assert_eq!(page.limit, 1);
        assert_eq!(page.entries.len(), 1);
    }

    #[test]
    fn a_page_that_exactly_fits_reports_no_continuation() {
        let local = numbered(5);
        let remote = remote(&[]);
        let scope = Scope::root();
        for (limit, truncated) in [(4, true), (5, false), (6, false)] {
            let current = page(
                &local,
                &remote,
                &StatusQuery {
                    limit,
                    ..query(&scope)
                },
            );
            assert_eq!(current.truncated, truncated, "limit {limit}");
            assert_eq!(current.next_cursor.is_some(), truncated, "limit {limit}");
        }
    }

    #[test]
    fn paging_with_the_cursor_visits_every_entry_exactly_once() {
        let local = numbered(23);
        let remote = remote(&[]);
        let scope = Scope::root();
        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let current = build_status_page(
                &root(),
                &local,
                &remote,
                &BTreeSet::new(),
                &rules(&[]),
                &StatusQuery {
                    limit: 5,
                    cursor: cursor.as_ref(),
                    ..query(&scope)
                },
            )
            .unwrap();
            seen.extend(current.entries.iter().map(|entry| entry.relative.clone()));
            match current.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        let expected: Vec<String> = (0..23).map(|index| format!("f{index:04}.txt")).collect();
        assert_eq!(seen, expected);
    }

    #[test]
    fn a_cursor_naming_a_vanished_entry_still_resumes_in_order() {
        // A cursor is a position, not a lookup: the engine keeps no snapshot to invalidate.
        let local = local(&[
            ("a.txt", EntryKind::File, 1, 1_000),
            ("c.txt", EntryKind::File, 1, 1_000),
        ]);
        let remote = remote(&[]);
        let scope = Scope::root();
        let cursor = StatusCursor::new("b.txt");
        let page = page(
            &local,
            &remote,
            &StatusQuery {
                cursor: Some(&cursor),
                ..query(&scope)
            },
        );
        assert_eq!(names(&page), ["c.txt"]);
    }

    #[test]
    fn the_cursor_survives_a_filtered_listing() {
        let local = local(&[
            ("a-differs.txt", EntryKind::File, 4, 5_000),
            ("b-same.txt", EntryKind::File, 4, 3_500),
            ("c-differs.txt", EntryKind::File, 4, 5_000),
        ]);
        let remote = remote(&[
            ("a-differs.txt", EntryKind::File, 4, 4),
            ("b-same.txt", EntryKind::File, 4, 3),
            ("c-differs.txt", EntryKind::File, 4, 4),
        ]);
        let scope = Scope::root();
        let first = page(
            &local,
            &remote,
            &StatusQuery {
                limit: 1,
                states: StateFilter::Only(vec![StateKind::Differs]),
                ..query(&scope)
            },
        );
        assert_eq!(states(&first), [("a-differs.txt", StateKind::Differs)]);
        let cursor = first.next_cursor.expect("a second differing row remains");

        let second = page(
            &local,
            &remote,
            &StatusQuery {
                limit: 1,
                states: StateFilter::Only(vec![StateKind::Differs]),
                cursor: Some(&cursor),
                ..query(&scope)
            },
        );
        assert_eq!(states(&second), [("c-differs.txt", StateKind::Differs)]);
        assert!(!second.truncated);
    }

    #[test]
    fn stats_are_complete_by_default_and_the_page_echoes_its_scope() {
        let local = numbered(2);
        let remote = remote(&[]);
        let scope = Scope::root();
        let page = page(&local, &remote, &query(&scope));
        assert!(page.stats.complete);
        assert_eq!(page.scope, "");
        assert_eq!(page.limit, STATUS_PAGE_SIZE_DEFAULT);
    }

    #[test]
    fn state_kind_names_are_stable_for_machine_output() {
        assert_eq!(StateKind::TypeConflict.as_str(), "type-conflict");
        assert_eq!(StateKind::MissingRemote.as_str(), "missing-remote");
        assert_eq!(StateKind::Differs.as_str(), "differs");
        assert_eq!(StateKind::RemoteOnly.as_str(), "remote-only");
        assert_eq!(StateKind::InSync.as_str(), "in-sync");
        assert_eq!(StateKind::Excluded.as_str(), "excluded");
        assert_eq!(ExclusionCause::IgnoreRule.as_str(), "ignore-rule");
        assert_eq!(ExclusionCause::DsmManaged.as_str(), "dsm-managed");
        assert_eq!(ExclusionCause::MountBoundary.as_str(), "mount-boundary");
    }

    #[test]
    fn a_status_state_exposes_the_planner_reason_behind_it() {
        assert_eq!(
            StatusState::Differs(ChangeReason::SizeDiffers).reason(),
            Some(ChangeReason::SizeDiffers)
        );
        assert_eq!(
            StatusState::MissingRemote.reason(),
            Some(ChangeReason::MissingRemote)
        );
        assert_eq!(StatusState::InSync.reason(), None);
        assert_eq!(StatusState::RemoteOnly.reason(), None);
    }
}

#[cfg(test)]
mod scoped_deletion_tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    fn root() -> RemoteRoot {
        RemoteRoot::parse("/share/root").unwrap()
    }

    fn local(entries: &[(&str, EntryKind, u64, i64)]) -> LocalInventory {
        LocalInventory {
            root: PathBuf::from("/source"),
            entries: entries
                .iter()
                .map(|(relative, kind, size, mtime_ms)| {
                    (
                        (*relative).to_owned(),
                        LocalEntry {
                            relative: (*relative).to_owned(),
                            full_path: PathBuf::from(relative),
                            kind: *kind,
                            size: *size,
                            mtime_ms: *mtime_ms,
                            identity: Default::default(),
                            times: Default::default(),
                            content_md5: None,
                        },
                    )
                })
                .collect(),
            skipped: Vec::new(),
        }
    }

    fn remote(entries: &[(&str, EntryKind, u64, i64)]) -> RemoteInventory {
        RemoteInventory {
            root_exists: true,
            entries: entries
                .iter()
                .map(|(relative, kind, size, mtime_seconds)| {
                    (
                        (*relative).to_owned(),
                        RemoteEntry {
                            relative: (*relative).to_owned(),
                            remote_path: format!("/share/root/{relative}"),
                            kind: *kind,
                            size: *size,
                            mtime_seconds: *mtime_seconds,
                            ctime_seconds: None,
                            crtime_seconds: None,
                            digest_nas_time: None,
                            mount_point_type: None,
                            content_md5: None,
                        },
                    )
                })
                .collect::<BTreeMap<_, _>>(),
        }
    }

    fn rules() -> IgnoreRules {
        let root = std::env::temp_dir().join(format!("sdsync-scoped-del-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        IgnoreRules::build(&root, &[]).unwrap()
    }

    fn mirror(scope: Scope) -> PlanOptions {
        PlanOptions {
            delete: true,
            allow_empty_source: true,
            max_delete: 100,
            compare: CompareMode::Metadata,
            server_copy: false,
            server_rename: false,
            rename_evidence: Default::default(),
            scope,
        }
    }

    fn deleted(plan: &SyncPlan) -> Vec<&str> {
        plan.post_deletes
            .iter()
            .map(|action| action.relative.as_str())
            .collect()
    }

    fn set(recursive: &[&str], shallow: &[&str]) -> Scope {
        let owned = |values: &[&str]| {
            values
                .iter()
                .map(|value| (*value).to_owned())
                .collect::<Vec<_>>()
        };
        Scope::from_parts(&owned(recursive), &owned(shallow)).unwrap()
    }

    fn all_deleted(plan: &SyncPlan) -> Vec<&str> {
        plan.pre_deletes
            .iter()
            .chain(&plan.post_deletes)
            .map(|action| action.relative.as_str())
            .collect()
    }

    #[test]
    fn a_scope_set_is_normalised_so_recursive_wins_and_nested_elements_go() {
        let scope = set(
            &["2026", "2026/03", "b/"],
            &["2026", "2026/11", "a", "a", "b/c", "a/d"],
        );
        let elements: Vec<(&str, ScopeDepth)> = scope
            .elements()
            .iter()
            .map(|element| (element.path.as_str(), element.depth))
            .collect();
        assert_eq!(
            elements,
            [
                ("2026", ScopeDepth::Recursive),
                ("a", ScopeDepth::Shallow),
                ("a/d", ScopeDepth::Shallow),
                ("b", ScopeDepth::Recursive),
            ]
        );
        // Order does not matter.
        assert_eq!(
            scope,
            set(&["b", "2026"], &["a/d", "a", "2026/11", "2026", "b/c"])
        );
        // A recursive root is the whole tree, whatever else is named.
        assert!(set(&["", "x"], &["y"]).is_root());
        assert!(!set(&[], &[""]).is_root());
        assert_eq!(set(&["x"], &[]).single(), Some("x"));
        assert_eq!(set(&["x"], &["y"]).single(), None);
        assert_eq!(set(&["x"], &["y"]).describe(), "x, y (shallow)");
    }

    #[test]
    fn a_scope_set_refuses_escapes_by_name_and_caps_its_size() {
        let cases: [(&[&str], &[&str]); 5] = [
            (&["../escape"], &[]),
            (&[], &["docs/../.."]),
            (&["ok"], &["a\\b"]),
            (&[], &["@eaDir"]),
            (&[], &["./here"]),
        ];
        for (recursive, shallow) in cases {
            let owned = |values: &[&str]| {
                values
                    .iter()
                    .map(|value| (*value).to_owned())
                    .collect::<Vec<_>>()
            };
            let error = Scope::from_parts(&owned(recursive), &owned(shallow)).unwrap_err();
            assert!(
                matches!(
                    error,
                    Error::Configuration(_) | Error::UnsafeRemotePath { .. }
                ),
                "{recursive:?} {shallow:?}: {error:?}"
            );
        }
        let many: Vec<String> = (0..=MAX_SCOPE_ELEMENTS).map(|n| format!("d{n}")).collect();
        let error = Scope::from_parts(&[], &many).unwrap_err();
        assert!(
            matches!(&error, Error::Configuration(message) if message.contains("at most 1024")),
            "{error:?}"
        );
    }

    #[test]
    fn a_shallow_element_holds_its_files_and_no_directory_at_all() {
        let scope = set(&["x/deep"], &["a"]);
        assert!(scope.matches("a/f.txt"));
        assert!(scope.contains("a/f.txt", false));
        // A child directory: path-level a child, but never in scope as a directory.
        assert!(!scope.contains("a/sub", true));
        assert!(!scope.admits("a/sub", EntryKind::Directory));
        // Nothing deeper, of either kind.
        assert!(!scope.matches("a/sub/f.txt"));
        assert!(!scope.contains("a/sub/f.txt", false));
        // The shallow folder itself is walked like an ancestor, never in scope as a directory.
        assert!(!scope.contains("a", true));
        assert!(scope.is_ancestor_of_scope("a"));
        assert!(scope.admits("a", EntryKind::Directory));
        // A recursive element is whole; its ancestors are passed through.
        assert!(scope.contains("x/deep/y/z", true));
        assert!(scope.is_ancestor_of_scope("x"));
        assert!(!scope.contains("x", true));
        assert!(!scope.matches("x/other.txt"));
        // The shallow root: the source root's files only.
        let root_files = set(&[], &[""]);
        assert!(root_files.matches("top.txt"));
        assert!(!root_files.contains("top", true));
        assert!(!root_files.matches("top/f.txt"));
    }

    #[test]
    fn confining_drops_a_shallow_folders_subfolders_from_both_sides() {
        let scope = set(&["a/keep"], &["a"]);
        let mut local = local(&[
            ("a", EntryKind::Directory, 0, 0),
            ("a/f.txt", EntryKind::File, 1, 1_000),
            ("a/sub", EntryKind::Directory, 0, 0),
            // A file locally where the NAS has a folder: neither side is planned.
            ("a/clash", EntryKind::File, 1, 1_000),
            ("a/keep", EntryKind::Directory, 0, 0),
            ("a/keep/deep", EntryKind::Directory, 0, 0),
            ("a/keep/deep/g.txt", EntryKind::File, 1, 1_000),
        ]);
        let mut remote = remote(&[
            ("a", EntryKind::Directory, 0, 0),
            ("a/f.txt", EntryKind::File, 1, 1),
            ("a/sub", EntryKind::Directory, 0, 0),
            ("a/clash", EntryKind::Directory, 0, 0),
            ("a/gone", EntryKind::Directory, 0, 0),
            ("a/keep", EntryKind::Directory, 0, 0),
        ]);
        scope.confine(&mut local, &mut remote);
        let names = |keys: Vec<&String>| keys.into_iter().cloned().collect::<Vec<_>>();
        assert_eq!(
            names(local.entries.keys().collect()),
            ["a", "a/f.txt", "a/keep", "a/keep/deep", "a/keep/deep/g.txt"]
        );
        assert_eq!(
            names(remote.entries.keys().collect()),
            ["a", "a/f.txt", "a/keep"]
        );
        // The file that met an unlisted folder is named, not dropped in silence.
        assert_eq!(local.skipped.len(), 1, "{:?}", local.skipped);
        assert_eq!(local.skipped[0].relative, "a/clash");
        assert_eq!(local.skipped[0].reason.as_str(), "type-conflict");
    }

    #[test]
    fn a_shallow_mirror_deletes_direct_child_files_and_nothing_deeper() {
        let scope = set(&[], &["a"]);
        let mut local = local(&[
            ("a", EntryKind::Directory, 0, 0),
            ("a/keep.txt", EntryKind::File, 1, 1_000),
        ]);
        let mut remote = remote(&[
            ("a", EntryKind::Directory, 0, 0),
            ("a/keep.txt", EntryKind::File, 1, 1),
            ("a/stale.txt", EntryKind::File, 1, 1),
            // Listed as entries of `a`, contents never read.
            ("a/sub", EntryKind::Directory, 0, 0),
            ("a/sub/deep.txt", EntryKind::File, 1, 1),
        ]);
        // Even handed the subfolder unconfined, the deletion gate does not take it.
        let unconfined =
            build_plan(&root(), &local, &remote, &rules(), &mirror(scope.clone())).unwrap();
        assert_eq!(all_deleted(&unconfined), ["a/stale.txt"]);
        scope.confine(&mut local, &mut remote);
        let plan = build_plan(&root(), &local, &remote, &rules(), &mirror(scope)).unwrap();
        assert_eq!(all_deleted(&plan), ["a/stale.txt"]);
    }

    #[test]
    fn a_shallow_folder_gone_locally_is_never_deleted_on_the_nas() {
        let scope = set(&[], &["a"]);
        let mut local = local(&[]);
        let mut remote = remote(&[
            ("a", EntryKind::Directory, 0, 0),
            ("a/f.txt", EntryKind::File, 1, 1),
            ("a/sub", EntryKind::Directory, 0, 0),
        ]);
        scope.confine(&mut local, &mut remote);
        let plan = build_plan(&root(), &local, &remote, &rules(), &mirror(scope)).unwrap();
        // Its direct files are this run's; the folder and whatever lies beneath it are not.
        assert_eq!(all_deleted(&plan), ["a/f.txt"]);
    }

    #[test]
    fn a_shallow_element_that_is_a_file_here_and_a_folder_on_the_nas_is_left_alone() {
        let scope = set(&[], &["a"]);
        let mut local = local(&[("a", EntryKind::File, 1, 1_000)]);
        let mut remote = remote(&[
            ("a", EntryKind::Directory, 0, 0),
            ("a/f.txt", EntryKind::File, 1, 1),
            ("a/sub", EntryKind::Directory, 0, 0),
        ]);
        // Unconfined, the planner refuses to replace a folder it did not list whole.
        let error =
            build_plan(&root(), &local, &remote, &rules(), &mirror(scope.clone())).unwrap_err();
        assert!(
            matches!(&error, Error::Message(message) if message.starts_with("scope_unconfined:")),
            "{error:?}"
        );
        scope.confine(&mut local, &mut remote);
        assert_eq!(local.skipped.len(), 1);
        assert_eq!(local.skipped[0].relative, "a");
        assert_eq!(local.skipped[0].reason.as_str(), "type-conflict");
        let plan = build_plan(&root(), &local, &remote, &rules(), &mirror(scope)).unwrap();
        // Nothing replaced, and the folder's listed file is shielded with it.
        assert!(all_deleted(&plan).is_empty(), "{:?}", all_deleted(&plan));
        assert!(plan.uploads.is_empty());
    }

    #[test]
    fn a_shallow_element_naming_a_file_is_that_file() {
        let scope = set(&[], &["a/x.txt"]);
        assert!(scope.matches("a/x.txt"));
        assert!(!scope.matches("a/y.txt"));
        let mut local = local(&[
            ("a", EntryKind::Directory, 0, 0),
            ("a/x.txt", EntryKind::File, 1, 1_000),
        ]);
        let mut remote = remote(&[("a", EntryKind::Directory, 0, 0)]);
        scope.confine(&mut local, &mut remote);
        let plan = build_plan(&root(), &local, &remote, &rules(), &mirror(scope)).unwrap();
        assert_eq!(plan.uploads.len(), 1);
        assert_eq!(plan.uploads[0].local.relative, "a/x.txt");
    }

    #[test]
    fn the_planner_refuses_a_shallow_subfolder_it_could_replace() {
        let scope = set(&[], &["a"]);
        // A local file where the NAS has an unlisted folder: replacing it would delete whatever
        // the folder holds. Unconfined, the planner refuses the whole plan by name.
        let local_file = local(&[
            ("a", EntryKind::Directory, 0, 0),
            ("a/clash", EntryKind::File, 1, 1_000),
        ]);
        let remote = remote(&[
            ("a", EntryKind::Directory, 0, 0),
            ("a/clash", EntryKind::Directory, 0, 0),
        ]);
        let error = build_plan(
            &root(),
            &local_file,
            &remote,
            &rules(),
            &mirror(scope.clone()),
        )
        .unwrap_err();
        assert!(
            matches!(&error, Error::Message(message) if message.starts_with("scope_unconfined:")),
            "{error:?}"
        );
        // A local subfolder is refused the same way: nothing beneath it was walked.
        let local_dir = local(&[
            ("a", EntryKind::Directory, 0, 0),
            ("a/sub", EntryKind::Directory, 0, 0),
        ]);
        let error = build_plan(&root(), &local_dir, &remote, &rules(), &mirror(scope)).unwrap_err();
        assert!(
            matches!(&error, Error::Message(message) if message.contains("a/sub")),
            "{error:?}"
        );
    }

    #[test]
    fn a_scoped_mirror_never_deletes_the_ancestors_that_lead_to_its_scope() {
        // A scoped remote inventory carries the directories between the root and the scope so a
        // scoped upload's parents are known to exist. They have no local counterpart to match,
        // so without the scope restriction they would read as remote-only and be deleted.
        let local = local(&[
            ("docs", EntryKind::Directory, 0, 0),
            ("docs/q3", EntryKind::Directory, 0, 0),
            ("docs/q3/keep.txt", EntryKind::File, 4, 1_000),
        ]);
        let remote = remote(&[
            ("docs", EntryKind::Directory, 0, 0),
            ("docs/q3", EntryKind::Directory, 0, 0),
            ("docs/q3/keep.txt", EntryKind::File, 4, 1),
            ("docs/q3/stale.txt", EntryKind::File, 9, 2),
        ]);
        let plan = build_plan(
            &root(),
            &local,
            &remote,
            &rules(),
            &mirror(Scope::parse("docs/q3").unwrap()),
        )
        .unwrap();
        assert_eq!(deleted(&plan), ["docs/q3/stale.txt"]);
    }

    #[test]
    fn a_scoped_mirror_ignores_remote_only_entries_outside_the_scope() {
        // The rest of the destination is not the scoped run's business, even under --delete.
        let local = local(&[("docs/q3/keep.txt", EntryKind::File, 4, 1_000)]);
        let remote = remote(&[
            ("docs/q3/keep.txt", EntryKind::File, 4, 1),
            ("elsewhere", EntryKind::Directory, 0, 0),
            ("elsewhere/orphan.txt", EntryKind::File, 9, 2),
            ("top-level.txt", EntryKind::File, 3, 3),
        ]);
        let plan = build_plan(
            &root(),
            &local,
            &remote,
            &rules(),
            &mirror(Scope::parse("docs/q3").unwrap()),
        )
        .unwrap();
        assert!(
            plan.post_deletes.is_empty(),
            "a scoped mirror proposed out-of-scope deletions: {:?}",
            deleted(&plan)
        );
    }

    #[test]
    fn a_single_file_scope_deletes_nothing_but_that_file() {
        let local = local(&[]);
        let remote = remote(&[
            ("docs/a.txt", EntryKind::File, 1, 1),
            ("docs/b.txt", EntryKind::File, 1, 1),
        ]);
        let plan = build_plan(
            &root(),
            &local,
            &remote,
            &rules(),
            &mirror(Scope::parse("docs/a.txt").unwrap()),
        )
        .unwrap();
        assert_eq!(deleted(&plan), ["docs/a.txt"]);
    }

    #[test]
    fn an_unscoped_mirror_still_considers_the_whole_destination() {
        let local = local(&[("docs/q3/keep.txt", EntryKind::File, 4, 1_000)]);
        let remote = remote(&[
            ("docs/q3/keep.txt", EntryKind::File, 4, 1),
            ("elsewhere/orphan.txt", EntryKind::File, 9, 2),
        ]);
        let plan = build_plan(&root(), &local, &remote, &rules(), &mirror(Scope::root())).unwrap();
        assert_eq!(deleted(&plan), ["elsewhere/orphan.txt"]);
    }

    #[test]
    fn the_delete_limit_counts_only_in_scope_deletions() {
        let local = local(&[]);
        let remote = remote(&[
            ("docs/a.txt", EntryKind::File, 1, 1),
            ("elsewhere/b.txt", EntryKind::File, 1, 1),
            ("elsewhere/c.txt", EntryKind::File, 1, 1),
            ("elsewhere/d.txt", EntryKind::File, 1, 1),
        ]);
        // A cap of one would trip if the three out-of-scope entries were counted.
        let plan = build_plan(
            &root(),
            &local,
            &remote,
            &rules(),
            &PlanOptions {
                max_delete: 1,
                ..mirror(Scope::parse("docs").unwrap())
            },
        )
        .unwrap();
        assert_eq!(deleted(&plan), ["docs/a.txt"]);
    }
}

#[cfg(test)]
mod resync_ticket_tests {
    use std::path::PathBuf;

    use super::*;

    fn upload(relative: &str, size: u64) -> UploadAction {
        UploadAction {
            local: LocalEntry {
                relative: relative.to_owned(),
                full_path: PathBuf::from(relative),
                kind: EntryKind::File,
                size,
                mtime_ms: 1_000,
                identity: Default::default(),
                times: Default::default(),
                content_md5: None,
            },
            remote_path: format!("/share/root/{relative}"),
            reason: ChangeReason::Forced,
            expected_remote: None,
        }
    }

    fn plan_of(uploads: Vec<UploadAction>) -> SyncPlan {
        let upload_bytes = uploads
            .iter()
            .fold(0_u64, |total, action| total + action.local.size);
        SyncPlan {
            source_root: PathBuf::from("/srv/exports"),
            scope: Scope::root(),
            rules: IgnoreRules::none(),
            pre_deletes: Vec::new(),
            creates: Vec::new(),
            moves: Vec::new(),
            copies: Vec::new(),
            uploads,
            post_deletes: Vec::new(),
            renames: Vec::new(),
            move_fallbacks: Vec::new(),
            move_sources_kept: Vec::new(),
            moves_declined: Vec::new(),
            unchanged_files: 0,
            protected_entries: 0,
            upload_bytes,
            skipped: Vec::new(),
            link_guard_unchecked: 0,
            pair_index: None,
            request_floor: None,
        }
    }

    const TARGET: ResyncTarget<'static> = ResyncTarget {
        remote_root: "/share/root",
        endpoint: "https://nas.example.invalid/",
    };

    fn ticket(plan: &SyncPlan) -> String {
        resync_ticket(TARGET, &Scope::root(), CompareMode::Force, plan)
    }

    #[test]
    fn a_ticket_is_short_stable_and_hex() {
        let plan = plan_of(vec![upload("a.txt", 10), upload("b.txt", 20)]);
        let first = ticket(&plan);
        assert_eq!(first.len(), RESYNC_TICKET_LENGTH);
        assert!(first.chars().all(|character| character.is_ascii_hexdigit()));
        // Same work, same ticket: confirming is not a race against the clock.
        assert_eq!(first, ticket(&plan));
    }

    #[test]
    fn an_unchanged_plan_keeps_its_ticket_no_matter_how_much_time_passes() {
        // Nothing in the encoding is time-derived, so a ticket cannot expire on its own. The only
        // thing that invalidates one is a change to what would be overwritten.
        let plan = plan_of(vec![upload("a.txt", 10)]);
        let before = ticket(&plan);
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(before, ticket(&plan));
    }

    #[test]
    fn adding_a_file_to_the_overwrite_set_invalidates_the_ticket() {
        let original = plan_of(vec![upload("a.txt", 10)]);
        let grown = plan_of(vec![upload("a.txt", 10), upload("b.txt", 20)]);
        assert_ne!(ticket(&original), ticket(&grown));
    }

    #[test]
    fn removing_a_file_from_the_overwrite_set_invalidates_the_ticket() {
        let original = plan_of(vec![upload("a.txt", 10), upload("b.txt", 20)]);
        let shrunk = plan_of(vec![upload("a.txt", 10)]);
        assert_ne!(ticket(&original), ticket(&shrunk));
    }

    #[test]
    fn a_file_changing_size_invalidates_the_ticket() {
        // The byte total is what the caller was shown, so it is part of what they confirmed.
        let original = plan_of(vec![upload("a.txt", 10)]);
        let resized = plan_of(vec![upload("a.txt", 11)]);
        assert_ne!(ticket(&original), ticket(&resized));
    }

    #[test]
    fn swapping_which_file_is_overwritten_invalidates_the_ticket() {
        // Same count and same byte total, different files: the ticket must still differ, or a
        // confirmation would authorize overwriting something the caller never saw.
        let original = plan_of(vec![upload("a.txt", 10)]);
        let swapped = plan_of(vec![upload("b.txt", 10)]);
        assert_ne!(ticket(&original), ticket(&swapped));
    }

    #[test]
    fn a_different_scope_invalidates_the_ticket() {
        let plan = plan_of(vec![upload("docs/a.txt", 10)]);
        let broad = resync_ticket(TARGET, &Scope::root(), CompareMode::Force, &plan);
        let narrow = resync_ticket(
            TARGET,
            &Scope::parse("docs").unwrap(),
            CompareMode::Force,
            &plan,
        );
        assert_ne!(
            broad, narrow,
            "a ticket from one scope must not confirm a run of another"
        );
    }

    #[test]
    fn a_different_comparison_invalidates_the_ticket() {
        let plan = plan_of(vec![upload("a.txt", 10)]);
        assert_ne!(
            resync_ticket(TARGET, &Scope::root(), CompareMode::Force, &plan),
            resync_ticket(TARGET, &Scope::root(), CompareMode::Content, &plan)
        );
    }

    #[test]
    fn a_different_destination_root_invalidates_the_ticket() {
        // The overwrite set in `Force` mode is a function of local state alone, so without the
        // destination in the digest two profiles pointing one source at two folders would issue
        // the same ticket and either could confirm the other.
        let plan = plan_of(vec![upload("report.pdf", 1_024)]);
        let team = resync_ticket(
            ResyncTarget {
                remote_root: "/team/docs",
                ..TARGET
            },
            &Scope::root(),
            CompareMode::Force,
            &plan,
        );
        let archive = resync_ticket(
            ResyncTarget {
                remote_root: "/archive/docs",
                ..TARGET
            },
            &Scope::root(),
            CompareMode::Force,
            &plan,
        );
        assert_ne!(
            team, archive,
            "a ticket for one destination must not confirm an overwrite of another"
        );
    }

    #[test]
    fn a_different_endpoint_invalidates_the_ticket() {
        // Same source, same folder, different NAS: replaying the ticket against the second unit
        // overwrites files nobody was shown.
        let plan = plan_of(vec![upload("report.pdf", 1_024)]);
        let first = resync_ticket(TARGET, &Scope::root(), CompareMode::Force, &plan);
        let second = resync_ticket(
            ResyncTarget {
                endpoint: "https://other-nas.example.invalid/",
                ..TARGET
            },
            &Scope::root(),
            CompareMode::Force,
            &plan,
        );
        assert_ne!(first, second);
    }

    #[test]
    fn a_version_one_ticket_no_longer_confirms_anything() {
        // Reconstructed exactly as the previous encoding built it: the same fields in the same
        // order under the v1 domain tag. Nothing that hashed to a v1 ticket may still be accepted,
        // because a v1 ticket makes a claim about the destination it never covered.
        let plan = plan_of(vec![upload("a.txt", 10)]);
        let mut canonical = String::from("sdsync.resync-ticket.v1\n");
        canonical.push_str(&Scope::root().label());
        canonical.push('\n');
        canonical.push_str("force\n");
        canonical.push_str(&plan.upload_bytes.to_string());
        canonical.push('\n');
        for action in &plan.uploads {
            canonical.push_str(&action.local.relative);
            canonical.push('\0');
            canonical.push_str(&action.local.size.to_string());
            canonical.push('\n');
        }
        let mut legacy = ContentMd5::from_content(canonical.as_bytes())
            .sha256_hex()
            .expect("a freshly computed fingerprint carries its SHA-256");
        legacy.truncate(RESYNC_TICKET_LENGTH);

        assert_eq!(legacy.len(), RESYNC_TICKET_LENGTH);
        assert_ne!(
            legacy,
            ticket(&plan),
            "a version 1 ticket must be reported stale rather than honoured"
        );
    }

    /// A version 2 ticket no longer confirms anything either.
    ///
    /// It covered the destination but not the bytes, and `resync` is the one command that destroys
    /// remote revisions unconditionally. The tag is inside the hashed string, so a v2 ticket simply
    /// fails to match and is reported stale with the refreshed plan.
    #[test]
    fn a_version_two_ticket_no_longer_confirms_anything() {
        let plan = plan_of(vec![upload_with_content("a.txt", b"original")]);
        let mut canonical = String::from("sdsync.resync-ticket.v2\n");
        canonical.push_str(TARGET.endpoint);
        canonical.push('\n');
        canonical.push_str(TARGET.remote_root);
        canonical.push('\n');
        canonical.push_str(&Scope::root().label());
        canonical.push('\n');
        canonical.push_str("force\n");
        canonical.push_str(&plan.upload_bytes.to_string());
        canonical.push('\n');
        for action in &plan.uploads {
            canonical.push_str(&action.local.relative);
            canonical.push('\0');
            canonical.push_str(&action.local.size.to_string());
            canonical.push('\n');
        }
        let mut legacy = ContentMd5::from_content(canonical.as_bytes())
            .sha256_hex()
            .expect("a freshly computed fingerprint carries its SHA-256");
        legacy.truncate(RESYNC_TICKET_LENGTH);

        assert_ne!(legacy, ticket(&plan));
    }

    /// The scenario the ticket's own documentation claimed to cover and did not: the same path, the
    /// same length, different bytes.
    ///
    /// The operator is shown "overwrite `summary.pdf`, 1,024,000 bytes" and handed a ticket. Before
    /// they confirm, the file is replaced by a regenerated report, a restored older revision, or the
    /// wrong file dropped in by a colleague, at the same length. The ticket still matched, and
    /// `resync --confirm` overwrote the remote copy — and every revision DSM held of it — with
    /// content nobody reviewed.
    #[test]
    fn a_same_length_content_change_invalidates_the_ticket() {
        let reviewed = plan_of(vec![upload_with_content("summary.pdf", b"reviewed")]);
        let substituted = plan_of(vec![upload_with_content("summary.pdf", b"replaced")]);

        assert_eq!(
            reviewed.uploads[0].local.size, substituted.uploads[0].local.size,
            "the fixture has to hold the length constant for the test to mean anything"
        );
        assert_ne!(ticket(&reviewed), ticket(&substituted));
    }

    /// A digest-less upload encodes as a distinct string rather than as an absence that could be
    /// forged into a digest.
    #[test]
    fn an_upload_with_no_digest_does_not_collide_with_one_that_has_it() {
        let with_digest = plan_of(vec![upload_with_content("a.txt", b"payload!")]);
        let without = plan_of(vec![upload("a.txt", 8)]);

        assert_eq!(
            with_digest.uploads[0].local.size,
            without.uploads[0].local.size
        );
        assert_ne!(ticket(&with_digest), ticket(&without));
    }

    fn upload_with_content(relative: &str, content: &[u8]) -> UploadAction {
        let mut action = upload(relative, content.len() as u64);
        action.local.content_md5 = Some(ContentMd5::from_content(content));
        action
    }

    #[test]
    fn an_empty_plan_still_has_a_ticket() {
        let empty = plan_of(Vec::new());
        assert_eq!(ticket(&empty).len(), RESYNC_TICKET_LENGTH);
    }

    #[test]
    fn path_boundaries_cannot_be_forged_by_concatenation() {
        // Encoding separates path from size with a NUL, so two different sets cannot collide by
        // running their fields together.
        let left = plan_of(vec![upload("ab", 1), upload("c", 1)]);
        let right = plan_of(vec![upload("a", 1), upload("bc", 1)]);
        assert_ne!(ticket(&left), ticket(&right));
    }

    #[test]
    fn the_default_state_filter_is_the_attention_set() {
        // A caller that does not choose gets the view the request is usually for. The command line
        // opts into StateFilter::All explicitly instead.
        assert_eq!(StateFilter::default(), StateFilter::attention());
        assert_eq!(
            StateFilter::default(),
            StateFilter::Only(StateKind::ATTENTION.to_vec())
        );
    }
}

#[cfg(test)]
mod move_tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use super::*;

    const SIZE: u64 = 10;

    fn local(entries: &[(&str, EntryKind, u64, i64)]) -> LocalInventory {
        LocalInventory {
            root: PathBuf::from("/source"),
            entries: entries
                .iter()
                .map(|(relative, kind, size, mtime_ms)| {
                    (
                        (*relative).to_owned(),
                        LocalEntry {
                            relative: (*relative).to_owned(),
                            full_path: PathBuf::from(relative),
                            kind: *kind,
                            size: *size,
                            mtime_ms: *mtime_ms,
                            identity: Default::default(),
                            times: Default::default(),
                            content_md5: None,
                        },
                    )
                })
                .collect(),
            skipped: Vec::new(),
        }
    }

    fn remote(entries: &[(&str, EntryKind, u64, i64)]) -> RemoteInventory {
        RemoteInventory {
            root_exists: true,
            entries: entries
                .iter()
                .map(|(relative, kind, size, mtime_seconds)| {
                    (
                        (*relative).to_owned(),
                        RemoteEntry {
                            relative: (*relative).to_owned(),
                            remote_path: format!("/share/root/{relative}"),
                            kind: *kind,
                            size: *size,
                            mtime_seconds: *mtime_seconds,
                            ctime_seconds: None,
                            crtime_seconds: None,
                            digest_nas_time: None,
                            mount_point_type: None,
                            content_md5: None,
                        },
                    )
                })
                .collect::<BTreeMap<_, _>>(),
        }
    }

    /// A live local fingerprint: MD5, CRC32 and SHA-256.
    fn full(value: u8) -> ContentMd5 {
        ContentMd5::from_digests([value; 16], u32::from(value), [value; 32])
    }

    /// File Station's server-side MD5 alone.
    fn md5(value: u8) -> ContentMd5 {
        ContentMd5::from_bytes([value; 16])
    }

    fn fingerprint(local: &mut LocalInventory, relative: &str, value: u8) {
        local.entries.get_mut(relative).unwrap().content_md5 = Some(full(value));
    }

    fn served(remote: &mut RemoteInventory, relative: &str, value: u8) {
        remote.entries.get_mut(relative).unwrap().content_md5 = Some(md5(value));
    }

    fn local_with(files: &[(&str, u64, i64, u8)]) -> LocalInventory {
        let mut inventory = local(
            &files
                .iter()
                .map(|(relative, size, mtime, _)| (*relative, EntryKind::File, *size, *mtime))
                .collect::<Vec<_>>(),
        );
        for (relative, _, _, value) in files {
            fingerprint(&mut inventory, relative, *value);
        }
        inventory
    }

    fn remote_without(remote: &RemoteInventory, gone: &[&str]) -> RemoteInventory {
        RemoteInventory {
            root_exists: remote.root_exists,
            entries: remote
                .entries
                .iter()
                .filter(|(relative, _)| !gone.contains(&relative.as_str()))
                .map(|(relative, entry)| (relative.clone(), entry.clone()))
                .collect(),
        }
    }

    fn moving(delete: bool, compare: CompareMode) -> PlanOptions {
        PlanOptions {
            delete,
            allow_empty_source: false,
            max_delete: 100,
            compare,
            server_copy: true,
            server_rename: true,
            rename_evidence: RenameEvidence {
                available: true,
                records: BTreeMap::new(),
            },
            scope: Scope::root(),
        }
    }

    /// Give a local file the filesystem identity and nanosecond times a Unix walk records.
    fn identified(local: &mut LocalInventory, relative: &str, inode: u64) {
        let entry = local.entries.get_mut(relative).unwrap();
        entry.identity = crate::local::FileIdentity { device: 41, inode };
        entry.times = crate::local::ChangeTimes {
            mtime_ns: entry.mtime_ms * 1_000_000,
            ctime_ns: entry.mtime_ms * 1_000_000 + 1,
        };
    }

    /// The record the verified-pair index kept when `twin` was the local copy of `source`.
    fn record_of(twin: &LocalEntry, source: &RemoteEntry) -> TwinRecord {
        TwinRecord {
            size: twin.size,
            local_mtime_ns: if twin.times.is_known() {
                twin.times.mtime_ns
            } else {
                twin.mtime_ms * 1_000_000
            },
            device: twin.identity.device,
            inode: twin.identity.inode,
            remote_mtime: source.mtime_seconds,
            remote_ctime: source.ctime_seconds,
            remote_crtime: source.crtime_seconds,
        }
    }

    /// `options` with the index's record of each NAS file's local twin, which is the new local
    /// file it names, renamed (`rename(2)`: the same inode, size and time).
    fn renamed(
        options: PlanOptions,
        local: &mut LocalInventory,
        remote: &RemoteInventory,
        renames: &[(&str, &str)],
    ) -> PlanOptions {
        let mut evidence = options.rename_evidence.clone();
        evidence.available = true;
        for (index, (from, to)) in renames.iter().enumerate() {
            identified(local, to, 100 + index as u64);
            evidence.records.insert(
                (*from).to_owned(),
                record_of(&local.entries[*to], &remote.entries[*from]),
            );
        }
        PlanOptions {
            rename_evidence: evidence,
            ..options
        }
    }

    fn plan(local: &LocalInventory, remote: &RemoteInventory, options: &PlanOptions) -> SyncPlan {
        build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            local,
            remote,
            &IgnoreRules::none(),
            options,
        )
        .unwrap()
    }

    fn proof(
        local: &LocalInventory,
        remote: &RemoteInventory,
        options: &PlanOptions,
    ) -> Vec<String> {
        select_move_proof_digests(local, remote, &IgnoreRules::none(), options.moves())
            .remote
            .into_iter()
            .collect()
    }

    fn causes(plan: &SyncPlan) -> Vec<(&str, Option<&str>, MoveFallbackCause)> {
        plan.move_fallbacks
            .iter()
            .map(|fallback| {
                (
                    fallback.relative.as_str(),
                    fallback.from_relative.as_deref(),
                    fallback.cause,
                )
            })
            .collect()
    }

    fn ranked_for(local: &LocalInventory, remote: &RemoteInventory) -> Vec<String> {
        let resolution = resolve(local, remote, &IgnoreRules::none(), true, Vec::new());
        let options = moving(true, CompareMode::Content);
        let candidates = move_candidates(
            local,
            remote,
            &IgnoreRules::none(),
            &resolution,
            options.moves(),
        );
        let [file] = candidates.as_slice() else {
            panic!("one candidate file");
        };
        assert!(!file.cut);
        file.selected
            .iter()
            .map(|(source, _)| source.relative.clone())
            .collect()
    }

    /// A local rename in one folder: one Rename, nothing uploaded, nothing deleted, and under
    /// `delete = false` the old name does not stay as a duplicate.
    #[test]
    fn a_same_folder_rename_is_one_rename_and_never_a_deletion() {
        let mut local = local(&[
            ("docs", EntryKind::Directory, 0, 0),
            ("docs/new.txt", EntryKind::File, SIZE, 5_000),
        ]);
        let mut remote = remote(&[
            ("docs", EntryKind::Directory, 0, 0),
            ("docs/old.txt", EntryKind::File, SIZE, 5),
        ]);
        fingerprint(&mut local, "docs/new.txt", 1);
        let tied = renamed(
            moving(false, CompareMode::Content),
            &mut local,
            &remote,
            &[("docs/old.txt", "docs/new.txt")],
        );
        assert_eq!(proof(&local, &remote, &tied), ["docs/old.txt"]);
        served(&mut remote, "docs/old.txt", 1);

        for delete in [false, true] {
            let plan = plan(
                &local,
                &remote,
                &PlanOptions {
                    delete,
                    ..tied.clone()
                },
            );
            assert!(plan.uploads.is_empty());
            assert_eq!(plan.upload_bytes, 0);
            assert!(plan.post_deletes.is_empty(), "{:?}", plan.post_deletes);
            assert_eq!(plan.delete_count(), 0);
            assert!(plan.move_fallbacks.is_empty());
            assert!(plan.move_sources_kept.is_empty());
            let [action] = plan.moves.as_slice() else {
                panic!("one move: {:?}", plan.moves);
            };
            assert_eq!(action.from_relative, "docs/old.txt");
            assert_eq!(action.from_remote_path, "/share/root/docs/old.txt");
            assert_eq!(action.from_local_relative, "docs/old.txt");
            assert_eq!(action.to_relative, "docs/new.txt");
            assert_eq!(action.to_remote_path, "/share/root/docs/new.txt");
            assert_eq!(
                action.steps,
                MoveSteps::Rename {
                    new_name: "new.txt".to_owned()
                }
            );
            assert_eq!(action.steps.as_str(), "rename");
            assert_eq!(action.steps.intermediate(), None);
            assert_eq!(action.proof, ContentMatch::Md5Only);
            assert_eq!(action.tier, MoveTier::RenameIdentity);
            assert_eq!(action.expected_size, SIZE);
            assert_eq!(action.mirror, delete);
            assert_eq!(
                action.source_snapshot,
                RemoteSnapshot {
                    kind: EntryKind::File,
                    size: SIZE,
                    mtime_seconds: 5,
                    content_md5: None,
                    require_mtime: true,
                }
            );
            assert!(!plan.is_empty());
        }
    }

    /// The same name in another folder, large enough for a server copy and with a strong digest
    /// that would have made it one: a move instead, which does not leave the old path behind.
    #[test]
    fn a_move_to_another_folder_keeping_its_name_is_one_move_not_a_copy() {
        let mut local = local(&[(
            "new/report.bin",
            EntryKind::File,
            SERVER_COPY_MIN_BYTES,
            3_000,
        )]);
        let mut remote = remote(&[("old/report.bin", EntryKind::File, SERVER_COPY_MIN_BYTES, 3)]);
        fingerprint(&mut local, "new/report.bin", 7);
        remote
            .entries
            .get_mut("old/report.bin")
            .unwrap()
            .content_md5 = Some(full(7));
        let tied = renamed(
            moving(false, CompareMode::Content),
            &mut local,
            &remote,
            &[("old/report.bin", "new/report.bin")],
        );
        let plan = plan(&local, &remote, &tied);
        assert!(plan.copies.is_empty());
        assert!(plan.uploads.is_empty());
        let [action] = plan.moves.as_slice() else {
            panic!("one move: {:?}", plan.moves);
        };
        assert_eq!(
            action.steps,
            MoveSteps::Move {
                destination_folder: "/share/root/new".to_owned()
            }
        );
        assert_eq!(action.steps.as_str(), "move");
        assert_eq!(action.proof, ContentMatch::Strong);
    }

    /// Another folder and a new name: the CopyMove keeps the old name, then a Rename.
    #[test]
    fn a_move_to_another_folder_and_name_passes_through_the_old_name() {
        let mut local_files = local_with(&[("b/y.bin", SIZE, 3_000, 2)]);
        let mut remote = remote(&[("a/x.bin", EntryKind::File, SIZE, 3)]);
        served(&mut remote, "a/x.bin", 2);
        let tied = renamed(
            moving(false, CompareMode::Content),
            &mut local_files,
            &remote,
            &[("a/x.bin", "b/y.bin")],
        );
        let plan = plan(&local_files, &remote, &tied);
        let [action] = plan.moves.as_slice() else {
            panic!("one move: {:?}", plan.moves);
        };
        assert_eq!(
            action.steps,
            MoveSteps::MoveThenRename {
                destination_folder: "/share/root/b".to_owned(),
                intermediate: "/share/root/b/x.bin".to_owned(),
                new_name: "y.bin".to_owned(),
            }
        );
        assert_eq!(action.steps.as_str(), "move-then-rename");
        assert_eq!(action.steps.intermediate(), Some("/share/root/b/x.bin"));
        assert_eq!(
            relative_steps("y.bin", "a/x.bin"),
            RelativeSteps::MoveThenRename {
                intermediate: "x.bin".to_owned()
            }
        );
    }

    /// The name a two-step move passes through is taken by another file of the plan: the file is
    /// uploaded, named.
    #[test]
    fn an_intermediate_name_that_is_taken_keeps_the_upload_and_says_so() {
        let mut local = local_with(&[("b/y.bin", SIZE, 3_000, 2), ("b/x.bin", 99, 3_000, 9)]);
        let mut remote = remote(&[("a/x.bin", EntryKind::File, SIZE, 3)]);
        served(&mut remote, "a/x.bin", 2);
        let tied = renamed(
            moving(false, CompareMode::Content),
            &mut local,
            &remote,
            &[("a/x.bin", "b/y.bin")],
        );
        let plan = plan(&local, &remote, &tied);
        assert!(plan.moves.is_empty());
        assert_eq!(
            causes(&plan),
            [(
                "b/y.bin",
                Some("a/x.bin"),
                MoveFallbackCause::IntermediateTaken
            )]
        );
        assert_eq!(plan.uploads.len(), 2);
        assert_eq!(plan.upload_bytes, SIZE + 99);
    }

    /// A move is never a deletion: `max_delete = 0` still plans it, a source a mirror run moves is
    /// not among its deletions, and an empty source moves nothing.
    #[test]
    fn a_move_is_outside_the_delete_count_and_every_deletion_fuse() {
        let mut local_tree = local(&[
            ("old", EntryKind::Directory, 0, 0),
            ("new/a.bin", EntryKind::File, SIZE, 3_000),
        ]);
        let mut remote = remote(&[
            ("old", EntryKind::Directory, 0, 0),
            ("old/a.bin", EntryKind::File, SIZE, 3),
        ]);
        fingerprint(&mut local_tree, "new/a.bin", 4);
        served(&mut remote, "old/a.bin", 4);
        let fused = PlanOptions {
            max_delete: 0,
            ..moving(true, CompareMode::Content)
        };
        let plan_fused = plan(&local_tree, &remote, &fused);
        assert_eq!(plan_fused.moves.len(), 1);
        assert_eq!(plan_fused.delete_count(), 0);

        // The emptied old folder of a renamed folder is deleted under a mirror, after the move.
        let renamed = local_with(&[("new/a.bin", SIZE, 3_000, 4)]);
        let mirrored = plan(&renamed, &remote, &moving(true, CompareMode::Content));
        assert_eq!(mirrored.moves.len(), 1);
        assert_eq!(
            mirrored
                .post_deletes
                .iter()
                .map(|action| action.relative.as_str())
                .collect::<Vec<_>>(),
            ["old"]
        );

        // An empty source moves nothing, so the digest pass reads the strong guard of every
        // remote-only file, and the empty-source fuse trips as before.
        let empty = local(&[]);
        assert!(proof(&empty, &remote, &moving(true, CompareMode::Content)).is_empty());
        remote.entries.get_mut("old/a.bin").unwrap().content_md5 = Some(full(4));
        let refused = build_plan(
            &RemoteRoot::parse("/share/root").unwrap(),
            &empty,
            &remote,
            &IgnoreRules::none(),
            &moving(true, CompareMode::Content),
        );
        assert!(matches!(refused, Err(Error::EmptySourceDeletion)));
    }

    /// Content mode keys candidates on size alone: the time only ranks, so a NAS that does not
    /// keep an upload's time still carries a rename. The same name ranks first.
    #[test]
    fn content_mode_ignores_the_time_and_ranks_the_same_name_first() {
        let local = local_with(&[("new/a.jpg", SIZE, 9_000, 1)]);
        let mut remote = remote(&[
            ("x/b.jpg", EntryKind::File, SIZE, 9),
            ("y/a.jpg", EntryKind::File, SIZE, 1),
        ]);
        served(&mut remote, "x/b.jpg", 1);
        served(&mut remote, "y/a.jpg", 1);
        let plan = plan(&local, &remote, &moving(true, CompareMode::Content));
        assert_eq!(plan.moves.len(), 1);
        assert_eq!(plan.moves[0].from_relative, "y/a.jpg");
    }

    /// The ranking: the same name, then an agreeing time, then the same folder, then path order;
    /// four candidates at most.
    #[test]
    fn ranking_prefers_the_name_then_the_time_then_the_folder_then_the_path() {
        let local = local_with(&[("dir/u.bin", SIZE, 5_000, 1)]);
        let remote = remote(&[
            ("a/u.bin", EntryKind::File, SIZE, 5),
            ("b/q.bin", EntryKind::File, SIZE, 5),
            ("c/w.bin", EntryKind::File, SIZE, 1),
            ("dir/r.bin", EntryKind::File, SIZE, 5),
            ("dir/s.bin", EntryKind::File, SIZE, 1),
            ("z/u.bin", EntryKind::File, SIZE, 1),
            ("other-size.bin", EntryKind::File, SIZE + 1, 5),
        ]);
        assert_eq!(
            ranked_for(&local, &remote),
            ["a/u.bin", "z/u.bin", "dir/r.bin", "b/q.bin"]
        );
        // Without the same names, the rest of the order shows.
        let remote = remote_without(&remote, &["a/u.bin", "z/u.bin"]);
        assert_eq!(
            ranked_for(&local, &remote),
            ["dir/r.bin", "b/q.bin", "dir/s.bin", "c/w.bin"]
        );
    }

    /// A local time with milliseconds agrees with its floor and its rounding.
    #[test]
    fn an_agreeing_time_is_the_floor_or_the_rounding_of_the_local_time() {
        assert_eq!(agreeing_seconds(5_000), [5]);
        assert_eq!(agreeing_seconds(5_700), [5, 6]);
        assert_eq!(agreeing_seconds(5_200), [5]);
        let local = local_with(&[("n/u.bin", SIZE, 5_700, 1)]);
        let remote = remote(&[
            ("a/p.bin", EntryKind::File, SIZE, 6),
            ("b/q.bin", EntryKind::File, SIZE, 5),
            ("c/r.bin", EntryKind::File, SIZE, 7),
        ]);
        assert_eq!(
            proof(&local, &remote, &moving(true, CompareMode::Metadata)),
            ["a/p.bin", "b/q.bin"]
        );
        // In path order across the two agreeing seconds.
        assert_eq!(
            ranked_for(&local, &remote),
            ["a/p.bin", "b/q.bin", "c/r.bin"]
        );
    }

    /// Metadata and size-only modes also require an agreeing time, or the moved file would be
    /// uploaded by the next run as `mtime-differs`; the MD5 proof is still required.
    #[test]
    fn the_metadata_modes_require_an_agreeing_time_and_still_the_md5() {
        for compare in [CompareMode::Metadata, CompareMode::SizeOnly] {
            let options = moving(true, compare);
            let local = local_with(&[("n/a.bin", SIZE, 5_000, 3)]);
            let mut remote = remote(&[
                ("o/a.bin", EntryKind::File, SIZE, 1),
                ("o/b.bin", EntryKind::File, SIZE, 5),
            ]);
            assert_eq!(proof(&local, &remote, &options), ["o/b.bin"], "{compare:?}");

            // Without its MD5 (no MD5 API), nothing moves, named.
            let unproven = plan(&local, &remote, &options);
            assert!(unproven.moves.is_empty());
            assert_eq!(
                causes(&unproven),
                [(
                    "n/a.bin",
                    Some("o/b.bin"),
                    MoveFallbackCause::Md5Unavailable
                )]
            );
            assert!(unproven.skipped.is_empty(), "the candidate is not withheld");

            served(&mut remote, "o/b.bin", 4);
            let differing = plan(&local, &remote, &options);
            assert_eq!(
                causes(&differing),
                [(
                    "n/a.bin",
                    Some("o/b.bin"),
                    MoveFallbackCause::ContentDiffers
                )]
            );

            // The same-name candidate with another time is never one, proven equal or not.
            served(&mut remote, "o/b.bin", 3);
            served(&mut remote, "o/a.bin", 3);
            let proven = plan(&local, &remote, &options);
            assert_eq!(proven.moves.len(), 1, "{compare:?}");
            assert_eq!(proven.moves[0].from_relative, "o/b.bin");
        }
    }

    /// A forced run promises an upload of every file: no move, and no proof asked for.
    #[test]
    fn a_forced_run_moves_nothing() {
        let local = local_with(&[("n/a.bin", SIZE, 5_000, 3)]);
        let mut remote = remote(&[("o/a.bin", EntryKind::File, SIZE, 5)]);
        served(&mut remote, "o/a.bin", 3);
        let options = moving(false, CompareMode::Force);
        assert!(proof(&local, &remote, &options).is_empty());
        let plan = plan(&local, &remote, &options);
        assert!(plan.moves.is_empty());
        assert!(plan.move_fallbacks.is_empty());
        assert_eq!(plan.uploads.len(), 1);
    }

    /// Several candidates proven equal hold the same bytes: not an ambiguity. Each source is used
    /// once, and a new file left without one is named.
    #[test]
    fn proven_candidates_are_never_an_ambiguity_and_each_is_used_once() {
        let local = local_with(&[("n/a.bin", SIZE, 5_000, 6), ("n/b.bin", SIZE, 5_000, 6)]);
        let mut remote = remote(&[
            ("o/a.bin", EntryKind::File, SIZE, 5),
            ("o/b.bin", EntryKind::File, SIZE, 5),
        ]);
        served(&mut remote, "o/a.bin", 6);
        served(&mut remote, "o/b.bin", 6);
        let both = plan(&local, &remote, &moving(true, CompareMode::Content));
        assert_eq!(
            both.moves
                .iter()
                .map(|action| (action.from_relative.as_str(), action.to_relative.as_str()))
                .collect::<Vec<_>>(),
            [("o/a.bin", "n/a.bin"), ("o/b.bin", "n/b.bin")]
        );

        // One source for two new files: the first in local order takes it.
        let remote = remote_without(&remote, &["o/b.bin"]);
        let one = plan(&local, &remote, &moving(true, CompareMode::Content));
        assert_eq!(one.moves.len(), 1);
        assert_eq!(one.moves[0].to_relative, "n/a.bin");
        assert_eq!(
            causes(&one),
            [(
                "n/b.bin",
                Some("o/a.bin"),
                MoveFallbackCause::CandidateTaken
            )]
        );
        assert_eq!(
            planned_move_sources(
                &local,
                &remote,
                &IgnoreRules::none(),
                moving(true, CompareMode::Content).moves()
            ),
            BTreeSet::from(["o/a.bin".to_owned()])
        );
    }

    /// The proof budget goes to every file's best candidate first, and a file whose candidates it
    /// left out is named.
    #[test]
    fn the_proof_budget_serves_best_candidates_first_and_names_what_it_left_out() {
        let files = MOVE_PROOF_MD5_BUDGET + 1;
        let local_entries = (0..files)
            .map(|index| (format!("n/{index:05}.bin"), 100 + index as u64))
            .collect::<Vec<_>>();
        let remote_entries = (0..files)
            .map(|index| (format!("o/{index:05}.bin"), 100 + index as u64))
            .collect::<Vec<_>>();
        let mut local = local(
            &local_entries
                .iter()
                .map(|(relative, size)| (relative.as_str(), EntryKind::File, *size, 5_000))
                .collect::<Vec<_>>(),
        );
        let mut remote = remote(
            &remote_entries
                .iter()
                .map(|(relative, size)| (relative.as_str(), EntryKind::File, *size, 5))
                .collect::<Vec<_>>(),
        );
        let options = moving(true, CompareMode::Content);
        let selected = proof(&local, &remote, &options);
        assert_eq!(selected.len(), MOVE_PROOF_MD5_BUDGET);
        assert!(!selected.contains(&format!("o/{:05}.bin", files - 1)));
        for entry in local.entries.values_mut() {
            entry.content_md5 = Some(full(1));
        }
        for entry in remote.entries.values_mut() {
            entry.content_md5 = Some(md5(1));
        }
        let budgeted = plan(&local, &remote, &options);
        assert_eq!(budgeted.moves.len(), MOVE_PROOF_MD5_BUDGET);
        let last = format!("n/{:05}.bin", files - 1);
        assert_eq!(
            causes(&budgeted),
            [(last.as_str(), None, MoveFallbackCause::ProofBudget)]
        );
    }

    /// Without Rename nothing moves; without CopyMove only a move within a folder does. Either way
    /// the new file is named, and no MD5 is asked for a move that could not be made.
    #[test]
    fn a_move_this_dsm_cannot_make_is_named_rename_unsupported() {
        let local = local_with(&[("n/a.bin", SIZE, 5_000, 3), ("o/b.bin", SIZE, 5_000, 3)]);
        let mut remote = remote(&[("o/a.bin", EntryKind::File, SIZE, 5)]);
        served(&mut remote, "o/a.bin", 3);
        let no_rename = PlanOptions {
            server_rename: false,
            rename_evidence: Default::default(),
            ..moving(true, CompareMode::Content)
        };
        assert!(proof(&local, &remote, &no_rename).is_empty());
        let unsupported = plan(&local, &remote, &no_rename);
        assert!(unsupported.moves.is_empty());
        assert_eq!(
            causes(&unsupported),
            [
                ("n/a.bin", None, MoveFallbackCause::RenameUnsupported),
                ("o/b.bin", None, MoveFallbackCause::RenameUnsupported),
            ]
        );

        let no_copy_move = PlanOptions {
            server_copy: false,
            ..moving(true, CompareMode::Content)
        };
        assert_eq!(proof(&local, &remote, &no_copy_move), ["o/a.bin"]);
        let within = plan(&local, &remote, &no_copy_move);
        assert_eq!(within.moves.len(), 1);
        assert_eq!(within.moves[0].to_relative, "o/b.bin");
        assert_eq!(
            causes(&within),
            [("n/a.bin", None, MoveFallbackCause::RenameUnsupported)]
        );
    }

    /// A source is remote-only and nothing the plan must leave alone; an empty file is never a
    /// candidate on either side.
    #[test]
    fn a_source_is_never_empty_protected_dsm_managed_beneath_a_local_file_or_out_of_scope() {
        let options = moving(true, CompareMode::Content);
        let local_files = local_with(&[("n/a.bin", SIZE, 5_000, 3)]);

        let empty = local(&[("n/e.bin", EntryKind::File, 0, 5_000)]);
        let empties = remote(&[("o/e.bin", EntryKind::File, 0, 5)]);
        assert!(proof(&empty, &empties, &options).is_empty());

        for relative in ["o/@eaDir/a.bin", "@eaDir/a.bin"] {
            let managed = remote(&[(relative, EntryKind::File, SIZE, 5)]);
            assert!(
                proof(&local_files, &managed, &options).is_empty(),
                "{relative}"
            );
        }

        let excluded = IgnoreRules::build(&std::env::temp_dir(), &["old/".to_owned()]).unwrap();
        let remote_old = remote(&[("old/a.bin", EntryKind::File, SIZE, 5)]);
        assert!(
            select_move_proof_digests(&local_files, &remote_old, &excluded, options.moves())
                .remote
                .is_empty()
        );

        let mut beneath = local_with(&[("n/a.bin", SIZE, 5_000, 3)]);
        beneath
            .entries
            .extend(local(&[("blocker", EntryKind::File, 1, 1)]).entries);
        let remote_beneath = remote(&[("blocker/a.bin", EntryKind::File, SIZE, 5)]);
        assert!(proof(&beneath, &remote_beneath, &options).is_empty());

        let scoped = PlanOptions {
            scope: Scope::from_parts(&[], &["n".to_owned()]).unwrap(),
            ..options.clone()
        };
        assert!(proof(&local_files, &remote_old, &scoped).is_empty());
        assert_eq!(proof(&local_files, &remote_old, &options), ["old/a.bin"]);

        // A new file the run withheld is no candidate either.
        let mut withheld = local_with(&[("n/a.bin", SIZE, 5_000, 3)]);
        withheld.withhold(
            "n/a.bin",
            SkipReason::Deferred {
                detail: "source-changed: test".to_owned(),
            },
        );
        assert!(proof(&withheld, &remote_old, &options).is_empty());
    }

    /// A mirror plan that finds a remote-only file with only the server-side MD5, read to prove a
    /// move that was not made, keeps it and its folder for the next mirror run, named, instead of
    /// failing for a guard that was deliberately not downloaded.
    #[test]
    fn a_move_source_the_plan_does_not_move_is_kept_with_its_folder_for_the_next_mirror_run() {
        let local = local_with(&[("keep.bin", 3, 5_000, 1)]);
        let mut remote = remote(&[
            ("keep.bin", EntryKind::File, 3, 5),
            ("old", EntryKind::Directory, 0, 0),
            ("old/a.bin", EntryKind::File, SIZE, 5),
            ("gone.bin", EntryKind::File, 4, 5),
        ]);
        served(&mut remote, "keep.bin", 1);
        served(&mut remote, "old/a.bin", 2);
        remote.entries.get_mut("gone.bin").unwrap().content_md5 = Some(full(8));
        let kept = plan(&local, &remote, &moving(true, CompareMode::Content));
        assert_eq!(
            kept.move_sources_kept,
            [KeptMoveSource {
                relative: "old/a.bin".to_owned(),
                remote_path: "/share/root/old/a.bin".to_owned(),
            }]
        );
        assert_eq!(
            kept.post_deletes
                .iter()
                .map(|action| action.relative.as_str())
                .collect::<Vec<_>>(),
            ["gone.bin"],
            "the folder holding the kept source is kept with it"
        );

        // A source with no digest at all is still a defect the plan fails closed on.
        remote.entries.get_mut("old/a.bin").unwrap().content_md5 = None;
        assert!(
            build_plan(
                &RemoteRoot::parse("/share/root").unwrap(),
                &local,
                &remote,
                &IgnoreRules::none(),
                &moving(true, CompareMode::Content),
            )
            .is_err()
        );
    }

    /// A move into a folder whose case-only rename is still to come names the folder by the
    /// spelling the NAS has, and the folder rename is still planned.
    #[test]
    fn a_move_under_a_case_renamed_folder_uses_its_nas_spelling() {
        let mut local = local(&[
            ("photos", EntryKind::Directory, 0, 0),
            ("photos/new.jpg", EntryKind::File, SIZE, 5_000),
        ]);
        fingerprint(&mut local, "photos/new.jpg", 5);
        let mut remote = remote(&[
            ("Photos", EntryKind::Directory, 0, 0),
            ("Photos/old.jpg", EntryKind::File, SIZE, 5),
        ]);
        served(&mut remote, "Photos/old.jpg", 5);
        let plan = plan(&local, &remote, &moving(true, CompareMode::Content));
        let [action] = plan.moves.as_slice() else {
            panic!("one move: {:?}", plan.moves);
        };
        assert_eq!(action.to_remote_path, "/share/root/Photos/new.jpg");
        assert_eq!(action.from_local_relative, "photos/old.jpg");
        assert_eq!(
            action.steps,
            MoveSteps::Rename {
                new_name: "new.jpg".to_owned()
            }
        );
        assert_eq!(plan.renames.len(), 1);
        assert!(plan.post_deletes.is_empty());
    }

    /// A renamed folder of many equal-sized files plans in time linear in its size, its moves
    /// bounded by the proof budget.
    #[test]
    fn planning_a_large_renamed_folder_as_moves_is_not_quadratic() {
        fn renamed(count: usize) -> (LocalInventory, RemoteInventory) {
            let mut local_inventory = local(&[("new", EntryKind::Directory, 0, 0)]);
            let mut remote_inventory = remote(&[]);
            for index in 0..count {
                let mut digest = [0_u8; 16];
                digest[..8].copy_from_slice(&(index as u64).to_le_bytes());
                let relative = format!("new/photo-{index:07}.jpg");
                local_inventory.entries.insert(
                    relative.clone(),
                    LocalEntry {
                        relative: relative.clone(),
                        full_path: PathBuf::from(&relative),
                        kind: EntryKind::File,
                        size: SIZE,
                        mtime_ms: 1_700_000_000_000,
                        identity: Default::default(),
                        times: Default::default(),
                        content_md5: Some(ContentMd5::from_digests(digest, 0, [0; 32])),
                    },
                );
                let relative = format!("old/photo-{index:07}.jpg");
                remote_inventory.entries.insert(
                    relative.clone(),
                    RemoteEntry {
                        relative: relative.clone(),
                        remote_path: format!("/share/root/{relative}"),
                        kind: EntryKind::File,
                        size: SIZE,
                        mtime_seconds: 1_700_000_000,
                        ctime_seconds: None,
                        crtime_seconds: None,
                        digest_nas_time: None,
                        mount_point_type: None,
                        content_md5: Some(ContentMd5::from_bytes(digest)),
                    },
                );
            }
            (local_inventory, remote_inventory)
        }
        let options = moving(true, CompareMode::Content);
        let mut timings = Vec::new();
        for count in [4_000, 16_000] {
            let (local_inventory, remote_inventory) = renamed(count);
            let started = std::time::Instant::now();
            let plan = plan(&local_inventory, &remote_inventory, &options);
            timings.push(started.elapsed().as_secs_f64());
            assert_eq!(plan.moves.len(), count.min(MOVE_PROOF_MD5_BUDGET));
            assert_eq!(
                plan.move_fallbacks.len(),
                count.saturating_sub(MOVE_PROOF_MD5_BUDGET)
            );
        }
        let ratio = timings[1] / timings[0].max(1e-6);
        assert!(
            ratio < 10.0,
            "4x the entries took {ratio:.1}x as long: {timings:?}"
        );
    }

    #[test]
    fn every_fallback_cause_has_a_stable_distinct_name() {
        let names = MoveFallbackCause::ALL
            .iter()
            .map(|cause| cause.as_str())
            .collect::<BTreeSet<_>>();
        assert_eq!(names.len(), MoveFallbackCause::ALL.len());
        for cause in MoveFallbackCause::ALL {
            assert_eq!(cause.to_string(), cause.as_str());
            assert!(!cause.describe().is_empty());
        }
    }

    fn declines(plan: &SyncPlan) -> Vec<(&str, MoveDeclineCause)> {
        plan.moves_declined
            .iter()
            .map(|decline| (decline.relative.as_str(), decline.cause))
            .collect()
    }

    fn with_record(options: PlanOptions, from: &str, record: TwinRecord) -> PlanOptions {
        let mut evidence = options.rename_evidence.clone();
        evidence.records.insert(from.to_owned(), record);
        PlanOptions {
            rename_evidence: evidence,
            ..options
        }
    }

    /// Under `delete = false` a NAS file that was already remote-only is an archive: never renamed
    /// away, whatever its content. Its MD5 is not even asked for; the new file is uploaded and the
    /// decline counted.
    #[test]
    fn under_no_delete_an_archived_remote_only_file_is_never_renamed_away() {
        let mut local = local_with(&[("todo.txt", SIZE, 9_000, 4)]);
        identified(&mut local, "todo.txt", 5);
        let mut remote = remote(&[("old-ideas.txt", EntryKind::File, SIZE, 9)]);
        served(&mut remote, "old-ideas.txt", 4);
        let options = moving(false, CompareMode::Content);
        assert!(proof(&local, &remote, &options).is_empty());
        let archived = plan(&local, &remote, &options);
        assert!(archived.moves.is_empty());
        assert!(archived.move_fallbacks.is_empty(), "counted, not named");
        assert_eq!(
            declines(&archived),
            [("todo.txt", MoveDeclineCause::ArchivedRemoteOnly)]
        );
        assert_eq!(archived.uploads.len(), 1);
        assert!(archived.post_deletes.is_empty());

        // Without the index nothing can be told from an archive: nothing is moved.
        let blind = plan(
            &local,
            &remote,
            &PlanOptions {
                rename_evidence: RenameEvidence::default(),
                ..options.clone()
            },
        );
        assert!(blind.moves.is_empty());
        assert_eq!(
            declines(&blind),
            [("todo.txt", MoveDeclineCause::NoRenameEvidence)]
        );

        // A mirror deletes the archive anyway: content alone moves it.
        let mirrored = plan(&local, &remote, &moving(true, CompareMode::Content));
        assert_eq!(mirrored.moves.len(), 1);
        assert_eq!(mirrored.moves[0].tier, MoveTier::Content);
        assert!(mirrored.moves_declined.is_empty());
    }

    /// A copy and a delete (another inode) that kept the time is tied as a copy-then-delete.
    #[test]
    fn a_copy_then_delete_that_kept_its_time_is_moved() {
        let mut local = local_with(&[("new/a.jpg", SIZE, 7_400, 3)]);
        identified(&mut local, "new/a.jpg", 9);
        let mut remote = remote(&[("old/a.jpg", EntryKind::File, SIZE, 7)]);
        served(&mut remote, "old/a.jpg", 3);
        let mut twin = local.entries["new/a.jpg"].clone();
        twin.identity.inode = 8;
        // The copy kept the second, not the milliseconds.
        twin.times.mtime_ns = 7_000 * 1_000_000;
        let options = with_record(
            moving(false, CompareMode::Content),
            "old/a.jpg",
            record_of(&twin, &remote.entries["old/a.jpg"]),
        );
        let moved = plan(&local, &remote, &options);
        assert_eq!(moved.moves.len(), 1, "{:?}", moved.moves_declined);
        assert_eq!(moved.moves[0].tier, MoveTier::CopyThenDelete);
    }

    /// A NAS file whose local copy went away this window, and a new file that is another inode
    /// with a fresh time: a new file from a template, not that file moved. Uploaded, the original
    /// kept, counted.
    #[test]
    fn a_fresh_copy_of_a_file_whose_twin_went_away_is_not_a_move() {
        let mut local = local_with(&[("todo.txt", SIZE, 900_000, 4)]);
        identified(&mut local, "todo.txt", 5);
        let mut remote = remote(&[("template.txt", EntryKind::File, SIZE, 9)]);
        served(&mut remote, "template.txt", 4);
        let mut twin = local.entries["todo.txt"].clone();
        twin.identity.inode = 6;
        twin.times.mtime_ns = 9_000 * 1_000_000;
        let options = with_record(
            moving(false, CompareMode::Content),
            "template.txt",
            record_of(&twin, &remote.entries["template.txt"]),
        );
        let fresh = plan(&local, &remote, &options);
        assert!(fresh.moves.is_empty());
        assert_eq!(
            declines(&fresh),
            [("todo.txt", MoveDeclineCause::FreshCopy)]
        );
    }

    /// A NAS file changed since the index verified it is not moved on the strength of that record.
    #[test]
    fn a_source_changed_since_the_index_verified_it_is_not_moved() {
        let mut local = local_with(&[("b.txt", SIZE, 9_000, 4)]);
        identified(&mut local, "b.txt", 5);
        let mut remote = remote(&[("a.txt", EntryKind::File, SIZE, 9)]);
        served(&mut remote, "a.txt", 4);
        let mut record = record_of(&local.entries["b.txt"], &remote.entries["a.txt"]);
        record.remote_mtime -= 60;
        let options = with_record(moving(false, CompareMode::Content), "a.txt", record);
        let changed = plan(&local, &remote, &options);
        assert!(changed.moves.is_empty());
        assert_eq!(
            declines(&changed),
            [("b.txt", MoveDeclineCause::RemoteChangedSinceVerified)]
        );
    }

    /// A copy of a file the source still holds is a deliberate duplicate: never a move, counted.
    #[test]
    fn a_copy_of_a_file_the_source_still_holds_is_never_moved() {
        for delete in [false, true] {
            let mut local = local_with(&[("a.txt", SIZE, 9_000, 4), ("b.txt", SIZE, 9_000, 4)]);
            identified(&mut local, "b.txt", 5);
            let mut remote = remote(&[("a.txt", EntryKind::File, SIZE, 9)]);
            served(&mut remote, "a.txt", 4);
            let copied = plan(&local, &remote, &moving(delete, CompareMode::Content));
            assert!(copied.moves.is_empty());
            assert_eq!(copied.uploads.len(), 1);
            assert_eq!(
                copied.moves_declined,
                [MoveDecline {
                    relative: "b.txt".to_owned(),
                    from_relative: Some("a.txt".to_owned()),
                    cause: MoveDeclineCause::LocalTwinPresent,
                }]
            );
        }
    }

    /// A tie by identity (`rename(2)`) ranks above a matching name.
    #[test]
    fn an_inode_match_ranks_above_a_matching_name() {
        let mut local = local_with(&[("new/report.txt", SIZE, 9_000, 4)]);
        identified(&mut local, "new/report.txt", 7);
        let mut remote = remote(&[
            ("old/renamed.txt", EntryKind::File, SIZE, 9),
            ("old/report.txt", EntryKind::File, SIZE, 9),
        ]);
        served(&mut remote, "old/renamed.txt", 4);
        served(&mut remote, "old/report.txt", 4);
        let renamed_twin = local.entries["new/report.txt"].clone();
        let mut copied_twin = renamed_twin.clone();
        copied_twin.identity.inode = 8;
        let options = with_record(
            with_record(
                moving(false, CompareMode::Content),
                "old/report.txt",
                record_of(&copied_twin, &remote.entries["old/report.txt"]),
            ),
            "old/renamed.txt",
            record_of(&renamed_twin, &remote.entries["old/renamed.txt"]),
        );
        let moved = plan(&local, &remote, &options);
        assert_eq!(moved.moves.len(), 1);
        assert_eq!(moved.moves[0].from_relative, "old/renamed.txt");
        assert_eq!(moved.moves[0].tier, MoveTier::RenameIdentity);
        // The same under a mirror, where every remote-only file is a candidate.
        let mirrored = plan(
            &local,
            &remote,
            &PlanOptions {
                delete: true,
                ..options
            },
        );
        assert_eq!(mirrored.moves[0].from_relative, "old/renamed.txt");
    }

    /// Two identical new files and one original whose local copy went away: one move, to the file
    /// that is the original renamed, and one upload.
    #[test]
    fn two_identical_new_files_and_one_vanished_original_give_one_move_and_one_upload() {
        let mut local = local_with(&[
            ("a-copy.txt", SIZE, 9_000, 4),
            ("b-renamed.txt", SIZE, 9_000, 4),
        ]);
        identified(&mut local, "a-copy.txt", 9);
        identified(&mut local, "b-renamed.txt", 7);
        let mut remote = remote(&[("original.txt", EntryKind::File, SIZE, 9)]);
        served(&mut remote, "original.txt", 4);
        let options = with_record(
            moving(false, CompareMode::Content),
            "original.txt",
            record_of(
                &local.entries["b-renamed.txt"],
                &remote.entries["original.txt"],
            ),
        );
        let one = plan(&local, &remote, &options);
        assert_eq!(
            one.moves
                .iter()
                .map(|action| (action.to_relative.as_str(), action.tier))
                .collect::<Vec<_>>(),
            [("b-renamed.txt", MoveTier::RenameIdentity)]
        );
        assert_eq!(
            one.uploads
                .iter()
                .map(|action| action.local.relative.as_str())
                .collect::<Vec<_>>(),
            ["a-copy.txt"]
        );
        assert_eq!(
            causes(&one),
            [(
                "a-copy.txt",
                Some("original.txt"),
                MoveFallbackCause::CandidateTaken
            )]
        );
    }

    /// Under a mirror, a candidate tied by the index ranks above one of the same name.
    #[test]
    fn a_mirror_ranks_tied_candidates_before_content_alone() {
        let mut local = local_with(&[("n/a.txt", SIZE, 9_000, 4)]);
        identified(&mut local, "n/a.txt", 7);
        let mut remote = remote(&[
            ("x/a.txt", EntryKind::File, SIZE, 9),
            ("y/z.txt", EntryKind::File, SIZE, 9),
        ]);
        served(&mut remote, "x/a.txt", 4);
        served(&mut remote, "y/z.txt", 4);
        let options = with_record(
            moving(true, CompareMode::Content),
            "y/z.txt",
            record_of(&local.entries["n/a.txt"], &remote.entries["y/z.txt"]),
        );
        let moved = plan(&local, &remote, &options);
        assert_eq!(moved.moves.len(), 1);
        assert_eq!(moved.moves[0].from_relative, "y/z.txt");
        assert_eq!(moved.moves[0].tier, MoveTier::RenameIdentity);
        assert_eq!(
            rename_evidence_wanted(
                &local,
                &remote,
                &IgnoreRules::none(),
                true,
                CompareMode::Content,
                &Scope::root()
            ),
            [
                ("x/a.txt".to_owned(), "x/a.txt".to_owned()),
                ("y/z.txt".to_owned(), "y/z.txt".to_owned())
            ]
        );
        assert!(
            rename_evidence_wanted(
                &local,
                &remote,
                &IgnoreRules::none(),
                true,
                CompareMode::Force,
                &Scope::root()
            )
            .is_empty()
        );
    }

    #[test]
    fn every_tier_and_decline_cause_has_a_stable_distinct_name() {
        let tiers = MoveTier::ALL
            .iter()
            .map(|tier| tier.to_string())
            .collect::<BTreeSet<_>>();
        assert_eq!(tiers.len(), MoveTier::ALL.len());
        let causes = MoveDeclineCause::ALL
            .iter()
            .map(|cause| cause.to_string())
            .collect::<BTreeSet<_>>();
        assert_eq!(causes.len(), MoveDeclineCause::ALL.len());
        for cause in MoveDeclineCause::ALL {
            assert!(!cause.describe().is_empty());
        }
        assert!(local_times_agree(5_999, 5_000));
        assert!(local_times_agree(5_900, 6_100));
        assert!(!local_times_agree(5_000, 7_000));
    }
}
