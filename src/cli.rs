//! Command-line surface shared by the binary and configuration resolver.
//!
//! Secret *values* deliberately have no command-line argument. Passwords, DSM TOTP seeds,
//! and remote-log bearer tokens may be supplied through a masked prompt, standard input, an
//! OS vault, a referenced file, or a dedicated environment variable at execution time.
//!
//! Options that override a lower layer (`--no-delete`, `--no-quiet`, `--vault`) and options that
//! select between two sources of the same value (`--password-stdin` against `--password-file`)
//! deliberately carry no `conflicts_with`. Clap enforces a conflict against values sourced from
//! the environment as well as the command line, and counts even `SDSYNC_DELETE=false` as present,
//! so a shipped environment file plus the documented override aborts with a usage error before any
//! work happens. Precedence for every such pair is decided by the resolvers in [`crate::config`]
//! and by [`crate::credentials`], never by the parser. `--profiles` against `--all-profiles` keeps
//! its conflict: neither is environment-sourced and neither overrides the other.

use std::path::PathBuf;

use clap::{ArgAction, Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

pub const PASSWORD_ENV: &str = "SDSYNC_PASSWORD";
pub const OTP_ENV: &str = "SDSYNC_OTP";
pub const REMOTE_LOG_TOKEN_ENV: &str = "SDSYNC_REMOTE_LOG_TOKEN";
pub const PLAN_CHANGES_EXIT_CODE: u8 = 10;

/// Shared by every subcommand a DSM dashboard can queue, so the contract is stated once.
const PROGRESS_RECORD_LONG_HELP: &str = "Publish which phase this run is in, and how many items it has counted within that phase, into FILE for a dashboard to poll. FILE names a job by its stem, as `<request id>.<job id>.json`, and both ids must be lowercase hexadecimal; anything else publishes nothing.\n\nThis is deliberately independent of --progress. That option decides whether a human-readable line is rendered to a terminal, and a queued request has no terminal; this one writes a small machine-readable document a supervising process reads. Setting --progress never (which a queued request does) does not suppress the record, and the record is never written to standard output or standard error.\n\nThe record is advisory. A file that cannot be written, a directory that does not exist, or a malformed FILE degrades the run to publishing nothing at all; none of them can fail the operation. Writes are throttled to one every two seconds, so the cost does not scale with the size of the tree, and the file is replaced atomically so a reader never observes a partial document.\n\nAbsent, nothing is published and the command behaves exactly as it did before this option existed.";

const ROOT_LONG_ABOUT: &str = "Push one local folder into a Synology Drive-backed folder through the documented File Station WebAPI.\n\nThe explicit `sync` and `plan` commands are preferred. For compatibility, the former positional form (`synology-drive-sync SOURCE REMOTE ...`) remains representable and is interpreted as `sync`. Local data is authoritative and is never modified. Remote-only data is preserved unless --delete is selected. A local rename or move is carried on the NAS by moving the old file to its new name rather than uploading a duplicate when File Station's server-side MD5 proves the content equal and, without --delete, the verified-pair index (--pair-index) shows the old name's local copy was renamed or moved away: a file that was already remote-only is never renamed away.\n\nConnection and profile files are non-secret. Passwords, TOTP seeds, and logging bearer tokens are accepted only from masked/standard input, an OS vault, a referenced file, or a dedicated environment variable.";

const ROOT_EXAMPLES: &str = "Examples:\n  synology-drive-sync sync ./export /team/export --url https://files.example.com --username mirror-bot\n  synology-drive-sync plan ./export /team/export --profile production --delete --output json\n  synology-drive-sync doctor --profile production\n  synology-drive-sync config validate --profile production\n  synology-drive-sync credentials set-password --profile production\n  synology-drive-sync completions powershell\n  synology-drive-sync manpage > synology-drive-sync.1\n  synology-drive-sync manpage --all ./man\n\nLegacy compatibility:\n  synology-drive-sync ./export /team/export --url https://files.example.com --username mirror-bot\n\nSecrets are never accepted as command-line or TOML values. Configuration may contain only paths to secret files. See `credentials --help` and the Authentication options.";

const SYNC_LONG_ABOUT: &str = "Make the remote File Station folder converge toward the local source. Missing and changed files are uploaded, and empty local directories are created. A renamed or moved file is carried on the NAS (Rename, or CopyMove to another folder) instead of uploaded when File Station's server-side MD5 proves the content equal to a NAS file nothing local pairs with and, without --delete, the verified-pair index (--pair-index, Unix) shows that file's local copy was renamed or moved away; a move is never counted as a deletion, and one that cannot be made is uploaded and named. Other remote-only entries, archives included, are preserved by default. With --delete, the command plans an exact one-way mirror subject to deletion guards.\n\nSOURCE and REMOTE may come from positional arguments or the selected non-secret profile. CLI values override environment values, which override profile values. The local source is never modified. Select multiple complete profile jobs with --profiles or --all-profiles; every job is preflighted before sequential mutation.";

const SYNC_EXAMPLES: &str = "Examples:\n  synology-drive-sync sync ./build /team/releases --profile nas\n  synology-drive-sync sync ./photos /home/Drive/photos --url https://files.example.com --username alice --jobs 4\n  synology-drive-sync sync ./export /team/export --delete --max-delete 25 --progress always\n  printf '%s\\n' \"$DSM_PASSWORD\" | synology-drive-sync sync ./export /team/export --password-stdin --no-vault";

const PLAN_LONG_ABOUT: &str = "Discover and authenticate to File Station, scan both sides, and print the operations a sync would perform without changing the NAS. All comparison, exclusion, and deletion-safety options are identical to `sync`, so a reviewed plan can be repeated as a sync invocation.\n\nWith --exit-code, an empty plan exits 0, a plan with pending changes exits the stable code 10, and operational/configuration failures retain their normal nonzero failure code. This makes plan suitable for CI and service health checks.";

const PLAN_EXAMPLES: &str = "Examples:\n  synology-drive-sync plan ./export /team/export --profile nas\n  synology-drive-sync plan --profile production --delete --output json\n  synology-drive-sync plan ./export /team/export --compare size-only --exclude '*.tmp' --output ndjson\n  synology-drive-sync plan --profile production --exit-code || test $? -eq 10";

const STATUS_LONG_ABOUT: &str = "Report the synchronization state of each entry under a folder, or of one single file, by comparing live local and remote state. Both trees are walked on every invocation, so which entries exist, and their sizes and modification times, are always read fresh.\n\nEach entry is reported as in sync, differing (with the comparison that decided it), missing remotely, remote-only, a local/remote type conflict, or excluded from synchronization. Comparison uses the same code path as `plan` and `sync`, so a status row cannot disagree with what a sync would do.\n\nBy default nothing is stored and every content digest is recomputed. With --status-cache, digests for files whose size, modification time, and filesystem identity are unchanged are reused instead of re-read, and the answer reports how much of it rested on stored evidence and how old the oldest of that evidence is. The directory must be dedicated to the cache; deleting it is always safe and only ever costs time.\n\nResults are paginated and a page can never exceed 200 entries. Use --cursor with the value printed as the next cursor to continue. Totals always describe the whole scope, not the returned page, so a filtered listing still reports honest counts.\n\nThis command never modifies the NAS and cannot force an upload.";

const STATUS_EXAMPLES: &str = "Examples:\n  synology-drive-sync status --profile nas --state attention\n  synology-drive-sync status ./export /team/export --scope reports/q3\n  synology-drive-sync status --profile nas --scope reports/q3/summary.pdf --output json\n  synology-drive-sync status --profile nas --filter invoice --state differs --limit 50\n  synology-drive-sync status --profile nas --all --cursor 'reports/q3/summary.pdf' --output ndjson";

const STATUS_ROLLUP_LONG_ABOUT: &str = "Print the totals recorded by the most recent full `status` pass for each profile, and their combination, reading only the small rollup documents in the status cache directory.

This scans nothing. It walks no local directory, contacts no NAS, and reads no content digest, so it costs one small file read per profile however large the trees are. That is what makes it suitable for a dashboard or a widget polling on a short interval.

The figures are therefore as old as the pass that produced them, and every one of them is reported with the timestamp it was observed at. A profile that has never been observed is named rather than counted as zero, and makes the combined total incomplete: contributing zero would understate what is still pending. When a walk was stopped by its scan budget, the combined total is likewise incomplete and every count in it is a lower bound.

When two profiles cover overlapping trees a combined total would count the same files more than once, so it is withheld and the reason is stated. Pass --profiles with the profiles you expect so that a missing one can be detected; without it, the result is explicitly not complete, because a total cannot be complete over a set nobody has stated.";

const STATUS_ROLLUP_EXAMPLES: &str = "Examples:
  synology-drive-sync status-rollup --status-cache /var/packages/synology-drive-sync/var/state/cache/status
  synology-drive-sync status-rollup --status-cache ./cache --profiles photos,documents --output json";

const RESYNC_LONG_ABOUT: &str = "Re-upload files without comparing them, replacing the remote copy whatever it currently holds. This is the only command that overwrites remote content that may be identical, or newer, than the local file. It never deletes: removing remote-only entries remains a separate `sync --delete` decision.\n\nIt runs in two steps and cannot be collapsed into one. Without --confirm the command only plans: it lists every file it would overwrite, totals the bytes, changes nothing on the NAS, and prints a ticket. Passing that ticket back as --confirm performs the upload.\n\nThe ticket is derived from the exact set of files and bytes you were shown, so confirming proves that set was seen rather than merely that the command was rerun. If the source or destination changed in between, the ticket no longer matches: the command refuses, then immediately prints the new overwrite list and a new ticket in the same output, so a changing NAS never becomes a loop. The ticket carries no clock and does not expire; only a change to what would be overwritten invalidates it.\n\nUse --scope to re-upload one folder or one single file rather than everything.";

const RESYNC_EXAMPLES: &str = "Examples:\n  synology-drive-sync resync --profile nas --scope reports/q3\n  synology-drive-sync resync --profile nas --scope reports/q3 --confirm 4f2a91c0b7d3e685\n  synology-drive-sync resync --profile nas --scope reports/q3/summary.pdf\n  synology-drive-sync resync --profile nas --output json";

const DOCTOR_LONG_ABOUT: &str = "Validate local sources, selected profiles, reverse-proxy routing, required DSM/File Station APIs, authentication, and remote destinations. Target levels are quick (unauthenticated routing/TLS/API discovery), standard (authenticated capabilities/permission/bounded discovery), and extensive (the fullest capability report). The default is standard. Every level is non-mutating unless `target --write-test` is separately supplied; that explicit opt-in runs a disposable create/upload/copy/verify/cleanup probe and must be used only on a prepared non-critical destination.\n\nUse `source` for a local-only scan, --routing-only as the legacy quick check when credentials are intentionally unavailable, or `target` for authenticated target discovery. Without a resolved remote, Standard and Extensive list at most five visible shared-folder roots without selecting one. With a CLI or profile remote, they inspect permission and at most five direct children of that exact destination. Standard and Extensive use normal password and TOTP resolution.";

const DOCTOR_EXAMPLES: &str = "Examples:\n  synology-drive-sync doctor source ./export --hash --output json\n  synology-drive-sync doctor --url https://files.example.com --username mirror-bot --routing-only\n  synology-drive-sync doctor --profile production target /team/export --output json\n  synology-drive-sync doctor --profile acceptance target --write-test\n  synology-drive-sync doctor --config ./config.toml --profiles nas-a,nas-b target --output ndjson";

/// Full CLI parser. An absent subcommand represents the legacy sync form.
#[derive(Debug, Parser)]
#[command(
    name = "synology-drive-sync",
    version = env!("SDSYNC_VERSION"),
    about = "One-way File Station folder sync through a reverse proxy",
    long_about = ROOT_LONG_ABOUT,
    after_help = ROOT_EXAMPLES,
    subcommand_negates_reqs = true,
    subcommand_precedence_over_arg = true,
    disable_help_subcommand = true
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,

    #[command(subcommand)]
    pub command: Option<Command>,

    /// Legacy positional sync invocation retained for compatibility.
    #[command(flatten)]
    pub legacy_sync: SyncArgs,
}

