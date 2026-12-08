//! The control thread (design §2.2): one thread owns all mutable state, never
//! touches a share and never blocks on anything without a deadline. Everything
//! else talks to it through one channel:
//!
//! - signals (from the `sigwait` thread): TERM/INT stop, HUP reload, USR2 wake;
//! - `ctl` requests, each answered from memory (status) or immediately
//!   (run, cancel), or once the operation completes (stop, mutate);
//! - executor events (started, stall warning, finished);
//! - mutation completions from the mutation lane;
//! - change events from a realtime [`ChangeSource`].
//!
//! Invariants enforced here:
//! - I-1: one executor slot, package-wide: routine, aggregate and requested
//!   runs share it and never overlap.
//! - I-3: a realtime change dispatched to a run that does not succeed is merged
//!   back, and changes during a run stay pending for the next one.
//! - I-11/I-12: stop cancels the queue and the run within the grace, and no new
//!   run starts once shutdown is latched.
//! - R6: mutations run beside a sync; only removing (or re-defaulting) the
//!   running profile is refused, named `profile_running`.
//!
//! The module is portable: process control comes in through [`Launcher`] and
//! [`MutationRunner`], so the scheduling is tested with fakes everywhere.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::changes::{
    Admit, ArmSpec, BackendReports, ChangeEvent, ChangeSink, ChangeSource, ChangeSourceFactory,
    DIRTY_CAP, Depth, DirtySet, ScopeElem, bound_detail,
};
use super::converged::{self, CheckJob, Outcome as CheckOutcome};
use super::events::{ActivityRow, EventSink, LogEvent};
use super::executor::{
    ExecEvent, RunReport, RunSpec, StopCause, Timings, Verdict as RunVerdict, allowlisted_env,
    classify,
};
use super::routines::{
    self, Action, Backend, BackendReason, DeferReason, Effect, Inputs, Level, Mode, Observe,
    ProfileFacts, RealtimeView, Routine, RoutineRunState, RoutineState, RunEnd, Schedule,
    SkipField, SourceStatus, Verdict, WatchingVia, valid_name,
};
use super::state::{
    ControllerDegraded, DEGRADED_CAUSE_MAX, ProfileOutcome, ProfileRecord, RunOutcome, RunRecord,
    RunStatus, STATE_WRITE_DEADLINE, StateWriter, WriteError, render_controller_state,
    render_profile_state, render_run_state, render_schedule_state, sanitize_detail,
};
use super::window::{LocalClock, window_state};

// ---------------------------------------------------------------- seams

/// The control thread's handle on one in-flight child.
pub(crate) trait RunControl: Send {
    fn stop(&self, cause: StopCause);
}

/// Starts runs. Production: the executor's process supervisor (Linux).
pub(crate) trait Launcher: Send {
    fn launch(
        &self,
        spec: RunSpec,
        sink: Box<dyn Fn(ExecEvent) + Send>,
    ) -> io::Result<Box<dyn RunControl>>;
}

/// A dashboard or CLI mutation (profile save, schedule change, …).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Mutation {
    /// The manager command, e.g. `configure-profile`, `remove-profile`.
    pub(crate) op: String,
    /// The profile it concerns, if any.
    pub(crate) profile: Option<String>,
    /// Further manager arguments.
    pub(crate) args: Vec<String>,
}

impl Mutation {
    /// R6: these must not act on the profile a run is using.
    pub(crate) fn conflicts_with_a_run(&self) -> bool {
        matches!(
            self.op.as_str(),
            "remove-profile" | "remove-routine" | "set-default"
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MutationOutcome {
    pub(crate) exit: i32,
    pub(crate) detail: String,
}

/// Executes mutations on a worker thread, bounded by `deadline`.
pub(crate) trait MutationRunner: Send + Sync {
    fn run(&self, mutation: &Mutation, deadline: Duration) -> MutationOutcome;
}

/// The wall clock in epoch seconds; `None` when it cannot be read (fail closed).
pub(crate) type WallClock = Box<dyn Fn() -> Option<u64> + Send>;

// ---------------------------------------------------------------- messages

/// A `ctl` request, already parsed and uid-checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Request {
    Ping,
    Status,
    Run {
        scope: String,
        action: Action,
        allow_delete: bool,
        max_total_delete: Option<u64>,
    },
    Cancel {
        id: Option<u64>,
    },
    Reload,
    Wake,
    Stop,
    RoutineNow {
        profile: String,
    },
    Mutate(Mutation),
    /// Answer when run `id` has finished (its exit, outcome and reason), or
    /// `wait_timeout` after `within`: what `sdsync-dsm run --wait` needs to
    /// keep the CLI's exit status the sync's own.
    Wait {
        id: u64,
        within: Duration,
    },
}

pub(crate) enum Msg {
    Signal(i32),
    Ctl(Request, Sender<Value>),
    Exec(u64, ExecEvent),
    MutationDone(u64, MutationOutcome),
    /// An event from a change source, tagged with the arming it belongs to.
    Armed(u64, ChangeEvent),
    /// The dashboard queue's audit reconcile has failed past its bound
    /// (`Some`), or recovered (`None`): published in controller.state (H2).
    AuditHealth(Option<ControllerDegraded>),
    /// A converged-directories check finished (P8): the routine, the arming it
    /// was started under, its token, and what it found.
    Checked {
        routine: String,
        generation: u64,
        token: u64,
        outcome: CheckOutcome,
    },
    /// An untagged change event (tests drive the control thread with these).
    #[cfg(test)]
    Change(ChangeEvent),
}

/// What signals mean, independent of their numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SignalKind {
    Stop,
    Reload,
    Wake,
}

// ---------------------------------------------------------------- configuration

/// Package paths the control thread reads and writes.
#[derive(Clone, Debug)]
pub(crate) struct Paths {
    pub(crate) config_file: PathBuf,
    pub(crate) config_dir: PathBuf,
    pub(crate) profiles_dir: PathBuf,
    pub(crate) routines_dir: PathBuf,
    pub(crate) state_dir: PathBuf,
    pub(crate) routine_state_dir: PathBuf,
    pub(crate) profile_state_dir: PathBuf,
    pub(crate) run_dir: PathBuf,
    pub(crate) log_root: PathBuf,
    pub(crate) core_binary: PathBuf,
    /// `var/state/lasting`: the daemon's lasting blocks (daemon/lasting.rs).
    pub(crate) lasting_dir: PathBuf,
}

impl Paths {
    /// The package layout under `home` and `var`.
    pub(crate) fn layout(home: &Path, var: &Path, core_binary: PathBuf) -> Self {
        let config_dir = home.join("config");
        let state_dir = var.join("state");
        Self {
            config_file: config_dir.join("config.toml"),
            profiles_dir: config_dir.join("profiles.d"),
            routines_dir: config_dir.join("routines.d"),
            config_dir,
            routine_state_dir: state_dir.join("routines"),
            profile_state_dir: state_dir.join("profiles"),
            state_dir,
            run_dir: var.join("run"),
            log_root: var.join("log"),
            core_binary,
            lasting_dir: var.join("state/lasting"),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Settings {
    pub(crate) timings: Timings,
    /// The longest the control thread sleeps between turns.
    pub(crate) wake_cap: Duration,
    /// How long a mutation may run before its process group is killed.
    pub(crate) mutation_deadline: Duration,
    /// The performance level's nice value for the core.
    pub(crate) core_nice: Option<i32>,
    /// The verified-pair index directory (`var/state/cache/pairs`), passed to
    /// every plan and sync as `--pair-index DIR`. `None` runs without it. The
    /// daemon never opens the index itself: only the run's child does, briefly,
    /// and runs stay child processes (redb can abort a process on some damaged
    /// files).
    pub(crate) pair_index_dir: Option<PathBuf>,
    /// The atomic deposit's journal directory (`var/state/deposit`), passed to every plan and
    /// sync as `--deposit-journal DIR`. `None` leaves the core its per-user default.
    pub(crate) deposit_journal_dir: Option<PathBuf>,
    /// Publish `run.lock` for the bridge and shell readers (Linux).
    pub(crate) publish_run_lock: bool,
    /// How often an armed realtime routine syncs its whole tree anyway.
    pub(crate) full_reconcile_every: Duration,
    /// How long a degraded or blind reading must hold before it is announced
    /// (a watcher still starting reads blind for a moment). A disabled routine
    /// and a recovery are never held back.
    pub(crate) observe_grace: Duration,
    /// The child's base environment (already allowlisted).
    pub(crate) child_env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    /// How long a run's DSM session is kept for the next run of its profile
    /// (daemon/session.rs); `None` never keeps one.
    pub(crate) session_ttl: Option<Duration>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            timings: Timings::default(),
            wake_cap: Duration::from_secs(30),
            mutation_deadline: Duration::from_secs(120),
            core_nice: None,
            pair_index_dir: None,
            deposit_journal_dir: None,
            publish_run_lock: cfg!(target_os = "linux"),
            full_reconcile_every: Duration::from_secs(24 * 3600),
            observe_grace: Duration::from_secs(30),
            child_env: allowlisted_env(std::env::vars_os()),
            session_ttl: None,
        }
    }
}

// ---------------------------------------------------------------- state

#[derive(Clone, Debug, PartialEq, Eq)]
enum Origin {
    Routine {
        name: String,
        window_day: Option<String>,
        dirty: Option<DirtySet>,
        /// The dirty directories as they were read just before dispatch: what
        /// the manifest records if this run converges.
        snapshot: Option<converged::Snapshot>,
    },
    Aggregate,
    Requested,
}

#[derive(Clone, Debug)]
struct RunRequest {
    id: u64,
    origin: Origin,
    action: Action,
    /// A profile name or `all`.
    scope: String,
    allow_delete: bool,
    max_total_delete: Option<u64>,
    /// A realtime routine's dirty directories (`--scope` for a recursive one,
    /// `--scope-shallow` for one whose direct children only changed); empty is
    /// the whole tree.
    scopes: Vec<ScopeElem>,
}

struct Active {
    request: RunRequest,
    control: Option<Box<dyn RunControl>>,
    started_epoch: u64,
    started: Instant,
    pid: Option<u32>,
    stop: Option<StopCause>,
    stall: Option<String>,
    heartbeat_source: &'static str,
    /// Every profile the run covers (for R6 and the per-profile records).
    profiles: Vec<String>,
    degraded: Vec<&'static str>,
}

struct Entry {
    routine: Result<Option<Routine>, SkipField>,
    facts: Result<ProfileFacts, SkipField>,
    state: Result<RoutineState, &'static str>,
    dirty: DirtySet,
    source: SourceStatus,
    backend: Option<(Backend, BackendReason)>,
    /// The change source's last account of the backend (N-D5): its cause,
    /// one line, at most 240 bytes (the tail is kept). Cleared when the routine
    /// is re-armed.
    backend_detail: Option<String>,
    /// Which backend reports were logged and which counted (S3-12).
    backend_reports: BackendReports,
    /// What the change source is watching for this routine, if anything.
    armed: Option<ArmSpec>,
    /// When the safety-net whole-tree run is next due (design §2.3: inotify
    /// misses some writes, e.g. mmap without close, other mount namespaces).
    full_due: Option<Instant>,
    /// Whether the poll floor under the native watch is failing: a
    /// `poll_floor_failed` notice opens it, `poll_floor_recovered` ends it.
    floor_failing: bool,
    /// The wall epoch of the last change the watcher reported, not yet carried
    /// into the state record's `last_trigger_epoch`.
    trigger_seen: Option<u64>,
    /// When the routine was armed: a backend that never reports is blind.
    armed_at: Option<Instant>,
    /// The reading that differs from the announced one, and since when: it is
    /// announced once it has held for `Settings::observe_grace`.
    observe_pending: Option<(Observe, String, Instant)>,
    /// What the last converged runs left (daemon/converged.rs).
    convergence: Convergence,
    /// Delete events dropped because the routine cannot delete (counted in
    /// `ctl status`; logged on the first and then at most hourly).
    ignored_deletes: u64,
    ignored_deletes_logged: Option<Instant>,
}

/// P8: a realtime routine's converged-directories record and the check that
/// decides whether a dispatch is needed at all.
#[derive(Default)]
struct Convergence {
    manifest: converged::Manifest,
    gate: Gate,
    /// The next check's token: a result of an earlier one is dropped.
    next_token: u64,
    /// Dispatches skipped as unchanged, and the last one.
    skipped_runs: u64,
    last_skip_epoch: u64,
    /// When the last Activity row for a skip was written, and the skips since:
    /// one row an hour per routine, carrying the count.
    skip_row_at: Option<Instant>,
    skipped_since_row: u64,
    /// The cause of the last check that could not be made, named once per
    /// episode (cleared when a check is made again).
    unavailable: Option<String>,
}

impl Convergence {
    /// What the record says is no longer vouched for (the watch was replaced,
    /// the routine or its profile was edited): the manifest goes, and a check
    /// in flight is answered for nothing (its token no longer matches).
    fn forget(&mut self) {
        self.manifest.clear();
        if let Gate::Pending { cancel, .. } = &self.gate {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.gate = Gate::Idle;
    }
}

#[derive(Default)]
enum Gate {
    #[default]
    Idle,
    /// A check is reading the dirty directories on its own thread.
    Pending {
        token: u64,
        started: Instant,
        cancel: Arc<std::sync::atomic::AtomicBool>,
        dirs: std::collections::BTreeSet<String>,
        last_event: Option<Instant>,
    },
    /// A check's answer, for the dirty set that had `dirs` and was last touched
    /// at `last_event` when the check began. A different dirty set (an event
    /// since) makes it stale, and so does time: a directory that changed
    /// without an event is only seen by a read, so an answer older than
    /// [`converged::ANSWER_VALID`] is asked again.
    Done {
        dirs: std::collections::BTreeSet<String>,
        last_event: Option<Instant>,
        answered: Instant,
        outcome: CheckOutcome,
    },
}

/// What the gate decided about a due realtime dispatch.
enum GateVerdict {
    /// Dispatch now, with this snapshot to record if the run converges.
    Dispatch(Option<converged::Snapshot>),
    /// A check is in flight; the routine stays due and is looked at again when
    /// it answers.
    Wait,
    /// Nothing changed since the last converged run: the change was consumed.
    Skipped,
}

/// Why a profile's automatic runs are held (daemon/lasting.rs).
#[derive(Clone, Debug)]
enum Blocked {
    Lasting(super::lasting::Lasting),
    /// The block's record is unreadable: held, named, never read as cleared.
    Unreadable(String),
}

impl Blocked {
    fn reason(&self) -> &str {
        match self {
            Self::Lasting(lasting) => &lasting.reason,
            Self::Unreadable(_) => "lasting_state_unreadable",
        }
    }
}

/// How often one held trigger is logged.
const SUPPRESSED_LOG_EVERY: Duration = Duration::from_secs(3600);

/// The pairs a realtime run for a dirty set re-verifies live, for each of the
/// index canary and the reconcile carry canary (the daily whole-tree pass draws
/// the core's 25).
const REALTIME_CANARY: u32 = 2;

/// How often a routine's dropped delete events are logged (they are counted
/// in `ctl status` meanwhile).
const IGNORED_LOG_EVERY: Duration = Duration::from_secs(3600);

/// How often a routine's skipped dispatches get an Activity row (the log has
/// each one).
const SKIP_ROW_EVERY: Duration = Duration::from_secs(3600);

/// An armed realtime routine whose watcher has not reported a backend after
/// this long is not being observed (arming reports within its own bounded
/// deadline, so silence past it is a hung worker).
const UNREPORTED_AFTER: Duration = Duration::from_secs(600);

/// A change seen again refreshes the state record's `last_trigger_epoch` at
/// most this often (seconds): a source under constant change must not rewrite
/// the record on every turn.
const TRIGGER_WRITE_EVERY: u64 = 60;

/// The Activity text for a routine nothing fully observes.
fn observe_message(observe: Observe, cause: &str, via: WatchingVia) -> String {
    let what = match cause {
        "disabled" => {
            return "Routine is disabled: nothing is watching or scheduling it".to_owned();
        }
        "lasting_block" => {
            "its automatic runs are held after a failed run; Run now or a settings change lifts it"
        }
        "walk_cap" => {
            "too many tree walks are in flight, so nothing is watching or polling its source until one is admitted"
        }
        "poll_floor_failed" => {
            "the backstop poll under the native watch cannot finish its walk, so a missed event is not caught"
        }
        "watch_not_reporting" => "its watcher started but never reported",
        "watch_setup_failed" => "the realtime watch failed to start",
        "watch_unavailable" => "native watching is unavailable on this system",
        "watch_limit" => "the native watch limit was reached",
        "watch_stopped" => "the native watch stopped",
        "poll_unreadable" => "the poll cannot read part of the source tree",
        "poll_unavailable" => "the poll cannot run",
        _ => "its source is not being watched",
    };
    match observe {
        Observe::Degraded => format!(
            "Routine is only partly observed (watching via {}): {what}; Logs name the cause",
            via.as_str()
        ),
        _ => format!(
            "Routine is not observed: {what}; changes are not noticed until it clears; Logs name the cause"
        ),
    }
}

/// `config_unreadable kept=` for a configuration document: what was read
/// last stays in force.
const KEPT_CONFIGURATION: &str = "the last configuration read";
/// `kept=` for a profile's state record that cannot be read (N-D3).
const KEPT_PROFILE_STATE: &str = "the record on disk, not rewritten";
/// `kept=` for `run.state` read only to carry its aggregate forward.
const KEPT_RUN_STATE: &str = "run.state is rewritten without the aggregate it carried";
/// `kept=` for a dependency's profile state that cannot be read while a routine
/// is evaluated (N-D8). It is also how a dependency-only entry is told from a
/// profile's own record, so the entry can be forgotten when no routine depends
/// on that profile any more (S3-1).
const KEPT_DEPENDENCY: &str = "the dependency is not met until it can be read";

/// One document that cannot be read now: why, and what the reader kept
/// instead (the `kept=` of its `config_unreadable` line).
struct Unreadable {
    cause: String,
    kept: String,
}

struct InFlightMutation {
    mutation: Mutation,
    started: Instant,
    reply: Sender<Value>,
}

/// The control thread's state.
pub(crate) struct Control {
    paths: Paths,
    settings: Settings,
    launcher: Box<dyn Launcher>,
    mutations: Arc<dyn MutationRunner>,
    audit: Arc<dyn super::audit::RunAudit>,
    alerts: Arc<dyn super::alerts::Alerts>,
    changes: Option<Box<dyn ChangeSource>>,
    /// The DSM sessions kept between runs (fix9 P7).
    sessions: super::session::Sessions,
    next_generation: u64,
    sink: Box<dyn EventSink>,
    writer: StateWriter,
    clock: Box<dyn LocalClock + Send>,
    wall: WallClock,
    tx: Sender<Msg>,
    pid: u32,