impl Cli {
    /// Parse the process arguments and render any Clap error before exiting.
    pub fn parse_checked() -> Self {
        match Self::try_parse_checked_from(std::env::args_os()) {
            Ok(arguments) => arguments,
            Err(error) => error.exit(),
        }
    }

    /// Parse arguments while rejecting command-local legacy options placed before an explicit
    /// subcommand. Clap otherwise stores those values in the root legacy invocation and silently
    /// leaves the selected subcommand unset.
    pub fn try_parse_checked_from<I, T>(arguments: I) -> std::result::Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let mut command = Self::command();
        let mut matches = command.clone().try_get_matches_from(arguments)?;

        if let Some(subcommand) = matches.subcommand_name().map(str::to_owned) {
            let misplaced = command
                .get_arguments()
                .find(|argument| {
                    !argument.is_global_set()
                        && matches.value_source(argument.get_id().as_str())
                            == Some(clap::parser::ValueSource::CommandLine)
                })
                .map(argument_label);
            if let Some(argument) = misplaced {
                return Err(command.error(
                    clap::error::ErrorKind::ArgumentConflict,
                    format!(
                        "command-specific argument {argument} was provided before the explicit \
                         `{subcommand}` subcommand; place it after the subcommand"
                    ),
                ));
            }
        }

        Self::from_arg_matches_mut(&mut matches).map_err(|error| error.format(&mut command))
    }

    /// Return a uniform view while retaining whether the legacy spelling was used.
    pub fn invocation(&self) -> Invocation<'_> {
        match &self.command {
            Some(Command::Sync(arguments)) => Invocation::Sync {
                arguments,
                legacy: false,
            },
            Some(Command::Plan(arguments)) => Invocation::Plan(arguments),
            Some(Command::Status(arguments)) => Invocation::Status(arguments),
            Some(Command::StatusRollup(arguments)) => Invocation::StatusRollup(arguments),
            Some(Command::Resync(arguments)) => Invocation::Resync(arguments),
            Some(Command::Doctor(arguments)) => Invocation::Doctor(arguments),
            Some(Command::Config(arguments)) => Invocation::Config(arguments),
            Some(Command::Credentials(arguments)) => Invocation::Credentials(arguments),
            Some(Command::Completions(arguments)) => Invocation::Completions(arguments),
            Some(Command::Manpage(arguments)) => Invocation::Manpage(arguments),
            None => Invocation::Sync {
                arguments: &self.legacy_sync,
                legacy: true,
            },
        }
    }
}