    routines: BTreeMap<String, Entry>,
    schedule: Schedule,
    schedule_deadline: u64,
    queue: VecDeque<RunRequest>,
    active: Option<Active>,
    next_id: u64,

    shutdown: bool,
    shutdown_deadline: Option<Instant>,
    stop_waiters: Vec<Sender<Value>>,
    held: Option<(String, RoutineState)>,
    skips: HashSet<(String, SkipField)>,
    clock_episodes: HashSet<String>,
    write_failures: HashSet<String>,
    events: VecDeque<Value>,
    in_flight: BTreeMap<u64, InFlightMutation>,
    blocked: BTreeMap<String, Blocked>,
    /// The last finished runs, for `wait`.
    finished_runs: VecDeque<(u64, Value)>,
    /// `wait` requests not yet answered: run id, deadline, reply.
    waiters: Vec<(u64, Instant, Sender<Value>)>,
    suppressed_logged: std::collections::HashMap<String, Instant>,
    lasting_reported: HashSet<String>,
    /// Configuration and state documents that could not be read, with the
    /// cause: each named once per episode, and its recovery named (S2-2).
    unreadable: BTreeMap<PathBuf, Unreadable>,
    /// The service's degradation, published in controller.state (H2).
    audit_degraded: Option<ControllerDegraded>,
    /// Runs refused `audit_unavailable` since the last run whose audit opened:
    /// automatic retries back off on it, and it is published while it lasts.
    run_audit_refusals: Option<AuditRefusals>,
    last_controller_write: Option<Instant>,
    wall_unavailable: bool,
    turn_now: bool,
    started: Instant,
}

const EVENT_RING: usize = 256;

pub(crate) struct Parts {
    pub(crate) paths: Paths,
    pub(crate) settings: Settings,
    pub(crate) launcher: Box<dyn Launcher>,
    pub(crate) mutations: Arc<dyn MutationRunner>,
    /// The run audit (I-7); `NoAudit` in tests that are not about it.
    pub(crate) audit: Arc<dyn super::audit::RunAudit>,
    /// Failure alerts and escalations (daemon/alerts.rs).
    pub(crate) alerts: Arc<dyn super::alerts::Alerts>,
    pub(crate) changes: Option<ChangeSourceFactory>,
    pub(crate) sink: Box<dyn EventSink>,
    pub(crate) clock: Box<dyn LocalClock + Send>,
    pub(crate) wall: WallClock,
    pub(crate) pid: u32,
}

impl Control {
    pub(crate) fn new(parts: Parts, tx: Sender<Msg>) -> io::Result<Self> {
        Ok(Self {
            sessions: super::session::Sessions::new(parts.settings.session_ttl),
            paths: parts.paths,
            settings: parts.settings,
            launcher: parts.launcher,
            mutations: parts.mutations,
            audit: parts.audit,
            alerts: parts.alerts,
            changes: parts.changes.map(|factory| {
                let events = tx.clone();
                let sink: ChangeSink = Arc::new(move |generation, event| {
                    events.send(Msg::Armed(generation, event)).is_ok()
                });
                factory(sink)
            }),
            next_generation: 1,
            sink: parts.sink,
            writer: StateWriter::spawn()?,
            clock: parts.clock,
            wall: parts.wall,
            tx,
            pid: parts.pid,
            routines: BTreeMap::new(),
            schedule: routines::parse_schedule(None),
            schedule_deadline: 0,
            queue: VecDeque::new(),
            active: None,
            next_id: 1,
            shutdown: false,
            shutdown_deadline: None,
            stop_waiters: Vec::new(),
            held: None,
            skips: HashSet::new(),
            clock_episodes: HashSet::new(),
            write_failures: HashSet::new(),
            events: VecDeque::new(),
            in_flight: BTreeMap::new(),
            blocked: BTreeMap::new(),
            finished_runs: VecDeque::new(),
            waiters: Vec::new(),
            suppressed_logged: std::collections::HashMap::new(),
            lasting_reported: HashSet::new(),
            unreadable: BTreeMap::new(),
            audit_degraded: None,
            run_audit_refusals: None,
            last_controller_write: None,
            wall_unavailable: false,
            turn_now: true,
            started: Instant::now(),
        })
    }

    // ------------------------------------------------------------ the loop

    /// Run until stopped. Returns once every child is gone and the state says
    /// `stopped`.
    pub(crate) fn run(mut self, rx: Receiver<Msg>) {
        self.startup();
        loop {
            let timeout = if self.turn_now {
                Duration::ZERO
            } else {
                self.next_wake()
            };
            match rx.recv_timeout(timeout) {
                Ok(message) => self.handle(message),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => self.begin_shutdown("channel_closed"),
            }
            while let Ok(message) = rx.try_recv() {
                self.handle(message);
            }
            self.turn_now = false;
            if self.shutdown {
                if self.shutdown_complete() {
                    return;
                }
                continue;
            }
            self.turn();
        }
    }

    fn now(&mut self) -> Option<u64> {
        let now = (self.wall)();
        match (now, self.wall_unavailable) {
            (None, false) => {
                self.wall_unavailable = true;
                self.log(
                    Level::Error,
                    "controller",
                    "controller_clock_unavailable",
                    "cause=the system clock could not be read; nothing is scheduled until it can"
                        .into(),
                );
            }
            (Some(_), true) => {
                self.wall_unavailable = false;
                self.log(
                    Level::Warn,
                    "controller",
                    "controller_clock_recovered",
                    String::new(),
                );
            }
            _ => {}
        }
        now
    }

    /// Publish `run.lock` (and `run.scope`) on the writer thread, bounded
    /// (H7): its syncs never hold the control thread past the deadline. A
    /// publish that times out is undone by a removal queued behind it, so a
    /// late publish never leaves a lock naming a run that did not start.
    #[cfg(target_os = "linux")]
    fn publish_run_lock(&mut self, profiles: &[String]) -> Result<(), WriteError> {
        let run_dir = self.paths.run_dir.clone();
        let names = profiles.to_vec();
        let result = self.writer.run(
            &run_dir.join("run.lock"),
            Box::new(move || super::state::publish_run_lock(&run_dir, &names)),
            STATE_WRITE_DEADLINE,
        );
        if matches!(&result, Err(error) if error.step == "timeout") {
            self.remove_run_lock("publish_timeout");
        }
        result
    }

    /// Remove `run.lock` and `run.scope` on the writer thread, bounded; a
    /// failure or timeout is named with why it was being removed.
    #[cfg(target_os = "linux")]
    fn remove_run_lock(&mut self, why: &str) {
        let run_dir = self.paths.run_dir.clone();
        let result = self.writer.run(
            &run_dir.join("run.lock"),
            Box::new(move || super::state::remove_run_lock(&run_dir)),
            STATE_WRITE_DEADLINE,
        );
        if let Err(error) = result {
            self.log(
                Level::Error,
                "controller",
                "run_lock_unremovable",
                format!("{error} when={why}"),
            );
        }
    }

    /// Read a configuration or state document. `Ok(None)` only when it is
    /// absent; anything else that keeps it from being read (permissions, an
    /// I/O error, a document past its size bound) is `Err`, named once per
    /// episode with the path and cause, and never read as absent (S2-2).
    fn read_document(&mut self, path: &Path) -> Result<Option<Vec<u8>>, String> {
        self.read_document_keeping(path, KEPT_CONFIGURATION)
    }

    /// [`Control::read_document`], naming what the caller keeps in place of
    /// a document it cannot read (N-D3: "the last configuration read" is not
    /// true of a state record).
    fn read_document_keeping(
        &mut self,
        path: &Path,
        kept: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        match read_document(path) {
            Ok(bytes) => {
                self.readable_again(path);
                Ok(bytes)
            }
            Err(cause) => {
                self.unreadable_now_keeping(path, &cause, kept);
                Err(cause)
            }
        }
    }

    /// [`Control::read_document_keeping`] where the caller's documented
    /// default is the right reading of an unreadable document too: it is
    /// named, with `kept` saying what the caller does instead.
    // Spelled out so the reader sees the error is named, not dropped.
    #[allow(clippy::manual_unwrap_or_default)]
    fn read_or_default(&mut self, path: &Path, kept: &str) -> Option<Vec<u8>> {
        match self.read_document_keeping(path, kept) {
            Ok(bytes) => bytes,
            // Named by read_document_keeping, with what is kept.
            Err(_) => None,
        }
    }

    fn unreadable_now(&mut self, path: &Path, cause: &str) {
        self.unreadable_now_keeping(path, cause, KEPT_CONFIGURATION);
    }

    fn unreadable_now_keeping(&mut self, path: &Path, cause: &str, kept: &str) {
        let now = Unreadable {
            cause: cause.to_owned(),
            kept: kept.to_owned(),
        };
        if self.unreadable.insert(path.to_path_buf(), now).is_none() {
            self.log(
                Level::Error,
                "controller",
                "config_unreadable",
                format!("path={} cause={cause} kept={kept}", path.display()),
            );
        }
    }