fn argument_label(argument: &clap::Arg) -> String {
    if let Some(long) = argument.get_long() {
        format!("`--{long}`")
    } else if let Some(short) = argument.get_short() {
        format!("`-{short}`")
    } else if let Some(name) = argument.get_value_names().and_then(|names| names.first()) {
        format!("`<{name}>`")
    } else {
        format!("`{}`", argument.get_id())
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Invocation<'a> {
    Sync {
        arguments: &'a SyncArgs,
        legacy: bool,
    },
    Plan(&'a PlanArgs),
    Status(&'a StatusArgs),
    StatusRollup(&'a StatusRollupArgs),
    Resync(&'a ResyncArgs),
    Doctor(&'a DoctorArgs),
    Config(&'a ConfigArgs),
    Credentials(&'a CredentialsArgs),
    Completions(&'a CompletionArgs),
    Manpage(&'a ManpageArgs),
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Execute a one-way push into File Station.
    #[command(long_about = SYNC_LONG_ABOUT, after_help = SYNC_EXAMPLES)]
    Sync(SyncArgs),

    /// Show the complete sync plan without modifying the NAS.
    #[command(long_about = PLAN_LONG_ABOUT, after_help = PLAN_EXAMPLES)]
    Plan(PlanArgs),

    /// List the per-file sync state of a folder or a single file.
    #[command(long_about = STATUS_LONG_ABOUT, after_help = STATUS_EXAMPLES)]
    Status(StatusArgs),

    /// Print the stored sync-status totals, per profile and combined, without scanning anything.
    #[command(name = "status-rollup", long_about = STATUS_ROLLUP_LONG_ABOUT, after_help = STATUS_ROLLUP_EXAMPLES)]
    StatusRollup(StatusRollupArgs),

    /// Re-upload files without comparing them, in two steps: plan, then confirm.
    #[command(long_about = RESYNC_LONG_ABOUT, after_help = RESYNC_EXAMPLES)]
    Resync(ResyncArgs),

    /// Diagnose profile, proxy, API discovery, and authentication.
    #[command(long_about = DOCTOR_LONG_ABOUT, after_help = DOCTOR_EXAMPLES)]
    Doctor(DoctorArgs),

    /// Inspect and validate non-secret TOML configuration.
    #[command(
        long_about = "Inspect the active configuration path, validate TOML profiles, or print a non-secret effective profile. Passwords, OTP codes, TOTP seeds, and bearer-token values are never accepted in TOML; profiles may reference secret-file paths or a token environment-variable name only."
    )]
    Config(ConfigArgs),

    /// Store, inspect, or remove OS-vault authentication material.
    Credentials(CredentialsArgs),

    /// Write shell completion source to standard output.
    #[command(alias = "completion")]
    Completions(CompletionArgs),

    /// Write one or every roff manual page.
    #[command(
        long_about = "Write the root roff manual page to standard output. With --all DIRECTORY, create DIRECTORY when needed and write the root page plus a page for every nested subcommand there. Existing generated page names in DIRECTORY are replaced."
    )]
    Manpage(ManpageArgs),
}

#[derive(Debug, Args)]
pub struct PlanArgs {
    #[command(flatten)]
    pub sync: SyncArgs,

    /// Exit 10 when the plan contains pending changes; an empty plan exits 0.
    #[arg(long, help_heading = "Output/Logging")]
    pub exit_code: bool,
}

#[derive(Debug, Args)]
pub struct ResyncArgs {
    #[command(flatten)]
    pub sync: SyncArgs,

    /// Perform the re-upload that this ticket describes.
    #[arg(
        long,
        value_name = "TICKET",
        help_heading = "Resync",
        long_help = "Perform the re-upload described by a ticket printed by a previous planning run. Without this argument the command only plans and never modifies the NAS.\n\nThe ticket identifies the exact set of files and the byte total you were shown. If either side has changed since, it no longer matches: the command refuses to overwrite anything, then prints the new overwrite list and a new ticket so the next attempt describes what would actually happen. Tickets carry no timestamp and never expire on their own."
    )]
    pub confirm: Option<String>,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    #[command(flatten)]
    pub sync: SyncArgs,

    /// Match this substring against the file name, case-insensitively.
    #[arg(
        long,
        value_name = "SUBSTRING",
        help_heading = "Status",
        long_help = "Return only entries whose final path component contains this substring, compared case-insensitively. This narrows which rows are listed; it never changes the reported totals, which always describe the whole scope."
    )]
    pub filter: Option<String>,

    /// Report only these states. May be repeated. Defaults to every state.
    #[arg(
        long = "state",
        value_name = "STATE",
        value_enum,
        action = ArgAction::Append,
        conflicts_with = "all",
        help_heading = "Status",
        long_help = "Report only the named states; may be repeated. `attention` is a shorthand for the four states that need a person to act: type-conflict, missing-remote, differs, and remote-only. It is the set a file-status view should request for its default listing.\n\nThe command's own default is every state, because an explicit listing is the better default for a command line. Filtering narrows the rows returned and never the reported totals."
    )]
    pub states: Vec<StateArg>,

    /// Report every state explicitly, including in-sync and excluded entries.
    #[arg(long, help_heading = "Status")]
    pub all: bool,

    /// Maximum entries to return, 1 through 200.
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u16).range(1..=200),
        help_heading = "Status",
        long_help = "Maximum entries in the returned page, between 1 and 200. The 200-entry ceiling is enforced by the query engine itself, so no invocation can request an unbounded listing."
    )]
    pub limit: Option<u16>,

    /// Resume the listing after this entry, using a previously printed next cursor.
    #[arg(
        long,
        value_name = "CURSOR",
        help_heading = "Status",
        long_help = "Resume after the entry this cursor names, continuing a previous page. A cursor is a position, not a snapshot: the next page is computed from current state, so a cursor stays usable even if the entry it names has since been deleted."
    )]
    pub cursor: Option<String>,

    /// Include entries excluded by ignore rules or as DSM-managed.
    #[arg(long, help_heading = "Status")]
    pub include_excluded: bool,

    /// Reuse content digests stored in this directory instead of recomputing them.
    #[arg(
        long = "status-cache",
        value_name = "DIR",
        env = "SDSYNC_STATUS_CACHE_DIR",
        help_heading = "Status",
        long_help = "Reuse content digests stored under DIR for files whose size, modification time, and filesystem identity are unchanged, instead of re-reading every byte and asking File Station to recompute every server-side MD5.\n\nThis is a cache, not a record: deleting the cache files in DIR is always safe and costs only time. DIR must be dedicated to this cache -- it keeps itself under 32 MiB by deleting its own files, so a directory that also holds other files is refused with a warning and the status runs uncached. The first use writes a small .sdsync-status-cache marker file there. No path that deletes, uploads, or server-copies ever reads it, so a stale entry can make a status listing late, never a synchronization wrong. The reported staleness is the age of the oldest evidence any answer rests on.\n\nThe directory must be private -- it is trusted input, so it is refused if it grants write access to group or other. Absent, nothing is stored or read and status behaves exactly as it did before this option existed."
    )]
    pub status_cache: Option<PathBuf>,

    /// Ignore stored digests, recompute from live evidence, and rewrite the cache.
    #[arg(
        long = "status-cache-refresh",
        env = "SDSYNC_STATUS_CACHE_REFRESH",
        help_heading = "Status",
        long_help = "Ignore every stored digest, recompute the answer from live evidence, and rewrite the cache with what this run observed. This is what a refresh control should invoke. Without --status-cache it does nothing, because there is no cache to ignore."
    )]
    pub status_cache_refresh: bool,

    /// Treat stored digests older than this many days as absent.
    #[arg(
        long = "status-cache-max-age",
        value_name = "DAYS",
        env = "SDSYNC_STATUS_CACHE_MAX_AGE",
        value_parser = clap::value_parser!(u16).range(1..=3650),
        help_heading = "Status",
        long_help = "Treat a stored digest older than DAYS as absent, so a tree that never changes is still verified end to end on a bounded cadence. A scheduled synchronization refreshes evidence long before this matters; it is the backstop for a destination that is only synchronized on demand."
    )]
    pub status_cache_max_age: Option<u16>,

    /// Re-verify this many cached entries against live evidence on each run.
    #[arg(
        long = "status-cache-canary",
        value_name = "N",
        env = "SDSYNC_STATUS_CACHE_CANARY",
        value_parser = clap::value_parser!(u16).range(0..=1000),
        help_heading = "Status",
        long_help = "Withhold N cached entries from reuse each run and recompute them live, then compare. This is a detector for systematic cache error, not a sweep: a single disagreement discards the entire cache and recomputes the whole answer, because one wrong entry is evidence about the file rather than about that entry. Set 0 to disable, at the cost of a cache that can be broadly wrong with nothing noticing."
    )]
    pub status_cache_canary: Option<u16>,
}

/// Inputs to one stored-totals read. Deliberately tiny: this command touches nothing else.
#[derive(Debug, Args)]
pub struct StatusRollupArgs {
    /// Read the rollup documents stored under this directory.
    #[arg(
        long = "status-cache",
        value_name = "DIR",
        env = "SDSYNC_STATUS_CACHE_DIR",
        help_heading = "Status"
    )]
    pub status_cache: PathBuf,

    /// The profiles expected to be present, comma-separated.
    #[arg(
        long,
        value_name = "NAMES",
        value_delimiter = ',',
        help_heading = "Status",
        long_help = "The profiles that ought to have been observed, comma-separated. A named profile with no stored totals is reported as never observed and makes the combined total incomplete, rather than contributing zero and understating what is pending. Without this the result is explicitly incomplete, because a total cannot be complete over a set nobody has stated."
    )]
    pub profiles: Vec<String>,
}

#[derive(Debug, Args)]
pub struct GlobalArgs {
    /// Read non-secret settings from this TOML file.
    #[arg(
        long,
        global = true,
        env = "SDSYNC_CONFIG",
        value_name = "FILE",
        help_heading = "Connection"
    )]
    pub config: Option<PathBuf>,

    /// Select a profile from --config (defaults to the file's default-profile).
    #[arg(
        long,
        global = true,
        env = "SDSYNC_PROFILE",
        value_name = "NAME",
        help_heading = "Connection"
    )]
    pub profile: Option<String>,

    /// Borrow the package daemon's DSM session from standard input, and hand it back at the end.
    ///
    /// For the package daemon only: standard input must be the anonymous socket it passes, which
    /// carries the session in and takes it back out. Hidden, and deliberately no `env`: neither
    /// the session nor the request for one travels in argv or the environment.
    #[arg(long = "session-stdin", global = true, hide = true)]
    pub session_stdin: bool,

    #[command(flatten)]
    pub output: OutputArgs,
}

/// Arguments common to `sync`, `plan`, and the legacy sync spelling.
#[derive(Debug, Args)]
pub struct SyncArgs {
    /// Authoritative local folder; may instead be set by the selected profile.
    #[arg(value_name = "SOURCE", help_heading = "Sync")]
    pub source: Option<PathBuf>,

    /// File Station logical path, e.g. /team/export; may come from the profile.
    #[arg(value_name = "REMOTE", help_heading = "Sync")]
    pub remote: Option<String>,

    /// Compatibility spelling for `plan`; inspect changes without modifying the NAS.
    #[arg(long, help_heading = "Safety")]
    pub dry_run: bool,

    #[command(flatten)]
    pub connection: ConnectionArgs,

    #[command(flatten)]
    pub authentication: AuthenticationArgs,

    #[command(flatten)]
    pub behavior: SyncBehaviorArgs,

    #[command(flatten)]
    pub safety: SafetyArgs,

    #[command(flatten)]
    pub network: NetworkArgs,

    #[command(flatten)]
    pub batch: BatchArgs,
}

/// Select complete named profile jobs for one preflighted sequential batch.
#[derive(Debug, Args, Default)]
pub struct BatchArgs {
    /// Select comma-separated profile jobs. May be repeated; execution is deterministic by profile name.
    #[arg(
        long,
        value_name = "NAME[,NAME...]",
        value_delimiter = ',',
        action = ArgAction::Append,
        conflicts_with = "all_profiles",
        help_heading = "Batch"
    )]
    pub profiles: Vec<String>,

    /// Select every named profile in deterministic configuration order.
    #[arg(long, conflicts_with = "profiles", help_heading = "Batch")]
    pub all_profiles: bool,

    /// Refuse a batch whose combined planned deletions exceed N.
    #[arg(
        long,
        env = "SDSYNC_MAX_TOTAL_DELETE",
        value_name = "N",
        help_heading = "Batch"
    )]
    pub max_total_delete: Option<usize>,
}

impl BatchArgs {
    pub fn requested(&self) -> bool {
        self.all_profiles || !self.profiles.is_empty()
    }
}

#[derive(Debug, Args)]
pub struct ConnectionArgs {
    /// Public reverse-proxy base URL; HTTPS is required unless --allow-http is set.
    #[arg(
        long,
        env = "SDSYNC_URL",
        value_name = "URL",
        help_heading = "Connection"
    )]
    pub url: Option<String>,

    /// Dedicated DSM account with File Station and destination access.
    #[arg(
        long,
        env = "SDSYNC_USERNAME",
        value_name = "USER",
        help_heading = "Connection"
    )]
    pub username: Option<String>,
}

#[derive(Debug, Args)]
pub struct AuthenticationArgs {
    /// Read the DSM password from the first line of standard input.
    #[arg(long, env = "SDSYNC_PASSWORD_STDIN", help_heading = "Authentication")]
    pub password_stdin: bool,