    /// Forget the unreadable documents nothing reads any more (N-D8, S3-1):
    /// otherwise they stay listed in `config_unreadable` until the daemon
    /// restarts. Each is judged by what reads it:
    ///
    /// - a routine's `.conf` and routine state: the routine;
    /// - a profile's fragment: the profile, or a routine of that name;
    /// - a profile's state: the profile, or a routine that depends on it. One
    ///   named only by a dependency read (`kept=` [`KEPT_DEPENDENCY`]) goes as
    ///   soon as no routine depends on the profile, though the profile stays.
    ///
    /// A profile directory that cannot be listed settles nothing about
    /// profiles, so their entries stay (the listing failure is `ctl status`'s
    /// `index_unavailable`). The forgetting is named with the path and why.
    fn forget_unreadable(&mut self) {
        if self.unreadable.is_empty() {
            return;
        }
        // A listing that fails is named by `profile_list` (config_unreadable on the
        // directory) and settles nothing here.
        let profiles: Option<HashSet<String>> = match self.profile_list() {
            Ok(names) => Some(names.into_iter().collect()),
            Err(_) => None,
        };
        let depended: HashSet<String> = self
            .routines
            .values()
            .filter_map(|entry| entry.routine.as_ref().ok()?.as_ref())
            .flat_map(|routine| routine.depends_on.split(','))
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect();
        let named = |path: &Path, suffix: &str| -> Option<String> {
            path.file_name()?
                .to_str()?
                .strip_suffix(suffix)
                .map(str::to_owned)
        };
        let mut gone: Vec<(PathBuf, &'static str)> = Vec::new();
        for (path, entry) in &self.unreadable {
            let Some(parent) = path.parent() else {
                continue;
            };
            let removed_routine = |name: &str| !self.routines.contains_key(name);
            let removed_profile = |name: &str| {
                profiles
                    .as_ref()
                    .is_some_and(|profiles| !profiles.contains(name))
            };
            let why = if parent == self.paths.routines_dir {
                named(path, ".conf")
                    .filter(|name| removed_routine(name))
                    .map(|_| "the routine was removed, so it is no longer read")
            } else if parent == self.paths.routine_state_dir {
                named(path, ".state")
                    .filter(|name| removed_routine(name))
                    .map(|_| "the routine was removed, so it is no longer read")
            } else if parent == self.paths.profiles_dir {
                named(path, ".toml")
                    .filter(|name| removed_routine(name) && removed_profile(name))
                    .map(|_| "the profile was removed, so it is no longer read")
            } else if parent == self.paths.profile_state_dir {
                named(path, ".state").and_then(|name| {
                    if depended.contains(&name) {
                        None
                    } else if removed_profile(&name) {
                        Some("the profile was removed, so it is no longer read")
                    } else if entry.kept == KEPT_DEPENDENCY {
                        Some("no routine depends on the profile any more, so it is no longer read")
                    } else {
                        None
                    }
                })
            } else {
                None
            };
            if let Some(why) = why {
                gone.push((path.clone(), why));
            }
        }
        for (path, why) in gone {
            if self.unreadable.remove(&path).is_some() {
                self.log(
                    Level::Info,
                    "controller",
                    "config_forgotten",
                    format!("path={} cause={why}", path.display()),
                );
            }
        }
    }

    fn readable_again(&mut self, path: &Path) {
        if self.unreadable.remove(path).is_some() {
            self.log(
                Level::Info,
                "controller",
                "config_recovered",
                format!("path={}", path.display()),
            );
        }
    }

    /// Whether `profiles.d/<name>.toml` is there: `Err` when that cannot be
    /// told (named), which is not a missing profile.
    fn profile_exists(&mut self, name: &str) -> Result<bool, ()> {
        let path = self.paths.profiles_dir.join(format!("{name}.toml"));
        match fs::metadata(&path) {
            Ok(metadata) => {
                self.readable_again(&path);
                Ok(metadata.is_file())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.readable_again(&path);
                Ok(false)
            }
            Err(error) => {
                self.unreadable_now(&path, &error.to_string());
                Err(())
            }
        }
    }

    /// The profiles `profiles.d` names, sorted; an unreadable directory is
    /// named and is `Err`, never an empty list.
    fn profile_list(&mut self) -> Result<Vec<String>, String> {
        let dir = self.paths.profiles_dir.clone();
        match profile_names_in(&dir) {
            Ok(names) => {
                self.readable_again(&dir);
                Ok(names)
            }
            Err(cause) => {
                self.unreadable_now(&dir, &cause);
                Err(cause)
            }
        }
    }

    /// A `running` run.state left by a daemon that died is a dead run: say so
    /// rather than leave it reading Running (or stale) forever.
    fn reconcile_dead_run(&mut self, now: u64) {
        let path = self.paths.state_dir.join("run.state");
        let Some(previous) = self.read_or_default(&path, "run.state is left as it is") else {
            return;
        };
        let doc = routines::KvDocument::parse(&previous, 64);
        if doc.get("state") != Some("running") {
            return;
        }
        let scope = doc
            .get("scope")
            .filter(|s| *s == "all" || valid_name(s))
            .unwrap_or("none")
            .to_owned();
        let action = if doc.get("operation") == Some("plan") {
            Action::Plan
        } else {
            Action::Sync
        };
        let started = doc
            .get("started_epoch")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut record = RunRecord::running(&scope, static_operation(action), started);
        record.status = RunStatus::Failed;
        record.finished = now.max(started);
        record.reason = "runner_died".into();
        record.detail = "the service stopped or died while this run was in flight".into();
        record.outcome = Some(RunOutcome::Failed);
        let _ = self.write_state(&path, render_run_state(&record, Some(&previous)));
        #[cfg(target_os = "linux")]
        if self.settings.publish_run_lock {
            self.remove_run_lock("reconcile");
        }
        self.log(
            Level::Warn,
            "controller",
            "run_reconciled",
            format!("scope={scope} started={started} reason=runner_died"),
        );
    }

    fn startup(&mut self) {
        self.reload("start");
        if let Some(now) = (self.wall)() {
            self.reconcile_dead_run(now);
        }
        let now = self.now().unwrap_or(0);
        self.schedule_deadline = routines::schedule_initial_deadline(
            now,
            self.schedule.interval,
            routines::parse_schedule_deadline(
                self.read_or_default(
                    &self.paths.state_dir.join("schedule.state"),
                    "the next scheduled run is computed afresh",
                )
                .as_deref(),
            ),
        );
        if self.schedule.enabled {
            self.save_schedule();
        }
        self.write_controller_state(true);
        self.activity(
            "service.started",
            "none",
            "running",
            "controller",
            Level::Info,
            "The sync service started".into(),
        );
        self.log(
            Level::Info,
            "controller",
            "service_started",
            format!("pid={} routines={}", self.pid, self.routines.len()),
        );
    }

    fn next_wake(&self) -> Duration {
        let mut wake = self.settings.wake_cap;
        let instant_now = Instant::now();
        for (_, deadline, _) in &self.waiters {
            wake = wake.min(deadline.saturating_duration_since(instant_now));
        }
        if let Some(deadline) = self.shutdown_deadline {
            wake = wake.min(deadline.saturating_duration_since(instant_now));
        }
        let now = (self.wall)().unwrap_or(0);
        let until_epoch = |epoch: u64| Duration::from_secs(epoch.saturating_sub(now));
        if self.schedule.enabled && self.schedule_deadline > 0 {
            wake = wake.min(until_epoch(self.schedule_deadline));
        }
        for entry in self.routines.values() {
            if let (Ok(Some(routine)), Ok(state)) = (&entry.routine, &entry.state) {
                if state.next_run > 0 {
                    wake = wake.min(until_epoch(state.next_run));
                }
                if let Mode::Realtime { debounce, .. } = routine.mode
                    && let Some(at) = entry.dirty.due_at(Duration::from_secs(debounce))
                {
                    wake = wake.min(at.saturating_duration_since(instant_now));
                }
                if let Gate::Pending { started, .. } = &entry.convergence.gate {
                    wake = wake.min(
                        (*started + converged::CHECK_DEADLINE)
                            .saturating_duration_since(instant_now),
                    );
                }
            }
        }
        wake.max(Duration::from_millis(10))
    }

    fn handle(&mut self, message: Msg) {
        match message {
            Msg::Signal(signal) => match signal_kind(signal) {
                Some(SignalKind::Stop) => self.begin_shutdown("signal"),
                Some(SignalKind::Reload) => {
                    self.reload("signal");
                    self.turn_now = true;
                }
                Some(SignalKind::Wake) | None => self.turn_now = true,
            },
            Msg::Ctl(request, reply) => self.request(request, reply),
            Msg::Exec(id, event) => self.exec_event(id, event),
            Msg::MutationDone(id, outcome) => self.mutation_done(id, outcome),
            Msg::Armed(generation, event) => {
                // An event of an earlier arming (the routine was re-armed or
                // removed since) describes a watch that no longer exists.
                let current = self
                    .routines
                    .get(change_routine(&event))
                    .and_then(|entry| entry.armed.as_ref())
                    .is_some_and(|spec| spec.generation == generation);
                if current {
                    self.change(event);
                }
            }
            Msg::AuditHealth(degraded) => self.audit_health(degraded),
            Msg::Checked {
                routine,
                generation,
                token,
                outcome,
            } => self.checked(&routine, generation, token, outcome),
            #[cfg(test)]
            Msg::Change(event) => self.change(event),
        }
    }

    /// H2: the service is degraded while the audit reconcile fails past its
    /// bound (queued dashboard jobs are refused `audit_unavailable`):
    /// controller.state carries it, so the dashboard shows it as amber, and
    /// the keys go once it recovers. Each change is named.
    fn audit_health(&mut self, degraded: Option<ControllerDegraded>) {
        if degraded == self.audit_degraded {
            return;
        }
        match &degraded {
            Some(now) => self.log(
                Level::Warn,
                "controller",
                "service_degraded",
                format!(
                    "reason={} since={} cause={}",
                    now.reason,
                    now.since,
                    sanitize_detail(&now.cause, DEGRADED_CAUSE_MAX)
                ),
            ),
            None => {
                let reason = self
                    .audit_degraded
                    .as_ref()
                    .map_or("none", |was| was.reason);
                self.log(
                    Level::Info,
                    "controller",
                    "service_degraded_cleared",
                    format!("reason={reason}"),
                );
            }
        }
        self.audit_degraded = degraded;
        self.write_controller_state(!self.shutdown);
    }

    // ------------------------------------------------------------ records

    fn ring(&mut self, value: Value) {
        if self.events.len() == EVENT_RING {
            self.events.pop_front();
        }
        self.events.push_back(value);
    }

    fn log(&mut self, level: Level, category: &'static str, event: &'static str, detail: String) {
        let epoch = (self.wall)().unwrap_or(0);
        let record = LogEvent {
            level,
            category,
            event,
            detail,
        };
        self.ring(json!({
            "epoch": epoch, "level": level.as_str(), "event": event, "detail": record.detail,
        }));
        if let Err(cause) = self.sink.log(epoch, &record) {
            // The sink is the log; the only place left is stderr, which the
            // lifecycle points at the daemon's own log (I-16).
            eprintln!(
                "sdsyncd: controller log event {event} could not be written ({cause}): level={} {}",
                level.as_str(),
                record.detail
            );
        }
    }

    /// Returns false when the row could not be written (the caller degrades).
    fn activity(
        &mut self,
        code: &'static str,
        profile: &str,
        state: &'static str,
        category: &'static str,
        level: Level,
        message: String,
    ) -> bool {
        let epoch = (self.wall)().unwrap_or(0);
        let row = ActivityRow {
            code,
            profile: profile.to_owned(),
            state,
            category,
            level,
            message,
        };
        match self.sink.activity(epoch, &row) {
            Ok(()) => true,
            Err(cause) => {
                self.log(
                    Level::Error,
                    "controller",
                    "activity_append_failed",
                    format!("code={code} cause={cause}"),
                );
                false
            }
        }
    }

    /// Write a state file; a failure is logged once per episode per file, and a
    /// recovery is logged too.
    fn write_state(&mut self, path: &Path, bytes: Vec<u8>) -> Result<(), WriteError> {
        let key = path.display().to_string();
        let result = self.writer.write(path, bytes, STATE_WRITE_DEADLINE);
        match &result {
            Ok(()) => {
                if self.write_failures.remove(&key) {
                    self.log(
                        Level::Warn,
                        "controller",
                        "state_write_recovered",
                        format!("path={key}"),
                    );
                }
            }
            Err(error) => {
                if self.write_failures.insert(key) {
                    let event = if error.step == "timeout" {
                        "state_write_timeout"
                    } else {
                        "state_write_failed"
                    };
                    self.log(Level::Error, "controller", event, error.to_string());
                }
            }
        }
        result
    }

    fn write_controller_state(&mut self, running: bool) {
        let next = if self.schedule.enabled {
            self.schedule_deadline
        } else {
            0
        };
        let active = self.active.as_ref().and_then(|a| a.pid).unwrap_or(0);
        let updated = (self.wall)().unwrap_or(0);
        let run_degraded = self
            .run_audit_refusals
            .as_ref()
            .map(AuditRefusals::degraded);
        let path = self.paths.state_dir.join("controller.state");
        let _ = self.write_state(
            &path,
            render_controller_state(
                running,
                self.pid,
                next,
                active,
                updated,
                // A stopped service publishes no degradation of its own. The
                // queue's (dashboard jobs refused) names more than the runs'.
                self.audit_degraded
                    .as_ref()
                    .or(run_degraded.as_ref())
                    .filter(|_| running),
            ),
        );
        self.last_controller_write = Some(Instant::now());
    }

    fn save_schedule(&mut self) {
        let path = self.paths.state_dir.join("schedule.state");
        if self
            .write_state(&path, render_schedule_state(self.schedule_deadline))
            .is_err()
        {
            // write_state named it; the deadline lives on in memory.
        }
    }

    fn routine_state_path(&self, name: &str) -> PathBuf {
        self.paths.routine_state_dir.join(format!("{name}.state"))
    }

    /// Persist a routine's state. `false` when it did not land.
    fn save_routine(&mut self, name: &str) -> bool {
        let Some(Ok(state)) = self.routines.get(name).map(|e| e.state.clone()) else {
            return false;
        };
        let path = self.routine_state_path(name);
        self.write_state(&path, state.render()).is_ok()
    }

    fn apply_effects(&mut self, name: &str, effects: Vec<Effect>) -> bool {
        let mut saved = true;
        for effect in effects {
            match effect {
                Effect::Save => saved &= self.save_routine(name),
                Effect::Log {
                    level,
                    event,
                    detail,
                } => self.log(level, "scheduler", event, detail),
                Effect::Activity {
                    code,
                    state,
                    message,
                    level,
                } => {
                    self.activity(code, name, state, "routines", level, message);
                }
                Effect::Escalate { exit } => {
                    // Cooldown already applied (finish_routine); delivery is
                    // asynchronous and names its own failures.
                    self.alerts.escalate(name, exit);
                }
            }
        }
        saved
    }

    // ------------------------------------------------------------ configuration

    fn reload(&mut self, why: &str) {
        self.load_lasting();
        let schedule_path = self.paths.config_dir.join("schedule.conf");
        let schedule = match self.read_document(&schedule_path) {
            Ok(bytes) => routines::parse_schedule(bytes.as_deref()),
            // Named; the schedule last read stays in force.
            Err(_) => self.schedule.clone(),
        };
        if schedule.invalid_max_total && !self.schedule.invalid_max_total {
            self.log(
                Level::Warn,
                "scheduler",
                "schedule_invalid",
                "field=max_total_delete".into(),
            );
        }
        if schedule.enabled && !self.schedule.enabled {
            let now = (self.wall)().unwrap_or(0);
            self.schedule_deadline =
                routines::schedule_initial_deadline(now, schedule.interval, self.schedule_deadline);
        } else if schedule.enabled
            && schedule.interval != self.schedule.interval
            && self.schedule_deadline > 0
        {
            let now = (self.wall)().unwrap_or(0);
            self.schedule_deadline = self.schedule_deadline.min(now + schedule.interval);
        }
        self.schedule = schedule;

        let routines_dir = self.paths.routines_dir.clone();
        let names = match conf_names(&routines_dir) {
            Ok(names) => {
                self.readable_again(&routines_dir);
                names
            }
            Err(cause) => {
                // An unreadable directory is not an empty one: every routine
                // already loaded stays as it is, named.
                self.unreadable_now(&routines_dir, &cause);
                if why != "turn" {
                    self.log(
                        Level::Info,
                        "controller",
                        "configuration_loaded",
                        format!(
                            "trigger={why} routines={} kept=unreadable",
                            self.routines.len()
                        ),
                    );
                }
                return;
            }
        };
        let present: HashSet<String> = names.iter().cloned().collect();
        let gone: Vec<String> = self
            .routines
            .keys()
            .filter(|name| !present.contains(*name))
            .cloned()
            .collect();
        for name in gone {
            if let Some(entry) = self.routines.remove(&name)
                && entry.armed.is_some()
                && let Some(changes) = self.changes.as_mut()
            {
                changes.disarm(&name);
            }
        }
        for name in names {
            let existing = self.routines.remove(&name);
            // What was read last stands for a document that cannot be read now
            // (named by read_document); with nothing read yet, it is a skip.
            let previous_routine = existing.as_ref().map(|e| e.routine.clone());
            let previous_facts = existing.as_ref().map(|e| e.facts.clone());
            let routine = match self.profile_exists(&name) {
                Ok(true) => {
                    let conf = self.paths.routines_dir.join(format!("{name}.conf"));
                    match self.read_document(&conf) {
                        Ok(bytes) => routines::parse_routine(bytes.as_deref()),
                        Err(_) => previous_routine.unwrap_or(Err(SkipField::Unreadable)),
                    }
                }
                Ok(false) => Err(SkipField::ProfileMissing),
                Err(()) => previous_routine.unwrap_or(Err(SkipField::Unreadable)),
            };
            let fragment = self.paths.profiles_dir.join(format!("{name}.toml"));
            let facts = match self.read_document(&fragment) {
                Ok(bytes) => routines::parse_profile_facts(bytes.as_deref()),
                Err(_) => previous_facts.unwrap_or(Err(SkipField::Unreadable)),
            };
            let state = match &existing {
                Some(entry) if entry.state.is_ok() => entry.state.clone(),
                _ => {
                    let path = self.routine_state_path(&name);
                    if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
                        Err("symlink")
                    } else {
                        match self.read_document_keeping(
                            &path,
                            "the routine is held until its state can be read",
                        ) {
                            Ok(bytes) => RoutineState::parse(bytes.as_deref()),
                            // Never a fresh state: that would reset the
                            // failure streak and the retry backoff.
                            Err(_) => Err("unreadable"),
                        }
                    }
                }
            };
            let mut entry = existing.unwrap_or(Entry {
                routine: Ok(None),
                facts: Err(SkipField::ProfileMaxDelete),
                state: Ok(RoutineState::default()),
                dirty: DirtySet::default(),
                source: SourceStatus::Ok,
                backend: None,
                backend_detail: None,
                backend_reports: BackendReports::default(),
                armed: None,
                full_due: None,
                floor_failing: false,
                trigger_seen: None,
                armed_at: None,
                observe_pending: None,
                convergence: Convergence::default(),
                ignored_deletes: 0,
                ignored_deletes_logged: None,
            });
            entry.state = state;
            let realtime =
                matches!(&routine, Ok(Some(r)) if matches!(r.mode, Mode::Realtime { .. }));
            let source = facts.as_ref().ok().and_then(|f| f.source.clone());
            // A routine or profile edited since the last convergence may make a
            // run do what an unchanged tree no longer says it would.
            if entry.routine != routine || entry.facts != facts {
                entry.convergence.forget();
            }
            entry.routine = routine;
            entry.facts = facts;
            let wanted = match (&entry.routine, &source) {
                (Ok(Some(routine)), Some(source)) => match routine.mode {
                    Mode::Realtime { poll, .. } => {
                        let fragment = self.paths.profiles_dir.join(format!("{name}.toml"));
                        Some(ArmSpec {
                            routine: name.clone(),
                            source: PathBuf::from(source),
                            fragment_stamp: file_stamp(&fragment),
                            fragment,
                            poll: Duration::from_secs(poll.max(1)),
                            last_success_epoch: entry
                                .state
                                .as_ref()
                                .ok()
                                .map(|state| state.last_success)
                                .filter(|epoch| *epoch > 0),
                            generation: 0,
                        })
                    }
                    _ => None,
                },
                _ => None,
            };
            debug_assert_eq!(wanted.is_some(), realtime && source.is_some());
            if self.changes.is_some() {
                match (wanted, entry.armed.clone()) {
                    (Some(wanted), Some(armed)) if wanted.same_target(&armed) => {}
                    (Some(mut wanted), previous) => {
                        wanted.generation = self.next_generation;
                        self.next_generation += 1;
                        if previous.is_some() {
                            // A new source or exclude list is a new watch: the
                            // old one would keep reporting the old tree.
                            self.log(
                                Level::Info,
                                "scheduler",
                                "routine_rearmed",
                                format!(
                                    "profile={name} source={} generation={}",
                                    wanted.source.display(),
                                    wanted.generation
                                ),
                            );
                        }
                        if let Some(changes) = self.changes.as_mut() {
                            if previous.is_some() {
                                changes.disarm(&name);
                            }
                            changes.arm(wanted.clone());
                        }
                        entry.armed = Some(wanted);
                        entry.armed_at = Some(Instant::now());
                        entry.convergence.forget();
                        entry.floor_failing = false;
                        entry.backend_detail = None;
                        self.end_backend_episode(&name, &mut entry);
                    }
                    (None, Some(_)) => {
                        if let Some(changes) = self.changes.as_mut() {
                            changes.disarm(&name);
                        }
                        entry.armed = None;
                        entry.armed_at = None;
                        entry.convergence.forget();
                        entry.floor_failing = false;
                        entry.backend_detail = None;
                        self.end_backend_episode(&name, &mut entry);
                        entry.dirty = DirtySet::default();
                    }
                    (None, None) => {}
                }
            }
            self.routines.insert(name, entry);
        }
        self.forget_unreadable();
        if why != "turn" {
            // A reload starts the once-per-field reporting again, so a fix that
            // does not take is reported again.
            self.skips.clear();
            self.log(
                Level::Info,
                "controller",
                "configuration_loaded",
                format!("trigger={why} routines={}", self.routines.len()),
            );
        }
    }

    // ------------------------------------------------------------ the turn

    /// Answer the `wait`s whose deadline passed: the run goes on, named.
    fn expire_waiters(&mut self) {
        let now = Instant::now();
        let (expired, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.waiters)
            .into_iter()
            .partition(|(_, deadline, _)| now >= *deadline);
        self.waiters = kept;
        for (id, _, reply) in expired {
            let mut answer = refusal(
                "wait_timeout",
                &format!("run {id} has not finished; it goes on (follow it with status)"),
            );
            answer["exit"] = json!(75);
            let _ = reply.send(answer);
        }
    }

    fn turn(&mut self) {
        self.expire_waiters();
        // Configuration is cheap to read and the shell re-read it every turn;
        // a save whose HUP never arrived still takes effect.
        self.reload("turn");
        let Some(now) = self.now() else {
            return;
        };
        if !self.flush_held() {
            return;
        }
        self.schedule_aggregate(now);
        self.start_next(now);
        self.evaluate_routines(now);
        self.observe_routines(now);
        self.sessions.expire();
        self.log_session_notes();
        if self
            .last_controller_write
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(30))
        {
            self.write_controller_state(true);
        }
    }

    fn flush_held(&mut self) -> bool {
        let Some((name, state)) = self.held.take() else {
            return true;
        };
        let path = self.routine_state_path(&name);
        if self.write_state(&path, state.render()).is_ok() {
            if let Some(entry) = self.routines.get_mut(&name) {
                entry.state = Ok(state);
            }
            true
        } else {
            // Until it lands nothing is evaluated: each would fail the same way.
            self.held = Some((name, state));
            false
        }
    }

    fn schedule_aggregate(&mut self, now: u64) {
        if !self.schedule.enabled {
            if self.schedule_deadline != 0 {
                self.schedule_deadline = 0;
                self.save_schedule();
            }
            return;
        }
        if self.schedule_deadline == 0 {
            self.schedule_deadline = now + self.schedule.interval;
            self.save_schedule();
            return;
        }
        if let Some(clamped) = super::window::clamp_clock_step(
            self.schedule_deadline as i64,
            now as i64,
            self.schedule.interval as i64,
        ) {
            self.log(
                Level::Warn,
                "scheduler",
                "clock_step_detected",
                format!(
                    "scope=schedule field=next_run_epoch ahead_seconds={}",
                    self.schedule_deadline - now
                ),
            );
            self.schedule_deadline = clamped as u64 + 60;
            self.save_schedule();
            return;
        }
        let pending = self.queue.iter().any(|r| r.origin == Origin::Aggregate)
            || self
                .active
                .as_ref()
                .is_some_and(|a| a.request.origin == Origin::Aggregate);
        if now >= self.schedule_deadline && !pending {
            let Ok(profiles) = self.profile_list() else {
                // profiles.d cannot be read (named): no all-profiles run can
                // be scoped; tried again next turn.
                return;
            };
            if self.held_back(&profiles, "schedule") {
                // A profile in a lasting block would be killed again by an
                // all-profiles run; the next attempt is a whole interval away.
                self.schedule_deadline = now + self.schedule.interval;
                self.save_schedule();
                return;
            }
        }
        if now >= self.schedule_deadline && !pending {
            let id = self.take_id();
            self.queue.push_back(RunRequest {
                id,
                origin: Origin::Aggregate,
                action: Action::Sync,
                scope: "all".into(),
                allow_delete: self.schedule.allow_delete,
                max_total_delete: Some(self.schedule.max_total_delete),
                scopes: Vec::new(),
            });
        }
    }

    // ------------------------------------------------------------ lasting blocks

    /// The fingerprint a block is tied to: the profile fragment and the
    /// performance level, by content.
    /// `None` when either document cannot be read (named): a block is then
    /// neither cleared nor judged changed.
    fn settings_fingerprint(&mut self, name: &str) -> Option<u64> {
        let fragment = self
            .read_document(&self.paths.profiles_dir.join(format!("{name}.toml")))
            .ok()?;
        let performance = self
            .read_document(&self.paths.config_dir.join("performance.conf"))
            .ok()?;
        Some(super::lasting::fingerprint(
            fragment.as_deref(),
            performance.as_deref(),
        ))
    }

    /// Read `var/state/lasting`: drop the block of a removed profile and of a
    /// profile whose settings changed; hold an unreadable record as a block.
    fn load_lasting(&mut self) {
        let dir = self.paths.lasting_dir.clone();
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.blocked.clear();
                return;
            }
            Err(error) => {
                // Keep what was held: an unreadable directory is not a lifted block.
                if self.lasting_reported.insert(format!("dir {error}")) {
                    self.log(
                        Level::Error,
                        "controller",
                        "lasting_state_unreadable",
                        format!("path={} cause={error}", dir.display()),
                    );
                }
                return;
            }
        };
        let mut found = BTreeMap::new();
        for entry in entries.flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            let Some(name) = file.strip_suffix(".state").filter(|n| valid_name(n)) else {
                continue;
            };
            let name = name.to_owned();
            let path = entry.path();
            if !self
                .paths
                .profiles_dir
                .join(format!("{name}.toml"))
                .is_file()
            {
                self.remove_block_file(&name, "profile_removed");
                continue;
            }
            let parsed = match fs::symlink_metadata(&path) {
                Ok(metadata) if !metadata.file_type().is_file() => {
                    Err("not a regular file".to_owned())
                }
                Ok(_) => match fs::read(&path) {
                    Ok(bytes) => super::lasting::Lasting::parse(&bytes),
                    Err(error) => Err(error.to_string()),
                },
                Err(error) => Err(error.to_string()),
            };
            match parsed {
                Ok(lasting)
                    if self
                        .settings_fingerprint(&name)
                        .is_some_and(|now| now != lasting.fingerprint) =>
                {
                    // The fragment is read twice (is_file above, the
                    // fingerprint here): one removed in between reads as
                    // changed settings, but the cause is its removal.
                    let fragment = self.paths.profiles_dir.join(format!("{name}.toml"));
                    let cause = if fragment.is_file() {
                        "settings_changed"
                    } else {
                        "profile_removed"
                    };
                    self.remove_block_file(&name, cause);
                }
                Ok(lasting) => {
                    found.insert(name, Blocked::Lasting(lasting));
                }
                Err(cause) => {
                    if self.lasting_reported.insert(format!("{name} {cause}")) {
                        self.log(
                            Level::Warn,
                            "controller",
                            "lasting_state_unreadable",
                            format!("profile={name} path={} cause={cause}", path.display()),
                        );
                    }
                    found.insert(
                        name,
                        Blocked::Unreadable(format!("{}: {cause}", path.display())),
                    );
                }
            }
        }
        self.blocked = found;
    }

    fn remove_block_file(&mut self, name: &str, cause: &str) {
        let path = self.paths.lasting_dir.join(format!("{name}.state"));
        match fs::remove_file(&path) {
            Ok(()) => self.log(
                Level::Info,
                "controller",
                "lasting_cleared",
                format!("profile={name} cause={cause}"),
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                if self
                    .lasting_reported
                    .insert(format!("{name} remove {error}"))
                {
                    self.log(
                        Level::Error,
                        "controller",
                        "lasting_unremovable",
                        format!(
                            "profile={name} path={} cause={error} wanted={cause}",
                            path.display()
                        ),
                    );
                }
            }
        }
        self.blocked.remove(name);
        self.suppressed_logged.remove(name);
    }

    /// Hold `profile`'s automatic runs after an OOM kill, durably.
    fn block(&mut self, profile: &str, reason: &str, detail: &str, finished: u64) {
        let lasting = super::lasting::Lasting {
            reason: reason.to_owned(),
            detail: detail.to_owned(),
            since: finished,
            // Unreadable settings (named): 0 matches no real fingerprint,
            // so the next readable change lifts the block, never a silence.
            fingerprint: self.settings_fingerprint(profile).unwrap_or(0),
        };
        let dir = self.paths.lasting_dir.clone();
        let path = dir.join(format!("{profile}.state"));
        let written = create_private_dir(&dir)
            .map_err(|error| format!("{}: {error}", dir.display()))
            .and_then(|()| {
                self.write_state(&path, lasting.render())
                    .map_err(|error| error.to_string())
            });
        if let Err(cause) = written {
            // Held for this process's life anyway; a restart would forget it.
            self.log(
                Level::Error,
                "controller",
                "lasting_unwritable",
                format!("profile={profile} path={} cause={cause}", path.display()),
            );
        }
        self.log(
            Level::Warn,
            "controller",
            "lasting_blocked",
            format!(
                "profile={profile} reason={reason} clears_on=run_now_or_settings_change detail={}",
                sanitize_detail(detail, 160)
            ),
        );
        self.suppressed_logged.remove(profile);
        self.blocked
            .insert(profile.to_owned(), Blocked::Lasting(lasting));
    }

    /// The runner's pre-core checks for this run (Linux: the package's own
    /// policy and secrets; elsewhere none, as there is no package).
    fn preflight(
        &self,
        request: &RunRequest,
        profiles: &[String],
    ) -> Option<super::executor::PreflightStep> {
        #[cfg(target_os = "linux")]
        {
            let home = self.paths.config_dir.parent()?.to_path_buf();
            let profiles = profiles.to_vec();
            let allow_delete = request.allow_delete;
            let uid = super::sys::geteuid();
            Some(super::executor::PreflightStep(Arc::new(move || {
                super::preflight::check(&home, &profiles, allow_delete, uid)
            })))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (request, profiles);
            None
        }
    }

    /// Lift the blocks a requested run of `scope` covers.
    fn clear_blocks(&mut self, scope: &str, cause: &str) {
        let names: Vec<String> = self
            .blocked
            .keys()
            .filter(|name| scope == "all" || name.as_str() == scope)
            .cloned()
            .collect();
        for name in names {
            self.remove_block_file(&name, cause);
        }
    }

    /// Whether an automatic run of `profiles` is held back by a block; each
    /// held profile is logged at most once an hour, so the hold is never silent
    /// and never floods the log.
    fn held_back(&mut self, profiles: &[String], run: &str) -> bool {
        let held: Vec<(String, String)> = profiles
            .iter()
            .filter_map(|p| {
                self.blocked
                    .get(p)
                    .map(|b| (p.clone(), b.reason().to_owned()))
            })
            .collect();
        for (profile, reason) in &held {
            let due = self
                .suppressed_logged
                .get(profile)
                .is_none_or(|at| at.elapsed() >= SUPPRESSED_LOG_EVERY);
            if due {
                self.suppressed_logged
                    .insert(profile.clone(), Instant::now());
                self.log(
                    Level::Warn,
                    "scheduler",
                    "routine_suppressed",
                    format!(
                        "profile={profile} run={run} reason={reason} clears_on=run_now_or_settings_change"
                    ),
                );
            }
        }
        !held.is_empty()
    }

    fn take_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn evaluate_routines(&mut self, now: u64) {
        // The daily safety net of every armed realtime routine: the whole tree
        // once a day, whatever the watcher saw.
        let instant = Instant::now();
        let every = self.settings.full_reconcile_every;
        let mut marked = Vec::new();
        for (name, entry) in &mut self.routines {
            if entry.armed.is_none() {
                entry.full_due = None;
                continue;
            }
            match entry.full_due {
                None => entry.full_due = Some(instant + every),
                Some(due) if instant >= due => {
                    entry.dirty.mark_whole_tree(instant);
                    entry.full_due = Some(instant + every);
                    marked.push(name.clone());
                }
                Some(_) => {}
            }
        }
        for name in marked {
            self.log(
                Level::Info,
                "scheduler",
                "routine_full_reconcile",
                format!("profile={name} every_seconds={}", every.as_secs()),
            );
        }
        let names: Vec<String> = self.routines.keys().cloned().collect();
        for name in names {
            if self.shutdown {
                return;
            }
            let running_here = self.active.as_ref().is_some_and(
                |a| matches!(&a.request.origin, Origin::Routine { name: n, .. } if *n == name),
            );
            if running_here {
                continue;
            }
            let slot_free = self.active.is_none() && self.queue.is_empty();
            let Some(entry) = self.routines.get(&name) else {
                continue;
            };
            let routine = match &entry.routine {
                Ok(Some(routine)) => routine.clone(),
                Ok(None) => continue,
                Err(field) => {
                    let field = *field;
                    self.skip(&name, field);
                    continue;
                }
            };
            let facts = match &entry.facts {
                Ok(facts) => facts.clone(),
                Err(field) => {
                    let field = *field;
                    self.skip(&name, field);
                    continue;
                }
            };
            let mut state = match &entry.state {
                Ok(state) => state.clone(),
                Err(field) => {
                    if self.skips.insert((name.clone(), SkipField::Number)) {
                        self.log(
                            Level::Warn,
                            "scheduler",
                            "routine_state_invalid",
                            format!("profile={name} field={field}"),
                        );
                    }
                    continue;
                }
            };
            let window = match &routine.mode {
                Mode::Daily {
                    weekdays,
                    start,
                    end,
                } => Some(window_state(
                    weekdays,
                    start,
                    end,
                    now as i64,
                    &state.last_day,
                    self.clock.as_ref(),
                )),
                _ => None,
            };
            let realtime = match routine.mode {
                Mode::Realtime { debounce, .. } => {
                    let (backend, reason) = match (&self.changes, entry.backend) {
                        (_, Some(reported)) => reported,
                        (Some(_), None) => (Backend::Polling, BackendReason::WatchSetupFailed),
                        (None, None) => (Backend::Polling, BackendReason::WatchUnavailable),
                    };
                    Some(RealtimeView {
                        backend,
                        reason,
                        due: entry
                            .dirty
                            .due(Instant::now(), Duration::from_secs(debounce)),
                    })
                }
                _ => None,
            };
            let source = entry.source;
            let profile_state_dir = self.paths.profile_state_dir.clone();
            // N-D8: what each dependency read did, named after the evaluation
            // (an unreadable record is not met, and was dropped unnamed).
            let dependency_reads: std::cell::RefCell<Vec<(PathBuf, Result<(), String>)>> =
                std::cell::RefCell::new(Vec::new());
            let deps = |list: &str| {
                routines::dependencies_allow(list, &|dep: &str| {
                    let path = profile_state_dir.join(format!("{dep}.state"));
                    let read = match fs::symlink_metadata(&path) {
                        // Absent: never completed. A symlink is not the
                        // package's record: not met (as the shell reads it).
                        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                        Ok(metadata) if metadata.file_type().is_symlink() => Ok(None),
                        Err(error) => Err(error.to_string()),
                        Ok(_) => read_document(&path),
                    };
                    match read {
                        Ok(bytes) => {
                            dependency_reads.borrow_mut().push((path, Ok(())));
                            bytes.map(|bytes| routines::profile_completion_state(&bytes))
                        }
                        Err(cause) => {
                            dependency_reads.borrow_mut().push((path, Err(cause)));
                            None
                        }
                    }
                })
            };
            let inputs = Inputs {
                name: &name,
                now,
                profile_max_delete: facts.max_delete.unwrap_or(0),
                window: window.clone(),
                realtime,
                source,
                dependencies_ok: &deps,
                shutdown: self.shutdown,
            };
            let mut effects = Vec::new();
            let verdict = routines::evaluate(&routine, &mut state, &inputs, &mut effects);
            for (path, read) in dependency_reads.take() {
                match read {
                    Ok(()) => self.readable_again(&path),
                    Err(cause) => self.unreadable_now_keeping(&path, &cause, KEPT_DEPENDENCY),
                }
            }
            match (&window, self.clock_episodes.contains(&name)) {
                (Some(Ok(_)), true) => {
                    self.clock_episodes.remove(&name);
                    self.log(
                        Level::Info,
                        "scheduler",
                        "routine_clock_recovered",
                        format!("profile={name}"),
                    );
                }
                (Some(Err(error)), false) if verdict == Verdict::ClockUnavailable => {
                    self.clock_episodes.insert(name.clone());
                    self.log(
                        Level::Error,
                        "scheduler",
                        "routine_clock_unavailable",
                        format!(
                            "profile={name} cause=the local date and time could not be read (status {})",
                            error.status()
                        ),
                    );
                }
                _ => {}
            }
            if matches!(verdict, Verdict::Dispatch(_))
                && self.held_back(std::slice::from_ref(&name), "routine")
            {
                // Held by a lasting block: nothing is committed, so the routine
                // stays due and runs as soon as the block is lifted.
                continue;
            }
            if matches!(verdict, Verdict::Dispatch(_)) && !slot_free {
                // Not this turn: the slot is taken. Nothing is committed, so the
                // routine is evaluated again once it frees (I-1).
                continue;
            }
            // P8: a realtime dispatch that cannot change anything is skipped,
            // named; one that might is dispatched with the directories it read
            // before the core starts. Nothing is committed while it waits.
            let mut snapshot = None;
            if matches!(verdict, Verdict::Dispatch(_))
                && matches!(routine.mode, Mode::Realtime { .. })
                && routine.action == Action::Sync
            {
                match self.convergence_gate(&name, now) {
                    GateVerdict::Dispatch(taken) => snapshot = taken,
                    GateVerdict::Wait | GateVerdict::Skipped => continue,
                }
            }
            if let Some(entry) = self.routines.get_mut(&name) {
                entry.state = Ok(state);
            }
            let saved = self.apply_effects(&name, effects);
            match verdict {
                Verdict::Skip(field) => self.skip(&name, field),
                Verdict::Dispatch(dispatch) => {
                    if !saved {
                        // The record of this run cannot be written; started anyway,
                        // nothing on disk would say it ran (shell: `break`).
                        return;
                    }
                    let (dirty, scopes) = match routine.mode {
                        Mode::Realtime { .. } => {
                            let dirty = self
                                .routines
                                .get_mut(&name)
                                .map(|e| std::mem::take(&mut e.dirty))
                                .unwrap_or_default();
                            let scopes = dirty.scope_set();
                            (Some(dirty), scopes)
                        }
                        _ => (None, Vec::new()),
                    };
                    let id = self.take_id();
                    let request = RunRequest {
                        id,
                        origin: Origin::Routine {
                            name: name.clone(),
                            window_day: dispatch.window_day,
                            dirty,
                            snapshot,
                        },
                        action: routine.action,
                        scope: name.clone(),
                        allow_delete: routine.allow_delete,
                        max_total_delete: None,
                        scopes,
                    };
                    self.start(request, now);
                }
                Verdict::Idle | Verdict::ClockUnavailable => {}
            }
        }
    }

    /// P8: whether a due realtime dispatch has anything to do.
    ///
    /// The dirty directories are read on their own thread and compared with
    /// what the last converged runs left (daemon/converged.rs). Every answer is
    /// named: a skip is logged and counted in `ctl status`, a check that could
    /// not be made is named once per cause and the dispatch goes ahead as it
    /// always did.
    fn convergence_gate(&mut self, name: &str, now_epoch: u64) -> GateVerdict {
        // Change times are read on Unix only; elsewhere nothing can be proven
        // unchanged, which is not worth a thread per dispatch to say.
        if !cfg!(unix) {
            return GateVerdict::Dispatch(None);
        }
        let tx = self.tx.clone();
        let Some(entry) = self.routines.get_mut(name) else {
            return GateVerdict::Dispatch(None);
        };
        let Some(armed) = entry.armed.clone() else {
            return GateVerdict::Dispatch(None);
        };
        if entry.dirty.whole_tree || entry.dirty.dirs.is_empty() {
            entry.convergence.gate = Gate::Idle;
            return GateVerdict::Dispatch(None);
        }
        // Only a set of directories whose direct children changed can be
        // compared with a manifest; one with a recursive element (something
        // appeared or moved) is dispatched as always.
        if entry.dirty.dirs.values().any(|d| *d == Depth::Recursive) {
            entry.convergence.gate = Gate::Idle;
            return GateVerdict::Dispatch(None);
        }
        let dirs: std::collections::BTreeSet<String> = entry.dirty.dirs.keys().cloned().collect();
        let last_event = entry.dirty.last_event;
        let mut unavailable: Option<String> = None;
        let verdict = match std::mem::take(&mut entry.convergence.gate) {
            Gate::Done {
                dirs: checked,
                last_event: at,
                answered,
                outcome,
            } if checked == dirs
                && at == last_event
                && answered.elapsed() < converged::ANSWER_VALID =>
            {
                match outcome {
                    CheckOutcome::Unchanged => {
                        entry.dirty = DirtySet::default();
                        entry.convergence.skipped_runs += 1;
                        entry.convergence.last_skip_epoch = now_epoch;
                        entry.convergence.unavailable = None;
                        GateVerdict::Skipped
                    }
                    CheckOutcome::Changed(snapshot) => {
                        entry.convergence.unavailable = None;
                        GateVerdict::Dispatch(Some(snapshot))
                    }
                    CheckOutcome::Unavailable(cause) => {
                        unavailable = Some(cause);
                        GateVerdict::Dispatch(None)
                    }
                }
            }
            Gate::Pending {
                token,
                started,
                cancel,
                dirs: checking,
                last_event: at,
            } => {
                if started.elapsed() >= converged::CHECK_DEADLINE {
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    unavailable = Some(format!(
                        "the check did not answer within {} s",
                        converged::CHECK_DEADLINE.as_secs()
                    ));
                    GateVerdict::Dispatch(None)
                } else {
                    entry.convergence.gate = Gate::Pending {
                        token,
                        started,
                        cancel,
                        dirs: checking,
                        last_event: at,
                    };
                    GateVerdict::Wait
                }
            }
            // Idle, or an answer for a dirty set that has since changed.
            _ => {
                if dirs.len() > converged::MAX_DIRS {
                    unavailable = Some(format!(
                        "{} dirty directories, more than the {} a check reads",
                        dirs.len(),
                        converged::MAX_DIRS
                    ));
                    GateVerdict::Dispatch(None)
                } else {
                    match synology_drive_sync::watch::walk_slot() {
                        Err(live) => {
                            unavailable = Some(synology_drive_sync::watch::walk_cap_refusal(live));
                            GateVerdict::Dispatch(None)
                        }
                        Ok(slot) => {
                            entry.convergence.next_token += 1;
                            let token = entry.convergence.next_token;
                            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
                            let job = CheckJob {
                                source: armed.source.clone(),
                                fragment: armed.fragment.clone(),
                                dirs: dirs.clone(),
                                manifest: entry.convergence.manifest.clone(),
                            };
                            let routine = name.to_owned();
                            let generation = armed.generation;
                            let flag = Arc::clone(&cancel);
                            let spawned = thread::Builder::new()
                                .name("sdsyncd-skip-check".to_owned())
                                .spawn(move || {
                                    let _slot = slot;
                                    let outcome = converged::check(&job, &flag);
                                    let _ = tx.send(Msg::Checked {
                                        routine,
                                        generation,
                                        token,
                                        outcome,
                                    });
                                });
                            match spawned {
                                Ok(_) => {
                                    entry.convergence.gate = Gate::Pending {
                                        token,
                                        started: Instant::now(),
                                        cancel,
                                        dirs: dirs.clone(),
                                        last_event,
                                    };
                                    GateVerdict::Wait
                                }
                                Err(error) => {
                                    unavailable =
                                        Some(format!("the check thread could not start: {error}"));
                                    GateVerdict::Dispatch(None)
                                }
                            }
                        }
                    }
                }
            }
        };
        let mut named = None;
        if let Some(cause) = unavailable
            && entry.convergence.unavailable.as_deref() != Some(cause.as_str())
        {
            entry.convergence.unavailable = Some(cause.clone());
            named = Some(cause);
        }
        let manifest_dirs = entry.convergence.manifest.len();
        let named_cause = named.clone();
        if let Some(cause) = named {
            self.log(
                Level::Info,
                "scheduler",
                "routine_skip_check_unavailable",
                format!(
                    "profile={name} cause={} action=dispatching_as_before",
                    sanitize_detail(&cause, 200)
                ),
            );
        }
        if let Some(cause) = &named_cause {
            self.activity(
                "routine.skip_check_unavailable",
                name,
                "unavailable",
                "routines",
                Level::Info,
                format!(
                    "Realtime change dispatched without the unchanged-folder check: {}",
                    sanitize_detail(cause, 110)
                ),
            );
        }
        if matches!(verdict, GateVerdict::Skipped) {
            self.skip_note(name, dirs.len());
            self.log(
                Level::Info,
                "scheduler",
                "routine_run_skipped",
                format!(
                    "profile={name} dirs={} reason={SKIP_UNCHANGED} converged_dirs={manifest_dirs}",
                    dirs.len()
                ),
            );
        }
        verdict
    }

    /// One Activity row an hour per routine for dispatches skipped as unchanged,
    /// with how many were skipped since the last row (the log has every one).
    fn skip_note(&mut self, name: &str, dirs: usize) {
        let now = Instant::now();
        let Some(entry) = self.routines.get_mut(name) else {
            return;
        };
        let convergence = &mut entry.convergence;
        convergence.skipped_since_row += 1;
        if convergence
            .skip_row_at
            .is_some_and(|at| now.duration_since(at) < SKIP_ROW_EVERY)
        {
            return;
        }
        convergence.skip_row_at = Some(now);
        let count = std::mem::take(&mut convergence.skipped_since_row);
        self.activity(
            "routine.skipped",
            name,
            "succeeded",
            "routines",
            Level::Info,
            format!(
                "Realtime change skipped: {dirs} changed folder(s) are as the last sync left them \
                ({count} skipped since the last note)"
            ),
        );
    }

    /// A check answered: kept for the dispatch to use if it is still the
    /// answer to the question (the arming and token are the ones in flight).
    fn checked(&mut self, routine: &str, generation: u64, token: u64, outcome: CheckOutcome) {
        let Some(entry) = self.routines.get_mut(routine) else {
            return;
        };
        if entry
            .armed
            .as_ref()
            .is_none_or(|a| a.generation != generation)
        {
            return;
        }
        if let Gate::Pending {
            token: pending,
            dirs,
            last_event,
            ..
        } = &entry.convergence.gate
            && *pending == token
        {
            entry.convergence.gate = Gate::Done {
                dirs: dirs.clone(),
                last_event: *last_event,
                answered: Instant::now(),
                outcome,
            };
            self.turn_now = true;
        }
    }

    /// What a finished sync run leaves in the manifests of the profiles it
    /// covered: a run that converged records the directories it was dispatched
    /// for (read before it began); one that did not forgets everything, since
    /// what it left on the NAS is not known to match any digest.
    fn note_convergence(&mut self, request: &RunRequest, profiles: &[String], converged: bool) {
        for profile in profiles {
            let Some(entry) = self.routines.get_mut(profile) else {
                continue;
            };
            if !converged {
                if !entry.convergence.manifest.is_empty() {
                    entry.convergence.manifest.clear();
                    self.log(
                        Level::Info,
                        "scheduler",
                        "routine_converged_forgotten",
                        format!(
                            "profile={profile} id={} cause=the run did not converge",
                            request.id
                        ),
                    );
                    self.activity(
                        "routine.converged_forgotten",
                        profile,
                        "changed",
                        "routines",
                        Level::Info,
                        "The run did not finish cleanly: the next change runs even if its folders look unchanged"
                            .into(),
                    );
                }
                continue;
            }
            if let Origin::Routine {
                name,
                snapshot: Some(snapshot),
                ..
            } = &request.origin
                && name == profile
            {
                entry.convergence.manifest.record(snapshot);
            }
        }
    }

    /// What looks at `name`'s source, and whether anything fully does. `None`
    /// when the routine is not evaluated at all (`skip` names that).
    ///
    /// The cause is one of the `OBSERVE_CAUSES`. A realtime routine whose
    /// native watch is down but whose poll runs is `Degraded`, never `Blind`;
    /// `Blind` is nothing at all looking, which is what 54 silent hours were.
    fn observation(&self, name: &str, entry: &Entry) -> Option<(WatchingVia, Observe, String)> {
        let routine = match &entry.routine {
            Ok(None) => {
                return Some((WatchingVia::None, Observe::Disabled, "disabled".into()));
            }
            Ok(Some(routine)) => routine,
            Err(_) => return None,
        };
        // A deletion bound weaker than the profile's can never be admitted: it
        // has its own Activity row (routine.deferred) and watches nothing.
        if let Ok(state) = &entry.state
            && state.state == RoutineRunState::Deferred
            && state.defer_reason == DeferReason::DeleteBound
        {
            return Some((WatchingVia::None, Observe::Blind, "delete_bound".into()));
        }
        let (via, mut observe, mut cause) = match routine.mode {
            Mode::Interval { .. } | Mode::Daily { .. } => {
                (WatchingVia::Schedule, Observe::Ok, "none".to_owned())
            }
            // No change source in this process (a build without one): nothing
            // to judge; the routine's own state names it.
            Mode::Realtime { .. } if self.changes.is_none() => {
                (WatchingVia::None, Observe::Ok, "none".to_owned())
            }
            Mode::Realtime { .. } => match entry.backend {
                None => {
                    let waited = entry.armed_at.map(|at| at.elapsed());
                    if waited.is_some_and(|waited| waited >= UNREPORTED_AFTER) {
                        (
                            WatchingVia::None,
                            Observe::Blind,
                            "watch_not_reporting".into(),
                        )
                    } else {
                        // Just armed: the first report is still on its way.
                        (WatchingVia::None, Observe::Ok, "none".to_owned())
                    }
                }
                Some((backend, reason)) => {
                    let reason_word = reason.as_str();
                    match (backend, reason) {
                        (_, BackendReason::SourceMissing | BackendReason::SourceSymlink) => {
                            (WatchingVia::None, Observe::Blind, reason_word.into())
                        }
                        (Backend::None, _) => {
                            let capped = entry
                                .backend_detail
                                .as_deref()
                                .is_some_and(|d| d.contains(super::watch_source::WALK_CAP_NOTE));
                            let cause = if capped {
                                "walk_cap"
                            } else if reason == BackendReason::Ok {
                                "backend_none"
                            } else {
                                reason_word
                            };
                            (WatchingVia::None, Observe::Blind, cause.into())
                        }
                        (
                            Backend::Polling,
                            BackendReason::PollUnreadable | BackendReason::PollUnavailable,
                        ) => (WatchingVia::None, Observe::Blind, reason_word.into()),
                        (Backend::Polling, BackendReason::Ok) => {
                            (WatchingVia::Poll, Observe::Ok, "none".to_owned())
                        }
                        (Backend::Polling, _) => {
                            (WatchingVia::Poll, Observe::Degraded, reason_word.into())
                        }
                        (Backend::Inotify, _) if entry.floor_failing => (
                            WatchingVia::Native,
                            Observe::Degraded,
                            "poll_floor_failed".into(),
                        ),
                        (Backend::Inotify, BackendReason::Ok) => {
                            (WatchingVia::Native, Observe::Ok, "none".to_owned())
                        }
                        (Backend::Inotify, _) => {
                            (WatchingVia::Native, Observe::Degraded, reason_word.into())
                        }
                        (Backend::Interval | Backend::Daily, _) => {
                            (WatchingVia::Schedule, Observe::Ok, "none".to_owned())
                        }
                    }
                }
            },
        };
        if self.blocked.contains_key(name) {
            observe = Observe::Blind;
            cause = "lasting_block".into();
        }
        Some((via, observe, cause))
    }

    /// C2, C3: keep each routine's observation in its state record and say it
    /// in Activity, once per episode.
    ///
    /// An episode is a (state, cause) pair kept in the record itself, so it
    /// survives a restart: a routine still blind for the same cause is not
    /// announced again, and the record's `observe_since_epoch` says since when.
    /// A routine that was never evaluated before (a record from an older build)
    /// reads as observed, so its first blind reading is announced.
    fn observe_routines(&mut self, now: u64) {
        let names: Vec<String> = self.routines.keys().cloned().collect();
        for name in names {
            let Some(entry) = self.routines.get(&name) else {
                continue;
            };
            let Ok(state) = &entry.state else {
                continue;
            };
            let Some((via, observe, cause)) = self.observation(&name, entry) else {
                continue;
            };
            let mut next = state.clone();
            let differs = (next.observe, next.observe_cause.as_str()) != (observe, cause.as_str());
            // A reading that is not yet a settled one waits out the grace: a
            // watcher still starting, a poll between two walks. A disabled
            // routine and a recovery are said at once.
            let mut pending = entry.observe_pending.clone();
            let mut announce = differs;
            if !differs || matches!(observe, Observe::Ok | Observe::Disabled) {
                pending = None;
            } else {
                let since = match &pending {
                    Some((o, c, at)) if *o == observe && *c == cause => *at,
                    _ => Instant::now(),
                };
                pending = Some((observe, cause.clone(), since));
                announce = since.elapsed() >= self.settings.observe_grace;
            }
            next.watching_via = via;
            if announce {
                next.observe = observe;
                next.observe_cause = cause.clone();
                next.observe_since = if observe == Observe::Ok { 0 } else { now };
            }
            let mut trigger_moved = false;
            if let Some(seen) = entry.trigger_seen
                && seen > next.last_trigger
                && (next.last_trigger == 0 || seen >= next.last_trigger + TRIGGER_WRITE_EVERY)
            {
                next.last_trigger = seen;
                trigger_moved = true;
            }
            let changed = next != *state;
            let previous = (state.observe, state.observe_cause.clone());
            if let Some(entry) = self.routines.get_mut(&name) {
                entry.observe_pending = pending;
                if trigger_moved {
                    entry.trigger_seen = None;
                }
            }
            if !changed {
                continue;
            }
            if let Some(entry) = self.routines.get_mut(&name) {
                entry.state = Ok(next);
            }
            self.save_routine(&name);
            if announce {
                self.announce_observation(&name, previous, observe, &cause, via);
            }
        }
    }

    fn announce_observation(
        &mut self,
        name: &str,
        previous: (Observe, String),
        observe: Observe,
        cause: &str,
        via: WatchingVia,
    ) {
        let profile = if valid_name(name) { name } else { "none" };
        if observe == Observe::Ok {
            self.log(
                Level::Info,
                "scheduler",
                "routine_observed",
                format!(
                    "profile={name} watching_via={} previous={} cause={}",
                    via.as_str(),
                    previous.0.as_str(),
                    previous.1
                ),
            );
            let message = if previous.0 == Observe::Disabled {
                "Routine is enabled again".to_owned()
            } else {
                format!("Routine is observed again (watching via {})", via.as_str())
            };
            self.activity(
                "routine.observed",
                profile,
                "changed",
                "routines",
                Level::Info,
                message,
            );
            return;
        }
        let level = if observe == Observe::Disabled {
            Level::Info
        } else {
            Level::Warn
        };
        self.log(
            level,
            "scheduler",
            "routine_unobserved",
            format!(
                "profile={name} state={} cause={cause} watching_via={}",
                observe.as_str(),
                via.as_str()
            ),
        );
        // These causes already have their Activity row where they arise
        // (routine.deferred: "Routine source is unavailable", the deletion bound).
        if matches!(cause, "source_missing" | "source_symlink" | "delete_bound") {
            return;
        }
        self.activity(
            "routine.unobserved",
            profile,
            "unavailable",
            "routines",
            level,
            observe_message(observe, cause, via),
        );
    }

    fn skip(&mut self, name: &str, field: SkipField) {
        if !self.skips.insert((name.to_owned(), field)) {
            return;
        }
        if field == SkipField::ProfileMissing {
            self.log(
                Level::Warn,
                "controller",
                "routine_profile_missing",
                format!("profile={name}"),
            );
        } else {
            self.log(
                Level::Warn,
                "controller",
                "routine_invalid",
                format!("profile={name} field={}", field.as_str()),
            );
        }
        let profile = if valid_name(name) { name } else { "none" };
        self.activity(
            "routine.deferred",
            profile,
            "deferred",
            "routines",
            Level::Warn,
            if field == SkipField::Unreadable {
                "Routine skipped: its configuration cannot be read; Logs name the file and the cause"
                    .to_owned()
            } else {
                format!(
                    "Routine skipped: its {} setting is invalid or its profile is missing",
                    field.as_str()
                )
            },
        );
    }

    // ------------------------------------------------------------ runs

    fn start_next(&mut self, now: u64) {
        if self.active.is_some() || self.shutdown {
            return;
        }
        if let Some(request) = self.queue.pop_front() {
            self.start(request, now);
        }
    }

    /// The core's arguments. An `all` run names the profiles it was scoped to
    /// (`--profiles`, the list `run.scope` publishes), never `--all-profiles`:
    /// a profile added during the run is not synced outside its scope (F5).
    fn core_args(
        &self,
        request: &RunRequest,
        profiles: &[String],
        result_record: &Path,
        progress_record: &Path,
    ) -> Vec<std::ffi::OsString> {
        let mut args: Vec<std::ffi::OsString> = vec![
            "--config".into(),
            self.paths.config_file.clone().into(),
            "--result-record".into(),
            result_record.into(),
            "--progress-record".into(),
            progress_record.into(),
            "--output".into(),
            "ndjson".into(),
            request.action.as_str().into(),
        ];
        if request.scope == "all" {
            args.push("--profiles".into());
            args.push(profiles.join(",").into());
            args.push("--max-total-delete".into());
            args.push(request.max_total_delete.unwrap_or(0).to_string().into());
        } else {
            args.push("--profile".into());
            args.push(request.scope.clone().into());
        }
        if !request.allow_delete {
            args.push("--no-delete".into());
        }
        for element in &request.scopes {
            args.push(
                match element.depth {
                    Depth::Recursive => "--scope",
                    Depth::Shallow => "--scope-shallow",
                }
                .into(),
            );
            args.push((&element.path).into());
        }
        if let Some(dir) = &self.settings.deposit_journal_dir {
            args.push("--deposit-journal".into());
            args.push(dir.into());
        }
        if let Some(dir) = &self.settings.pair_index_dir {
            args.push("--pair-index".into());
            args.push(dir.into());
            // A realtime run for a dirty set re-verifies 2 pairs, wherever its
            // directories are (a change at the root carries no `--scope` and
            // would otherwise draw 25). The whole-tree marks (the
            // daily pass, overflow, catch-up, a rules change), interval and
            // daily routines and manual runs keep the core's default. The flags
            // require `--pair-index`, so they only ever go with it.
            if matches!(
                &request.origin,
                Origin::Routine { dirty: Some(dirty), .. }
                    if !dirty.whole_tree && !dirty.is_empty()
            ) {
                for flag in ["--pair-index-canary", "--reconcile-canary"] {
                    args.push(flag.into());
                    args.push(REALTIME_CANARY.to_string().into());
                }
            }
        }
        args
    }

    /// Start a run in the (free) slot. Every way it cannot start is recorded.
    fn start(&mut self, request: RunRequest, now: u64) {
        debug_assert!(self.active.is_none(), "I-1: one run at a time");
        if self.active.is_some() {
            self.queue.push_front(request);
            return;
        }
        let profiles = if request.scope == "all" {
            match self.profile_list() {
                Ok(names) if names.is_empty() => {
                    self.refuse_start(request, now, "no profiles are configured");
                    return;
                }
                Ok(names) => names,
                Err(cause) => {
                    self.refuse_start(
                        request,
                        now,
                        &format!(
                            "{} cannot be read: {cause}",
                            self.paths.profiles_dir.display()
                        ),
                    );
                    return;
                }
            }
        } else {
            vec![request.scope.clone()]
        };
        // No run while the package's service admission is closed (a start
        // that has not committed, a stop, an upgrade or uninstall), as the
        // shell runner refused one.
        if let Err(cause) = super::state::admission(&self.paths.run_dir) {
            self.defer(request, now, "admission_refused", &cause);
            return;
        }
        // A configuration change in flight (management.lock) is never run
        // beside: its commit is several renames, and a run starting between
        // them would read a torn set. Checked again once run.lock is published,
        // as the shell runner does on both sides of taking its lock.
        #[cfg(target_os = "linux")]
        if self.settings.publish_run_lock
            && let Some(owner) =
                super::state::private_lock_owner(&self.paths.run_dir.join("management.lock"))
        {
            self.defer_busy(
                request,
                now,
                &format!("package configuration is being changed by process {owner}"),
            );
            return;
        }
        let operation = request.action.as_str();
        let run_state_path = self.paths.state_dir.join("run.state");
        let previous = self.read_or_default(&run_state_path, KEPT_RUN_STATE);
        let mut record = RunRecord::running(&request.scope, static_operation(request.action), now);
        record.heartbeat = Some(now);
        record.heartbeat_source = Some("io");
        let mut failure = self
            .write_state(
                &run_state_path,
                render_run_state(&record, previous.as_deref()),
            )
            .err()
            .map(|error| error.to_string());
        #[cfg(target_os = "linux")]
        if failure.is_none()
            && self.settings.publish_run_lock
            && let Err(error) = self.publish_run_lock(&profiles)
        {
            if error.step == "busy" {
                // Another live process holds run.lock: never taken over.
                let _ = self.write_state(&run_state_path, previous.clone().unwrap_or_default());
                self.defer_busy(request, now, &error.cause);
                return;
            }
            self.log(
                Level::Error,
                "controller",
                "run_lock_unpublished",
                error.to_string(),
            );
            failure = Some(error.to_string());
        }
        #[cfg(target_os = "linux")]
        if failure.is_none()
            && self.settings.publish_run_lock
            && let Some(owner) =
                super::state::private_lock_owner(&self.paths.run_dir.join("management.lock"))
        {
            self.remove_run_lock("management_lock");
            let _ = self.write_state(&run_state_path, previous.clone().unwrap_or_default());
            self.defer_busy(
                request,
                now,
                &format!("package configuration began changing (process {owner})"),
            );
            return;
        }
        if let Some(cause) = failure {
            self.refuse_start(request, now, &cause);
            return;
        }
        let result_record = self
            .paths
            .run_dir
            .join(format!("core-result.{}", request.id));
        let _ = fs::remove_file(&result_record);
        // H6: the core's progress record is what the watchdog sees move while
        // the core talks to the network (rchar/wchar do not count sockets).
        // Named by the core's own rule: <request id>.<job id>.json, hex.
        let progress_record = self.paths.run_dir.join(format!(
            "{:032x}.{:016x}.json",
            u128::from(self.pid),
            request.id
        ));
        let _ = fs::remove_file(&progress_record);
        // One profile's run borrows that profile's DSM session; a run over
        // several logs in and out itself.
        let session = match profiles.as_slice() {
            [profile] if request.scope != "all" => self.sessions.lend(profile),
            _ => None,
        };
        let mut args = self.core_args(&request, &profiles, &result_record, &progress_record);
        if session.is_some() {
            args.push("--session-stdin".into());
        }
        let spec = RunSpec {
            program: self.paths.core_binary.clone(),
            args,
            env: self.settings.child_env.clone(),
            nice: match self.settings.core_nice {
                Some(nice) => Some(nice),
                None => {
                    let performance = self.paths.config_dir.join("performance.conf");
                    Some(performance_nice(
                        self.read_or_default(&performance, "the Balanced performance level")
                            .as_deref(),
                    ))
                }
            },
            result_record: Some(result_record),
            progress_record: Some(progress_record),
            timings: self.settings.timings,
            preflight: self.preflight(&request, &profiles),
            session,
            audit: Some(super::executor::AuditStep {
                audit: Arc::clone(&self.audit),
                operation: match request.action {
                    Action::Plan => "plan",
                    Action::Sync => "run",
                },
                scope: request.scope.clone(),
                origin: match request.origin {
                    Origin::Requested => super::audit::AuditOrigin::Manager,
                    Origin::Routine { .. } | Origin::Aggregate => {
                        super::audit::AuditOrigin::Scheduler
                    }
                },
            }),
        };
        self.activity(
            "run.started",
            &request.scope,
            "running",
            "sync",
            Level::Info,
            format!("Package action started ({operation})"),
        );
        self.log(
            Level::Info,
            "scheduler",
            "run_started",
            format!(
                "id={} scope={} action={operation} delete={} origin={}{}",
                request.id,
                request.scope,
                request.allow_delete,
                origin_word(&request.origin),
                scope_note(&request.scopes)
            ),
        );
        let id = request.id;
        let tx = self.tx.clone();
        let sink = Box::new(move |event: ExecEvent| {
            let _ = tx.send(Msg::Exec(id, event));
        });
        let control = match self.launcher.launch(spec, sink) {
            Ok(control) => Some(control),
            Err(error) => {
                // The supervisor thread itself could not start; the run never ran.
                let _ = self.tx.send(Msg::Exec(
                    id,
                    ExecEvent::Finished(Box::new(RunReport {
                        exit: -1,
                        ending: super::executor::Ending::SpawnFailed {
                            cause: format!("the run supervisor could not start: {error}"),
                        },
                        stderr_tail: Vec::new(),
                        records: Vec::new(),
                        record_error: None,
                        oom_proven: None,
                        memory_note: None,
                        audit_error: None,
                        last_phase: None,
                    })),
                ));
                None
            }
        };
        self.active = Some(Active {
            request,
            control,
            started_epoch: now,
            started: Instant::now(),
            pid: None,
            stop: None,
            stall: None,
            heartbeat_source: "io",
            profiles,
            degraded: Vec::new(),
        });
        self.write_controller_state(true);
    }

    /// The run's record could not be written before the core started: nothing
    /// ran, which is said, and the run is tried again after the floor.
    /// A run that cannot start now because something else holds the package
    /// (a configuration change, a foreign run.lock): deferred as `busy`, named,
    /// and tried again after the retry floor, as the shell runner's exit 75.
    /// A requested run is not repeated: the operator is told to run it again.
    fn defer_busy(&mut self, request: RunRequest, now: u64, cause: &str) {
        self.defer(request, now, "lock_busy", cause);
    }

    /// [`Self::defer_busy`] with the reason named: `lock_busy` or
    /// `admission_refused` (the package's service admission is closed).
    fn defer(&mut self, request: RunRequest, now: u64, reason: &'static str, cause: &str) {
        self.log(
            Level::Warn,
            "scheduler",
            "run_deferred",
            format!(
                "id={} scope={} reason={reason} cause={cause}",
                request.id, request.scope
            ),
        );
        self.activity(
            "run.deferred",
            &request.scope,
            "deferred",
            "sync",
            Level::Warn,
            format!(
                "Package action deferred: {}; retry later",
                sanitize_detail(cause, 120)
            ),
        );
        match request.origin {
            Origin::Routine { name, dirty, .. } => {
                if let Some(entry) = self.routines.get_mut(&name) {
                    if let Some(dirty) = dirty {
                        entry.dirty.merge(dirty);
                    }
                    if let Ok(state) = entry.state.as_mut() {
                        state.state = RoutineRunState::Deferred;
                        state.defer_reason = routines::DeferReason::Busy;
                        state.last_reason = reason.into();
                        state.next_run = now + routines::RETRY_FLOOR_SECONDS;
                    }
                }
                self.save_routine(&name);
            }
            Origin::Aggregate => {
                self.schedule_deadline = now + routines::RETRY_FLOOR_SECONDS;
                self.save_schedule();
            }
            Origin::Requested => {}
        }
    }

    fn refuse_start(&mut self, request: RunRequest, now: u64, cause: &str) {
        self.log(
            Level::Error,
            "scheduler",
            "run_refused",
            format!(
                "id={} scope={} reason=state_unwritable cause={cause}",
                request.id, request.scope
            ),
        );
        self.activity(
            "run.failed",
            &request.scope,
            "failed",
            "sync",
            Level::Error,
            format!(
                "Package action did not start: its run record could not be written ({})",
                sanitize_detail(cause, 120)
            ),
        );
        match request.origin {
            Origin::Routine { name, dirty, .. } => {
                if let Some(entry) = self.routines.get_mut(&name) {
                    if let Some(dirty) = dirty {
                        entry.dirty.merge(dirty);
                    }
                    if let Ok(state) = entry.state.as_mut() {
                        state.state = RoutineRunState::Failed;
                        state.last_reason = "state_unwritable".into();
                        state.last_exit = -1;
                        state.next_run = now + routines::RETRY_FLOOR_SECONDS;
                    }
                }
                self.save_routine(&name);
            }
            Origin::Aggregate => {
                self.schedule_deadline = now + routines::RETRY_FLOOR_SECONDS;
                self.save_schedule();
            }
            Origin::Requested => {}
        }
    }

    fn exec_event(&mut self, id: u64, event: ExecEvent) {
        let Some(active) = self.active.as_mut().filter(|a| a.request.id == id) else {
            return;
        };
        match event {
            ExecEvent::Started { pid } => {
                active.pid = Some(pid);
                self.write_controller_state(true);
            }
            ExecEvent::Unobservable => {
                active.heartbeat_source = "liveness";
                let scope = active.request.scope.clone();
                self.log(
                    Level::Warn,
                    "scheduler",
                    "stall_unobservable",
                    format!("id={id} scope={scope} cause=/proc/<pid>/io is unreadable, so a hang cannot be detected"),
                );
                self.rewrite_running(None);
            }
            ExecEvent::StallWarning { idle, detail } => {
                active.stall = Some(detail.clone());
                let scope = active.request.scope.clone();
                self.log(
                    Level::Warn,
                    "scheduler",
                    "run_stalled",
                    format!(
                        "id={id} scope={scope} idle_seconds={} {detail}",
                        idle.as_secs()
                    ),
                );
            }
            ExecEvent::Finished(report) => self.finish(*report),
        }
    }

    /// Rewrite the running run.state (heartbeat source changes).
    fn rewrite_running(&mut self, heartbeat: Option<u64>) {
        let Some(active) = &self.active else { return };
        let mut record = RunRecord::running(
            &active.request.scope,
            static_operation(active.request.action),
            active.started_epoch,
        );
        record.heartbeat = heartbeat;
        record.heartbeat_source = Some(active.heartbeat_source);
        let path = self.paths.state_dir.join("run.state");
        let previous = self.read_or_default(&path, KEPT_RUN_STATE);
        let _ = self.write_state(&path, render_run_state(&record, previous.as_deref()));
    }

    fn finish(&mut self, report: RunReport) {
        let Some(mut active) = self.active.take() else {
            return;
        };
        // `wait` answers: the run's own exit, outcome and reason.
        {
            let verdict = classify(&report);
            let done = json!({
                "ok": true, "id": active.request.id, "scope": active.request.scope,
                "finished": true, "exit": report.exit, "outcome": verdict.outcome.as_str(),
                "reason": verdict.reason, "detail": verdict.detail,
            });
            if self.finished_runs.len() == 64 {
                self.finished_runs.pop_front();
            }
            self.finished_runs
                .push_back((active.request.id, done.clone()));
            let id = active.request.id;
            let (ready, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.waiters)
                .into_iter()
                .partition(|(run, _, _)| *run == id);
            self.waiters = kept;
            for (_, _, reply) in ready {
                let _ = reply.send(done.clone());
            }
        }
        if let Some(cause) = &report.audit_error {
            // The outbox still holds the run's record; the next reconciliation
            // completes it. Named, never silent.
            self.log(
                Level::Error,
                "controller",
                "audit_complete_failed",
                format!(
                    "id={} scope={} cause={}",
                    active.request.id,
                    active.request.scope,
                    sanitize_detail(cause, 200)
                ),
            );
        }
        let verdict = classify(&report);
        let finished = (self.wall)()
            .unwrap_or(active.started_epoch)
            .max(active.started_epoch);
        let request = active.request.clone();
        let sync = request.action == Action::Sync;
        // An automatic run refused again inside an open audit_unavailable
        // episode changes no state anyone acts on: it is logged and recorded
        // in run.state, but writes no Activity row and feeds no alert (2,664
        // rows in 22 h on 26.65). The episode's start and end are each named
        // once; a run someone asked for is always answered in Activity.
        let repeated_refusal = self.note_run_audit(&report, &verdict, finished)
            && !matches!(request.origin, Origin::Requested);

        // Per-profile records first; run.state last, so a reader that waits for
        // it sees every other record in place.
        if sync && !verdict.cancelled {
            for profile in active.profiles.clone() {
                let record = self.profile_record(&request, &report, &verdict, &profile, finished);
                let path = self
                    .paths
                    .profile_state_dir
                    .join(format!("{profile}.state"));
                // N-D3: the record carries the failure streak and the last
                // success; one that cannot be read is never rewritten from
                // nothing (that reset 7 failures to 1). It is left as it is,
                // named, and the run says its profile record was not written.
                let previous = match self.read_document_keeping(&path, KEPT_PROFILE_STATE) {
                    Ok(previous) => previous,
                    Err(cause) => {
                        self.log(
                            Level::Error,
                            "scheduler",
                            "profile_state_unreadable",
                            format!(
                                "id={} profile={profile} path={} cause={cause} kept={KEPT_PROFILE_STATE}",
                                request.id,
                                path.display()
                            ),
                        );
                        push_degraded(&mut active.degraded, "profile_state");
                        continue;
                    }
                };
                if let Some(bytes) = render_profile_state(&record, "sync", previous.as_deref())
                    && self.write_state(&path, bytes).is_err()
                {
                    push_degraded(&mut active.degraded, "profile_state");
                }
            }
        }
        if sync && !verdict.cancelled && verdict.reason == "core_oom_killed" {
            // The profiles the core was on when it was killed: the run's own
            // scope, or in an all-profiles run every profile it did not finish.
            let killed: Vec<String> = if request.scope == "all" {
                active
                    .profiles
                    .iter()
                    .filter(|p| !report.records.iter().any(|r| &r.profile == *p))
                    .cloned()
                    .collect()
            } else {
                vec![request.scope.clone()]
            };
            for profile in killed {
                self.block(&profile, &verdict.reason, &verdict.detail, finished);
            }
        }
        let (code, state) = match verdict.outcome {
            RunOutcome::Succeeded | RunOutcome::Partial => ("run.succeeded", "succeeded"),
            RunOutcome::Busy => ("run.deferred", "deferred"),
            RunOutcome::Cancelled => ("run.cancelled", "cancelled"),
            RunOutcome::Failed => ("run.failed", "failed"),
        };
        let level = match verdict.outcome {
            RunOutcome::Succeeded | RunOutcome::Busy | RunOutcome::Cancelled => Level::Info,
            RunOutcome::Partial => Level::Warn,
            RunOutcome::Failed => Level::Error,
        };
        let mut message = if verdict.detail.is_empty() {
            format!("Package action {}", verdict.outcome.as_str())
        } else {
            format!(
                "Package action {}: {}",
                verdict.outcome.as_str(),
                sanitize_detail(&verdict.detail, 160)
            )
        };
        // What the atomic deposit named (a previous version kept beside another writer's file, a
        // temporary copy it could not remove, an earlier run rolled back) reaches Activity on the
        // run's own row, once per run however many files it concerns, and makes the row a warning.
        let deposits = report
            .records
            .iter()
            .filter_map(|record| record.facts.deposit.as_ref())
            .collect::<Vec<_>>();
        let level = match super::state::DepositFacts::activity_note(&deposits) {
            Some(note) => {
                message = format!("{message}; {}", sanitize_detail(&note, 200));
                if level == Level::Info {
                    Level::Warn
                } else {
                    level
                }
            }
            None => level,
        };
        if !repeated_refusal && !self.activity(code, &request.scope, state, "sync", level, message)
        {
            push_degraded(&mut active.degraded, "activity");
        }
        // The failure counter, Log Center and the desktop notification, as the
        // runner fed them: a sync that succeeded or failed; a cancelled or
        // partial one reaches none of them.
        if sync && !repeated_refusal && !verdict.cancelled && verdict.outcome != RunOutcome::Partial
        {
            self.alerts.run_result(
                &request.scope,
                verdict.outcome == RunOutcome::Failed,
                if verdict.outcome == RunOutcome::Failed {
                    report.exit.max(1)
                } else {
                    0
                },
            );
        }

        // The core's stderr tail, kept where the dashboard's run-stderr source
        // reads it, under the header that ties it to this run (RB-2).
        if !report.stderr_tail.is_empty() {
            let mut document = format!(
                "# epoch={finished} scope={} operation={} exit={}\n",
                request.scope,
                request.action.as_str(),
                report.exit.max(0)
            )
            .into_bytes();
            document.extend_from_slice(&report.stderr_tail);
            if !document.ends_with(b"\n") {
                document.push(b'\n');
            }
            let path = self.paths.log_root.join("run-stderr.log");
            let rotated = rotate_generations(&path, 3);
            if let Err(cause) = rotated {
                self.log(
                    Level::Error,
                    "scheduler",
                    "run_stderr_unavailable",
                    format!("path={} step=rotate cause={cause}", path.display()),
                );
                push_degraded(&mut active.degraded, "run_stderr");
            } else if self.write_state(&path, document).is_err() {
                push_degraded(&mut active.degraded, "run_stderr");
            }
        }
        let (deferred, skipped) = sum_counts(&report);
        let mut record = RunRecord::running(
            &request.scope,
            static_operation(request.action),
            active.started_epoch,
        );
        record.status = verdict.status;
        record.finished = finished;
        record.exit = i64::from(report.exit);
        record.reason = verdict.reason.clone();
        record.detail = sanitize_detail(&verdict.detail, 160);
        record.outcome = Some(verdict.outcome);
        record.deferred = deferred;
        record.skipped = skipped;
        record.counts_unavailable = verdict.core_ran
            && !verdict.cancelled
            && deferred.is_none()
            && matches!(
                verdict.outcome,
                RunOutcome::Succeeded | RunOutcome::Partial | RunOutcome::Failed
            );
        record.degraded = active.degraded.clone();
        if let [single] = report.records.as_slice() {
            record.facts = single.facts.clone();
        }
        if let Some(error) = &report.record_error {
            self.log(
                Level::Warn,
                "scheduler",
                "result_record_unreadable",
                format!("id={} {error}", request.id),
            );
        }
        let path = self.paths.state_dir.join("run.state");
        let previous = self.read_or_default(&path, KEPT_RUN_STATE);
        let _ = self.write_state(&path, render_run_state(&record, previous.as_deref()));
        #[cfg(target_os = "linux")]
        if self.settings.publish_run_lock {
            self.remove_run_lock("run_finished");
        }

        let elapsed = active.started.elapsed().as_secs();
        self.log(
            match verdict.outcome {
                RunOutcome::Failed => Level::Error,
                RunOutcome::Partial => Level::Warn,
                _ => Level::Info,
            },
            "scheduler",
            "run_finished",
            format!(
                "id={} scope={} action={} exit={} outcome={} reason={} elapsed_seconds={elapsed}{}",
                request.id,
                request.scope,
                request.action.as_str(),
                report.exit,
                verdict.outcome.as_str(),
                verdict.reason,
                if verdict.detail.is_empty() {
                    String::new()
                } else {
                    format!(" detail={}", verdict.detail)
                }
            ),
        );
        self.ring(json!({
            "event": "run_finished", "id": request.id, "scope": request.scope,
            "exit": report.exit, "outcome": verdict.outcome.as_str(), "reason": verdict.reason,
            "detail": verdict.detail,
        }));

        if sync {
            self.note_convergence(&request, &active.profiles, run_converged(&report, &verdict));
        }
        match &request.origin {
            Origin::Routine {
                name,
                window_day,
                dirty,
                ..
            } => {
                self.finish_routine(
                    name,
                    window_day.as_deref(),
                    dirty.clone(),
                    &report,
                    &verdict,
                    finished,
                );
            }
            Origin::Aggregate => {
                let (next, level, reason) = routines::schedule_after_run(
                    finished,
                    self.schedule.interval,
                    report.exit,
                    verdict.cancelled,
                );
                self.schedule_deadline = next;
                self.save_schedule();
                let reason = if reason == "failed" {
                    verdict.reason.as_str()
                } else {
                    reason
                };
                self.log(
                    level,
                    "scheduler",
                    "scheduled_run",
                    format!("exit={} next={next} reason={reason}", report.exit),
                );
            }
            Origin::Requested => {}
        }
        self.write_controller_state(!self.shutdown);
        self.turn_now = true;
    }

    /// Follow the audit_unavailable episode of runs: a refused run opens it
    /// (named once, published as `degraded=audit_unavailable`) or extends it;
    /// a run whose audit opened ends it (named once). `true` when this run
    /// only repeated a refusal of an open episode.
    fn note_run_audit(&mut self, report: &RunReport, verdict: &RunVerdict, finished: u64) -> bool {
        use super::executor::Ending;
        match &report.ending {
            Ending::Refused {
                reason: "audit_unavailable",
                cause,
            } => {
                let cause = sanitize_detail(cause, 160);
                let repeated = match self.run_audit_refusals.as_mut() {
                    Some(open) => {
                        open.count = open.count.saturating_add(1);
                        open.cause = cause;
                        true
                    }
                    None => {
                        self.run_audit_refusals = Some(AuditRefusals {
                            count: 1,
                            since: finished,
                            cause,
                        });
                        false
                    }
                };
                if let Some(open) = self.run_audit_refusals.clone()
                    && (!repeated || open.count.is_power_of_two())
                {
                    // The start, then each doubling: a bounded number of lines.
                    self.log(
                        Level::Error,
                        "scheduler",
                        "run_audit_unavailable",
                        format!(
                            "refused={} since={} retry_seconds={} cause={}",
                            open.count,
                            open.since,
                            open.retry_seconds(),
                            open.cause
                        ),
                    );
                }
                // controller.state is rewritten as the run's end is recorded.
                repeated
            }
            // The core was started (or its start was attempted) only after its
            // audit opened: the audit works again.
            Ending::Exited
            | Ending::Stalled { .. }
            | Ending::Unkillable { .. }
            | Ending::SpawnFailed { .. } => {
                if let Some(closed) = self.run_audit_refusals.take() {
                    self.log(
                        Level::Info,
                        "scheduler",
                        "run_audit_recovered",
                        format!(
                            "refused={} since={} failing_seconds={} outcome={}",
                            closed.count,
                            closed.since,
                            finished.saturating_sub(closed.since),
                            verdict.outcome.as_str()
                        ),
                    );
                }
                false
            }
            // A refusal for another reason, or a stop before the start, says
            // nothing about the audit either way.
            Ending::Refused { .. } | Ending::Stopped { .. } => false,
        }
    }

    fn finish_routine(
        &mut self,
        name: &str,
        window_day: Option<&str>,
        dirty: Option<DirtySet>,
        report: &RunReport,
        verdict: &RunVerdict,
        finished: u64,
    ) {
        let today = self
            .clock
            .fields(finished as i64)
            .map(|f| f.day)
            .unwrap_or_else(|| "none".into());
        // Read before the routine is borrowed: an escalation's cooldown.
        let alerts = self.paths.config_dir.join("alerts.conf");
        let cooldown = super::alerts::policy_cooldown(
            self.read_or_default(&alerts, "the default alert cooldown")
                .as_deref(),
        );
        let refusal_retry = match &self.run_audit_refusals {
            Some(refusals) if verdict.reason == "audit_unavailable" => refusals.retry_seconds(),
            _ => routines::RETRY_FLOOR_SECONDS,
        };
        let Some(entry) = self.routines.get_mut(name) else {
            self.log(
                Level::Warn,
                "scheduler",
                "routine_outcome_orphaned",
                format!("profile={name} cause=the routine was removed while it ran"),
            );
            return;
        };
        // I-3: only a clean success consumes the change it was dispatched for.
        if let Some(dirty) = dirty
            && (report.exit != 0
                || verdict.cancelled
                || !matches!(report.ending, super::executor::Ending::Exited))
        {
            entry.dirty.merge(dirty);
        }
        let (Ok(Some(routine)), Ok(state)) = (&entry.routine, entry.state.as_mut()) else {
            return;
        };
        let routine = routine.clone();
        if let super::executor::Ending::SpawnFailed { .. }
        | super::executor::Ending::Refused { .. } = report.ending
        {
            // Nothing ran: recorded, consumes no retry, tried again after the
            // floor (the shell's admission_failed) -- or, while runs are refused
            // audit_unavailable, after the service-wide backoff.
            state.state = RoutineRunState::Failed;
            state.last_reason = verdict.reason.clone();
            state.last_exit = -1;
            state.next_run = finished + refusal_retry;
            let snapshot = state.clone();
            let path = self.routine_state_path(name);
            if self.write_state(&path, snapshot.render()).is_err() {
                self.held = Some((name.to_owned(), snapshot));
            }
            return;
        }
        let mut effects = Vec::new();
        let end = RunEnd {
            exit: if matches!(report.ending, super::executor::Ending::Exited) {
                report.exit
            } else if verdict.cancelled {
                143
            } else {
                report.exit.max(1)
            },
            cancelled: verdict.cancelled,
            reason: verdict.reason.clone(),
            admission_refused: false,
        };
        routines::apply_outcome(
            &routine,
            state,
            name,
            &end,
            finished,
            window_day.unwrap_or(&today),
            &mut effects,
        );
        // An exhausted ladder escalates at most once per the alert policy's
        // cooldown, per routine (escalated_epoch), as the shell did.
        if let Some(position) = effects
            .iter()
            .position(|e| matches!(e, Effect::Escalate { .. }))
        {
            if state.escalated > 0
                && finished >= state.escalated
                && finished - state.escalated < cooldown
            {
                effects.remove(position);
                effects.push(Effect::Log {
                    level: Level::Info,
                    event: "routine_escalation_cooldown",
                    detail: format!(
                        "profile={name} last={} cooldown={cooldown}",
                        state.escalated
                    ),
                });
            } else {
                state.escalated = finished;
            }
        }
        let snapshot = state.clone();
        effects.retain(|e| *e != Effect::Save);
        let path = self.routine_state_path(name);
        if self.write_state(&path, snapshot.render()).is_err() {
            self.held = Some((name.to_owned(), snapshot));
        }
        self.apply_effects(name, effects);
    }

    fn profile_record(
        &self,
        request: &RunRequest,
        report: &RunReport,
        verdict: &RunVerdict,
        profile: &str,
        finished: u64,
    ) -> ProfileRecord {
        let aggregate = request.scope == "all";
        let job = report.records.iter().find(|r| r.profile == profile);
        let (outcome, detail, path, deferred, skipped, facts) = match job {
            Some(job) => {
                let failed = job.status == "failed" || job.error_code.is_some();
                let outcome = if failed {
                    ProfileOutcome::Failed
                } else if job.outcome.as_deref() == Some("partial") {
                    ProfileOutcome::Partial
                } else {
                    ProfileOutcome::Succeeded
                };
                (
                    outcome,
                    job.error_detail.clone(),
                    job.error_path.clone(),
                    job.deferred,
                    job.skipped,
                    job.facts.clone(),
                )
            }
            None if !aggregate => (
                match verdict.outcome {
                    RunOutcome::Succeeded => ProfileOutcome::Succeeded,
                    RunOutcome::Partial => ProfileOutcome::Partial,
                    _ => ProfileOutcome::Failed,
                },
                Some(verdict.detail.clone()).filter(|d| !d.is_empty()),
                None,
                None,
                None,
                Default::default(),
            ),
            // An aggregate whose per-profile result could not be read.
            None if report.records.is_empty() => (
                ProfileOutcome::Unknown,
                Some(verdict.detail.clone()),
                None,
                None,
                None,
                Default::default(),
            ),
            None => (
                ProfileOutcome::NotRun,
                None,
                None,
                None,
                None,
                Default::default(),
            ),
        };
        let reason = match outcome {
            ProfileOutcome::Succeeded => "ok".to_owned(),
            ProfileOutcome::Partial => "deferred_paths".to_owned(),
            _ => job
                .and_then(|j| j.error_code.clone())
                .filter(|c| routines::valid_token(c))
                .unwrap_or_else(|| verdict.reason.clone()),
        };
        ProfileRecord {
            outcome,
            exit: i64::from(report.exit),
            reason,
            finished,
            aggregate,
            deferred,
            skipped,
            core_ran: verdict.core_ran,
            facts,
            detail,
            failed_path: path,
        }
    }

    // ------------------------------------------------------------ changes

    /// A routine was re-armed or disarmed: its backend episode is over, and
    /// the reports it did not log are said now (S3-12).
    fn end_backend_episode(&mut self, name: &str, entry: &mut Entry) {
        if let Some((backend, reason, suppressed)) = entry.backend_reports.end() {
            self.log(
                Level::Info,
                "scheduler",
                "routine_backend",
                format!(
                    "profile={name} backend={} reason={} suppressed_reports={suppressed} \
                     episode_ended=rearmed",
                    backend.as_str(),
                    reason.as_str()
                ),
            );
        }
    }

    fn change(&mut self, event: ChangeEvent) {
        let now = Instant::now();
        let wall = (self.wall)().unwrap_or(0);
        // N-D5: the backend's cause is carried into `ctl status`
        // (`backend_detail`), whatever the log below makes of the report. Cut
        // at 240 bytes with its tail kept: `next_walk_deadline_seconds` is
        // near the end (S3-12).
        if let ChangeEvent::Backend {
            routine, detail, ..
        } = &event
            && let Some(entry) = self.routines.get_mut(routine)
        {
            let detail = bound_detail(&sanitize_detail(detail.trim(), usize::MAX), 240);
            entry.backend_detail = (!detail.is_empty()).then_some(detail);
        }
        match event {
            ChangeEvent::Changed {
                routine,
                dir,
                depth,
            } => {
                if let Some(entry) = self.routines.get_mut(&routine) {
                    entry.dirty.mark(&dir, depth, now);
                    entry.trigger_seen = Some(wall);
                }
            }
            ChangeEvent::Deleted {
                routine,
                dir,
                depth,
            } => {
                let mut named = None;
                let mut overflowed = false;
                if let Some(entry) = self.routines.get_mut(&routine) {
                    // The core is started with `--no-delete` when the routine does
                    // not allow deletion, so a removal can only be news to a
                    // routine that does.
                    if matches!(&entry.routine, Ok(Some(r)) if !r.allow_delete) {
                        // A directory that went also takes with it what was marked at it: a
                        // folder made and removed inside the quiet period is on neither side,
                        // and a run scoped to it would fail as `scope_not_found`.
                        if depth == Depth::Recursive {
                            entry.dirty.forget_below(&dir);
                        } else if let Ok(Some(Routine {
                            mode: Mode::Realtime { debounce, .. },
                            ..
                        })) = &entry.routine
                        {
                            let debounce = *debounce;
                            // A shallow removal names a folder that still exists (a removed
                            // directory is its parent's, and its own event forgets it above).
                            // It rides: where a file went when a tool copied it elsewhere and
                            // deleted the original is the only place its old name can be
                            // found, but a removal alone starts no run.
                            if entry
                                .dirty
                                .mark_rider(&dir, now, Duration::from_secs(debounce))
                            {
                                overflowed = true;
                            }
                        }
                        entry.ignored_deletes += 1;
                        if entry
                            .ignored_deletes_logged
                            .is_none_or(|at| now.duration_since(at) >= IGNORED_LOG_EVERY)
                        {
                            entry.ignored_deletes_logged = Some(now);
                            named = Some(entry.ignored_deletes);
                        }
                    } else {
                        entry.dirty.mark(&dir, depth, now);
                        entry.trigger_seen = Some(wall);
                    }
                }
                if overflowed {
                    self.log(
                        Level::Warn,
                        "scheduler",
                        "routine_riders_overflow",
                        format!(
                            "profile={routine} reason=removal_folders_over_cap cap={} dir={}                              effect=next_run_reads_whole_tree",
                            DIRTY_CAP,
                            sanitize_detail(&dir, 120)
                        ),
                    );
                }
                if let Some(total) = named {
                    self.activity(
                        "routine.events_ignored",
                        &routine,
                        "succeeded",
                        "routines",
                        Level::Info,
                        format!(
                            "Removals are ignored: this routine does not delete on the NAS ({total} so far)"
                        ),
                    );
                    self.log(
                        Level::Info,
                        "scheduler",
                        "routine_events_ignored",
                        format!(
                            "profile={routine} reason=delete_only_no_delete ignored_total={total} \
                            first_dir={}",
                            sanitize_detail(&dir, 120)
                        ),
                    );
                }
            }
            ChangeEvent::Overflow { routine } => {
                for (name, entry) in &mut self.routines {
                    if routine.as_ref().is_none_or(|r| r == name) && entry.armed.is_some() {
                        entry.dirty.mark_whole_tree(now);
                        // Events were lost: what the manifest says is unproven.
                        entry.convergence.manifest.clear();
                        entry.trigger_seen = Some(wall);
                    }
                }
                self.log(
                    Level::Info,
                    "scheduler",
                    "routine_watch_overflow",
                    format!("profile={}", routine.as_deref().unwrap_or("all")),
                );
            }
            ChangeEvent::Backend {
                routine,
                backend,
                reason,
                detail,
            } => {
                // N-D5: every report is logged, not only a change of backend or
                // reason. The change sources send a `Backend` event only when
                // their account changed (a new cause, a grown walk deadline, the
                // entries skipped), and that account is the one thing the log
                // carries: logging on (backend, reason) alone dropped
                // `walk_deadline_exceeded`, the token the dashboard points at.
                // S3-12: one cause is one episode. A source whose account
                // changes on every reading (the skipped entries of a polling
                // tree) logs the first report, counts the rest, and the report
                // that ends the episode says how many it did not log.
                let admitted = self.routines.get_mut(&routine).map(|entry| {
                    entry.backend.replace((backend, reason));
                    entry.backend_reports.admit(backend, reason, &detail)
                });
                if let Some(Admit::Log { previous }) = admitted {
                    let level = if reason == BackendReason::Ok {
                        Level::Info
                    } else {
                        Level::Warn
                    };
                    let ended = previous
                        .map(|(b, r, suppressed)| {
                            format!(
                                "; suppressed_reports={suppressed} previous_backend={} \
                                 previous_reason={}",
                                b.as_str(),
                                r.as_str()
                            )
                        })
                        .unwrap_or_default();
                    self.log(
                        level,
                        "scheduler",
                        "routine_backend",
                        format!(
                            "profile={routine} backend={} reason={} {detail}{ended}",
                            backend.as_str(),
                            reason.as_str()
                        ),
                    );
                }
            }
            ChangeEvent::Source { routine, status } => {
                if let Some(entry) = self.routines.get_mut(&routine) {
                    entry.source = status;
                }
            }
            ChangeEvent::Notice {
                routine,
                warn,
                detail,
            } => {
                // The floor's episode is what the observation keeps (C2).
                if let Some(entry) = self.routines.get_mut(&routine) {
                    if detail.starts_with(super::watch_source::FLOOR_FAILED) {
                        entry.floor_failing = true;
                    } else if detail.starts_with(super::watch_source::FLOOR_RECOVERED) {
                        entry.floor_failing = false;
                    }
                }
                self.log(
                    if warn { Level::Warn } else { Level::Info },
                    "scheduler",
                    "routine_watch_notice",
                    format!("profile={routine} {detail}"),
                );
            }
        }
        self.turn_now = true;
    }

    // ------------------------------------------------------------ requests

    fn request(&mut self, request: Request, reply: Sender<Value>) {
        match request {
            Request::Ping => {
                let _ =
                    reply.send(json!({"ok": true, "pid": self.pid, "state": self.state_word()}));
            }
            Request::Status => {
                let _ = reply.send(self.status());
            }
            Request::Reload => {
                self.reload("ctl");
                self.turn_now = true;
                let _ = reply.send(json!({"ok": true}));
            }
            Request::Wake => {
                self.turn_now = true;
                let _ = reply.send(json!({"ok": true}));
            }
            Request::Stop => {
                self.stop_waiters.push(reply);
                self.begin_shutdown("ctl");
            }
            Request::Run {
                scope,
                action,
                allow_delete,
                max_total_delete,
            } => {
                let _ = reply.send(self.enqueue(scope, action, allow_delete, max_total_delete));
            }
            Request::RoutineNow { profile } => {
                let routine = self
                    .routines
                    .get(&profile)
                    .and_then(|e| e.routine.clone().ok().flatten());
                let answer = match routine {
                    Some(routine) => self.enqueue(
                        profile,
                        routine.action,
                        routine.allow_delete,
                        Some(routine.max_total_delete),
                    ),
                    None => refusal("routine_unknown", "no enabled, valid routine has that name"),
                };
                let _ = reply.send(answer);
            }
            Request::Cancel { id } => {
                let _ = reply.send(self.cancel(id));
            }
            Request::Mutate(mutation) => self.mutate(mutation, reply),
            Request::Wait { id, within } => {
                if let Some((_, done)) = self.finished_runs.iter().find(|(run, _)| *run == id) {
                    let _ = reply.send(done.clone());
                } else if self.active.as_ref().is_some_and(|a| a.request.id == id)
                    || self.queue.iter().any(|r| r.id == id)
                {
                    self.waiters.push((id, Instant::now() + within, reply));
                } else {
                    let _ = reply.send(refusal(
                        "run_unknown",
                        "no queued, running or recently finished run has that id",
                    ));
                }
            }
        }
    }

    fn state_word(&self) -> &'static str {
        if self.shutdown { "stopping" } else { "running" }
    }

    fn enqueue(
        &mut self,
        scope: String,
        action: Action,
        allow_delete: bool,
        max_total_delete: Option<u64>,
    ) -> Value {
        if self.shutdown {
            return refusal("stopping", "the service is stopping and takes no new work");
        }
        if scope != "all"
            && !(valid_name(&scope)
                && self
                    .paths
                    .profiles_dir
                    .join(format!("{scope}.toml"))
                    .is_file())
        {
            return refusal("scope_not_found", "no profile has that name");
        }
        if let Err(cause) = super::state::admission(&self.paths.run_dir) {
            let mut answer = refusal("admission_closed", &cause);
            answer["exit"] = json!(75);
            return answer;
        }
        // Run now is how an operator lifts a lasting block (and if the run is
        // killed again, it records red and blocks again).
        self.clear_blocks(&scope, "run_now");
        let duplicate = self.queue.iter().find(|r| {
            r.origin == Origin::Requested
                && r.scope == scope
                && r.action == action
                && r.allow_delete == allow_delete
        });
        if let Some(existing) = duplicate {
            return json!({"ok": true, "id": existing.id, "queued": true, "duplicate": true});
        }
        let id = self.take_id();
        self.queue.push_back(RunRequest {
            id,
            origin: Origin::Requested,
            action,
            scope,
            allow_delete,
            max_total_delete: max_total_delete.or(Some(self.schedule.max_total_delete)),
            scopes: Vec::new(),
        });
        self.turn_now = true;
        json!({
            "ok": true, "id": id,
            "position": self.queue.len() + usize::from(self.active.is_some()),
        })
    }

    fn cancel(&mut self, id: Option<u64>) -> Value {
        if let Some(active) = self.active.as_mut()
            && id.is_none_or(|id| id == active.request.id)
        {
            let run = active.request.id;
            if active.stop.is_none() {
                active.stop = Some(StopCause::Cancel);
                if let Some(control) = &active.control {
                    control.stop(StopCause::Cancel);
                }
            }
            let scope = active.request.scope.clone();
            self.log(
                Level::Info,
                "scheduler",
                "run_cancel_requested",
                format!("id={run} scope={scope}"),
            );
            return json!({"ok": true, "id": run, "state": "stopping"});
        }
        if let Some(id) = id
            && let Some(index) = self.queue.iter().position(|r| r.id == id)
        {
            if let Some(request) = self.queue.remove(index) {
                self.activity(
                    "run.cancelled",
                    &request.scope,
                    "cancelled",
                    "sync",
                    Level::Info,
                    "Package action cancelled before it started".into(),
                );
                if let Origin::Routine {
                    name,
                    dirty: Some(dirty),
                    ..
                } = request.origin
                    && let Some(entry) = self.routines.get_mut(&name)
                {
                    entry.dirty.merge(dirty);
                }
            }
            return json!({"ok": true, "id": id, "state": "removed"});
        }
        refusal("nothing_running", "no run or queued request has that id")
    }

    fn mutate(&mut self, mutation: Mutation, reply: Sender<Value>) {
        if self.shutdown {
            let _ = reply.send(refusal(
                "stopping",
                "the service is stopping and takes no new work",
            ));
            return;
        }
        if mutation.conflicts_with_a_run()
            && let (Some(active), Some(profile)) = (&self.active, &mutation.profile)
            && active.profiles.iter().any(|p| p == profile)
        {
            let mut answer = refusal(
                "profile_running",
                &format!(
                    "profile {profile} is being synced; {} is refused until the run ends",
                    mutation.op
                ),
            );
            answer["exit"] = json!(75);
            self.log(
                Level::Info,
                "controller",
                "mutation_refused",
                format!(
                    "op={} profile={profile} reason=profile_running",
                    mutation.op
                ),
            );
            let _ = reply.send(answer);
            return;
        }
        let id = self.take_id();
        let runner = Arc::clone(&self.mutations);
        let tx = self.tx.clone();
        let deadline = self.settings.mutation_deadline;
        let worker = mutation.clone();
        let spawned = thread::Builder::new()
            .name("sdsyncd-mutation".into())
            .spawn(move || {
                let outcome = runner.run(&worker, deadline);
                let _ = tx.send(Msg::MutationDone(id, outcome));
            });
        match spawned {
            Ok(_) => {
                self.in_flight.insert(
                    id,
                    InFlightMutation {
                        mutation,
                        started: Instant::now(),
                        reply,
                    },
                );
            }
            Err(error) => {
                let _ = reply.send(refusal(
                    "mutation_unavailable",
                    &format!("the mutation worker could not start: {error}"),
                ));
            }
        }
    }

    fn mutation_done(&mut self, id: u64, outcome: MutationOutcome) {
        let Some(done) = self.in_flight.remove(&id) else {
            return;
        };
        let elapsed = done.started.elapsed();
        self.log(
            if outcome.exit == 0 {
                Level::Info
            } else {
                Level::Warn
            },
            "controller",
            "mutation_finished",
            format!(
                "op={} exit={} elapsed_ms={}{}",
                done.mutation.op,
                outcome.exit,
                elapsed.as_millis(),
                if outcome.detail.is_empty() {
                    String::new()
                } else {
                    format!(" detail={}", sanitize_detail(&outcome.detail, 160))
                }
            ),
        );
        let _ = done.reply.send(json!({
            "ok": outcome.exit == 0, "exit": outcome.exit, "detail": outcome.detail,
            "elapsed_ms": elapsed.as_millis() as u64,
        }));
        // A save applies to the next run: read it now.
        self.reload("mutation");
        self.turn_now = true;
    }

    fn status(&self) -> Value {
        let now = (self.wall)().unwrap_or(0);
        let active = self.active.as_ref().map(|a| {
            json!({
                "id": a.request.id, "scope": a.request.scope, "action": a.request.action.as_str(),
                "origin": origin_word(&a.request.origin), "pid": a.pid,
                "started_epoch": a.started_epoch, "running_seconds": a.started.elapsed().as_secs(),
                "subscope": scope_note(&a.request.scopes).trim_start_matches(" subscope="), "stopping": a.stop.map(|c| format!("{c:?}").to_lowercase()),
                "stall": a.stall, "heartbeat_source": a.heartbeat_source,
            })
        });
        let queue: Vec<Value> = self
            .queue
            .iter()
            .map(|r| json!({"id": r.id, "scope": r.scope, "action": r.action.as_str(), "origin": origin_word(&r.origin)}))
            .collect();
        let routines: Vec<Value> = self
            .routines
            .iter()
            .map(|(name, e)| {
                let state = e.state.as_ref().ok();
                json!({
                    "profile": name,
                    "valid": e.routine.is_ok() && e.facts.is_ok() && e.state.is_ok(),
                    "skip": e.routine.as_ref().err().or(e.facts.as_ref().err()).map(|f| f.as_str()),
                    "enabled": matches!(e.routine, Ok(Some(_))),
                    "state": state.map(|s| s.state.as_str()),
                    "backend": state.map(|s| s.backend.as_str()),
                    "backend_reason": state.map(|s| s.backend_reason.as_str()),
                    "backend_detail": e.backend_detail,
                    "next_run_epoch": state.map(|s| s.next_run),
                    "watching_via": state.map(|s| s.watching_via.as_str()),
                    "observe": state.map(|s| s.observe.as_str()),
                    "observe_cause": state.map(|s| s.observe_cause.as_str()),
                    "observe_since_epoch": state.map(|s| s.observe_since),
                    "last_trigger_epoch": state.map(|s| s.last_trigger),
                    "last_run_epoch": state.map(|s| s.last_run),
                    "pending_change": !e.dirty.is_empty(),
                    "ignored_delete_events": e.ignored_deletes,
                    "converged_dirs": e.convergence.manifest.len(),
                    "skipped_runs": e.convergence.skipped_runs,
                    "last_skip_epoch": e.convergence.last_skip_epoch,
                    "last_skip_reason": (e.convergence.skipped_runs > 0).then_some(SKIP_UNCHANGED),
                    "mode": e.routine.as_ref().ok().and_then(|r| r.as_ref()).map(|r| r.mode.as_str()),
                })
            })
            .collect();
        // `index:` per profile: what the last run's verified-pair index did, or
        // `busy` while a run holds it (a status read never waits on it).
        let busy: Vec<String> = self
            .active
            .as_ref()
            .map(|a| a.profiles.clone())
            .unwrap_or_default();
        // N-D8: an unreadable profiles.d is not an empty one. `index` is then
        // empty and `index_unavailable` says why.
        let (names, index_unavailable) = match profile_names_in(&self.paths.profiles_dir) {
            Ok(names) => (names, Value::Null),
            Err(cause) => (
                Vec::new(),
                json!({"path": self.paths.profiles_dir.display().to_string(), "cause": cause}),
            ),
        };
        let index: serde_json::Map<String, Value> = names
            .into_iter()
            .map(|name| {
                let value = if busy.contains(&name) {
                    json!({"state": "busy"})
                } else {
                    let path = self.paths.profile_state_dir.join(format!("{name}.state"));
                    match fs::read(&path) {
                        Ok(bytes) => super::state::index_status_value(&bytes),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => Value::Null,
                        Err(error) => {
                            json!({"error": format!("{}: {error}", path.display())})
                        }
                    }
                };
                (name, value)
            })
            .collect();
        let mutations: Vec<Value> = self
            .in_flight
            .values()
            .map(|m| json!({"op": m.mutation.op, "profile": m.mutation.profile, "running_ms": m.started.elapsed().as_millis() as u64}))
            .collect();
        json!({
            "ok": true,
            "schema": "sdsyncd.status.v1",
            "state": self.state_word(),
            "pid": self.pid,
            "uptime_seconds": self.started.elapsed().as_secs(),
            "now_epoch": now,
            "active": active,
            "queue": queue,
            "schedule": {"enabled": self.schedule.enabled, "next_run_epoch": self.schedule_deadline},
            // Profiles a run is using now: a status read reports `index: "busy"`
            // for these rather than waiting on the pair index (perf design §2.7).
            "busy_profiles": self.active.as_ref().map(|a| a.profiles.clone()).unwrap_or_default(),
            "routines": routines,
            "index": index,
            "index_unavailable": index_unavailable,
            // Documents that cannot be read now, each with its cause (S2-2).
            "config_unreadable": self
                .unreadable
                .iter()
                .map(|(path, entry)| json!({"path": path.display().to_string(), "cause": entry.cause}))
                .collect::<Vec<Value>>(),
            "lasting": self
                .blocked
                .iter()
                .map(|(name, blocked)| {
                    let value = match blocked {
                        Blocked::Lasting(lasting) => json!({
                            "reason": lasting.reason, "detail": lasting.detail,
                            "since_epoch": lasting.since,
                            "clears_on": "run_now_or_settings_change",
                        }),
                        Blocked::Unreadable(cause) => json!({
                            "reason": "lasting_state_unreadable", "error": cause,
                            "clears_on": "run_now",
                        }),
                    };
                    (name.clone(), value)
                })
                .collect::<serde_json::Map<String, Value>>(),
            "mutations": mutations,
            "held_outcome": self.held.as_ref().map(|(name, _)| name.clone()),
            "events": self.events.iter().rev().take(32).cloned().collect::<Vec<_>>(),
        })
    }

    // ------------------------------------------------------------ shutdown

    fn begin_shutdown(&mut self, why: &str) {
        if self.shutdown {
            return;
        }
        self.shutdown = true;
        let budget = self.settings.timings.cancel_grace
            + self.settings.timings.kill_wait
            + Duration::from_secs(5);
        self.shutdown_deadline = Some(Instant::now() + budget);
        self.log(
            Level::Info,
            "controller",
            "service_stopping",
            format!(
                "trigger={why} queued={} active={}",
                self.queue.len(),
                self.active.is_some()
            ),
        );
        // Queued work is dropped; a dispatched realtime change goes back.
        for request in std::mem::take(&mut self.queue) {
            if request.origin == Origin::Requested {
                self.activity(
                    "run.cancelled",
                    &request.scope,
                    "cancelled",
                    "sync",
                    Level::Info,
                    "Package action cancelled before it started: the service stopped".into(),
                );
            }
            if let Origin::Routine {
                name,
                dirty: Some(dirty),
                ..
            } = request.origin
                && let Some(entry) = self.routines.get_mut(&name)
            {
                entry.dirty.merge(dirty);
            }
        }
        if let Some(active) = self.active.as_mut() {
            if active.stop.is_none() {
                active.stop = Some(StopCause::Shutdown);
            }
            if let Some(control) = &active.control {
                control.stop(StopCause::Shutdown);
            }
        }
        if let Some(changes) = self.changes.as_mut() {
            for (name, entry) in &mut self.routines {
                if entry.armed.take().is_some() {
                    changes.disarm(name);
                }
            }
        }
    }

    /// The session cache's notes, into the controller log.
    fn log_session_notes(&mut self) {
        for note in self.sessions.notes() {
            self.log(note.level, "controller", note.event, note.detail);
        }
    }

    /// True once everything has stopped and been recorded.
    fn shutdown_complete(&mut self) -> bool {
        let overdue = self.shutdown_deadline.is_some_and(|d| Instant::now() >= d);
        if self.active.is_some() && !overdue {
            return false;
        }
        // No run is left to borrow a session: end every one kept.
        self.sessions.close();
        self.log_session_notes();
        if let Some(active) = self.active.take() {
            // The supervisor did not report within its own bound: record the run
            // as the cancellation it was, naming that it was abandoned.
            let scope = active.request.scope.clone();
            self.log(
                Level::Error,
                "controller",
                "run_unkillable",
                format!(
                    "id={} scope={scope} cause=no outcome within the stop budget",
                    active.request.id
                ),
            );
            let mut record = RunRecord::running(
                &scope,
                static_operation(active.request.action),
                active.started_epoch,
            );
            record.status = RunStatus::Failed;
            record.finished = (self.wall)().unwrap_or(active.started_epoch);
            record.exit = 137;
            record.reason = "cancelled".into();
            record.detail = "run_unkillable: the core did not exit within the stop budget".into();
            record.outcome = Some(RunOutcome::Cancelled);
            let path = self.paths.state_dir.join("run.state");
            let previous = self.read_or_default(&path, KEPT_RUN_STATE);
            let _ = self.write_state(&path, render_run_state(&record, previous.as_deref()));
        }
        self.write_controller_state(false);
        self.activity(
            "service.stopped",
            "none",
            "succeeded",
            "controller",
            Level::Info,
            "The sync service stopped".into(),
        );
        self.log(
            Level::Info,
            "controller",
            "service_stopped",
            format!("pid={}", self.pid),
        );
        for waiter in std::mem::take(&mut self.stop_waiters) {
            let _ = waiter.send(json!({"ok": true, "state": "stopped"}));
        }
        for (_, mutation) in std::mem::take(&mut self.in_flight) {
            let _ = mutation.reply.send(refusal(
                "outcome_unknown",
                "the service stopped while this change ran; check the result before retrying",
            ));
        }
        true
    }
}