    /// Read the DSM password from FILE; the file contents are never stored in config.
    #[arg(
        long,
        env = "SDSYNC_PASSWORD_FILE",
        value_name = "FILE",
        help_heading = "Authentication"
    )]
    pub password_file: Option<PathBuf>,

    /// Read DSM's Base32 TOTP seed or otpauth URI from FILE.
    #[arg(
        long,
        env = "SDSYNC_TOTP_SECRET_FILE",
        value_name = "FILE",
        help_heading = "Authentication"
    )]
    pub totp_secret_file: Option<PathBuf>,

    /// Do not read the password or TOTP seed from the OS credential vault.
    #[arg(long, env = "SDSYNC_NO_VAULT", help_heading = "Authentication")]
    pub no_vault: bool,

    /// Enable OS-vault lookup even when the profile or environment sets no-vault.
    #[arg(long, help_heading = "Authentication")]
    pub vault: bool,
}

#[derive(Debug, Args)]
pub struct SyncBehaviorArgs {
    /// File comparison strategy.
    #[arg(long, env = "SDSYNC_COMPARE", value_enum, help_heading = "Sync")]
    pub compare: Option<CompareArg>,

    /// Maximum number of concurrent uploads (1 through 16).
    #[arg(
        long,
        env = "SDSYNC_JOBS",
        value_name = "N",
        value_parser = clap::value_parser!(u8).range(1..=16),
        help_heading = "Sync"
    )]
    pub jobs: Option<u8>,

    /// Add a gitignore-style exclusion. May be repeated.
    #[arg(
        long = "exclude",
        value_name = "PATTERN",
        action = ArgAction::Append,
        help_heading = "Sync",
        long_help = "Add a gitignore-style exclusion; may be repeated. Patterns are matched in the order given, and a pattern beginning with `!` negates a prior match instead of excluding it, exactly like a .gitignore line. This makes it possible to exclude everything and then re-include a narrow subset. For example, `--exclude '*' --exclude '!*.pdf'` excludes every file except PDFs."
    )]
    pub excludes: Vec<String>,

    /// Restrict the run to a SOURCE-relative file or folder (its whole subtree). May be repeated.
    #[arg(
        long = "scope",
        value_name = "PATH",
        action = ArgAction::Append,
        help_heading = "Sync",
        long_help = "Restrict the run to one SOURCE-relative path, naming either a folder (its whole subtree) or a single file. The path is relative to SOURCE: it is not absolute and not a pattern. Entries outside the scope are neither compared nor modified.\n\nMirror deletion is restricted to the scope as well: with --delete, only remote-only entries inside the scope are considered, never the rest of the destination. The deletion guards still apply and are evaluated against the scoped counts, so scope-mirroring a folder whose local contents were all removed still requires --allow-empty-source.\n\nBecause only the scope is scanned, the check for paths that differ only by letter case covers the scope alone. A scoped run cannot create a collision outside it, but a clean scoped result is not a whole-tree result.\n\nThis never implies --compare force. Scoping selects what is examined; it does not change how it is compared.

Repeat --scope, or add --scope-shallow, to restrict sync and plan to a set of paths. Paths beneath another --scope are dropped, and a --scope wins over a --scope-shallow of the same folder. status and resync take one --scope only."
    )]
    pub scope: Vec<String>,

    /// Restrict the run to a SOURCE-relative folder's direct children. May be repeated.
    #[arg(
        long = "scope-shallow",
        value_name = "PATH",
        action = ArgAction::Append,
        help_heading = "Sync",
        long_help = "Restrict the run to the files directly inside one SOURCE-relative folder (\"\" or / for the source root); may be repeated, and combined with --scope. Nothing deeper is listed, compared, written or deleted: a subfolder of a shallow folder is left exactly as it is on both sides, never created, replaced or deleted, because its contents are not read. The folder itself may be created, never deleted. With --delete, only remote-only files directly inside the folder are deletion candidates. A run takes at most 1024 --scope and --scope-shallow paths in all. For sync and plan only; the realtime daemon passes it for folders where only files changed."
    )]
    pub scope_shallow: Vec<String>,

    /// How post-run reconciliation proves content (operator escape hatch, not a profile key).
    ///
    /// `carry` (the default) re-lists both sides in full, verifies live every path the run
    /// touched plus a canary sample, and carries the plan pass's digests for untouched pairs whose
    /// facts did not move. `full` re-verifies every pair live, as before.
    #[arg(long, value_enum, hide = true, help_heading = "Sync")]
    pub reconcile: Option<ReconcileArg>,

    /// Untouched pairs reconciliation re-verifies live as a canary (default 25; 2 under --scope).
    #[arg(long, value_name = "N", hide = true, help_heading = "Sync")]
    pub reconcile_canary: Option<usize>,

    /// Memory this run may use, in MiB, instead of what the kernel reports (CLI only).
    ///
    /// Linux reads the cgroup limit and `MemAvailable`; elsewhere the check is skipped unless this
    /// is given. A tree whose estimated need exceeds the budget is refused by name
    /// (`tree_too_large_for_memory`) before it is listed.
    #[arg(long, value_name = "MIB", hide = true, help_heading = "Sync")]
    pub memory_budget: Option<u64>,

    /// Keep verified-pair evidence in DIRECTORY so unchanged files are not re-read every run.
    #[arg(
        long,
        value_name = "DIRECTORY",
        help_heading = "Sync",
        long_help = "Keep a verified-pair index in DIRECTORY (one file per profile, `<profile>.redb`; a profile name over 64 characters is filed under its first 48 characters, a hyphen and 16 hex digits of the name's SHA-256). After a content comparison proves a pair equal with two live MD5s, the facts both sides had are stored with the digest: local size, modification and status-change time, device and inode; NAS size, modification, change and creation time. A later run whose fresh facts still match exactly on both sides takes the stored digest instead of reading the file and asking the NAS to read its copy, so a run where nothing changed costs the listing, not a read of the whole share on both sides.\n\nA stored digest only ever suppresses an upload. It is MD5-only, so no deletion guard and no server-side copy can use it, and it is never stored for a pair that differed. Without --delete, the index is also what tells a renamed file from an archive: a NAS file is moved to a renamed file's new name only when its record shows the local copy at the old name is gone and the new file is that file (the same inode, size and modification time) or a copy that kept its time; the move is still proven by a live MD5. Every run re-verifies a canary sample live (--pair-index-canary); a disagreement discards the whole index, re-verifies everything live in the same run and is reported as pair-index-canary-mismatch. Evidence older than --pair-index-max-age is re-verified, spread across the second half of that window. Content comparison only, and Unix only: Windows exposes no status-change time to a directory walk.\n\nThe directory must be private (no group or other write access) and is claimed with a .sdsync-pair-index marker; a directory holding anything else is refused. Every way the index cannot be used (locked, corrupt, unsafe, a full disk) is a named warning and a fully live run, never a failed one. Off unless given."
    )]
    pub pair_index: Option<PathBuf>,

    /// Ignore the stored evidence for this run and rebuild it from live digests.
    #[arg(long, requires = "pair_index", help_heading = "Sync")]
    pub pair_index_refresh: bool,

    /// Re-verify stored evidence older than DAYS (default 30), spread across the second half.
    #[arg(long, value_name = "DAYS", requires = "pair_index", value_parser = clap::value_parser!(u32).range(1..=3650), help_heading = "Sync")]
    pub pair_index_max_age: Option<u32>,

    /// Stored pairs re-verified live every run as a canary (default 25; 2 under --scope).
    #[arg(long, value_name = "N", requires = "pair_index", help_heading = "Sync")]
    pub pair_index_canary: Option<usize>,

    /// The index's page cache, in MiB (default 8, at most 64).
    #[arg(long, value_name = "MIB", requires = "pair_index", value_parser = clap::value_parser!(u64).range(1..=64), hide = true, help_heading = "Sync")]
    pub pair_index_cache_mib: Option<u64>,

    /// How files are written on the NAS: atomic (default) or direct.
    #[arg(
        long,
        value_name = "MODE",
        value_enum,
        help_heading = "Sync",
        long_help = "How a file reaches its NAS name. `atomic` (the default): it is uploaded to a temporary ~sdsync-part- name in the same folder, verified there (length, modification time and File Station's MD5), and only then renamed to its final name; an existing file is first renamed aside to a ~sdsync-prev- name and deleted once the new one is in place. A reader of the NAS never sees a partial file under the final name, and a crash, kill or power loss at any point leaves the old version or the new one; the next run finishes or rolls back what was interrupted. During a replacement the final name is absent for one round trip between the two renames; a crash inside it leaves the name empty, the old version whole beside it, until the next run puts it back. Needs SYNO.FileStation.Rename; a DSM without it gets nothing written and every planned path named `deposit-not-atomic-unavailable`.

`direct`: upload straight to the final name, as before. Fewer requests per file, but a run killed mid-upload can leave a partial or torn file under the final name. Every run in this mode is named `deposit-not-atomic`."
    )]
    pub deposit: Option<DepositArg>,

    /// Where the atomic deposit keeps its journal (default: the per-user state directory).
    #[arg(
        long,
        value_name = "DIRECTORY",
        help_heading = "Sync",
        long_help = "Keep the atomic deposit's journal in DIRECTORY: one `<owner>.journal` and `<owner>.lock` per profile and destination, where the owner is twelve hex digits of a SHA-256 over the profile, the NAS destination, the server and the account. Every upload and server copy is recorded there before its first byte is sent, so the next run can finish or roll back whatever an interrupted run left, and only ever touches NAS files this journal names. The lock keeps two runs of one profile from interleaving. The directory must be private (no group or other write access). If the journal cannot be written, nothing is uploaded and the run fails with `deposit-journal-unavailable`, `-locked`, `-unsafe` or `-corrupt`.

Default: $XDG_STATE_HOME/synology-drive-sync/deposit (or ~/.local/state/...) on Linux, ~/Library/Application Support/synology-drive-sync/deposit on macOS, %LOCALAPPDATA%\\synology-drive-sync\\deposit on Windows. The DSM package uses its own state directory."
    )]
    pub deposit_journal: Option<PathBuf>,
}

/// How files reach their NAS name. See [`SyncBehaviorArgs::deposit`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DepositArg {
    #[default]
    Atomic,
    Direct,
}

/// How post-run reconciliation proves content. See [`SyncBehaviorArgs::reconcile`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum ReconcileArg {
    #[default]
    Carry,
    Full,
}

#[derive(Debug, Args)]
pub struct SafetyArgs {
    /// Delete remote-only entries and permit remote type replacement.
    #[arg(long, env = "SDSYNC_DELETE", help_heading = "Safety")]
    pub delete: bool,

    /// Preserve remote-only entries even when the profile or environment selects delete. A local
    /// rename the verified-pair index shows is still carried by moving the old file.
    #[arg(long, help_heading = "Safety")]
    pub no_delete: bool,

    /// Permit --delete when the local scan contains no payload files.
    #[arg(long, env = "SDSYNC_ALLOW_EMPTY_SOURCE", help_heading = "Safety")]
    pub allow_empty_source: bool,

    /// Refuse a plan containing more than N remote deletions.
    #[arg(
        long,
        env = "SDSYNC_MAX_DELETE",
        value_name = "N",
        help_heading = "Safety"
    )]
    pub max_delete: Option<usize>,
}

#[derive(Debug, Args)]
pub struct NetworkArgs {
    /// Retry transient metadata and upload failures this many times (0 through 5).
    #[arg(
        long,
        env = "SDSYNC_RETRIES",
        value_name = "N",
        value_parser = clap::value_parser!(u8).range(0..=5),
        help_heading = "Network"
    )]
    pub retries: Option<u8>,

    /// Request timeout in seconds; an upload that keeps moving is not cut by it. Control-plane requests are capped at 10 seconds.
    #[arg(
        long,
        env = "SDSYNC_TIMEOUT",
        value_name = "SECONDS",
        value_parser = clap::value_parser!(u64).range(1..),
        help_heading = "Network",
        long_help = "Request timeout in seconds. An upload attempt is bounded three ways instead: it ends when the connection takes no bytes for min(SECONDS, 300) seconds, and is retried; it ends when it has run longer than max(SECONDS, file size / 16 KiB/s), and is not retried; and after its last byte it waits SECONDS for DSM's answer, plus up to 1024 seconds for the bytes the connection was still carrying. So an upload that keeps moving at 16 KiB/s or more is never cut by SECONDS. Every other request, and background operations such as MD5 and CopyMove, keep SECONDS as a plain timeout. Control-plane requests are capped at 10 seconds."
    )]
    pub timeout: Option<u64>,

    /// Cap upload throughput in bytes per second; unlimited when unset.
    #[arg(
        long,
        env = "SDSYNC_MAX_RATE",
        value_name = "BYTES_PER_SECOND",
        value_parser = clap::value_parser!(u64).range(1..),
        help_heading = "Network",
        long_help = "Cap upload throughput at N bytes per second. The budget is shared by every concurrent upload, so --jobs divides the limit instead of multiplying it. The value is a plain byte count, like the other numeric options: 1048576 is 1 MiB/s. Uploads are unlimited when this is unset. A limit stretches every transfer by definition. At 16 KiB/s or more an upload's own ceiling allows for it; below that, raise --timeout to cover the largest single upload at the limited rate, or the run stops with a configuration error before sending it."
    )]
    pub max_rate: Option<u64>,

    /// TCP/TLS connection timeout in seconds.
    #[arg(
        long,
        env = "SDSYNC_CONNECT_TIMEOUT",
        value_name = "SECONDS",
        value_parser = clap::value_parser!(u64).range(1..),
        help_heading = "Network"
    )]
    pub connect_timeout: Option<u64>,

    /// Add a PEM CA certificate for a private reverse-proxy PKI.
    #[arg(
        long,
        env = "SDSYNC_CA_CERTIFICATE",
        value_name = "PEM",
        help_heading = "Network"
    )]
    pub ca_certificate: Option<PathBuf>,

    /// Allow HTTP. Intended only for controlled LAN testing.
    #[arg(long, env = "SDSYNC_ALLOW_HTTP", help_heading = "Network")]
    pub allow_http: bool,

    /// Disable TLS certificate verification. Prefer --ca-certificate.
    #[arg(
        long,
        env = "SDSYNC_DANGER_ACCEPT_INVALID_CERTS",
        help_heading = "Network"
    )]
    pub danger_accept_invalid_certs: bool,
}

#[derive(Debug, Args)]
pub struct OutputArgs {
    /// Increase diagnostic detail; repeat as -vv. Raises severity even under --quiet.
    #[arg(
        short = 'v',
        long,
        global = true,
        action = ArgAction::Count,
        help_heading = "Output/Logging"
    )]
    pub verbose: u8,

    /// Suppress non-error human diagnostics and progress output.
    #[arg(
        short = 'q',
        long = "quiet",
        global = true,
        env = "SDSYNC_QUIET",
        help_heading = "Output/Logging"
    )]
    pub quiet: bool,

    /// Re-enable terminal diagnostics when the profile or environment sets quiet.
    #[arg(long = "no-quiet", global = true, help_heading = "Output/Logging")]
    pub no_quiet: bool,

    /// Set the minimum log severity; overrides -v and profile verbosity.
    #[arg(
        long,
        global = true,
        env = "SDSYNC_LOG_LEVEL",
        value_enum,
        help_heading = "Output/Logging"
    )]
    pub log_level: Option<LogLevel>,

    /// Choose human-readable or JSON structured logs.
    #[arg(
        long,
        global = true,
        env = "SDSYNC_LOG_FORMAT",
        value_enum,
        help_heading = "Output/Logging"
    )]
    pub log_format: Option<LogFormat>,

    /// Append logs to FILE in addition to standard error.
    #[arg(
        long,
        global = true,
        env = "SDSYNC_LOG_FILE",
        value_name = "FILE",
        help_heading = "Output/Logging"
    )]
    pub log_file: Option<PathBuf>,

    /// Send structured log events to this HTTPS collector endpoint.
    #[arg(
        long,
        global = true,
        env = "SDSYNC_REMOTE_LOG_URL",
        value_name = "URL",
        help_heading = "Output/Logging"
    )]
    pub remote_log_url: Option<String>,

    /// Read the remote-log bearer token from FILE.
    #[arg(
        long,
        global = true,
        env = "SDSYNC_REMOTE_LOG_TOKEN_FILE",
        value_name = "FILE",
        help_heading = "Output/Logging"
    )]
    pub remote_log_token_file: Option<PathBuf>,

    /// Read the remote-log bearer token from environment variable NAME.
    #[arg(
        long,
        global = true,
        env = "SDSYNC_REMOTE_LOG_TOKEN_ENV",
        value_name = "NAME",
        help_heading = "Output/Logging",
        long_help = "Read the remote-log bearer token from environment variable NAME. If neither token-source option is present, SDSYNC_REMOTE_LOG_TOKEN is used. This argument carries a variable name, never the token value."
    )]
    pub remote_log_token_env: Option<String>,

    /// Decide whether remote logging failure is tolerated.
    #[arg(
        long,
        global = true,
        env = "SDSYNC_REMOTE_LOG_MODE",
        value_enum,
        help_heading = "Output/Logging"
    )]
    pub remote_log_mode: Option<RemoteLogMode>,

    /// Control terminal progress rendering.
    #[arg(
        long,
        global = true,
        env = "SDSYNC_PROGRESS",
        value_enum,
        help_heading = "Output/Logging"
    )]
    pub progress: Option<ProgressMode>,

    /// Publish which phase a queued dashboard request is in, into this file.
    ///
    /// Global for the same reason every other option in this group is: a caller should not have to
    /// know whether it belongs before or after the subcommand. That matters more here than
    /// elsewhere, because the caller is a shell script appending it at seven different sites, and
    /// [`Cli::try_parse_checked_from`] rejects a *command-local* option placed before an explicit
    /// subcommand -- which would turn a placement detail into a failed run.
    ///
    /// Deliberately no `env`, unlike its neighbour. The DSM manager runs the core several times
    /// for unrelated things in the same process, and an inherited variable would have every one of
    /// them overwrite the same record; the manager therefore passes this explicitly, only to the
    /// invocation the record describes.
    #[arg(
        long = "progress-record",
        global = true,
        value_name = "FILE",
        help_heading = "Output/Logging",
        long_help = PROGRESS_RECORD_LONG_HELP
    )]
    pub progress_record: Option<PathBuf>,

    /// Also write each finished sync or plan job's result to FILE, as NDJSON.
    ///
    /// One `sdsync.result-record.v1` line per job, written atomically when the command finishes,
    /// whatever `--output` says, so a supervisor can read the counts without parsing the output
    /// shown to a person. Like `--progress-record`, deliberately no `env`.
    #[arg(
        long = "result-record",
        global = true,
        value_name = "FILE",
        help_heading = "Output/Logging"
    )]
    pub result_record: Option<PathBuf>,

    /// Select command-result output independently from diagnostic logs.
    #[arg(
        long,
        global = true,
        env = "SDSYNC_OUTPUT",
        value_enum,
        help_heading = "Output/Logging"
    )]
    pub output: Option<OutputFormat>,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    #[command(flatten)]
    pub connection: ConnectionArgs,

    #[command(flatten)]
    pub authentication: AuthenticationArgs,

    #[command(flatten)]
    pub network: NetworkArgs,

    #[command(flatten)]
    pub batch: BatchArgs,

    /// Optionally validate access to this File Station logical path.
    #[arg(
        long,
        env = "SDSYNC_REMOTE",
        value_name = "REMOTE",
        help_heading = "Sync"
    )]
    pub remote: Option<String>,

    /// Stop after TLS, reverse-proxy, and API-discovery checks; do not authenticate.
    #[arg(long, help_heading = "Safety")]
    pub routing_only: bool,

    /// Select diagnostic depth. Extensive remains non-mutating unless --write-test is also set.
    #[arg(long, value_enum, help_heading = "Target diagnostic")]
    pub level: Option<DoctorLevel>,

    #[command(subcommand)]
    pub action: Option<DoctorAction>,
}