// ---------------------------------------------------------------- helpers

pub(crate) fn signal_kind(signal: i32) -> Option<SignalKind> {
    // POSIX numbers, fixed on every Linux architecture the package ships for.
    match signal {
        15 | 2 => Some(SignalKind::Stop),
        1 => Some(SignalKind::Reload),
        10 | 12 => Some(SignalKind::Wake),
        _ => None,
    }
}

/// The performance level's nice value for the core (`load_performance_policy_runtime`):
/// full 0, balanced 10, gentle 19; unknown, malformed or absent is balanced.
pub(crate) fn performance_nice(bytes: Option<&[u8]>) -> i32 {
    let doc = bytes.map_or_else(routines::KvDocument::empty, |b| {
        routines::KvDocument::parse(b, 256)
    });
    match doc.get("level") {
        Some("full") => 0,
        Some("gentle") => 19,
        _ => 10,
    }
}

fn refusal(code: &str, detail: &str) -> Value {
    json!({"ok": false, "code": code, "detail": detail})
}

fn origin_word(origin: &Origin) -> &'static str {
    match origin {
        Origin::Routine { .. } => "routine",
        Origin::Aggregate => "schedule",
        Origin::Requested => "request",
    }
}

fn static_operation(action: Action) -> &'static str {
    action.as_str()
}