#[derive(Debug, Subcommand)]
pub enum DoctorAction {
    /// Validate a local source without contacting DSM or modifying any file.
    Source(DoctorSourceArgs),
    /// Diagnose one File Station destination; optionally run a disposable write probe.
    Target(DoctorTargetArgs),
}

#[derive(Debug, Args)]
pub struct DoctorSourceArgs {
    /// Local source folder; may instead come from each selected profile.
    #[arg(value_name = "SOURCE", help_heading = "Source diagnostic")]
    pub source: Option<PathBuf>,

    /// Read every payload file and verify a stable MD5/CRC32/SHA-256 snapshot.
    #[arg(long, help_heading = "Source diagnostic")]
    pub hash: bool,

    /// Add a gitignore-style exclusion for this diagnostic. May be repeated.
    #[arg(
        long = "exclude",
        value_name = "PATTERN",
        action = ArgAction::Append,
        help_heading = "Source diagnostic"
    )]
    pub excludes: Vec<String>,
}

#[derive(Debug, Args)]
pub struct DoctorTargetArgs {
    /// File Station logical destination; may instead come from each selected profile.
    #[arg(value_name = "REMOTE", help_heading = "Target diagnostic")]
    pub remote: Option<String>,

    /// Create, upload, verify, optionally server-copy, and remove a unique disposable probe.
    #[arg(long, help_heading = "Target diagnostic")]
    pub write_test: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DoctorLevel {
    /// Check routing, TLS policy, and DSM/File Station API discovery without authentication.
    Quick,
    /// Authenticate and inspect capabilities, destination permissions, and remote inventory.
    Standard,
    /// Add the fullest capability report; mutation still requires the separate --write-test flag.
    Extensive,
}

impl DoctorLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Quick => "quick",
            Self::Standard => "standard",
            Self::Extensive => "extensive",
        }
    }
}

#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub action: ConfigAction,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Subcommand)]
pub enum ConfigAction {
    /// Print the selected or platform-default configuration path.
    Path,
    /// Write a commented starter configuration to the selected or platform-default path.
    #[command(
        long_about = "Write the documented starter configuration to --config, or to the platform-default path when --config is absent. Missing parent directories are created. An existing file is never replaced without --force, and the starter file contains placeholder values that must be edited before use. It is non-secret by construction: it configures only secret-file paths and a token environment-variable name, never a secret value."
    )]
    Init {
        /// Replace an existing configuration file. Its previous contents are lost.
        #[arg(long)]
        force: bool,
    },
    /// Parse and validate the configuration and selected profile without contacting DSM.
    Validate,
    /// Print effective non-secret values for the selected profile.
    #[command(
        long_about = "Print the selected profile after path resolution and built-in defaults are applied. Secret values can never appear: password, TOTP, OTP, and bearer-token material are excluded by the TOML schema. Secret-file paths and token environment-variable names may be shown."
    )]
    Show,
}

#[derive(Debug, Args)]
pub struct CredentialsArgs {
    #[command(subcommand)]
    pub action: CredentialAction,
}

impl CredentialsArgs {
    pub fn profile(&self) -> &CredentialProfileArgs {
        match &self.action {
            CredentialAction::SetPassword(arguments) => &arguments.profile,
            CredentialAction::SetTotp(arguments) => &arguments.profile,
            CredentialAction::Status(arguments) => &arguments.profile,
            CredentialAction::Remove(arguments) => &arguments.profile,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum CredentialAction {
    /// Store or replace a DSM password using a prompt, stdin, or a referenced file.
    SetPassword(SetPasswordArgs),
    /// Import an existing DSM TOTP manual key or provisioning URI.
    SetTotp(SetTotpArgs),
    /// Report only whether each OS-vault entry exists.
    Status(CredentialStatusArgs),
    /// Remove one or both entries from the current user's OS vault.
    Remove(CredentialRemoveArgs),
}

#[derive(Debug, Args)]
pub struct CredentialProfileArgs {
    /// Public reverse-proxy URL that owns this credential profile.
    #[arg(
        long,
        env = "SDSYNC_URL",
        value_name = "URL",
        help_heading = "Connection"
    )]
    pub url: Option<String>,

    /// DSM account that owns this credential profile.
    #[arg(
        long,
        env = "SDSYNC_USERNAME",
        value_name = "USER",
        help_heading = "Connection"
    )]
    pub username: Option<String>,

    /// Permit an HTTP credential profile for controlled LAN testing.
    #[arg(long, env = "SDSYNC_ALLOW_HTTP", help_heading = "Network")]
    pub allow_http: bool,
}

#[derive(Debug, Args)]
pub struct SetPasswordArgs {
    #[command(flatten)]
    pub profile: CredentialProfileArgs,

    /// Read the password from the first line of standard input.
    #[arg(long, help_heading = "Authentication")]
    pub password_stdin: bool,

    /// Read the password from FILE. There is intentionally no --password option.
    #[arg(
        long,
        env = "SDSYNC_PASSWORD_FILE",
        value_name = "FILE",
        help_heading = "Authentication"
    )]
    pub password_file: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct SetTotpArgs {
    #[command(flatten)]
    pub profile: CredentialProfileArgs,

    /// Read the seed or otpauth URI from the first line of standard input.
    #[arg(long = "secret-stdin", help_heading = "Authentication")]
    pub secret_stdin: bool,

    /// Read the seed or otpauth URI from FILE. There is no secret-valued option.
    #[arg(
        long,
        env = "SDSYNC_TOTP_SECRET_FILE",
        value_name = "FILE",
        help_heading = "Authentication"
    )]
    pub totp_secret_file: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct CredentialStatusArgs {
    #[command(flatten)]
    pub profile: CredentialProfileArgs,
}

#[derive(Debug, Args)]
pub struct CredentialRemoveArgs {
    #[command(flatten)]
    pub profile: CredentialProfileArgs,

    #[arg(value_enum, value_name = "KIND", help_heading = "Authentication")]
    pub kind: RemoveKind,
}

#[derive(Debug, Args)]
pub struct CompletionArgs {
    /// Shell whose completion source should be written to stdout.
    #[arg(value_enum)]
    pub shell: CompletionShell,
}