/// Runs refused `audit_unavailable` in a row, service-wide: the audit is the
/// package's, not a profile's, so every routine's retry backs off on it.
#[derive(Clone, Debug)]
struct AuditRefusals {
    count: u32,
    /// When the first refusal of the episode finished (epoch seconds).
    since: u64,
    /// The last refusal's cause.
    cause: String,
}

/// The longest wait between automatic retries of a run refused
/// `audit_unavailable`: a fix (or a restart) is picked up within it, and a
/// lasting outage costs 48 refused runs a day instead of 2,880.
const AUDIT_REFUSAL_RETRY_MAX_SECONDS: u64 = 1800;

impl AuditRefusals {
    /// 30 s, doubled with each refusal of the episode, at most 30 min.
    fn retry_seconds(&self) -> u64 {
        routines::RETRY_FLOOR_SECONDS
            .saturating_mul(1 << self.count.saturating_sub(1).min(16))
            .min(AUDIT_REFUSAL_RETRY_MAX_SECONDS)
    }

    fn degraded(&self) -> ControllerDegraded {
        ControllerDegraded {
            reason: "audit_unavailable",
            since: self.since,
            cause: sanitize_detail(
                &format!(
                    "{} runs refused: {}; automatic runs retry within {} s",
                    self.count,
                    self.cause,
                    self.retry_seconds()
                ),
                DEGRADED_CAUSE_MAX,
            ),
        }
    }
}