#[derive(Debug, Args)]
pub struct ManpageArgs {
    /// Write root and nested-subcommand pages into DIRECTORY instead of stdout.
    #[arg(long, value_name = "DIRECTORY")]
    pub all: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompareArg {
    Content,
    Metadata,
    SizeOnly,
}

/// One selectable status state, plus the `attention` shorthand.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StateArg {
    /// Shorthand for type-conflict, missing-remote, differs, and remote-only.
    Attention,
    TypeConflict,
    MissingRemote,
    Differs,
    RemoteOnly,
    InSync,
    Excluded,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
    Off,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LogFormat {
    Human,
    Json,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteLogMode {
    BestEffort,
    Required,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProgressMode {
    Auto,
    Always,
    Never,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutputFormat {
    Human,
    Json,
    Ndjson,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum RemoveKind {
    Password,
    Totp,
    All,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    #[value(name = "powershell")]
    PowerShell,
    Elvish,
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    /// Every queueable subcommand accepts the record flag, before *and* after the subcommand.
    ///
    /// Three properties at once, and each one is a way the two halves could have failed to ship.
    ///
    /// It has to parse before anything passes it, or a package whose bridge learned to hand it
    /// over first would fail argument parsing on every slow operation until the other half landed.
    /// It has to stay optional, or rolling that half back would do the same thing in reverse.
    /// That is the `--core-nice` property, asserted the way the supervised-core layouts assert it.
    ///
    /// And it has to parse in *either position*. The caller is a shell script appending it at
    /// seven sites -- four of them Doctor routes -- and [`Cli::try_parse_checked_from`] refuses a
    /// command-local option written before an explicit subcommand. A non-global argument here
    /// would make the flag's placement load-bearing across all seven, which is exactly the kind of
    /// coupling the optionality property exists to avoid.
    #[test]
    fn the_record_flag_is_global_optional_and_position_independent() {
        let record = "/var/packages/x/var/control/progress/abc.def.json";
        let parse = |arguments: &[&str]| {
            let mut all = vec!["synology-drive-sync"];
            all.extend_from_slice(arguments);
            Cli::try_parse_checked_from(all)
        };

        for (case, arguments) in [
            ("sync", vec!["sync", "./source", "/team/export"]),
            ("plan", vec!["plan", "./source", "/team/export"]),
            ("status", vec!["status", "./source", "/team/export"]),
            ("resync", vec!["resync", "./source", "/team/export"]),
            ("doctor", vec!["doctor"]),
            ("doctor target", vec!["doctor", "target", "/team/export"]),
        ] {
            let absent = parse(&arguments)
                .unwrap_or_else(|error| panic!("{case} must parse without the flag: {error}"));
            assert_eq!(
                absent.global.output.progress_record, None,
                "{case} must default to no record"
            );

            // After the subcommand, and before it. A global argument accepts both; the misplaced
            // command-local check deliberately does not apply to one.
            let mut trailing = arguments.clone();
            trailing.extend_from_slice(&["--progress-record", record]);
            let mut leading = vec!["--progress-record", record];
            leading.extend_from_slice(&arguments);

            for (placement, argv) in [("after", trailing), ("before", leading)] {
                let parsed = parse(&argv).unwrap_or_else(|error| {
                    panic!("{case} must parse with the flag {placement} the subcommand: {error}")
                });
                assert_eq!(
                    parsed.global.output.progress_record.as_deref(),
                    Some(std::path::Path::new(record)),
                    "{case} must carry the record given {placement} the subcommand"
                );
            }
        }
    }

    #[test]
    fn parses_explicit_sync_with_structured_output_and_logging() {
        let cli = Cli::try_parse_checked_from([
            "synology-drive-sync",
            "sync",
            "./source",
            "/team/export",
            "--url",
            "https://files.example.test",
            "--username",
            "mirror-bot",
            "--delete",
            "--max-delete",
            "12",
            "-vv",
            "--log-format",
            "json",
            "--output",
            "ndjson",
            "--remote-log-url",
            "https://logs.example.test/ingest",
            "--remote-log-token-file",
            "./token",
            "--remote-log-mode",
            "required",
        ])
        .unwrap();

        let Invocation::Sync { arguments, legacy } = cli.invocation() else {
            panic!("expected sync invocation");
        };
        assert!(!legacy);
        assert_eq!(arguments.remote.as_deref(), Some("/team/export"));
        assert!(arguments.safety.delete);
        assert_eq!(arguments.safety.max_delete, Some(12));
        assert_eq!(cli.global.output.verbose, 2);
        assert_eq!(cli.global.output.log_format, Some(LogFormat::Json));
        assert_eq!(cli.global.output.output, Some(OutputFormat::Ndjson));
    }

    #[test]
    fn legacy_sync_form_remains_representable() {
        let cli = Cli::try_parse_checked_from([
            "synology-drive-sync",
            "./source",
            "/team/export",
            "--url",
            "https://files.example.test",
            "--username",
            "alice",
            "--dry-run",
        ])
        .unwrap();

        let Invocation::Sync { arguments, legacy } = cli.invocation() else {
            panic!("expected legacy sync invocation");
        };
        assert!(legacy);
        assert_eq!(
            arguments.source.as_deref(),
            Some(std::path::Path::new("./source"))
        );
        assert_eq!(arguments.remote.as_deref(), Some("/team/export"));
        assert!(arguments.dry_run);
    }

    #[test]
    fn secret_values_are_not_command_line_arguments() {
        for arguments in [
            vec![
                "synology-drive-sync",
                "sync",
                "./source",
                "/share/root",
                "--password",
                "do-not-accept",
            ],
            vec![
                "synology-drive-sync",
                "credentials",
                "set-totp",
                "--totp-secret",
                "do-not-accept",
            ],
            vec![
                "synology-drive-sync",
                "doctor",
                "--remote-log-token",
                "do-not-accept",
            ],
        ] {
            assert!(Cli::try_parse_from(arguments).is_err());
        }
    }

    #[test]
    fn credentials_accept_secret_file_references() {
        let cli = Cli::try_parse_from([
            "synology-drive-sync",
            "credentials",
            "set-totp",
            "--profile",
            "production",
            "--totp-secret-file",
            "./totp.seed",
        ])
        .unwrap();

        let Invocation::Credentials(CredentialsArgs {
            action: CredentialAction::SetTotp(arguments),
        }) = cli.invocation()
        else {
            panic!("expected set-totp invocation");
        };
        assert_eq!(
            arguments.totp_secret_file.as_deref(),
            Some(std::path::Path::new("./totp.seed"))
        );
    }

    #[test]
    fn plan_exit_code_and_packaging_commands_have_stable_forms() {
        let plan = Cli::try_parse_from([
            "synology-drive-sync",
            "plan",
            "./source",
            "/share/root",
            "--exit-code",
        ])
        .unwrap();
        let Invocation::Plan(arguments) = plan.invocation() else {
            panic!("expected plan invocation");
        };
        assert!(arguments.exit_code);
        assert_eq!(PLAN_CHANGES_EXIT_CODE, 10);

        let completions =
            Cli::try_parse_from(["synology-drive-sync", "completions", "powershell"]).unwrap();
        assert!(matches!(
            completions.invocation(),
            Invocation::Completions(CompletionArgs {
                shell: CompletionShell::PowerShell
            })
        ));
        let root_manpage = Cli::try_parse_from(["synology-drive-sync", "manpage"]).unwrap();
        assert!(matches!(
            root_manpage.invocation(),
            Invocation::Manpage(ManpageArgs { all: None })
        ));

        let all_manpages =
            Cli::try_parse_from(["synology-drive-sync", "manpage", "--all", "./man"]).unwrap();
        let Invocation::Manpage(arguments) = all_manpages.invocation() else {
            panic!("expected recursive manpage invocation");
        };
        assert_eq!(
            arguments.all.as_deref(),
            Some(std::path::Path::new("./man"))
        );
    }

    #[test]
    fn config_commands_accept_global_profile_after_the_action() {
        for action in ["path", "init", "validate", "show"] {
            let cli = Cli::try_parse_from([
                "synology-drive-sync",
                "config",
                action,
                "--profile",
                "production",
            ])
            .unwrap();
            assert_eq!(cli.global.profile.as_deref(), Some("production"));
            assert!(matches!(cli.invocation(), Invocation::Config(_)));
        }
    }

    #[test]
    fn config_init_replacement_is_opt_in_and_belongs_only_to_init() {
        let default = Cli::try_parse_from(["synology-drive-sync", "config", "init"]).unwrap();
        assert!(matches!(
            default.invocation(),
            Invocation::Config(ConfigArgs {
                action: ConfigAction::Init { force: false }
            })
        ));

        let forced =
            Cli::try_parse_from(["synology-drive-sync", "config", "init", "--force"]).unwrap();
        assert!(matches!(
            forced.invocation(),
            Invocation::Config(ConfigArgs {
                action: ConfigAction::Init { force: true }
            })
        ));

        for action in ["path", "validate", "show"] {
            assert!(
                Cli::try_parse_from(["synology-drive-sync", "config", action, "--force"]).is_err(),
                "--force must not be accepted by config {action}"
            );
        }
    }

    #[test]
    fn global_options_work_before_and_after_every_subcommand() {
        let cases = [
            (
                vec!["--quiet", "sync", "./source", "/share/root"],
                vec!["sync", "./source", "/share/root", "--quiet"],
            ),
            (
                vec!["--quiet", "plan", "./source", "/share/root"],
                vec!["plan", "./source", "/share/root", "--quiet"],
            ),
            (
                vec!["--quiet", "doctor", "--routing-only"],
                vec!["doctor", "--routing-only", "--quiet"],
            ),
            (
                vec!["--quiet", "config", "validate"],
                vec!["config", "validate", "--quiet"],
            ),
            (
                vec!["--quiet", "credentials", "status"],
                vec!["credentials", "status", "--quiet"],
            ),
            (
                vec!["--quiet", "completions", "bash"],
                vec!["completions", "bash", "--quiet"],
            ),
            (vec!["--quiet", "manpage"], vec!["manpage", "--quiet"]),
        ];
        for (before, after) in cases {
            for arguments in [before, after] {
                let cli = Cli::try_parse_checked_from(
                    std::iter::once("synology-drive-sync").chain(arguments),
                )
                .unwrap();
                assert!(cli.global.output.quiet);
                assert!(cli.command.is_some());
            }
        }

        let config = Cli::try_parse_checked_from([
            "synology-drive-sync",
            "--config",
            "settings.toml",
            "config",
            "validate",
        ])
        .unwrap();
        assert!(matches!(config.invocation(), Invocation::Config(_)));

        let escaped =
            Cli::try_parse_checked_from(["synology-drive-sync", "--", "config", "/share/root"])
                .unwrap();
        let Invocation::Sync { arguments, legacy } = escaped.invocation() else {
            panic!("escaped reserved word should remain a legacy source");
        };
        assert!(legacy);
        assert_eq!(
            arguments.source.as_deref(),
            Some(std::path::Path::new("config"))
        );
    }

    #[test]
    fn checked_parser_rejects_command_specific_options_before_explicit_subcommands() {
        for arguments in [
            vec![
                "synology-drive-sync",
                "--url",
                "https://files.example.test",
                "sync",
                "./source",
                "/share/root",
            ],
            vec![
                "synology-drive-sync",
                "--delete",
                "plan",
                "./source",
                "/share/root",
            ],
        ] {
            let error = Cli::try_parse_checked_from(arguments).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
            let rendered = error.to_string();
            assert!(rendered.contains("place it after the subcommand"));
            assert!(rendered.contains("Usage:"));
        }
    }

    #[test]
    fn help_exposes_requested_docker_style_sections_and_examples() {
        let mut command = Cli::command();
        let mut bytes = Vec::new();
        command.write_long_help(&mut bytes).unwrap();
        let help = String::from_utf8(bytes).unwrap();

        for heading in [
            "Connection:",
            "Authentication:",
            "Sync:",
            "Safety:",
            "Network:",
            "Output/Logging:",
            "Examples:",
        ] {
            assert!(help.contains(heading), "missing {heading:?} in:\n{help}");
        }
        for subcommand in [
            "sync",
            "plan",
            "doctor",
            "config",
            "credentials",
            "completions",
            "manpage",
        ] {
            assert!(help.contains(subcommand));
        }
    }

    #[test]
    fn parses_doctor_source_and_target_diagnostics() {
        let source_cli = Cli::try_parse_checked_from([
            "synology-drive-sync",
            "doctor",
            "source",
            "./payload",
            "--hash",
            "--exclude",
            "*.tmp",
            "--exclude",
            "cache/**",
            "--output",
            "json",
        ])
        .unwrap();
        let Invocation::Doctor(source_doctor) = source_cli.invocation() else {
            panic!("expected doctor invocation");
        };
        let Some(DoctorAction::Source(source)) = source_doctor.action.as_ref() else {
            panic!("expected doctor source action");
        };
        assert_eq!(
            source.source.as_deref(),
            Some(std::path::Path::new("./payload"))
        );
        assert!(source.hash);
        assert_eq!(source.excludes, ["*.tmp", "cache/**"]);
        assert_eq!(source_cli.global.output.output, Some(OutputFormat::Json));

        let target_cli = Cli::try_parse_checked_from([
            "synology-drive-sync",
            "doctor",
            "--url",
            "https://files.example.test",
            "--username",
            "mirror-bot",
            "target",
            "/team/export",
            "--write-test",
        ])
        .unwrap();
        let Invocation::Doctor(target_doctor) = target_cli.invocation() else {
            panic!("expected doctor invocation");
        };
        let Some(DoctorAction::Target(target)) = target_doctor.action.as_ref() else {
            panic!("expected doctor target action");
        };
        assert_eq!(target.remote.as_deref(), Some("/team/export"));
        assert!(target.write_test);
        assert_eq!(target_doctor.level, None);

        let quick_cli = Cli::try_parse_checked_from([
            "synology-drive-sync",
            "doctor",
            "--url",
            "https://files.example.test",
            "--level",
            "quick",
            "target",
            "/team/export",
        ])
        .unwrap();
        let Invocation::Doctor(quick_doctor) = quick_cli.invocation() else {
            panic!("expected doctor invocation");
        };
        assert_eq!(quick_doctor.level, Some(DoctorLevel::Quick));
    }

    #[test]
    fn batch_profile_selection_parses_csv_repetition_and_total_delete_cap() {
        let cli = Cli::try_parse_checked_from([
            "synology-drive-sync",
            "sync",
            "--profiles",
            "alpha,beta",
            "--profiles",
            "gamma",
            "--max-total-delete",
            "17",
        ])
        .unwrap();
        let Invocation::Sync { arguments, .. } = cli.invocation() else {
            panic!("expected sync invocation");
        };
        assert_eq!(arguments.batch.profiles, ["alpha", "beta", "gamma"]);
        assert!(!arguments.batch.all_profiles);
        assert_eq!(arguments.batch.max_total_delete, Some(17));
        assert!(arguments.batch.requested());

        let doctor_cli = Cli::try_parse_checked_from([
            "synology-drive-sync",
            "doctor",
            "--profiles",
            "alpha,beta",
            "--profiles",
            "gamma",
            "target",
        ])
        .unwrap();
        let Invocation::Doctor(doctor) = doctor_cli.invocation() else {
            panic!("expected doctor invocation");
        };
        assert_eq!(doctor.batch.profiles, ["alpha", "beta", "gamma"]);
        assert!(matches!(
            doctor.action.as_ref(),
            Some(DoctorAction::Target(_))
        ));
    }

    #[test]
    fn all_profiles_and_total_delete_cap_parse_for_plan() {
        let cli = Cli::try_parse_checked_from([
            "synology-drive-sync",
            "plan",
            "--all-profiles",
            "--max-total-delete",
            "23",
        ])
        .unwrap();
        let Invocation::Plan(arguments) = cli.invocation() else {
            panic!("expected plan invocation");
        };
        assert!(arguments.sync.batch.all_profiles);
        assert!(arguments.sync.batch.profiles.is_empty());
        assert_eq!(arguments.sync.batch.max_total_delete, Some(23));
        assert!(arguments.sync.batch.requested());
    }

    #[test]
    fn batch_conflicts_and_invalid_doctor_positionals_are_rejected() {
        let conflict = Cli::try_parse_checked_from([
            "synology-drive-sync",
            "sync",
            "--profiles",
            "alpha",
            "--all-profiles",
        ])
        .unwrap_err();
        assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);

        for arguments in [
            vec!["synology-drive-sync", "doctor", "/team/export"],
            vec!["synology-drive-sync", "doctor", "source", "./one", "./two"],
            vec!["synology-drive-sync", "doctor", "target", "/one", "/two"],
            vec!["synology-drive-sync", "doctor", "source", "--write-test"],
            vec!["synology-drive-sync", "doctor", "target", "--hash"],
        ] {
            let parsed = Cli::try_parse_checked_from(arguments.iter().copied());
            assert!(parsed.is_err(), "accepted invalid arguments {arguments:?}");
        }
    }

    #[test]
    fn credentials_profile_accessor_covers_every_action_variant() {
        let set_password = CredentialsArgs {
            action: CredentialAction::SetPassword(SetPasswordArgs {
                profile: CredentialProfileArgs {
                    url: Some("https://files.example.test".to_owned()),
                    username: None,
                    allow_http: false,
                },
                password_stdin: false,
                password_file: None,
            }),
        };
        assert_eq!(
            set_password.profile().url.as_deref(),
            Some("https://files.example.test")
        );

        let set_totp = CredentialsArgs {
            action: CredentialAction::SetTotp(SetTotpArgs {
                profile: CredentialProfileArgs {
                    url: None,
                    username: Some("alice".to_owned()),
                    allow_http: false,
                },
                secret_stdin: false,
                totp_secret_file: None,
            }),
        };
        assert_eq!(set_totp.profile().username.as_deref(), Some("alice"));

        let status = CredentialsArgs {
            action: CredentialAction::Status(CredentialStatusArgs {
                profile: CredentialProfileArgs {
                    url: None,
                    username: None,
                    allow_http: true,
                },
            }),
        };
        assert!(status.profile().allow_http);

        let remove = CredentialsArgs {
            action: CredentialAction::Remove(CredentialRemoveArgs {
                profile: CredentialProfileArgs {
                    url: Some("https://remove.example.test".to_owned()),
                    username: None,
                    allow_http: false,
                },
                kind: RemoveKind::All,
            }),
        };
        assert_eq!(
            remove.profile().url.as_deref(),
            Some("https://remove.example.test")
        );
    }

    #[test]
    fn checked_parser_rejects_a_misplaced_positional_legacy_argument() {
        let error = Cli::try_parse_checked_from([
            "synology-drive-sync",
            "./source",
            "sync",
            "./other",
            "/team/export",
        ])
        .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        let rendered = error.to_string();
        assert!(
            rendered.contains("<SOURCE>"),
            "unexpected message: {rendered}"
        );
        assert!(rendered.contains("place it after the subcommand"));
    }

    #[test]
    fn diagnostic_and_batch_help_exposes_safety_controls() {
        let mut command = Cli::command();
        let doctor = command.find_subcommand_mut("doctor").unwrap();
        let mut doctor_bytes = Vec::new();
        doctor.write_long_help(&mut doctor_bytes).unwrap();
        let doctor_help = String::from_utf8(doctor_bytes).unwrap();
        assert!(doctor_help.contains("source"));
        assert!(doctor_help.contains("target"));

        let source = doctor.find_subcommand_mut("source").unwrap();
        let mut source_bytes = Vec::new();
        source.write_long_help(&mut source_bytes).unwrap();
        let source_help = String::from_utf8(source_bytes).unwrap();
        assert!(source_help.contains("--hash"));
        assert!(source_help.contains("--exclude"));

        let target = doctor.find_subcommand_mut("target").unwrap();
        let mut target_bytes = Vec::new();
        target.write_long_help(&mut target_bytes).unwrap();
        let target_help = String::from_utf8(target_bytes).unwrap();
        assert!(target_help.contains("--write-test"));
        assert!(target_help.contains("disposable"));

        let sync = command.find_subcommand_mut("sync").unwrap();
        let mut sync_bytes = Vec::new();
        sync.write_long_help(&mut sync_bytes).unwrap();
        let sync_help = String::from_utf8(sync_bytes).unwrap();
        for option in ["--profiles", "--all-profiles", "--max-total-delete"] {
            assert!(
                sync_help.contains(option),
                "missing {option:?} in:\n{sync_help}"
            );
        }
        assert!(sync_help.contains("deterministic by profile name"));
    }
}