fn push_degraded(sinks: &mut Vec<&'static str>, sink: &'static str) {
    if !sinks.contains(&sink) {
        sinks.push(sink);
    }
}

/// ` subscope=a,b/c:shallow` for a run's log line, empty for the whole tree.
fn scope_note(scopes: &[ScopeElem]) -> String {
    if scopes.is_empty() {
        return String::new();
    }
    format!(
        " subscope={}",
        scopes
            .iter()
            .map(ScopeElem::label)
            .collect::<Vec<_>>()
            .join(",")
    )
}

/// The reason a skipped dispatch gives.
const SKIP_UNCHANGED: &str = "unchanged_since_converged";

/// A sync run that left nothing undone: it exited 0 on its own, succeeded, and
/// its result record counts no deferral, skip, incomplete listing or unchecked
/// link folder. A count the record does not carry is not zero.
fn run_converged(report: &RunReport, verdict: &RunVerdict) -> bool {
    report.exit == 0
        && matches!(report.ending, super::executor::Ending::Exited)
        && !verdict.cancelled
        && verdict.outcome == RunOutcome::Succeeded
        && !report.records.is_empty()
        && report.records.iter().all(|record| {
            record.deferred == Some(0)
                && record.skipped == Some(0)
                && record.facts.incomplete_listings == Some(0)
                && record.facts.link_guard_unchecked == Some(0)
                // A run that left a deposit for the next run's recovery has not converged. A
                // record without a deposit member wrote nothing, so left nothing.
                && record
                    .facts
                    .deposit
                    .as_ref()
                    .is_none_or(|deposit| deposit.unsettled == 0 && deposit.warnings == 0)
        })
}

fn sum_counts(report: &RunReport) -> (Option<u64>, Option<u64>) {
    if report.records.is_empty() {
        return (None, None);
    }
    let sum = |f: &dyn Fn(&super::executor::JobRecord) -> Option<u64>| {
        report
            .records
            .iter()
            .map(f)
            .try_fold(0u64, |acc, v| v.map(|v| acc + v))
    };
    (sum(&|r| r.deferred), sum(&|r| r.skipped))
}

/// `base.(keep-1)` -> `base.keep`, …, `base` -> `base.1`.
fn rotate_generations(base: &Path, keep: usize) -> io::Result<()> {
    let generation = |n: usize| PathBuf::from(format!("{}.{n}", base.display()));
    for n in (1..keep).rev() {
        if generation(n).exists() {
            fs::rename(generation(n), generation(n + 1))?;
        }
    }
    match fs::rename(base, generation(1)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// A small package document (config or state), or `None` when absent or unreadable.
/// `mkdir -p` with mode 0700 for a directory the daemon owns.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

/// The largest configuration or state document read.
const MAX_DOCUMENT_BYTES: u64 = 1024 * 1024;

/// A configuration or state document: `Ok(None)` only when it is absent;
/// every other way it cannot be read is `Err(cause)`, and one past its size
/// bound is refused whole rather than read cut short (S2-2).
fn read_document(path: &Path) -> Result<Option<Vec<u8>>, String> {
    use std::io::Read;
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_DOCUMENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err(format!("larger than {MAX_DOCUMENT_BYTES} bytes"));
    }
    Ok(Some(bytes))
}

/// File names `<name><suffix>` in `dir`, sorted, names validated. An absent
/// directory has none; one that cannot be read is `Err`, never empty.
fn names_in(dir: &Path, suffix: &str) -> Result<Vec<String>, String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(stem) = name.strip_suffix(suffix).filter(|n| valid_name(n)) {
            names.push(stem.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

/// Routine names from `routines.d/*.conf`.
fn conf_names(dir: &Path) -> Result<Vec<String>, String> {
    names_in(dir, ".conf")
}

/// Profile names from `profiles.d/*.toml`.
fn profile_names_in(dir: &Path) -> Result<Vec<String>, String> {
    names_in(dir, ".toml")
}

/// Spawn the control thread and return its sender.
/// The routine a change event concerns (`""` for an all-routine overflow).
fn change_routine(event: &ChangeEvent) -> &str {
    match event {
        ChangeEvent::Changed { routine, .. }
        | ChangeEvent::Deleted { routine, .. }
        | ChangeEvent::Backend { routine, .. }
        | ChangeEvent::Source { routine, .. }
        | ChangeEvent::Notice { routine, .. } => routine,
        ChangeEvent::Overflow { routine } => routine.as_deref().unwrap_or(""),
    }
}

/// A file's length and modification time (nanoseconds since the epoch), or
/// `None` when it cannot be read: an unreadable fragment still arms, and the
/// watcher names the failure when it reads the exclude rules.
fn file_stamp(path: &Path) -> Option<(u64, u128)> {
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((metadata.len(), modified))
}

pub(crate) fn spawn(parts: Parts) -> io::Result<(Sender<Msg>, thread::JoinHandle<()>)> {
    let (tx, rx) = mpsc::channel();
    let control = Control::new(parts, tx.clone())?;
    let handle = thread::Builder::new()
        .name("sdsyncd-control".into())
        .spawn(move || control.run(rx))?;
    Ok((tx, handle))
}

/// Ask the control thread and wait at most `deadline` (design §2.5: a named
/// `daemon_busy` rather than a hang; it should never fire).
pub(crate) fn ask(tx: &Sender<Msg>, request: Request, deadline: Duration) -> Value {
    let (reply, answer) = mpsc::channel();
    if tx.send(Msg::Ctl(request, reply)).is_err() {
        return refusal("daemon_stopped", "the control thread is gone");
    }
    match answer.recv_timeout(deadline) {
        Ok(value) => value,
        Err(RecvTimeoutError::Timeout) => refusal(
            "daemon_busy",
            &format!("no answer within {} ms", deadline.as_millis()),
        ),
        Err(RecvTimeoutError::Disconnected) => refusal(
            "daemon_stopped",
            "the control thread stopped before answering",
        ),
    }
}

#[cfg(test)]
#[path = "control_tests.rs"]
mod tests;
