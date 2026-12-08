use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use reqwest::blocking::{Client as HttpClient, Response};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{COOKIE, HeaderMap, HeaderValue, LOCATION, SET_COOKIE};
use reqwest::multipart::{Form as AsyncForm, Part as AsyncPart};
use reqwest::redirect::Policy;
use reqwest::{Certificate, Client as AsyncHttpClient, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use zeroize::Zeroizing;

use crate::cancel::CancellationToken;
use crate::integrity::{ContentHasher, ContentMd5};
use crate::local::{EntryKind, IgnoreRules, LocalEntry};
// Only the closed, secret-free value types are imported. Log levels, event codes, and the logger
// itself deliberately stay out of the transport layer: this module reports what happened on the
// wire, and the binary decides what that is worth logging.
use crate::observability::{
    ApiCallDetail, BoundedText, CdnMarker, CertificateVerification, ConnectionDetail, CookieFact,
    CookieFacts, CookiePersistence, CookieSameSite, DecodeFault, DecodeFaultKind,
    IntermediaryFacts, JsonKind, LoginFormat, RequestOutcome, RequestTransport, SessionShape,
    SessionTransport, ShortToken, UrlScheme,
};
use crate::path::{RemoteRoot, is_dsm_managed, parent_and_name};
use crate::plan::{Scope, ScopeDepth};
use crate::{Error, Result};

mod session_handover;
pub use session_handover::{
    HANDBACK_SCHEMA, HANDOVER_SCHEMA, LENT_NOTHING, MAX_HANDOVER_BYTES, SessionHandover,
};

const DISCOVERY_APIS: &[&str] = &[
    "SYNO.API.Auth",
    "SYNO.FileStation.Info",
    "SYNO.FileStation.List",
    "SYNO.FileStation.CreateFolder",
    "SYNO.FileStation.Upload",
    "SYNO.FileStation.Delete",
    "SYNO.FileStation.MD5",
    "SYNO.FileStation.Download",
    "SYNO.FileStation.CopyMove",
    "SYNO.FileStation.CheckPermission",
    "SYNO.FileStation.Rename",
];
const LIST_PAGE_SIZE: usize = 500;
const MAX_JSON_RESPONSE: u64 = 32 * 1024 * 1024;
const MAX_CONTROL_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
/// Longest a rate-limited reader sleeps before it looks at the cancellation token again.
const RATE_LIMIT_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// First and maximum gaps between checks on a server-side MD5 task.
///
/// Content mode issues one of these per file in the comparison set, so the first gap is what a
/// small file's digest costs beyond its two round trips: a flat interval would be paid in full by
/// every file whose task is not finished the moment it is first asked about. The ramp keeps a
/// large file, whose digest legitimately takes seconds, from being polled thousands of times on
/// the way there. The ceiling is the interval this loop used to use throughout.
///
/// [`REMOTE_MD5_CONCURRENCY`] tasks now run at once, which shortens the wall clock but not this:
/// a poll interval that is too coarse is paid per file however many files are in flight.
const REMOTE_MD5_FIRST_POLL_INTERVAL: Duration = Duration::from_millis(5);
const REMOTE_MD5_MAX_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// First and maximum gaps between checks on a server-side copy task.
///
/// A copy that finishes at once is seen after the first short gap; a long one is not polled ten
/// times a second for up to the whole operation timeout, as it was at a flat 100 ms (ADV3-P-10).
const COPY_FIRST_POLL_INTERVAL: Duration = Duration::from_millis(50);
const COPY_MAX_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// How many server-side MD5 tasks this client keeps in flight at once.
///
/// The ramp above makes each task cheap; it cannot make a task's *round trips* cheap. Issuing them
/// strictly one at a time costs a start and at least one status poll serially per file, so a
/// two-hundred-file comparison set is four hundred sequential round trips — the dominant term over
/// a LAN and almost the whole cost over anything slower. Four at a time collapses that term.
///
/// Four and not more because the work itself is not the client's: File Station computes the digest
/// by reading its own copy, and the smallest supported unit is a two-core armv7, so a wider lane
/// queues on that unit's CPU and its disk rather than finishing sooner — and turning a bounded
/// amount of work into an unbounded amount of load on the NAS this package exists to be gentle to
/// is the failure worth avoiding here. It is a constant rather than a setting so that nothing a
/// caller sends can widen it.
const REMOTE_MD5_CONCURRENCY: usize = 4;
/// The most MD5 tasks the adaptive lanes ever keep in flight.
///
/// The lanes start at [`REMOTE_MD5_CONCURRENCY`] and widen by two, up to this, only while the tasks
/// finish at their first poll: each digest is then a round trip rather than a read, so a wider
/// lane buys wall clock and costs the NAS next to nothing. Any task that needs more than two polls,
/// any failed digest and any retried request narrows them again, and a large file never widens
/// them. A constant, like the base, so nothing a caller sends can raise it.
const REMOTE_MD5_MAX_CONCURRENCY: usize = 8;
/// Finished digests a batch must contribute before the lanes may widen on its evidence.
const REMOTE_MD5_ADAPT_SAMPLE: usize = 16;
/// Paths materialised per batch, which is what the concurrency costs in memory.
///
/// The selection is the whole comparison set in the steady state, so materialising all of it would
/// hold every path a second time — against the 32 MiB ceiling `tests/scan_memory.rs` pins, with the
/// two inventories already occupying 27 MiB of it. A batch holds this many and no more. Eight per
/// worker is deep enough that one large file cannot leave the other workers idle waiting for its
/// batch to drain.
const REMOTE_MD5_BATCH: usize = REMOTE_MD5_CONCURRENCY * 8;
/// A single shared I/O runtime keeps synchronous SDK calls safe even when their caller is already
/// running on Tokio. Download futures never run on or block the caller's executor.
const DOWNLOAD_RUNTIME_THREADS: usize = 1;
/// Rate-limit tokens are held scaled by this factor so refill stays exact integer arithmetic.
const NANOS_PER_SECOND: u128 = 1_000_000_000;
const WRITE_PROBE_PAYLOAD: &[u8] = b"synology-drive-sync disposable write probe v1\n";
const WRITE_PROBE_FILE_NAME: &str = "probe.bin";
const WRITE_PROBE_COPY_DIRECTORY: &str = "copy";
const DIAGNOSTIC_INVENTORY_SAMPLE_LIMIT: usize = 5;
const DIAGNOSTIC_INVENTORY_REQUEST_LIMIT: usize = DIAGNOSTIC_INVENTORY_SAMPLE_LIMIT + 1;
const DIAGNOSTIC_INVENTORY_TIMEOUT: Duration = Duration::from_secs(5);
const SESSION_CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(5);
const DIAGNOSTIC_RELATIVE_PATH_MAX_CHARS: usize = 512;
const DIAGNOSTIC_NAME_MAX_CHARS: usize = 255;
const DISCOVERY_FAILURE_OPERATION: &str = "File Station API discovery";
/// How a failed discovery's message begins, whatever route it names after it.
pub const DISCOVERY_FAILED_PREFIX: &str = "File Station API discovery failed";
const X_SYNO_TOKEN_HEADER: &str = "x-syno-token";
const MAX_SESSION_HEADER_BYTES: usize = 4 * 1024;
static WRITE_PROBE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Whether this client keeps a cookie jar and replays what a server sets.
///
/// It does not: no `reqwest` client built here enables `cookie_store`, so every `Set-Cookie` DSM
/// or an intermediary sends is observed and then discarded. The only cookie that ever goes back
/// out is the `id=<sid>` header synthesised from the login response. A diagnostic that reports on
/// cookie permanence has to state that, and reading the fact from here rather than asserting it
/// in prose means the report follows the code if a jar is ever enabled.
pub const CLIENT_MAINTAINS_COOKIE_JAR: bool = false;

/// Cookie names DSM itself is known to set. Anything else came from something in between.
///
/// `id` is the session identifier, `smid` its shared-folder sibling, `stay_login` the persistent
/// login opt-in, and `did`/`device_id` the trusted-device marker set after a 2FA login.
const DSM_COOKIE_NAMES: &[&str] = &[
    "id",
    "smid",
    "stay_login",
    "did",
    "device_id",
    "sharing_sid",
];

/// Whether a cookie name is one DSM sets itself, rather than one an intermediary added.
pub(crate) fn is_dsm_cookie_name(name: &str) -> bool {
    DSM_COOKIE_NAMES
        .iter()
        .any(|known| known.eq_ignore_ascii_case(name))
}

/// Return whether a failed client connection still received an HTTP/DSM response from at least
/// one discovery route. Doctor uses this evidence to keep transport negotiation distinct from an
/// invalid or unavailable API-discovery response.
pub fn is_discovery_response_failure(error: &Error) -> bool {
    matches!(
        error,
        Error::InvalidResponse { operation, .. } if operation == DISCOVERY_FAILURE_OPERATION
    )
}

#[derive(Clone, Debug)]
pub struct ClientOptions {
    pub base_url: String,
    pub allow_http: bool,
    pub accept_invalid_certs: bool,
    pub ca_certificate: Option<PathBuf>,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub retries: u32,
}

#[derive(Clone)]
struct Session {
    sid: Zeroizing<String>,
    syno_token: Option<Zeroizing<String>>,
}

#[derive(Clone)]
struct SessionHeaders {
    cookie: HeaderValue,
    syno_token: Option<HeaderValue>,
}

#[derive(Clone, Debug, Deserialize)]
struct ApiSpec {
    path: String,
    #[serde(rename = "minVersion")]
    min_version: u32,
    #[serde(rename = "maxVersion")]
    max_version: u32,
    #[serde(default, rename = "requestFormat")]
    _request_format: Option<String>,
}

#[derive(Clone)]
pub struct ApiClient {
    http: HttpClient,
    download_http: AsyncHttpClient,
    /// Carries uploads. Asynchronous so each attempt can be watched for a stall, which a blocking
    /// body reader cannot see (it is simply not called while the socket is blocked), and without a
    /// read timeout, because DSM may take a while to answer once the last byte is in: that wait is
    /// bounded by [`UploadBounds::response`] instead.
    upload_http: AsyncHttpClient,
    base: Url,
    apis: HashMap<String, ApiSpec>,
    /// The authenticated session, shared by this client and the clones taken after login.
    ///
    /// Shared so that a session refreshed by one upload worker is the session every worker sends
    /// next. A login *replaces* the slot rather than writing through it, so a clone that logs in on
    /// its own (the Doctor's second, tokenless session) still holds a session of its own and never
    /// disturbs the one it was cloned from. Only [`Self::refresh_session`] writes through.
    session: Arc<RwLock<Option<Session>>>,
    /// How to establish a replacement session when DSM reports the current one expired.
    ///
    /// Installed by a caller that can obtain the credentials again; absent everywhere else, which
    /// leaves the session codes exactly as fatal as they always were.
    reauthenticator: Option<Reauthenticator>,
    /// Serialises re-authentication and counts it, shared by every clone.
    reauthentication: Arc<Mutex<ReauthenticationLedger>>,
    retries: u32,
    control_timeout: Duration,
    /// Optional absolute budget shared by every control request made through
    /// this client. Interactive callers use this so discovery fallbacks,
    /// authentication challenges, and logout cannot each restart the clock.
    control_deadline: Option<Instant>,
    upload_timeout: Duration,
    operation_timeout: Duration,
    upload_rate_limit: Option<Arc<Mutex<TokenBucket>>>,
    /// The process cancellation token, shared by this client and every clone of it.
    ///
    /// Per-operation methods keep their explicit `&CancellationToken` parameter; this field
    /// exists only for the waits the client performs on a caller's behalf deep inside
    /// `send_form_with_retry`, where no per-operation token is in scope. Without it a control
    /// request could stay parked in a backoff sleep for seconds after Ctrl-C.
    cancellation: CancellationToken,
    /// Optional transport instrumentation, shared by this client and every clone of it.
    observer: Option<RequestObserver>,
    /// Latched once DSM reports a modification time for an uploaded file that is not the one the
    /// upload sent, shared by this client and every clone of it.
    ///
    /// Shared deliberately: each upload worker holds a by-value clone of this client, so a
    /// per-client flag would report the fact only for whichever worker happened to notice it.
    /// The consequence is a property of the run, not of one transfer, and belongs to the run.
    ///
    /// Counted rather than latched so the run can say how many of its uploads it concerns.
    remote_mtime_unhonoured: Arc<AtomicUsize>,
    /// Server-side MD5 tasks in flight across this client and every clone of it.
    ///
    /// The comparison batch always kept [`REMOTE_MD5_CONCURRENCY`] tasks, but upload verification
    /// runs one per upload worker, and `--jobs` allows sixteen. Shared, so the NAS sees the same
    /// bound whichever path asks.
    md5_tasks: Arc<TaskGate>,
    /// What this client recovered from on the caller's behalf, shared by every clone, so a run can
    /// report every retry, re-login and abandoned server task rather than absorb them silently.
    counters: Arc<ClientCounters>,
    /// The forward proxy the environment routes this client's requests through, if any.
    forward_proxy: Option<ForwardProxy>,
    /// Request-floor shortcuts and their counts, shared by every clone of this client.
    floor: Arc<RequestFloor>,
}

/// How recent a successful control request must be for [`ApiClient::touch_session`] to skip its
/// own request: the session was just proven alive by a real one.
const SESSION_RECENT_ACTIVITY: Duration = Duration::from_secs(60);
/// How long the ancestors the writable check just read may be handed to the inventory that follows
/// it. The cache is also single-use; this bound only keeps a forgotten entry from outliving the
/// moment it described.
const PREFIX_CACHE_TTL: Duration = Duration::from_secs(10);
/// How many folders one wave of the remote walk lists at once.
///
/// The same bound as [`REMOTE_MD5_CONCURRENCY`], and for the same reason: the remote may be a
/// two-core armv7 with 1 GB of memory, where every request is a CGI process of its own. Four at a
/// time takes the walk of a wide tree from one request per folder in sequence to about a quarter
/// of that, and no further.
const LIST_LANES: usize = 4;

/// How long one DNS answer is reused. A run is seconds to minutes, so this only bounds a client
/// that lives for a long operation; the usual end of a pinned answer is a failed connect.
const DNS_PIN_TTL: Duration = Duration::from_secs(5 * 60);

/// One name resolution per host for all three connection pools of a client.
///
/// The control client, the download client and the upload client each look the NAS's name up on
/// their first connection, and a client built for a run opens all three. This resolver is shared by
/// them, so the first lookup answers the rest. It resolves with the system resolver exactly as the
/// default one does (`getaddrinfo`, on the blocking pool); only the repeat is saved.
///
/// The answer is not trusted past what it is: TLS still verifies the certificate against the
/// hostname the URL names, never against an address. A connect that fails ends the pin
/// ([`Self::forget`]), so the retry looks the name up afresh rather than dialling a dead address
/// again, and the end is counted.
#[derive(Debug, Default)]
struct PinnedResolver {
    answers: Mutex<HashMap<String, (Instant, Vec<SocketAddr>)>>,
    lookups: AtomicUsize,
    reused: AtomicUsize,
    forgotten: AtomicUsize,
}

impl PinnedResolver {
    fn pinned(&self, host: &str) -> Option<Vec<SocketAddr>> {
        let answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        let (resolved_at, addresses) = answers.get(host)?;
        (resolved_at.elapsed() < DNS_PIN_TTL).then(|| addresses.clone())
    }

    /// Drop every pinned answer, because a connection to one of them just failed. True when
    /// there was something to drop.
    fn forget(&self) -> bool {
        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        if answers.is_empty() {
            return false;
        }
        answers.clear();
        self.forgotten.fetch_add(1, Ordering::AcqRel);
        true
    }
}

/// The handle the three HTTP clients hold; `reqwest` takes the resolver by value.
struct SharedResolver(Arc<PinnedResolver>);

impl Resolve for SharedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        if let Some(addresses) = self.0.pinned(&host) {
            self.0.reused.fetch_add(1, Ordering::AcqRel);
            return Box::pin(async move { Ok(Box::new(addresses.into_iter()) as Addrs) });
        }
        let resolver = Arc::clone(&self.0);
        Box::pin(async move {
            let lookup = host.clone();
            let addresses = tokio::task::spawn_blocking(move || {
                (lookup.as_str(), 0_u16)
                    .to_socket_addrs()
                    .map(Iterator::collect::<Vec<_>>)
            })
            .await
            .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { Box::new(error) })??;
            resolver.lookups.fetch_add(1, Ordering::AcqRel);
            if !addresses.is_empty() {
                resolver
                    .answers
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(host, (Instant::now(), addresses.clone()));
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

/// The request-floor bookkeeping of a client, shared by every clone of it.
#[derive(Debug)]
struct RequestFloor {
    /// The resolver all three connection pools share.
    dns: Arc<PinnedResolver>,
    origin: Instant,
    /// Milliseconds since `origin`, plus one, of the last control request DSM answered
    /// successfully. Zero means none yet, which is never "recent".
    last_ok_ms: AtomicU64,
    /// Ancestors of the destination, as the writable check read them a moment ago.
    prefixes: Mutex<Option<CachedPrefixes>>,
    /// Latched when DSM answered a multi-path `getinfo` in a shape this client does not accept, so
    /// the serial calls that replaced it are not preceded by a doomed batch every time.
    batch_getinfo_unusable: AtomicBool,
    list_lanes: AtomicUsize,
    /// MD5 lanes in force now, between [`REMOTE_MD5_CONCURRENCY`] and
    /// [`REMOTE_MD5_MAX_CONCURRENCY`].
    md5_lanes: AtomicUsize,
    /// Digests finished since the lanes were last judged, how many of them at the first poll, and
    /// how many needed more than two.
    md5_window_done: AtomicUsize,
    md5_window_first_poll: AtomicUsize,
    md5_window_slow: AtomicUsize,
    /// The client's retry count when the lanes were last judged.
    md5_retries_seen: AtomicUsize,
    md5_lanes_widened: AtomicUsize,
    md5_lanes_narrowed: AtomicUsize,
    touches_skipped: AtomicUsize,
    getinfo_batches: AtomicUsize,
    getinfo_requests_saved: AtomicUsize,
    getinfo_batch_fallbacks: AtomicUsize,
    prefix_cache_hits: AtomicUsize,
    list_waves: AtomicUsize,
    list_parallel_folders: AtomicUsize,
}

/// The ancestors one `getinfo` read, held for the next inventory.
#[derive(Debug)]
struct CachedPrefixes {
    read_at: Instant,
    items: Vec<(String, RemoteItem)>,
}

impl RequestFloor {
    fn new() -> Self {
        Self {
            dns: Arc::new(PinnedResolver::default()),
            origin: Instant::now(),
            last_ok_ms: AtomicU64::new(0),
            prefixes: Mutex::new(None),
            batch_getinfo_unusable: AtomicBool::new(false),
            list_lanes: AtomicUsize::new(LIST_LANES),
            md5_lanes: AtomicUsize::new(REMOTE_MD5_CONCURRENCY),
            md5_window_done: AtomicUsize::new(0),
            md5_window_first_poll: AtomicUsize::new(0),
            md5_window_slow: AtomicUsize::new(0),
            md5_retries_seen: AtomicUsize::new(0),
            md5_lanes_widened: AtomicUsize::new(0),
            md5_lanes_narrowed: AtomicUsize::new(0),
            touches_skipped: AtomicUsize::new(0),
            getinfo_batches: AtomicUsize::new(0),
            getinfo_requests_saved: AtomicUsize::new(0),
            getinfo_batch_fallbacks: AtomicUsize::new(0),
            prefix_cache_hits: AtomicUsize::new(0),
            list_waves: AtomicUsize::new(0),
            list_parallel_folders: AtomicUsize::new(0),
        }
    }

    /// One digest finished after `polls` status requests.
    fn note_md5_finished(&self, polls: usize) {
        self.md5_window_done.fetch_add(1, Ordering::AcqRel);
        if polls <= 1 {
            self.md5_window_first_poll.fetch_add(1, Ordering::AcqRel);
        } else if polls > 2 {
            self.md5_window_slow.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn note_success(&self) {
        let elapsed = u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX - 1);
        self.last_ok_ms
            .store(elapsed.saturating_add(1), Ordering::Release);
    }

    fn recently_answered(&self, within: Duration) -> bool {
        match self.last_ok_ms.load(Ordering::Acquire) {
            0 => false,
            stamp => {
                let now = u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX);
                let age = now.saturating_sub(stamp - 1);
                u128::from(age) < within.as_millis()
            }
        }
    }
}

/// What the request-floor shortcuts did during a run, so each one is a counted fact rather than
/// an absence of requests. Every field is a plain count; none of it is DSM content.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct RequestFloorCounters {
    /// Session touches skipped because a real request had just proven the session alive.
    pub session_touches_skipped: usize,
    /// Multi-path `getinfo` requests sent.
    pub getinfo_batches: usize,
    /// Single-path `getinfo` requests those batches and the ancestor cache replaced.
    pub getinfo_requests_saved: usize,
    /// Times DSM's answer to a multi-path `getinfo` was not accepted and the serial calls ran
    /// instead. Latched after the first: the client does not try again.
    pub getinfo_batch_fallbacks: usize,
    /// Inventories that reused the ancestors the writable check had just read.
    pub ancestor_cache_hits: usize,
    /// Waves of the remote walk that listed more than one folder at once.
    pub list_waves_parallel: usize,
    /// Folders listed inside those waves.
    pub list_folders_parallel: usize,
    /// MD5 lanes in force at the end of the run. Four unless the digests were all small and quick.
    pub md5_lanes: usize,
    /// Times the MD5 lanes widened, and times they narrowed back.
    pub md5_lanes_widened: usize,
    pub md5_lanes_narrowed: usize,
    /// Name lookups this client made, connections that reused one a pool had already made, and
    /// times a failed connect ended the reuse so the next attempt looked the name up again.
    pub dns_lookups: usize,
    pub dns_reused: usize,
    pub dns_pins_dropped: usize,
}

#[derive(Debug, Default)]
struct ClientCounters {
    retries: AtomicUsize,
    reauthentications: AtomicUsize,
    reauthentication_failures: AtomicUsize,
    keepalive_failures: AtomicUsize,
    tasks_not_stopped: AtomicUsize,
}

/// What a client recovered from, or could not, during a run. Every one of these used to happen
/// without a trace in the result: each is also visible request by request through the
/// [`RequestObserver`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct TransportCounters {
    /// Requests sent again after a transient failure.
    pub retries: usize,
    /// Sessions DSM expired that were replaced by a new login.
    pub reauthentications: usize,
    /// Attempts to replace an expired session that failed; the request then failed with DSM's
    /// session error.
    pub reauthentication_failures: usize,
    /// Keepalive touches that failed. The next real request recovers or reports its own error.
    pub keepalive_failures: usize,
    /// Server-side MD5 or copy tasks this client abandoned and could not confirm stopped. Each one
    /// finishes on the NAS on its own; nothing is written by an MD5 task, and an abandoned copy's
    /// destination is checked by the next run's plan.
    pub server_tasks_not_stopped: usize,
}

/// A counting gate: at most `capacity` holders at once, and a wait that cancellation ends.
#[derive(Debug)]
struct TaskGate {
    in_use: Mutex<usize>,
    released: std::sync::Condvar,
    capacity: AtomicUsize,
}

impl TaskGate {
    fn new(capacity: usize) -> Self {
        Self {
            in_use: Mutex::new(0),
            released: std::sync::Condvar::new(),
            capacity: AtomicUsize::new(capacity.max(1)),
        }
    }

    /// Change how many holders there may be. A waiter notices within one poll interval; holders
    /// already inside are never evicted by a narrower gate.
    fn set_capacity(&self, capacity: usize) {
        self.capacity.store(capacity.max(1), Ordering::Release);
        self.released.notify_all();
    }

    fn acquire(&self, cancellation: &CancellationToken) -> Result<TaskSlot<'_>> {
        let mut in_use = self.in_use.lock().unwrap_or_else(PoisonError::into_inner);
        while *in_use >= self.capacity.load(Ordering::Acquire) {
            cancellation.check()?;
            in_use = self
                .released
                .wait_timeout(in_use, RATE_LIMIT_POLL_INTERVAL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        *in_use += 1;
        Ok(TaskSlot { gate: self })
    }
}

/// One held place in a [`TaskGate`], given back on drop.
struct TaskSlot<'gate> {
    gate: &'gate TaskGate,
}

impl Drop for TaskSlot<'_> {
    fn drop(&mut self) {
        let mut in_use = self
            .gate
            .in_use
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *in_use = in_use.saturating_sub(1);
        self.gate.released.notify_one();
    }
}

#[derive(Clone, Debug)]
pub struct RemoteEntry {
    pub relative: String,
    pub remote_path: String,
    pub kind: EntryKind,
    pub size: u64,
    pub mtime_seconds: i64,
    /// The `time.ctime` File Station reported with the listing, when it reported one.
    ///
    /// Recorded so stored evidence about this file can tell a replacement that kept size and
    /// mtime (a Drive client, `rsync -t`, a restore) from the file it verified: such a writer
    /// cannot keep the change time (perf-design §2.9, R1). Not used by any comparison.
    pub ctime_seconds: Option<i64>,
    /// The `time.crtime` (creation time) File Station reported, when it reported one.
    pub crtime_seconds: Option<i64>,
    /// The NAS clock, from the HTTP `Date` of the `MD5.start` that produced `content_md5`, when
    /// that digest was computed live by this process and the NAS sent a parseable `Date`.
    ///
    /// The NAS starts reading after it accepts the task, so every write stamped with a change
    /// time at least the NAS racy window (60 s, `NAS_WINDOW_SECONDS`) before this is in the digest
    /// (the racy rule, perf-design §2.4). The window was two seconds under evidence epoch 1.
    pub digest_nas_time: Option<i64>,
    /// File Station mount-point type (for example CIFS/NFS/ISO), when present.
    /// Mounted directories are inventory boundaries and are never traversed or deleted.
    pub mount_point_type: Option<String>,
    pub content_md5: Option<ContentMd5>,
}

/// One File Station directory that the authenticated account may browse.
///
/// This deliberately contains only display/path metadata. File Station session
/// identifiers, Synology tokens, credentials, and raw permission documents are
/// never exposed to callers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RemoteDirectory {
    pub name: String,
    pub path: String,
}

/// A single bounded page for an interactive File Station directory chooser.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RemoteDirectoryPage {
    pub parent: String,
    pub directories: Vec<RemoteDirectory>,
    pub truncated: bool,
}

#[derive(Debug)]
pub struct RemoteInventory {
    pub root_exists: bool,
    pub entries: BTreeMap<String, RemoteEntry>,
}

/// A remote inventory walked under a scope, plus whether the budget let it finish.
#[derive(Debug)]
pub struct ScopedRemoteInventory {
    pub inventory: RemoteInventory,
    /// False when the entry budget stopped the walk, making the inventory a subset of the scope.
    pub complete: bool,
    /// Root-relative directories (`""` for the root) whose listing returned fewer or more entries
    /// than DSM's `total` claimed, consistently across two passes.
    ///
    /// Accepted rather than failed, because a stable disagreement is what DSM produces for entries
    /// it counts and then filters out of the listing — Access-Based Enumeration hiding unreadable
    /// items, or DSM-managed names it does not return — and failing every run on such a directory
    /// is not a safety property. But the listing is known not to be the whole directory, so
    /// nothing in these directories may be deleted on the strength of its absence from it: a
    /// caller that mutates must withhold every deletion inside them.
    pub incomplete_directories: Vec<String>,
    /// Remote entries the walk saw and will not carry: a name this tool cannot address, or a
    /// folder whose real path is not where the listing puts it. See [`SkippedRemoteEntry`].
    pub skipped: Vec<SkippedRemoteEntry>,
    /// How many NAS folders this walk listed, or passed through on the way to the scope, without
    /// a real path to check their entries against (G-11). Zero means the link guard (see
    /// [`RemoteSkipReason::LinksOutsideDestination`]) ran everywhere it was needed. More than zero
    /// is a lasting, named warning: links there are walked like folders. A scope naming a file,
    /// or one that does not exist, lists no folder and counts nothing.
    pub link_guard_unchecked: usize,
    /// What the link guard evaluated, per kind, for the real-path shape breaker (G-3).
    pub link_checks: LinkCheckCounts,
    /// Root-relative folders that were in their parent's listing and were gone when the walk came
    /// to list them (DSM answered `408`): deleted on the NAS while the walk ran. Their entries are
    /// left out of the inventory and their parents are in [`Self::incomplete_directories`], so
    /// nothing is deleted on the strength of the listing. A caller records each as a transient
    /// deferral: the next run walks a settled tree.
    pub vanished_directories: Vec<String>,
}

/// Entries the link guard evaluated during one walk, split by kind (G-3).
///
/// An entry counts only when its folder had a real path to check it against, it is not excluded
/// (an ignore rule or a DSM-managed name), and it is not a folder seen twice: a revisit is what a
/// genuine link back into the tree looks like, not a sign that DSM's real paths have an
/// unexpected shape. "Linked" is [`RemoteSkipReason::LinksOutsideDestination`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LinkCheckCounts {
    pub files_checked: usize,
    pub folders_checked: usize,
    pub files_linked: usize,
    pub folders_linked: usize,
}

impl LinkCheckCounts {
    fn record(&mut self, is_dir: bool, verdict: Option<RemoteSkipReason>) {
        if verdict == Some(RemoteSkipReason::RevisitedFolder) {
            return;
        }
        let linked = verdict == Some(RemoteSkipReason::LinksOutsideDestination);
        if is_dir {
            self.folders_checked += 1;
            self.folders_linked += usize::from(linked);
        } else {
            self.files_checked += 1;
            self.files_linked += usize::from(linked);
        }
    }
}

/// The direct children of one remote folder, by name. See [`ApiClient::list_child_names`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteChildNames {
    pub names: Vec<String>,
    /// False when DSM's listing returned fewer or more entries than it counted, consistently, so
    /// a name's absence from `names` proves nothing.
    pub complete: bool,
}

/// One remote entry the walk listed but will never descend into, compare, overwrite or delete.
///
/// A single such entry used to fail every `sync`, `plan` and `status` with a configuration exit,
/// and no exclude could help (ADV-R-2). It is now named here instead, and the run goes on.
///
/// * An [`RemoteSkipReason::UnrepresentableName`] entry (a macOS `Icon\r`, a Linux name with a
///   newline or a backslash) has no root-relative path this tool can express, so it is *not* in
///   [`RemoteInventory::entries`], and the planner cannot see that its folder is not empty. A caller
///   that mutates must keep that folder and every folder above it:
///   `sync::protect_skipped_remote_entries` does, and names the entry.
/// * A linked or revisited folder ([`RemoteSkipReason::LinksOutsideDestination`],
///   [`RemoteSkipReason::RevisitedFolder`]) has an ordinary name, and *is* in `entries`, marked
///   with [`LINKED_ENTRY_MOUNT_TYPE`] so every mount-point protection applies to it: never
///   descended, never deleted, its ancestors kept, nothing uploaded beneath it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkippedRemoteEntry {
    /// Root-relative folder holding the entry (`""` for the root). Always a valid relative path.
    pub parent: String,
    /// The name exactly as DSM listed it.
    pub name: String,
    /// The absolute path exactly as DSM listed it.
    pub remote_path: String,
    pub kind: EntryKind,
    pub reason: RemoteSkipReason,
    /// An ignore rule or a DSM-managed name matched the raw path: it is protected like any
    /// excluded entry, but is not a skip to report.
    pub excluded: bool,
    /// Why, in words: the validator's refusal, or the real path DSM reported.
    pub cause: String,
}

impl SkippedRemoteEntry {
    /// The root-relative path with the name escaped, safe to log and to show.
    pub fn display(&self) -> String {
        let name = self.name.escape_debug().to_string();
        if self.parent.is_empty() {
            name
        } else {
            format!("{}/{name}", self.parent)
        }
    }

    /// One sentence naming the cause and what the run does about it.
    pub fn detail(&self) -> String {
        format!(
            "{}: {}; never deleted, overwritten or descended into",
            self.reason.describe(),
            self.cause
        )
    }
}

/// Why the remote walk will not carry an entry. See [`SkippedRemoteEntry`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemoteSkipReason {
    /// The NAS name holds a control character or a backslash, which no path this tool sends can
    /// address.
    UnrepresentableName,
    /// DSM reported a real path for the entry that is not its listed path: a symbolic link, or
    /// something like it, possibly into another folder or share.
    LinksOutsideDestination,
    /// The folder's real path was already walked in this run: a link back into the tree, which
    /// would otherwise make the walk unbounded.
    RevisitedFolder,
    /// DSM listed the folder in its parent but refused to list its contents to this account
    /// (`407`, or `105` with the session proven alive): an ACL that denies it. Nothing beneath it
    /// can be seen, so nothing there may be treated as absent.
    UnlistableFolder,
}

impl RemoteSkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnrepresentableName => "unrepresentable-remote-name",
            Self::LinksOutsideDestination => "remote-link-outside-destination",
            Self::RevisitedFolder => "remote-folder-revisited",
            Self::UnlistableFolder => "remote-folder-unlistable",
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            Self::UnrepresentableName => "the NAS name cannot be addressed by this tool",
            Self::LinksOutsideDestination => {
                "the NAS reports that this entry really lives somewhere else (a link)"
            }
            Self::RevisitedFolder => {
                "the NAS folder was already walked under another name (a link)"
            }
            Self::UnlistableFolder => {
                "the NAS refuses to list this folder to this account; grant it list permission or exclude \
                 the folder"
            }
        }
    }
}

/// The `mount_point_type` a linked or revisited remote entry is recorded with, so the planner's
/// mount-point protections cover it. See [`SkippedRemoteEntry`].
pub const LINKED_ENTRY_MOUNT_TYPE: &str = "link";

/// The `mount_point_type` a remote folder the account may not list is recorded with, so every
/// mount-point protection covers it: never deleted, never replaced, its ancestors kept, nothing
/// beneath it uploaded, compared or deleted. See [`RemoteSkipReason::UnlistableFolder`].
pub const UNLISTABLE_ENTRY_MOUNT_TYPE: &str = "unlistable";

/// One bounded, display-safe entry returned by a target diagnostic.
///
/// An explicitly selected target uses a path relative to that target. Shared-folder discovery uses
/// the absolute File Station logical root (for example `/team`), never a local DSM volume path.
/// This deliberately contains no content digest, ACL document, session identifier, or
/// server-provided free-form detail. Long names are truncated on a character boundary and
/// explicitly marked so diagnostic output stays bounded.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiagnosticRemoteEntry {
    pub relative_path: String,
    pub relative_path_truncated: bool,
    pub name: String,
    pub name_truncated: bool,
    pub kind: EntryKind,
    pub size_bytes: Option<u64>,
    pub mtime_seconds: Option<i64>,
    pub mount_boundary: bool,
}

/// One non-recursive, single-page File Station diagnostic inventory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiagnosticRemoteInventory {
    pub root_exists: bool,
    /// Total entries reported by File Station for the selected diagnostic scope.
    pub total_entries: usize,
    pub sample: Vec<DiagnosticRemoteEntry>,
    pub truncated: bool,
    pub truncated_count: usize,
    pub truncated_reason: Option<&'static str>,
    pub pages_requested: u8,
    pub traversal_depth: u8,
    pub deadline_ms: u64,
}

impl DiagnosticRemoteInventory {
    /// The verdict for a destination File Station says is not there.
    ///
    /// Named once because DSM reports a missing path two ways -- as an envelope error and as a
    /// per-entry status -- and both have to reach the same answer.
    fn absent_root() -> Self {
        Self {
            root_exists: false,
            total_entries: 0,
            sample: Vec::new(),
            truncated: false,
            truncated_count: 0,
            truncated_reason: None,
            pages_requested: 0,
            traversal_depth: 0,
            deadline_ms: duration_millis_saturating(DIAGNOSTIC_INVENTORY_TIMEOUT),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DestinationWriteCheck {
    /// The existing directory whose child-create permission was checked.
    pub checked_directory: String,
    /// Whether the configured destination itself existed when it was checked.
    pub destination_exists: bool,
}

/// One entry of DSM's full `SYNO.API.Info` map, read leniently.
///
/// Every field is optional, unlike the strict `ApiSpec` that feeds `required_spec`. `query=all`
/// on a NAS with third-party packages returns hundreds of entries authored by whoever wrote those
/// packages; a strict type would let one of them fail the whole enumeration.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct DiscoveredApi {
    pub path: Option<String>,
    #[serde(rename = "minVersion")]
    pub min_version: Option<u32>,
    #[serde(rename = "maxVersion")]
    pub max_version: Option<u32>,
    #[serde(default, rename = "requestFormat")]
    pub request_format: Option<String>,
}

impl DiscoveredApi {
    /// Whether this entry advertises a version range containing `version`.
    ///
    /// An entry that reported neither bound cannot answer the question, and says so rather than
    /// defaulting to a reassuring `true`.
    #[must_use]
    pub fn offers_version(&self, version: u32) -> Option<bool> {
        let (min, max) = (self.min_version?, self.max_version?);
        Some((min..=max).contains(&version))
    }
}

/// Everything DSM advertises, plus the entries it advertised unusably.
#[derive(Clone, Debug, Default)]
pub struct ApiCatalogue {
    pub apis: BTreeMap<String, DiscoveredApi>,
    /// Entries whose value did not decode into [`DiscoveredApi`]. Counted, never dropped silently.
    pub unusable_entries: usize,
}

/// An API version this tool asks DSM for, and what depends on it.
///
/// Every member is a compile-time literal, so a requirement can be reported anywhere -- including
/// beside a server-supplied name -- without carrying server text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ApiRequirement {
    pub api: &'static str,
    pub version: u32,
    /// Whether the tool has a working fallback when DSM does not offer it.
    pub optional: bool,
    /// What stops working without it. Rendered verbatim beside the API name.
    pub purpose: &'static str,
}

/// The API versions this tool actually requests, with what each one buys.
///
/// This is the requirement half of the capability matrix. It deliberately mirrors the versions
/// the call sites pass rather than the allowlist alone, because "DSM offers this API" and "DSM
/// offers the version we ask for" are different questions and only the second one ambushes people
/// at runtime.
pub const API_REQUIREMENTS: &[ApiRequirement] = &[
    // Login negotiates `min(6, maxVersion)` and refuses anything below 3, so 3 is the real floor
    // and reporting 6 here would call a working DSM incompatible.
    ApiRequirement {
        api: "SYNO.API.Auth",
        version: 3,
        optional: false,
        purpose: "authentication; login negotiates up to version 6 when DSM offers it",
    },
    ApiRequirement {
        api: "SYNO.FileStation.Info",
        version: 2,
        optional: true,
        purpose: "host identity and per-account capability report",
    },
    ApiRequirement {
        api: "SYNO.FileStation.List",
        version: 2,
        optional: false,
        purpose: "remote inventory and path resolution",
    },
    ApiRequirement {
        api: "SYNO.FileStation.CreateFolder",
        version: 2,
        optional: false,
        purpose: "creating destination directories",
    },
    ApiRequirement {
        api: "SYNO.FileStation.Upload",
        version: 2,
        optional: false,
        purpose: "uploading files",
    },
    ApiRequirement {
        api: "SYNO.FileStation.CheckPermission",
        version: 3,
        optional: false,
        purpose: "the non-mutating write pre-check",
    },
    ApiRequirement {
        api: "SYNO.FileStation.Download",
        version: 2,
        optional: true,
        purpose: "content-mode fingerprint verification",
    },
    ApiRequirement {
        api: "SYNO.FileStation.MD5",
        version: 2,
        optional: true,
        purpose: "remote MD5 comparison",
    },
    ApiRequirement {
        api: "SYNO.FileStation.Delete",
        version: 2,
        optional: true,
        purpose: "--delete and write-probe cleanup",
    },
    ApiRequirement {
        api: "SYNO.FileStation.CopyMove",
        version: 3,
        optional: true,
        purpose: "server-side copy; verified upload is used without it",
    },
    ApiRequirement {
        api: "SYNO.FileStation.Rename",
        version: 2,
        optional: true,
        purpose: "case-only renames of NAS entries to the local spelling",
    },
];

/// How many session-channel variants the ablation probe runs.
pub const SESSION_CHANNEL_VARIANTS: usize = 5;

/// Which channels carry the DSM session on one request.
///
/// DSM accepts a session through several channels at once and this client normally presents all
/// of them, so a rejection cannot be attributed to any one. Naming the combination explicitly is
/// what makes the attribution possible.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionChannels {
    /// Everything this client normally sends: the synthesised cookie, the token header, and both
    /// request fields. Run first, so the probe reproduces today's behaviour before varying it.
    All,
    /// Only the documented `_sid` request field, which is what `format=sid` login promises.
    SidFieldOnly,
    /// Only the synthesised `Cookie: id=<sid>` header.
    CookieOnly,
    /// Only the `X-SYNO-TOKEN` header, with no session identifier at all.
    TokenHeaderOnly,
    /// Only the documented `_sid` request field, from a session established *without*
    /// `enable_syno_token`.
    ///
    /// The other four vary how one session is presented. This one varies how the session was
    /// created, because that is the other half of the hypothesis: logging in with
    /// `enable_syno_token=yes` asks DSM for browser-style cookie-and-header authentication, and a
    /// DSM that then refuses the documented `_sid` parameter path may be refusing it *for that
    /// session* rather than in general. A login without the flag settles which.
    SidFieldOnlyTokenlessLogin,
}

impl SessionChannels {
    /// Ablation order. `All` is first deliberately: a probe that changed a variable before
    /// reproducing the observed behaviour would have nothing to compare against.
    pub const ABLATION_ORDER: [Self; SESSION_CHANNEL_VARIANTS] = [
        Self::All,
        Self::SidFieldOnly,
        Self::CookieOnly,
        Self::TokenHeaderOnly,
        Self::SidFieldOnlyTokenlessLogin,
    ];

    #[must_use]
    pub fn sends_cookie_header(self) -> bool {
        matches!(self, Self::All | Self::CookieOnly)
    }

    #[must_use]
    pub fn sends_token_header(self) -> bool {
        matches!(self, Self::All | Self::TokenHeaderOnly)
    }

    #[must_use]
    pub fn sends_sid_field(self) -> bool {
        matches!(
            self,
            Self::All | Self::SidFieldOnly | Self::SidFieldOnlyTokenlessLogin
        )
    }

    #[must_use]
    pub fn sends_token_field(self) -> bool {
        matches!(self, Self::All | Self::SidFieldOnly)
    }

    /// Whether the variant needs a session established separately from the run's own.
    #[must_use]
    pub fn needs_tokenless_login(self) -> bool {
        self == Self::SidFieldOnlyTokenlessLogin
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::SidFieldOnly => "sid-field-only",
            Self::CookieOnly => "cookie-only",
            Self::TokenHeaderOnly => "token-header-only",
            Self::SidFieldOnlyTokenlessLogin => "sid-field-only-tokenless-login",
        }
    }

    /// How the variant reads in the report, in the same vocabulary the call lines use.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::All => "cookie + token-header + sid-field + token-field",
            Self::SidFieldOnly => "sid-field + token-field",
            Self::CookieOnly => "cookie only",
            Self::TokenHeaderOnly => "token-header only",
            Self::SidFieldOnlyTokenlessLogin => "sid-field only, second login without SynoToken",
        }
    }
}

/// One ablation variant's result. `Copy`, and carries no value of any channel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChannelProbe {
    pub channels: SessionChannels,
    pub outcome: RequestOutcome,
    pub dsm_code: Option<i64>,
    pub http_status: Option<u16>,
    pub elapsed_ms: u64,
    /// Why this variant was not attempted, when it was not.
    ///
    /// A compile-time string, so no runtime text reaches the report through it. A variant that
    /// did not run is not evidence of anything, and reading it as a rejection would put a finding
    /// in the verdict that nothing observed.
    pub skipped: Option<&'static str>,
}

impl ChannelProbe {
    /// A placeholder for a variant that has not run yet.
    #[must_use]
    pub fn unrun(channels: SessionChannels) -> Self {
        Self {
            channels,
            outcome: RequestOutcome::Transport,
            dsm_code: None,
            http_status: None,
            elapsed_ms: 0,
            skipped: None,
        }
    }

    /// A variant that was deliberately not attempted, and the reason.
    #[must_use]
    pub fn skipped(channels: SessionChannels, reason: &'static str) -> Self {
        Self {
            skipped: Some(reason),
            ..Self::unrun(channels)
        }
    }

    /// Whether this variant produced an observation at all.
    #[must_use]
    pub fn ran(self) -> bool {
        self.skipped.is_none()
    }

    #[must_use]
    pub fn accepted(self) -> bool {
        self.outcome == RequestOutcome::Ok
    }

    /// Whether DSM rejected the session itself, rather than refusing the operation.
    #[must_use]
    pub fn session_rejected(self) -> bool {
        matches!(self.dsm_code, Some(106 | 107 | 119))
    }
}

/// One safe, read-only capability probe to make.
///
/// `api`, `method`, and `cgi_path` are supplied by the caller. The first two are compile-time
/// literals; the path is routed through `endpoint_url`, which confines it to the configured
/// origin and `webapi/` prefix, so a server-supplied path cannot redirect a probe elsewhere.
#[derive(Clone, Debug)]
pub struct CapabilityProbeSpec {
    pub api: &'static str,
    pub method: &'static str,
    pub version: u32,
    pub cgi_path: &'static str,
    pub parameters: Vec<(String, String)>,
}

/// What one capability probe learned. `Copy`, and free of server-supplied text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CapabilityProbe {
    pub api: &'static str,
    pub method: &'static str,
    pub version: u32,
    pub outcome: RequestOutcome,
    pub dsm_code: Option<i64>,
    pub http_status: Option<u16>,
    pub elapsed_ms: u64,
}

/// File Station's own per-account capability report.
///
/// The two text fields are sanitized and bounded on the way in: `hostname` is DSM's own name for
/// the host that served the request, and `support_virtual_protocol` is a comma-separated list of
/// VFS types. Neither is a secret, and neither is trusted as free-form terminal output.
/// Each flag is an `Option` because "DSM did not say" and "DSM said no" are different answers,
/// and a capability report that renders the first as the second is worse than one that admits it
/// does not know.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FileStationInfo {
    pub hostname: Option<BoundedText>,
    pub is_manager: Option<bool>,
    pub support_sharing: Option<bool>,
    pub support_virtual_protocol: Option<BoundedText>,
}

/// One component of a destination path, and what DSM said about it.
///
/// The path is built from the destination this run was given, never from a server response, so
/// nothing here can carry text DSM chose.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PathSegmentProbe {
    pub path: String,
    pub depth: u8,
    pub exists: bool,
    pub is_directory: bool,
    pub mount_boundary: bool,
    pub dsm_code: Option<i64>,
}

/// The component-by-component walk of a destination path.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DestinationPathResolution {
    pub segments: Vec<PathSegmentProbe>,
    /// How many components the destination has, including the share root.
    pub total_components: usize,
    /// The first component that does not exist, as a 1-based position.
    pub first_missing: Option<usize>,
}

impl DestinationPathResolution {
    /// Whether every component of the destination was walked and every one of them exists.
    ///
    /// The per-segment check is not redundant with `first_missing`: a walk stopped by something
    /// other than a 408 -- a rejected session, a refused permission -- records that component as
    /// not existing without setting `first_missing`, and must not be reported as fully resolved.
    #[must_use]
    pub fn fully_resolved(&self) -> bool {
        self.first_missing.is_none()
            && self.segments.len() == self.total_components
            && self.segments.iter().all(|segment| segment.exists)
    }

    /// Whether the share root itself -- the first component -- is absent or invisible.
    ///
    /// A different fault from a missing interior component, and it needs a different answer: the
    /// account cannot see the shared folder at all, so no amount of creating directories helps.
    #[must_use]
    pub fn share_root_missing(&self) -> bool {
        self.first_missing == Some(1)
    }

    /// The deepest component that does exist, when any does.
    #[must_use]
    pub fn nearest_existing(&self) -> Option<&PathSegmentProbe> {
        self.segments.iter().rev().find(|segment| segment.exists)
    }
}

/// Structured evidence from an explicitly requested, disposable remote write probe.
///
/// The probe is never run implicitly. A caller must invoke [`ApiClient::run_write_probe`] and
/// should make that mutation visible to the user before doing so.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WriteProbeReport {
    pub target_path: String,
    pub probe_path: String,
    pub target_verified: bool,
    pub directory_created: bool,
    pub upload_attempted: bool,
    pub upload_verified: bool,
    pub uploaded_size: u64,
    pub uploaded_md5: ContentMd5,
    pub uploaded_mtime_seconds: i64,
    /// The modification time DSM reported for the uploaded probe file, when it reported one.
    pub reported_mtime_seconds: Option<i64>,
    /// Whether DSM kept the modification time the probe's upload sent.
    ///
    /// `None` until the upload has been read back, and also when DSM reported no modification time
    /// at all — that is "unanswered", not "not preserved". `Some(false)` is the finding that makes
    /// every `metadata` and `content` run re-upload the whole tree, because the upload writes
    /// `mtime` in milliseconds and every comparison reads whole seconds back from File Station.
    /// It does not fail the probe: the bytes landed, and the size and digest proved it.
    pub mtime_preserved: Option<bool>,
    pub server_copy_supported: bool,
    pub server_copy_attempted: bool,
    pub server_copy_verified: bool,
    pub cleanup_completed: bool,
    /// Conservatively set when cleanup could not prove that the probe directory is absent.
    pub leftover_remote_probe_path: Option<String>,
}

/// A probe failure preserves both its operational cause and any independent cleanup failure.
#[derive(Debug)]
pub struct WriteProbeFailure {
    pub cause: Error,
    pub cleanup_error: Option<Error>,
    pub report: WriteProbeReport,
}

pub type WriteProbeResult = std::result::Result<WriteProbeReport, Box<WriteProbeFailure>>;

impl fmt::Display for WriteProbeFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "disposable write probe failed: {}", self.cause)?;
        if let Some(cleanup_error) = &self.cleanup_error {
            write!(formatter, "; cleanup also failed: {cleanup_error}")?;
        }
        if let Some(path) = &self.report.leftover_remote_probe_path {
            write!(
                formatter,
                "; inspect and remove leftover probe path {path:?}"
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for WriteProbeFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UploadTransferEvent {
    AttemptStarted { attempt: u32 },
    Advanced { bytes: u64 },
    Completed,
    Failed,
}

/// Return `false` from an observer to cancel the transfer at the next safe read boundary.
pub type UploadObserver = Arc<dyn Fn(UploadTransferEvent) -> bool + Send + Sync>;

/// One instrumentation record from the transport layer.
///
/// Every variant is `Copy` and closed: an enum, an integer, a boolean, a compile-time
/// `&'static str`, or a sanitized bounded token. A response body, header value, form-field value,
/// credential, or session identifier is not representable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApiObservation {
    /// The transport identity of a freshly connected client, replayed when an observer is
    /// installed so the endpoint is named once per run rather than once per request.
    Connected(ConnectionDetail),
    /// A login response was accepted and produced a usable session.
    SessionEstablished(SessionShape),
    /// A request is about to go on the wire.
    CallStarted(ApiCallDetail),
    /// A request finished, successfully or not.
    CallCompleted(ApiCallDetail),
    /// DSM did not answer a multi-path `getinfo` in a shape this client accepts, so the serial
    /// form runs for the rest of the client's life. Carries the call that was refused, with the
    /// DSM code or the decode outcome that settled it. Once per client.
    GetinfoBatchFallback(ApiCallDetail),
    /// A connect failed and the name pinned from an earlier lookup was dropped, so the next
    /// attempt resolves it afresh. Once per drop. Carries nothing: the endpoint is the
    /// `Connected` observation's, which a default-level log never shows.
    DnsPinDropped,
}

/// Receives one record per HTTP round trip this client makes.
///
/// The observer runs on the calling thread inside the request path and must not block. It is
/// shared by every clone of the client it was installed on.
pub type RequestObserver = Arc<dyn Fn(ApiObservation) + Send + Sync>;

/// Establishes a fresh session on the client it is handed, from wherever the caller keeps its
/// credentials.
///
/// The client handed in is a scratch clone; on success its session replaces the shared one. The
/// closure is the only place a credential is touched, so this module never holds a password: a
/// caller that can re-read its secret (a password file, the OS vault) re-reads it on each call.
pub type Reauthenticator = Arc<dyn Fn(&mut ApiClient) -> Result<()> + Send + Sync>;

/// How many re-authentications a client may make within [`REAUTHENTICATION_WINDOW`].
///
/// A session that dies once overnight needs one. A DSM that refuses every session it issues, or two
/// runners on one account evicting each other (107), would otherwise log in again for every request
/// it rejects: an endless loop, and a login storm against DSM's auto-block.
const REAUTHENTICATIONS_PER_WINDOW: usize = 4;
const REAUTHENTICATION_WINDOW: Duration = Duration::from_secs(10 * 60);
/// A long run earns one more re-authentication per this much elapsed time, on top of the first
/// [`REAUTHENTICATIONS_PER_WINDOW`]. The cap used to be four for the client's lifetime, so a run of
/// long uploads that each outlived DSM's idle timer failed at the fifth (ADV3-P-6).
const REAUTHENTICATION_ALLOWANCE_PERIOD: Duration = Duration::from_secs(15 * 60);

/// The re-authentications a client and its clones have made, so their *rate* is capped rather
/// than their number.
///
/// Two bounds, both needed. At most [`REAUTHENTICATIONS_PER_WINDOW`] in any rolling
/// [`REAUTHENTICATION_WINDOW`] catches a DSM ending sessions as fast as they are made. An absolute
/// allowance growing with the run's age bounds the total, so a DSM that ends a session just
/// outside every window still cannot make a run log in without end. "Reset once a fresh session
/// served a request" was rejected: a DSM that kills every session after one request, or two
/// runners evicting each other, would then re-authenticate forever.
#[derive(Debug)]
struct ReauthenticationLedger {
    started: Instant,
    recent: std::collections::VecDeque<Instant>,
    total: u32,
}

impl ReauthenticationLedger {
    fn new(started: Instant) -> Self {
        Self {
            started,
            recent: std::collections::VecDeque::new(),
            total: 0,
        }
    }

    /// Record one more re-authentication at `now`, or say why it must not happen.
    fn admit(&mut self, now: Instant) -> std::result::Result<(), String> {
        while self
            .recent
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= REAUTHENTICATION_WINDOW)
        {
            self.recent.pop_front();
        }
        if self.recent.len() >= REAUTHENTICATIONS_PER_WINDOW {
            let oldest = self.recent.front().copied().unwrap_or(now);
            return Err(format!(
                "DSM ended {} sessions in {} minutes, so re-authentication stopped",
                self.recent.len() + 1,
                whole_minutes(now.saturating_duration_since(oldest))
            ));
        }
        let elapsed = now.saturating_duration_since(self.started);
        let earned = u32::try_from(elapsed.as_secs() / REAUTHENTICATION_ALLOWANCE_PERIOD.as_secs())
            .unwrap_or(u32::MAX);
        let allowance = (REAUTHENTICATIONS_PER_WINDOW as u32).saturating_add(earned);
        if self.total >= allowance {
            return Err(format!(
                "DSM ended {} sessions in {} minutes of this run, so re-authentication stopped",
                self.total.saturating_add(1),
                whole_minutes(elapsed)
            ));
        }
        self.recent.push_back(now);
        self.total = self.total.saturating_add(1);
        Ok(())
    }
}

/// A duration in minutes, rounded up, and never zero: "in 0 minutes" reads as a fault.
fn whole_minutes(duration: Duration) -> u64 {
    duration.as_secs().div_ceil(60).max(1)
}

/// How often a long local phase touches the session, so DSM's idle timer never expires it.
pub const SESSION_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Everything one request attempt needs to describe itself.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AttemptContext {
    api: &'static str,
    version: u32,
    method: &'static str,
    timeout: Duration,
    attempt: u32,
    max_attempts: u32,
}

impl AttemptContext {
    /// One unretried attempt, which is what most control requests make.
    fn single(api: &'static str, version: u32, method: &'static str, timeout: Duration) -> Self {
        Self {
            api,
            version,
            method,
            timeout,
            attempt: 1,
            max_attempts: 1,
        }
    }
}

/// Response facts that are only observable before the body is consumed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ResponseFacts {
    http_status: Option<u16>,
    /// How many cookies the response set, and under which names. Never their values.
    set_cookie_count: u16,
    set_cookie_names: BoundedText,
    /// The same cookies with their attributes and a salted digest of each value.
    cookies: CookieFacts,
    /// What the response headers revealed about proxies and relays on the path.
    intermediary: IntermediaryFacts,
    /// The host of a `Location` target, when the response redirected. Host only.
    redirect_host: Option<BoundedText>,
    response_bytes: u64,
    /// Why the body would not deserialize, in schema terms. Set only on a decode failure.
    decode: Option<DecodeFault>,
    /// The responder's clock from the HTTP `Date` header, in Unix seconds, when it sent a
    /// parseable IMF-fixdate. Read for the verified-pair racy rule only.
    server_date: Option<i64>,
}

/// The APIs a sync or plan run cannot work without, beside `SYNO.API.Auth`: checked against a
/// discovered map and against a lent one alike.
const RUN_REQUIRED_APIS: &[(&str, u32)] = &[
    ("SYNO.FileStation.List", 2),
    ("SYNO.FileStation.CreateFolder", 2),
    ("SYNO.FileStation.Upload", 2),
    ("SYNO.FileStation.CheckPermission", 3),
];

impl ApiClient {
    pub fn connect(options: &ClientOptions) -> Result<Self> {
        Self::connect_observed(options, None)
    }

    /// Connect while reporting every HTTP round trip, including API discovery.
    ///
    /// The observer is installed before discovery runs rather than afterwards, because discovery
    /// is itself two requests and its `entry.cgi` to `query.cgi` fallback is exactly the sort of
    /// reverse-proxy misrouting an operator needs to see.
    pub fn connect_observed(
        options: &ClientOptions,
        observer: Option<RequestObserver>,
    ) -> Result<Self> {
        Self::connect_with_requirements(options, RUN_REQUIRED_APIS, None, observer)
    }

    /// Connect a least-privilege client for authentication tests and the
    /// interactive directory chooser. Only Auth and List are required; sync
    /// mutation APIs are neither assumed nor invoked by this client.
    pub fn connect_for_browsing(options: &ClientOptions) -> Result<Self> {
        Self::connect_with_requirements(options, &[("SYNO.FileStation.List", 2)], None, None)
    }

    /// Connect a least-privilege browsing client whose discovery and all
    /// subsequent control requests share one absolute deadline.
    ///
    /// This is intended for bounded interactive probes. A discovery fallback,
    /// a second login carrying an OTP, and directory listing all consume the
    /// same budget; none of them can silently restart it. Callers that need a
    /// separately reserved cleanup slice must opt into [`Self::logout_bounded`].
    pub fn connect_for_browsing_bounded(
        options: &ClientOptions,
        total_timeout: Duration,
    ) -> Result<Self> {
        if total_timeout.is_zero() {
            return Err(Error::Message(
                "File Station control deadline must be greater than zero".to_owned(),
            ));
        }
        let deadline = Instant::now().checked_add(total_timeout).ok_or_else(|| {
            Error::Message("File Station control deadline is out of range".to_owned())
        })?;
        Self::connect_with_requirements(
            options,
            &[("SYNO.FileStation.List", 2)],
            Some(deadline),
            None,
        )
    }

    fn connect_with_requirements(
        options: &ClientOptions,
        required_apis: &[(&str, u32)],
        control_deadline: Option<Instant>,
        observer: Option<RequestObserver>,
    ) -> Result<Self> {
        let mut client = Self::undiscovered(options, control_deadline, observer)?;
        client.apis = client.discover()?;
        client.validate_requirements(required_apis)?;
        Ok(client)
    }

    fn validate_requirements(&self, required_apis: &[(&str, u32)]) -> Result<()> {
        self.validate_api("SYNO.API.Auth", 3)?;
        for &(api, version) in required_apis {
            self.validate_api(api, version)?;
        }
        Ok(())
    }

    /// The transport, built and announced, before any request: no API map, no session.
    fn undiscovered(
        options: &ClientOptions,
        control_deadline: Option<Instant>,
        observer: Option<RequestObserver>,
    ) -> Result<Self> {
        let base = normalize_base_url(&options.base_url, options.allow_http)?;
        let floor = Arc::new(RequestFloor::new());
        let mut builder = crate::blocking_client_builder()?
            .dns_resolver(Arc::new(SharedResolver(Arc::clone(&floor.dns))))
            .connect_timeout(options.connect_timeout)
            .timeout(control_request_timeout(options.request_timeout))
            .redirect(Policy::none())
            .user_agent(concat!("synology-drive-sync/", env!("SDSYNC_VERSION")));
        let mut download_builder = crate::async_client_builder()?
            .dns_resolver(Arc::new(SharedResolver(Arc::clone(&floor.dns))))
            .connect_timeout(options.connect_timeout)
            .read_timeout(control_request_timeout(options.request_timeout))
            .redirect(Policy::none())
            .user_agent(concat!("synology-drive-sync/", env!("SDSYNC_VERSION")));
        let mut upload_builder = crate::async_client_builder()?
            .dns_resolver(Arc::new(SharedResolver(Arc::clone(&floor.dns))))
            .connect_timeout(options.connect_timeout)
            .redirect(Policy::none())
            .user_agent(concat!("synology-drive-sync/", env!("SDSYNC_VERSION")));

        if options.accept_invalid_certs {
            builder = builder.danger_accept_invalid_certs(true);
            download_builder = download_builder.danger_accept_invalid_certs(true);
            upload_builder = upload_builder.danger_accept_invalid_certs(true);
        }
        if let Some(path) = &options.ca_certificate {
            let certificate = load_ca_certificate(path)?;
            builder = builder.add_root_certificate(certificate.clone());
            download_builder = download_builder.add_root_certificate(certificate.clone());
            upload_builder = upload_builder.add_root_certificate(certificate);
        }
        let http = builder.build().map_err(|source| Error::Http {
            operation: "building HTTP client".to_owned(),
            source,
        })?;
        let download_http = download_builder.build().map_err(|source| Error::Http {
            operation: "building streaming HTTP client".to_owned(),
            source,
        })?;
        let upload_http = upload_builder.build().map_err(|source| Error::Http {
            operation: "building upload HTTP client".to_owned(),
            source,
        })?;

        // Settled before `base` is moved into the client. The endpoint is named once per run
        // rather than once per request.
        let connection = connection_detail(&base, options);
        let forward_proxy = environment_forward_proxy(&base);
        let client = Self {
            http,
            download_http,
            upload_http,
            base,
            apis: HashMap::new(),
            session: Arc::new(RwLock::new(None)),
            reauthenticator: None,
            reauthentication: Arc::new(Mutex::new(ReauthenticationLedger::new(Instant::now()))),
            retries: options.retries,
            control_timeout: control_request_timeout(options.request_timeout),
            control_deadline,
            upload_timeout: options.request_timeout,
            operation_timeout: options.request_timeout,
            upload_rate_limit: None,
            cancellation: CancellationToken::default(),
            observer,
            remote_mtime_unhonoured: Arc::new(AtomicUsize::new(0)),
            md5_tasks: Arc::new(TaskGate::new(REMOTE_MD5_CONCURRENCY)),
            counters: Arc::new(ClientCounters::default()),
            forward_proxy,
            floor,
        };
        // Announced before discovery so the endpoint is named ahead of the first request it
        // explains, which is the order a reader needs.
        client.observe(ApiObservation::Connected(connection));
        Ok(client)
    }

    /// The forward proxy the process environment routes this client's requests through, if any.
    /// A caller reports it: NAS traffic, and under `--allow-http` the password, crosses it.
    pub fn forward_proxy(&self) -> Option<&ForwardProxy> {
        self.forward_proxy.as_ref()
    }

    /// Cap upload throughput at `bytes_per_second`, shared by this client and every clone of it
    /// so concurrent jobs divide one budget instead of each receiving the full rate.
    ///
    /// `None` (and a zero rate, which the configuration layer already rejects) leaves uploads
    /// unlimited, which is the default and the only behaviour that existed before.
    #[must_use]
    pub fn with_max_upload_rate(mut self, bytes_per_second: Option<u64>) -> Self {
        self.upload_rate_limit = upload_rate_bucket(bytes_per_second);
        self
    }

    /// Share `cancellation` with this client so its internal retry backoff wakes on Ctrl-C.
    ///
    /// Cancellation stays cooperative: this only shortens waits the client would otherwise sleep
    /// through, and a request already in flight is still bounded by its own timeout. Every clone
    /// of the returned client observes the same token.
    #[must_use]
    pub fn with_cancellation(mut self, cancellation: &CancellationToken) -> Self {
        self.cancellation = cancellation.clone();
        self
    }

    /// Install the way this client re-establishes an expired session.
    ///
    /// Without one, DSM's session codes are fatal exactly as before; see `retryable`. With one, a
    /// request DSM refused for its session (106 timed out, 107 interrupted by a duplicate login,
    /// 119 invalid, and 105 when a liveness probe confirms the session is what failed) is sent
    /// again once, after a single re-authentication shared by every clone of this client. Those
    /// codes mean DSM rejected the request before acting on it, which is what makes the second
    /// send safe.
    #[must_use]
    pub fn with_reauthenticator(mut self, reauthenticator: Reauthenticator) -> Self {
        self.reauthenticator = Some(reauthenticator);
        self
    }

    /// Run `attempt`, and once more after re-authenticating if DSM refused it for its session.
    fn with_session_recovery<T>(&self, mut attempt: impl FnMut() -> Result<T>) -> Result<T> {
        let sent = self.current_session().map(|session| session.sid);
        match attempt() {
            Err(error) => match self.recover_session(sent.as_ref().map(|sid| sid.as_str()), &error)
            {
                Recovery::Resend => attempt(),
                Recovery::NotApplicable => Err(error),
                // The re-login's own failure is the cause an operator acts on (a one-time code is
                // required, the password changed, the account is locked), so it replaces DSM's
                // session code rather than being dropped behind it. So does the re-login cap.
                Recovery::LoginFailed(login_error) => Err(login_error),
            },
            result => result,
        }
    }

    /// Replace a session DSM reported dead, and say whether the request should be sent again.
    ///
    /// Serialised, so concurrent workers that all hit the expiry produce one login: the first
    /// replaces the session, and the rest see that the session they sent with is no longer the
    /// current one and simply resend.
    fn recover_session(&self, sent_sid: Option<&str>, error: &Error) -> Recovery {
        let Some(reauthenticate) = &self.reauthenticator else {
            return Recovery::NotApplicable;
        };
        let code = error.api_code();
        if !matches!(code, Some(105 | 106 | 107 | 119)) {
            return Recovery::NotApplicable;
        }
        let mut ledger = self
            .reauthentication
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let current = self.current_session().map(|session| session.sid);
        if current.as_ref().map(|sid| sid.as_str()) != sent_sid {
            return Recovery::Resend;
        }
        // 105 is also File Station's answer for a path the account may not read. Only a session
        // that fails a request every account may make is treated as expired.
        if code == Some(105) && self.confirm_file_station_session().is_ok() {
            return Recovery::NotApplicable;
        }
        // Exhausting the cap used to return DSM's bare session code, whose text says "rerun to
        // authenticate again" and never that the cap was the reason. The error keeps its kind and
        // code, so it is still a session failure everywhere, and says why it stopped.
        if let Err(reason) = ledger.admit(Instant::now()) {
            return Recovery::LoginFailed(session_error_naming(error, &reason));
        }
        let mut fresh = self.clone();
        fresh.reauthenticator = None;
        let session = reauthenticate(&mut fresh).and_then(|()| {
            fresh.current_session().ok_or_else(|| {
                Error::Message("re-authentication completed without a session".to_owned())
            })
        });
        match session {
            Ok(session) => {
                *self.session.write().unwrap_or_else(PoisonError::into_inner) = Some(session);
                self.counters
                    .reauthentications
                    .fetch_add(1, Ordering::AcqRel);
                Recovery::Resend
            }
            Err(login_error) => {
                self.counters
                    .reauthentication_failures
                    .fetch_add(1, Ordering::AcqRel);
                Recovery::LoginFailed(login_error)
            }
        }
    }

    /// Everything this client and its clones recovered from so far. See [`TransportCounters`].
    pub fn transport_counters(&self) -> TransportCounters {
        TransportCounters {
            retries: self.counters.retries.load(Ordering::Acquire),
            reauthentications: self.counters.reauthentications.load(Ordering::Acquire),
            reauthentication_failures: self
                .counters
                .reauthentication_failures
                .load(Ordering::Acquire),
            keepalive_failures: self.counters.keepalive_failures.load(Ordering::Acquire),
            server_tasks_not_stopped: self.counters.tasks_not_stopped.load(Ordering::Acquire),
        }
    }

    /// What the request-floor shortcuts did so far. See [`RequestFloorCounters`].
    pub fn request_floor_counters(&self) -> RequestFloorCounters {
        let floor = &self.floor;
        RequestFloorCounters {
            session_touches_skipped: floor.touches_skipped.load(Ordering::Acquire),
            getinfo_batches: floor.getinfo_batches.load(Ordering::Acquire),
            getinfo_requests_saved: floor.getinfo_requests_saved.load(Ordering::Acquire),
            getinfo_batch_fallbacks: floor.getinfo_batch_fallbacks.load(Ordering::Acquire),
            ancestor_cache_hits: floor.prefix_cache_hits.load(Ordering::Acquire),
            list_waves_parallel: floor.list_waves.load(Ordering::Acquire),
            list_folders_parallel: floor.list_parallel_folders.load(Ordering::Acquire),
            md5_lanes: floor.md5_lanes.load(Ordering::Acquire),
            md5_lanes_widened: floor.md5_lanes_widened.load(Ordering::Acquire),
            md5_lanes_narrowed: floor.md5_lanes_narrowed.load(Ordering::Acquire),
            dns_lookups: floor.dns.lookups.load(Ordering::Acquire),
            dns_reused: floor.dns.reused.load(Ordering::Acquire),
            dns_pins_dropped: floor.dns.forgotten.load(Ordering::Acquire),
        }
    }

    /// Judge the MD5 lanes on the digests finished since the last judgement, after a batch.
    ///
    /// Widen by two, up to [`REMOTE_MD5_MAX_CONCURRENCY`], when a sample of
    /// [`REMOTE_MD5_ADAPT_SAMPLE`] digests or more finished with at least half of them at the first
    /// poll, none of them slow, and nothing failed or was retried: the batch was bound by round
    /// trips, not by the NAS. Narrow by two, down to [`REMOTE_MD5_CONCURRENCY`], when a tenth of
    /// them needed more than two polls, a digest failed, or a request was retried: the NAS, or the
    /// path to it, is the limit. Anything between holds the lanes where they are.
    fn adapt_md5_lanes(&self, failed_digests: usize) {
        let floor = &self.floor;
        let done = floor.md5_window_done.swap(0, Ordering::AcqRel);
        let first_poll = floor.md5_window_first_poll.swap(0, Ordering::AcqRel);
        let slow = floor.md5_window_slow.swap(0, Ordering::AcqRel);
        let retries = self.counters.retries.load(Ordering::Acquire);
        let retried =
            retries.saturating_sub(floor.md5_retries_seen.swap(retries, Ordering::AcqRel));
        let lanes = floor.md5_lanes.load(Ordering::Acquire);
        let strained = failed_digests > 0 || retried > 0 || slow * 10 > done.max(1);
        let next = if strained {
            lanes.saturating_sub(2).max(REMOTE_MD5_CONCURRENCY)
        } else if done >= REMOTE_MD5_ADAPT_SAMPLE && slow == 0 && first_poll * 2 >= done {
            (lanes + 2).min(REMOTE_MD5_MAX_CONCURRENCY)
        } else {
            lanes
        };
        if next == lanes {
            return;
        }
        floor.md5_lanes.store(next, Ordering::Release);
        self.md5_tasks.set_capacity(next);
        let counter = if next > lanes {
            &floor.md5_lanes_widened
        } else {
            &floor.md5_lanes_narrowed
        };
        counter.fetch_add(1, Ordering::AcqRel);
    }

    fn count_retry(&self) {
        self.counters.retries.fetch_add(1, Ordering::AcqRel);
    }

    /// Touch the session with the cheapest request File Station answers, re-authenticating if DSM
    /// says it expired.
    ///
    /// Best effort by design: a failed touch is not a failed run. The request that actually needs
    /// the session goes through the same recovery and reports its own error.
    ///
    /// Skipped, and counted, when a real request was answered within the last
    /// `SESSION_RECENT_ACTIVITY`: that answer is the proof this touch exists to obtain, and DSM's
    /// idle timer (minutes) is not what a minute-old session is at risk from. A client that has
    /// made no request yet (a borrowed session, a fresh login that nothing has used) always touches.
    pub fn touch_session(&self) {
        if self.floor.recently_answered(SESSION_RECENT_ACTIVITY) {
            self.floor.touches_skipped.fetch_add(1, Ordering::AcqRel);
            return;
        }
        match self.with_session_recovery(|| self.confirm_file_station_session()) {
            Ok(()) | Err(Error::Cancelled) => {}
            // Counted, and visible request by request through the observer.
            Err(_) => {
                self.counters
                    .keepalive_failures
                    .fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    /// Run `work` while touching the session every `interval`.
    ///
    /// For the long local phases (whole-tree hashing before planning, fingerprint promotion before
    /// execution) that send DSM nothing for hours on a large first sync. DSM's idle timer expired
    /// the session underneath them, the first request after the phase failed, and the next run
    /// hashed everything again and failed the same way.
    pub fn keep_session_alive_while<T>(&self, interval: Duration, work: impl FnOnce() -> T) -> T {
        if self.current_session().is_none() {
            return work();
        }
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        thread::scope(|scope| {
            scope.spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    stopped.recv_timeout(interval)
                {
                    self.touch_session();
                }
            });
            let result = work();
            drop(stop);
            result
        })
    }

    fn observe(&self, observation: ApiObservation) {
        if let Some(observer) = &self.observer {
            observer(observation);
        }
    }

    /// Report which session channels a request carries.
    ///
    /// The header half mirrors what `with_blocking_session_headers` and
    /// `with_async_session_headers` attach, derived from session state rather than by changing
    /// their signatures. The field half reads form-field **names** only; no value is inspected.
    fn session_transport(&self, fields: &[(String, String)]) -> SessionTransport {
        let session = self.current_session();
        let session = session.as_ref();
        SessionTransport {
            cookie_header: session.is_some(),
            syno_token_header: session.is_some_and(|session| session.syno_token.is_some()),
            sid_field: fields.iter().any(|(name, _)| name == "_sid"),
            syno_token_field: fields.iter().any(|(name, _)| name == "SynoToken"),
        }
    }

    /// The limit this client is pacing uploads against, or `None` when unlimited. This exists so
    /// callers can prove the configured rate actually reached the client instead of being
    /// dropped on the way.
    #[must_use]
    pub fn max_upload_rate(&self) -> Option<u64> {
        self.upload_rate_limit.as_ref().map(|bucket| {
            bucket
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .bytes_per_second
        })
    }

    /// The least time an upload of `size` bytes can take under the rate cap, or `None` without one.
    ///
    /// A lower bound: one bucket (a second of traffic) is available at once, and peers sharing
    /// the cap only make it longer. A plan can compare it against [`Self::upload_timeout`] before
    /// anything is sent.
    #[must_use]
    pub fn minimum_upload_duration(&self, size: u64) -> Option<Duration> {
        let rate = self.max_upload_rate()?.max(1);
        Some(Duration::from_secs(size.saturating_sub(rate) / rate))
    }

    /// How long one upload attempt may go without progress, and wait for DSM's answer after its
    /// last byte (`--timeout`). Not a total deadline any more; see `UploadBounds`.
    #[must_use]
    pub fn upload_timeout(&self) -> Duration {
        self.upload_timeout
    }

    pub fn require_delete_api(&self) -> Result<()> {
        self.validate_api("SYNO.FileStation.Delete", 2)
    }

    pub fn require_content_api(&self) -> Result<()> {
        self.validate_api("SYNO.FileStation.MD5", 2)
    }

    /// Require the File Station Download API used for complete MD5/CRC32/SHA-256 fingerprints.
    ///
    /// [`Self::require_content_api`] retains its original MD5 capability contract for existing
    /// library callers; new content-mode execution must use this stronger gate.
    pub fn require_content_fingerprint_api(&self) -> Result<()> {
        self.validate_api("SYNO.FileStation.Download", 2)
    }

    pub fn supports_server_copy(&self) -> bool {
        self.validate_api("SYNO.FileStation.CopyMove", 3).is_ok()
    }

    /// File Station's server-side MD5 of the selected files, returning each file it could not
    /// produce one for instead of failing on the first. MD5 only: nothing is downloaded.
    pub fn populate_remote_content_md5_deferring(
        &self,
        inventory: &mut RemoteInventory,
        selected_relative_paths: &BTreeSet<String>,
        cancellation: &CancellationToken,
    ) -> Result<Vec<(String, Error)>> {
        self.populate_remote_content_md5_with(
            inventory,
            selected_relative_paths,
            DigestFailure::DeferFile,
            cancellation,
        )
    }

    pub fn populate_remote_content_md5(
        &self,
        inventory: &mut RemoteInventory,
        selected_relative_paths: &BTreeSet<String>,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        self.populate_remote_content_md5_with(
            inventory,
            selected_relative_paths,
            DigestFailure::FailRun,
            cancellation,
        )
        .map(|_| ())
    }

    fn populate_remote_content_md5_with(
        &self,
        inventory: &mut RemoteInventory,
        selected_relative_paths: &BTreeSet<String>,
        failure: DigestFailure,
        cancellation: &CancellationToken,
    ) -> Result<Vec<(String, Error)>> {
        self.require_content_api()?;
        let mut deferred = Vec::new();
        let mut breaker = DigestBreaker::default();
        let mut selection = selected_relative_paths.iter();
        loop {
            cancellation.check()?;
            // One bounded batch at a time -- see [`REMOTE_MD5_BATCH`]. The relative path in each
            // pair is borrowed from the caller's selection rather than from the inventory, so the
            // batch outlives the immutable borrow taken to read each entry and the digests can be
            // written straight back without walking the set a second time.
            let mut batch: Vec<(&str, String)> = Vec::new();
            for relative in selection.by_ref() {
                let entry = inventory.entries.get(relative.as_str()).ok_or_else(|| {
                    Error::Message(format!(
                        "remote content selection referenced missing inventory path {relative:?}"
                    ))
                })?;
                if entry.kind != EntryKind::File {
                    return Err(Error::Message(format!(
                        "remote content selection referenced non-file path {relative:?}"
                    )));
                }
                batch.push((relative.as_str(), entry.remote_path.clone()));
                if batch.len() == REMOTE_MD5_BATCH {
                    break;
                }
            }
            if batch.is_empty() {
                return Ok(deferred);
            }
            let digests = self.remote_content_md5_batch(&batch, failure, cancellation)?;
            self.adapt_md5_lanes(digests.iter().filter(|digest| digest.is_err()).count());
            for ((relative, _), digest) in batch.iter().zip(digests) {
                match digest {
                    Ok((digest, started_at_nas)) => {
                        breaker.succeeded();
                        if let Some(entry) = inventory.entries.get_mut(*relative) {
                            entry.content_md5 = Some(digest);
                            entry.digest_nas_time = started_at_nas;
                        }
                    }
                    Err(error) => {
                        breaker.failed(relative, &error)?;
                        deferred.push(((*relative).to_owned(), error));
                    }
                }
            }
        }
    }

    /// Compute one bounded batch of digests, keeping [`REMOTE_MD5_CONCURRENCY`] tasks in flight.
    ///
    /// Returns them in batch order. The concurrency is a scheduling detail and not a semantic one:
    /// each digest is produced by exactly the same [`Self::remote_content_md5`] the serial path
    /// used.
    ///
    /// Under [`DigestFailure::FailRun`] the first failure is the batch's answer, and it ends the
    /// batch *now*: the peers' in-flight tasks are stopped through a batch-scoped cancellation
    /// rather than polled to completion, so a failure no longer waits for the slowest file in the
    /// batch to finish a digest nobody will read. Under [`DigestFailure::DeferFile`] each file's
    /// outcome is its own and only cancellation ends the batch.
    ///
    /// The calling thread is one of the workers. A helper that cannot be spawned therefore costs
    /// parallelism and never correctness -- with none of them spawned this drains the batch exactly
    /// as one file at a time, which is what makes the fallback on a memory-pressed NAS the old
    /// behaviour rather than a failure.
    fn remote_content_md5_batch(
        &self,
        batch: &[(&str, String)],
        failure: DigestFailure,
        cancellation: &CancellationToken,
    ) -> Result<Vec<Result<DatedDigest>>> {
        let batch_cancellation = cancellation.child();
        let cursor = AtomicUsize::new(0);
        let collected: Mutex<Vec<Option<Result<DatedDigest>>>> =
            Mutex::new((0..batch.len()).map(|_| None).collect());
        let first_error: Mutex<Option<Error>> = Mutex::new(None);

        let drain = || {
            loop {
                if batch_cancellation.is_cancelled() {
                    return;
                }
                let index = cursor.fetch_add(1, Ordering::AcqRel);
                let Some((_, remote_path)) = batch.get(index) else {
                    return;
                };
                let result = self.remote_content_md5_dated(remote_path, &batch_cancellation);
                let fatal = match &result {
                    Ok(_) => false,
                    // A peer abandoned the batch; this is not the file's answer.
                    Err(Error::Cancelled) if !cancellation.is_cancelled() => return,
                    Err(Error::Cancelled) => true,
                    Err(error) => {
                        failure == DigestFailure::FailRun
                            || self.digest_failure_scope(error) == DigestScope::Run
                    }
                };
                let result = result.map_err(|error| naming_remote_file(error, remote_path));
                if fatal {
                    if let Err(error) = result {
                        let mut reported =
                            first_error.lock().unwrap_or_else(PoisonError::into_inner);
                        if reported.is_none() {
                            *reported = Some(error);
                        }
                    }
                    batch_cancellation.cancel();
                    return;
                }
                let mut slots = collected.lock().unwrap_or_else(PoisonError::into_inner);
                // The index came from the cursor, so it is in range and claimed by this worker
                // alone. The lock is held only to write one slot, never across a request.
                if let Some(slot) = slots.get_mut(index) {
                    *slot = Some(result);
                }
            }
        };

        let workers = self
            .floor
            .md5_lanes
            .load(Ordering::Acquire)
            .min(batch.len());
        if workers <= 1 {
            drain();
        } else {
            thread::scope(|scope| {
                for index in 1..workers {
                    let _ = thread::Builder::new()
                        .name(format!("sdsync-md5-{index}"))
                        .spawn_scoped(scope, drain);
                }
                drain();
            });
        }

        if let Some(error) = first_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            return Err(error);
        }
        cancellation.check()?;
        collected
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .into_iter()
            .map(|digest| {
                digest.ok_or_else(|| {
                    Error::Message(
                        "remote MD5 batch finished without a digest for every selected file"
                            .to_owned(),
                    )
                })
            })
            .collect()
    }

    /// Ask File Station for one file's MD5, computed on the NAS.
    ///
    /// Both requests go through the retry predicate, which is what keeps a batch from being
    /// abandoned for a transient fault. A digest batch stops claiming work the moment one file
    /// fails (see [`Self::populate_remote_content_md5`]), so before this a single 502 from a
    /// reverse proxy on a single poll failed the comparison pass for a whole batch of up to
    /// 32 files and aborted the sync — on a flaky link, the dominant failure mode, a retry of an
    /// idempotent read away from being invisible.
    ///
    /// `start` is retried as well as `status`. It is not literally idempotent — a retry whose
    /// predecessor actually reached DSM leaves a second digest task running, whose id this process
    /// never learns and therefore never stops. That cost is bounded and read-only: the task reads
    /// one file and ends. Abandoning a 32-file comparison batch instead is neither.
    ///
    /// Non-retryable failures keep their existing meaning exactly: a DSM error code outside
    /// `retryable` still fails the file, and still abandons the batch.
    pub fn remote_content_md5(
        &self,
        remote_path: &str,
        cancellation: &CancellationToken,
    ) -> Result<ContentMd5> {
        self.remote_content_md5_dated(remote_path, cancellation)
            .map(|(digest, _)| digest)
    }

    /// [`Self::remote_content_md5`], also returning the NAS clock from the HTTP `Date` of the
    /// `MD5.start` answer, when there was a parseable one.
    ///
    /// DSM reads the file only after it has accepted the task, so a write whose change time is
    /// at least the NAS racy window (60 s, `NAS_WINDOW_SECONDS`) before that clock is in the
    /// digest, provided the clock is one this host's clock bounds (20 s,
    /// `NAS_CLOCK_TOLERANCE_SECONDS`). That is the remote half of the
    /// verified-pair racy rule (perf-design §2.4 condition 5).
    pub fn remote_content_md5_dated(
        &self,
        remote_path: &str,
        cancellation: &CancellationToken,
    ) -> Result<(ContentMd5, Option<i64>)> {
        self.require_content_api()?;
        cancellation.check()?;
        let _slot = self.md5_tasks.acquire(cancellation)?;
        let deadline = Instant::now()
            .checked_add(self.operation_timeout)
            .ok_or_else(|| Error::Message("operation timeout is too large".to_owned()))?;
        let (task, started_at_nas): (Option<TaskStartData>, Option<i64>) = self
            .call_bounded_with_retry_dated(
                "SYNO.FileStation.MD5",
                2,
                "start",
                vec![pair("file_path", json_string(remote_path)?)],
                self.control_timeout,
            )?;
        let task = task.ok_or_else(|| Error::InvalidResponse {
            operation: "SYNO.FileStation.MD5.start".to_owned(),
            message: "successful response contained no task ID".to_owned(),
        })?;
        validate_task_id(&task.taskid, "SYNO.FileStation.MD5.start")?;

        let mut poll_interval = REMOTE_MD5_FIRST_POLL_INTERVAL;
        let mut polls = 0_usize;
        loop {
            if cancellation.is_cancelled() {
                self.stop_task("SYNO.FileStation.MD5", 2, &task.taskid);
                return Err(Error::Cancelled);
            }
            if Instant::now() >= deadline {
                self.stop_task("SYNO.FileStation.MD5", 2, &task.taskid);
                return Err(Error::OperationTimedOut {
                    operation: "remote MD5 calculation",
                });
            }
            polls += 1;
            let request_timeout = self
                .control_timeout
                .min(deadline.saturating_duration_since(Instant::now()));
            let status: Md5StatusData = match self.call_bounded_with_retry(
                "SYNO.FileStation.MD5",
                2,
                "status",
                vec![pair("taskid", json_string(&task.taskid)?)],
                request_timeout,
            ) {
                Ok(Some(status)) => status,
                Ok(None) => {
                    self.stop_task("SYNO.FileStation.MD5", 2, &task.taskid);
                    return Err(Error::InvalidResponse {
                        operation: "SYNO.FileStation.MD5.status".to_owned(),
                        message: "successful response contained no task status".to_owned(),
                    });
                }
                Err(error) => {
                    self.stop_task("SYNO.FileStation.MD5", 2, &task.taskid);
                    return Err(error);
                }
            };
            if status.finished {
                let digest = status.md5.ok_or_else(|| Error::InvalidResponse {
                    operation: "SYNO.FileStation.MD5.status".to_owned(),
                    message: "finished task contained no MD5 digest".to_owned(),
                })?;
                let digest = ContentMd5::parse_hex(&digest)?;
                self.floor.note_md5_finished(polls);
                return Ok((digest, started_at_nas));
            }
            // Ramped rather than flat, because this is now on the hot path: one MD5 task per
            // file in the comparison set, issued serially. A flat 100 ms floor would add that
            // much to every file whose task is not already finished when first asked -- twenty
            // seconds across two hundred files -- which could make a change sold as "cheaper"
            // arrive as "slower", the one outcome worse than not making it. Starting short
            // answers a small file at the speed of the file; doubling to the old interval keeps
            // a large one from being polled thousands of times.
            if let Err(error) = sleep_cancellable(poll_interval, cancellation) {
                self.stop_task("SYNO.FileStation.MD5", 2, &task.taskid);
                return Err(error);
            }
            poll_interval = (poll_interval * 2).min(REMOTE_MD5_MAX_POLL_INTERVAL);
        }
    }

    /// Populate remote digests for a content-mode plan, choosing the cheapest source that is
    /// strong enough for what each digest will be used for.
    ///
    /// `comparison` entries only decide whether a file needs uploading, so they are answered by
    /// File Station's own MD5 calculation — the server reads its copy and returns a digest, with
    /// nothing transferred. `strong` entries authorise a deletion or a server-side copy, so they
    /// keep requiring a full MD5/CRC32/SHA-256 fingerprint, which File Station cannot produce and
    /// which therefore still costs a download.
    ///
    /// Splitting them is what makes content mode affordable on a NAS. The comparison set is the
    /// whole tree in the steady state and previously cost a full-tree HTTPS download on every
    /// scheduled run; the strong set is remote entries with no local counterpart, which is empty
    /// when nothing has changed. The expensive mechanism now serves only the set that is small.
    ///
    /// An entry named by both is fetched once, at the stronger of the two, because a strong
    /// fingerprint also satisfies a comparison.
    pub fn populate_remote_content_digests(
        &self,
        inventory: &mut RemoteInventory,
        comparison: &BTreeSet<String>,
        strong: &BTreeSet<String>,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        self.populate_remote_content_fingerprints(inventory, strong, cancellation)?;
        let comparison_only: BTreeSet<String> = comparison.difference(strong).cloned().collect();
        self.populate_remote_content_md5(inventory, &comparison_only, cancellation)
    }

    /// [`Self::populate_remote_content_digests`] for a run that can leave one file for later.
    ///
    /// A digest File Station could not produce for one file (an MD5 task that errored or timed
    /// out, a download that failed after its retries) is returned with its relative path, and
    /// that entry keeps no digest, instead of failing the whole run. The caller must then keep the
    /// path out of the plan entirely: without a digest it can neither be compared nor guard a
    /// deletion. Cancellation still ends the pass.
    pub fn populate_remote_content_digests_deferring(
        &self,
        inventory: &mut RemoteInventory,
        comparison: &BTreeSet<String>,
        strong: &BTreeSet<String>,
        cancellation: &CancellationToken,
    ) -> Result<Vec<(String, Error)>> {
        let mut deferred =
            self.populate_remote_content_fingerprints_deferring(inventory, strong, cancellation)?;
        let comparison_only: BTreeSet<String> = comparison.difference(strong).cloned().collect();
        deferred.extend(self.populate_remote_content_md5_with(
            inventory,
            &comparison_only,
            DigestFailure::DeferFile,
            cancellation,
        )?);
        Ok(deferred)
    }

    /// [`Self::populate_remote_content_fingerprints`], returning per-file failures instead of the
    /// first one. See [`Self::populate_remote_content_digests_deferring`].
    pub fn populate_remote_content_fingerprints_deferring(
        &self,
        inventory: &mut RemoteInventory,
        selected_relative_paths: &BTreeSet<String>,
        cancellation: &CancellationToken,
    ) -> Result<Vec<(String, Error)>> {
        self.require_content_fingerprint_api()?;
        let mut deferred = Vec::new();
        let mut breaker = DigestBreaker::default();
        for relative in selected_relative_paths {
            cancellation.check()?;
            let entry = inventory.entries.get_mut(relative).ok_or_else(|| {
                Error::Message(format!(
                    "remote content selection referenced missing inventory path {relative:?}"
                ))
            })?;
            if entry.kind != EntryKind::File {
                return Err(Error::Message(format!(
                    "remote content selection referenced non-file path {relative:?}"
                )));
            }
            match self.remote_content_fingerprint(&entry.remote_path, entry.size, cancellation) {
                Ok(fingerprint) => {
                    breaker.succeeded();
                    entry.content_md5 = Some(fingerprint);
                }
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(error) if self.digest_failure_scope(&error) != DigestScope::Run => {
                    let error = naming_remote_file(error, &entry.remote_path);
                    breaker.failed(relative, &error)?;
                    deferred.push((relative.clone(), error));
                }
                Err(error) => return Err(naming_remote_file(error, &entry.remote_path)),
            }
        }
        Ok(deferred)
    }

    /// Populate collision-resistant content fingerprints for the selected files.
    ///
    /// File Station exposes only MD5 as a server-side calculation, so a caller needing CRC32 and
    /// SHA-256 has no alternative to reading the bytes: this streams each selected remote file
    /// through the documented Download API and computes all three together without retaining the
    /// payload. Reachable and supported — it is what [`Self::populate_remote_content_digests`]
    /// uses for digests that guard a mutation — but it costs the file's size in transfer, so
    /// select for it deliberately.
    pub fn populate_remote_content_fingerprints(
        &self,
        inventory: &mut RemoteInventory,
        selected_relative_paths: &BTreeSet<String>,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        self.require_content_fingerprint_api()?;
        for relative in selected_relative_paths {
            cancellation.check()?;
            let entry = inventory.entries.get_mut(relative).ok_or_else(|| {
                Error::Message(format!(
                    "remote content selection referenced missing inventory path {relative:?}"
                ))
            })?;
            if entry.kind != EntryKind::File {
                return Err(Error::Message(format!(
                    "remote content selection referenced non-file path {relative:?}"
                )));
            }
            entry.content_md5 = Some(self.remote_content_fingerprint(
                &entry.remote_path,
                entry.size,
                cancellation,
            )?);
        }
        Ok(())
    }

    pub fn remote_content_fingerprint(
        &self,
        remote_path: &str,
        expected_size: u64,
        cancellation: &CancellationToken,
    ) -> Result<ContentMd5> {
        self.require_content_fingerprint_api()?;
        self.with_session_recovery(|| {
            self.remote_content_fingerprint_retrying(remote_path, expected_size, cancellation)
        })
    }

    fn remote_content_fingerprint_retrying(
        &self,
        remote_path: &str,
        expected_size: u64,
        cancellation: &CancellationToken,
    ) -> Result<ContentMd5> {
        for attempt in 0..=self.retries {
            cancellation.check()?;
            match self.remote_content_fingerprint_once(remote_path, expected_size, cancellation) {
                Err(error) if attempt < self.retries && retryable(&error) => {
                    self.count_retry();
                    retry_pause_cancellable(attempt, cancellation)?;
                }
                result => return result,
            }
        }
        unreachable!("retry loop always returns")
    }

    fn remote_content_fingerprint_once(
        &self,
        remote_path: &str,
        expected_size: u64,
        cancellation: &CancellationToken,
    ) -> Result<ContentMd5> {
        let fields = self.download_form_fields(remote_path)?;

        let url = self.api_url("SYNO.FileStation.Download")?;
        let request = self
            .with_async_session_headers(self.download_http.post(url))?
            .form(&*fields);
        // `form` has serialized its own request-body copy. Erase the caller-owned
        // SID/SynoToken strings before the potentially long streaming download.
        drop(fields);
        run_download_request(
            request,
            remote_path.to_owned(),
            expected_size,
            self.operation_timeout,
            cancellation.clone(),
        )
    }

    fn download_form_fields(&self, remote_path: &str) -> Result<Zeroizing<Vec<(String, String)>>> {
        let session = self.required_session()?;
        let mut fields = Zeroizing::new(vec![
            pair("api", "SYNO.FileStation.Download"),
            pair("version", "2"),
            pair("method", "download"),
            pair("path", json_array([remote_path])?),
            pair("mode", json_string("download")?),
            pair("_sid", session.sid.to_string()),
        ]);
        if let Some(token) = &session.syno_token {
            fields.push(pair("SynoToken", token.to_string()));
        }
        Ok(fields)
    }

    pub fn copy_file_verified(
        &self,
        root: &RemoteRoot,
        source_path: &str,
        destination_path: &str,
        expected_size: u64,
        expected: ContentMd5,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        self.validate_api("SYNO.FileStation.CopyMove", 3)
            .map_err(copy_start_error)?;
        validate_mutation_target(root, source_path)?;
        validate_mutation_target(root, destination_path)?;
        let (_, source_name) = parent_and_name(source_path)?;
        let (destination_parent, destination_name) = parent_and_name(destination_path)?;
        if source_name != destination_name || source_path == destination_path {
            return Err(Error::Message(
                "safe server-side copy requires different parents and an unchanged basename"
                    .to_owned(),
            ));
        }
        // A copy from the wrong source is not destructive, but it is wrong: no task is started,
        // and the caller's verified upload carries the file instead.
        if self.comma_ambiguity(source_path)?.is_some() {
            return Err(Error::ServerCopyNotStarted);
        }
        self.copy_move_task(
            source_path,
            destination_parent,
            destination_path,
            false,
            cancellation,
        )?;
        self.verify_remote_content(destination_path, expected_size, expected, cancellation)
    }

    /// Move a file into another folder, keeping its name, with File Station CopyMove
    /// (`remove_src`): a local move carried on the NAS instead of an upload.
    ///
    /// No `overwrite`: an existing entry at the destination refuses the move. The bytes are not
    /// read back: none crossed the wire, the caller proved them equal by File Station's MD5 before
    /// asking, and its own `getinfo` of both ends settles the outcome. A task that never started is
    /// [`Error::ServerCopyNotStarted`] and one DSM reports failed is [`Error::ServerCopyFailed`], as
    /// for a copy, so the caller can fall back to an upload while nothing has moved.
    pub fn move_file(
        &self,
        root: &RemoteRoot,
        source_path: &str,
        destination_folder: &str,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        self.validate_api("SYNO.FileStation.CopyMove", 3)
            .map_err(copy_start_error)?;
        validate_mutation_target(root, source_path)?;
        let (source_parent, source_name) = parent_and_name(source_path)?;
        let destination_path = format!("{destination_folder}/{source_name}");
        validate_mutation_target(root, &destination_path)?;
        if source_parent == destination_folder {
            return Err(Error::Message(
                "a server-side move requires a different folder; a rename carries the same folder"
                    .to_owned(),
            ));
        }
        // A move of the wrong source would destroy its name: no task is started, and the
        // caller's verified upload carries the file instead.
        if self.comma_ambiguity(source_path)?.is_some() {
            return Err(Error::ServerCopyNotStarted);
        }
        self.copy_move_task(
            source_path,
            destination_folder,
            &destination_path,
            true,
            cancellation,
        )
    }

    /// One CopyMove task, started once and polled until DSM reports it finished. `remove_src`
    /// makes it a move.
    fn copy_move_task(
        &self,
        source_path: &str,
        destination_parent: &str,
        destination_path: &str,
        remove_source: bool,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        cancellation.check()?;
        let deadline = Instant::now()
            .checked_add(self.operation_timeout)
            .ok_or_else(|| Error::Message("operation timeout is too large".to_owned()))?;

        // Session-recovered: DSM refusing the session created no task, so sending the start
        // again under a fresh session cannot leave a second copy running. Every other mutation
        // already re-authenticated; this one failed the run on an expiry (ADV-R-7).
        let task_result: Result<Option<TaskStartData>> = self.call_bounded_recovering(
            "SYNO.FileStation.CopyMove",
            3,
            "start",
            vec![
                pair("path", json_array([source_path])?),
                pair("dest_folder_path", json_string(destination_parent)?),
                pair("remove_src", if remove_source { "true" } else { "false" }),
                pair("accurate_progress", "false"),
            ],
            self.control_timeout,
        );
        let task: TaskStartData =
            task_result
                .map_err(copy_start_error)?
                .ok_or_else(|| Error::InvalidResponse {
                    operation: "SYNO.FileStation.CopyMove.start".to_owned(),
                    message: "successful response contained no task ID".to_owned(),
                })?;
        validate_task_id(&task.taskid, "SYNO.FileStation.CopyMove.start")?;

        let mut poll_interval = COPY_FIRST_POLL_INTERVAL;
        loop {
            if cancellation.is_cancelled() {
                self.stop_task("SYNO.FileStation.CopyMove", 3, &task.taskid);
                return Err(Error::Cancelled);
            }
            if Instant::now() >= deadline {
                self.stop_task("SYNO.FileStation.CopyMove", 3, &task.taskid);
                return Err(Error::OperationTimedOut {
                    operation: if remove_source {
                        "server-side file move"
                    } else {
                        "server-side file copy"
                    },
                });
            }
            let request_timeout = self
                .control_timeout
                .min(deadline.saturating_duration_since(Instant::now()));
            // Through the retry predicate, for the reason `remote_content_md5`'s polls are: one
            // 502 from a reverse proxy on one poll of a copy that is running perfectly well used
            // to stop the task and fail the whole run, after its pre-deletes and directory
            // creates had already been performed. `CopyMove.start` deliberately stays
            // single-attempt above — it is not idempotent, and a retried start whose predecessor
            // reached DSM leaves a second copy running.
            let status: TaskStatusData = match self.call_bounded_with_retry(
                "SYNO.FileStation.CopyMove",
                3,
                "status",
                vec![pair("taskid", json_string(&task.taskid)?)],
                request_timeout,
            ) {
                Ok(Some(status)) => status,
                Ok(None) => {
                    self.stop_task("SYNO.FileStation.CopyMove", 3, &task.taskid);
                    return Err(Error::InvalidResponse {
                        operation: "SYNO.FileStation.CopyMove.status".to_owned(),
                        message: "successful response contained no task status".to_owned(),
                    });
                }
                // DSM documents a failed copy as an error *code* on `status` (1000 copy failed,
                // 1002 destination error, 1003/1004 a name clash, 1006/1007 FAT32 limits), not
                // only as an `error` member of a finished status. The task has ended, so it is
                // not stopped, and the copy is deferred like any other failed copy rather than
                // failing the run after its pre-deletes and creates (ADV-R-3).
                Err(error) if copy_status_reports_failed_task(&error) => {
                    return Err(Error::ServerCopyFailed {
                        destination: destination_path.to_owned(),
                        detail: bounded_diagnostic_text(&error.to_string(), 256).0,
                    });
                }
                Err(error) => {
                    self.stop_task("SYNO.FileStation.CopyMove", 3, &task.taskid);
                    return Err(error);
                }
            };
            if status.finished {
                // A copy DSM finished *with an error* copied nothing usable, and the destination
                // may hold a partial file. Named for what it is: checked further on, it was reported
                // as a content mismatch, which sends an operator looking for corruption.
                if let Some(error) = status.error.filter(|error| !error.is_null()) {
                    return Err(Error::ServerCopyFailed {
                        destination: destination_path.to_owned(),
                        detail: bounded_diagnostic_text(&error.to_string(), 256).0,
                    });
                }
                break;
            }
            if let Err(error) = sleep_cancellable(poll_interval, cancellation) {
                self.stop_task("SYNO.FileStation.CopyMove", 3, &task.taskid);
                return Err(error);
            }
            poll_interval = next_copy_poll_interval(poll_interval);
        }
        Ok(())
    }

    /// Stop an abandoned server-side task, counting it when the stop cannot be confirmed.
    ///
    /// The caller is already returning a more important error, so the stop's own failure must not
    /// replace it; it is counted in [`TransportCounters::server_tasks_not_stopped`] instead.
    fn stop_task(&self, api: &'static str, version: u32, taskid: &str) {
        let stopped = json_string(taskid).and_then(|taskid| {
            self.call_bounded_recovering::<Value>(
                api,
                version,
                "stop",
                vec![pair("taskid", taskid)],
                STOP_REQUEST_TIMEOUT,
            )
        });
        if stopped.is_err() {
            self.counters
                .tasks_not_stopped
                .fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Prove a remote file holds expected content, by reading it back and hashing it.
    ///
    /// The strong path: one `getinfo` for the size, then the whole file streamed and hashed
    /// MD5/CRC32/SHA-256. Required wherever the evidence has to stand on its own — content this
    /// process never sent (a server-side copy) or a digest that authorises destroying data (a
    /// mirror deletion's guards, which demand [`ContentMd5::has_full_proof`]). For content this
    /// process just uploaded, use [`Self::verify_uploaded_content`] instead and do not pay for the
    /// bytes twice.
    pub fn verify_remote_content(
        &self,
        remote_path: &str,
        expected_size: u64,
        expected_md5: ContentMd5,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        if self.remote_content_matches(remote_path, expected_size, expected_md5, cancellation)? {
            Ok(())
        } else {
            Err(Error::ContentVerificationFailed(remote_path.to_owned()))
        }
    }

    /// Verify content this process just wrote, without transferring it back.
    ///
    /// **The evidence is MD5-only, plus the size, and that is deliberate.** The destination's size
    /// comes from one `getinfo` and its digest from File Station's own server-side MD5, so nothing
    /// crosses the wire but two short control responses.
    ///
    /// Why that is sufficient here and nowhere else. The claim being checked is narrow: *the bytes
    /// DSM now holds at this path are the bytes this process sent moments ago.* The expected digest
    /// is not a stored value of unknown provenance — the upload path re-hashes the source
    /// file immediately before this runs and fails the upload if it changed, so the comparison is
    /// against a digest computed from the very bytes that went onto the wire. What is left to
    /// detect is a truncated, reordered or corrupted transfer, and a digest over the whole file
    /// detects exactly that. An adversary who can substitute content colliding with MD5 under a
    /// digest the server computes on its own copy is not excluded by downloading either: the
    /// download comes from the same server, over the same session.
    ///
    /// What this replaces. Every successful upload used to be verified by downloading the file back
    /// in full and hashing it three ways, in *every* compare mode — a 1 GB `--compare metadata`
    /// sync moved 2 GB over the wire and ran a full SHA-256 pass over the second gigabyte, for
    /// strength that mode never asked for and that no later step consumed. On a two-core NAS that
    /// was the single largest avoidable cost an upload had.
    ///
    /// The round trips go from two to three (`getinfo`, `MD5.start`, `MD5.status`); the transferred
    /// bytes go from the size of the file to none of it.
    pub fn verify_uploaded_content(
        &self,
        remote_path: &str,
        expected_size: u64,
        expected_md5: ContentMd5,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        if self.uploaded_content_matches(remote_path, expected_size, expected_md5, cancellation)? {
            Ok(())
        } else {
            Err(Error::ContentVerificationFailed(remote_path.to_owned()))
        }
    }

    /// The same check as [`Self::verify_uploaded_content`], reported as a boolean.
    ///
    /// Used by the upload retry path, which asks "did the previous attempt land after all?" and
    /// must be able to answer "no" without that being an error.
    fn uploaded_content_matches(
        &self,
        remote_path: &str,
        expected_size: u64,
        expected_md5: ContentMd5,
        cancellation: &CancellationToken,
    ) -> Result<bool> {
        cancellation.check()?;
        let Some(facts) = self.remote_file_facts(remote_path)? else {
            return Ok(false);
        };
        if facts.size != expected_size {
            return Ok(false);
        }
        self.uploaded_digest_matches(remote_path, expected_size, expected_md5, cancellation)
    }

    /// Whether an upload attempt that failed in transport landed anyway, holding these bytes *and*
    /// the modification time it sent.
    ///
    /// The retry path's question. Size and digest alone answered it for a re-upload of identical
    /// content whose only change was its modification time: the old copy matched, the upload was
    /// credited, and the NAS kept the old time, so the next run uploaded it again (ADV-R-11). A
    /// time that does not agree is therefore "no", and the attempt is sent again. When it does
    /// agree, the time is recorded exactly as the success path records it.
    fn earlier_attempt_landed(
        &self,
        local: &LocalEntry,
        remote_file: &str,
        expected_md5: ContentMd5,
        cancellation: &CancellationToken,
    ) -> Result<bool> {
        cancellation.check()?;
        let Some(facts) = self.remote_file_facts(remote_file)? else {
            return Ok(false);
        };
        // A DSM that reports no modification time cannot refute the one sent; see
        // `note_uploaded_mtime`.
        let sent_time_kept = facts
            .mtime_seconds
            .is_none_or(|reported| crate::plan::mtimes_agree(local.mtime_ms, reported));
        if facts.size != local.size || !sent_time_kept {
            return Ok(false);
        }
        if !self.uploaded_digest_matches(remote_file, local.size, expected_md5, cancellation)? {
            return Ok(false);
        }
        self.note_uploaded_mtime(local, facts.mtime_seconds);
        Ok(true)
    }

    /// The digest half of [`Self::uploaded_content_matches`], for a caller that has already
    /// confirmed the destination's length from its own `getinfo`.
    ///
    /// Split out so the upload post-condition pays for one `getinfo` rather than two: it needs the
    /// size and the modification time from that response anyway.
    fn uploaded_digest_matches(
        &self,
        remote_path: &str,
        expected_size: u64,
        expected_md5: ContentMd5,
        cancellation: &CancellationToken,
    ) -> Result<bool> {
        cancellation.check()?;
        // A DSM that does not offer the MD5 API reads the bytes back, exactly as every upload used
        // to. Verification is not the place to turn a working configuration into a hard failure
        // over an optimisation: before this the upload path needed only Upload and Download, and a
        // unit that has no server-side digest would otherwise fail every upload it completed.
        if self.require_content_api().is_err() {
            if !expected_md5.has_full_proof() {
                return Ok(false);
            }
            let actual =
                self.remote_content_fingerprint(remote_path, expected_size, cancellation)?;
            return Ok(content_evidence_matches(expected_md5, actual));
        }
        let actual = self.remote_content_md5(remote_path, cancellation)?;
        // `md5_matches` rather than `content_evidence_matches`: File Station computes only MD5, so
        // requiring strong proof of both sides here would always be false. See the doc above for
        // why MD5 is the right standard of proof for bytes this process wrote itself.
        Ok(expected_md5.md5_matches(&actual))
    }

    /// Re-read one path immediately before a mutation and require its metadata to match the
    /// inventory snapshot. File content, when required, is proved separately through the complete
    /// streamed fingerprint (or the explicit legacy MD5 helper).
    ///
    /// The read is retried on a transient failure like every other read (ADV3-P-2). That does not
    /// widen the window between the check and the mutation: each attempt is a fresh request, a
    /// timed-out attempt's connection is dropped so its late answer is never read, and the answer
    /// accepted is the current state, read just before the mutation exactly as a single attempt
    /// would be. `get_info_with_retry` still requires one result naming exactly this path.
    pub fn verify_remote_metadata_snapshot(
        &self,
        remote_path: &str,
        expected_kind: EntryKind,
        expected_size: u64,
        expected_mtime_seconds: i64,
        require_mtime: bool,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        cancellation.check()?;
        let item = match self.get_info_with_retry(remote_path, true) {
            Ok(item) => item,
            Err(error) if error.api_code() == Some(408) => {
                return Err(Error::RemoteSnapshotChanged(remote_path.to_owned()));
            }
            Err(error) => return Err(error),
        };
        let actual_kind = if item.isdir {
            EntryKind::Directory
        } else {
            EntryKind::File
        };
        if actual_kind != expected_kind {
            return Err(Error::RemoteSnapshotChanged(remote_path.to_owned()));
        }
        let additional = item.additional.unwrap_or_default();
        let (actual_size, actual_mtime_seconds) =
            file_metadata("SYNO.FileStation.List.getinfo", actual_kind, &additional)?;
        if actual_size != expected_size
            || (require_mtime && actual_mtime_seconds != expected_mtime_seconds)
        {
            return Err(Error::RemoteSnapshotChanged(remote_path.to_owned()));
        }
        cancellation.check()?;
        Ok(())
    }

    fn remote_content_matches(
        &self,
        remote_path: &str,
        expected_size: u64,
        expected_md5: ContentMd5,
        cancellation: &CancellationToken,
    ) -> Result<bool> {
        cancellation.check()?;
        if !expected_md5.has_full_proof() {
            return Ok(false);
        }
        let Some(actual_size) = self.remote_file_size(remote_path)? else {
            return Ok(false);
        };
        if actual_size != expected_size {
            return Ok(false);
        }
        let actual = self.remote_content_fingerprint(remote_path, expected_size, cancellation)?;
        Ok(content_evidence_matches(expected_md5, actual))
    }

    fn remote_file_size(&self, remote_path: &str) -> Result<Option<u64>> {
        Ok(self.remote_file_facts(remote_path)?.map(|facts| facts.size))
    }

    /// What one `getinfo` can say about a remote file: its length, and the modification time DSM
    /// reports for it.
    ///
    /// `None` means there is no file at that path — either absent (`408`) or a directory. The size
    /// is required, and a response without one is a malformed response rather than a zero-length
    /// file: coercing it would let a truncated upload pass a size check. The modification time is
    /// optional because nothing fails on it; it exists so a caller can ask whether DSM kept the
    /// `mtime` an upload sent, and a DSM that omits the field simply does not answer that question.
    ///
    /// Retried on a transient failure: one 502 from a proxy after an upload landed failed the
    /// run, stopped every peer and reported nothing uploaded (ADV3-P-2). A retried read is a fresh
    /// request answered with the current state; see [`Self::verify_remote_metadata_snapshot`].
    fn remote_file_facts(&self, remote_path: &str) -> Result<Option<RemoteFileFacts>> {
        let item = match self.get_info_with_retry(remote_path, true) {
            Ok(item) => item,
            Err(error) if error.api_code() == Some(408) => return Ok(None),
            Err(error) => return Err(error),
        };
        if item.isdir {
            return Ok(None);
        }
        let additional = item.additional.unwrap_or_default();
        let size = additional.size.ok_or_else(|| Error::InvalidResponse {
            operation: "SYNO.FileStation.List.getinfo".to_owned(),
            message: "file information contained no byte size".to_owned(),
        })?;
        Ok(Some(RemoteFileFacts {
            size,
            mtime_seconds: additional.time.as_ref().and_then(|time| time.mtime),
        }))
    }

    /// True once this run saw DSM report a modification time for an uploaded file that is not the
    /// one the upload sent.
    ///
    /// Latched, not counted: the question is whether this destination honours the `mtime` field at
    /// all, and one file answers it for every file. Shared with every worker clone of this client.
    ///
    /// The consequence is worth stating where a caller reports it. `Upload` carries `mtime` and
    /// every later comparison reads the remote modification time back, so a DSM that ignores the
    /// field makes `metadata` and `content` comparison report `MtimeDiffers` for files that are
    /// identical — the whole tree is re-uploaded on every run, and post-run reconciliation cannot
    /// converge. The upload itself is not failed over it: the bytes did land, and the size and
    /// digest checks proved it.
    pub fn remote_mtime_unhonoured(&self) -> bool {
        self.remote_mtime_unhonoured_count() > 0
    }

    /// How many uploads this run saw DSM keep a modification time outside the tolerance of the one
    /// sent. See [`Self::remote_mtime_unhonoured`].
    pub fn remote_mtime_unhonoured_count(&self) -> usize {
        self.remote_mtime_unhonoured.load(Ordering::Acquire)
    }

    /// What occupies `remote_path` right now, from one `getinfo`.
    ///
    /// The precondition an overwriting upload checks immediately before it sends: the plan was
    /// derived from an inventory that may be hours old, and `Upload` with `overwrite=true` replaces
    /// whatever is there now without asking. Retried like any idempotent read.
    pub fn remote_path_state(&self, remote_path: &str) -> Result<RemotePathState> {
        path_state_of(self.get_info(remote_path))
    }

    /// [`Self::remote_path_state`] of several paths, in one multi-path `getinfo` where DSM takes
    /// one (a move's source and destination), in their order.
    pub fn remote_path_states(&self, remote_paths: &[String]) -> Result<Vec<RemotePathState>> {
        let mut states = self
            .get_info_many(remote_paths)?
            .into_iter()
            .map(path_state_of)
            .collect::<Result<Vec<_>>>()?;
        // The serial form stops after the first path it could not read, an absent one included:
        // the rest are asked one by one.
        for remote_path in remote_paths.iter().skip(states.len()) {
            states.push(self.remote_path_state(remote_path)?);
        }
        Ok(states)
    }

    /// The post-condition of an upload, taken from exactly one `getinfo`.
    ///
    /// Unconditional, and that is the point. DSM answering `success: true` is a statement about
    /// the request, not about the bytes: a reverse proxy that truncated the body, or a response
    /// fabricated or replayed by an intermediary, produces the same `success`. Before this, an
    /// entry carrying no digest was verified by nothing at all — the whole post-condition sat
    /// inside `if let Some(expected) = local.content_md5`, so a caller building a `LocalEntry` of
    /// its own (every field is public) and calling [`Self::upload_observed`] had "DSM said yes" as
    /// its only evidence that a file exists at the destination.
    ///
    /// The length is checked always. The digest is checked when the entry carries one, against the
    /// server's own MD5 rather than by reading the bytes back; see
    /// [`Self::verify_uploaded_content`] for why that is the right standard of proof here. So a
    /// digest-less entry gets size-only proof, which is weaker but is no longer nothing, and costs
    /// the one request the digest path already pays for.
    fn verify_upload_landed(
        &self,
        local: &LocalEntry,
        remote_file: &str,
        streamed: Option<&Mutex<StreamedBody>>,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        cancellation.check()?;
        // The bytes that went onto the wire are checked against the planned fingerprint *first*,
        // so a source that changed under the transfer is reported without spending a request on a
        // destination whose state no longer matters — and so `expected` is known to describe what
        // was sent before the destination is compared against it (see `verify_uploaded_content`).
        //
        // This used to re-read and re-hash the whole source file here. The reader already has every
        // byte in hand, so hashing as it streams costs nothing and answers a strictly better
        // question: not "does the file on disk still hash to the planned fingerprint" — which a
        // same-size edit inside one clock second could satisfy while different bytes were sent —
        // but "did the bytes this attempt sent hash to it". The length is compared too, because a
        // body the transport abandoned part-way would otherwise hash to a prefix nobody asked about.
        let expected = match (local.content_md5, streamed) {
            (Some(expected), Some(streamed)) => {
                let streamed = streamed.lock().unwrap_or_else(PoisonError::into_inner);
                if streamed.bytes != local.size
                    || !content_evidence_matches(expected, streamed.hasher.fingerprint())
                {
                    return Err(Error::SourceChanged(local.full_path.clone()));
                }
                Some(expected)
            }
            // A digest with no accumulator cannot happen on this path -- they are created from the
            // same `Option` -- but falling back to a re-read is the answer that stays correct if a
            // later caller separates them, rather than silently skipping the comparison.
            (Some(expected), None) => {
                let actual_local = crate::local::hash_file_snapshot(local, cancellation)?;
                if !content_evidence_matches(expected, actual_local) {
                    return Err(Error::SourceChanged(local.full_path.clone()));
                }
                Some(expected)
            }
            (None, _) => None,
        };
        let Some(facts) = self.remote_file_facts(remote_file)? else {
            return Err(Error::ContentVerificationFailed(remote_file.to_owned()));
        };
        if facts.size != local.size {
            return Err(Error::ContentVerificationFailed(remote_file.to_owned()));
        }
        self.note_uploaded_mtime(local, facts.mtime_seconds);
        if let Some(expected) = expected
            && !self.uploaded_digest_matches(remote_file, local.size, expected, cancellation)?
        {
            return Err(Error::ContentVerificationFailed(remote_file.to_owned()));
        }
        Ok(())
    }

    /// Record whether DSM kept the modification time this upload sent.
    ///
    /// Compared at whole-second resolution because that is the resolution File Station reports,
    /// and against the same `div_euclid` the planner uses, so the comparison here and the
    /// comparison that decides re-upload cannot disagree. A DSM that reported no modification
    /// time answers nothing and latches nothing.
    fn note_uploaded_mtime(&self, local: &LocalEntry, reported: Option<i64>) {
        if let Some(reported) = reported
            && !crate::plan::mtimes_agree(local.mtime_ms, reported)
        {
            self.remote_mtime_unhonoured.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub fn login(&mut self, username: &str, password: &str, otp: Option<&str>) -> Result<()> {
        self.login_negotiating_syno_token(username, password, otp, true)
    }

    /// Log in without asking DSM for a `SynoToken`.
    ///
    /// `enable_syno_token=yes` is what turns a login into the browser-style, cookie-and-header
    /// session DSM's own web UI uses, and a session created that way may be one DSM will not
    /// resolve from the `_sid` request parameter its guide documents. Establishing a second
    /// session without the flag is the only way to tell "this DSM rejects the parameter path"
    /// from "this DSM rejects the parameter path *for token-bound sessions*".
    ///
    /// Diagnostic use only. The session this produces has no `SynoToken`, so it cannot carry the
    /// header channel, and the caller is responsible for logging it out.
    pub fn login_without_syno_token(
        &mut self,
        username: &str,
        password: &str,
        otp: Option<&str>,
    ) -> Result<()> {
        self.login_negotiating_syno_token(username, password, otp, false)
    }

    fn login_negotiating_syno_token(
        &mut self,
        username: &str,
        password: &str,
        otp: Option<&str>,
        enable_syno_token: bool,
    ) -> Result<()> {
        // A failed re-login must never leave an older session usable. Replaced rather than
        // cleared through the shared slot: clones that still hold the old session keep it.
        self.session = Arc::new(RwLock::new(None));
        let spec = self.required_spec("SYNO.API.Auth")?;
        let auth_version = 6_u32.min(spec.max_version);
        if auth_version < 3 || auth_version < spec.min_version {
            return Err(Error::UnsupportedApiVersion {
                api: "SYNO.API.Auth".to_owned(),
                version: 6,
                min: spec.min_version,
                max: spec.max_version,
            });
        }

        let mut fields = vec![
            pair("api", "SYNO.API.Auth"),
            pair("version", auth_version.to_string()),
            pair("method", "login"),
            pair("account", username),
            pair("passwd", password),
            pair("session", "FileStation"),
            pair("format", "sid"),
        ];
        if auth_version >= 6 && enable_syno_token {
            fields.push(pair("enable_syno_token", "yes"));
        }
        if let Some(code) = otp {
            fields.push(pair("otp_code", code));
        }

        let url = self.api_url("SYNO.API.Auth")?;
        // The login response is the only place `Set-Cookie` can be observed, and whether the
        // server set one is exactly what distinguishes a session DSM expects us to carry in a
        // cookie from one it expects only in the `_sid` field.
        //
        // Tried again, within the retry budget, only where DSM never saw the credentials: a
        // connection that was never made, or a proxy that answered 502/503/504 for a backend it
        // could not reach (ADV3-P-9). Never a timeout, and never a DSM answer, so a refused
        // password cannot count twice towards DSM's auto-block.
        let fields = Zeroizing::new(fields);
        let max_attempts = self.retries.saturating_add(1);
        let mut attempt = 0_u32;
        let (sent, facts) = loop {
            let mut facts = ResponseFacts::default();
            let sent = self.send_attempt::<LoginData>(
                url.clone(),
                fields.to_vec(),
                AttemptContext {
                    attempt: attempt.saturating_add(1),
                    max_attempts,
                    ..AttemptContext::single(
                        "SYNO.API.Auth",
                        auth_version,
                        "login",
                        self.control_timeout,
                    )
                },
                &mut facts,
            );
            match sent {
                Err(error) if attempt < self.retries && login_retryable(&error) => {
                    self.count_retry();
                    retry_pause_cancellable(attempt, &self.cancellation)?;
                    attempt = attempt.saturating_add(1);
                }
                sent => break (sent, facts),
            }
        };
        let data: LoginData = sent?.ok_or_else(|| Error::InvalidResponse {
            operation: "SYNO.API.Auth.login".to_owned(),
            message: "successful response contained no session data".to_owned(),
        })?;
        if data.sid.is_empty() {
            return Err(Error::InvalidResponse {
                operation: "SYNO.API.Auth.login".to_owned(),
                message: "successful response contained an empty SID".to_owned(),
            });
        }
        let session = Session {
            sid: Zeroizing::new(data.sid),
            syno_token: data
                .synotoken
                .filter(|token| !token.is_empty())
                .map(Zeroizing::new),
        };
        // DSM's documented entry.cgi transport uses the returned SID and optional
        // SynoToken as sensitive headers. Validate that representation before a
        // caller can mistake a syntactically successful login for a usable session.
        session.request_headers()?;
        self.observe(ApiObservation::SessionEstablished(SessionShape {
            sid_length: u16::try_from(session.sid.len()).unwrap_or(u16::MAX),
            token_present: session.syno_token.is_some(),
            login_format: LoginFormat::Sid,
            server_set_cookie: facts.set_cookie_count > 0,
        }));
        self.session = Arc::new(RwLock::new(Some(session)));
        Ok(())
    }

    pub fn logout(&mut self) -> Result<()> {
        if self.current_session().is_none() {
            return Ok(());
        }
        let version = 6_u32.min(self.required_spec("SYNO.API.Auth")?.max_version);
        let fields = self.authenticated_fields(
            "SYNO.API.Auth",
            version,
            "logout",
            vec![pair("session", "FileStation")],
        )?;
        let url = self.api_url("SYNO.API.Auth")?;
        let result = self.send_form_once::<Value>(url, fields, "SYNO.API.Auth", version, "logout");
        self.session = Arc::new(RwLock::new(None));
        result.map(|_| ())
    }

    /// End the current session with a fresh, cleanup-only deadline.
    ///
    /// A bounded interactive caller can reserve this slice separately from its
    /// discovery/login budget. Replacing an exhausted probe deadline here is
    /// deliberate: once a login response has supplied a SID, attempting logout
    /// is more important than preserving unused probe time.
    pub fn logout_bounded(&mut self, timeout: Duration) -> Result<()> {
        if timeout.is_zero() {
            return Err(Error::Message(
                "File Station logout deadline must be greater than zero".to_owned(),
            ));
        }
        self.control_deadline = Some(Instant::now().checked_add(timeout).ok_or_else(|| {
            Error::Message("File Station logout deadline is out of range".to_owned())
        })?);
        self.logout()
    }

    /// Confirm that File Station accepts the session returned by DSM authentication.
    ///
    /// A successful `SYNO.API.Auth.login` response proves the credentials were accepted, but it
    /// does not prove that a reverse proxy will carry the returned session into File Station. This
    /// bounded, non-mutating request asks for at most one visible shared-folder root and discards
    /// it. Interactive authentication tests use it before reporting a usable target session.
    pub fn confirm_file_station_session(&self) -> Result<()> {
        let data: ListShareData = self
            .call_bounded(
                "SYNO.FileStation.List",
                2,
                "list_share",
                vec![pair("offset", "0"), pair("limit", "1")],
                SESSION_CONFIRMATION_TIMEOUT,
            )?
            .ok_or_else(|| Error::InvalidResponse {
                operation: "SYNO.FileStation.List.list_share".to_owned(),
                message: "session confirmation returned no shared-folder data".to_owned(),
            })?;
        if data.shares.len() > 1 || data.total.is_some_and(|total| total < data.shares.len()) {
            return Err(Error::InvalidResponse {
                operation: "SYNO.FileStation.List.list_share".to_owned(),
                message: "session confirmation exceeded its one-item response bound".to_owned(),
            });
        }
        Ok(())
    }

    pub fn verify_share_writable(&self, root: &RemoteRoot) -> Result<()> {
        let parameters = vec![
            pair("offset", "0"),
            pair("limit", "0"),
            pair("onlywritable", "true"),
        ];
        let data: ListShareData = self
            .call("SYNO.FileStation.List", 2, "list_share", parameters, true)?
            .ok_or_else(|| Error::InvalidResponse {
                operation: "SYNO.FileStation.List.list_share".to_owned(),
                message: "successful response contained no share list".to_owned(),
            })?;
        let expected = root.share_path();
        if data.shares.iter().any(|share| share.path == expected) {
            Ok(())
        } else {
            Err(Error::ShareNotWritable(root.share_name().to_owned()))
        }
    }

    /// List directories visible to the authenticated File Station account.
    ///
    /// `/` maps to File Station's real shared-folder listing. Every other
    /// parent maps to `SYNO.FileStation.List.list`. The discovered API path and
    /// supported version are used by the internal API dispatcher; neither is hard-coded.
    /// Results are deliberately bounded for an interactive chooser and only
    /// direct, normalized child directories are returned.
    pub fn browse_directories(&self, parent: &str, maximum: usize) -> Result<RemoteDirectoryPage> {
        const MAXIMUM_CHOOSER_DIRECTORIES: usize = 500;
        if maximum == 0 || maximum > MAXIMUM_CHOOSER_DIRECTORIES {
            return Err(Error::Message(format!(
                "File Station directory browser limit must be between 1 and {MAXIMUM_CHOOSER_DIRECTORIES}"
            )));
        }
        self.required_session()?;
        let request_limit = maximum + 1;

        let (mut directories, total) = if parent == "/" {
            let parameters = vec![
                pair("offset", "0"),
                pair("limit", request_limit.to_string()),
                pair("sort_by", json_string("name")?),
                pair("sort_direction", json_string("asc")?),
                pair("additional", json_array(["perm"])?),
            ];
            let data: ListShareData = self
                .call("SYNO.FileStation.List", 2, "list_share", parameters, true)?
                .ok_or_else(|| Error::InvalidResponse {
                    operation: "SYNO.FileStation.List.list_share".to_owned(),
                    message: "successful response contained no share list".to_owned(),
                })?;
            let total = data.total.unwrap_or(data.shares.len());
            let mut output = Vec::new();
            for share in data.shares {
                if share.disable_list || permission_disables_listing(share.additional.as_ref()) {
                    continue;
                }
                let root = RemoteRoot::parse(&share.path)?;
                if root.as_str() != root.share_path() {
                    return Err(Error::InvalidResponse {
                        operation: "SYNO.FileStation.List.list_share".to_owned(),
                        message: "shared-folder result was not a normalized root path".to_owned(),
                    });
                }
                let name = share
                    .name
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| root.share_name().to_owned());
                if name != root.share_name() {
                    return Err(Error::InvalidResponse {
                        operation: "SYNO.FileStation.List.list_share".to_owned(),
                        message: "shared-folder name did not match its path".to_owned(),
                    });
                }
                output.push(RemoteDirectory {
                    name,
                    path: root.as_str().to_owned(),
                });
            }
            (output, total)
        } else {
            let normalized_parent = RemoteRoot::parse(parent)?;
            if normalized_parent.as_str() != parent {
                return Err(Error::Message(
                    "File Station directory browser parent was not normalized".to_owned(),
                ));
            }
            let parameters = vec![
                pair("folder_path", json_string(parent)?),
                pair("offset", "0"),
                pair("limit", request_limit.to_string()),
                pair("sort_by", json_string("name")?),
                pair("sort_direction", json_string("asc")?),
                pair("filetype", json_string("dir")?),
                pair("additional", json_array(["perm", "mount_point_type"])?),
            ];
            let data: ListData = self
                .call("SYNO.FileStation.List", 2, "list", parameters, true)?
                .ok_or_else(|| Error::InvalidResponse {
                    operation: "SYNO.FileStation.List.list".to_owned(),
                    message: "successful response contained no directory data".to_owned(),
                })?;
            let total = data.total;
            let prefix = format!("{parent}/");
            let mut output = Vec::new();
            for item in data.files {
                let item = item.into_item("SYNO.FileStation.List", "list")?;
                if !item.isdir
                    || item.disable_list
                    || permission_disables_listing(item.additional.as_ref())
                    || item
                        .additional
                        .as_ref()
                        .and_then(|additional| additional.mount_point_type.as_deref())
                        .is_some_and(|value| !value.is_empty())
                {
                    continue;
                }
                let expected_path = format!("{prefix}{}", item.name);
                if item.name.is_empty()
                    || item.name.contains('/')
                    || item.name.contains('\\')
                    || item.name.chars().any(char::is_control)
                    || item.path != expected_path
                {
                    return Err(Error::InvalidResponse {
                        operation: "SYNO.FileStation.List.list".to_owned(),
                        message: "directory result escaped its requested parent".to_owned(),
                    });
                }
                let normalized = RemoteRoot::parse(&item.path)?;
                output.push(RemoteDirectory {
                    name: item.name,
                    path: normalized.as_str().to_owned(),
                });
            }
            (output, total)
        };

        directories.sort_by(|left, right| left.name.cmp(&right.name));
        directories.dedup_by(|left, right| left.path == right.path);
        let truncated = total > maximum || directories.len() > maximum;
        directories.truncate(maximum);
        Ok(RemoteDirectoryPage {
            parent: parent.to_owned(),
            directories,
            truncated,
        })
    }

    /// Verify write permission at the configured destination without changing remote state.
    ///
    /// File Station's CheckPermission API checks permission to create a named child within an
    /// existing directory. For an existing destination, use a collision-resistant probe name in
    /// that exact directory. If the destination is absent, check creation of the first missing
    /// path component in its nearest existing ancestor; later components do not exist yet and
    /// therefore cannot have independent ACLs to inspect without mutating the NAS.
    pub fn verify_destination_writable(&self, root: &RemoteRoot) -> Result<DestinationWriteCheck> {
        self.verify_destination_writable_with_resolution(root).1
    }

    /// The same check, keeping the component-by-component walk it performs on the way.
    ///
    /// The walk is discarded by [`Self::verify_destination_writable`] because sync only needs the
    /// verdict, but it is the whole answer a diagnostic wants: "neither the destination nor any
    /// ancestor of it exists" and "only the last component is missing" are different problems with
    /// different fixes, and only the walk separates them. Returning both means the resolution
    /// costs no extra request -- these are the same `getinfo` calls, reported instead of dropped.
    pub fn verify_destination_writable_with_resolution(
        &self,
        root: &RemoteRoot,
    ) -> (DestinationPathResolution, Result<DestinationWriteCheck>) {
        let prefixes = absolute_prefixes(root.as_str());
        let mut resolution = DestinationPathResolution {
            segments: Vec::with_capacity(prefixes.len()),
            total_components: prefixes.len(),
            first_missing: None,
        };
        if let Err(error) = self.validate_api("SYNO.FileStation.CheckPermission", 3) {
            return (resolution, Err(error));
        }

        let answers = match self.get_info_many(&prefixes) {
            Ok(answers) => answers,
            Err(error) => {
                // One request answered for every component, so a failure of the whole call is
                // recorded where the serial walk would have met it: at the first.
                if let Some(first) = prefixes.first() {
                    resolution.segments.push(PathSegmentProbe {
                        path: first.clone(),
                        depth: 1,
                        exists: false,
                        is_directory: false,
                        mount_boundary: false,
                        dsm_code: error.api_code(),
                    });
                }
                return (resolution, Err(error));
            }
        };
        let mut answers = answers.into_iter();
        let mut read = Vec::with_capacity(prefixes.len());
        let mut nearest_existing = None;
        for (index, path) in prefixes.into_iter().enumerate() {
            let depth = u8::try_from(index + 1).unwrap_or(u8::MAX);
            let answer = answers.next().unwrap_or_else(|| {
                Err(Error::InvalidResponse {
                    operation: "SYNO.FileStation.List.getinfo".to_owned(),
                    message: format!("no answer was read for {path:?}"),
                })
            });
            match answer {
                Ok(item) => {
                    let mount_type = item
                        .additional
                        .as_ref()
                        .and_then(|additional| additional.mount_point_type.as_deref())
                        .filter(|value| !value.trim().is_empty())
                        .map(str::to_owned);
                    resolution.segments.push(PathSegmentProbe {
                        path: path.clone(),
                        depth,
                        exists: true,
                        is_directory: item.isdir,
                        mount_boundary: mount_type.is_some(),
                        dsm_code: None,
                    });
                    if !item.isdir {
                        return (
                            resolution,
                            Err(Error::Message(format!(
                                "remote destination ancestor {path} exists but is not a directory"
                            ))),
                        );
                    }
                    if let Some(mount_type) = mount_type {
                        return (resolution, Err(Error::RemoteMountRoot { path, mount_type }));
                    }
                    read.push((path.clone(), item));
                    nearest_existing = Some(path);
                }
                Err(error) if error.api_code() == Some(408) => {
                    resolution.segments.push(PathSegmentProbe {
                        path: path.clone(),
                        depth,
                        exists: false,
                        is_directory: false,
                        mount_boundary: false,
                        dsm_code: Some(408),
                    });
                    resolution.first_missing = Some(index + 1);
                    let Some(existing) = nearest_existing else {
                        return (
                            resolution,
                            Err(Error::ShareNotWritable(root.share_name().to_owned())),
                        );
                    };
                    let outcome = parent_and_name(&path).and_then(|(_, missing_name)| {
                        self.check_write_permission(&existing, missing_name)
                    });
                    return (
                        resolution,
                        outcome.map(|()| DestinationWriteCheck {
                            checked_directory: existing,
                            destination_exists: false,
                        }),
                    );
                }
                Err(error) => {
                    resolution.segments.push(PathSegmentProbe {
                        path,
                        depth,
                        exists: false,
                        is_directory: false,
                        mount_boundary: false,
                        dsm_code: error.api_code(),
                    });
                    return (resolution, Err(error));
                }
            }
        }

        // What the walk read is what the inventory about to run would read first.
        self.remember_prefixes(read);
        let probe_name = permission_probe_name();
        let outcome = self.check_write_permission(root.as_str(), &probe_name);
        (
            resolution,
            outcome.map(|()| DestinationWriteCheck {
                checked_directory: root.as_str().to_owned(),
                destination_exists: true,
            }),
        )
    }

    fn check_write_permission(&self, directory: &str, filename: &str) -> Result<()> {
        let parameters = vec![
            pair("path", json_string(directory)?),
            pair("filename", json_string(filename)?),
            pair("create_only", "true"),
        ];
        self.call::<Value>(
            "SYNO.FileStation.CheckPermission",
            3,
            "write",
            parameters,
            true,
        )?;
        Ok(())
    }

    /// Exercise real File Station write operations inside a unique disposable child directory.
    ///
    /// This is deliberately opt-in and refuses an absent target. It never overwrites a remote
    /// item: both the upload and the optional server-side copy use create-only semantics. Cleanup
    /// ignores the caller's cancellation state, uses bounded control requests, and deletes only
    /// known strict children before deleting the unique probe directory non-recursively.
    pub fn run_write_probe(
        &self,
        root: &RemoteRoot,
        cancellation: &CancellationToken,
    ) -> WriteProbeResult {
        let probe_name = write_probe_name();
        let probe_path = format!("{}/{}", root.as_str(), probe_name);
        let expected_fingerprint = write_probe_fingerprint();
        let local = match ProbeLocalFile::create(expected_fingerprint) {
            Ok(local) => local,
            Err(cause) => {
                let mut report = initial_write_probe_report(
                    root,
                    probe_path,
                    WRITE_PROBE_PAYLOAD.len() as u64,
                    expected_fingerprint,
                    0,
                    self.supports_server_copy(),
                );
                report.cleanup_completed = true;
                return Err(Box::new(WriteProbeFailure {
                    cause,
                    cleanup_error: None,
                    report,
                }));
            }
        };
        self.run_write_probe_with_local(root, &probe_path, &local.entry, cancellation)
    }

    fn run_write_probe_with_local(
        &self,
        root: &RemoteRoot,
        probe_path: &str,
        local: &LocalEntry,
        cancellation: &CancellationToken,
    ) -> WriteProbeResult {
        let expected_md5 = local
            .content_md5
            .expect("write-probe local entry always has an MD5 digest");
        let expected_mtime_seconds = local.mtime_ms.div_euclid(1000);
        let copy_supported = self.supports_server_copy();
        let mut report = initial_write_probe_report(
            root,
            probe_path.to_owned(),
            local.size,
            expected_md5,
            expected_mtime_seconds,
            copy_supported,
        );
        let upload_path = format!("{probe_path}/{WRITE_PROBE_FILE_NAME}");
        let copy_directory = format!("{probe_path}/{WRITE_PROBE_COPY_DIRECTORY}");
        let copy_path = format!("{copy_directory}/{WRITE_PROBE_FILE_NAME}");
        let mut cleanup_required = false;

        let operation: Result<()> = (|| {
            self.required_session()?;
            self.require_delete_api()?;
            self.require_content_fingerprint_api()?;
            cancellation.check()?;
            self.verify_existing_write_probe_target(root)?;
            report.target_verified = true;
            self.require_remote_absent(probe_path)?;

            // Do not clean up a deterministic name collision: that directory is not ours. For a
            // lost/ambiguous response, cleanup is attempted because the create may have landed.
            match self.create_probe_folder(probe_path) {
                Ok(()) => {
                    cleanup_required = true;
                    report.directory_created = true;
                }
                Err(error) if error.api_code() == Some(414) => return Err(error),
                Err(error) => {
                    cleanup_required = true;
                    return Err(error);
                }
            }
            cancellation.check()?;
            self.verify_empty_probe_directory(probe_path, cancellation)?;
            cancellation.check()?;

            report.upload_attempted = true;
            self.upload_non_overwriting(local, &upload_path, cancellation)?;
            // The one upload that still reads itself back. A sync verifies its uploads against the
            // server-side MD5 and never transfers them twice; this is a diagnostic, and its product
            // is evidence about the transfer mechanisms themselves — including the Download API that
            // mirror-delete guards and strong fingerprints depend on, which this probe declares
            // required and would otherwise never exercise. Proving that path works is a large part
            // of why an operator runs the write test, and the payload is a few dozen bytes, so the
            // transfer costs nothing worth saving.
            self.verify_remote_content(&upload_path, local.size, expected_md5, cancellation)?;
            // The modification time is read back as a *fact*, not as a precondition. Whether DSM
            // honours the `mtime` an upload sends is the one question about this destination that
            // cannot be answered from the repository — the upload sends milliseconds and every
            // later comparison reads whole seconds back, and no test outside a mock that shares the
            // assumption asserts the two agree. If the answer is no, every `metadata` and `content`
            // run re-uploads the whole tree forever and reconciliation never converges, which is
            // worth reporting plainly rather than as a write probe that failed on a snapshot check.
            // The size and digest above already proved the bytes landed.
            let facts = self
                .remote_file_facts(&upload_path)?
                .ok_or_else(|| Error::ContentVerificationFailed(upload_path.clone()))?;
            if facts.size != local.size {
                return Err(Error::ContentVerificationFailed(upload_path.clone()));
            }
            report.reported_mtime_seconds = facts.mtime_seconds;
            report.mtime_preserved = facts
                .mtime_seconds
                .map(|reported| reported == expected_mtime_seconds);
            self.note_uploaded_mtime(local, facts.mtime_seconds);
            report.upload_verified = true;

            if copy_supported {
                cancellation.check()?;
                match self.create_probe_folder(&copy_directory) {
                    Ok(()) => {}
                    Err(error) => return Err(error),
                }
                self.verify_empty_probe_directory(&copy_directory, cancellation)?;
                self.require_remote_absent(&copy_path)?;
                report.server_copy_attempted = true;
                self.copy_file_verified(
                    root,
                    &upload_path,
                    &copy_path,
                    local.size,
                    expected_md5,
                    cancellation,
                )?;
                self.verify_remote_metadata_snapshot(
                    &copy_path,
                    EntryKind::File,
                    local.size,
                    expected_mtime_seconds,
                    true,
                    cancellation,
                )?;
                report.server_copy_verified = true;
            }
            Ok(())
        })();

        let cleanup = if cleanup_required {
            self.cleanup_write_probe(root, probe_path, &upload_path, &copy_directory, &copy_path)
        } else {
            ProbeCleanup::not_needed()
        };
        report.cleanup_completed = cleanup.completed;
        report.leftover_remote_probe_path = cleanup.leftover_remote_probe_path;

        match operation {
            Ok(()) if cleanup.error.is_none() => Ok(report),
            Ok(()) => Err(Box::new(WriteProbeFailure {
                cause: cleanup
                    .error
                    .expect("failed cleanup always retains its error"),
                cleanup_error: None,
                report,
            })),
            Err(cause) => Err(Box::new(WriteProbeFailure {
                cause,
                cleanup_error: cleanup.error,
                report,
            })),
        }
    }

    fn verify_existing_write_probe_target(&self, root: &RemoteRoot) -> Result<()> {
        for path in absolute_prefixes(root.as_str()) {
            let item = match self.get_info_with_retry(&path, false) {
                Ok(item) => item,
                Err(error) if error.api_code() == Some(408) => {
                    return Err(Error::Message(format!(
                        "write-probe target {:?} must already exist",
                        root.as_str()
                    )));
                }
                Err(error) => return Err(error),
            };
            if !item.isdir {
                return Err(Error::Message(format!(
                    "write-probe target ancestor {path:?} is not a directory"
                )));
            }
            if let Some(mount_type) = item
                .additional
                .and_then(|additional| additional.mount_point_type)
                .filter(|value| !value.trim().is_empty())
            {
                return Err(Error::RemoteMountRoot { path, mount_type });
            }
        }
        Ok(())
    }

    fn require_remote_absent(&self, path: &str) -> Result<()> {
        match self.get_info_with_retry(path, false) {
            Err(error) if error.api_code() == Some(408) => Ok(()),
            Err(error) => Err(error),
            Ok(_) => Err(Error::Message(format!(
                "refusing write probe because unique path {path:?} already exists"
            ))),
        }
    }

    fn create_probe_folder(&self, remote_path: &str) -> Result<()> {
        let (parent, name) = parent_and_name(remote_path)?;
        self.call_bounded::<Value>(
            "SYNO.FileStation.CreateFolder",
            2,
            "create",
            vec![
                pair("folder_path", json_array([parent])?),
                pair("name", json_array([name])?),
                pair("force_parent", "false"),
            ],
            self.control_timeout,
        )?;
        Ok(())
    }

    fn verify_empty_probe_directory(
        &self,
        remote_path: &str,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        let item = self.get_info_with_retry(remote_path, false)?;
        if !item.isdir {
            return Err(Error::Message(format!(
                "write-probe path {remote_path:?} was not created as a directory"
            )));
        }
        let children = self.list_directory(remote_path, cancellation)?;
        if !children.whole || !children.items.is_empty() {
            return Err(Error::Message(format!(
                "write-probe directory {remote_path:?} was not empty after creation"
            )));
        }
        Ok(())
    }

    fn upload_non_overwriting(
        &self,
        local: &LocalEntry,
        remote_file: &str,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        self.upload_observed_with_policy(local, remote_file, None, false, false, cancellation)
    }

    fn cleanup_write_probe(
        &self,
        root: &RemoteRoot,
        probe_path: &str,
        upload_path: &str,
        copy_directory: &str,
        copy_path: &str,
    ) -> ProbeCleanup {
        let mut first_error = None;
        for path in [copy_path, copy_directory, upload_path, probe_path] {
            if let Err(error) = self.delete_probe_path_bounded(root, path)
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }

        match self.get_info_with_retry(probe_path, false) {
            Err(error) if error.api_code() == Some(408) => ProbeCleanup {
                completed: true,
                leftover_remote_probe_path: None,
                // A final absence check supersedes transient/missing-child cleanup errors.
                error: None,
            },
            Ok(_) => ProbeCleanup {
                completed: false,
                leftover_remote_probe_path: Some(probe_path.to_owned()),
                error: first_error.or_else(|| {
                    Some(Error::Message(format!(
                        "write-probe cleanup left remote path {probe_path:?}"
                    )))
                }),
            },
            Err(error) => ProbeCleanup {
                completed: false,
                // If the final check failed, conservatively tell the caller where to inspect.
                leftover_remote_probe_path: Some(probe_path.to_owned()),
                error: first_error.or(Some(error)),
            },
        }
    }

    fn delete_probe_path_bounded(&self, root: &RemoteRoot, remote_path: &str) -> Result<()> {
        validate_delete_target(root, remote_path)?;
        let result = self.call_bounded::<Value>(
            "SYNO.FileStation.Delete",
            2,
            "delete",
            vec![
                pair("path", json_array([remote_path])?),
                pair("recursive", "false"),
            ],
            STOP_REQUEST_TIMEOUT,
        );
        match result {
            Ok(_) => Ok(()),
            Err(error) if error.api_code() == Some(408) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Walk the destination into a complete recursive inventory.
    ///
    /// The traversal is unbounded by design, so `cancellation` is consulted before each ancestor
    /// probe and before each directory in the breadth-first queue is listed. A cancelled walk
    /// returns [`Error::Cancelled`] and no partial inventory.
    pub fn remote_inventory(
        &self,
        root: &RemoteRoot,
        rules: &IgnoreRules,
        cancellation: &CancellationToken,
    ) -> Result<RemoteInventory> {
        let scope = Scope::root();
        Ok(self
            .remote_inventory_scoped(root, &scope, rules, usize::MAX, cancellation)?
            .inventory)
    }

    /// Walk only the part of the destination that `scope` names.
    ///
    /// Entries keep their **root-relative** paths regardless of the scope, so ignore rules and
    /// plan comparison behave exactly as they do for a whole-tree inventory.
    ///
    /// The ancestor guard runs over the scope path rather than the root, so it covers the root's
    /// ancestors *and* the scope's own components in one pass: a mount point anywhere along the
    /// way is still rejected. Directories between the root and the scope are recorded, so a
    /// scoped plan does not propose re-creating parents that already exist.
    ///
    /// A scope may name a single file. A scope that does not exist remotely is not an error: it
    /// is the answer "nothing here is on the NAS yet".
    ///
    /// `rules` prunes the walk exactly as it prunes the local one. A DSM-managed directory
    /// (`@eaDir`, `#recycle`, `#snapshot`, `@tmp`) or a directory an ignore rule excludes is
    /// recorded — `protected_entries` counts it, and `status` reports it as excluded — but **not
    /// descended into**. Nothing downstream wanted its contents: `is_protected` already keeps them
    /// out of deletion, comparison digests, copy sources and copy destinations, so the entire
    /// subtree was listed, transferred and thrown away. `@eaDir` holds one subdirectory per indexed
    /// media file, so a ten-thousand-photo share cost roughly ten thousand extra `List.list` round
    /// trips per inventory on a two-core armv7 — and on the `status` path those entries were charged
    /// against the scan budget, so a large recycle bin could exhaust all 20,000 before the walk
    /// reached any payload and every real file was then reported `missing-remote`.
    ///
    /// A scope set is walked one element at a time and the inventories merged: a recursive
    /// element as above, a shallow one by listing its folder alone. A shallow folder's child
    /// directories are recorded but never descended; [`Scope::confine`] then keeps them out of
    /// the plan altogether.
    pub fn remote_inventory_scoped(
        &self,
        root: &RemoteRoot,
        scope: &Scope,
        rules: &IgnoreRules,
        budget: usize,
        cancellation: &CancellationToken,
    ) -> Result<ScopedRemoteInventory> {
        let mut merged: Option<ScopedRemoteInventory> = None;
        for element in scope.elements() {
            let shallow = element.depth == ScopeDepth::Shallow;
            let walked = self.remote_inventory_element(
                root,
                &element.path,
                shallow,
                rules,
                budget,
                cancellation,
            )?;
            merged = Some(match merged {
                None => walked,
                Some(mut merged) => {
                    for (relative, entry) in walked.inventory.entries {
                        merged.inventory.entries.entry(relative).or_insert(entry);
                    }
                    merged.inventory.root_exists &= walked.inventory.root_exists;
                    merged.complete &= walked.complete;
                    for directory in walked.incomplete_directories {
                        if !merged.incomplete_directories.contains(&directory) {
                            merged.incomplete_directories.push(directory);
                        }
                    }
                    for entry in walked.skipped {
                        if !merged
                            .skipped
                            .iter()
                            .any(|known| known.remote_path == entry.remote_path)
                        {
                            merged.skipped.push(entry);
                        }
                    }
                    // Summed: an ancestor two elements share and DSM gave no real path for is
                    // counted once per element, an over-count of a warning, never an under-count.
                    merged.link_guard_unchecked += walked.link_guard_unchecked;
                    merged.link_checks.files_checked += walked.link_checks.files_checked;
                    merged.link_checks.folders_checked += walked.link_checks.folders_checked;
                    merged.link_checks.files_linked += walked.link_checks.files_linked;
                    merged.link_checks.folders_linked += walked.link_checks.folders_linked;
                    merged
                        .vanished_directories
                        .extend(walked.vanished_directories);
                    merged
                }
            });
        }
        Ok(merged.expect("a scope is never empty"))
    }

    /// [`Self::remote_inventory_scoped`] for one element: `path` and, unless `shallow`,
    /// everything beneath it.
    fn remote_inventory_element(
        &self,
        root: &RemoteRoot,
        path: &str,
        shallow: bool,
        rules: &IgnoreRules,
        budget: usize,
        cancellation: &CancellationToken,
    ) -> Result<ScopedRemoteInventory> {
        let mut entries = BTreeMap::new();
        let scope_path = root.join(path)?;
        // Each folder to list, with the real path DSM reported for it (when it did).
        let mut pending: Vec<(String, Option<String>)> = vec![(scope_path.clone(), None)];
        let mut root_exists = true;
        let mut skipped = Vec::new();

        // Folders passed or listed without a real path to check their entries against (G-11).
        let mut link_guard_unchecked = 0_usize;
        let mut link_checks = LinkCheckCounts::default();
        // The real path of the previous chain element at or below the root, and every real path
        // seen there, so the folders between the root and the scope pass the very verdict every
        // listed entry does (G-1). Checked only from the root down: a destination may itself live
        // behind a link, and that is the operator's choice, not something found inside it.
        let mut parent_real_path: Option<String> = None;
        let mut ancestor_real_paths: BTreeSet<String> = BTreeSet::new();

        // Inspect every ancestor before traversing. This also catches a destination below
        // a mounted remote folder, including when the final destination does not exist yet.
        let ancestors = absolute_prefixes(&scope_path);
        cancellation.check()?;
        let mut answers = self.get_info_prefixes(&ancestors)?.into_iter();
        for path in ancestors {
            cancellation.check()?;
            let answer = answers.next().unwrap_or_else(|| {
                Err(Error::InvalidResponse {
                    operation: "SYNO.FileStation.List.getinfo".to_owned(),
                    message: format!("no answer was read for {path:?}"),
                })
            });
            let info = match answer {
                Ok(info) => info,
                Err(error) if error.api_code() == Some(408) => {
                    // Absent at or above the root means the root itself is missing. Absent below
                    // it means only the scope is missing, which is a legitimate answer.
                    if path.len() <= root.as_str().len() {
                        root_exists = false;
                    }
                    return Ok(ScopedRemoteInventory {
                        inventory: RemoteInventory {
                            root_exists,
                            entries,
                        },
                        complete: true,
                        incomplete_directories: Vec::new(),
                        skipped,
                        link_guard_unchecked,
                        link_checks,
                        vanished_directories: Vec::new(),
                    });
                }
                Err(error) => return Err(error),
            };
            let is_scope_path = path == scope_path;
            // A scope is allowed to name one file; anything else on the path must be a directory.
            let scope_names_a_file = is_scope_path && !path.is_empty() && !info.isdir;
            if !info.isdir && !scope_names_a_file {
                return Err(Error::Message(format!(
                    "remote destination ancestor {path} exists but is not a directory"
                )));
            }
            let additional = info.additional.unwrap_or_default();
            if let Some(mount_type) = additional
                .mount_point_type
                .clone()
                .filter(|value| !value.trim().is_empty())
            {
                return Err(Error::RemoteMountRoot { path, mount_type });
            }
            let real_path = reported_real_path(&additional);
            if is_scope_path && let Some(first) = pending.first_mut() {
                first.1 = real_path.clone();
            }
            if root.contains_child(&path) {
                let relative = root.relative(&path)?;
                let kind = if info.isdir {
                    EntryKind::Directory
                } else {
                    EntryKind::File
                };
                let (size, mtime_seconds) =
                    file_metadata("SYNO.FileStation.Getinfo.getinfo", kind, &additional)?;
                let (ctime_seconds, crtime_seconds) = remote_change_times(&additional);
                // A folder between the root and the scope, or the scope itself, that is a link: a
                // scoped run, or a dashboard Resync of a file beneath it, would write and delete
                // wherever it points, though an unscoped run refuses to follow it. The scope is
                // interactive and never scheduled, so there is no rest of the tree to carry on
                // with: the request is refused by name, before anything beneath is read or planned.
                // The expected path is built from the name DSM answers with, never from the scope
                // as typed, so a case typo on a case-insensitive volume is not called a link.
                if parent_real_path.is_none() {
                    link_guard_unchecked += 1;
                }
                if let Some((_, cause)) = link_verdict(
                    parent_real_path.as_deref(),
                    &info.name,
                    real_path.as_deref(),
                    info.isdir,
                    &ancestor_real_paths,
                ) {
                    return Err(Error::RemoteLinkInScope { path, cause });
                }
                entries.insert(
                    relative.clone(),
                    RemoteEntry {
                        relative,
                        remote_path: path.clone(),
                        kind,
                        size,
                        mtime_seconds,
                        ctime_seconds,
                        crtime_seconds,
                        digest_nas_time: None,
                        mount_point_type: None,
                        content_md5: None,
                    },
                );
            }
            if path == root.as_str() || root.contains_child(&path) {
                if let Some(real) = &real_path {
                    ancestor_real_paths.insert(walked_real_path_key(real));
                }
                parent_real_path = real_path;
            }
            if scope_names_a_file {
                // Nothing to list beneath a file.
                pending.clear();
            }
        }

        let mut complete = true;
        let mut incomplete_directories = Vec::new();
        let mut vanished_directories = Vec::new();
        // Real paths already walked, so a link back into the tree cannot make the walk unbounded.
        let mut visited_real_paths = ancestor_real_paths;
        'walk: while !pending.is_empty() {
            cancellation.check()?;
            // One wave: the folders on top of the stack, listed together, then read in the order a
            // one-at-a-time walk would have popped them. Only the waiting is concurrent; every
            // decision below is taken in that fixed order, so the inventory does not depend on
            // which answer came back first.
            let width = pending
                .len()
                .min(self.floor.list_lanes.load(Ordering::Acquire).max(1));
            let wave: Vec<(String, Option<String>)> =
                (0..width).filter_map(|_| pending.pop()).collect();
            let listings = self.list_wave(&wave, cancellation);
            for ((folder, folder_real_path), listing) in wave.into_iter().zip(listings) {
                let listing = match listing {
                    Ok(listing) => listing,
                    Err(error) if folder == root.as_str() && error.api_code() == Some(408) => {
                        root_exists = false;
                        break 'walk;
                    }
                    // The scope itself may simply not exist yet; that is an answer, not a failure.
                    Err(error) if folder == scope_path && error.api_code() == Some(408) => {
                        break 'walk;
                    }
                    // Below the scope, every folder was in its parent's listing a moment ago. Gone
                    // now (408) is a folder deleted on the NAS while the walk ran: it clears by
                    // itself, so it is named for a transient deferral rather than failing the run
                    // (ADV3-P-7). Its entry is dropped, and its parent's listing no longer describes
                    // the parent, so nothing there is deleted on the strength of it.
                    Err(error) if folder != scope_path && error.api_code() == Some(408) => {
                        let relative = root.relative(&folder)?;
                        entries.remove(&relative);
                        incomplete_directories.push(parent_relative(&relative).to_owned());
                        vanished_directories.push(relative);
                        continue;
                    }
                    // A folder its parent lists but this account may not list (an ACL that denies
                    // it). That is a lasting condition someone has to fix, and it failed every run
                    // and synced nothing (ADV3-P-3). Kept, marked, named and never descended: a
                    // refusal is never absence, so nothing beneath it is uploaded, compared or
                    // deleted, and the folder and its ancestors are kept.
                    Err(error)
                        if folder != scope_path && self.refuses_listing_to_this_account(&error) =>
                    {
                        let relative = root.relative(&folder)?;
                        let (_, name) = parent_and_name(&folder)?;
                        if let Some(entry) = entries.get_mut(&relative) {
                            entry.mount_point_type = Some(UNLISTABLE_ENTRY_MOUNT_TYPE.to_owned());
                        }
                        skipped.push(SkippedRemoteEntry {
                            parent: parent_relative(&relative).to_owned(),
                            name: name.to_owned(),
                            remote_path: folder.clone(),
                            kind: EntryKind::Directory,
                            reason: RemoteSkipReason::UnlistableFolder,
                            excluded: is_dsm_managed(&relative)
                                || rules.is_ignored(&relative, true),
                            cause: format!(
                                "File Station refused to list it with code {}",
                                error.api_code().unwrap_or_default()
                            ),
                        });
                        incomplete_directories.push(relative);
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                let folder_relative = root.relative(&folder)?;
                if !listing.whole {
                    incomplete_directories.push(folder_relative.clone());
                }
                if folder_real_path.is_none() {
                    link_guard_unchecked += 1;
                }
                let files = listing.items;

                for item in files {
                    cancellation.tick();
                    let (actual_parent, actual_name) = parent_and_name(&item.path)?;
                    if actual_parent != folder || actual_name != item.name {
                        return Err(Error::InvalidResponse {
                            operation: "SYNO.FileStation.List.list".to_owned(),
                            message: format!(
                                "server returned inconsistent child path {:?} while listing {:?}",
                                item.path, folder
                            ),
                        });
                    }
                    let kind = if item.isdir {
                        EntryKind::Directory
                    } else {
                        EntryKind::File
                    };
                    let relative = match root.relative(&item.path) {
                        Ok(relative) => relative,
                        // A name no path this tool sends can address (a macOS `Icon\r`, a Linux name
                        // with a newline or a backslash). It used to fail every run with a
                        // configuration exit that no exclude could cure. It is named and never
                        // touched; a caller that mutates keeps its folders with
                        // `sync::protect_skipped_remote_entries`.
                        Err(Error::UnsafeRemotePath { reason, .. }) => {
                            let raw = if folder_relative.is_empty() {
                                item.name.clone()
                            } else {
                                format!("{folder_relative}/{}", item.name)
                            };
                            let excluded =
                                is_dsm_managed(&raw) || rules.is_ignored(&raw, item.isdir);
                            skipped.push(SkippedRemoteEntry {
                                parent: folder_relative.clone(),
                                name: item.name.clone(),
                                remote_path: item.path.clone(),
                                kind,
                                reason: RemoteSkipReason::UnrepresentableName,
                                excluded,
                                cause: reason,
                            });
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    if relative.is_empty() {
                        return Err(Error::InvalidResponse {
                            operation: "SYNO.FileStation.List.list".to_owned(),
                            message: "directory listing unexpectedly included its own root"
                                .to_owned(),
                        });
                    }
                    let additional = item.additional.unwrap_or_default();
                    let (size, mtime_seconds) =
                        file_metadata("SYNO.FileStation.List.list", kind, &additional)?;
                    let (ctime_seconds, crtime_seconds) = remote_change_times(&additional);
                    let real_path = reported_real_path(&additional);
                    // A link inside the destination (ADV-R-5): DSM's real path for the entry is not
                    // its listed path. Descending would walk, and `--delete` would delete, whatever
                    // the link points at, possibly in another share; a link back up the tree would
                    // make the walk unbounded. Recorded as a mount boundary, which every planner guard
                    // already keeps whole, and named.
                    //
                    // Fail closed: once DSM has reported a real path for the folder being listed, an
                    // entry in it whose real path is missing, not absolute, not exactly
                    // `<folder real path>/<name>`, or already walked is treated as a link. Only a DSM
                    // that reports no real path for a folder leaves the guard unable to run there;
                    // `link_guard_unchecked` counts those folders.
                    let link = link_verdict(
                        folder_real_path.as_deref(),
                        &item.name,
                        real_path.as_deref(),
                        item.isdir,
                        &visited_real_paths,
                    );
                    let excluded =
                        is_dsm_managed(&relative) || rules.is_ignored(&relative, item.isdir);
                    if folder_real_path.is_some() && !excluded {
                        link_checks.record(item.isdir, link.as_ref().map(|(reason, _)| *reason));
                    }
                    let mount_point_type = match &link {
                        Some(_) => Some(LINKED_ENTRY_MOUNT_TYPE.to_owned()),
                        None => additional
                            .mount_point_type
                            .filter(|value| !value.trim().is_empty()),
                    };
                    if let Some((reason, cause)) = link {
                        skipped.push(SkippedRemoteEntry {
                            parent: folder_relative.clone(),
                            name: item.name.clone(),
                            remote_path: item.path.clone(),
                            kind,
                            reason,
                            excluded,
                            cause,
                        });
                    }
                    let entry = RemoteEntry {
                        relative: relative.clone(),
                        remote_path: item.path.clone(),
                        kind,
                        size,
                        mtime_seconds,
                        ctime_seconds,
                        crtime_seconds,
                        digest_nas_time: None,
                        mount_point_type: mount_point_type.clone(),
                        content_md5: None,
                    };
                    // The budget is how many entries may be kept, so the entry that proves the walk
                    // was truncated is the first one that does not fit -- not the last one that did.
                    // Checked before listing the next directory instead, a tree whose last directories
                    // are empty reported itself truncated when it had in fact been walked in full, and
                    // `store_rollup` requires a reader to render an incomplete total as a floor: every
                    // count in the dashboard became "20,000+" for a tree that was exactly 20,000.
                    if entries.len() >= budget {
                        complete = false;
                        break 'walk;
                    }
                    if entries.insert(relative.clone(), entry).is_some() {
                        return Err(Error::InvalidResponse {
                            operation: "SYNO.FileStation.List.list".to_owned(),
                            message: format!("server returned duplicate path {relative:?}"),
                        });
                    }
                    // Recorded above so the entry is still counted and still reported as excluded, and
                    // not traversed: nothing downstream reads anything beneath a protected directory.
                    let protected = mount_point_type.is_some()
                        || is_dsm_managed(&relative)
                        || rules.is_ignored(&relative, item.isdir);
                    // A shallow element lists its own folder and nothing beneath it.
                    if item.isdir && !protected && !shallow {
                        if let Some(real) = &real_path {
                            visited_real_paths.insert(walked_real_path_key(real));
                        }
                        pending.push((item.path, real_path));
                    }
                }
            }
        }

        Ok(ScopedRemoteInventory {
            inventory: RemoteInventory {
                root_exists,
                entries,
            },
            complete,
            incomplete_directories,
            skipped,
            link_guard_unchecked,
            link_checks,
            vanished_directories,
        })
    }

    /// [`classify_path_refusal`], with the one proof it cannot take alone: DSM's 105 is both
    /// "this account may not touch this path" and "this session is gone". It is a refusal of the
    /// path only once a request every account may make succeeds; otherwise it stays the session
    /// failure it is (RR-7). Without the proof, a client with no re-authenticator (the SDK) or one
    /// whose re-login budget is spent filed a dead session as a permission refusal, and the
    /// share-wide breaker then blamed the folder's rights.
    fn path_refusal(&self, error: Error, remote_path: &str) -> Error {
        if matches!(error, Error::Api { code: 105, .. })
            && self.confirm_file_station_session().is_err()
        {
            return naming_remote_path(error, remote_path);
        }
        classify_path_refusal(error, remote_path)
    }

    /// Whether a NAS entry exists at `path`: one self-checking `getinfo`, retried like every read.
    pub fn remote_entry_exists(&self, path: &str) -> Result<bool> {
        match self.get_info(path) {
            Ok(_) => Ok(true),
            Err(error) if error.api_code() == Some(408) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// The other NAS entry a mutation of `remote_path` could reach if DSM read the comma in a path
    /// list as a separator, when one exists. See [`comma_split_prefix`].
    fn comma_ambiguity<'a>(&self, remote_path: &'a str) -> Result<Option<&'a str>> {
        match comma_split_prefix(remote_path) {
            Some(prefix) if self.remote_entry_exists(prefix)? => Ok(Some(prefix)),
            _ => Ok(None),
        }
    }

    /// Refuse a destructive request whose path could reach another entry. Defence in depth: the
    /// planner withholds these mutations by name before execution (NAS question N1).
    fn refuse_comma_ambiguity(&self, remote_path: &str, operation: &str) -> Result<()> {
        match self.comma_ambiguity(remote_path)? {
            Some(prefix) => Err(Error::UnsafeRemotePath {
                path: remote_path.to_owned(),
                reason: format!(
                    "refusing to {operation} it: the part before its first comma, {prefix:?}, is \
                     an existing NAS entry, and until it is known how DSM parses a comma in a path \
                     list it could be the entry addressed"
                ),
            }),
            None => Ok(()),
        }
    }

    /// Whether a failed `List.list` is DSM refusing this account the folder, rather than anything
    /// about the session or the request.
    ///
    /// 407 always is. 105 is also DSM's answer for a dead session, so it counts only once a
    /// request every account may make has succeeded. That proof is taken here even when a
    /// re-login already took it: a client without a re-authenticator (the SDK) never does, and a
    /// dead session must stay a run failure, not a folder skipped.
    fn refuses_listing_to_this_account(&self, error: &Error) -> bool {
        match error.api_code() {
            Some(407) => true,
            Some(105) => self.confirm_file_station_session().is_ok(),
            _ => false,
        }
    }

    /// Inspect one destination with a hard diagnostic budget.
    ///
    /// Unlike [`Self::remote_inventory`], this never recursively walks the target. It performs at
    /// most one bounded `getinfo` request and one bounded list page, examines at most six direct
    /// children, and returns at most five deterministic samples. Sync planning continues to use
    /// the complete recursive inventory; Doctor uses this narrow path so an unexpectedly large
    /// tree cannot turn an interactive health check into an unbounded scan.
    ///
    /// A caller that has just walked the destination itself wants
    /// [`Self::diagnostic_remote_inventory_of_existing_root`], which skips the opening `getinfo`
    /// as already answered rather than paying for it twice.
    pub fn diagnostic_remote_inventory(
        &self,
        root: &RemoteRoot,
    ) -> Result<DiagnosticRemoteInventory> {
        self.required_session()?;
        let started = Instant::now();
        let remaining = || {
            DIAGNOSTIC_INVENTORY_TIMEOUT
                .checked_sub(started.elapsed())
                .filter(|duration| !duration.is_zero())
                .ok_or(Error::OperationTimedOut {
                    operation: "bounded target diagnostic inventory",
                })
        };

        let info_parameters = vec![
            pair("path", json_array([root.as_str()])?),
            pair(
                "additional",
                json_array(["size", "time", "mount_point_type"])?,
            ),
        ];
        let mut info: GetInfoData = match self.call_bounded(
            "SYNO.FileStation.List",
            2,
            "getinfo",
            info_parameters,
            remaining()?,
        ) {
            Ok(Some(info)) => info,
            Ok(None) => {
                return Err(Error::InvalidResponse {
                    operation: "SYNO.FileStation.List.getinfo".to_owned(),
                    message: "successful response contained no path information".to_owned(),
                });
            }
            Err(error) if error.api_code() == Some(408) => {
                return Ok(DiagnosticRemoteInventory::absent_root());
            }
            Err(error) => return Err(error),
        };
        if info.files.len() != 1 {
            return Err(Error::InvalidResponse {
                operation: "SYNO.FileStation.List.getinfo".to_owned(),
                message: "target diagnostic expected exactly one path result".to_owned(),
            });
        }
        // File Station reports a missing path per entry as readily as it does at the envelope
        // level, so the same `408` has to be recognised in both places or the destination check
        // reports a malformed response where it means "that directory is not there".
        let root_item = match info
            .files
            .pop()
            .expect("length checked")
            .into_item("SYNO.FileStation.List", "getinfo")
        {
            Ok(item) => item,
            Err(error) if error.api_code() == Some(408) => {
                return Ok(DiagnosticRemoteInventory::absent_root());
            }
            Err(error) => return Err(error),
        };
        if root_item.path != root.as_str() || !root_item.isdir {
            return Err(Error::InvalidResponse {
                operation: "SYNO.FileStation.List.getinfo".to_owned(),
                message: "target diagnostic result was not the requested directory".to_owned(),
            });
        }
        if let Some(mount_type) = root_item
            .additional
            .and_then(|additional| additional.mount_point_type)
            .filter(|value| !value.trim().is_empty())
        {
            return Err(Error::RemoteMountRoot {
                path: root.as_str().to_owned(),
                mount_type,
            });
        }

        self.diagnostic_inventory_page(root, remaining()?)
    }

    /// The same bounded inventory, for a destination the caller has already inspected.
    ///
    /// [`Self::diagnostic_remote_inventory`] opens with a `getinfo` that establishes three things:
    /// the path exists, it is a directory, and it is not a mount boundary. The doctor's write
    /// permission check walks the destination one component at a time immediately beforehand and
    /// establishes exactly those three, for exactly that path, from the same `getinfo` method with
    /// the same `additional` fields -- it returns `RemoteMountRoot` for a mount boundary and a
    /// plain error for a non-directory, so a walk that reports the destination as existing has
    /// already ruled both out. Repeating the request costs a full round trip to re-learn it.
    ///
    /// Only for a caller holding that evidence. Every other path keeps the opening `getinfo`,
    /// which is what turns an absent destination into `absent_root` rather than an error.
    pub fn diagnostic_remote_inventory_of_existing_root(
        &self,
        root: &RemoteRoot,
    ) -> Result<DiagnosticRemoteInventory> {
        self.required_session()?;
        // The whole budget goes to the listing: there is no `getinfo` here to share it with.
        self.diagnostic_inventory_page(root, DIAGNOSTIC_INVENTORY_TIMEOUT)
    }

    /// The one bounded direct-child page both diagnostic inventories return.
    fn diagnostic_inventory_page(
        &self,
        root: &RemoteRoot,
        timeout: Duration,
    ) -> Result<DiagnosticRemoteInventory> {
        let parameters = vec![
            pair("folder_path", json_string(root.as_str())?),
            pair("offset", "0"),
            pair("limit", DIAGNOSTIC_INVENTORY_REQUEST_LIMIT.to_string()),
            pair("sort_by", json_string("name")?),
            pair("sort_direction", json_string("asc")?),
            pair("filetype", json_string("all")?),
            pair(
                "additional",
                json_array(["size", "time", "mount_point_type"])?,
            ),
        ];
        let data: ListData = self
            .call_bounded("SYNO.FileStation.List", 2, "list", parameters, timeout)?
            .ok_or_else(|| Error::InvalidResponse {
                operation: "SYNO.FileStation.List.list".to_owned(),
                message: "successful response contained no directory data".to_owned(),
            })?;
        if data.files.len() > DIAGNOSTIC_INVENTORY_REQUEST_LIMIT || data.total < data.files.len() {
            return Err(Error::InvalidResponse {
                operation: "SYNO.FileStation.List.list".to_owned(),
                message: "bounded diagnostic page exceeded its declared item budget".to_owned(),
            });
        }

        let mut files = data
            .files
            .into_iter()
            .map(|item| item.into_item("SYNO.FileStation.List", "list"))
            .collect::<Result<Vec<_>>>()?;
        files.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.path.cmp(&right.path))
        });
        let mut validated = Vec::with_capacity(files.len());
        let mut observed_paths = BTreeSet::new();
        for item in files {
            let (actual_parent, actual_name) = parent_and_name(&item.path)?;
            if actual_parent != root.as_str()
                || actual_name != item.name
                || item.name.is_empty()
                || item.name.contains('/')
                || item.name.contains('\\')
                || item.name.chars().any(char::is_control)
            {
                return Err(Error::InvalidResponse {
                    operation: "SYNO.FileStation.List.list".to_owned(),
                    message: "bounded diagnostic child escaped its requested parent".to_owned(),
                });
            }
            let relative = root.relative(&item.path)?;
            if relative.is_empty() {
                return Err(Error::InvalidResponse {
                    operation: "SYNO.FileStation.List.list".to_owned(),
                    message: "bounded diagnostic listing included its own root".to_owned(),
                });
            }
            if !observed_paths.insert(relative.clone()) {
                return Err(Error::InvalidResponse {
                    operation: "SYNO.FileStation.List.list".to_owned(),
                    message: "bounded diagnostic page contained a duplicate child".to_owned(),
                });
            }
            let kind = if item.isdir {
                EntryKind::Directory
            } else {
                EntryKind::File
            };
            let additional = item.additional.unwrap_or_default();
            let (size, mtime_seconds) =
                file_metadata("SYNO.FileStation.List.list", kind, &additional)?;
            let mount_boundary = additional
                .mount_point_type
                .is_some_and(|value| !value.trim().is_empty());
            let (relative_path, relative_path_truncated) =
                bounded_diagnostic_text(&relative, DIAGNOSTIC_RELATIVE_PATH_MAX_CHARS);
            let (name, name_truncated) =
                bounded_diagnostic_text(&item.name, DIAGNOSTIC_NAME_MAX_CHARS);
            validated.push(DiagnosticRemoteEntry {
                relative_path,
                relative_path_truncated,
                name,
                name_truncated,
                kind,
                size_bytes: (kind == EntryKind::File).then_some(size),
                mtime_seconds: (kind == EntryKind::File).then_some(mtime_seconds),
                mount_boundary,
            });
        }
        validated.truncate(DIAGNOSTIC_INVENTORY_SAMPLE_LIMIT);
        let sample = validated;
        let truncated_count = data.total.saturating_sub(sample.len());
        Ok(DiagnosticRemoteInventory {
            root_exists: true,
            total_entries: data.total,
            sample,
            truncated: truncated_count > 0,
            truncated_count,
            truncated_reason: (truncated_count > 0).then_some("sample_limit"),
            pages_requested: 1,
            traversal_depth: 1,
            deadline_ms: duration_millis_saturating(DIAGNOSTIC_INVENTORY_TIMEOUT),
        })
    }

    /// Discover shared-folder roots visible to the authenticated account with a hard budget.
    ///
    /// This is the default Standard/Extensive Doctor inventory when no destination was selected.
    /// It performs exactly one bounded `list_share` request, examines at most six wire entries,
    /// and returns at most five deterministic, validated directory samples. It does not select a
    /// destination and does not inspect or mutate any child of a returned shared folder.
    pub fn diagnostic_visible_shared_folders(&self) -> Result<DiagnosticRemoteInventory> {
        self.required_session()?;
        let parameters = vec![
            pair("offset", "0"),
            pair("limit", DIAGNOSTIC_INVENTORY_REQUEST_LIMIT.to_string()),
            pair("sort_by", json_string("name")?),
            pair("sort_direction", json_string("asc")?),
            pair("additional", json_array(["perm"])?),
        ];
        let data: ListShareData = self
            .call_bounded(
                "SYNO.FileStation.List",
                2,
                "list_share",
                parameters,
                DIAGNOSTIC_INVENTORY_TIMEOUT,
            )?
            .ok_or_else(|| Error::InvalidResponse {
                operation: "SYNO.FileStation.List.list_share".to_owned(),
                message: "successful response contained no shared-folder list".to_owned(),
            })?;
        let total = data.total.unwrap_or(data.shares.len());
        if data.shares.len() > DIAGNOSTIC_INVENTORY_REQUEST_LIMIT || total < data.shares.len() {
            return Err(Error::InvalidResponse {
                operation: "SYNO.FileStation.List.list_share".to_owned(),
                message: "bounded diagnostic page exceeded its declared item budget".to_owned(),
            });
        }

        let mut validated = Vec::with_capacity(data.shares.len());
        let mut observed_paths = BTreeSet::new();
        for share in data.shares {
            let root = RemoteRoot::parse(&share.path)?;
            if root.as_str() != root.share_path() {
                return Err(Error::InvalidResponse {
                    operation: "SYNO.FileStation.List.list_share".to_owned(),
                    message: "shared-folder diagnostic result was not a normalized root path"
                        .to_owned(),
                });
            }
            let name = share
                .name
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| root.share_name().to_owned());
            if name != root.share_name()
                || name.contains('/')
                || name.contains('\\')
                || name.chars().any(char::is_control)
            {
                return Err(Error::InvalidResponse {
                    operation: "SYNO.FileStation.List.list_share".to_owned(),
                    message: "shared-folder diagnostic name did not match its root path".to_owned(),
                });
            }
            if !observed_paths.insert(root.as_str().to_owned()) {
                return Err(Error::InvalidResponse {
                    operation: "SYNO.FileStation.List.list_share".to_owned(),
                    message: "bounded diagnostic page contained a duplicate shared-folder root"
                        .to_owned(),
                });
            }
            let (relative_path, relative_path_truncated) =
                bounded_diagnostic_text(root.as_str(), DIAGNOSTIC_RELATIVE_PATH_MAX_CHARS);
            let (name, name_truncated) = bounded_diagnostic_text(&name, DIAGNOSTIC_NAME_MAX_CHARS);
            validated.push(DiagnosticRemoteEntry {
                relative_path,
                relative_path_truncated,
                name,
                name_truncated,
                kind: EntryKind::Directory,
                size_bytes: None,
                mtime_seconds: None,
                mount_boundary: false,
            });
        }
        validated.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.relative_path.cmp(&right.relative_path))
        });
        validated.truncate(DIAGNOSTIC_INVENTORY_SAMPLE_LIMIT);
        let truncated_count = total.saturating_sub(validated.len());
        Ok(DiagnosticRemoteInventory {
            root_exists: true,
            total_entries: total,
            sample: validated,
            truncated: truncated_count > 0,
            truncated_count,
            truncated_reason: (truncated_count > 0).then_some("sample_limit"),
            pages_requested: 1,
            traversal_depth: 0,
            deadline_ms: duration_millis_saturating(DIAGNOSTIC_INVENTORY_TIMEOUT),
        })
    }

    /// Read everything DSM advertises, not merely the ten APIs this tool requires.
    ///
    /// Deliberately separate from `Self::discover`. Discovery feeds `required_spec` and
    /// therefore every call this client makes, and its map is decoded all-or-nothing: one
    /// third-party package advertising a malformed entry would break connection establishment
    /// itself. This read decodes entry by entry into an all-optional type instead, so a bad entry
    /// costs a line of output rather than the run.
    ///
    /// The `entry.cgi` to `query.cgi` fallback is reused rather than reimplemented: this request
    /// is subject to exactly the same reverse-proxy misrouting the fallback exists to survive.
    pub fn enumerate_all_apis(&self) -> Result<ApiCatalogue> {
        let raw = match self.enumerate_all_apis_at("entry.cgi") {
            Ok(raw) => raw,
            Err(first_error) => match self.enumerate_all_apis_at("query.cgi") {
                Ok(raw) => raw,
                Err(second_error) => {
                    return Err(Error::Message(format!(
                        "DSM capability enumeration failed through the reverse proxy; \
                         entry.cgi: {first_error}; query.cgi fallback: {second_error}"
                    )));
                }
            },
        };
        let mut catalogue = ApiCatalogue::default();
        for (name, value) in raw {
            match serde_json::from_value::<DiscoveredApi>(value) {
                Ok(api) => {
                    catalogue.apis.insert(name, api);
                }
                // Counted, never dropped silently: a DSM advertising an API entry this shape
                // cannot describe is itself worth a line of the report.
                Err(_) => catalogue.unusable_entries += 1,
            }
        }
        Ok(catalogue)
    }

    fn enumerate_all_apis_at(&self, cgi: &str) -> Result<BTreeMap<String, Value>> {
        let url = endpoint_url(&self.base, cgi)?;
        let fields = vec![
            pair("api", "SYNO.API.Info"),
            pair("version", "1"),
            pair("method", "query"),
            // Documented since DSM 4.0 and unauthenticated: the location of SYNO.API.Info is
            // fixed precisely so a client can always ask this question.
            pair("query", "all"),
        ];
        self.send_form_with_retry(url, fields, "SYNO.API.Info", 1, "query", true)?
            .ok_or_else(|| Error::InvalidResponse {
                operation: "SYNO.API.Info.query".to_owned(),
                message: "successful response contained no API map".to_owned(),
            })
    }

    /// Present the same read-only request once per variant, varying only how the session is
    /// carried.
    ///
    /// This is the one measurement that separates "the session is rejected because of how this
    /// client presents it" from "the session is rejected because the path does not carry it".
    /// Every variant is `list_share` with `limit=1` -- the same bounded, non-mutating call
    /// [`Self::confirm_file_station_session`] already makes -- so the only variable is the
    /// channel.
    ///
    /// The variants run in a fixed order with [`SessionChannels::All`] first, so the probe
    /// reproduces the run's own behaviour before it starts changing anything.
    /// The variant that needs its own session is left for [`Self::probe_tokenless_sid_field`],
    /// which the caller runs against a separately established client: this method has one session
    /// and cannot make another without the password, which it deliberately never sees.
    pub fn probe_session_channels(
        &self,
        tokenless_unavailable: &'static str,
    ) -> Result<[ChannelProbe; SESSION_CHANNEL_VARIANTS]> {
        self.required_session()?;
        self.validate_api("SYNO.FileStation.List", 2)?;
        let mut probes = [ChannelProbe::unrun(SessionChannels::All); SESSION_CHANNEL_VARIANTS];
        for (slot, channels) in SessionChannels::ABLATION_ORDER.iter().enumerate() {
            self.cancellation.check()?;
            probes[slot] = if channels.needs_tokenless_login() {
                ChannelProbe::skipped(*channels, tokenless_unavailable)
            } else {
                self.probe_one_session_channel(*channels)?
            };
        }
        Ok(probes)
    }

    /// The documented `_sid` request field alone, against this client's own session.
    ///
    /// Meant to be called on a client whose session was established by
    /// [`Self::login_without_syno_token`]; nothing here enforces that, because the point of the
    /// variant is what DSM answers rather than what the client believes it holds.
    pub fn probe_tokenless_sid_field(&self) -> Result<ChannelProbe> {
        self.validate_api("SYNO.FileStation.List", 2)?;
        self.probe_one_session_channel(SessionChannels::SidFieldOnlyTokenlessLogin)
    }

    /// One ablation variant: build the request by hand so the channel is explicit.
    ///
    /// The production header helpers are deliberately untouched. They derive what to attach from
    /// session state, which is exactly the behaviour under test, so a probe that reused them
    /// could not vary the thing it exists to vary.
    fn probe_one_session_channel(&self, channels: SessionChannels) -> Result<ChannelProbe> {
        let session = self.required_session()?;
        let url = self.api_url("SYNO.FileStation.List")?;
        let mut fields = vec![
            pair("api", "SYNO.FileStation.List"),
            pair("version", "2"),
            pair("method", "list_share"),
            pair("offset", "0"),
            pair("limit", "1"),
        ];
        if channels.sends_sid_field() {
            fields.push(pair("_sid", session.sid.to_string()));
        }
        if channels.sends_token_field()
            && let Some(token) = &session.syno_token
        {
            fields.push(pair("SynoToken", token.to_string()));
        }
        let fields = Zeroizing::new(fields);

        let mut record = ApiCallDetail::started(
            "SYNO.FileStation.List",
            "list_share",
            2,
            route_text(&url),
            RequestTransport::Form,
        );
        // Reported from the selector rather than from session state: for this request the two
        // deliberately disagree, and the selector is the truth on the wire.
        record.session = SessionTransport {
            cookie_header: channels.sends_cookie_header(),
            syno_token_header: channels.sends_token_header() && session.syno_token.is_some(),
            sid_field: channels.sends_sid_field(),
            syno_token_field: channels.sends_token_field() && session.syno_token.is_some(),
        };
        record.request_fields = u16::try_from(fields.len()).unwrap_or(u16::MAX);
        let timeout = self.remaining_control_timeout(SESSION_CONFIRMATION_TIMEOUT)?;
        record.timeout_ms = duration_millis_saturating(timeout);
        self.observe(ApiObservation::CallStarted(record));

        let mut facts = ResponseFacts::default();
        let started = Instant::now();
        let outcome = self
            .with_selected_session_headers(self.http.post(url), channels)?
            .timeout(timeout)
            .form(&*fields)
            .send()
            .map_err(|source| Error::Http {
                operation: "SYNO.FileStation.List.list_share".to_owned(),
                source,
            })
            .and_then(|response| {
                decode_response_observed::<ListShareData>(
                    response,
                    "SYNO.FileStation.List",
                    "list_share",
                    &mut facts,
                )
            });
        record.elapsed_ms = duration_millis_saturating(started.elapsed());
        apply_response_facts(&mut record, facts);
        apply_outcome(&mut record, &outcome, "SYNO.FileStation.List");
        self.observe(ApiObservation::CallCompleted(record));
        Ok(ChannelProbe {
            channels,
            outcome: record.outcome,
            dsm_code: record.dsm_code,
            http_status: record.http_status,
            elapsed_ms: record.elapsed_ms,
            skipped: None,
        })
    }

    /// Attach only the session headers a probe asked for.
    ///
    /// Separate from [`Self::with_blocking_session_headers`] on purpose: that one is the
    /// production path and stays exactly as it is, so nothing sync does changes because a
    /// diagnostic wanted a selector.
    fn with_selected_session_headers(
        &self,
        mut request: reqwest::blocking::RequestBuilder,
        channels: SessionChannels,
    ) -> Result<reqwest::blocking::RequestBuilder> {
        if let Some(headers) = self.session_headers()? {
            if channels.sends_cookie_header() {
                request = request.header(COOKIE, headers.cookie);
            }
            if channels.sends_token_header()
                && let Some(token) = headers.syno_token
            {
                request = request.header(X_SYNO_TOKEN_HEADER, token);
            }
        }
        Ok(request)
    }

    /// Read File Station's own per-account capability report.
    ///
    /// `SYNO.FileStation.Info` version 2 `get` takes no parameters and is documented since
    /// DSM 6.0. It is the only documented, non-admin call that names the host serving the
    /// request, which is why the diagnostic makes it twice: a hostname that differs between two
    /// calls of one run is the only positive evidence of a path that does not reach one host.
    pub fn file_station_info(&self) -> Result<FileStationInfo> {
        let info: FileStationInfoWire = self
            .call_bounded(
                "SYNO.FileStation.Info",
                2,
                "get",
                Vec::new(),
                SESSION_CONFIRMATION_TIMEOUT,
            )?
            .ok_or_else(|| Error::InvalidResponse {
                operation: "SYNO.FileStation.Info.get".to_owned(),
                message: "successful response contained no File Station information".to_owned(),
            })?;
        let protocols = info
            .support_virtual_protocol
            .as_ref()
            .and_then(virtual_protocol_text)
            .or_else(|| {
                info.support_virtual
                    .as_ref()
                    .and_then(virtual_protocol_text)
            });
        Ok(FileStationInfo {
            hostname: info
                .hostname
                .filter(|hostname| !hostname.is_empty())
                .map(|hostname| BoundedText::sanitized(&hostname)),
            is_manager: info.is_manager,
            support_sharing: info.support_sharing,
            support_virtual_protocol: protocols
                .filter(|protocols| !protocols.is_empty())
                .map(|protocols| BoundedText::sanitized(&protocols)),
        })
    }

    /// Exercise one advertised, read-only capability and report only how DSM answered.
    ///
    /// The API name, method, and version are compile-time literals from the caller, and the CGI
    /// path is routed through `endpoint_url`, which confines it to the configured origin and
    /// `webapi/` prefix. Nothing here can reach an API the caller did not name.
    pub fn probe_capability(&self, spec: CapabilityProbeSpec) -> Result<CapabilityProbe> {
        let session = self.required_session()?;
        let url = endpoint_url(&self.base, spec.cgi_path)?;
        let mut fields = vec![
            pair("api", spec.api),
            pair("version", spec.version.to_string()),
            pair("method", spec.method),
        ];
        fields.extend(spec.parameters.iter().cloned());
        fields.push(pair("_sid", session.sid.to_string()));
        if let Some(token) = &session.syno_token {
            fields.push(pair("SynoToken", token.to_string()));
        }
        let fields = Zeroizing::new(fields);

        let mut record = ApiCallDetail::started(
            spec.api,
            spec.method,
            spec.version,
            route_text(&url),
            RequestTransport::Form,
        );
        record.session = self.session_transport(&fields);
        record.request_fields = u16::try_from(fields.len()).unwrap_or(u16::MAX);
        let timeout = self.remaining_control_timeout(SESSION_CONFIRMATION_TIMEOUT)?;
        record.timeout_ms = duration_millis_saturating(timeout);
        self.observe(ApiObservation::CallStarted(record));

        let mut facts = ResponseFacts::default();
        let started = Instant::now();
        let outcome = self
            .with_blocking_session_headers(self.http.post(url))?
            .timeout(timeout)
            .form(&*fields)
            .send()
            .map_err(|source| Error::Http {
                operation: format!("{}.{}", spec.api, spec.method),
                source,
            })
            .and_then(|response| {
                decode_response_observed::<Value>(response, spec.api, spec.method, &mut facts)
            });
        record.elapsed_ms = duration_millis_saturating(started.elapsed());
        apply_response_facts(&mut record, facts);
        apply_outcome(&mut record, &outcome, spec.api);
        self.observe(ApiObservation::CallCompleted(record));
        Ok(CapabilityProbe {
            api: spec.api,
            method: spec.method,
            version: spec.version,
            outcome: record.outcome,
            dsm_code: record.dsm_code,
            http_status: record.http_status,
            elapsed_ms: record.elapsed_ms,
        })
    }

    pub fn create_folder(&self, remote_path: &str) -> Result<()> {
        let (parent, name) = parent_and_name(remote_path)?;
        let parameters = vec![
            pair("folder_path", json_array([parent])?),
            pair("name", json_array([name])?),
            pair("force_parent", "true"),
        ];
        match self.call::<Value>(
            "SYNO.FileStation.CreateFolder",
            2,
            "create",
            parameters,
            true,
        ) {
            Ok(_) => Ok(()),
            // "Already exists" is the answer the run wanted when what exists is a folder: a
            // retried create whose first attempt landed, or a folder another writer made since
            // planning. Only something else in its place is a refusal of this path.
            Err(error) if error.api_code() == Some(414) => {
                match self.remote_path_state(remote_path) {
                    Ok(RemotePathState::Directory) => Ok(()),
                    Ok(_) => Err(self.path_refusal(error, remote_path)),
                    Err(probe) => Err(naming_remote_path(probe, remote_path)),
                }
            }
            Err(error) => Err(self.path_refusal(error, remote_path)),
        }
    }

    /// The names DSM lists directly under `remote_dir`, exactly as it lists them: protected and
    /// DSM-managed names included, no ignore rules applied.
    ///
    /// One non-recursive, fully paginated listing, read twice when the first pass disagrees with
    /// DSM's `total`, as the walk reads a folder. A folder that does not exist has no children. A
    /// listing DSM returns short in the same way twice (Access-Based Enumeration) is returned with
    /// `complete: false`, so a caller deciding that a name is *absent* can refuse to.
    pub fn list_child_names(
        &self,
        remote_dir: &str,
        cancellation: &CancellationToken,
    ) -> Result<RemoteChildNames> {
        match self.list_directory(remote_dir, cancellation) {
            Ok(read) => Ok(RemoteChildNames {
                names: read.items.into_iter().map(|item| item.name).collect(),
                complete: read.whole,
            }),
            Err(error) if error.api_code() == Some(408) => Ok(RemoteChildNames {
                names: Vec::new(),
                complete: true,
            }),
            Err(error) => Err(error),
        }
    }

    /// Whether DSM offers the Rename API this tool calls. Optional: only a case-only rename needs it.
    pub fn supports_rename(&self) -> bool {
        self.validate_api("SYNO.FileStation.Rename", 2).is_ok()
    }

    /// Rename `remote_path` to `new_name` in the same folder, and return the new absolute path.
    ///
    /// Both the source and the result must lie inside `root`, and `new_name` is one path component.
    /// Session-recovered but never retried: a resend after a rename that landed would find the
    /// source gone. DSM answering `success` is not taken as proof; `getinfo` must then find the new
    /// path, or this fails with [`Error::ContentVerificationFailed`] naming it. A refusal of this
    /// path (414: the new name is taken) is [`Error::RemoteRefused`].
    pub fn rename(&self, root: &RemoteRoot, remote_path: &str, new_name: &str) -> Result<String> {
        let destination = self.rename_request(root, remote_path, new_name)?;
        match self.remote_path_state(&destination) {
            Ok(RemotePathState::Absent) => Err(Error::ContentVerificationFailed(destination)),
            Ok(_) => Ok(destination),
            Err(error) => Err(naming_remote_path(error, &destination)),
        }
    }

    /// [`Self::rename`], answering with what the new path holds: the `getinfo` that verifies the
    /// rename is also the deposit's check of the published file, so it is not asked twice.
    pub fn rename_reporting(
        &self,
        root: &RemoteRoot,
        remote_path: &str,
        new_name: &str,
    ) -> Result<RemotePathState> {
        let destination = self.rename_request(root, remote_path, new_name)?;
        match self.remote_path_state(&destination) {
            Ok(RemotePathState::Absent) => Err(Error::ContentVerificationFailed(destination)),
            Ok(state) => Ok(state),
            Err(error) => Err(naming_remote_path(error, &destination)),
        }
    }

    /// The `Rename` request alone, unverified: for a step whose outcome the next step proves (the
    /// deposit moving a previous version aside, which the publishing rename and its `getinfo`
    /// settle). Same validation, same single attempt.
    pub fn rename_unverified(
        &self,
        root: &RemoteRoot,
        remote_path: &str,
        new_name: &str,
    ) -> Result<()> {
        self.rename_request(root, remote_path, new_name).map(|_| ())
    }

    fn rename_request(
        &self,
        root: &RemoteRoot,
        remote_path: &str,
        new_name: &str,
    ) -> Result<String> {
        validate_mutation_target(root, remote_path)?;
        let (parent, _) = parent_and_name(remote_path)?;
        let destination = format!("{parent}/{new_name}");
        if new_name.contains('/') {
            return Err(Error::UnsafeRemotePath {
                path: destination,
                reason: "a new name must be a single path component".to_owned(),
            });
        }
        validate_mutation_target(root, &destination)?;
        self.refuse_comma_ambiguity(remote_path, "rename")?;
        let parameters = vec![
            pair("path", json_array([remote_path])?),
            pair("name", json_array([new_name])?),
        ];
        self.call::<Value>("SYNO.FileStation.Rename", 2, "rename", parameters, false)
            .map_err(|error| self.path_refusal(error, remote_path))?;
        Ok(destination)
    }

    pub fn upload(&self, local: &LocalEntry, remote_file: &str) -> Result<()> {
        self.upload_observed(local, remote_file, None, &CancellationToken::default())
    }

    pub fn upload_observed(
        &self,
        local: &LocalEntry,
        remote_file: &str,
        observer: Option<UploadObserver>,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        self.upload_observed_with_policy(local, remote_file, observer, true, true, cancellation)
    }

    fn upload_observed_with_policy(
        &self,
        local: &LocalEntry,
        remote_file: &str,
        observer: Option<UploadObserver>,
        overwrite: bool,
        create_parents: bool,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        // A file the rate cap cannot carry within the upload deadline was sent `retries + 1`
        // times per run, each attempt timing out, and never converged (ADV-R-10). Refused before
        // the first byte instead, naming the file and the setting to change.
        let ceiling = UploadBounds::for_upload(self.upload_timeout, local.size).ceiling;
        if let Some(minimum) = self.minimum_upload_duration(local.size)
            && minimum > ceiling
        {
            return Err(Error::Configuration(format!(
                "uploading {:?} ({} bytes) takes at least {} s at --max-rate {} bytes/s, longer \
                 than the {} s one attempt may take (--timeout {} s, or the time this size needs \
                 at {} bytes/s), so it could never finish; raise --timeout or --max-rate",
                local.relative,
                local.size,
                minimum.as_secs(),
                self.max_upload_rate().unwrap_or_default(),
                ceiling.as_secs(),
                self.upload_timeout.as_secs(),
                UPLOAD_MINIMUM_RATE
            )));
        }
        // A session refusal means DSM discarded the request before writing anything, so the
        // transfer is sent again from the start under the replacement session. That resend is one
        // more send of this upload, and is numbered as one: the observer counts sends, and seeing
        // attempt 1 a second time made the CLI cancel the whole run (ADV3-P-1). It is not counted
        // as a transport retry; the re-login is counted in `reauthentications`, and the sends it
        // allows are bounded by the re-login budget.
        let sent = Cell::new(0_u32);
        let result = self.with_session_recovery(|| {
            self.upload_observed_inner(
                local,
                remote_file,
                observer.clone(),
                overwrite,
                create_parents,
                &sent,
                cancellation,
            )
        });
        if let Some(observer) = observer {
            let _ = observer(if result.is_ok() {
                UploadTransferEvent::Completed
            } else {
                UploadTransferEvent::Failed
            });
        }
        result.map_err(|error| self.path_refusal(error, remote_file))
    }

    /// One upload's attempts under one session. `sent` counts every send this upload has made,
    /// across sessions, so each attempt is numbered after all the sends before it.
    #[allow(clippy::too_many_arguments)]
    fn upload_observed_inner(
        &self,
        local: &LocalEntry,
        remote_file: &str,
        observer: Option<UploadObserver>,
        overwrite: bool,
        create_parents: bool,
        sent: &Cell<u32>,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        let (remote_parent, remote_name) = parent_and_name(remote_file)?;
        let observer_cancelled = Arc::new(AtomicBool::new(false));
        let source_changed = Arc::new(AtomicBool::new(false));
        let first_attempt = sent.get();
        // The index of this session's last attempt. Raised once, by one, when the last attempt
        // tore an in-place overwrite (ADV-R-6); see `last_attempt_failed_in_transport`.
        let mut last_attempt = self.retries;
        let mut tear_found: Option<Error> = None;
        let mut attempt = 0_u32;
        loop {
            cancellation.check()?;
            let number = sent.get().saturating_add(1);
            sent.set(number);
            if observer.as_ref().is_some_and(|observer| {
                !observer(UploadTransferEvent::AttemptStarted { attempt: number })
            }) {
                return Err(Error::Cancelled);
            }
            verify_local_snapshot(local)?;
            let file = File::open(&local.full_path).map_err(|source| Error::FileIo {
                path: local.full_path.clone(),
                source,
            })?;
            verify_open_file_snapshot(local, &file)?;
            // A fresh accumulator per attempt: a retry re-reads the file from the start, so a
            // hasher carried across attempts would fingerprint the file twice over.
            let streamed = local
                .content_md5
                .map(|_| Arc::new(Mutex::new(StreamedBody::new())));
            let reader = ObservedReader {
                inner: file,
                observer: observer.clone(),
                cancelled: Arc::clone(&observer_cancelled),
                throttle: upload_throttle(self.upload_rate_limit.as_ref(), cancellation),
                cancellation: cancellation.clone(),
                streamed: streamed.clone(),
                source_guard: Some(SourceGuard {
                    local: local.clone(),
                    changed: Arc::clone(&source_changed),
                }),
                retired: None,
            };
            let (chunks, body_chunks) = tokio::sync::mpsc::channel(UPLOAD_BODY_CHANNEL_CHUNKS);
            let progress = Arc::new(UploadProgress::new());
            let body = UploadBody {
                chunks: body_chunks,
                progress: Arc::clone(&progress),
            };
            let part = AsyncPart::stream_with_length(reqwest::Body::wrap(body), local.size)
                .file_name(remote_name.to_owned())
                .mime_str("application/octet-stream")
                .map_err(|source| Error::Http {
                    operation: format!("preparing upload for {}", local.full_path.display()),
                    source,
                })?;
            let session = self.required_session()?;
            let mut form = AsyncForm::new()
                .text("api", "SYNO.FileStation.Upload")
                .text("version", "2")
                .text("method", "upload")
                .text("path", remote_parent.to_owned())
                .text("create_parents", create_parents.to_string())
                .text("overwrite", overwrite.to_string())
                .text("mtime", local.mtime_ms.to_string())
                .text("_sid", session.sid.to_string());
            let syno_token_attached = session.syno_token.is_some();
            if let Some(token) = &session.syno_token {
                form = form.text("SynoToken", token.to_string());
            }
            // Synology requires the binary part to be last.
            form = form.part("file", part);

            let url = self.api_url("SYNO.FileStation.Upload")?;
            let operation = format!("uploading {}", local.relative);
            let mut record = ApiCallDetail::started(
                "SYNO.FileStation.Upload",
                "upload",
                2,
                route_text(&url),
                RequestTransport::Multipart,
            );
            record.attempt = number;
            record.max_attempts = first_attempt.saturating_add(last_attempt).saturating_add(1);
            // The multipart form carries the same session material the form path does, built
            // field by field just above; describe it the same way rather than re-deriving it.
            record.session = SessionTransport {
                cookie_header: true,
                syno_token_header: syno_token_attached,
                sid_field: true,
                syno_token_field: syno_token_attached,
            };
            record.request_bytes = local.size;
            record.timeout_ms = duration_millis_saturating(self.upload_timeout);
            self.observe(ApiObservation::CallStarted(record));
            let started = Instant::now();
            let request = self
                .with_async_session_headers(self.upload_http.post(url))?
                .multipart(form);
            let mut facts = ResponseFacts::default();
            let bounds = UploadBounds::for_upload(self.upload_timeout, local.size);
            let result = match run_upload_request(
                request,
                reader,
                chunks,
                progress,
                bounds,
                UploadLabel {
                    operation: operation.clone(),
                    relative: local.relative.clone(),
                    size: local.size,
                },
                cancellation.clone(),
            ) {
                Ok(response) => decode_collected_response::<Value>(
                    &response,
                    "SYNO.FileStation.Upload",
                    "upload",
                    &mut facts,
                )
                .map(|_| ()),
                Err(error) => Err(error),
            };
            record.elapsed_ms = duration_millis_saturating(started.elapsed());
            apply_response_facts(&mut record, facts);
            apply_outcome(&mut record, &result, "SYNO.FileStation.Upload");
            self.observe(ApiObservation::CallCompleted(record));
            let result = prioritize_observer_cancellation(&observer_cancelled, result);
            // Refused by the reader before the closing boundary, so DSM never received a complete
            // body and committed nothing. Reported as the change it was, not as a transport fault
            // to be retried.
            let result = if source_changed.load(Ordering::Acquire) && result.is_err() {
                Err(Error::SourceChanged(local.full_path.clone()))
            } else {
                result
            };
            match result {
                Ok(()) => {
                    verify_local_snapshot(local)?;
                    self.verify_upload_landed(
                        local,
                        remote_file,
                        streamed.as_deref(),
                        cancellation,
                    )?;
                    return Ok(());
                }
                // The extra attempt failed some other way: the tear it was spent on is still on
                // the NAS, and saying only how this attempt failed would hide it.
                Err(error) if tear_found.is_some() && !retryable(&error) => {
                    return Err(torn_overwrite_error(&error, remote_file));
                }
                Err(error) if attempt < last_attempt && retryable(&error) => {
                    self.count_retry();
                    verify_local_snapshot(local)?;
                    if let Some(expected) = local.content_md5 {
                        let actual_local = crate::local::hash_file_snapshot(local, cancellation)?;
                        if !content_evidence_matches(expected, actual_local) {
                            return Err(Error::SourceChanged(local.full_path.clone()));
                        }
                        // "Did the attempt that failed in transport land anyway?" is the same claim
                        // the success path checks, so it takes the same evidence -- and a
                        // reconciliation that used to re-transfer the whole file before deciding
                        // whether to re-transmit it now costs two control requests.
                        match self.earlier_attempt_landed(
                            local,
                            remote_file,
                            expected,
                            cancellation,
                        ) {
                            Ok(true) => return Ok(()),
                            Ok(false) => {}
                            Err(probe_error) if retryable(&probe_error) => {}
                            Err(probe_error) => return Err(probe_error),
                        }
                    }
                    retry_pause_cancellable(attempt, cancellation)?;
                }
                Err(error) if retryable(&error) => {
                    match self.last_attempt_failed_in_transport(
                        local,
                        remote_file,
                        error,
                        cancellation,
                    ) {
                        LastAttempt::Settled(result) => {
                            return result.map_err(|error| match tear_found {
                                Some(_) => torn_overwrite_error(&error, remote_file),
                                None => error,
                            });
                        }
                        // The probe reached DSM, so the link is back: one more full attempt
                        // repairs the tear in this run. Exactly one, never a loop; a placeholder
                        // write is never made, because it could race DSM completing a good copy
                        // and leaves fewer bytes on the NAS than the source has.
                        LastAttempt::Torn(error) if tear_found.is_none() => {
                            self.count_retry();
                            tear_found = Some(error);
                            last_attempt = last_attempt.saturating_add(1);
                        }
                        LastAttempt::Torn(error) => {
                            return Err(torn_overwrite_error(&error, remote_file));
                        }
                    }
                }
                Err(error) => return Err(error),
            }
            attempt = attempt.saturating_add(1);
        }
    }

    /// The answer for an upload whose last attempt failed in transport.
    ///
    /// The bytes may have landed after all, and then the upload succeeded: the same question, and
    /// the same evidence, as the retry path. Otherwise the destination is whatever DSM left. If DSM
    /// writes an overwrite in place, sizes it up front and applies the `mtime` field before the body
    /// arrives, that is a file with this one's size and time and not its content, and the next
    /// `metadata` comparison would call it unchanged for good (ADV-R-6, unverified on a NAS). That
    /// is detectable only now, so the failure says so, naming the path and the repair.
    fn last_attempt_failed_in_transport(
        &self,
        local: &LocalEntry,
        remote_file: &str,
        error: Error,
        cancellation: &CancellationToken,
    ) -> LastAttempt {
        let Some(expected) = local.content_md5 else {
            return LastAttempt::Settled(Err(error));
        };
        if cancellation.is_cancelled() {
            return LastAttempt::Settled(Err(error));
        }
        let facts = match self.remote_file_facts(remote_file) {
            Ok(Some(facts)) => facts,
            Ok(None) => return LastAttempt::Settled(Err(error)),
            // The link is still down, so the probe says nothing the transfer's own error does
            // not, and the error keeps its kind.
            Err(probe) if retryable(&probe) => return LastAttempt::Settled(Err(error)),
            Err(probe) => {
                return LastAttempt::Settled(Err(Error::Message(format!(
                    "{error}; checking what the failed upload left at {remote_file:?} also failed: {probe}"
                ))));
            }
        };
        let looks_complete = facts.size == local.size
            && facts
                .mtime_seconds
                .is_none_or(|reported| crate::plan::mtimes_agree(local.mtime_ms, reported));
        if !looks_complete {
            return LastAttempt::Settled(Err(error));
        }
        match self.uploaded_digest_matches(remote_file, local.size, expected, cancellation) {
            Ok(true) => {
                self.note_uploaded_mtime(local, facts.mtime_seconds);
                LastAttempt::Settled(Ok(()))
            }
            Ok(false) => LastAttempt::Torn(error),
            Err(probe) => LastAttempt::Settled(Err(Error::Message(format!(
                "{error}; the NAS copy of {remote_file:?} now has this file's size and modification \
                 time, and its content could not be checked ({probe}); run once with --compare \
                 content to make sure it is whole"
            )))),
        }
    }

    /// Prove an upload source is present, unchanged and openable, without reading it.
    ///
    /// The cheap half of the preflight, and the right one wherever the question is "can this
    /// transfer still happen" rather than "is this content still what was planned". It stats the
    /// path, refuses a symlink or a non-file, compares the size and modification time against the
    /// snapshot, and opens the file — which is what proves a destructive type replacement will not
    /// destroy remote data for a source that cannot be read back.
    ///
    /// The digest re-check that [`Self::preflight_upload_source`] adds costs a full read and a full
    /// MD5/CRC32/SHA-256 pass per file. Every upload carries a fingerprint, so calling the strong
    /// form where the cheap one answers the question meant a `--delete` run read and hashed every
    /// uploaded file four times over on a two-core NAS.
    pub fn preflight_upload_readable(&self, local: &LocalEntry) -> Result<()> {
        verify_local_snapshot(local)?;
        let file = File::open(&local.full_path).map_err(|source| Error::FileIo {
            path: local.full_path.clone(),
            source,
        })?;
        verify_open_file_snapshot(local, &file)
    }

    /// Validate and open an upload source before any destructive type replacement begins, and
    /// prove its content still matches the fingerprint the plan recorded.
    ///
    /// For the call sites whose next step destroys data on the strength of this content: a
    /// server-side copy, whose destination is verified against a digest taken from *this* file, and
    /// a mirror deletion guarded by a copy having landed. Everywhere else,
    /// [`Self::preflight_upload_readable`] answers the question without the read.
    pub fn preflight_upload_source(
        &self,
        local: &LocalEntry,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        self.preflight_upload_readable(local)?;
        if let Some(expected) = local.content_md5 {
            let actual = crate::local::hash_file_snapshot(local, cancellation)?;
            if !content_evidence_matches(expected, actual) {
                return Err(Error::SourceChanged(local.full_path.clone()));
            }
        }
        Ok(())
    }

    pub fn delete_non_recursive(&self, root: &RemoteRoot, remote_path: &str) -> Result<()> {
        validate_delete_target(root, remote_path)?;
        self.refuse_comma_ambiguity(remote_path, "delete")?;
        let parameters = vec![
            pair("path", json_array([remote_path])?),
            pair("recursive", "false"),
        ];
        // Named, but kept an `Error::Api`: the delete loop decides per code whether a refusal
        // concerns this entry or every entry after it.
        self.call::<Value>("SYNO.FileStation.Delete", 2, "delete", parameters, false)
            .map_err(|error| naming_remote_path(error, remote_path))?;
        Ok(())
    }

    fn discover(&self) -> Result<HashMap<String, ApiSpec>> {
        let first = self.discover_at("entry.cgi");
        match first {
            Ok(apis) => Ok(apis),
            Err(first_error) => match self.discover_at("query.cgi") {
                Ok(apis) => Ok(apis),
                Err(second_error) => {
                    // Named for the route it really took. "Through the reverse proxy" was said of
                    // every failure, including a direct connection and one an environment
                    // forward proxy swallowed, which sent operators to the wrong machine.
                    let route = match &self.forward_proxy {
                        Some(proxy) => format!(" through the {proxy}"),
                        None => format!(" at {}", self.base.origin().ascii_serialization()),
                    };
                    let message = format!(
                        "{DISCOVERY_FAILED_PREFIX}{route}; entry.cgi: {first_error}; query.cgi fallback: {second_error}"
                    );
                    if discovery_route_returned_response(&first_error)
                        || discovery_route_returned_response(&second_error)
                    {
                        Err(Error::InvalidResponse {
                            operation: DISCOVERY_FAILURE_OPERATION.to_owned(),
                            message,
                        })
                    } else {
                        Err(Error::Message(message))
                    }
                }
            },
        }
    }

    fn discover_at(&self, cgi: &str) -> Result<HashMap<String, ApiSpec>> {
        let url = endpoint_url(&self.base, cgi)?;
        let fields = vec![
            pair("api", "SYNO.API.Info"),
            pair("version", "1"),
            pair("method", "query"),
            pair("query", DISCOVERY_APIS.join(",")),
        ];
        self.send_form_with_retry(url, fields, "SYNO.API.Info", 1, "query", true)?
            .ok_or_else(|| Error::InvalidResponse {
                operation: "SYNO.API.Info.query".to_owned(),
                message: "successful response contained no API map".to_owned(),
            })
    }

    /// Read every page of one directory listing, and require the pages to describe one directory.
    ///
    /// A directory large enough to paginate is checked once per page so a Ctrl-C during the
    /// remote scan is not held until the whole directory has been drained.
    ///
    /// Pagination is by offset into a server-side sort, so a concurrent change between two pages
    /// silently shifts the entries that have not been read yet. A deletion among the entries page
    /// one already returned moves every later entry down by one: the entry that was at the next
    /// offset is never returned, and because `total` drops by one as well, the arrival count still
    /// matches what the last page claimed. The **only** evidence left is that the two pages
    /// disagreed about `total`, which is why that — not the final count alone — is what this
    /// checks.
    ///
    /// A short inventory must never be returned as a complete one. Downstream, a remote entry
    /// missing from the inventory is planned as an upload to a path that in fact exists, and the
    /// upload overwrites it; a directory whose children went missing can also be proposed for
    /// deletion. So a walk whose pages disagree is discarded and taken again from offset 0.
    ///
    /// Two disagreements are not all alike, and neither fails the walk any more. An arrival count
    /// that differs from a `total` which held still — the *same* entries on both passes — is DSM
    /// counting entries it does not return (Access-Based Enumeration hiding what the account cannot
    /// read, or managed names it filters). A `total` that moved between pages on both passes is a
    /// directory written to while it was listed. Either listing is returned marked not whole, so
    /// the caller withholds every deletion inside it and names the folder.
    ///
    /// A folder written to that steadily (an application's log folder) would be written to on the
    /// next run too, so it is not a transient failure to retry: failing the run, or calling it
    /// partial, re-triggered a realtime profile forever (ADV3-P-7). What the second pass did
    /// return is kept; an entry it missed is simply not in the inventory, which can only plan an
    /// upload, and every upload is guarded by its own precondition.
    fn list_directory(
        &self,
        folder: &str,
        cancellation: &CancellationToken,
    ) -> Result<DirectoryRead> {
        let first = self.list_directory_pass(folder, cancellation)?;
        if first.is_whole() {
            return Ok(DirectoryRead {
                items: first.items,
                whole: true,
            });
        }
        let second = self.list_directory_pass(folder, cancellation)?;
        if second.is_whole() {
            return Ok(DirectoryRead {
                items: second.items,
                whole: true,
            });
        }
        Ok(DirectoryRead {
            items: second.items,
            whole: false,
        })
    }

    /// List every folder of one wave of the walk, concurrently when there is more than one, and
    /// return the answers in the order the folders were given.
    ///
    /// Bounded by [`LIST_LANES`] through the wave's width, so no more requests are in flight than a
    /// two-core NAS was already asked to serve for MD5. Each folder keeps its own retry, session
    /// recovery and two-pass stability check through [`Self::list_directory`]; a failure belongs to
    /// the folder it happened in, and the caller reads the answers in order.
    fn list_wave(
        &self,
        wave: &[(String, Option<String>)],
        cancellation: &CancellationToken,
    ) -> Vec<Result<DirectoryRead>> {
        if let [(folder, _)] = wave {
            return vec![self.list_directory(folder, cancellation)];
        }
        self.floor.list_waves.fetch_add(1, Ordering::AcqRel);
        self.floor
            .list_parallel_folders
            .fetch_add(wave.len(), Ordering::AcqRel);
        thread::scope(|scope| {
            let lanes: Vec<_> = wave
                .iter()
                .map(|(folder, _)| scope.spawn(move || self.list_directory(folder, cancellation)))
                .collect();
            lanes
                .into_iter()
                .map(|lane| {
                    lane.join().unwrap_or_else(|_| {
                        Err(Error::Message(
                            "a remote listing thread ended unexpectedly".to_owned(),
                        ))
                    })
                })
                .collect()
        })
    }

    /// One complete pass over a directory's pages, reported with the evidence needed to judge it.
    fn list_directory_pass(
        &self,
        folder: &str,
        cancellation: &CancellationToken,
    ) -> Result<DirectoryListing> {
        let mut offset = 0_usize;
        let mut output = Vec::new();
        let mut declared = 0_usize;
        let mut changed_to = None;
        loop {
            cancellation.check()?;
            let parameters = vec![
                pair("folder_path", json_string(folder)?),
                pair("offset", offset.to_string()),
                pair("limit", LIST_PAGE_SIZE.to_string()),
                pair("sort_by", json_string("name")?),
                pair("sort_direction", json_string("asc")?),
                pair("filetype", json_string("all")?),
                pair(
                    "additional",
                    json_array(["size", "time", "mount_point_type", "real_path"])?,
                ),
            ];
            let data: ListData = self
                .call("SYNO.FileStation.List", 2, "list", parameters, true)
                .map_err(|error| naming_listed_folder(error, folder))?
                .ok_or_else(|| Error::InvalidResponse {
                    operation: "SYNO.FileStation.List.list".to_owned(),
                    message: format!(
                        "successful response contained no directory data for {folder:?}"
                    ),
                })?;
            if offset == 0 {
                declared = data.total;
            } else if data.total != declared {
                // Nothing read after this point can be trusted to belong to the same directory
                // state, so stop rather than pay for pages this pass is going to discard.
                changed_to = Some(data.total);
                break;
            }
            let count = data.files.len();
            for item in data.files {
                output.push(item.into_item("SYNO.FileStation.List", "list")?);
            }
            offset += count;
            if offset >= data.total {
                break;
            }
            if count == 0 {
                // An empty page before `total` is reached ends this pass short. Whether that is a
                // directory DSM counts but does not fully return, or a broken listing, is decided by
                // `list_directory` from whether a second pass ends at the same place.
                break;
            }
        }
        Ok(DirectoryListing {
            items: output,
            declared,
            changed_to,
        })
    }

    fn get_info(&self, path: &str) -> Result<RemoteItem> {
        self.get_info_with_retry(path, true)
    }

    /// What `getinfo` says about each of `paths`, in the order given, from as few requests as DSM
    /// allows: one.
    ///
    /// Every entry is exactly the answer [`Self::get_info`] would have given for that path alone,
    /// including a per-path `408` as `Err`. A caller reads them in order and stops at the first
    /// `Err`: the serial route stops there too, so its answers may end early. A call for one path, a DSM that already declined the
    /// multi-path form, and any answer this client cannot match path for path with what it asked
    /// all take the serial route, which is the behaviour that existed before. The last two are
    /// counted ([`RequestFloorCounters::getinfo_batch_fallbacks`]) and never repeated, so a DSM
    /// that does not answer the batch costs one wasted request per client rather than one per
    /// call. Transport failures and cancellation are not a shape problem and pass through.
    fn get_info_many(&self, paths: &[String]) -> Result<Vec<Result<RemoteItem>>> {
        if paths.len() < 2 || self.floor.batch_getinfo_unusable.load(Ordering::Acquire) {
            return Ok(self.get_info_in_turn(paths));
        }
        let parameters = vec![
            pair("path", json_array(paths.iter().map(String::as_str))?),
            pair(
                "additional",
                json_array(["size", "time", "mount_point_type", "real_path"])?,
            ),
        ];
        let answered =
            self.call::<GetInfoData>("SYNO.FileStation.List", 2, "getinfo", parameters, true);
        let data = match answered {
            Ok(Some(data)) => data,
            Ok(None) => {
                return self.get_info_many_serially(
                    paths,
                    Some(Error::InvalidResponse {
                        operation: "SYNO.FileStation.List.getinfo".to_owned(),
                        message: "successful response contained no path information".to_owned(),
                    }),
                );
            }
            // One envelope-level "not found" for a call that named several paths cannot be
            // attributed to any one of them, and says nothing against the multi-path form: the
            // serial calls give every path its own answer, and the next batch is still tried.
            Err(error) if error.api_code() == Some(408) => {
                return self.get_info_many_serially(paths, None);
            }
            // DSM rejecting the multi-path form outright (an unknown or invalid parameter). The
            // serial calls give every path its own authoritative answer. Any other DSM refusal (no
            // permission, a dead session) is about the request, not its shape, and the serial
            // calls would only repeat it, so it passes through.
            Err(
                error @ (Error::Api {
                    code: 100 | 101 | 120 | 400 | 401,
                    ..
                }
                | Error::InvalidResponse { .. }),
            ) => {
                return self.get_info_many_serially(paths, Some(error));
            }
            Err(error) => return Err(error),
        };
        // Matched by path, not by position: DSM is not promised to answer in request order. Every
        // requested path must come back exactly once and nothing else may.
        let mut wanted: BTreeMap<&str, Option<RemoteItemWire>> =
            paths.iter().map(|path| (path.as_str(), None)).collect();
        let mut matched = data.files.len() == paths.len() && wanted.len() == paths.len();
        if matched {
            for item in data.files {
                match wanted.get_mut(item.path.as_str()) {
                    Some(slot @ None) => *slot = Some(item),
                    _ => {
                        matched = false;
                        break;
                    }
                }
            }
        }
        if !matched {
            return self.get_info_many_serially(
                paths,
                Some(Error::InvalidResponse {
                    operation: "SYNO.FileStation.List.getinfo".to_owned(),
                    message: format!(
                        "the answer did not name each of the {} paths asked, once",
                        paths.len()
                    ),
                }),
            );
        }
        self.floor.getinfo_batches.fetch_add(1, Ordering::AcqRel);
        self.floor
            .getinfo_requests_saved
            .fetch_add(paths.len() - 1, Ordering::AcqRel);
        Ok(paths
            .iter()
            .map(|path| {
                wanted
                    .remove(path.as_str())
                    .flatten()
                    .expect("every requested path was matched")
                    .into_item("SYNO.FileStation.List", "getinfo")
            })
            .collect())
    }

    /// The serial answer to [`Self::get_info_many`], after the batch was not usable.
    ///
    /// `refusal` is why the batch was not usable, or `None` when it merely could not be told apart
    /// per path (an envelope-level "not found"), which says nothing against the form. A refusal
    /// latches the serial form and is named once, through the observer, with the call that was
    /// refused and the DSM code or decode outcome that settled it.
    fn get_info_many_serially(
        &self,
        paths: &[String],
        refusal: Option<Error>,
    ) -> Result<Vec<Result<RemoteItem>>> {
        if let Some(error) = refusal
            && !self
                .floor
                .batch_getinfo_unusable
                .swap(true, Ordering::AcqRel)
        {
            // The route stays empty: a default-level log carries no WebAPI path, and the call is
            // named by its API, method and the code that refused it.
            let mut record = ApiCallDetail::started(
                "SYNO.FileStation.List",
                "getinfo",
                2,
                BoundedText::sanitized(""),
                RequestTransport::Form,
            );
            apply_outcome::<()>(&mut record, &Err(error), "SYNO.FileStation.List");
            self.observe(ApiObservation::GetinfoBatchFallback(record));
        }
        self.floor
            .getinfo_batch_fallbacks
            .fetch_add(1, Ordering::AcqRel);
        Ok(self.get_info_in_turn(paths))
    }

    /// One `getinfo` per path, in order, stopping after the first that fails: every caller walks
    /// the answers in order and stops there too, so the requests after it would be wasted.
    fn get_info_in_turn(&self, paths: &[String]) -> Vec<Result<RemoteItem>> {
        let mut answers = Vec::with_capacity(paths.len());
        for path in paths {
            let answer = self.get_info(path);
            let failed = answer.is_err();
            answers.push(answer);
            if failed {
                break;
            }
        }
        answers
    }

    /// `getinfo` for each of `paths`, reusing the ancestors the writable check just read.
    ///
    /// The cache is taken, not peeked: the next inventory after a writable check may use what that
    /// check read a moment ago, and no later one may, so the reconciliation pass after execution
    /// asks DSM again about folders the run may have created. An entry older than
    /// [`PREFIX_CACHE_TTL`] is not used either.
    fn get_info_prefixes(&self, paths: &[String]) -> Result<Vec<Result<RemoteItem>>> {
        let cached = self
            .floor
            .prefixes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .filter(|cached| cached.read_at.elapsed() < PREFIX_CACHE_TTL);
        let mut known: BTreeMap<String, RemoteItem> = cached
            .map(|cached| cached.items.into_iter().collect())
            .unwrap_or_default();
        let missing: Vec<String> = paths
            .iter()
            .filter(|path| !known.contains_key(path.as_str()))
            .cloned()
            .collect();
        let reused = paths.len() - missing.len();
        if reused > 0 {
            self.floor.prefix_cache_hits.fetch_add(1, Ordering::AcqRel);
            self.floor
                .getinfo_requests_saved
                .fetch_add(reused, Ordering::AcqRel);
        }
        let mut fetched = if missing.is_empty() {
            Vec::new().into_iter()
        } else {
            self.get_info_many(&missing)?.into_iter()
        };
        let mut answers = Vec::with_capacity(paths.len());
        for path in paths {
            let answer = match known.remove(path.as_str()) {
                Some(item) => Ok(item),
                // The serial route ended at its first failure; so does this walk.
                None => match fetched.next() {
                    Some(answer) => answer,
                    None => break,
                },
            };
            answers.push(answer);
        }
        Ok(answers)
    }

    /// Keep the ancestors a successful walk just read for the inventory that follows it.
    fn remember_prefixes(&self, items: Vec<(String, RemoteItem)>) {
        *self
            .floor
            .prefixes
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(CachedPrefixes {
            read_at: Instant::now(),
            items,
        });
    }

    fn get_info_with_retry(&self, path: &str, allow_retry: bool) -> Result<RemoteItem> {
        let parameters = vec![
            pair("path", json_array([path])?),
            pair(
                "additional",
                json_array(["size", "time", "mount_point_type", "real_path"])?,
            ),
        ];
        let mut data: GetInfoData = self
            .call(
                "SYNO.FileStation.List",
                2,
                "getinfo",
                parameters,
                allow_retry,
            )?
            .ok_or_else(|| Error::InvalidResponse {
                operation: "SYNO.FileStation.List.getinfo".to_owned(),
                message: "successful response contained no path information".to_owned(),
            })?;
        if data.files.len() != 1 {
            return Err(Error::InvalidResponse {
                operation: "SYNO.FileStation.List.getinfo".to_owned(),
                message: format!(
                    "expected exactly one result for {path:?}, received {}",
                    data.files.len()
                ),
            });
        }
        let item = data.files.pop().expect("length checked");
        if item.path != path {
            return Err(Error::InvalidResponse {
                operation: "SYNO.FileStation.List.getinfo".to_owned(),
                message: format!(
                    "server returned path {:?} while inspecting {path:?}",
                    item.path
                ),
            });
        }
        // The path is checked before the per-entry status is raised, so a `408` is never
        // attributed to a path other than the one that was asked about.
        item.into_item("SYNO.FileStation.List", "getinfo")
    }

    fn call<T: DeserializeOwned>(
        &self,
        api: &'static str,
        version: u32,
        method: &'static str,
        parameters: Vec<(String, String)>,
        allow_retry: bool,
    ) -> Result<Option<T>> {
        self.validate_api(api, version)?;
        let url = self.api_url(api)?;
        self.with_session_recovery(|| {
            let fields = self.authenticated_fields(api, version, method, parameters.clone())?;
            self.send_form_with_retry(url.clone(), fields, api, version, method, allow_retry)
        })
    }

    fn call_bounded<T: DeserializeOwned>(
        &self,
        api: &'static str,
        version: u32,
        method: &'static str,
        parameters: Vec<(String, String)>,
        timeout: Duration,
    ) -> Result<Option<T>> {
        self.validate_api(api, version)?;
        let fields = self.authenticated_fields(api, version, method, parameters)?;
        let url = self.api_url(api)?;
        self.send_form_once_with_timeout(url, fields, api, version, method, timeout)
    }

    /// A bounded, single-attempt request that is sent once more under a fresh session when DSM
    /// refused the one it carried.
    ///
    /// For requests that must not be retried on a transport failure, because one that reached DSM
    /// may have acted (`CopyMove.start`), but whose session refusal proves DSM did nothing.
    fn call_bounded_recovering<T: DeserializeOwned>(
        &self,
        api: &'static str,
        version: u32,
        method: &'static str,
        parameters: Vec<(String, String)>,
        timeout: Duration,
    ) -> Result<Option<T>> {
        self.validate_api(api, version)?;
        let url = self.api_url(api)?;
        self.with_session_recovery(|| {
            let fields = self.authenticated_fields(api, version, method, parameters.clone())?;
            self.send_form_once_with_timeout(url.clone(), fields, api, version, method, timeout)
        })
    }

    /// A bounded control request that still gets the retry predicate.
    ///
    /// [`Self::call_bounded`] exists so a request inside a polling loop cannot outlive that loop's
    /// own deadline, and it bought that by giving up retries entirely. For a task poll the trade
    /// was wrong: one 502 from a reverse proxy on one status request failed the whole batch the
    /// poll belonged to. This keeps the caller's timeout for every attempt and adds the same
    /// `retryable`/backoff behaviour every other control request has.
    ///
    /// The caller's deadline still governs: the attempt timeout is whatever was passed, and a
    /// polling caller recomputes it from its remaining budget before each call.
    fn call_bounded_with_retry<T: DeserializeOwned>(
        &self,
        api: &'static str,
        version: u32,
        method: &'static str,
        parameters: Vec<(String, String)>,
        timeout: Duration,
    ) -> Result<Option<T>> {
        self.call_bounded_with_retry_dated(api, version, method, parameters, timeout)
            .map(|(value, _)| value)
    }

    /// [`Self::call_bounded_with_retry`], also returning the NAS clock from the HTTP `Date` of
    /// the answer, when it carried a parseable one.
    fn call_bounded_with_retry_dated<T: DeserializeOwned>(
        &self,
        api: &'static str,
        version: u32,
        method: &'static str,
        parameters: Vec<(String, String)>,
        timeout: Duration,
    ) -> Result<(Option<T>, Option<i64>)> {
        self.validate_api(api, version)?;
        let url = self.api_url(api)?;
        self.with_session_recovery(|| {
            let fields = self.authenticated_fields(api, version, method, parameters.clone())?;
            self.send_form_with_retry_bounded_dated(
                url.clone(),
                fields,
                api,
                version,
                method,
                true,
                timeout,
            )
        })
    }

    fn authenticated_fields(
        &self,
        api: &str,
        version: u32,
        method: &str,
        parameters: Vec<(String, String)>,
    ) -> Result<Vec<(String, String)>> {
        let session = self.required_session()?;
        let mut fields = vec![
            pair("api", api),
            pair("version", version.to_string()),
            pair("method", method),
        ];
        fields.extend(parameters);
        fields.push(pair("_sid", session.sid.to_string()));
        if let Some(token) = &session.syno_token {
            fields.push(pair("SynoToken", token.to_string()));
        }
        Ok(fields)
    }

    fn send_form_with_retry<T: DeserializeOwned>(
        &self,
        url: Url,
        fields: Vec<(String, String)>,
        api: &'static str,
        version: u32,
        method: &'static str,
        allow_retry: bool,
    ) -> Result<Option<T>> {
        self.send_form_with_retry_bounded(
            url,
            fields,
            api,
            version,
            method,
            allow_retry,
            self.control_timeout,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn send_form_with_retry_bounded<T: DeserializeOwned>(
        &self,
        url: Url,
        fields: Vec<(String, String)>,
        api: &'static str,
        version: u32,
        method: &'static str,
        allow_retry: bool,
        timeout: Duration,
    ) -> Result<Option<T>> {
        self.send_form_with_retry_bounded_dated(
            url,
            fields,
            api,
            version,
            method,
            allow_retry,
            timeout,
        )
        .map(|(value, _)| value)
    }

    /// [`Self::send_form_with_retry_bounded`], also returning the NAS clock from the HTTP `Date`
    /// of the attempt that succeeded, when the response carried a parseable one.
    #[allow(clippy::too_many_arguments)]
    fn send_form_with_retry_bounded_dated<T: DeserializeOwned>(
        &self,
        url: Url,
        fields: Vec<(String, String)>,
        api: &'static str,
        version: u32,
        method: &'static str,
        allow_retry: bool,
        timeout: Duration,
    ) -> Result<(Option<T>, Option<i64>)> {
        // These owned copies can include SID/SynoToken values. Erase them after the final
        // attempt; each per-attempt clone is erased by `send_form_once` as well.
        let fields = Zeroizing::new(fields);
        let attempts = if allow_retry { self.retries } else { 0 };
        for attempt in 0..=attempts {
            let mut facts = ResponseFacts::default();
            let result = self.send_attempt(
                url.clone(),
                fields.to_vec(),
                AttemptContext {
                    api,
                    version,
                    method,
                    timeout,
                    attempt: attempt + 1,
                    max_attempts: attempts + 1,
                },
                &mut facts,
            );
            match result {
                Ok(value) => return Ok((value, facts.server_date)),
                // The pause is this loop's cancellation point, and the only one it may have.
                // `sleep_cancellable` checks the token before every slice and once more on the
                // way out, so a cancelled run never reaches the next attempt. The check
                // deliberately does not move to the top of the loop: `attempts` is zero whenever
                // a caller passed `allow_retry: false` -- the non-recursive delete and the
                // task-stop requests do -- and a guard there would refuse the single request
                // those paths depend on, turning cancellation into abandoned remote state.
                Err(error) if attempt < attempts && retryable(&error) => {
                    self.count_retry();
                    // Report the wait that is about to happen, not merely that one will: a log
                    // showing four attempts without their backoff cannot explain where the
                    // wall-clock time went.
                    let mut record = ApiCallDetail::started(
                        api,
                        method,
                        version,
                        route_text(&url),
                        RequestTransport::Form,
                    );
                    record.attempt = attempt + 1;
                    record.max_attempts = attempts + 1;
                    record.retry_backoff_ms =
                        Some(duration_millis_saturating(retry_backoff(attempt)));
                    record.outcome = RequestOutcome::Transport;
                    self.observe(ApiObservation::CallStarted(record));
                    retry_pause_cancellable(attempt, &self.cancellation)?;
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("retry loop always returns")
    }

    fn send_form_once<T: DeserializeOwned>(
        &self,
        url: Url,
        fields: Vec<(String, String)>,
        api: &'static str,
        version: u32,
        method: &'static str,
    ) -> Result<Option<T>> {
        self.send_form_once_with_timeout(url, fields, api, version, method, self.control_timeout)
    }

    fn send_form_once_with_timeout<T: DeserializeOwned>(
        &self,
        url: Url,
        fields: Vec<(String, String)>,
        api: &'static str,
        version: u32,
        method: &'static str,
        timeout: Duration,
    ) -> Result<Option<T>> {
        self.send_attempt(
            url,
            fields,
            AttemptContext::single(api, version, method, timeout),
            &mut ResponseFacts::default(),
        )
    }

    /// Send one form request and report it to any installed observer.
    ///
    /// This is the single choke point every DSM control request passes through, so instrumenting
    /// it here is what makes a whole failing run legible from one log instead of costing a round
    /// trip per unanswered question.
    fn send_attempt<T: DeserializeOwned>(
        &self,
        url: Url,
        fields: Vec<(String, String)>,
        context: AttemptContext,
        facts: &mut ResponseFacts,
    ) -> Result<Option<T>> {
        let AttemptContext {
            api,
            version,
            method,
            attempt,
            max_attempts,
            ..
        } = context;
        let timeout = self.remaining_control_timeout(context.timeout)?;
        // This blocking `send` is the one wait on the control plane that cancellation cannot
        // shorten. It is self-bounded by `MAX_CONTROL_REQUEST_TIMEOUT`, and because retries now
        // abandon their backoff on cancellation, a cancelled run waits out at most one of these
        // windows rather than accumulating one per attempt. Slicing it would mean either moving
        // every control call onto the async client or leaving a detached thread holding a live
        // session and its zeroizing field copy; a second Ctrl-C exits immediately instead.
        //
        // Passwords, OTPs, and session values enter this owned form field list. reqwest must
        // still serialize its own request-body copy, but this caller-owned copy is short-lived
        // and explicitly erased.
        let fields = Zeroizing::new(fields);

        let mut record = ApiCallDetail::started(
            api,
            method,
            version,
            route_text(&url),
            RequestTransport::Form,
        );
        record.attempt = attempt;
        record.max_attempts = max_attempts;
        record.session = self.session_transport(&fields);
        record.request_fields = u16::try_from(fields.len()).unwrap_or(u16::MAX);
        record.timeout_ms = duration_millis_saturating(timeout);
        self.observe(ApiObservation::CallStarted(record));

        let started = Instant::now();
        let outcome = self
            .with_blocking_session_headers(self.http.post(url))?
            .timeout(timeout)
            .form(&*fields)
            .send()
            .map_err(|source| Error::Http {
                operation: format!("{api}.{method}"),
                source,
            })
            .and_then(|response| decode_response_observed(response, api, method, facts));
        if matches!(&outcome, Err(Error::Http { source, .. }) if source.is_connect())
            && self.floor.dns.forget()
        {
            self.observe(ApiObservation::DnsPinDropped);
        }
        record.elapsed_ms = duration_millis_saturating(started.elapsed());
        apply_response_facts(&mut record, *facts);
        apply_outcome(&mut record, &outcome, api);
        self.observe(ApiObservation::CallCompleted(record));
        if outcome.is_ok() {
            self.floor.note_success();
        }
        outcome
    }

    fn remaining_control_timeout(&self, requested: Duration) -> Result<Duration> {
        let Some(deadline) = self.control_deadline else {
            return Ok(requested);
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Error::Message(
                "File Station control operation exceeded its total deadline".to_owned(),
            ));
        }
        Ok(requested.min(remaining))
    }

    fn validate_api(&self, api: &str, version: u32) -> Result<()> {
        let spec = self.required_spec(api)?;
        if version < spec.min_version || version > spec.max_version {
            return Err(Error::UnsupportedApiVersion {
                api: api.to_owned(),
                version,
                min: spec.min_version,
                max: spec.max_version,
            });
        }
        Ok(())
    }

    fn required_spec(&self, api: &str) -> Result<&ApiSpec> {
        self.apis
            .get(api)
            .ok_or_else(|| Error::MissingApi(api.to_owned()))
    }

    fn required_session(&self) -> Result<Session> {
        self.current_session()
            .ok_or_else(|| Error::Message("not authenticated to File Station".to_owned()))
    }

    /// A copy of the current session. Owned, so no lock is held across a request.
    fn current_session(&self) -> Option<Session> {
        self.session
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn session_headers(&self) -> Result<Option<SessionHeaders>> {
        self.current_session()
            .as_ref()
            .map(Session::request_headers)
            .transpose()
    }

    fn with_blocking_session_headers(
        &self,
        mut request: reqwest::blocking::RequestBuilder,
    ) -> Result<reqwest::blocking::RequestBuilder> {
        if let Some(headers) = self.session_headers()? {
            request = request.header(COOKIE, headers.cookie);
            if let Some(token) = headers.syno_token {
                request = request.header(X_SYNO_TOKEN_HEADER, token);
            }
        }
        Ok(request)
    }

    fn with_async_session_headers(
        &self,
        mut request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder> {
        if let Some(headers) = self.session_headers()? {
            request = request.header(COOKIE, headers.cookie);
            if let Some(token) = headers.syno_token {
                request = request.header(X_SYNO_TOKEN_HEADER, token);
            }
        }
        Ok(request)
    }

    fn api_url(&self, api: &str) -> Result<Url> {
        endpoint_url(&self.base, &self.required_spec(api)?.path)
    }
}

impl Session {
    fn request_headers(&self) -> Result<SessionHeaders> {
        if self.sid.len() > MAX_SESSION_HEADER_BYTES || !valid_cookie_value(&self.sid) {
            return Err(invalid_session_header("SID"));
        }
        let cookie = Zeroizing::new(format!("id={}", self.sid.as_str()));
        let mut cookie =
            HeaderValue::from_str(&cookie).map_err(|_| invalid_session_header("SID"))?;
        cookie.set_sensitive(true);

        let syno_token = self
            .syno_token
            .as_ref()
            .map(|token| {
                if token.is_empty() || token.len() > MAX_SESSION_HEADER_BYTES {
                    return Err(invalid_session_header("SynoToken"));
                }
                let mut header = HeaderValue::from_str(token)
                    .map_err(|_| invalid_session_header("SynoToken"))?;
                header.set_sensitive(true);
                Ok(header)
            })
            .transpose()?;

        Ok(SessionHeaders { cookie, syno_token })
    }
}

#[derive(Debug, Deserialize)]
struct LoginData {
    sid: String,
    #[serde(default)]
    synotoken: Option<String>,
}

/// `SYNO.FileStation.Info` version 2 `get`.
///
/// Every member is optional, and the two virtual-protocol members are read as raw JSON, because
/// DSM 7 does not answer in the shape the guide documents. The guide describes
/// `support_virtual_protocol` as a comma-separated *string* and its worked example spells the
/// same idea `support_virtual`; a DSM 7.2 host answers with a JSON *array* under the documented
/// name and an unrelated *object* of mount toggles under the example's name. Reading either as a
/// `String` -- and reading both through one serde alias, as this once did -- fails on every real
/// DSM 7, which is what made a capability probe report `decode` against a healthy NAS.
#[derive(Debug, Deserialize)]
struct FileStationInfoWire {
    #[serde(default)]
    hostname: Option<String>,
    #[serde(default)]
    is_manager: Option<bool>,
    #[serde(default)]
    support_sharing: Option<bool>,
    #[serde(default)]
    support_virtual_protocol: Option<Value>,
    /// The guide's worked-example spelling. Consulted only when it carries protocol names, which
    /// on DSM 7 it does not: there it is an object describing which mounts the account may make.
    #[serde(default)]
    support_virtual: Option<Value>,
}

/// The virtual-protocol list as text, in whichever of DSM's shapes it arrives.
///
/// A string is passed through, an array of strings is joined the way the guide's prose says the
/// value looks, and anything else -- DSM 7's `support_virtual` object, a number, a null -- is
/// reported as "not stated" rather than guessed at.
fn virtual_protocol_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let names: Vec<&str> = items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .collect();
            (!names.is_empty()).then(|| names.join(","))
        }
        _ => None,
    }
}

#[derive(Debug, Deserialize)]
struct ListShareData {
    #[serde(default)]
    total: Option<usize>,
    #[serde(default)]
    shares: Vec<ShareWire>,
}

#[derive(Debug, Deserialize)]
struct ShareWire {
    path: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    disable_list: bool,
    #[serde(default)]
    additional: Option<RemoteAdditionalWire>,
}

#[derive(Debug, Deserialize)]
struct ListData {
    total: usize,
    #[serde(default)]
    files: Vec<RemoteItemWire>,
}

/// A directory's entries as `list_directory` settled them.
#[derive(Debug)]
struct DirectoryRead {
    items: Vec<RemoteItem>,
    /// False when the entries disagreed with DSM's `total` in a stable way; see
    /// [`ScopedRemoteInventory::incomplete_directories`].
    whole: bool,
}

/// A forward proxy the process environment routes NAS traffic through.
///
/// reqwest honours `HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY` (and their lower-case spellings,
/// less `NO_PROXY`) for every client this tool builds. That used to happen silently: a LAN NAS
/// behind a corporate `HTTPS_PROXY` failed with an error that blamed "the reverse proxy", and under
/// `--allow-http` the password crossed the forward proxy in plain text (ADV-R-9). It is now named:
/// [`ApiClient::forward_proxy`] reports it, and a failed discovery says it went through it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ForwardProxy {
    /// The environment variable it came from.
    pub variable: &'static str,
    /// The proxy URL with any user name and password removed.
    pub url: String,
}

impl fmt::Display for ForwardProxy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "forward proxy {} (from {})",
            self.url, self.variable
        )
    }
}

/// The forward proxy reqwest will use for `base`, read from the process environment.
pub fn environment_forward_proxy(base: &Url) -> Option<ForwardProxy> {
    forward_proxy_from(base, |name| std::env::var(name).ok())
}

/// [`environment_forward_proxy`] over any variable source, mirroring the rules of the matcher
/// reqwest uses (hyper-util's `Matcher::from_env`): the first of the upper- and lower-case
/// spelling that is *set* wins, an empty value means none, `ALL_PROXY` is the fallback for both
/// schemes, nothing applies when `REQUEST_METHOD` is set (a CGI environment), and `NO_PROXY`
/// excludes `*`, a host, a domain suffix, an IP address or an IP network.
fn forward_proxy_from(
    base: &Url,
    variable: impl Fn(&str) -> Option<String>,
) -> Option<ForwardProxy> {
    if variable("REQUEST_METHOD").is_some() {
        return None;
    }
    let first_set = |names: [&'static str; 2]| {
        names
            .into_iter()
            .find_map(|name| variable(name).map(|value| (name, value)))
            .filter(|(_, value)| !value.trim().is_empty())
    };
    let scheme_specific = match base.scheme() {
        "http" => first_set(["HTTP_PROXY", "http_proxy"]),
        "https" => first_set(["HTTPS_PROXY", "https_proxy"]),
        _ => return None,
    };
    let (name, value) = scheme_specific.or_else(|| first_set(["ALL_PROXY", "all_proxy"]))?;
    let host = base.host_str()?;
    if let Some((_, no_proxy)) = first_set(["NO_PROXY", "no_proxy"])
        && no_proxy_excludes(&no_proxy, host)
    {
        return None;
    }
    Some(ForwardProxy {
        variable: name,
        url: redacted_proxy_url(value.trim()),
    })
}

/// Whether a `NO_PROXY` list exempts `host`, by the rules curl and reqwest share.
fn no_proxy_excludes(list: &str, host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let address = host.parse::<std::net::IpAddr>().ok();
    list.split(',').map(str::trim).any(|entry| {
        if entry.is_empty() {
            return false;
        }
        if entry == "*" {
            return true;
        }
        if let Some(address) = address {
            return match entry.split_once('/') {
                Some((network, prefix)) => ip_network_contains(network, prefix, address),
                None => entry.parse::<std::net::IpAddr>().ok() == Some(address),
            };
        }
        let domain = entry.strip_prefix('.').unwrap_or(entry);
        host.eq_ignore_ascii_case(domain)
            || (host.len() > domain.len()
                && host.as_bytes()[host.len() - domain.len() - 1] == b'.'
                && host[host.len() - domain.len()..].eq_ignore_ascii_case(domain))
    })
}

fn ip_network_contains(network: &str, prefix: &str, address: std::net::IpAddr) -> bool {
    let (Ok(network), Ok(prefix)) = (network.parse::<std::net::IpAddr>(), prefix.parse::<u32>())
    else {
        return false;
    };
    match (network, address) {
        (std::net::IpAddr::V4(network), std::net::IpAddr::V4(address)) if prefix <= 32 => {
            let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
            u32::from(network) & mask == u32::from(address) & mask
        }
        (std::net::IpAddr::V6(network), std::net::IpAddr::V6(address)) if prefix <= 128 => {
            let mask = u128::MAX.checked_shl(128 - prefix).unwrap_or(0);
            u128::from(network) & mask == u128::from(address) & mask
        }
        _ => false,
    }
}

/// A proxy URL without its credentials, so it can be logged.
fn redacted_proxy_url(value: &str) -> String {
    match Url::parse(value) {
        Ok(mut url) if url.has_host() => {
            // Neither setter can fail on a URL that has a host.
            let user_removed = url.set_username("").is_ok();
            let password_removed = url.set_password(None).is_ok();
            if user_removed && password_removed {
                url.to_string()
            } else {
                "(a proxy URL that could not be redacted)".to_owned()
            }
        }
        // reqwest also accepts `host:port`; credentials there would be `user:pass@host:port`.
        _ => match value.rsplit_once('@') {
            Some((_, host)) => host.to_owned(),
            None => value.to_owned(),
        },
    }
}

/// Whether an entry is a link, and why: the one verdict the walk applies to every listed entry and
/// the scoped walk applies to every folder between the destination and the scope (G-1).
///
/// `parent_real` is the real path DSM reported for the folder holding the entry (`None` leaves the
/// guard unable to run there); `visited` holds every folder real path already walked, keyed by
/// [`walked_real_path_key`].
fn link_verdict(
    parent_real: Option<&str>,
    name: &str,
    real: Option<&str>,
    is_dir: bool,
    visited: &BTreeSet<String>,
) -> Option<(RemoteSkipReason, String)> {
    // A folder already walked is named as the revisit it is first: that is what a genuine link
    // back into the tree looks like, and the real-path shape breaker must not count it.
    real.filter(|real| is_dir && visited.contains(&walked_real_path_key(real)))
        .map(|real| {
            (
                RemoteSkipReason::RevisitedFolder,
                format!("its real path {real:?} was already walked"),
            )
        })
        .or_else(|| parent_real.and_then(|parent_real| linked_entry_cause(parent_real, name, real)))
}

/// Why an entry listed in a folder whose real path is `parent_real` is not where its listing puts
/// it, or `None` when its real path is exactly `<parent_real>/<name>`. See [`link_verdict`].
///
/// Compared exactly, apart from a trailing `/` and Unicode normalisation, and **not** folded for
/// case (RR-6). DSM volumes are case-sensitive, so a link whose target differs from its listed
/// path only in letter case points at a different folder: `/share/cs/Photos` linking to the
/// sibling `/share/CS/Photos` outside the destination passed a case-folded comparison, and an
/// unscoped `--delete` deleted through it.
fn linked_entry_cause(
    parent_real: &str,
    name: &str,
    real: Option<&str>,
) -> Option<(RemoteSkipReason, String)> {
    let expected = format!("{}/{name}", parent_real.trim_end_matches('/'));
    match real {
        Some(real) if walked_real_path_key(real) == walked_real_path_key(&expected) => None,
        Some(real)
            if walked_real_path_key(real).to_lowercase()
                == walked_real_path_key(&expected).to_lowercase() =>
        {
            Some((
                RemoteSkipReason::LinksOutsideDestination,
                format!(
                    "its real path {real:?} differs from its listing {expected:?} only in letter \
                     case, which on a case-sensitive volume is another folder"
                ),
            ))
        }
        Some(real) if !real.starts_with('/') => Some((
            RemoteSkipReason::LinksOutsideDestination,
            format!("its real path {real:?} cannot be resolved against {expected:?}"),
        )),
        Some(real) => Some((
            RemoteSkipReason::LinksOutsideDestination,
            format!("listed under the destination, but its real path is {real:?}"),
        )),
        None => Some((
            RemoteSkipReason::LinksOutsideDestination,
            format!(
                "the NAS reported no real path for it, though it did for its folder {parent_real:?}"
            ),
        )),
    }
}

/// The form real paths are compared in: the key a walked folder's real path is remembered by, and
/// the form an entry's real path is checked against its folder's in.
///
/// Only the *relation* between a child's real path and its folder's is ever checked, never a
/// volume prefix, so `/volume1`, a share on another volume, or an encrypted share's own prefix
/// cannot matter. Exact apart from a trailing `/` and Unicode normalisation (a name listed NFD
/// and a real path reported NFC, or the reverse), and deliberately *not* case-folded: DSM volumes
/// (ext4, btrfs) are case-sensitive, so `Photos` and `photos` side by side are two folders.
fn walked_real_path_key(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    crate::path::nfc(if trimmed.is_empty() { "/" } else { trimmed }).into_owned()
}

/// The real path DSM reported for an entry, when it reported a usable one.
fn reported_real_path(additional: &RemoteAdditionalWire) -> Option<String> {
    additional
        .real_path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// The path a File Station path list naming `remote_path` would address first if DSM split the
/// list on commas (NAS question N1), when it is a path that could exist.
///
/// Every path-array parameter this client sends is a JSON array (`path=["/share/a,b.txt"]`), and
/// File Station also documents those parameters as comma-separated lists. Whether DSM ever splits
/// the JSON form is unverified. If it did, only the part before the first comma could address an
/// entry: every later part lacks a leading `/`. So that part is the danger, and the only one.
pub fn comma_split_prefix(remote_path: &str) -> Option<&str> {
    let (prefix, _) = remote_path.split_once(',')?;
    // `/share/t/,x` would address the folder `/share/t` itself.
    let prefix = prefix.trim_end_matches('/');
    (prefix.starts_with('/') && prefix.len() > 1).then_some(prefix)
}

/// The root-relative folder holding `relative` (`""` for an entry of the root).
fn parent_relative(relative: &str) -> &str {
    relative.rsplit_once('/').map_or("", |(parent, _)| parent)
}

/// Attach the folder a failed listing was for, keeping the error's kind and DSM code.
///
/// A walk lists thousands of directories, and "List.list failed with code 105" without the folder
/// left the operator nothing to look at.
fn naming_listed_folder(error: Error, folder: &str) -> Error {
    match error {
        Error::Api {
            api,
            operation,
            code,
            description,
            details,
        } => Error::Api {
            api,
            operation,
            code,
            description: format!("{description} (listing {folder:?})"),
            details,
        },
        Error::InvalidResponse { operation, message } => Error::InvalidResponse {
            operation,
            message: format!("{message} (listing {folder:?})"),
        },
        other => other,
    }
}

/// One pass over a directory's pages, with the evidence for whether it saw the whole directory.
#[derive(Debug)]
struct DirectoryListing {
    items: Vec<RemoteItem>,
    /// Entry count the first page claimed.
    declared: usize,
    /// Entry count a later page claimed instead, when one disagreed.
    changed_to: Option<usize>,
}

impl DirectoryListing {
    /// Whether this pass can be trusted as the complete directory.
    ///
    /// Two independent ways to fail: a `total` that changed between pages (a concurrent create or
    /// delete, which may have shifted an unread entry out of reach) and an arrival count that does
    /// not match what was claimed.
    fn is_whole(&self) -> bool {
        self.changed_to.is_none() && self.items.len() == self.declared
    }
}

#[derive(Debug, Deserialize)]
struct GetInfoData {
    #[serde(default)]
    files: Vec<RemoteItemWire>,
}

#[derive(Debug, Deserialize)]
struct TaskStartData {
    taskid: String,
}

#[derive(Debug, Deserialize)]
struct Md5StatusData {
    finished: bool,
    #[serde(default)]
    md5: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TaskStatusData {
    finished: bool,
    /// Present when DSM ended the task with a failure rather than a result.
    #[serde(default)]
    error: Option<Value>,
}

/// What occupies a remote path, as one `getinfo` reports it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemotePathState {
    Absent,
    Directory,
    File {
        size: u64,
        mtime_seconds: Option<i64>,
    },
}

#[derive(Debug, Deserialize)]
struct RemoteItemWire {
    path: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    isdir: Option<bool>,
    /// File Station's per-entry status for this path.
    ///
    /// `getinfo` answers each requested path independently, so an envelope that succeeded can
    /// still report `408` for a path that does not exist -- and such an entry carries neither a
    /// `name` nor an `isdir`. Requiring those two members turned "the path is not there", which
    /// is the answer the write probe is asking for, into an undiagnosable decode failure.
    #[serde(default)]
    code: Option<i64>,
    #[serde(default)]
    disable_list: bool,
    #[serde(default)]
    additional: Option<RemoteAdditionalWire>,
}

/// What one `getinfo` answers about a remote file.
///
/// The size is settled — a response without one is refused rather than read as zero. The
/// modification time is optional because no decision fails on its absence: it exists so a caller
/// can ask whether DSM kept the `mtime` an upload sent.
#[derive(Clone, Copy, Debug)]
struct RemoteFileFacts {
    size: u64,
    mtime_seconds: Option<i64>,
}

/// One File Station entry whose shape has been checked, so the rest of the client need not.
///
/// Separate from [`RemoteItemWire`] on purpose: the wire type tolerates everything DSM sends and
/// this one holds only entries that actually describe a file or folder. Anything else has already
/// been turned into the DSM error it is.
#[derive(Debug)]
struct RemoteItem {
    path: String,
    name: String,
    isdir: bool,
    disable_list: bool,
    additional: Option<RemoteAdditionalWire>,
}

impl RemoteItemWire {
    /// Validate one entry, turning a per-entry status into the DSM error it stands for.
    ///
    /// A non-zero `code` becomes [`Error::Api`], so the `408` handling every caller already has
    /// keeps working whether DSM reports a missing path at the envelope level or per entry. Only
    /// after that is a missing `name` or `isdir` treated as a malformed response, because for an
    /// entry DSM is describing rather than rejecting, those two are the entry.
    fn into_item(self, api: &'static str, method: &'static str) -> Result<RemoteItem> {
        if let Some(code) = self.code.filter(|code| *code != 0) {
            return Err(Error::Api {
                api: api.to_owned(),
                operation: method.to_owned(),
                code,
                description: api_error_description(api, code)
                    .map(|description| format!(": {description}"))
                    .unwrap_or_default(),
                // The per-entry status is a code, not a payload; there is nothing else to carry.
                details: Vec::new(),
            });
        }
        let missing = match (&self.name, self.isdir) {
            (Some(_), Some(_)) => None,
            (None, Some(_)) => Some("name"),
            (Some(_), None) => Some("isdir"),
            (None, None) => Some("name or isdir"),
        };
        if let Some(missing) = missing {
            return Err(Error::InvalidResponse {
                operation: format!("{api}.{method}"),
                message: format!("entry described no {missing}"),
            });
        }
        Ok(RemoteItem {
            path: self.path,
            name: self.name.expect("name presence checked"),
            isdir: self.isdir.expect("isdir presence checked"),
            disable_list: self.disable_list,
            additional: self.additional,
        })
    }
}

#[derive(Debug, Default, Deserialize)]
struct RemoteAdditionalWire {
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    time: Option<RemoteTimeWire>,
    #[serde(default)]
    mount_point_type: Option<String>,
    /// Where the entry really is on the NAS volume (`/volume1/share/...`), when DSM reports it.
    #[serde(default)]
    real_path: Option<String>,
    #[serde(default)]
    perm: Option<RemotePermissionWire>,
}

#[derive(Debug, Default, Deserialize)]
struct RemotePermissionWire {
    #[serde(default)]
    adv_right: Option<RemoteAdvancedRightWire>,
    #[serde(default)]
    acl: Option<RemoteAclWire>,
}

#[derive(Debug, Default, Deserialize)]
struct RemoteAdvancedRightWire {
    #[serde(default)]
    disable_list: bool,
}

#[derive(Debug, Default, Deserialize)]
struct RemoteAclWire {
    #[serde(default)]
    read: Option<bool>,
    #[serde(default)]
    exec: Option<bool>,
}

fn permission_disables_listing(additional: Option<&RemoteAdditionalWire>) -> bool {
    additional
        .and_then(|value| value.perm.as_ref())
        .is_some_and(|permission| {
            permission
                .adv_right
                .as_ref()
                .is_some_and(|rights| rights.disable_list)
                || permission
                    .acl
                    .as_ref()
                    .is_some_and(|acl| acl.read == Some(false) || acl.exec == Some(false))
        })
}

/// The `time` member of a `<file additional>` object.
///
/// `mtime` is optional because the object carries four timestamps and DSM is free to answer with
/// any subset of them. A caller that needs a modification time says so through [`file_metadata`],
/// which fails with a message naming what was missing rather than with a decode failure naming
/// nothing.
#[derive(Debug, Deserialize)]
struct RemoteTimeWire {
    #[serde(default)]
    mtime: Option<i64>,
    /// Status-change and creation times. Kept for stored-evidence keys only (see
    /// [`RemoteEntry::ctime_seconds`]); a DSM that omits them costs that evidence its remote
    /// half, never a run.
    #[serde(default)]
    ctime: Option<i64>,
    #[serde(default)]
    crtime: Option<i64>,
}

/// A remote MD5 and the NAS clock of the `MD5.start` that produced it, when DSM sent one.
type DatedDigest = (ContentMd5, Option<i64>);

/// The change and creation times of a listed entry, when DSM reported them.
fn remote_change_times(additional: &RemoteAdditionalWire) -> (Option<i64>, Option<i64>) {
    additional
        .time
        .as_ref()
        .map_or((None, None), |time| (time.ctime, time.crtime))
}

#[derive(Debug, Deserialize)]
struct Envelope<T> {
    success: bool,
    data: Option<T>,
    error: Option<ApiErrorWire>,
}

#[derive(Debug, Deserialize)]
struct ApiErrorWire {
    code: i64,
    #[serde(default)]
    errors: Value,
}

static DOWNLOAD_RUNTIME: OnceLock<std::result::Result<tokio::runtime::Runtime, String>> =
    OnceLock::new();
static UPLOAD_RUNTIME: OnceLock<std::result::Result<tokio::runtime::Runtime, String>> =
    OnceLock::new();

/// One worker, as the blocking client this replaced ran every upload on one background thread.
/// The source file is read on blocking threads, never on this one.
const UPLOAD_RUNTIME_THREADS: usize = 1;
/// The longest an upload attempt may go without the connection taking a body byte, whatever
/// `--timeout` is. See [`UploadBounds`].
const UPLOAD_STALL_WINDOW_MAX: Duration = Duration::from_secs(300);
/// The slowest rate an upload attempt may average before its ceiling ends it, in bytes per
/// second. See [`UploadBounds`].
const UPLOAD_MINIMUM_RATE: u64 = 16 * 1024;
/// Size of each body chunk handed to the transport, and how many may wait for it. Small, so
/// "taken by the transport" stays close to "written to the connection".
const UPLOAD_BODY_CHUNK: usize = 64 * 1024;
const UPLOAD_BODY_CHANNEL_CHUNKS: usize = 2;
/// The most body bytes the connection is assumed to hold when the client has handed over the
/// last one: socket send and receive buffers, which autotune into megabytes. See
/// [`UploadProgress::drain_allowance`].
const UPLOAD_DRAIN_ALLOWANCE_BYTES: u64 = 16 * 1024 * 1024;
/// How often a running attempt is checked against its bounds and the cancellation token.
const UPLOAD_WATCH_INTERVAL: Duration = Duration::from_millis(100);
/// How long a finished attempt waits for its body reader to notice and stop.
const UPLOAD_READER_JOIN_GRACE: Duration = Duration::from_secs(5);

fn upload_runtime() -> Result<&'static tokio::runtime::Runtime> {
    match UPLOAD_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(UPLOAD_RUNTIME_THREADS)
            .thread_name("sdsync-upload-io")
            .enable_all()
            .build()
            .map_err(|error| error.to_string())
    }) {
        Ok(runtime) => Ok(runtime),
        Err(reason) => Err(Error::Message(format!(
            "failed to build the upload runtime: {reason}"
        ))),
    }
}

/// The three bounds on one upload attempt (ADV3-P-4).
///
/// `--timeout` used to be one total deadline over the body and the response. A file the link
/// could not carry in that time was sent `retries + 1` times on every run and never converged,
/// and a stalled connection was held for the whole deadline per attempt. Now:
///
/// * **stall**: no body bytes taken by the connection for `min(--timeout, 300 s)` ends the
///   attempt. A transfer that keeps moving is never cut by `--timeout` alone.
/// * **ceiling**: `max(--timeout, size / 16 KiB/s)` over the body. Without it a trickle that
///   never quite stalls would hold an attempt forever.
/// * **response**: `--timeout` after the last body byte, for DSM's answer.
///
/// Every abort is a transport timeout, and takes the same path one always has: the landed-probe
/// before a retry, the torn-overwrite probe on the last attempt. Only a ceiling abort is not
/// retried, since the next attempt would end the same way.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct UploadBounds {
    stall: Duration,
    ceiling: Duration,
    response: Duration,
}

impl UploadBounds {
    fn for_upload(timeout: Duration, size: u64) -> Self {
        let at_minimum_rate = Duration::from_secs(size.div_ceil(UPLOAD_MINIMUM_RATE));
        Self {
            stall: timeout.min(UPLOAD_STALL_WINDOW_MAX),
            ceiling: timeout.max(at_minimum_rate),
            response: timeout,
        }
    }
}

/// Which of [`UploadBounds`] ended an attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UploadBound {
    Stall,
    Ceiling,
    Response,
}

/// An attempt one of its bounds ended, carried as the source of [`Error::HttpBody`] so it is
/// classified, retried and reported as the transport timeout it is.
#[derive(Debug)]
struct UploadAborted {
    bound: UploadBound,
    message: String,
}

impl fmt::Display for UploadAborted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for UploadAborted {}

/// The bound that ended an upload attempt, when one did.
fn upload_bound_hit(source: &std::io::Error) -> Option<UploadBound> {
    source
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<UploadAborted>())
        .map(|aborted| aborted.bound)
}

/// How far one attempt's body has got, shared by the body the transport pulls from and the
/// driver watching it.
struct UploadProgress {
    started: Instant,
    /// Milliseconds after `started` at which the transport last took a body chunk.
    last_taken_ms: AtomicU64,
    taken: AtomicU64,
    /// Milliseconds after `started` at which the body ended, plus one; zero while it has not.
    finished_ms: AtomicU64,
}

impl UploadProgress {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            last_taken_ms: AtomicU64::new(0),
            taken: AtomicU64::new(0),
            finished_ms: AtomicU64::new(0),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        duration_millis_saturating(self.started.elapsed())
    }

    fn took(&self, bytes: usize) {
        self.taken.fetch_add(bytes as u64, Ordering::AcqRel);
        self.last_taken_ms
            .store(self.elapsed_ms(), Ordering::Release);
    }

    fn finish(&self) {
        self.finished_ms
            .store(self.elapsed_ms().saturating_add(1), Ordering::Release);
    }

    /// Start the response bound now, if the body has not ended: DSM may answer (a refusal, a
    /// proxy's 413) before it has taken the whole body.
    fn finish_if_unfinished(&self) {
        if self
            .finished_ms
            .compare_exchange(
                0,
                self.elapsed_ms().saturating_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            // The body already ended; that time stands.
        }
    }

    /// How long the bytes the connection may still hold after the last one was handed over take
    /// to reach DSM at the slowest rate an attempt may run at.
    ///
    /// "The last byte was sent" is when the transport took it, not when DSM received it: the socket
    /// buffers between hold up to megabytes, and on a slow link draining them takes longer than a
    /// short `--timeout`. Without this, a transfer that was still moving was ended as "DSM did not
    /// answer". Bounded by [`UPLOAD_DRAIN_ALLOWANCE_BYTES`] at [`UPLOAD_MINIMUM_RATE`], the same
    /// floor the ceiling holds every attempt to.
    fn drain_allowance(taken: u64) -> Duration {
        Duration::from_secs(
            taken
                .min(UPLOAD_DRAIN_ALLOWANCE_BYTES)
                .div_ceil(UPLOAD_MINIMUM_RATE),
        )
    }

    /// The bound this attempt has broken, if any, with the words that name it.
    fn broken_bound(&self, bounds: UploadBounds, label: &UploadLabel) -> Option<UploadAborted> {
        let now_ms = self.elapsed_ms();
        let taken = self.taken.load(Ordering::Acquire);
        let elapsed = Duration::from_millis(now_ms);
        let finished_ms = self.finished_ms.load(Ordering::Acquire);
        if finished_ms > 0 {
            let waited = Duration::from_millis(now_ms.saturating_sub(finished_ms - 1));
            let drain = Self::drain_allowance(taken);
            return (waited >= bounds.response.saturating_add(drain)).then(|| UploadAborted {
                bound: UploadBound::Response,
                message: format!(
                    "DSM did not answer within {} s (--timeout) after the last byte of {:?} \
                     ({} bytes) was sent, allowing {} s more for what the connection was still \
                     carrying",
                    bounds.response.as_secs(),
                    label.relative,
                    label.size,
                    drain.as_secs()
                ),
            });
        }
        let idle = Duration::from_millis(
            now_ms.saturating_sub(self.last_taken_ms.load(Ordering::Acquire)),
        );
        if idle >= bounds.stall {
            return Some(UploadAborted {
                bound: UploadBound::Stall,
                message: format!(
                    "the upload stalled: the connection took no body bytes for {} s ({taken} of \
                     {} bytes sent in {} s); check the link and any proxy in front of DSM, or \
                     raise --timeout",
                    bounds.stall.as_secs(),
                    label.size,
                    elapsed.as_secs()
                ),
            });
        }
        if elapsed >= bounds.ceiling {
            return Some(UploadAborted {
                bound: UploadBound::Ceiling,
                message: format!(
                    "the upload is too slow to finish: {taken} of {} bytes in {} s, below the {} \
                     bytes/s this file needs to arrive within the {} s one attempt may take; \
                     raise --timeout, or check the link",
                    label.size,
                    elapsed.as_secs(),
                    UPLOAD_MINIMUM_RATE,
                    bounds.ceiling.as_secs()
                ),
            });
        }
        None
    }
}

/// What an upload attempt is called in its errors.
struct UploadLabel {
    operation: String,
    relative: String,
    size: u64,
}

/// The file part of an upload, as the transport pulls it: chunks a reader thread fills.
struct UploadBody {
    chunks: tokio::sync::mpsc::Receiver<std::io::Result<bytes::Bytes>>,
    progress: Arc<UploadProgress>,
}

impl http_body::Body for UploadBody {
    type Data = bytes::Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<std::result::Result<http_body::Frame<Self::Data>, Self::Error>>>
    {
        match self.chunks.poll_recv(context) {
            std::task::Poll::Ready(Some(Ok(chunk))) => {
                self.progress.took(chunk.len());
                std::task::Poll::Ready(Some(Ok(http_body::Frame::data(chunk))))
            }
            std::task::Poll::Ready(Some(Err(error))) => std::task::Poll::Ready(Some(Err(error))),
            std::task::Poll::Ready(None) => {
                self.progress.finish();
                std::task::Poll::Ready(None)
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

/// A response the upload driver read in full, status, headers and body.
struct CollectedResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: Zeroizing<Vec<u8>>,
}

/// Send one upload attempt and wait for its whole answer, within its bounds.
///
/// The file is read on a blocking thread into `chunks`; the request runs on the upload runtime;
/// the calling thread only waits. Safe to call from inside a caller's own tokio runtime, as the
/// download path is.
fn run_upload_request(
    request: reqwest::RequestBuilder,
    mut reader: ObservedReader<File>,
    chunks: tokio::sync::mpsc::Sender<std::io::Result<bytes::Bytes>>,
    progress: Arc<UploadProgress>,
    bounds: UploadBounds,
    label: UploadLabel,
    cancellation: CancellationToken,
) -> Result<CollectedResponse> {
    let runtime = upload_runtime()?;
    let retired = Arc::new(AtomicBool::new(false));
    reader.retired = Some(Arc::clone(&retired));
    let handle = runtime.handle().clone();
    let stop = Arc::clone(&retired);
    let pump = runtime.spawn_blocking(move || pump_upload_body(reader, &chunks, &handle, &stop));
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let _task = runtime.spawn(async move {
        let result = drive_upload(request, &progress, bounds, &label, &cancellation).await;
        // The request is over, so its body is dropped and the reader finds the channel closed.
        // The reader is joined before the answer is given, so nothing it does afterwards can be
        // counted against the next attempt; a reader stuck in a read of a hung source is let go
        // after a grace, and `retired` keeps it silent.
        retired.store(true, Ordering::Release);
        if tokio::time::timeout(UPLOAD_READER_JOIN_GRACE, pump)
            .await
            .is_err()
        {
            // Detached on purpose: it holds nothing the next attempt uses.
        }
        if sender.send(result).is_err() {
            // Nothing waits any more: the calling thread only stops waiting when it panics.
        }
    });
    receiver.recv().map_err(|_| {
        Error::Message("upload runtime stopped before returning a result".to_owned())
    })?
}

/// Read the source into `chunks` until it ends, fails, or the attempt is over.
///
/// The attempt can end while the transport still holds the body (a stalled connection is not
/// torn down at once), so a send waiting for room also watches `stop` rather than waiting for the
/// channel to close.
fn pump_upload_body(
    mut reader: ObservedReader<File>,
    chunks: &tokio::sync::mpsc::Sender<std::io::Result<bytes::Bytes>>,
    runtime: &tokio::runtime::Handle,
    stop: &AtomicBool,
) {
    loop {
        let mut buffer = vec![0_u8; UPLOAD_BODY_CHUNK];
        let (chunk, last) = match reader.read(&mut buffer) {
            // The end of the body: dropping the sender ends the part.
            Ok(0) => return,
            Ok(count) => {
                buffer.truncate(count);
                (Ok(bytes::Bytes::from(buffer)), false)
            }
            // The reader's error is the request's error: a changed source, cancellation.
            Err(error) => (Err(error), true),
        };
        if !send_upload_chunk(chunks, chunk, runtime, stop) || last {
            return;
        }
    }
}

/// Hand one chunk to the transport, waiting for room; false once the attempt is over, in which
/// case the request has already ended with its own error.
fn send_upload_chunk(
    chunks: &tokio::sync::mpsc::Sender<std::io::Result<bytes::Bytes>>,
    mut chunk: std::io::Result<bytes::Bytes>,
    runtime: &tokio::runtime::Handle,
    stop: &AtomicBool,
) -> bool {
    loop {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        match runtime.block_on(chunks.send_timeout(chunk, UPLOAD_WATCH_INTERVAL)) {
            Ok(()) => return true,
            Err(tokio::sync::mpsc::error::SendTimeoutError::Timeout(back)) => chunk = back,
            Err(tokio::sync::mpsc::error::SendTimeoutError::Closed(_)) => return false,
        }
    }
}

/// The request half of [`run_upload_request`], on the upload runtime.
async fn drive_upload(
    request: reqwest::RequestBuilder,
    progress: &UploadProgress,
    bounds: UploadBounds,
    label: &UploadLabel,
    cancellation: &CancellationToken,
) -> Result<CollectedResponse> {
    let mut response = watch_upload(
        Box::pin(request.send()),
        progress,
        bounds,
        label,
        cancellation,
    )
    .await?;
    let status = response.status();
    let headers = response.headers().clone();
    let mut body = Zeroizing::new(Vec::new());
    // The answer, once it starts, is bounded like the wait for it.
    progress.finish_if_unfinished();
    while let Some(chunk) = watch_upload(
        Box::pin(response.chunk()),
        progress,
        bounds,
        label,
        cancellation,
    )
    .await?
    {
        let remaining = (MAX_JSON_RESPONSE + 1).saturating_sub(body.len() as u64);
        if chunk.len() as u64 > remaining {
            return Err(Error::InvalidResponse {
                operation: "SYNO.FileStation.Upload.upload".to_owned(),
                message: "response exceeded the 32 MiB safety limit".to_owned(),
            });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(CollectedResponse {
        status,
        headers,
        body,
    })
}

/// Await one step of an upload, checking its bounds and the cancellation token as it runs.
async fn watch_upload<T>(
    mut future: std::pin::Pin<
        Box<dyn std::future::Future<Output = reqwest::Result<T>> + Send + '_>,
    >,
    progress: &UploadProgress,
    bounds: UploadBounds,
    label: &UploadLabel,
    cancellation: &CancellationToken,
) -> Result<T> {
    loop {
        match tokio::time::timeout(UPLOAD_WATCH_INTERVAL, &mut future).await {
            Ok(result) => {
                return result.map_err(|source| Error::Http {
                    operation: label.operation.clone(),
                    source,
                });
            }
            Err(_) => {
                cancellation.check()?;
                if let Some(aborted) = progress.broken_bound(bounds, label) {
                    return Err(Error::HttpBody {
                        operation: label.operation.clone(),
                        source: std::io::Error::new(std::io::ErrorKind::TimedOut, aborted),
                    });
                }
            }
        }
    }
}

fn download_runtime() -> Result<&'static tokio::runtime::Runtime> {
    match DOWNLOAD_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(DOWNLOAD_RUNTIME_THREADS)
            .thread_name("sdsync-download-io")
            .enable_all()
            .build()
            .map_err(|error| error.to_string())
    }) {
        Ok(runtime) => Ok(runtime),
        Err(reason) => Err(Error::Message(format!(
            "failed to build the bounded download runtime: {reason}"
        ))),
    }
}

fn run_download_request(
    request: reqwest::RequestBuilder,
    remote_path: String,
    expected_size: u64,
    operation_timeout: Duration,
    cancellation: CancellationToken,
) -> Result<ContentMd5> {
    cancellation.check()?;
    let deadline = tokio::time::Instant::now()
        .checked_add(operation_timeout)
        .ok_or_else(|| Error::Message("operation timeout is too large".to_owned()))?;
    let runtime = download_runtime()?;
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let _task = runtime.spawn(async move {
        let result = download_content_fingerprint(
            request,
            &remote_path,
            expected_size,
            deadline,
            &cancellation,
        )
        .await;
        let _ = sender.send(result);
    });
    receiver.recv().map_err(|_| {
        Error::Message("bounded download runtime stopped before returning a result".to_owned())
    })?
}

async fn download_content_fingerprint(
    request: reqwest::RequestBuilder,
    remote_path: &str,
    expected_size: u64,
    deadline: tokio::time::Instant,
    cancellation: &CancellationToken,
) -> Result<ContentMd5> {
    let mut response = await_download(request.send(), deadline, cancellation, remote_path).await?;
    let status = response.status();
    if !status.is_success() {
        return Err(Error::HttpStatus {
            operation: "SYNO.FileStation.Download.download".to_owned(),
            status,
            message: static_status_hint(status)
                .unwrap_or(withheld_response_message("SYNO.FileStation.Download"))
                .to_owned(),
        });
    }

    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if content_type.starts_with("application/json") {
        let body =
            read_download_json_body(&mut response, deadline, cancellation, remote_path).await?;
        // The download path has no `ApiCallDetail` to attach a fault to: this JSON body is a DSM
        // error standing in for file content, and the error it raises is what the caller sees.
        let decoded = decode_response_body::<Value>(
            status,
            &body,
            "SYNO.FileStation.Download",
            "download",
            &mut None,
        );
        return match decoded {
            Err(error) => Err(error),
            Ok(_) => Err(Error::InvalidResponse {
                operation: "SYNO.FileStation.Download.download".to_owned(),
                message: "successful download returned a JSON envelope instead of file bytes"
                    .to_owned(),
            }),
        };
    }
    if !content_type.starts_with("application/octet-stream") {
        return Err(Error::InvalidResponse {
            operation: "SYNO.FileStation.Download.download".to_owned(),
            message: "download response was not an octet stream".to_owned(),
        });
    }
    if response
        .content_length()
        .is_some_and(|length| length != expected_size)
    {
        return Err(Error::RemoteSnapshotChanged(remote_path.to_owned()));
    }

    let mut hasher = ContentHasher::new();
    let mut bytes_read = 0_u64;
    while let Some(chunk) =
        await_download(response.chunk(), deadline, cancellation, remote_path).await?
    {
        bytes_read = bytes_read
            .checked_add(chunk.len() as u64)
            .ok_or_else(|| Error::RemoteSnapshotChanged(remote_path.to_owned()))?;
        if bytes_read > expected_size {
            return Err(Error::RemoteSnapshotChanged(remote_path.to_owned()));
        }
        hasher.update(&chunk);
    }
    cancellation.check()?;
    if tokio::time::Instant::now() >= deadline {
        return Err(Error::OperationTimedOut {
            operation: "remote content fingerprint download",
        });
    }
    if bytes_read != expected_size {
        return Err(Error::RemoteSnapshotChanged(remote_path.to_owned()));
    }
    Ok(hasher.finalize())
}

async fn read_download_json_body(
    response: &mut reqwest::Response,
    deadline: tokio::time::Instant,
    cancellation: &CancellationToken,
    remote_path: &str,
) -> Result<Zeroizing<Vec<u8>>> {
    let mut body = Zeroizing::new(Vec::new());
    while let Some(chunk) =
        await_download(response.chunk(), deadline, cancellation, remote_path).await?
    {
        let remaining = (MAX_JSON_RESPONSE + 1).saturating_sub(body.len() as u64);
        if chunk.len() as u64 > remaining {
            return Err(Error::InvalidResponse {
                operation: "SYNO.FileStation.Download.download".to_owned(),
                message: "response exceeded the 32 MiB safety limit".to_owned(),
            });
        }
        body.extend_from_slice(&chunk);
        if body.len() as u64 > MAX_JSON_RESPONSE {
            return Err(Error::InvalidResponse {
                operation: "SYNO.FileStation.Download.download".to_owned(),
                message: "response exceeded the 32 MiB safety limit".to_owned(),
            });
        }
    }
    Ok(body)
}

async fn await_download<T, F>(
    future: F,
    deadline: tokio::time::Instant,
    cancellation: &CancellationToken,
    remote_path: &str,
) -> Result<T>
where
    F: std::future::Future<Output = reqwest::Result<T>>,
{
    tokio::pin!(future);
    loop {
        cancellation.check()?;
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(Error::OperationTimedOut {
                operation: "remote content fingerprint download",
            });
        }
        let poll_at = (now + RATE_LIMIT_POLL_INTERVAL).min(deadline);
        if let Ok(result) = tokio::time::timeout_at(poll_at, &mut future).await {
            cancellation.check()?;
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::OperationTimedOut {
                    operation: "remote content fingerprint download",
                });
            }
            return result.map_err(|source| Error::Http {
                operation: format!("downloading {remote_path:?} for content verification"),
                source,
            });
        }
    }
}

/// Read the size and modified time a snapshot comparison depends on.
///
/// File Station reports both for every file when `size` and `time` are requested, so an absent
/// value is a malformed response rather than a real zero. Coercing it to `0` would let a file
/// that was replaced after planning compare equal to its stored snapshot and be deleted anyway,
/// so files fail closed here exactly as [`ApiClient::remote_file_size`] does. Directories are
/// exempt: DSM omits both fields for them, and directory snapshots are additionally guarded by
/// the descendant check in the sync executor.
fn file_metadata(
    operation: &str,
    kind: EntryKind,
    additional: &RemoteAdditionalWire,
) -> Result<(u64, i64)> {
    let size = additional.size;
    let mtime_seconds = additional.time.as_ref().and_then(|time| time.mtime);
    if kind == EntryKind::Directory {
        return Ok((size.unwrap_or(0), mtime_seconds.unwrap_or(0)));
    }
    let missing = match (size, mtime_seconds) {
        (Some(size), Some(mtime_seconds)) => return Ok((size, mtime_seconds)),
        (None, Some(_)) => "byte size",
        (Some(_), None) => "modified time",
        (None, None) => "byte size or modified time",
    };
    Err(Error::InvalidResponse {
        operation: operation.to_owned(),
        message: format!("file information contained no {missing}"),
    })
}

fn bounded_diagnostic_text(value: &str, maximum_chars: usize) -> (String, bool) {
    let mut characters = value.chars();
    let bounded = characters.by_ref().take(maximum_chars).collect::<String>();
    let truncated = characters.next().is_some();
    (bounded, truncated)
}

fn duration_millis_saturating(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

// ---------------------------------------------------------------------------------------------
// Decode diagnosis
// ---------------------------------------------------------------------------------------------

/// Describe a failed deserialization in schema terms, without repeating any response content.
///
/// serde's own message cannot be forwarded: `invalid type: string "…"` quotes the value it
/// rejected, and a DSM response body can carry a session identifier. Only four things are kept --
/// the classification, the member name serde named, serde's own description of what it wanted,
/// and the JSON *type* it found -- and the reported position is turned into a dotted member path
/// by walking the body's structure rather than by copying any part of it.
fn decode_fault(body: &[u8], error: &serde_json::Error) -> DecodeFault {
    let message = error.to_string();
    let (kind, field) = classify_decode_message(&message, error);
    let (container, member) = json_member_paths(body, error.line(), error.column());
    // A named member is described where it *should have been*, which for a missing or duplicated
    // one is inside its container rather than at the position the parser stopped at.
    let path = match kind {
        DecodeFaultKind::MissingField
        | DecodeFaultKind::UnknownField
        | DecodeFaultKind::DuplicateField => match (container.is_empty(), field.is_empty()) {
            (_, true) => container,
            (true, false) => field.clone(),
            (false, false) => format!("{container}.{field}"),
        },
        _ => member,
    };
    DecodeFault {
        kind,
        path: BoundedText::sanitized(&path),
        field: ShortToken::sanitized(&field),
        expected: ShortToken::sanitized(&expected_description(&message)),
        found: found_json_kind(&message, kind),
        line: u32::try_from(error.line()).unwrap_or(u32::MAX),
        column: u32::try_from(error.column()).unwrap_or(u32::MAX),
    }
}

/// Classify serde's message, and recover the member name it names.
///
/// Matching on the message text is deliberate: `serde_json::Error` exposes only a coarse
/// [`serde_json::error::Category`], and the difference between "the member is missing" and "the
/// member is the wrong type" is the whole value of this diagnostic. The category still decides
/// every case the message does not name, so an unrecognised message degrades to a coarse but
/// truthful classification rather than to a wrong one.
fn classify_decode_message(message: &str, error: &serde_json::Error) -> (DecodeFaultKind, String) {
    for (prefix, kind) in [
        ("missing field ", DecodeFaultKind::MissingField),
        ("unknown field ", DecodeFaultKind::UnknownField),
        ("duplicate field ", DecodeFaultKind::DuplicateField),
    ] {
        if let Some(rest) = message.strip_prefix(prefix) {
            return (kind, backtick_quoted(rest).unwrap_or_default());
        }
    }
    if message.starts_with("invalid type:")
        || message.starts_with("invalid value:")
        || message.starts_with("invalid length")
    {
        return (DecodeFaultKind::TypeMismatch, String::new());
    }
    let kind = match error.classify() {
        serde_json::error::Category::Syntax => DecodeFaultKind::Syntax,
        serde_json::error::Category::Eof => DecodeFaultKind::UnexpectedEnd,
        serde_json::error::Category::Data | serde_json::error::Category::Io => {
            DecodeFaultKind::Unspecified
        }
    };
    (kind, String::new())
}

/// The text between the first pair of backticks, which is how serde quotes a member name.
fn backtick_quoted(text: &str) -> Option<String> {
    let rest = text.strip_prefix('`')?;
    let end = rest.find('`')?;
    Some(rest[..end].to_owned())
}

/// Serde's own `expected` description, which comes from a `Visitor::expecting` implementation
/// and so is derived from the client's schema rather than from the server's bytes.
fn expected_description(message: &str) -> String {
    let Some(rest) = message.split(", expected ").nth(1) else {
        return String::new();
    };
    let end = rest.find(" at line ").unwrap_or(rest.len());
    rest[..end].trim().to_owned()
}

/// The JSON type serde named as *found*, taken from the type word alone.
///
/// `invalid type: string "abcdef"` yields [`JsonKind::String`] and nothing else: the word before
/// the value is the only part of that message this reads.
fn found_json_kind(message: &str, kind: DecodeFaultKind) -> JsonKind {
    if kind == DecodeFaultKind::MissingField {
        return JsonKind::Absent;
    }
    let Some(rest) = message.strip_prefix("invalid type: ") else {
        return JsonKind::Unknown;
    };
    let word = rest
        .split([' ', ',', '`'])
        .find(|word| !word.is_empty())
        .unwrap_or_default();
    match word {
        "null" | "unit" => JsonKind::Null,
        "boolean" => JsonKind::Bool,
        "integer" | "floating" => JsonKind::Number,
        "string" | "character" => JsonKind::String,
        "sequence" => JsonKind::Array,
        "map" => JsonKind::Object,
        _ => JsonKind::Unknown,
    }
}

/// The dotted paths of the member at a reported position, and of the container holding it.
///
/// Built by walking the body's structural bytes and keeping only object keys and array indices;
/// no scalar value is ever read, and a string is consumed for its span rather than its contents
/// unless it is in key position. Returns `(container, member)` so a caller can describe a member
/// that is *missing* -- which has a container but no position of its own -- as well as one that
/// is present under the wrong type.
fn json_member_paths(body: &[u8], line: usize, column: usize) -> (String, String) {
    enum Frame {
        Object { key: String, expecting_key: bool },
        Array { index: usize },
    }

    let target = decode_target_offset(body, line, column);
    let mut stack: Vec<Frame> = Vec::new();
    let mut index = 0_usize;
    while index < body.len() && index < target {
        match body[index] {
            b'"' => {
                let (text, next) = scan_json_string(body, index);
                if let Some(Frame::Object { key, expecting_key }) = stack.last_mut()
                    && *expecting_key
                {
                    *key = text;
                    *expecting_key = false;
                }
                index = next;
            }
            b'{' => {
                stack.push(Frame::Object {
                    key: String::new(),
                    expecting_key: true,
                });
                index += 1;
            }
            b'[' => {
                stack.push(Frame::Array { index: 0 });
                index += 1;
            }
            b'}' | b']' => {
                stack.pop();
                index += 1;
            }
            b',' => {
                match stack.last_mut() {
                    Some(Frame::Object { key, expecting_key }) => {
                        key.clear();
                        *expecting_key = true;
                    }
                    Some(Frame::Array { index }) => *index += 1,
                    None => {}
                }
                index += 1;
            }
            _ => index += 1,
        }
    }

    let mut container = String::new();
    let mut member = String::new();
    for frame in &stack {
        match frame {
            Frame::Object { key, .. } => {
                container = member.clone();
                if !key.is_empty() {
                    push_path_segment(&mut member, key);
                }
            }
            Frame::Array { index } => {
                container = member.clone();
                push_path_segment(&mut member, &index.to_string());
            }
        }
    }
    (container, member)
}

/// Where in the body the reported position falls, backed up onto a structural byte.
///
/// serde reports the position it had reached, which for a structural disagreement is at or just
/// past the bracket or brace that caused it. Stepping back onto that byte is what keeps a
/// container on the walk's stack at the moment the walk stops, and so keeps `data.files` from
/// reading as `data.files.0` merely because the parser had already consumed the `[`.
fn decode_target_offset(body: &[u8], line: usize, column: usize) -> usize {
    let mut offset = 0_usize;
    let mut current_line = 1_usize;
    while current_line < line && offset < body.len() {
        if body[offset] == b'\n' {
            current_line += 1;
        }
        offset += 1;
    }
    let mut target = offset
        .saturating_add(column.saturating_sub(1))
        .min(body.len());
    if target > 0 && matches!(body[target - 1], b'{' | b'[' | b'}' | b']') {
        target -= 1;
    }
    target
}

/// Consume one JSON string starting at `start`, returning its unescaped-enough text and the index
/// just past its closing quote.
///
/// Escapes are honoured only far enough to find the end of the string and to keep a key readable:
/// the text is used as a path segment and is sanitized before it reaches any record.
fn scan_json_string(body: &[u8], start: usize) -> (String, usize) {
    let mut text = String::new();
    let mut index = start + 1;
    while index < body.len() {
        match body[index] {
            b'"' => return (text, index + 1),
            b'\\' => {
                // The escaped byte cannot end the string, whatever it is.
                index += 2;
            }
            byte => {
                text.push(char::from(byte));
                index += 1;
            }
        }
    }
    (text, body.len())
}

fn push_path_segment(path: &mut String, segment: &str) {
    if !path.is_empty() {
        path.push('.');
    }
    path.push_str(segment);
}

/// Decode a response and record the facts that stop being observable once the body is read.
///
/// `Set-Cookie` and `Location` are read as presence and host respectively, before the body is
/// consumed. Neither header value is retained.
fn decode_response_observed<T: DeserializeOwned>(
    mut response: Response,
    api: &str,
    method: &str,
    facts: &mut ResponseFacts,
) -> Result<Option<T>> {
    let status = response.status();
    record_response_headers(status, response.headers(), facts);
    // Successful authentication responses contain the SID and may contain a SynoToken;
    // challenge responses can contain a short-lived challenge token. Erase the raw response
    // allocation after decoding. Deserialized and reqwest-owned intermediary allocations are
    // separate and cannot all be guaranteed zeroized by this layer.
    let mut body = Zeroizing::new(Vec::new());
    response
        .by_ref()
        .take(MAX_JSON_RESPONSE + 1)
        .read_to_end(&mut body)
        .map_err(|source| Error::HttpBody {
            operation: format!("{api}.{method}"),
            source,
        })?;
    facts.response_bytes = body.len() as u64;
    if body.len() as u64 > MAX_JSON_RESPONSE {
        return Err(Error::InvalidResponse {
            operation: format!("{api}.{method}"),
            message: "response exceeded the 32 MiB safety limit".to_owned(),
        });
    }
    decode_response_body(status, &body, api, method, &mut facts.decode)
}

/// Record what a response's status and headers reveal, before its body is read.
///
/// Read here rather than in `decode_response_body`, which receives only the status and the body
/// bytes: by then the headers are gone. Whether DSM rotates the session on a *successful* response
/// is the fact that distinguishes a stale client-held identifier from a rejected one.
/// Parse an HTTP `Date` in the IMF-fixdate form RFC 9110 requires senders to use
/// (`Sun, 06 Nov 1994 08:49:37 GMT`), to Unix seconds.
///
/// The obsolete RFC 850 and asctime forms are not accepted: a responder sending them gets no NAS
/// clock, which makes the evidence it verified racy (never served) rather than wrongly dated.
pub(crate) fn parse_http_date(value: &str) -> Option<i64> {
    let value = value.trim();
    let (_, rest) = value.split_once(", ")?;
    let mut parts = rest.split(' ');
    let day: i64 = parts.next().filter(|day| day.len() == 2)?.parse().ok()?;
    let month = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next().filter(|year| year.len() == 4)?.parse().ok()?;
    let clock = parts.next()?;
    if parts.next()? != "GMT" || parts.next().is_some() {
        return None;
    }
    let mut fields = clock.split(':');
    let mut field = |limit: i64| -> Option<i64> {
        let text = fields.next().filter(|text| text.len() == 2)?;
        let number: i64 = text.parse().ok()?;
        (0..=limit).contains(&number).then_some(number)
    };
    let (hour, minute, second) = (field(23)?, field(59)?, field(60)?);
    if fields.next().is_some() || !(1..=31).contains(&day) {
        return None;
    }
    // Days from the civil date (Howard Hinnant's algorithm), proleptic Gregorian.
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let year_of_era = shifted - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second)
}

fn record_response_headers(status: StatusCode, headers: &HeaderMap, facts: &mut ResponseFacts) {
    facts.http_status = Some(status.as_u16());
    facts.server_date = headers
        .get(reqwest::header::DATE)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_http_date);
    (facts.set_cookie_count, facts.set_cookie_names) = set_cookie_names(headers);
    facts.cookies = cookie_facts(headers);
    facts.intermediary = intermediary_facts(headers);
    facts.redirect_host = headers
        .get(LOCATION)
        .and_then(|location| location.to_str().ok())
        .and_then(redirect_host);
}

/// [`decode_response_observed`] for a response the upload driver already read in full.
fn decode_collected_response<T: DeserializeOwned>(
    response: &CollectedResponse,
    api: &str,
    method: &str,
    facts: &mut ResponseFacts,
) -> Result<Option<T>> {
    record_response_headers(response.status, &response.headers, facts);
    facts.response_bytes = response.body.len() as u64;
    decode_response_body(
        response.status,
        &response.body,
        api,
        method,
        &mut facts.decode,
    )
}

/// Decode one DSM envelope, recording *why* it did not decode when it does not.
///
/// `fault` receives the schema-level description of a deserialization failure. It is separate
/// from the returned error because [`Error::InvalidResponse`] is raised from a dozen places that
/// have no serde error to describe, and because the record it feeds must stay `Copy` and free of
/// response content.
fn decode_response_body<T: DeserializeOwned>(
    status: StatusCode,
    body: &[u8],
    api: &str,
    method: &str,
    fault: &mut Option<DecodeFault>,
) -> Result<Option<T>> {
    // API discovery is the only unauthenticated response decoded here. Every other API either
    // receives login material or an authenticated SID/SynoToken. Default to withholding those
    // response bodies so a diagnostic proxy cannot reflect request secrets into user-visible
    // errors or logs.
    let withhold_response_body = api != "SYNO.API.Info";
    if !status.is_success() {
        return Err(Error::HttpStatus {
            operation: format!("{api}.{method}"),
            status,
            message: match static_status_hint(status) {
                Some(hint) => hint.to_owned(),
                None if withhold_response_body => withheld_response_message(api).to_owned(),
                None => http_status_hint(status, body),
            },
        });
    }

    let envelope: Envelope<T> = serde_json::from_slice(body).map_err(|error| {
        let diagnosis = decode_fault(body, &error);
        *fault = Some(diagnosis);
        let route_hint = if looks_like_html(body) {
            " (the proxy returned HTML, so /webapi/* is probably routed to the File Station UI instead of WebAPI)"
        } else {
            ""
        };
        // serde's own text quotes the value it rejected, so it is forwarded only for the one
        // unauthenticated API whose body is already reportable. Everywhere else the schema-level
        // diagnosis says the same thing about the *shape* without republishing the bytes.
        let detail = if withhold_response_body {
            format!(
                "{}; response: [{}]",
                diagnosis.describe(),
                withheld_response_message(api)
            )
        } else {
            format!("{error}; response: {}", response_snippet(body))
        };
        Error::InvalidResponse {
            operation: format!("{api}.{method}"),
            message: format!("expected a DSM JSON envelope: {detail}{route_hint}"),
        }
    })?;
    if envelope.success {
        return Ok(envelope.data);
    }
    let error = envelope.error.unwrap_or(ApiErrorWire {
        code: 100,
        errors: Value::Null,
    });
    let description = api_error_description(api, error.code)
        .map(|description| format!(": {description}"))
        .unwrap_or_default();
    Err(Error::Api {
        api: api.to_owned(),
        operation: method.to_owned(),
        code: error.code,
        description,
        // Auth challenges can contain short-lived challenge tokens, and a diagnostic proxy can
        // reflect authenticated request fields. Never retain either class of response detail in
        // an error that the CLI (or Debug logging) might print.
        //
        // DSM's own inner codes are kept, as bare numbers: a folder-create 1100 says nothing until
        // its `errors[].code` does (RE-10), and a number carries nothing a proxy could reflect.
        details: if withhold_response_body {
            inner_error_codes(error.errors)
        } else {
            error_details(error.errors)
        },
    })
}

/// The numeric `code` of each entry in a DSM `errors` member, and nothing else from it.
fn inner_error_codes(errors: Value) -> Vec<Value> {
    error_details(errors)
        .iter()
        .filter_map(|detail| detail.get("code").and_then(Value::as_i64))
        .map(|code| serde_json::json!({ "code": code }))
        .collect()
}

fn withheld_response_message(api: &str) -> &'static str {
    if api == "SYNO.API.Auth" {
        "authentication response body withheld"
    } else {
        "authenticated API response body withheld"
    }
}

fn error_details(value: Value) -> Vec<Value> {
    match value {
        Value::Null => Vec::new(),
        Value::Array(values) => values,
        value => vec![value],
    }
}

pub fn normalize_base_url(input: &str, allow_http: bool) -> Result<Url> {
    let raw = input.trim();
    let normalized = if raw.ends_with('/') {
        raw.to_owned()
    } else {
        format!("{raw}/")
    };
    let url = Url::parse(&normalized).map_err(|error| Error::InvalidUrl(error.to_string()))?;
    if url.scheme() != "https" && !(allow_http && url.scheme() == "http") {
        return Err(Error::HttpsRequired);
    }
    if url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err(Error::InvalidUrl(
            "URL must have a host and must not contain credentials".to_owned(),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(Error::InvalidUrl(
            "query strings and fragments are not allowed".to_owned(),
        ));
    }
    Ok(url)
}

/// Describe a connected client's transport identity.
///
/// `normalize_base_url` has already rejected credentials, a query, and a fragment, so only the
/// host and path remain, and both still pass the record sanitizer on the way in.
fn connection_detail(base: &Url, options: &ClientOptions) -> ConnectionDetail {
    ConnectionDetail {
        scheme: if base.scheme() == "http" {
            UrlScheme::Http
        } else {
            UrlScheme::Https
        },
        host: BoundedText::sanitized(base.host_str().unwrap_or_default()),
        port: base.port(),
        base_path: BoundedText::sanitized(base.path()),
        certificate_verification: if options.accept_invalid_certs {
            CertificateVerification::Disabled
        } else if options.ca_certificate.is_some() {
            CertificateVerification::CustomCa
        } else {
            CertificateVerification::Enabled
        },
    }
}

/// Load the operator's pinned CA, rejecting a file that pins nothing.
///
/// The rustls backend only stores the PEM bytes here and parses them when the client is built, so
/// a file holding no CERTIFICATE section at all -- an empty, truncated, or simply mistaken file --
/// would be accepted in silence and leave the operator believing a CA was pinned when nothing was
/// added to the trust store. Counting the sections up front makes that loud; an unreadable payload
/// is deliberately left to surface where reqwest actually rejects it, when the client is built.
fn load_ca_certificate(path: &std::path::Path) -> Result<Certificate> {
    let pem = fs::read(path).map_err(|source| Error::FileIo {
        path: path.to_path_buf(),
        source,
    })?;
    if Certificate::from_pem_bundle(&pem).is_ok_and(|certificates| certificates.is_empty()) {
        return Err(Error::Message(format!(
            "CA certificate file {path:?} contains no certificate; --ca-certificate must name a PEM file with at least one CERTIFICATE block"
        )));
    }
    Certificate::from_pem(&pem).map_err(|source| Error::Http {
        operation: format!("loading CA certificate {path:?}"),
        source,
    })
}

/// A blocking client for transport probes, trusting exactly what the control client trusts.
///
/// Connection reuse is switched off so every request this client makes pays for a fresh DNS
/// lookup, TCP connect, and TLS handshake. That is the opposite of what the control client wants
/// and precisely what a latency measurement needs: a pooled second request would report the cost
/// of an already-open socket and hide the very variance the probe exists to find.
///
/// `request_timeout` is the caller's ceiling, and it is *not* clamped to something small here.
/// It once was -- four seconds -- and against a QuickConnect relay whose unauthenticated
/// discovery request measurably takes 3.8 seconds, every probe sample timed out while the control
/// client on the same host succeeded. A probe that gives up sooner than the client it is meant to
/// explain reports a fault that does not exist; the budget's own ceiling bounds it instead.
pub(crate) fn probe_client(
    options: &ClientOptions,
    request_timeout: Duration,
) -> Result<HttpClient> {
    let timeout = request_timeout.min(control_request_timeout(options.request_timeout));
    let mut builder = crate::blocking_client_builder()?
        .connect_timeout(options.connect_timeout.min(timeout))
        .timeout(timeout)
        .redirect(Policy::none())
        .pool_max_idle_per_host(0)
        .user_agent(concat!("synology-drive-sync/", env!("SDSYNC_VERSION")));
    if options.accept_invalid_certs {
        builder = builder.danger_accept_invalid_certs(true);
    }
    if let Some(path) = &options.ca_certificate {
        builder = builder.add_root_certificate(load_ca_certificate(path)?);
    }
    builder.build().map_err(|source| Error::Http {
        operation: "building transport probe client".to_owned(),
        source,
    })
}

/// The path component of a request URL, for instrumentation.
///
/// Deliberately the path alone: the host is reported once by [`connection_detail`], and a query
/// string is never included because DSM control requests carry their parameters in the body.
fn route_text(url: &Url) -> BoundedText {
    BoundedText::sanitized(url.path())
}

/// The cookie *names* a response set, comma separated, with how many it set.
///
/// Only the text before the first `=` of each `Set-Cookie` header is kept. A cookie value -- which
/// for DSM is a live session identifier -- is dropped with the rest of the header, along with every
/// attribute after the first `;`. The result still passes the record sanitizer.
fn set_cookie_names(headers: &HeaderMap) -> (u16, BoundedText) {
    let mut count = 0_u16;
    let mut names = String::new();
    for header in headers.get_all(SET_COOKIE) {
        count = count.saturating_add(1);
        let Ok(text) = header.to_str() else {
            continue;
        };
        let name = text
            .split(';')
            .next()
            .unwrap_or_default()
            .split('=')
            .next()
            .unwrap_or_default()
            .trim();
        if name.is_empty() {
            continue;
        }
        if !names.is_empty() {
            names.push(',');
        }
        names.push_str(name);
    }
    (count, BoundedText::sanitized(&names))
}

/// Per-process salt for cookie value digests.
///
/// Drawn once at first use from the wall clock and the process id, which is enough that a digest
/// printed by one run cannot be lined up against one printed by another. This is not the reason
/// the digest is safe -- 32 bits folded out of a keyed hash of a forty-character opaque token is
/// not invertible with or without a salt -- it simply removes the question entirely.
fn cookie_fingerprint_salt() -> u64 {
    static SALT: OnceLock<u64> = OnceLock::new();
    *SALT.get_or_init(|| {
        let nanos = UNIX_EPOCH
            .elapsed()
            .map(|elapsed| u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX))
            .unwrap_or(0x9e37_79b9_7f4a_7c15);
        nanos.rotate_left(17).wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ u64::from(std::process::id()).wrapping_mul(0xff51_afd7_ed55_8ccd)
    })
}

/// A salted digest of a cookie value, for equality comparison and nothing else.
///
/// The value is read, folded, and dropped: no part of it is stored, returned, or recoverable from
/// the result.
fn cookie_fingerprint(value: &str) -> u32 {
    // FNV-1a, seeded with the per-process salt rather than the published offset basis.
    let mut hash = 0xcbf2_9ce4_8422_2325_u64 ^ cookie_fingerprint_salt();
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    // Folded to 32 bits because the report only compares digests for equality, and a short token
    // is what an operator can actually scan down a column of call records.
    (((hash >> 32) ^ hash) & 0xffff_ffff) as u32
}

/// Describe one `Set-Cookie` header: its name, its attributes, and a digest of its value.
///
/// The value is used to compute the digest and its length, and is then dropped. Attribute names
/// are matched case-insensitively, as RFC 6265 requires. `Path` and `Domain` are recorded as
/// presence only, because a `Domain` names the scope an intermediary claims and presence answers
/// the diagnostic question without publishing it.
fn describe_set_cookie(header: &str) -> Option<CookieFact> {
    let mut parts = header.split(';');
    let (name, value) = parts.next()?.trim().split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let value = value.trim();
    let mut fact = CookieFact {
        name: ShortToken::sanitized(name),
        fingerprint: cookie_fingerprint(value),
        value_length: u16::try_from(value.len()).unwrap_or(u16::MAX),
        ..CookieFact::default()
    };
    let mut max_age: Option<i64> = None;
    for attribute in parts {
        let (key, attribute_value) = match attribute.trim().split_once('=') {
            Some((key, attribute_value)) => (key.trim(), attribute_value.trim()),
            None => (attribute.trim(), ""),
        };
        if key.eq_ignore_ascii_case("expires") {
            fact.expires_present = true;
        } else if key.eq_ignore_ascii_case("max-age") {
            fact.max_age_present = true;
            max_age = attribute_value.parse().ok();
        } else if key.eq_ignore_ascii_case("secure") {
            fact.secure = true;
        } else if key.eq_ignore_ascii_case("httponly") {
            fact.http_only = true;
        } else if key.eq_ignore_ascii_case("path") {
            fact.path_present = true;
        } else if key.eq_ignore_ascii_case("domain") {
            fact.domain_present = true;
        } else if key.eq_ignore_ascii_case("samesite") {
            fact.same_site = if attribute_value.eq_ignore_ascii_case("strict") {
                CookieSameSite::Strict
            } else if attribute_value.eq_ignore_ascii_case("lax") {
                CookieSameSite::Lax
            } else if attribute_value.eq_ignore_ascii_case("none") {
                CookieSameSite::None
            } else {
                CookieSameSite::Unrecognized
            };
        }
    }
    fact.persistence = if max_age.is_some_and(|seconds| seconds <= 0)
        || (value.is_empty() && (fact.expires_present || fact.max_age_present))
    {
        CookiePersistence::Deletion
    } else if fact.expires_present || fact.max_age_present {
        CookiePersistence::Persistent
    } else {
        CookiePersistence::Session
    };
    Some(fact)
}

/// Describe every cookie a response set, up to the record's fixed capacity.
pub(crate) fn cookie_facts(headers: &HeaderMap) -> CookieFacts {
    let mut facts = CookieFacts::default();
    for header in headers.get_all(SET_COOKIE) {
        match header.to_str().ok().and_then(describe_set_cookie) {
            Some(fact) => facts.push(fact),
            // A header that is not valid UTF-8, or carries no `name=`, is still evidence that
            // something set a cookie. Counting it keeps the record from claiming to be complete.
            None => facts.push_undescribed(),
        }
    }
    facts
}

/// Recognise a caching or content-delivery intermediary from the headers it adds.
fn cdn_marker(headers: &HeaderMap) -> CdnMarker {
    let present = |name: &str| headers.contains_key(name);
    let server_mentions = |needle: &str| {
        headers
            .get("server")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains(needle))
    };
    if present("cf-ray") || present("cf-cache-status") || server_mentions("cloudflare") {
        CdnMarker::Cloudflare
    } else if present("x-amz-cf-id") || present("x-amz-cf-pop") || server_mentions("cloudfront") {
        CdnMarker::CloudFront
    } else if present("x-served-by") || present("fastly-io-info") || server_mentions("fastly") {
        CdnMarker::Fastly
    } else if present("x-akamai-transformed") || present("akamai-grn") {
        CdnMarker::Akamai
    } else if present("x-varnish") || server_mentions("varnish") {
        CdnMarker::Varnish
    } else if present("x-cache") || present("x-cache-hits") || present("x-proxy-cache") {
        CdnMarker::Other
    } else {
        CdnMarker::None
    }
}

/// How many cookies a response set under a name DSM itself never uses.
///
/// A load balancer's affinity cookie is the clearest single sign that requests are being pinned
/// -- or, when it is absent from a relay, that nothing is pinning them at all.
fn foreign_cookie_count(headers: &HeaderMap) -> u16 {
    let mut count = 0_u16;
    for header in headers.get_all(SET_COOKIE) {
        let Ok(text) = header.to_str() else {
            continue;
        };
        let name = text
            .split(';')
            .next()
            .unwrap_or_default()
            .split('=')
            .next()
            .unwrap_or_default()
            .trim();
        if !name.is_empty()
            && !DSM_COOKIE_NAMES
                .iter()
                .any(|known| known.eq_ignore_ascii_case(name))
        {
            count = count.saturating_add(1);
        }
    }
    count
}

/// Fingerprint the machinery between this client and DSM from one response's headers.
///
/// Banner values are kept, bounded and sanitized: naming the proxy is the entire point of the
/// check, and the same records already name a redirect's host. Nothing here reads a cookie value,
/// a body, or a request header.
pub(crate) fn intermediary_facts(headers: &HeaderMap) -> IntermediaryFacts {
    let banner = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(ShortToken::sanitized)
            .unwrap_or_default()
    };
    IntermediaryFacts {
        via: banner("via"),
        server: banner("server"),
        powered_by: banner("x-powered-by"),
        // These are request headers. Meeting one in a *response* means something on the path
        // echoed it back, which only a proxy that rewrites them does.
        forwarded_for_reflected: headers.contains_key("x-forwarded-for")
            || headers.contains_key("forwarded"),
        real_ip_reflected: headers.contains_key("x-real-ip") || headers.contains_key("x-client-ip"),
        cdn_marker: cdn_marker(headers),
        foreign_cookie_count: foreign_cookie_count(headers),
    }
}

/// The host of a redirect target, or `None` when the target is relative.
///
/// Only the host is retained. A relay's `Location` can carry query parameters, and those are
/// exactly the sort of reflected request state this crate withholds everywhere else.
fn redirect_host(location: &str) -> Option<BoundedText> {
    Url::parse(location)
        .ok()
        .and_then(|url| url.host_str().map(BoundedText::sanitized))
}

/// Fold the pre-body response facts into the record that will be reported.
fn apply_response_facts(record: &mut ApiCallDetail, facts: ResponseFacts) {
    record.http_status = facts.http_status;
    record.set_cookie_count = facts.set_cookie_count;
    record.set_cookie_names = facts.set_cookie_names;
    record.cookies = facts.cookies;
    record.intermediary = facts.intermediary;
    record.redirect_host = facts.redirect_host;
    record.response_bytes = facts.response_bytes;
    record.decode = facts.decode;
}

/// Fold a decoded result into the record that will be reported.
fn apply_outcome<T>(record: &mut ApiCallDetail, result: &Result<T>, api: &str) {
    let (outcome, dsm_code, dsm_description) = classify_outcome(result, api);
    record.outcome = outcome;
    record.dsm_code = dsm_code;
    record.dsm_description = dsm_description;
}

/// Classify a decoded response for instrumentation.
///
/// The DSM description is re-derived from [`api_error_description`] rather than parsed out of
/// `Error::Api`'s pre-formatted string, so the record holds a compile-time literal.
fn classify_outcome<T>(
    result: &Result<T>,
    api: &str,
) -> (RequestOutcome, Option<i64>, Option<&'static str>) {
    match result {
        Ok(_) => (RequestOutcome::Ok, None, None),
        Err(Error::Api { code, .. }) => (
            RequestOutcome::DsmError,
            Some(*code),
            api_error_description(api, *code),
        ),
        Err(Error::HttpStatus { status, .. }) => (
            if status.is_redirection() {
                RequestOutcome::Redirect
            } else {
                RequestOutcome::HttpStatus
            },
            None,
            None,
        ),
        Err(Error::InvalidResponse { .. }) => (RequestOutcome::Decode, None, None),
        Err(_) => (RequestOutcome::Transport, None, None),
    }
}

fn endpoint_url(base: &Url, discovered_path: &str) -> Result<Url> {
    if discovered_path.is_empty()
        || discovered_path.starts_with('/')
        || discovered_path.contains('\\')
        || discovered_path.contains('?')
        || discovered_path.contains('#')
        || discovered_path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err(Error::InvalidResponse {
            operation: "API endpoint discovery".to_owned(),
            message: format!("server returned unsafe CGI path {discovered_path:?}"),
        });
    }
    let webapi = base
        .join("webapi/")
        .map_err(|error| Error::InvalidUrl(error.to_string()))?;
    let endpoint = webapi
        .join(discovered_path)
        .map_err(|error| Error::InvalidUrl(error.to_string()))?;
    if endpoint.origin() != base.origin() || !endpoint.path().starts_with(webapi.path()) {
        return Err(Error::InvalidResponse {
            operation: "API endpoint discovery".to_owned(),
            message: format!("server returned escaping CGI path {discovered_path:?}"),
        });
    }
    Ok(endpoint)
}

struct ObservedReader<R> {
    inner: R,
    observer: Option<UploadObserver>,
    cancelled: Arc<AtomicBool>,
    /// `None` leaves the reader on the unmetered path it has always taken.
    throttle: Option<UploadThrottle>,
    /// The run's cancellation token, consulted on every read.
    ///
    /// The reader used to have exactly two ways to abandon a body: an observer that declined, and
    /// the throttle's own check — and the throttle exists only under `--max-rate`. So an upload
    /// with no observer and no rate limit was a plain passthrough with no cancellation point at
    /// all between the one check at the top of the attempt and the arrival of the response. The
    /// copy fallback was exactly that call, and a Ctrl-C during a multi-gigabyte fallback kept
    /// streaming for up to the full `--timeout`. Checking here closes it for every caller, present
    /// and future, and makes an observer's `stop`-watching an optimisation rather than the only
    /// mechanism.
    cancellation: CancellationToken,
    /// Fingerprints the bytes this reader hands to the transport, when the caller asked for it.
    ///
    /// The bytes are already in hand, so this shares the read the transfer performs instead of
    /// adding one. It replaces the post-upload re-read of the whole source file, and answers a
    /// strictly better question than that re-read did: not "does the file on disk still hash to the
    /// planned fingerprint" but "did the bytes that went onto the wire hash to it".
    streamed: Option<Arc<Mutex<StreamedBody>>>,
    /// The source this body is read from, checked before the reader admits end of file.
    ///
    /// The multipart encoder reads the file part to end of file before it writes the closing
    /// boundary, so an error returned *here* aborts the request while DSM still holds an
    /// unterminated body, and nothing is committed. Checked only after the transfer, a source
    /// edited mid-upload had already been written to the destination (`overwrite=true`) as a
    /// mixture of two versions, and the run only then reported that it had changed.
    source_guard: Option<SourceGuard>,
    /// Set once the attempt this reader feeds has ended. The reader runs on its own thread, and a
    /// read that finished after its attempt was given up must not report bytes into the next one.
    retired: Option<Arc<AtomicBool>>,
}

/// What [`ObservedReader`] verifies about its source before ending the body.
struct SourceGuard {
    local: LocalEntry,
    /// Set when the reader refused to end the body because the source changed.
    changed: Arc<AtomicBool>,
}

impl SourceGuard {
    /// Whether the bytes sent so far, and the file on disk now, are still the planned source.
    fn intact(&self, streamed: Option<&Mutex<StreamedBody>>) -> bool {
        if let (Some(expected), Some(streamed)) = (self.local.content_md5, streamed) {
            let streamed = streamed.lock().unwrap_or_else(PoisonError::into_inner);
            if streamed.bytes != self.local.size
                || !content_evidence_matches(expected, streamed.hasher.fingerprint())
            {
                return false;
            }
        }
        verify_local_snapshot(&self.local).is_ok()
    }

    fn refuse(&self) -> std::io::Error {
        self.changed.store(true, Ordering::Release);
        std::io::Error::other("upload source changed while it was being sent")
    }
}

/// What an upload body reader observed about the bytes it sent.
#[derive(Clone)]
struct StreamedBody {
    hasher: crate::integrity::ContentHasher,
    bytes: u64,
}

impl StreamedBody {
    fn new() -> Self {
        Self {
            hasher: crate::integrity::ContentHasher::new(),
            bytes: 0,
        }
    }

    fn update(&mut self, chunk: &[u8]) {
        self.hasher.update(chunk);
        self.bytes = self.bytes.saturating_add(chunk.len() as u64);
    }
}

/// How far a failed digest reaches.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DigestScope {
    /// Confined to the file, and may clear on its own: defer it.
    File,
    /// The account may not read this one file (DSM 105 while the session answers a request every
    /// account may make). Lasting, until someone changes its permissions.
    Unreadable,
    /// About every file: fail the run.
    Run,
}

impl ApiClient {
    /// [`digest_failure_is_per_file`], plus the one case it cannot decide alone: DSM's 105 is both
    /// "this session is gone" and "this account may not read this path". A liveness probe tells
    /// the two apart, so one unreadable file no longer fails every content run, and an expired
    /// session (after re-login failed) still fails it once.
    fn digest_failure_scope(&self, error: &Error) -> DigestScope {
        if error.api_code() == Some(105) {
            return if self.confirm_file_station_session().is_ok() {
                DigestScope::Unreadable
            } else {
                DigestScope::Run
            };
        }
        if digest_failure_is_per_file(error) {
            DigestScope::File
        } else {
            DigestScope::Run
        }
    }
}

/// Consecutive per-file digest failures with one cause, and failures before any success, beyond
/// which the cause is taken to be the NAS rather than the files.
const DIGEST_BREAKER_THRESHOLD: usize = 3;

/// Stops a digest pass that is deferring files for a cause they share.
///
/// Timeouts, unusable answers and 404s can each be about one file. Three in a row with the same
/// cause, or three before a single success, are about the NAS or the link: deferring every file
/// cost a timeout per file and reported thousands of paths for one problem. A missing file (408)
/// and a file the account may not read (105, probed) are about their file however many there are,
/// and are not counted.
#[derive(Debug, Default)]
struct DigestBreaker {
    successes: usize,
    failures: Vec<String>,
    consecutive_class: Option<String>,
    consecutive: Vec<String>,
}

impl DigestBreaker {
    fn succeeded(&mut self) {
        self.successes += 1;
        self.consecutive_class = None;
        self.consecutive.clear();
    }

    fn failed(&mut self, relative: &str, error: &Error) -> Result<()> {
        if matches!(error.api_code(), Some(105 | 408)) {
            return Ok(());
        }
        let class = digest_cause_class(error);
        if self.consecutive_class.as_deref() != Some(class.as_str()) {
            self.consecutive_class = Some(class);
            self.consecutive.clear();
        }
        self.consecutive.push(relative.to_owned());
        self.failures.push(relative.to_owned());
        let tripped = if self.consecutive.len() >= DIGEST_BREAKER_THRESHOLD {
            Some(&self.consecutive)
        } else if self.successes == 0 && self.failures.len() >= DIGEST_BREAKER_THRESHOLD {
            Some(&self.failures)
        } else {
            None
        };
        match tripped {
            Some(paths) => Err(Error::RemoteDigestsFailing {
                cause: Box::new(clone_digest_error(error)),
                paths: paths.clone(),
            }),
            None => Ok(()),
        }
    }
}

/// A cause class for [`DigestBreaker`]: the error kind, with its DSM code or HTTP status.
fn digest_cause_class(error: &Error) -> String {
    match error {
        Error::Api { code, .. } => format!("dsm-{code}"),
        Error::HttpStatus { status, .. } => format!("http-{}", status.as_u16()),
        Error::OperationTimedOut { .. } => "timeout".to_owned(),
        Error::InvalidResponse { .. } => "invalid-response".to_owned(),
        Error::InvalidContentHash => "invalid-digest".to_owned(),
        Error::ContentVerificationFailed(_) => "content-verification".to_owned(),
        _ => "other".to_owned(),
    }
}

/// A copy of a per-file digest error, which are all plain data. (`Error` is not `Clone` because
/// some variants carry I/O sources; none of those reaches here.)
fn clone_digest_error(error: &Error) -> Error {
    match error {
        Error::Api {
            api,
            operation,
            code,
            description,
            details,
        } => Error::Api {
            api: api.clone(),
            operation: operation.clone(),
            code: *code,
            description: description.clone(),
            details: details.clone(),
        },
        Error::HttpStatus {
            operation,
            status,
            message,
        } => Error::HttpStatus {
            operation: operation.clone(),
            status: *status,
            message: message.clone(),
        },
        Error::OperationTimedOut { operation } => Error::OperationTimedOut { operation },
        Error::InvalidResponse { operation, message } => Error::InvalidResponse {
            operation: operation.clone(),
            message: message.clone(),
        },
        Error::InvalidContentHash => Error::InvalidContentHash,
        Error::ContentVerificationFailed(path) => Error::ContentVerificationFailed(path.clone()),
        other => Error::Message(other.to_string()),
    }
}

/// Attach the remote file a digest failure was for, keeping the error's kind and DSM code.
fn naming_remote_file(error: Error, remote_path: &str) -> Error {
    match error {
        Error::Api {
            api,
            operation,
            code,
            description,
            details,
        } => Error::Api {
            api,
            operation,
            code,
            description: format!("{description} (file {remote_path:?})"),
            details,
        },
        Error::InvalidResponse { operation, message } => Error::InvalidResponse {
            operation,
            message: format!("{message} (file {remote_path:?})"),
        },
        Error::HttpStatus {
            operation,
            status,
            message,
        } => Error::HttpStatus {
            operation: format!("{operation} of {remote_path:?}"),
            status,
            message,
        },
        Error::Http { operation, source } => Error::Http {
            operation: format!("{operation} of {remote_path:?}"),
            source,
        },
        Error::HttpBody { operation, source } => Error::HttpBody {
            operation: format!("{operation} of {remote_path:?}"),
            source,
        },
        other => other,
    }
}

/// Classify a failed mutation of one remote path: a refusal confined to that path becomes
/// [`Error::RemoteRefused`], and anything else keeps its kind and gains the path.
///
/// Before this, one name DSM refused (a CJK name over 255 bytes, a folder whose ACL denies this
/// account, a 5 GB file on a FAT32-limited share) failed the whole run and stopped every peer
/// upload, on every run, with an error that named no path at all (ADV-R-1).
///
/// Only codes that describe the path are per-path: its name (400, 418, 1802), this account's
/// rights on it (105 that survived the liveness probe, 407), a clash with what is there (414),
/// its folder's limits (1100, 1101) or its size for the destination filesystem (1804). A dead
/// session, a busy subsystem, a read-only volume or a full quota (415, 416) is about every path
/// after it, and stays a run failure.
fn classify_path_refusal(error: Error, remote_path: &str) -> Error {
    match error {
        // "Folder creation failed" says why only in its inner code (RE-10). A volume that is
        // read-only, over quota or full concerns every write, so it fails the run as those codes
        // always have; a cause about this path is refused as that cause, with DSM's 1100 named.
        Error::Api {
            api,
            operation,
            code: 1100,
            description,
            details,
        } => match inner_code(&details) {
            Some(inner @ (411 | 415 | 416)) => naming_remote_path(
                Error::Api {
                    api,
                    operation,
                    code: 1100,
                    description: format!("{description} (inner code {inner})"),
                    details,
                },
                remote_path,
            ),
            Some(inner @ (105 | 407 | 400 | 412 | 413 | 414 | 418)) => Error::RemoteRefused {
                operation: format!("{api}.{operation}"),
                path: remote_path.to_owned(),
                code: inner,
                description: format!(
                    "{}, reported as folder creation failure 1100",
                    api_error_description(&api, inner)
                        .map(|text| format!(": {text}"))
                        .unwrap_or_else(|| ": folder creation failed".to_owned())
                ),
            },
            _ => Error::RemoteRefused {
                operation: format!("{api}.{operation}"),
                path: remote_path.to_owned(),
                code: 1100,
                description,
            },
        },
        Error::Api {
            api,
            operation,
            code,
            description,
            ..
        } if is_per_path_refusal_code(code) => Error::RemoteRefused {
            operation: format!("{api}.{operation}"),
            path: remote_path.to_owned(),
            code,
            description,
        },
        other => naming_remote_path(other, remote_path),
    }
}

/// The first inner code DSM gave for a failure, from the numbers kept in its details.
fn inner_code(details: &[Value]) -> Option<i64> {
    details
        .iter()
        .find_map(|detail| detail.get("code").and_then(Value::as_i64))
}

/// See [`classify_path_refusal`].
fn is_per_path_refusal_code(code: i64) -> bool {
    matches!(
        code,
        105 | 400 | 407 | 414 | 418 | 1100 | 1101 | 1802 | 1804
    )
}

/// Attach the remote path a failed mutation was for, keeping the error's kind and DSM code.
fn naming_remote_path(error: Error, remote_path: &str) -> Error {
    match error {
        Error::Api {
            api,
            operation,
            code,
            description,
            details,
        } => Error::Api {
            api,
            operation,
            code,
            description: format!("{description} (path {remote_path:?})"),
            details,
        },
        Error::InvalidResponse { operation, message } => Error::InvalidResponse {
            operation,
            message: format!("{message} (path {remote_path:?})"),
        },
        Error::HttpStatus {
            operation,
            status,
            message,
        } => Error::HttpStatus {
            operation: format!("{operation} (path {remote_path:?})"),
            status,
            message,
        },
        Error::Http { operation, source } => Error::Http {
            operation: format!("{operation} (path {remote_path:?})"),
            source,
        },
        Error::HttpBody { operation, source } => Error::HttpBody {
            operation: format!("{operation} (path {remote_path:?})"),
            source,
        },
        other => other,
    }
}

/// Whether a failed digest is about that one file, rather than about the run.
///
/// Only a cause confined to the file may defer it: the file is gone (408), DSM rejected that
/// operation (400/401) or lost its task (599), a file-specific File Station error (1000 and up), its
/// task outran the deadline, or its answer was unusable. A transport failure, a session that could
/// not be renewed, a permission or authentication refusal, or a missing API is about every file:
/// deferring each one cost a timeout per file and turned one clear failure into a partial run that
/// named thousands of paths. Those fail the run, once, with their cause.
fn digest_failure_is_per_file(error: &Error) -> bool {
    match error {
        Error::Api { code, .. } => matches!(*code, 400 | 401 | 408 | 599 | 1000..),
        Error::HttpStatus { status, .. } => matches!(status.as_u16(), 404 | 410),
        Error::OperationTimedOut { .. }
        | Error::InvalidResponse { .. }
        | Error::InvalidContentHash
        | Error::ContentVerificationFailed(_) => true,
        _ => false,
    }
}

/// What [`ApiClient::recover_session`] decided about a refused request.
enum Recovery {
    /// A replacement session is in place; send the request again.
    Resend,
    /// Not a session failure this client can recover from; the original error stands.
    NotApplicable,
    /// The re-login itself failed, with this error.
    LoginFailed(Error),
}

/// What one file's failed digest means for the pass that asked for it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DigestFailure {
    /// The pass fails, as every digest failure always did.
    FailRun,
    /// The file is reported back and the pass continues.
    DeferFile,
}

/// A token bucket written as a pure state machine: every operation is handed the current
/// instant instead of reading the clock itself, so refill, burst and starvation are all
/// testable without a single sleep.
///
/// Tokens are stored scaled by [`NANOS_PER_SECOND`], which makes the arithmetic exact: one byte
/// costs `NANOS_PER_SECOND` scaled units and one elapsed nanosecond mints `bytes_per_second` of
/// them. Nothing is rounded away, so a slow trickle still accumulates into whole bytes.
#[derive(Debug)]
struct TokenBucket {
    bytes_per_second: u64,
    capacity_scaled: u128,
    available_scaled: u128,
    updated: Instant,
}

/// What the bucket permits a reader to do right now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RateGrant {
    /// Read at most this many bytes immediately.
    Ready(u64),
    /// Nothing is available yet; wait no longer than this and ask again.
    Wait(Duration),
}

impl TokenBucket {
    /// The bucket starts full and holds one second of traffic. That burst size is also what
    /// bounds every wait it can report: a caller is never queued for more than a full bucket,
    /// so `Wait` never exceeds one second no matter how large the read or how small the rate.
    fn new(bytes_per_second: NonZeroU64, now: Instant) -> Self {
        let capacity_scaled = u128::from(bytes_per_second.get()) * NANOS_PER_SECOND;
        Self {
            bytes_per_second: bytes_per_second.get(),
            capacity_scaled,
            available_scaled: capacity_scaled,
            updated: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.updated).as_nanos();
        if elapsed == 0 {
            return;
        }
        self.updated = now;
        let minted = elapsed.saturating_mul(u128::from(self.bytes_per_second));
        self.available_scaled = self
            .available_scaled
            .saturating_add(minted)
            .min(self.capacity_scaled);
    }

    /// Hand out as much of `requested` as the budget currently allows, or report how long the
    /// caller should wait before asking again. A grant is deducted immediately, so two workers
    /// sharing a bucket cannot both spend the same byte.
    fn take(&mut self, requested: u64, now: Instant) -> RateGrant {
        self.refill(now);
        // Never queue for more than one bucket's worth; that is what keeps waits short.
        let wanted = requested.min(self.bytes_per_second);
        let available = u64::try_from(self.available_scaled / NANOS_PER_SECOND).unwrap_or(u64::MAX);
        if wanted == 0 || available > 0 {
            let granted = available.min(wanted);
            self.available_scaled -= u128::from(granted) * NANOS_PER_SECOND;
            return RateGrant::Ready(granted);
        }
        let shortfall = u128::from(wanted) * NANOS_PER_SECOND - self.available_scaled;
        let nanos = shortfall.div_ceil(u128::from(self.bytes_per_second));
        RateGrant::Wait(Duration::from_nanos(
            u64::try_from(nanos).unwrap_or(u64::MAX),
        ))
    }
}

/// Upload pacing for one transfer: the byte budget shared with every other worker, plus the
/// token that lets a waiting reader give up.
#[derive(Clone)]
struct UploadThrottle {
    bucket: Arc<Mutex<TokenBucket>>,
    cancellation: CancellationToken,
}

impl UploadThrottle {
    /// Block until the shared budget allows at least one byte, then report how much of
    /// `requested` may be read now.
    ///
    /// The wait is served in [`RATE_LIMIT_POLL_INTERVAL`] slices rather than one long sleep, so
    /// a cancelled transfer is abandoned within that interval however slow the limit is. The
    /// bucket lock is deliberately released before each sleep; holding it would serialise every
    /// other worker behind this one.
    fn claim(&self, requested: usize) -> std::io::Result<usize> {
        loop {
            if self.cancellation.is_cancelled() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "upload cancelled",
                ));
            }
            let grant = {
                let mut bucket = self.bucket.lock().unwrap_or_else(PoisonError::into_inner);
                bucket.take(u64::try_from(requested).unwrap_or(u64::MAX), Instant::now())
            };
            match grant {
                RateGrant::Ready(allowance) => {
                    return Ok(usize::try_from(allowance).unwrap_or(requested));
                }
                RateGrant::Wait(remaining) => {
                    thread::sleep(remaining.min(RATE_LIMIT_POLL_INTERVAL));
                }
            }
        }
    }
}

fn upload_rate_bucket(bytes_per_second: Option<u64>) -> Option<Arc<Mutex<TokenBucket>>> {
    bytes_per_second
        .and_then(NonZeroU64::new)
        .map(|rate| Arc::new(Mutex::new(TokenBucket::new(rate, Instant::now()))))
}

fn upload_throttle(
    bucket: Option<&Arc<Mutex<TokenBucket>>>,
    cancellation: &CancellationToken,
) -> Option<UploadThrottle> {
    bucket.map(|bucket| UploadThrottle {
        bucket: Arc::clone(bucket),
        cancellation: cancellation.clone(),
    })
}

struct ProbeCleanup {
    completed: bool,
    leftover_remote_probe_path: Option<String>,
    error: Option<Error>,
}

impl ProbeCleanup {
    fn not_needed() -> Self {
        Self {
            completed: true,
            leftover_remote_probe_path: None,
            error: None,
        }
    }
}

struct ProbeLocalFile {
    entry: LocalEntry,
}

impl ProbeLocalFile {
    fn create(content_md5: ContentMd5) -> Result<Self> {
        for _ in 0..16 {
            let path = std::env::temp_dir().join(format!("{}.bin", write_probe_name()));
            let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(source) => return Err(Error::FileIo { path, source }),
            };
            if let Err(source) = file
                .write_all(WRITE_PROBE_PAYLOAD)
                .and_then(|()| file.sync_all())
            {
                drop(file);
                let _ = fs::remove_file(&path);
                return Err(Error::FileIo { path, source });
            }
            drop(file);

            let metadata = match fs::metadata(&path) {
                Ok(metadata) => metadata,
                Err(source) => {
                    let _ = fs::remove_file(&path);
                    return Err(Error::FileIo { path, source });
                }
            };
            let modified = match metadata.modified() {
                Ok(modified) => modified,
                Err(source) => {
                    let _ = fs::remove_file(&path);
                    return Err(Error::FileIo { path, source });
                }
            };
            let Some(mtime_ms) = modified
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|duration| i64::try_from(duration.as_millis()).ok())
            else {
                let _ = fs::remove_file(&path);
                return Err(Error::Message(format!(
                    "write-probe temporary file has an unsupported modification time: {path:?}"
                )));
            };
            return Ok(Self {
                entry: LocalEntry {
                    relative: WRITE_PROBE_FILE_NAME.to_owned(),
                    full_path: path,
                    kind: EntryKind::File,
                    size: metadata.len(),
                    mtime_ms,
                    identity: crate::local::file_identity(&metadata),
                    times: crate::local::change_times(&metadata),
                    content_md5: Some(content_md5),
                },
            });
        }
        Err(Error::Message(
            "could not allocate a unique local write-probe file".to_owned(),
        ))
    }
}

impl Drop for ProbeLocalFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.entry.full_path);
    }
}

fn initial_write_probe_report(
    root: &RemoteRoot,
    probe_path: String,
    uploaded_size: u64,
    uploaded_md5: ContentMd5,
    uploaded_mtime_seconds: i64,
    server_copy_supported: bool,
) -> WriteProbeReport {
    WriteProbeReport {
        target_path: root.as_str().to_owned(),
        probe_path,
        target_verified: false,
        directory_created: false,
        upload_attempted: false,
        upload_verified: false,
        uploaded_size,
        uploaded_md5,
        uploaded_mtime_seconds,
        reported_mtime_seconds: None,
        mtime_preserved: None,
        server_copy_supported,
        server_copy_attempted: false,
        server_copy_verified: false,
        cleanup_completed: false,
        leftover_remote_probe_path: None,
    }
}

fn write_probe_name() -> String {
    let nanos = UNIX_EPOCH
        .elapsed()
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let sequence = WRITE_PROBE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!(
        ".synology-drive-sync-probe-{}-{nanos}-{sequence}",
        std::process::id()
    )
}

fn write_probe_fingerprint() -> ContentMd5 {
    ContentMd5::from_content(WRITE_PROBE_PAYLOAD)
}

fn content_evidence_matches(expected: ContentMd5, actual: ContentMd5) -> bool {
    expected.full_match(&actual) == Some(true)
}

impl<R: Read> Read for ObservedReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.cancellation.is_cancelled() {
            self.cancelled.store(true, Ordering::Release);
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "upload cancelled",
            ));
        }
        // An unlimited upload takes exactly the path it always has: one full-buffer read.
        // A limited one is metered by shortening the read rather than by sleeping on bytes it
        // has already taken, which keeps the pacing smooth and every wait bounded.
        let count = match self.throttle.as_ref() {
            Some(throttle) => match throttle.claim(buffer.len()) {
                Ok(allowance) => self.inner.read(&mut buffer[..allowance])?,
                Err(error) => {
                    self.cancelled.store(true, Ordering::Release);
                    return Err(error);
                }
            },
            None => self.inner.read(buffer)?,
        };
        if count > 0
            && let Some(streamed) = &self.streamed
        {
            let mut streamed = streamed.lock().unwrap_or_else(PoisonError::into_inner);
            streamed.update(&buffer[..count]);
            // A file that grew is refused as soon as it passes its planned length, rather than
            // after streaming bytes the declared part length cannot carry.
            if let Some(guard) = &self.source_guard
                && streamed.bytes > guard.local.size
            {
                return Err(guard.refuse());
            }
        }
        if count == 0
            && !buffer.is_empty()
            && let Some(guard) = &self.source_guard
            && !guard.intact(self.streamed.as_deref())
        {
            return Err(guard.refuse());
        }
        if self
            .retired
            .as_ref()
            .is_some_and(|retired| retired.load(Ordering::Acquire))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "upload attempt already ended",
            ));
        }
        if count > 0
            && let Some(observer) = &self.observer
            && !observer(UploadTransferEvent::Advanced {
                bytes: count as u64,
            })
        {
            self.cancelled.store(true, Ordering::Release);
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "upload cancelled",
            ));
        }
        Ok(count)
    }
}

fn prioritize_observer_cancellation(cancelled: &AtomicBool, result: Result<()>) -> Result<()> {
    if cancelled.load(Ordering::Acquire) {
        Err(Error::Cancelled)
    } else {
        result
    }
}

fn verify_local_snapshot(local: &LocalEntry) -> Result<()> {
    let metadata = fs::symlink_metadata(&local.full_path).map_err(|source| Error::FileIo {
        path: local.full_path.clone(),
        source,
    })?;
    let modified = metadata.modified().map_err(|source| Error::FileIo {
        path: local.full_path.clone(),
        source,
    })?;
    let millis = modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok());
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() != local.size
        || millis != Some(local.mtime_ms)
    {
        return Err(Error::SourceChanged(local.full_path.clone()));
    }
    Ok(())
}

fn validate_delete_target(root: &RemoteRoot, remote_path: &str) -> Result<()> {
    let relative = root
        .relative(remote_path)
        .map_err(|_| Error::UnsafeRemotePath {
            path: remote_path.to_owned(),
            reason: "delete target must be a normalized strict child of the configured destination"
                .to_owned(),
        })?;
    if relative.is_empty() {
        return Err(Error::UnsafeRemotePath {
            path: remote_path.to_owned(),
            reason: "the configured destination itself cannot be deleted".to_owned(),
        });
    }
    Ok(())
}

fn validate_mutation_target(root: &RemoteRoot, remote_path: &str) -> Result<()> {
    validate_delete_target(root, remote_path)
}

fn validate_task_id(taskid: &str, operation: &str) -> Result<()> {
    if taskid.is_empty() || taskid.len() > 1024 || taskid.chars().any(char::is_control) {
        return Err(Error::InvalidResponse {
            operation: operation.to_owned(),
            message: "server returned an invalid task ID".to_owned(),
        });
    }
    Ok(())
}

fn sleep_cancellable(duration: Duration, cancellation: &CancellationToken) -> Result<()> {
    let deadline = Instant::now()
        .checked_add(duration)
        .ok_or_else(|| Error::Message("sleep duration is too large".to_owned()))?;
    while Instant::now() < deadline {
        cancellation.check()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(Duration::from_millis(25)));
    }
    cancellation.check()
}

fn absolute_prefixes(path: &str) -> Vec<String> {
    let mut output = Vec::new();
    let mut current = String::new();
    for component in path.trim_start_matches('/').split('/') {
        current.push('/');
        current.push_str(component);
        output.push(current.clone());
    }
    output
}

fn permission_probe_name() -> String {
    // CheckPermission never creates this name. Process and wall-clock entropy make an accidental
    // collision with an existing child vanishingly unlikely without adding an RNG dependency or
    // exposing credential material.
    let nanos = UNIX_EPOCH
        .elapsed()
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    format!(
        ".synology-drive-sync-write-check-{}-{nanos}",
        std::process::id()
    )
}

fn verify_open_file_snapshot(local: &LocalEntry, file: &File) -> Result<()> {
    let metadata = file.metadata().map_err(|source| Error::FileIo {
        path: local.full_path.clone(),
        source,
    })?;
    let modified = metadata.modified().map_err(|source| Error::FileIo {
        path: local.full_path.clone(),
        source,
    })?;
    let millis = modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok());
    if !metadata.is_file() || metadata.len() != local.size || millis != Some(local.mtime_ms) {
        return Err(Error::SourceChanged(local.full_path.clone()));
    }
    // The status-change time too, where the scan recorded one: an in-place rewrite that restored
    // size and mtime is still a different source than the one the plan read.
    if local.times.is_known() && crate::local::change_times(&metadata) != local.times {
        return Err(Error::SourceChanged(local.full_path.clone()));
    }
    Ok(())
}

fn json_string(value: &str) -> Result<String> {
    serde_json::to_string(value)
        .map_err(|error| Error::Message(format!("failed to JSON-encode API parameter: {error}")))
}

fn json_array<'a>(values: impl IntoIterator<Item = &'a str>) -> Result<String> {
    serde_json::to_string(&values.into_iter().collect::<Vec<_>>())
        .map_err(|error| Error::Message(format!("failed to JSON-encode API parameter: {error}")))
}

/// Encode values as the JSON array File Station's list-shaped parameters expect.
///
/// Exposed so a caller assembling a [`CapabilityProbeSpec`] encodes a `path` exactly the way
/// every other call site does, rather than hand-building a string that quotes differently.
pub fn json_array_of<'a>(values: impl IntoIterator<Item = &'a str>) -> Result<String> {
    json_array(values)
}

fn pair(key: impl Into<String>, value: impl Into<String>) -> (String, String) {
    (key.into(), value.into())
}

fn valid_cookie_value(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            matches!(
                byte,
                0x21 | 0x23..=0x2B | 0x2D..=0x3A | 0x3C..=0x5B | 0x5D..=0x7E
            )
        })
}

fn invalid_session_header(component: &str) -> Error {
    Error::InvalidResponse {
        operation: "SYNO.API.Auth.login".to_owned(),
        message: format!(
            "successful response contained {component} data that cannot be used safely for authenticated DSM requests"
        ),
    }
}

fn discovery_route_returned_response(error: &Error) -> bool {
    matches!(
        error,
        Error::HttpBody { .. }
            | Error::HttpStatus { .. }
            | Error::InvalidResponse { .. }
            | Error::Api { .. }
    )
}

/// Which failures are worth sending again.
///
/// DSM's session codes are deliberately **absent**, and this is the place to record why rather than
/// leave it to be rediscovered. **106** ("session timed out"), **107** ("session was interrupted by
/// a duplicate login") and **119** ("session is invalid") all tell the operator to rerun, and all
/// three are reachable mid-run: DSM's idle timeout can expire the SID during an overnight mirror of
/// a large tree, and an administrator signing into DSM with the same account produces 107. Retrying
/// them here would be pointless — the same dead session goes back out, three times, with backoff.
///
/// Recovery is re-authentication, not retry, and lives one layer up in
/// [`ApiClient::with_session_recovery`]: the session sits in a slot every worker clone shares, a
/// caller that can obtain the credentials again installs a [`Reauthenticator`], and a refused
/// request is sent once more under the replacement session. The credential is re-read by that
/// closure when it is needed rather than retained by this module. Long local phases also touch the
/// session ([`ApiClient::keep_session_alive_while`]) so the idle timer rarely fires at all.
/// The gap before the next check on a copy task: doubled each time, up to the ceiling.
fn next_copy_poll_interval(current: Duration) -> Duration {
    current.saturating_mul(2).min(COPY_MAX_POLL_INTERVAL)
}

/// `error`, a session refusal, with `reason` added to what it says. Kind, API and code are kept.
fn session_error_naming(error: &Error, reason: &str) -> Error {
    match error {
        Error::Api {
            api,
            operation,
            code,
            description,
            details,
        } => Error::Api {
            api: api.clone(),
            operation: operation.clone(),
            code: *code,
            description: format!("{description}; {reason}"),
            details: details.clone(),
        },
        other => Error::Message(format!("{other}; {reason}")),
    }
}

/// What the probe after an upload's last failed attempt found. See
/// [`ApiClient::last_attempt_failed_in_transport`].
enum LastAttempt {
    /// The upload's answer: it landed after all, or it failed with this error.
    Settled(Result<()>),
    /// DSM holds a file with this one's size and modification time but not its content: an
    /// in-place overwrite the lost link tore. Carries the transfer's own error.
    Torn(Error),
}

/// The failure for an upload that left a torn overwrite on the NAS, naming the path and the repair.
fn torn_overwrite_error(error: &Error, remote_file: &str) -> Error {
    Error::Message(format!(
        "{error}; the NAS copy of {remote_file:?} now has this file's size and modification time \
         but not its content, so a metadata comparison would call it unchanged; one more full \
         upload was tried and did not repair it; run once with --compare content to repair it"
    ))
}

/// Whether a failed login may be sent again: only when DSM cannot have seen it. See the login.
fn login_retryable(error: &Error) -> bool {
    match error {
        Error::Http { source, .. } => source.is_connect(),
        Error::HttpStatus { status, .. } => matches!(status.as_u16(), 502..=504),
        _ => false,
    }
}

/// Whether a failed attempt may be sent again.
///
/// Consulted only where resending is safe: requests sent with `allow_retry` (reads, and polls of a
/// task) and uploads, whose post-condition proves what landed. Delete, Rename, `CopyMove.start`, a
/// task stop and login are single-attempt whatever this says.
///
/// `is_request()` is a connection the peer closed or reset after it received the request and
/// before it answered: a keep-alive connection nginx closed as it was reused, a proxy reloading on
/// a certificate renewal, a reset after the last upload byte (ADV3-P-5). Each failed a whole run on
/// one blip, and an upload in that state skipped the "did it land?" probe as well.
fn retryable(error: &Error) -> bool {
    match error {
        Error::Http { source, .. } => {
            source.is_connect()
                || source.is_timeout()
                || source.is_body()
                || (source.is_request() && !source.is_builder() && !source.is_redirect())
        }
        // An attempt that hit the ceiling is not sent again: the next one would hit it the same
        // way, so one named failure replaces `retries + 1` identical ones (ADV3-P-4). A stall, or a
        // response that never came, is retried like any timeout.
        Error::HttpBody { source, .. } => upload_bound_hit(source) != Some(UploadBound::Ceiling),
        Error::HttpStatus { status, .. } => {
            matches!(status.as_u16(), 408 | 425 | 429 | 502 | 503 | 504)
        }
        Error::Api { code, .. } => matches!(*code, 109..=111 | 117..=118 | 402),
        _ => false,
    }
}

/// What one `getinfo` answer says occupies its path: 408 is nothing.
fn path_state_of(answer: Result<RemoteItem>) -> Result<RemotePathState> {
    let item = match answer {
        Ok(item) => item,
        Err(error) if error.api_code() == Some(408) => return Ok(RemotePathState::Absent),
        Err(error) => return Err(error),
    };
    if item.isdir {
        return Ok(RemotePathState::Directory);
    }
    let additional = item.additional.unwrap_or_default();
    let size = additional.size.ok_or_else(|| Error::InvalidResponse {
        operation: "SYNO.FileStation.List.getinfo".to_owned(),
        message: "file information contained no byte size".to_owned(),
    })?;
    Ok(RemotePathState::File {
        size,
        mtime_seconds: additional.time.as_ref().and_then(|time| time.mtime),
    })
}

fn copy_start_error(error: Error) -> Error {
    let deterministic_rejection =
        matches!(
            &error,
            Error::MissingApi(_) | Error::UnsupportedApiVersion { .. }
        ) || matches!(error.api_code(), Some(102 | 103 | 104 | 105 | 407 | 409));
    if deterministic_rejection {
        Error::ServerCopyNotStarted
    } else {
        error
    }
}

/// Whether a failed `CopyMove.status` is DSM reporting that the task itself failed, rather than the
/// poll failing. See [`ApiClient::copy_file_verified`].
fn copy_status_reports_failed_task(error: &Error) -> bool {
    matches!(error.api_code(), Some(1000..=1007 | 414 | 415 | 416 | 418))
}

fn control_request_timeout(upload_timeout: Duration) -> Duration {
    upload_timeout.min(MAX_CONTROL_REQUEST_TIMEOUT)
}

/// The backoff for one retry attempt.
///
/// Extracted from the pause itself so instrumentation can report the wait that is about to happen
/// without duplicating the schedule.
fn retry_backoff(attempt: u32) -> Duration {
    let multiplier = 1_u64 << attempt.min(4);
    Duration::from_millis(250 * multiplier)
}

fn retry_pause_cancellable(attempt: u32, cancellation: &CancellationToken) -> Result<()> {
    sleep_cancellable(retry_backoff(attempt), cancellation)
}

fn looks_like_html(body: &[u8]) -> bool {
    let prefix = String::from_utf8_lossy(&body[..body.len().min(256)]).to_ascii_lowercase();
    prefix.contains("<!doctype html") || prefix.contains("<html")
}

fn response_snippet(body: &[u8]) -> String {
    String::from_utf8_lossy(&body[..body.len().min(512)])
        .trim()
        .chars()
        .flat_map(char::escape_default)
        .collect()
}

/// Redirects are refused so credentials cannot cross an origin.
pub const REDIRECT_REFUSED_HINT: &str = "redirects are disabled to prevent credentials crossing origins; expose /webapi/* directly at the configured HTTPS URL";
/// The proxy rejected the body before File Station saw it.
pub const BODY_TOO_LARGE_HINT: &str =
    "request body is larger than the reverse proxy permits; raise its upload/body-size limit";
/// The proxy answered, but could not reach DSM behind it.
pub const BAD_GATEWAY_HINT: &str = "reverse proxy could not reach the File Station backend";
/// The proxy gave up before DSM answered.
pub const GATEWAY_TIMEOUT_HINT: &str =
    "reverse proxy timed out; raise its send/read timeout for large uploads";

/// The fixed advice for a status a proxy answers with, when there is one.
///
/// Constants only: they carry nothing from the response, so they are safe to show for every API,
/// authenticated or not (ADV3-P-8). Only a response's own body is withheld.
fn static_status_hint(status: StatusCode) -> Option<&'static str> {
    match status.as_u16() {
        301 | 302 | 303 | 307 | 308 => Some(REDIRECT_REFUSED_HINT),
        413 => Some(BODY_TOO_LARGE_HINT),
        502 => Some(BAD_GATEWAY_HINT),
        504 => Some(GATEWAY_TIMEOUT_HINT),
        _ => None,
    }
}

fn http_status_hint(status: StatusCode, body: &[u8]) -> String {
    match static_status_hint(status) {
        Some(hint) => hint.to_owned(),
        None => {
            let snippet = response_snippet(body);
            if snippet.is_empty() {
                "empty response body".to_owned()
            } else {
                snippet
            }
        }
    }
}

fn api_error_description(api: &str, code: i64) -> Option<&'static str> {
    if api == "SYNO.API.Auth" {
        return match code {
            400 => Some("account does not exist or password is incorrect"),
            401 => Some("account is disabled"),
            402 => Some("account is not permitted to sign in"),
            403 => Some("two-factor OTP is required"),
            404 => Some("two-factor OTP is invalid or expired"),
            406 => Some("two-factor OTP is enforced"),
            407 => Some("source IP is blocked"),
            408 | 409 => Some("password has expired"),
            410 => Some("password must be changed"),
            _ => None,
        };
    }
    match code {
        100 => Some("unknown error"),
        101 => Some("missing API, method, or version parameter"),
        102 => Some("requested API does not exist"),
        103 => Some("requested method does not exist"),
        104 => Some("requested API version is unsupported"),
        105 => Some("session does not have permission"),
        106 => Some("session timed out; rerun to authenticate again"),
        107 => Some("session was interrupted by a duplicate login"),
        119 => Some("session is invalid; rerun to authenticate again"),
        150 => Some("request source IP differs from login IP; fix reverse-proxy routing"),
        400 => Some("invalid file-operation parameter"),
        402 => Some("file subsystem is busy"),
        407 => Some("operation is not permitted"),
        408 => Some("remote file or directory does not exist"),
        411 => Some("remote filesystem is read-only"),
        414 => Some("remote item already exists"),
        415 => Some("disk quota exceeded"),
        416 => Some("no space left on the device"),
        417 => Some("remote input/output error"),
        418 => Some("illegal remote name or path"),
        421 => Some("remote resource is busy"),
        900 => Some("delete failed"),
        // DSM's own words for a lost background task (an MD5 or CopyMove task that ended, or a
        // task id that did not survive a DSM restart or a re-login).
        599 => Some("no such background task"),
        1000 => Some("server-side copy failed"),
        1001 => Some("server-side move failed"),
        1002 => Some("server-side copy failed at the destination"),
        1003 => Some("server-side copy destination already exists"),
        1004 => {
            Some("server-side copy cannot replace a file with a folder or a folder with a file")
        }
        1006 => Some("a name with special characters cannot be copied to a FAT32 volume"),
        1007 => Some("a file over 4 GB cannot be copied to a FAT32 volume"),
        1100 => Some("folder creation failed"),
        1101 => Some("parent folder item-count limit exceeded"),
        1800 => Some("upload Content-Length is missing or mismatched"),
        1801 => Some("upload receive timeout"),
        1802 => Some("upload file part has no filename"),
        1803 => Some("upload was cancelled"),
        1804 => Some("file is too large for the destination filesystem"),
        1805 => Some("upload overwrite/skip policy is missing"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;
    use std::thread::JoinHandle;
    use std::time::SystemTime;

    use super::*;
    use crate::observability::MAX_DESCRIBED_COOKIES;

    /// How long a scripted server waits for the client before giving up. A backstop only: a healthy
    /// test is answered in milliseconds, but a starved runner can take seconds just to schedule the
    /// client, and a server that left first turned its request into a connection refusal.
    const SCRIPTED_SERVER_TIMEOUT: Duration = Duration::from_secs(60);

    /// Reporting that DSM rotated the session must never report *what it rotated it to*.
    ///
    /// A `Set-Cookie` value is a live session identifier, so this pins the split: names before the
    /// first `=` are kept, and everything from that `=` onwards is dropped with the attributes.
    #[test]
    fn set_cookie_reporting_keeps_names_and_drops_every_value() {
        let secret = "9c7f1d2e5b8a4f60ab3d";
        let mut headers = HeaderMap::new();
        headers.append(
            SET_COOKIE,
            HeaderValue::from_str(&format!(
                "id={secret}; Path=/; HttpOnly; SameSite=Strict; Max-Age=3600"
            ))
            .unwrap(),
        );
        headers.append(
            SET_COOKIE,
            HeaderValue::from_str("stay_login=1; Path=/webapi").unwrap(),
        );

        let (count, names) = set_cookie_names(&headers);
        assert_eq!(count, 2);
        assert_eq!(names.as_str(), "id,stay_login");
        // The decisive assertion: neither the value nor any attribute survives.
        for leaked in [secret, "Path", "HttpOnly", "SameSite", "Max-Age", "="] {
            assert!(
                !names.as_str().contains(leaked),
                "cookie reporting leaked {leaked:?}: {names}"
            );
        }

        // A response that sets nothing reports nothing.
        let (count, names) = set_cookie_names(&HeaderMap::new());
        assert_eq!(count, 0);
        assert!(names.is_empty());

        // A malformed header still cannot smuggle a value through.
        let mut headers = HeaderMap::new();
        headers.append(
            SET_COOKIE,
            HeaderValue::from_str("  spaced_name  =  value=with=equals  ").unwrap(),
        );
        let (count, names) = set_cookie_names(&headers);
        assert_eq!(count, 1);
        assert_eq!(names.as_str(), "spaced_name");
    }

    /// The described-cookie record must carry every attribute and none of the value.
    #[test]
    fn a_described_cookie_carries_its_attributes_and_never_its_value() {
        let secret = "hgU9_TnMzBqXwLpR7vKd2eFsA4Yj6Nc1QoZi8Wm3Xb5";
        let mut headers = HeaderMap::new();
        headers.append(
            SET_COOKIE,
            HeaderValue::from_str(&format!(
                "id={secret}; Path=/; HttpOnly; Secure; SameSite=Lax; Domain=nas.example.test"
            ))
            .unwrap(),
        );

        let facts = cookie_facts(&headers);
        let described = facts.described().collect::<Vec<_>>();
        assert_eq!(described.len(), 1);
        let cookie = described[0];
        assert_eq!(cookie.name.as_str(), "id");
        assert!(cookie.secure);
        assert!(cookie.http_only);
        assert_eq!(cookie.same_site, CookieSameSite::Lax);
        assert!(cookie.path_present);
        assert!(cookie.domain_present);
        assert!(!cookie.expires_present);
        assert!(!cookie.max_age_present);
        // No expiry attribute at all: a session cookie, not a stored one.
        assert_eq!(cookie.persistence, CookiePersistence::Session);
        assert_eq!(usize::from(cookie.value_length), secret.len());

        // The decisive assertion: nothing derived from the value is recoverable from the record,
        // including through its own `Debug`, which the error paths could otherwise print.
        let rendered = format!("{cookie:?}");
        assert!(
            !rendered.contains(secret),
            "described cookie leaked its value: {rendered}"
        );
        for fragment in [&secret[..8], "nas.example.test"] {
            assert!(
                !rendered.contains(fragment),
                "described cookie leaked {fragment:?}: {rendered}"
            );
        }

        // The same value hashes the same way within a process, and a different value does not.
        assert_eq!(cookie_fingerprint(secret), cookie_fingerprint(secret));
        assert_ne!(
            cookie_fingerprint(secret),
            cookie_fingerprint("a-different-value")
        );
    }

    #[test]
    fn expiry_attributes_separate_session_persistent_and_cleared_cookies() {
        let described = |header: &str| {
            let mut headers = HeaderMap::new();
            headers.append(SET_COOKIE, HeaderValue::from_str(header).unwrap());
            cookie_facts(&headers)
                .described()
                .next()
                .expect("one described cookie")
        };

        assert_eq!(
            described("id=abc; Path=/").persistence,
            CookiePersistence::Session
        );
        assert_eq!(
            described("stay_login=1; Max-Age=604800").persistence,
            CookiePersistence::Persistent
        );
        assert_eq!(
            described("stay_login=1; Expires=Wed, 09 Jun 2027 10:18:14 GMT").persistence,
            CookiePersistence::Persistent
        );
        // DSM clears a session on logout with either shape, and both are a deletion rather
        // than a rotation.
        assert_eq!(
            described("id=; Max-Age=0; Path=/").persistence,
            CookiePersistence::Deletion
        );
        assert_eq!(
            described("id=; Expires=Thu, 01 Jan 1970 00:00:00 GMT").persistence,
            CookiePersistence::Deletion
        );
        // Attribute names are case-insensitive, and SameSite is a closed set.
        let mixed = described("id=abc; secure; HTTPONLY; samesite=STRICT");
        assert!(mixed.secure);
        assert!(mixed.http_only);
        assert_eq!(mixed.same_site, CookieSameSite::Strict);
        assert_eq!(
            described("id=abc; SameSite=Weird").same_site,
            CookieSameSite::Unrecognized
        );

        // A header with no `name=` at all is counted rather than described, so the record never
        // claims a response set fewer cookies than it did.
        let mut headers = HeaderMap::new();
        headers.append(SET_COOKIE, HeaderValue::from_str("not-a-cookie").unwrap());
        let facts = cookie_facts(&headers);
        assert_eq!(facts.described().count(), 0);
        assert_eq!(facts.undescribed(), 1);
    }

    #[test]
    fn response_headers_fingerprint_the_machinery_in_front_of_dsm() {
        let mut headers = HeaderMap::new();
        headers.insert("via", HeaderValue::from_static("1.1 relay.example.test"));
        headers.insert("server", HeaderValue::from_static("nginx/1.24.0"));
        headers.insert("x-powered-by", HeaderValue::from_static("PHP/8.2.1"));
        headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.7"));
        headers.insert("x-real-ip", HeaderValue::from_static("203.0.113.7"));
        headers.insert("cf-ray", HeaderValue::from_static("8b0e0000abcd-CDG"));
        headers.append(
            SET_COOKIE,
            HeaderValue::from_static("id=session-value; Path=/"),
        );
        headers.append(
            SET_COOKIE,
            HeaderValue::from_static("AWSALB=affinity-value; Path=/"),
        );

        let facts = intermediary_facts(&headers);
        // Sanitized, so the space in the Via chain is substituted rather than dropped.
        assert_eq!(facts.via.as_str(), "1.1_relay.example.test");
        assert_eq!(facts.server.as_str(), "nginx/1.24.0");
        assert_eq!(facts.powered_by.as_str(), "PHP/8.2.1");
        assert!(facts.forwarded_for_reflected);
        assert!(facts.real_ip_reflected);
        assert_eq!(facts.cdn_marker, CdnMarker::Cloudflare);
        // `id` is DSM's own; the load balancer's affinity cookie is not.
        assert_eq!(facts.foreign_cookie_count, 1);

        // Nothing announced means nothing is claimed.
        let bare = intermediary_facts(&HeaderMap::new());
        assert!(bare.is_empty());
        assert_eq!(bare.cdn_marker, CdnMarker::None);

        assert!(is_dsm_cookie_name("id"));
        assert!(is_dsm_cookie_name("STAY_LOGIN"));
        assert!(!is_dsm_cookie_name("AWSALB"));
    }

    /// Only the described capacity is described; the rest is counted, never dropped in silence.
    #[test]
    fn cookies_beyond_the_record_capacity_are_counted_rather_than_lost() {
        let mut headers = HeaderMap::new();
        for index in 0..(MAX_DESCRIBED_COOKIES + 2) {
            headers.append(
                SET_COOKIE,
                HeaderValue::from_str(&format!("cookie{index}=value{index}; Path=/")).unwrap(),
            );
        }
        let facts = cookie_facts(&headers);
        assert_eq!(facts.described().count(), MAX_DESCRIBED_COOKIES);
        assert_eq!(usize::from(facts.undescribed()), 2);
    }

    #[derive(Debug)]
    struct CapturedRequest {
        request_line: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    fn scripted_server(responses: Vec<String>) -> (String, JoinHandle<Vec<CapturedRequest>>) {
        scripted_server_with_status(
            responses
                .into_iter()
                .map(|body| (StatusCode::OK, body))
                .collect(),
        )
    }

    fn scripted_server_with_status(
        responses: Vec<(StatusCode, String)>,
    ) -> (String, JoinHandle<Vec<CapturedRequest>>) {
        scripted_server_with_status_hook(responses, |_| {})
    }

    /// Run `before_response(index)` on the server thread immediately *before* response `index` is
    /// written.
    ///
    /// The hook must not run after the write. Tests use it to trip a cancellation token, and the
    /// client checks that token as soon as it has parsed the response -- so a hook that fired
    /// after the write would race the client and only usually win. Writing the response after the
    /// hook gives the side effect a happens-before edge to everything the client does with that
    /// response, which is also the honest scenario: the operator cancelled while the response was
    /// still in flight.
    fn scripted_server_with_status_hook<F>(
        responses: Vec<(StatusCode, String)>,
        mut before_response: F,
    ) -> (String, JoinHandle<Vec<CapturedRequest>>)
    where
        F: FnMut(usize) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for (index, (status, response_body)) in responses.into_iter().enumerate() {
                let mut stream = accept_scripted_connection(&listener, index);
                requests.push(read_scripted_request(&mut stream, index));
                before_response(index);
                write_scripted_response(&mut stream, status, &response_body);
            }
            requests
        });
        (format!("http://{address}/prefix/"), handle)
    }

    fn scripted_download_server_with_hook<F>(
        responses: Vec<(StatusCode, &'static str, Vec<u8>)>,
        mut before_response: F,
    ) -> (String, JoinHandle<Vec<CapturedRequest>>)
    where
        F: FnMut(usize) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for (index, (status, content_type, body)) in responses.into_iter().enumerate() {
                let mut stream = accept_scripted_connection(&listener, index);
                requests.push(read_scripted_request(&mut stream, index));
                before_response(index);
                write_scripted_bytes_response(&mut stream, status, content_type, &body);
            }
            requests
        });
        (format!("http://{address}/prefix/"), handle)
    }

    fn scripted_slow_download_server(
        body: Vec<u8>,
        initial_delay: Duration,
        inter_byte_delay: Duration,
    ) -> (String, JoinHandle<Vec<CapturedRequest>>) {
        scripted_slow_download_server_with_hook(body, initial_delay, inter_byte_delay, || {})
    }

    fn scripted_slow_download_server_with_hook<F>(
        body: Vec<u8>,
        initial_delay: Duration,
        inter_byte_delay: Duration,
        before_body: F,
    ) -> (String, JoinHandle<Vec<CapturedRequest>>)
    where
        F: FnOnce() + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let Some(mut stream) = accept_scripted_connection_if_any(&listener) else {
                return Vec::new();
            };
            stream.set_nodelay(true).unwrap();
            stream
                .set_write_timeout(Some(SCRIPTED_SERVER_TIMEOUT))
                .unwrap();
            let Some(request) = read_scripted_request_if_sent(&mut stream) else {
                return Vec::new();
            };
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.flush().unwrap();
            before_body();
            thread::sleep(initial_delay);
            for byte in body {
                if stream.write_all(&[byte]).is_err() || stream.flush().is_err() {
                    break;
                }
                thread::sleep(inter_byte_delay);
            }
            vec![request]
        });
        (format!("http://{address}/prefix/"), handle)
    }

    fn scripted_delayed_download_headers_server(
        delay: Duration,
    ) -> (String, JoinHandle<Vec<CapturedRequest>>) {
        scripted_delayed_download_headers_server_with_hook(delay, || {})
    }

    fn scripted_delayed_download_headers_server_with_hook<F>(
        delay: Duration,
        before_headers: F,
    ) -> (String, JoinHandle<Vec<CapturedRequest>>)
    where
        F: FnOnce() + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let Some(mut stream) = accept_scripted_connection_if_any(&listener) else {
                return Vec::new();
            };
            stream
                .set_write_timeout(Some(SCRIPTED_SERVER_TIMEOUT))
                .unwrap();
            let Some(request) = read_scripted_request_if_sent(&mut stream) else {
                return Vec::new();
            };
            before_headers();
            thread::sleep(delay);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.flush();
            vec![request]
        });
        (format!("http://{address}/prefix/"), handle)
    }

    fn fingerprint_test_client_with_timeouts(
        base_url: &str,
        retries: u32,
        idle_timeout: Duration,
        operation_timeout: Duration,
    ) -> ApiClient {
        let http = crate::blocking_client_builder()
            .expect("ring provider installs")
            .timeout(idle_timeout.min(operation_timeout))
            .redirect(Policy::none())
            .build()
            .unwrap();
        let download_http = crate::async_client_builder()
            .expect("ring provider installs")
            .connect_timeout(idle_timeout.min(operation_timeout))
            .read_timeout(idle_timeout.min(operation_timeout))
            .redirect(Policy::none())
            .build()
            .unwrap();
        ApiClient {
            http,
            download_http,
            upload_http: crate::async_client_builder()
                .expect("ring provider installs")
                .redirect(Policy::none())
                .build()
                .unwrap(),
            base: normalize_base_url(base_url, true).unwrap(),
            apis: HashMap::from([(
                "SYNO.FileStation.Download".to_owned(),
                ApiSpec {
                    path: "entry.cgi".to_owned(),
                    min_version: 1,
                    max_version: 2,
                    _request_format: None,
                },
            )]),
            session: Arc::new(RwLock::new(Some(Session {
                sid: Zeroizing::new("download-test-session".to_owned()),
                syno_token: Some(Zeroizing::new("download-test-token".to_owned())),
            }))),
            reauthenticator: None,
            reauthentication: Arc::new(Mutex::new(ReauthenticationLedger::new(Instant::now()))),
            retries,
            control_timeout: idle_timeout,
            control_deadline: None,
            upload_timeout: operation_timeout,
            operation_timeout,
            upload_rate_limit: None,
            cancellation: CancellationToken::default(),
            observer: None,
            remote_mtime_unhonoured: Arc::new(AtomicUsize::new(0)),
            md5_tasks: Arc::new(TaskGate::new(REMOTE_MD5_CONCURRENCY)),
            counters: Arc::new(ClientCounters::default()),
            forward_proxy: None,
            floor: Arc::new(RequestFloor::new()),
        }
    }

    fn fingerprint_test_client(base_url: &str, retries: u32) -> ApiClient {
        fingerprint_test_client_with_timeouts(
            base_url,
            retries,
            Duration::from_secs(1),
            Duration::from_secs(2),
        )
    }

    fn scripted_server_monitoring_extra_requests(
        response: String,
    ) -> (
        String,
        std::sync::mpsc::Sender<()>,
        JoinHandle<Vec<CapturedRequest>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let (done_send, done_receive) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            let mut stream = accept_scripted_connection(&listener, 0);
            requests.push(read_scripted_request(&mut stream, 0));
            write_scripted_response(&mut stream, StatusCode::OK, &response);

            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let index = requests.len();
                        requests.push(read_scripted_request(&mut stream, index));
                        write_scripted_response(
                            &mut stream,
                            StatusCode::INTERNAL_SERVER_ERROR,
                            r#"{"success":false,"error":{"code":500}}"#,
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        match done_receive.recv_timeout(Duration::from_millis(1)) {
                            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        }
                    }
                    Err(error) => panic!("scripted server failed while monitoring: {error}"),
                }
            }
            requests
        });
        (format!("http://{address}/prefix/"), done_send, handle)
    }

    /// The one connection a single-response server expects, or `None` once
    /// [`SCRIPTED_SERVER_TIMEOUT`] passes without one.
    ///
    /// A client whose whole deadline is shorter than the time it takes to get scheduled (a starved
    /// runner) gives up before it connects. A blocking `accept` then waited forever and hung the
    /// test binary; an answer of "nobody came" lets the test decide.
    fn accept_scripted_connection_if_any(listener: &TcpListener) -> Option<TcpStream> {
        let deadline = Instant::now() + SCRIPTED_SERVER_TIMEOUT;
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    return Some(stream);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("failed to accept the scripted request: {error}"),
            }
        }
    }

    fn accept_scripted_connection(listener: &TcpListener, index: usize) -> TcpStream {
        let deadline = Instant::now() + SCRIPTED_SERVER_TIMEOUT;
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    return stream;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for scripted request {index}"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("failed to accept scripted request {index}: {error}"),
            }
        }
    }

    fn read_scripted_request(stream: &mut TcpStream, index: usize) -> CapturedRequest {
        read_scripted_request_inner(stream, index, false)
            .unwrap_or_else(|| panic!("connection closed before request {index} headers"))
    }

    /// [`read_scripted_request`] for a client that may give the request up before sending any of
    /// it, as one whose whole deadline passes while it is starved of CPU does: `None` then, instead
    /// of a panic that fails the test for the property it pins.
    fn read_scripted_request_if_sent(stream: &mut TcpStream) -> Option<CapturedRequest> {
        read_scripted_request_inner(stream, 0, true)
    }

    fn read_scripted_request_inner(
        stream: &mut TcpStream,
        index: usize,
        may_be_abandoned: bool,
    ) -> Option<CapturedRequest> {
        let deadline = Instant::now() + SCRIPTED_SERVER_TIMEOUT;
        let mut received = Vec::new();
        let header_end = loop {
            let mut buffer = [0_u8; 4096];
            let count = if may_be_abandoned && received.is_empty() {
                stream
                    .set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))
                    .unwrap();
                // A reset before the first byte is the client giving up, as a close is.
                stream.read(&mut buffer).unwrap_or(0)
            } else {
                read_scripted_bytes(stream, &mut buffer, deadline, index, "headers")
            };
            if count == 0 && may_be_abandoned && received.is_empty() {
                return None;
            }
            assert!(
                count > 0,
                "connection closed before request {index} headers"
            );
            received.extend_from_slice(&buffer[..count]);
            if let Some(position) = find_bytes(&received, b"\r\n\r\n") {
                break position + 4;
            }
        };
        let header_text = String::from_utf8(received[..header_end].to_vec()).unwrap();
        let mut lines = header_text.split("\r\n");
        let request_line = lines.next().unwrap().to_owned();
        let headers: Vec<_> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
            .collect();
        let content_length = headers
            .iter()
            .find(|(name, _)| name == "content-length")
            .and_then(|(_, value)| value.parse::<usize>().ok())
            .unwrap_or(0);
        while received.len() - header_end < content_length {
            let mut buffer = [0_u8; 8192];
            let count = read_scripted_bytes(stream, &mut buffer, deadline, index, "body");
            assert!(count > 0, "connection closed before request {index} body");
            received.extend_from_slice(&buffer[..count]);
        }
        Some(CapturedRequest {
            request_line,
            headers,
            body: received[header_end..header_end + content_length].to_vec(),
        })
    }

    fn read_scripted_bytes(
        stream: &mut TcpStream,
        buffer: &mut [u8],
        deadline: Instant,
        index: usize,
        part: &str,
    ) -> usize {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out reading scripted request {index} {part}"
        );
        stream.set_read_timeout(Some(remaining)).unwrap();
        stream.read(buffer).unwrap_or_else(|error| {
            panic!("failed reading scripted request {index} {part}: {error}")
        })
    }

    fn write_scripted_response(stream: &mut TcpStream, status: StatusCode, response_body: &str) {
        if let Some(encoded) = response_body.strip_prefix("sdsync-test-binary:") {
            let mut body = Vec::with_capacity(encoded.len() / 2);
            for pair in encoded.as_bytes().as_chunks::<2>().0 {
                let high = char::from(pair[0])
                    .to_digit(16)
                    .expect("scripted binary high nibble") as u8;
                let low = char::from(pair[1])
                    .to_digit(16)
                    .expect("scripted binary low nibble") as u8;
                body.push((high << 4) | low);
            }
            assert_eq!(body.len() * 2, encoded.len(), "scripted binary hex length");
            write_scripted_bytes_response(stream, status, "application/octet-stream", &body);
            return;
        }
        stream
            .set_write_timeout(Some(SCRIPTED_SERVER_TIMEOUT))
            .unwrap();
        write!(
            stream,
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            status.as_u16(),
            status.canonical_reason().unwrap_or("Unknown"),
            response_body.len(),
            response_body
        )
        .unwrap();
        stream.flush().unwrap();
    }

    fn scripted_binary_response(body: &[u8]) -> String {
        let mut encoded = String::from("sdsync-test-binary:");
        for byte in body {
            use std::fmt::Write as _;
            write!(&mut encoded, "{byte:02x}").unwrap();
        }
        encoded
    }

    fn write_scripted_bytes_response(
        stream: &mut TcpStream,
        status: StatusCode,
        content_type: &str,
        body: &[u8],
    ) {
        stream
            .set_write_timeout(Some(SCRIPTED_SERVER_TIMEOUT))
            .unwrap();
        write!(
            stream,
            "HTTP/1.1 {} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            status.as_u16(),
            status.canonical_reason().unwrap_or("Unknown"),
            body.len(),
        )
        .unwrap();
        stream.write_all(body).unwrap();
        stream.flush().unwrap();
    }

    fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    fn decode_scripted_error(status: StatusCode, body: String, api: &str, method: &str) -> Error {
        let (base, server) = scripted_server_with_status(vec![(status, body)]);
        let url = Url::parse(&base).unwrap().join("webapi/entry.cgi").unwrap();
        let response = crate::blocking_client_builder()
            .expect("ring provider installs")
            .build()
            .expect("client builds")
            .post(url)
            .send()
            .unwrap();
        let error =
            decode_response_observed::<Value>(response, api, method, &mut ResponseFacts::default())
                .unwrap_err();
        assert_eq!(server.join().unwrap().len(), 1);
        error
    }

    fn rendered_error(error: &Error) -> String {
        format!("{error}\n{error:?}")
    }

    fn required_discovery() -> String {
        serde_json::json!({
            "success": true,
            "data": {
                "SYNO.API.Auth": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7},
                "SYNO.FileStation.List": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CreateFolder": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.Upload": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CheckPermission": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 3}
            }
        })
        .to_string()
    }

    fn browser_discovery() -> String {
        serde_json::json!({
            "success": true,
            "data": {
                "SYNO.API.Auth": {
                    "path": "auth-route.cgi",
                    "minVersion": 3,
                    "maxVersion": 7
                },
                "SYNO.FileStation.List": {
                    "path": "list-route.cgi",
                    "minVersion": 1,
                    "maxVersion": 2
                }
            }
        })
        .to_string()
    }

    fn write_probe_discovery(server_copy: bool) -> String {
        let mut discovery = serde_json::json!({
            "success": true,
            "data": {
                "SYNO.API.Auth": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7},
                "SYNO.FileStation.List": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CreateFolder": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.Upload": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.Delete": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.MD5": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.Download": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CheckPermission": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 3}
            }
        });
        if server_copy {
            discovery["data"]["SYNO.FileStation.CopyMove"] = serde_json::json!({
                "path": "entry.cgi",
                "minVersion": 1,
                "maxVersion": 3
            });
        }
        discovery.to_string()
    }

    fn getinfo_directory(path: &str) -> String {
        let name = path.rsplit('/').next().unwrap();
        serde_json::json!({
            "success": true,
            "data": {"files": [{
                "path": path,
                "name": name,
                "isdir": true,
                "additional": {}
            }]}
        })
        .to_string()
    }

    /// One `getinfo` answer for several directories, which is how the client now asks for the
    /// ancestors of a path: one request naming every one of them.
    fn getinfo_directories(paths: &[&str]) -> String {
        let files: Vec<serde_json::Value> = paths
            .iter()
            .map(|path| {
                serde_json::json!({
                    "path": path,
                    "name": path.rsplit('/').next().unwrap(),
                    "isdir": true,
                    "additional": {}
                })
            })
            .collect();
        serde_json::json!({"success": true, "data": {"files": files}}).to_string()
    }

    /// The per-entry answer File Station gives for a path that is not there: the envelope
    /// succeeds and the entry carries `code: 408`.
    fn getinfo_absent(path: &str) -> String {
        serde_json::json!({
            "success": true,
            "data": {"files": [{"code": 408, "path": path}]}
        })
        .to_string()
    }

    /// One `getinfo` answer made of several single-path answers, in the order given.
    fn getinfo_combined(answers: &[String]) -> String {
        let files: Vec<serde_json::Value> = answers
            .iter()
            .flat_map(|answer| {
                let parsed: serde_json::Value = serde_json::from_str(answer).unwrap();
                parsed["data"]["files"].as_array().unwrap().clone()
            })
            .collect();
        serde_json::json!({"success": true, "data": {"files": files}}).to_string()
    }

    fn getinfo_file(path: &str, size: u64, mtime_seconds: Option<i64>) -> String {
        let name = path.rsplit('/').next().unwrap();
        let additional = match mtime_seconds {
            Some(mtime) => serde_json::json!({"size": size, "time": {"mtime": mtime}}),
            None => serde_json::json!({"size": size}),
        };
        serde_json::json!({
            "success": true,
            "data": {"files": [{
                "path": path,
                "name": name,
                "isdir": false,
                "additional": additional
            }]}
        })
        .to_string()
    }

    fn connect_test_client(base_url: String) -> ApiClient {
        ApiClient::connect(&ClientOptions {
            base_url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        })
        .unwrap()
    }

    fn login_response() -> String {
        r#"{"success":true,"data":{"sid":"test-session","synotoken":"test-token"}}"#.to_owned()
    }

    /// The two responses one server-side MD5 costs: a task id, then a finished digest.
    ///
    /// Post-upload verification asks File Station for the destination's own MD5 rather than
    /// downloading it back, so an uploading fixture scripts these where it used to script a body.
    fn md5_of(payload: &[u8]) -> [String; 2] {
        [
            task_start_response("md5-task"),
            serde_json::json!({
                "success": true,
                "data": {"finished": true, "md5": ContentMd5::from_content(payload).to_string()}
            })
            .to_string(),
        ]
    }

    #[test]
    fn bounded_browser_deadline_is_shared_by_discovery_fallback_and_totp_login() {
        let responses = vec![
            (StatusCode::BAD_GATEWAY, "backend unavailable".to_owned()),
            (StatusCode::OK, browser_discovery()),
            (
                StatusCode::OK,
                r#"{"success":false,"error":{"code":403}}"#.to_owned(),
            ),
        ];
        let (url, server) = scripted_server_with_status(responses);
        let mut client = ApiClient::connect_for_browsing_bounded(
            &ClientOptions {
                base_url: url,
                allow_http: true,
                accept_invalid_certs: false,
                ca_certificate: None,
                connect_timeout: Duration::from_secs(2),
                request_timeout: Duration::from_secs(2),
                retries: 0,
            },
            Duration::from_secs(5),
        )
        .unwrap();
        let shared_deadline = client
            .control_deadline
            .expect("bounded browsing client must retain its absolute deadline");
        let first = client.login("alice", "password", None).unwrap_err();
        assert_eq!(first.api_code(), Some(403));
        assert_eq!(client.control_deadline, Some(shared_deadline));

        // Deterministically model discovery and the first login consuming the
        // shared budget. The TOTP attempt must consult that same absolute
        // deadline instead of receiving a fresh per-request timeout.
        let expired_deadline = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("monotonic clock must support a one-second lookback");
        client.control_deadline = Some(expired_deadline);
        let second = client
            .login("alice", "password", Some("123456"))
            .unwrap_err();
        assert!(
            rendered_error(&second).contains("exceeded its total deadline"),
            "unexpected bounded-login error: {second:?}"
        );
        assert_eq!(client.control_deadline, Some(expired_deadline));
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].request_line.contains("/webapi/entry.cgi"));
        assert!(requests[1].request_line.contains("/webapi/query.cgi"));
        assert!(!String::from_utf8_lossy(&requests[2].body).contains("otp_code"));
    }

    #[test]
    fn bounded_logout_replaces_an_exhausted_probe_deadline_with_its_cleanup_slice() {
        let responses = vec![
            (StatusCode::OK, browser_discovery()),
            (StatusCode::OK, login_response()),
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
        ];
        let (url, server) = scripted_server_with_status(responses);
        let mut client = ApiClient::connect_for_browsing_bounded(
            &ClientOptions {
                base_url: url,
                allow_http: true,
                accept_invalid_certs: false,
                ca_certificate: None,
                connect_timeout: Duration::from_secs(2),
                request_timeout: Duration::from_secs(2),
                retries: 0,
            },
            Duration::from_secs(5),
        )
        .unwrap();
        client.login("alice", "password", None).unwrap();
        let expired_probe_deadline = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("monotonic clock must support a one-second lookback");
        client.control_deadline = Some(expired_probe_deadline);
        let cleanup_timeout = Duration::from_secs(5);
        let earliest_cleanup_deadline = Instant::now()
            .checked_add(cleanup_timeout)
            .expect("cleanup deadline must be representable");
        client
            .logout_bounded(cleanup_timeout)
            .expect("reserved cleanup budget must close a session after probe exhaustion");
        let cleanup_deadline = client
            .control_deadline
            .expect("bounded logout must retain its fresh cleanup deadline");
        assert!(cleanup_deadline >= earliest_cleanup_deadline);
        assert_ne!(cleanup_deadline, expired_probe_deadline);
        assert!(client.current_session().is_none());
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(String::from_utf8_lossy(&requests[2].body).contains("method=logout"));
    }

    #[test]
    fn directory_browser_authenticates_before_listing_discovered_shared_folders_and_logs_out() {
        let shares = serde_json::json!({
            "success": true,
            "data": {
                "total": 5,
                "shares": [
                    {
                        "name": "zeta",
                        "path": "/zeta",
                        "additional": {"perm": {"acl": {"read": true, "exec": true}}}
                    },
                    {
                        "name": "blocked-special-right",
                        "path": "/blocked-special-right",
                        "additional": {"perm": {"adv_right": {"disable_list": true}}}
                    },
                    {
                        "name": "blocked-read",
                        "path": "/blocked-read",
                        "additional": {"perm": {"acl": {"read": false, "exec": true}}}
                    },
                    {
                        "name": "blocked-traverse",
                        "path": "/blocked-traverse",
                        "additional": {"perm": {"acl": {"read": true, "exec": false}}}
                    },
                    {"name": "alpha", "path": "/alpha"}
                ]
            }
        })
        .to_string();
        let (url, server) = scripted_server(vec![
            browser_discovery(),
            login_response(),
            shares,
            r#"{"success":true}"#.to_owned(),
        ]);
        let mut client = ApiClient::connect_for_browsing(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        })
        .unwrap();

        client
            .login("browser-user", "fixture-password", None)
            .unwrap();
        let page = client.browse_directories("/", 10).unwrap();
        client.logout().unwrap();

        assert_eq!(
            page.directories,
            vec![
                RemoteDirectory {
                    name: "alpha".to_owned(),
                    path: "/alpha".to_owned(),
                },
                RemoteDirectory {
                    name: "zeta".to_owned(),
                    path: "/zeta".to_owned(),
                },
            ]
        );
        assert_eq!(page.parent, "/");
        assert!(!page.truncated);

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(
            requests[1].request_line,
            "POST /prefix/webapi/auth-route.cgi HTTP/1.1"
        );
        assert_eq!(
            requests[2].request_line,
            "POST /prefix/webapi/list-route.cgi HTTP/1.1"
        );
        assert_eq!(
            requests[3].request_line,
            "POST /prefix/webapi/auth-route.cgi HTTP/1.1"
        );
        let login = String::from_utf8_lossy(&requests[1].body);
        let listing = String::from_utf8_lossy(&requests[2].body);
        let logout = String::from_utf8_lossy(&requests[3].body);
        assert!(login.contains("method=login"));
        assert!(login.contains("session=FileStation"));
        assert!(login.contains("passwd=fixture-password"));
        assert!(listing.contains("method=list_share"));
        assert!(listing.contains("additional=%5B%22perm%22%5D"));
        assert!(logout.contains("method=logout"));
        assert!(!listing.contains("fixture-password"));
        assert!(!logout.contains("fixture-password"));
    }

    #[test]
    fn directory_browser_descends_only_into_returned_acl_visible_direct_children() {
        let children = serde_json::json!({
            "success": true,
            "data": {
                "total": 6,
                "files": [
                    {"name": "zeta", "path": "/share/base/zeta", "isdir": true,
                     "additional": {"perm": {"acl": {"read": true, "exec": true}}}},
                    {"name": "file.txt", "path": "/share/base/file.txt", "isdir": false},
                    {"name": "denied", "path": "/share/base/denied", "isdir": true,
                     "additional": {"perm": {"acl": {"read": false, "exec": true}}}},
                    {"name": "mounted", "path": "/share/base/mounted", "isdir": true,
                     "additional": {"mount_point_type": "remote"}},
                    {"name": "disabled", "path": "/share/base/disabled", "isdir": true,
                     "disable_list": true},
                    {"name": "alpha", "path": "/share/base/alpha", "isdir": true}
                ]
            }
        })
        .to_string();
        let (url, server) = scripted_server(vec![
            browser_discovery(),
            login_response(),
            children,
            r#"{"success":true}"#.to_owned(),
        ]);
        let mut client = ApiClient::connect_for_browsing(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        })
        .unwrap();

        client
            .login("browser-user", "fixture-password", None)
            .unwrap();
        let page = client.browse_directories("/share/base", 10).unwrap();
        client.logout().unwrap();

        assert_eq!(
            page.directories,
            vec![
                RemoteDirectory {
                    name: "alpha".to_owned(),
                    path: "/share/base/alpha".to_owned(),
                },
                RemoteDirectory {
                    name: "zeta".to_owned(),
                    path: "/share/base/zeta".to_owned(),
                },
            ]
        );
        let requests = server.join().unwrap();
        let listing = String::from_utf8_lossy(&requests[2].body);
        assert!(listing.contains("method=list"));
        assert!(listing.contains("folder_path=%22%2Fshare%2Fbase%22"));
        assert!(listing.contains("filetype=%22dir%22"));
        assert!(listing.contains("perm"));
        assert!(listing.contains("mount_point_type"));
    }

    #[test]
    fn directory_browser_permission_failure_is_redacted_and_still_allows_logout() {
        let reflected = "fixture-password-must-not-echo";
        let denied = serde_json::json!({
            "success": false,
            "error": {"code": 105, "errors": [{"path": reflected}]}
        })
        .to_string();
        let (url, server) = scripted_server(vec![
            browser_discovery(),
            login_response(),
            denied,
            r#"{"success":true}"#.to_owned(),
        ]);
        let mut client = ApiClient::connect_for_browsing(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        })
        .unwrap();
        client
            .login("browser-user", "fixture-password", None)
            .unwrap();

        let error = client.browse_directories("/share", 10).unwrap_err();
        assert!(rendered_error(&error).contains("code 105"));
        assert!(!rendered_error(&error).contains(reflected));
        client.logout().unwrap();

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(String::from_utf8_lossy(&requests[2].body).contains("method=list"));
        assert!(String::from_utf8_lossy(&requests[3].body).contains("method=logout"));
    }

    fn task_start_response(taskid: &str) -> String {
        serde_json::json!({"success": true, "data": {"taskid": taskid}}).to_string()
    }

    #[test]
    fn remote_download_builds_the_complete_fingerprint_without_secrets_in_the_url() {
        let payload = b"abc".to_vec();
        let (base, server) = scripted_download_server_with_hook(
            vec![(StatusCode::OK, "application/octet-stream", payload.clone())],
            |_| {},
        );
        let client = fingerprint_test_client(&base, 0);

        let fingerprint = client
            .remote_content_fingerprint(
                "/share/payload.bin",
                payload.len() as u64,
                &CancellationToken::default(),
            )
            .unwrap();

        assert_eq!(fingerprint.to_string(), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(fingerprint.crc32_hex().as_deref(), Some("352441c2"));
        assert_eq!(
            fingerprint.sha256_hex().as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].request_line,
            "POST /prefix/webapi/entry.cgi HTTP/1.1"
        );
        assert!(!requests[0].request_line.contains("download-test-session"));
        let body = String::from_utf8(requests[0].body.clone()).unwrap();
        assert!(body.contains("api=SYNO.FileStation.Download"));
        assert!(body.contains("_sid=download-test-session"));
        assert!(body.contains("SynoToken=download-test-token"));
        let form_url = Url::parse(&format!("http://form.invalid/?{body}")).unwrap();
        let fields = form_url
            .query_pairs()
            .into_owned()
            .collect::<BTreeMap<_, _>>();
        assert_eq!(fields.get("mode").map(String::as_str), Some("\"download\""));
        assert_eq!(
            fields.get("path").map(String::as_str),
            Some("[\"/share/payload.bin\"]")
        );
    }

    #[test]
    fn remote_download_keeps_caller_owned_session_fields_in_a_zeroizing_container() {
        let client = fingerprint_test_client("http://files.example.test/prefix/", 0);
        let fields: Zeroizing<Vec<(String, String)>> =
            client.download_form_fields("/share/payload.bin").unwrap();
        let value = |name: &str| {
            fields
                .iter()
                .find(|(field, _)| field == name)
                .map(|(_, value)| value.as_str())
        };

        assert_eq!(value("_sid"), Some("download-test-session"));
        assert_eq!(value("SynoToken"), Some("download-test-token"));
        assert_eq!(value("path"), Some("[\"/share/payload.bin\"]"));
    }

    #[test]
    fn remote_download_rejects_non_binary_json_and_wrong_size_responses() {
        let (html_base, html_server) = scripted_download_server_with_hook(
            vec![(StatusCode::OK, "text/html", b"<html>proxy</html>".to_vec())],
            |_| {},
        );
        let html_error = fingerprint_test_client(&html_base, 0)
            .remote_content_fingerprint("/share/payload.bin", 18, &CancellationToken::default())
            .unwrap_err();
        assert!(matches!(
            html_error,
            Error::InvalidResponse { operation, message }
                if operation == "SYNO.FileStation.Download.download"
                    && message == "download response was not an octet stream"
        ));
        assert_eq!(html_server.join().unwrap().len(), 1);

        let (json_base, json_server) = scripted_download_server_with_hook(
            vec![(
                StatusCode::OK,
                "application/json; charset=utf-8",
                br#"{"success":false,"error":{"code":408}}"#.to_vec(),
            )],
            |_| {},
        );
        let json_error = fingerprint_test_client(&json_base, 0)
            .remote_content_fingerprint("/share/missing.bin", 1, &CancellationToken::default())
            .unwrap_err();
        assert!(matches!(json_error, Error::Api { code: 408, .. }));
        assert_eq!(json_server.join().unwrap().len(), 1);

        let (size_base, size_server) = scripted_download_server_with_hook(
            vec![(StatusCode::OK, "application/octet-stream", b"abc".to_vec())],
            |_| {},
        );
        let size_error = fingerprint_test_client(&size_base, 0)
            .remote_content_fingerprint("/share/payload.bin", 4, &CancellationToken::default())
            .unwrap_err();
        assert!(matches!(
            size_error,
            Error::RemoteSnapshotChanged(path) if path == "/share/payload.bin"
        ));
        assert_eq!(size_server.join().unwrap().len(), 1);
    }

    #[test]
    fn remote_download_honors_cancellation_before_reading_payload_bytes() {
        let cancellation = CancellationToken::default();
        let server_cancellation = cancellation.clone();
        let (base, server) = scripted_download_server_with_hook(
            vec![(
                StatusCode::OK,
                "application/octet-stream",
                b"payload".to_vec(),
            )],
            move |_| server_cancellation.cancel(),
        );

        assert!(matches!(
            fingerprint_test_client(&base, 0).remote_content_fingerprint(
                "/share/payload.bin",
                7,
                &cancellation,
            ),
            Err(Error::Cancelled)
        ));
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn remote_download_retries_a_transient_status_then_hashes_the_single_complete_body() {
        let (base, server) = scripted_download_server_with_hook(
            vec![
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "text/plain",
                    b"temporary".to_vec(),
                ),
                (StatusCode::OK, "application/octet-stream", b"abc".to_vec()),
            ],
            |_| {},
        );

        let fingerprint = fingerprint_test_client(&base, 1)
            .remote_content_fingerprint("/share/payload.bin", 3, &CancellationToken::default())
            .unwrap();
        assert_eq!(fingerprint.crc32_hex().as_deref(), Some("352441c2"));
        assert_eq!(server.join().unwrap().len(), 2);
    }

    #[test]
    fn remote_download_stall_is_idle_bounded_and_observes_cancellation() {
        let cancellation = CancellationToken::default();
        let server_cancellation = cancellation.clone();
        // Cancelled as the headers go out, then a body that stalls longer than the idle bound.
        // The bounds are seconds rather than milliseconds so that the order of the two events is
        // the scenario's, not the scheduler's: with a 60 ms idle bound a starved runner ran the
        // server's cancellation after the client's idle timer had already fired.
        let idle_timeout = Duration::from_secs(2);
        let (base, server) = scripted_slow_download_server_with_hook(
            b"payload".to_vec(),
            Duration::from_secs(3),
            Duration::ZERO,
            move || server_cancellation.cancel(),
        );
        let client =
            fingerprint_test_client_with_timeouts(&base, 0, idle_timeout, Duration::from_secs(10));
        let started = Instant::now();

        assert!(matches!(
            client.remote_content_fingerprint("/share/payload.bin", 7, &cancellation),
            Err(Error::Cancelled)
        ));
        // Observed while the transfer was stalled, before the idle bound could end it.
        assert!(started.elapsed() < idle_timeout, "{:?}", started.elapsed());
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn remote_download_idle_timeout_releases_the_bounded_runtime() {
        let (base, server) = scripted_slow_download_server(
            b"payload".to_vec(),
            Duration::from_millis(150),
            Duration::ZERO,
        );
        let client = fingerprint_test_client_with_timeouts(
            &base,
            0,
            Duration::from_millis(60),
            Duration::from_secs(1),
        );
        let started = Instant::now();

        let error = client
            .remote_content_fingerprint("/share/payload.bin", 7, &CancellationToken::default())
            .unwrap_err();

        assert!(matches!(error, Error::Http { source, .. } if source.is_timeout()));
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn synchronous_download_is_panic_free_inside_a_tokio_runtime() {
        let payload = b"nested-runtime".to_vec();
        let (base, server) = scripted_download_server_with_hook(
            vec![(StatusCode::OK, "application/octet-stream", payload.clone())],
            |_| {},
        );
        let client = fingerprint_test_client(&base, 0);
        let caller_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let fingerprint = caller_runtime.block_on(async move {
            client.remote_content_fingerprint(
                "/share/payload.bin",
                payload.len() as u64,
                &CancellationToken::default(),
            )
        });

        assert_eq!(
            fingerprint.unwrap(),
            ContentMd5::from_content(b"nested-runtime")
        );
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn remote_download_header_stall_observes_cancellation_before_transport_error() {
        let cancellation = CancellationToken::default();
        let server_cancellation = cancellation.clone();
        // Seconds, not milliseconds, for the same reason as the body-stall test above.
        let (base, server) =
            scripted_delayed_download_headers_server_with_hook(Duration::from_secs(3), move || {
                server_cancellation.cancel()
            });
        let client = fingerprint_test_client_with_timeouts(
            &base,
            0,
            Duration::from_secs(2),
            Duration::from_secs(10),
        );

        assert!(matches!(
            client.remote_content_fingerprint("/share/payload.bin", 0, &cancellation),
            Err(Error::Cancelled)
        ));
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn remote_download_header_stall_reports_the_total_deadline() {
        let (base, server) = scripted_delayed_download_headers_server(Duration::from_millis(150));
        let client = fingerprint_test_client_with_timeouts(
            &base,
            0,
            Duration::from_millis(200),
            Duration::from_millis(70),
        );

        assert!(matches!(
            client.remote_content_fingerprint(
                "/share/payload.bin",
                0,
                &CancellationToken::default()
            ),
            Err(Error::OperationTimedOut {
                operation: "remote content fingerprint download"
            })
        ));
        // At most one request: a starved client can reach its 70 ms deadline before it connects.
        assert!(server.join().unwrap().len() <= 1);
    }

    #[test]
    fn remote_download_can_outlive_idle_timeout_when_every_chunk_makes_progress() {
        let body = b"abcdefghijklmnopqrstuvwxyz".to_vec();
        let (base, server) =
            scripted_slow_download_server(body.clone(), Duration::ZERO, Duration::from_millis(50));
        let idle_timeout = Duration::from_secs(1);
        // The property is that progress outlives the idle timeout. The total operation deadline
        // has its own test (`..._drip_feed_cannot_extend_the_total_operation_deadline`); here it
        // is only a backstop, set far enough out that a starved runner's slow timers (26 chunks
        // of 50 ms took over 4 s on a busy macOS aarch64 runner) cannot reach it.
        let client =
            fingerprint_test_client_with_timeouts(&base, 0, idle_timeout, Duration::from_secs(60));
        let started = Instant::now();

        let fingerprint = client
            .remote_content_fingerprint(
                "/share/payload.bin",
                body.len() as u64,
                &CancellationToken::default(),
            )
            .unwrap();

        assert_eq!(fingerprint, ContentMd5::from_content(&body));
        assert!(started.elapsed() > idle_timeout);
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn remote_download_drip_feed_cannot_extend_the_total_operation_deadline() {
        let (base, server) = scripted_slow_download_server(
            b"abcdef".to_vec(),
            Duration::ZERO,
            Duration::from_millis(30),
        );
        let client = fingerprint_test_client_with_timeouts(
            &base,
            0,
            Duration::from_millis(100),
            Duration::from_millis(70),
        );
        let started = Instant::now();

        assert!(matches!(
            client.remote_content_fingerprint(
                "/share/payload.bin",
                6,
                &CancellationToken::default()
            ),
            Err(Error::OperationTimedOut {
                operation: "remote content fingerprint download"
            })
        ));
        assert!(started.elapsed() < Duration::from_millis(500));
        // At most one request: a starved client can reach its 70 ms deadline before it connects.
        assert!(server.join().unwrap().len() <= 1);
    }

    #[test]
    fn upload_and_copy_evidence_rejects_incomplete_or_collision_like_values() {
        let expected = ContentMd5::from_digests([7_u8; 16], 42, [1_u8; 32]);
        let legacy = ContentMd5::from_bytes([7_u8; 16]);
        let different_sha = ContentMd5::from_digests([7_u8; 16], 42, [2_u8; 32]);

        assert!(!content_evidence_matches(expected, legacy));
        assert!(!content_evidence_matches(legacy, expected));
        assert!(!content_evidence_matches(expected, different_sha));
        assert!(content_evidence_matches(expected, expected));
    }

    #[test]
    fn remote_md5_stops_started_tasks_on_cancel_timeout_and_missing_status() {
        let cancellation = CancellationToken::default();
        let hook_cancellation = cancellation.clone();
        let responses = vec![
            (StatusCode::OK, write_probe_discovery(false)),
            (StatusCode::OK, login_response()),
            (StatusCode::OK, task_start_response("cancelled-md5")),
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
        ];
        let (url, server) = scripted_server_with_status_hook(responses, move |index| {
            if index == 2 {
                hook_cancellation.cancel();
            }
        });
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        assert!(matches!(
            client.remote_content_md5("/share/file.bin", &cancellation),
            Err(Error::Cancelled)
        ));
        let requests = server.join().unwrap();
        assert!(String::from_utf8_lossy(&requests[3].body).contains("method=stop"));

        let responses = vec![
            write_probe_discovery(false),
            login_response(),
            task_start_response("timed-out-md5"),
            r#"{"success":true}"#.to_owned(),
        ];
        let (url, server) = scripted_server(responses);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        client.operation_timeout = Duration::ZERO;
        assert!(matches!(
            client.remote_content_md5("/share/file.bin", &CancellationToken::default()),
            Err(Error::OperationTimedOut {
                operation: "remote MD5 calculation"
            })
        ));
        let requests = server.join().unwrap();
        assert!(String::from_utf8_lossy(&requests[3].body).contains("method=stop"));

        let responses = vec![
            write_probe_discovery(false),
            login_response(),
            task_start_response("missing-status-md5"),
            r#"{"success":true}"#.to_owned(),
            r#"{"success":true}"#.to_owned(),
        ];
        let (url, server) = scripted_server(responses);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let error = client
            .remote_content_md5("/share/file.bin", &CancellationToken::default())
            .unwrap_err();
        assert!(matches!(
            error,
            Error::InvalidResponse { ref operation, .. }
                if operation == "SYNO.FileStation.MD5.status"
        ));
        let requests = server.join().unwrap();
        assert!(String::from_utf8_lossy(&requests[4].body).contains("method=stop"));
    }

    #[test]
    fn remote_md5_rejects_invalid_task_and_finished_digest_data() {
        let responses = vec![
            write_probe_discovery(false),
            login_response(),
            task_start_response(""),
        ];
        let (url, server) = scripted_server(responses);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let error = client
            .remote_content_md5("/share/file.bin", &CancellationToken::default())
            .unwrap_err();
        assert!(matches!(error, Error::InvalidResponse { .. }));
        assert_eq!(server.join().unwrap().len(), 3);

        for status in [
            r#"{"success":true,"data":{"finished":true}}"#.to_owned(),
            r#"{"success":true,"data":{"finished":true,"md5":"not-a-digest"}}"#.to_owned(),
        ] {
            let responses = vec![
                write_probe_discovery(false),
                login_response(),
                task_start_response("finished-md5"),
                status,
            ];
            let (url, server) = scripted_server(responses);
            let mut client = connect_test_client(url);
            client.login("alice", "password", None).unwrap();
            assert!(
                client
                    .remote_content_md5("/share/file.bin", &CancellationToken::default())
                    .is_err()
            );
            assert_eq!(server.join().unwrap().len(), 4);
        }
    }

    /// What one connection asked for, decoded far enough to answer it.
    fn scripted_form_field(body: &[u8], field: &str) -> Option<String> {
        let text = String::from_utf8_lossy(body).into_owned();
        let raw = text
            .split('&')
            .find_map(|pair| pair.strip_prefix(&format!("{field}=")))?;
        let bytes = raw.as_bytes();
        let mut decoded = String::with_capacity(raw.len());
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'%' if index + 2 < bytes.len() => {
                    let high = char::from(bytes[index + 1]).to_digit(16)?;
                    let low = char::from(bytes[index + 2]).to_digit(16)?;
                    decoded.push(char::from((high * 16 + low) as u8));
                    index += 3;
                }
                b'+' => {
                    decoded.push(' ');
                    index += 1;
                }
                byte => {
                    decoded.push(char::from(byte));
                    index += 1;
                }
            }
        }
        Some(decoded.trim_matches('"').to_owned())
    }

    /// A File Station stand-in that answers many requests at once.
    ///
    /// The scripted servers above pair response *n* with connection *n*, which is exactly the
    /// promise a concurrent client cannot keep: with [`REMOTE_MD5_CONCURRENCY`] tasks in flight the
    /// arrival order belongs to the network. This one answers what was asked, and records the most
    /// MD5 tasks it was ever holding at once — so a test can assert the batch genuinely overlapped
    /// instead of inferring it from a wall-clock reading that a loaded machine would make a lie.
    struct ConcurrentServer {
        peak_tasks: Arc<AtomicUsize>,
        starts: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: JoinHandle<()>,
    }

    impl ConcurrentServer {
        /// Stop accepting, join every connection, and report `(peak overlap, tasks started)`.
        fn finish(self) -> (usize, usize) {
            self.stop.store(true, Ordering::Release);
            self.handle.join().unwrap();
            (
                self.peak_tasks.load(Ordering::Acquire),
                self.starts.load(Ordering::Acquire),
            )
        }
    }

    /// Serve MD5 tasks concurrently, holding `slow_path`'s status open so it finishes last.
    ///
    /// `failing_path` is answered with a DSM error, which is how the batch's failure propagation is
    /// exercised against a real transport rather than a stubbed result.
    fn concurrent_md5_server(
        slow_path: Option<&'static str>,
        failing_path: Option<&'static str>,
    ) -> (String, ConcurrentServer) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let peak_tasks = Arc::new(AtomicUsize::new(0));
        let starts = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = {
            let peak_tasks = Arc::clone(&peak_tasks);
            let starts = Arc::clone(&starts);
            let stop = Arc::clone(&stop);
            let live = Arc::new(AtomicUsize::new(0));
            std::thread::spawn(move || {
                let mut connections: Vec<JoinHandle<()>> = Vec::new();
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            let peak_tasks = Arc::clone(&peak_tasks);
                            let starts = Arc::clone(&starts);
                            let live = Arc::clone(&live);
                            connections.push(std::thread::spawn(move || {
                                let request = read_scripted_request(&mut stream, 0);
                                let method = scripted_form_field(&request.body, "method")
                                    .unwrap_or_default();
                                let body = match method.as_str() {
                                    "login" => login_response(),
                                    "start" => {
                                        let path =
                                            scripted_form_field(&request.body, "file_path")
                                                .unwrap_or_default();
                                        starts.fetch_add(1, Ordering::AcqRel);
                                        let occupancy =
                                            live.fetch_add(1, Ordering::AcqRel) + 1;
                                        peak_tasks.fetch_max(occupancy, Ordering::AcqRel);
                                        task_start_response(&path)
                                    }
                                    "status" => {
                                        let taskid =
                                            scripted_form_field(&request.body, "taskid")
                                                .unwrap_or_default();
                                        // Held open so the batch cannot finish in issue order:
                                        // a client that only appeared concurrent would serialise
                                        // behind this one and the peak would stay at one.
                                        if slow_path == Some(taskid.as_str()) {
                                            thread::sleep(Duration::from_millis(250));
                                        }
                                        live.fetch_sub(1, Ordering::AcqRel);
                                        if failing_path == Some(taskid.as_str()) {
                                            r#"{"success":false,"error":{"code":408}}"#.to_owned()
                                        } else {
                                            format!(
                                                r#"{{"success":true,"data":{{"finished":true,"md5":"{}"}}}}"#,
                                                scripted_digest_hex(&taskid)
                                            )
                                        }
                                    }
                                    // Discovery, logout, and the task-stop a failed batch issues.
                                    _ => write_probe_discovery(false),
                                };
                                write_scripted_response(&mut stream, StatusCode::OK, &body);
                            }));
                        }
                        Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("concurrent server accept failed: {error}"),
                    }
                }
                for connection in connections {
                    let _ = connection.join();
                }
            })
        };
        (
            format!("http://{address}/prefix/"),
            ConcurrentServer {
                peak_tasks,
                starts,
                stop,
                handle,
            },
        )
    }

    /// A digest that is a function of the path, so a misrouted answer is visible as a wrong digest
    /// rather than as a digest that merely looks plausible.
    fn scripted_digest_hex(path: &str) -> String {
        let mut bytes = [0_u8; 16];
        for (index, byte) in path.bytes().enumerate() {
            bytes[index % 16] ^= byte;
        }
        bytes.iter().fold(String::new(), |mut hex, byte| {
            use std::fmt::Write as _;
            write!(&mut hex, "{byte:02x}").unwrap();
            hex
        })
    }

    fn md5_batch_inventory(paths: &[&str]) -> RemoteInventory {
        RemoteInventory {
            root_exists: true,
            entries: paths
                .iter()
                .map(|path| {
                    (
                        (*path).to_owned(),
                        RemoteEntry {
                            relative: (*path).to_owned(),
                            remote_path: format!("/share/root/{path}"),
                            kind: EntryKind::File,
                            size: 1,
                            mtime_seconds: 1,
                            ctime_seconds: None,
                            crtime_seconds: None,
                            digest_nas_time: None,
                            mount_point_type: None,
                            content_md5: None,
                        },
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn remote_md5_batch_overlaps_tasks_and_still_pairs_each_digest_with_its_own_path() {
        let paths = ["a.bin", "b.bin", "c.bin", "d.bin", "e.bin", "f.bin"];
        // The first file's status is held open, so the batch cannot complete in issue order. A
        // client that mapped results by completion order instead of by index would mis-assign
        // every digest here, which is the regression this pins.
        let (url, server) = concurrent_md5_server(Some("/share/root/a.bin"), None);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let mut inventory = md5_batch_inventory(&paths);
        let selection: BTreeSet<String> = paths.iter().map(|path| (*path).to_owned()).collect();
        client
            .populate_remote_content_md5(&mut inventory, &selection, &CancellationToken::default())
            .unwrap();

        for path in paths {
            let entry = inventory.entries.get(path).unwrap();
            let expected =
                ContentMd5::parse_hex(&scripted_digest_hex(&format!("/share/root/{path}")))
                    .unwrap();
            assert_eq!(
                entry.content_md5,
                Some(expected),
                "{path} was paired with another file's digest"
            );
        }

        let (peak, starts) = server.finish();
        assert_eq!(starts, paths.len(), "every selected file started a task");
        assert!(
            peak > 1,
            "the batch issued its tasks one at a time; peak overlap was {peak}"
        );
        assert!(
            peak <= REMOTE_MD5_CONCURRENCY,
            "the batch exceeded its own bound; peak overlap was {peak}"
        );
    }

    #[test]
    fn remote_md5_batch_reports_the_failure_its_serial_predecessor_would_have() {
        let paths = ["a.bin", "b.bin", "c.bin", "d.bin"];
        let (url, server) = concurrent_md5_server(None, Some("/share/root/c.bin"));
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let mut inventory = md5_batch_inventory(&paths);
        let selection: BTreeSet<String> = paths.iter().map(|path| (*path).to_owned()).collect();
        let error = client
            .populate_remote_content_md5(&mut inventory, &selection, &CancellationToken::default())
            .unwrap_err();
        // The exact error the one-at-a-time loop returned for a refused status call, not a
        // batch-shaped wrapper around it.
        assert!(
            matches!(error, Error::Api { .. }),
            "unexpected batch failure: {error:?}"
        );
        server.finish();
    }

    #[test]
    fn content_selection_and_server_copy_fail_closed_before_network_mutation() {
        let (url, finish_server, server) =
            scripted_server_monitoring_extra_requests(write_probe_discovery(true));
        let client = connect_test_client(url);
        let mut inventory = RemoteInventory {
            root_exists: true,
            entries: BTreeMap::from([(
                "folder".to_owned(),
                RemoteEntry {
                    relative: "folder".to_owned(),
                    remote_path: "/share/root/folder".to_owned(),
                    kind: EntryKind::Directory,
                    size: 0,
                    mtime_seconds: 0,
                    ctime_seconds: None,
                    crtime_seconds: None,
                    digest_nas_time: None,
                    mount_point_type: None,
                    content_md5: None,
                },
            )]),
        };
        let cancellation = CancellationToken::default();
        let missing = BTreeSet::from(["missing.bin".to_owned()]);
        assert!(matches!(
            client
                .populate_remote_content_md5(&mut inventory, &missing, &cancellation)
                .unwrap_err(),
            Error::Message(message)
                if message
                    == "remote content selection referenced missing inventory path \"missing.bin\""
        ));
        let directory = BTreeSet::from(["folder".to_owned()]);
        assert!(matches!(
            client
                .populate_remote_content_md5(&mut inventory, &directory, &cancellation)
                .unwrap_err(),
            Error::Message(message)
                if message == "remote content selection referenced non-file path \"folder\""
        ));

        let root = RemoteRoot::parse("/share/root").unwrap();
        let digest = ContentMd5::from_bytes([0_u8; 16]);
        for (source, destination) in [
            ("/share/root/a/file.bin", "/share/root/a/file.bin"),
            ("/share/root/a/file.bin", "/share/root/b/renamed.bin"),
        ] {
            assert!(matches!(
                client.copy_file_verified(
                    &root,
                    source,
                    destination,
                    1,
                    digest,
                    &CancellationToken::default(),
                ),
                Err(Error::Message(message))
                    if message
                        == "safe server-side copy requires different parents and an unchanged basename"
            ));
        }
        assert!(matches!(
            client.copy_file_verified(
                &root,
                "/share/root/a/file.bin",
                "/share/escape/file.bin",
                1,
                digest,
                &CancellationToken::default(),
            ),
            Err(Error::UnsafeRemotePath { path, reason })
                if path == "/share/escape/file.bin"
                    && reason
                        == "delete target must be a normalized strict child of the configured destination"
        ));
        let cancelled = CancellationToken::default();
        cancelled.cancel();
        assert!(matches!(
            client.copy_file_verified(
                &root,
                "/share/root/a/file.bin",
                "/share/root/b/file.bin",
                1,
                digest,
                &cancelled,
            ),
            Err(Error::Cancelled)
        ));
        finish_server.send(()).unwrap();
        assert_eq!(
            server.join().unwrap().len(),
            1,
            "local validation unexpectedly issued a second HTTP request"
        );

        let (url, server) = scripted_server(vec![required_discovery()]);
        let client = connect_test_client(url);
        assert!(matches!(
            client.copy_file_verified(
                &root,
                "/share/root/a/file.bin",
                "/share/root/b/file.bin",
                1,
                digest,
                &CancellationToken::default(),
            ),
            Err(Error::ServerCopyNotStarted)
        ));
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn task_ids_and_retry_classification_enforce_bounded_safe_values() {
        assert!(validate_task_id("task-123", "test.task").is_ok());
        for invalid in ["", "line\nbreak"] {
            assert!(matches!(
                validate_task_id(invalid, "test.task"),
                Err(Error::InvalidResponse { .. })
            ));
        }
        let oversized = "x".repeat(1025);
        assert!(validate_task_id(&oversized, "test.task").is_err());

        for status in [408, 425, 429, 502, 503, 504] {
            assert!(retryable(&Error::HttpStatus {
                operation: "test".to_owned(),
                status: StatusCode::from_u16(status).unwrap(),
                message: String::new(),
            }));
        }
        assert!(!retryable(&Error::HttpStatus {
            operation: "test".to_owned(),
            status: StatusCode::UNAUTHORIZED,
            message: String::new(),
        }));
        for code in [102, 103, 104, 105, 407, 409] {
            assert!(matches!(
                copy_start_error(Error::Api {
                    api: "SYNO.FileStation.CopyMove".to_owned(),
                    operation: "start".to_owned(),
                    code,
                    description: String::new(),
                    details: Vec::new(),
                }),
                Error::ServerCopyNotStarted
            ));
        }
        assert!(matches!(
            copy_start_error(Error::Cancelled),
            Error::Cancelled
        ));
    }

    #[test]
    fn remote_inventory_preserves_hierarchy_metadata_and_mount_boundaries() {
        let root_listing = serde_json::json!({"success":true,"data":{"total":3,"files":[
            {"path":"/share/root/file.bin","name":"file.bin","isdir":false,"additional":{"size":7,"time":{"mtime":11}}},
            {"path":"/share/root/sub","name":"sub","isdir":true,"additional":{}},
            {"path":"/share/root/mounted","name":"mounted","isdir":true,"additional":{"mount_point_type":"cifs"}}
        ]}}).to_string();
        let sub_listing = serde_json::json!({"success":true,"data":{"total":1,"files":[
            {"path":"/share/root/sub/nested.txt","name":"nested.txt","isdir":false,"additional":{"size":9,"time":{"mtime":13}}}
        ]}}).to_string();
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            getinfo_directories(&["/share", "/share/root"]),
            root_listing,
            sub_listing,
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let inventory = client
            .remote_inventory(
                &RemoteRoot::parse("/share/root").unwrap(),
                &IgnoreRules::none(),
                &CancellationToken::default(),
            )
            .unwrap();
        assert!(inventory.root_exists);
        assert_eq!(inventory.entries.len(), 4);
        let file = &inventory.entries["file.bin"];
        assert_eq!(
            (file.kind, file.size, file.mtime_seconds),
            (EntryKind::File, 7, 11)
        );
        assert_eq!(
            inventory.entries["mounted"].mount_point_type.as_deref(),
            Some("cifs")
        );
        assert_eq!(
            inventory.entries["sub/nested.txt"].remote_path,
            "/share/root/sub/nested.txt"
        );
        assert_eq!(server.join().unwrap().len(), 5);
    }

    #[test]
    fn diagnostic_inventory_is_single_page_non_recursive_and_samples_five_deterministically() {
        let list = serde_json::json!({
            "success": true,
            "data": {
                "total": 9,
                "files": [
                    {"path":"/share/root/zeta.bin","name":"zeta.bin","isdir":false,"additional":{"size":6,"time":{"mtime":106}}},
                    {"path":"/share/root/beta","name":"beta","isdir":true,"additional":{}},
                    {"path":"/share/root/epsilon.bin","name":"epsilon.bin","isdir":false,"additional":{"size":5,"time":{"mtime":105}}},
                    {"path":"/share/root/alpha.bin","name":"alpha.bin","isdir":false,"additional":{"size":1,"time":{"mtime":101}}},
                    {"path":"/share/root/delta.bin","name":"delta.bin","isdir":false,"additional":{"size":4,"time":{"mtime":104}}},
                    {"path":"/share/root/gamma.bin","name":"gamma.bin","isdir":false,"additional":{"size":3,"time":{"mtime":103}}}
                ]
            }
        })
        .to_string();
        let responses = vec![
            write_probe_discovery(false),
            login_response(),
            getinfo_directory("/share/root"),
            list,
        ];
        let (url, server) = scripted_server(responses);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();

        let report = client
            .diagnostic_remote_inventory(&RemoteRoot::parse("/share/root").unwrap())
            .unwrap();
        assert!(report.root_exists);
        assert_eq!(report.total_entries, 9);
        assert_eq!(report.sample.len(), 5);
        assert!(report.truncated);
        assert_eq!(report.truncated_count, 4);
        assert_eq!(report.truncated_reason, Some("sample_limit"));
        assert_eq!(report.pages_requested, 1);
        assert_eq!(report.traversal_depth, 1);
        assert_eq!(report.deadline_ms, 5_000);
        assert_eq!(
            report
                .sample
                .iter()
                .map(|entry| entry.relative_path.as_str())
                .collect::<Vec<_>>(),
            ["alpha.bin", "beta", "delta.bin", "epsilon.bin", "gamma.bin"]
        );
        assert_eq!(report.sample[0].size_bytes, Some(1));
        assert_eq!(report.sample[0].mtime_seconds, Some(101));
        assert_eq!(report.sample[1].kind, EntryKind::Directory);
        assert_eq!(report.sample[1].size_bytes, None);

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 4);
        let list_body = String::from_utf8_lossy(&requests[3].body);
        assert!(list_body.contains("limit=6"));
        assert!(list_body.contains("offset=0"));
        assert!(!list_body.contains("offset=6"));
    }

    #[test]
    fn diagnostic_shared_folder_discovery_is_one_bounded_page_and_samples_five() {
        let shares = serde_json::json!({
            "success": true,
            "data": {
                "total": 8,
                "shares": [
                    {"path":"/zeta","name":"zeta"},
                    {"path":"/beta","name":"beta"},
                    {"path":"/epsilon","name":"epsilon"},
                    {"path":"/alpha","name":"alpha"},
                    {"path":"/delta","name":"delta"},
                    {"path":"/gamma","name":"gamma"}
                ]
            }
        })
        .to_string();
        let (url, server) =
            scripted_server(vec![write_probe_discovery(false), login_response(), shares]);
        let mut client = connect_test_client(url);
        client
            .login("diagnostic-user", "diagnostic-password", None)
            .unwrap();

        let report = client.diagnostic_visible_shared_folders().unwrap();

        assert!(report.root_exists);
        assert_eq!(report.total_entries, 8);
        assert_eq!(report.sample.len(), 5);
        assert!(report.truncated);
        assert_eq!(report.truncated_count, 3);
        assert_eq!(report.truncated_reason, Some("sample_limit"));
        assert_eq!(report.pages_requested, 1);
        assert_eq!(report.traversal_depth, 0);
        assert_eq!(report.deadline_ms, 5_000);
        assert_eq!(
            report
                .sample
                .iter()
                .map(|entry| (
                    entry.relative_path.as_str(),
                    entry.name.as_str(),
                    entry.kind
                ))
                .collect::<Vec<_>>(),
            [
                ("/alpha", "alpha", EntryKind::Directory),
                ("/beta", "beta", EntryKind::Directory),
                ("/delta", "delta", EntryKind::Directory),
                ("/epsilon", "epsilon", EntryKind::Directory),
                ("/gamma", "gamma", EntryKind::Directory),
            ]
        );
        assert!(report.sample.iter().all(|entry| {
            entry.size_bytes.is_none() && entry.mtime_seconds.is_none() && !entry.mount_boundary
        }));
        let rendered = format!("{report:?}");
        assert!(!rendered.contains("diagnostic-password"));
        assert!(!rendered.contains("e2e-session-secret"));

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        let listing = String::from_utf8_lossy(&requests[2].body);
        assert!(listing.contains("method=list_share"));
        assert!(listing.contains("limit=6"));
        assert!(listing.contains("offset=0"));
        assert!(!listing.contains("method=getinfo"));
        assert!(!listing.contains("method=list&"));
        assert!(!listing.contains("diagnostic-password"));
    }

    #[test]
    fn diagnostic_shared_folder_discovery_preserves_zero_entry_evidence() {
        let shares = serde_json::json!({
            "success": true,
            "data": {"total": 0, "shares": []}
        })
        .to_string();
        let (url, server) =
            scripted_server(vec![write_probe_discovery(false), login_response(), shares]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();

        let report = client.diagnostic_visible_shared_folders().unwrap();

        assert!(report.root_exists);
        assert_eq!(report.total_entries, 0);
        assert!(report.sample.is_empty());
        assert!(!report.truncated);
        assert_eq!(report.truncated_count, 0);
        assert_eq!(report.truncated_reason, None);
        assert_eq!(report.pages_requested, 1);
        assert_eq!(report.traversal_depth, 0);
        assert_eq!(report.deadline_ms, 5_000);
        assert_eq!(server.join().unwrap().len(), 3);
    }

    #[test]
    fn diagnostic_shared_folder_discovery_retains_reported_roots_without_permission_claims() {
        let shares = serde_json::json!({
            "success": true,
            "data": {
                "total": 1,
                "shares": [{
                    "path": "/reported",
                    "name": "reported",
                    "disable_list": true,
                    "additional": {
                        "perm": {
                            "adv_right": {"disable_list": true},
                            "acl": {"read": false, "exec": false}
                        }
                    }
                }]
            }
        })
        .to_string();
        let (url, server) =
            scripted_server(vec![write_probe_discovery(false), login_response(), shares]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();

        let report = client.diagnostic_visible_shared_folders().unwrap();

        assert_eq!(report.total_entries, 1);
        assert_eq!(report.sample.len(), 1);
        assert_eq!(report.sample[0].relative_path, "/reported");
        assert_eq!(report.sample[0].name, "reported");
        assert!(!report.truncated);
        assert_eq!(report.truncated_count, 0);
        assert_eq!(report.truncated_reason, None);
        assert_eq!(server.join().unwrap().len(), 3);
    }

    #[test]
    fn diagnostic_inventory_display_fields_are_character_bounded() {
        let value = format!("{}é{}", "a".repeat(511), "z".repeat(32));
        let (bounded, truncated) = bounded_diagnostic_text(&value, 512);
        assert!(truncated);
        assert_eq!(bounded.chars().count(), 512);
        assert!(bounded.ends_with('é'));

        let (complete, truncated) = bounded_diagnostic_text("alpha", 512);
        assert_eq!(complete, "alpha");
        assert!(!truncated);
    }

    /// A snapshot is only worth taking if it can disagree with what is on the NAS later. An
    /// absent `size` or `time` on a file must therefore be rejected outright rather than stored
    /// as `0`, which would compare equal to the same coercion at delete time and wave through a
    /// file whose content was replaced after planning.
    #[test]
    fn remote_inventory_rejects_a_file_missing_the_metadata_a_snapshot_compares() {
        let incomplete = [
            (
                serde_json::json!({}),
                "file information contained no byte size or modified time",
            ),
            (
                serde_json::json!({"time": {"mtime": 13}}),
                "file information contained no byte size",
            ),
            (
                serde_json::json!({"size": 9}),
                "file information contained no modified time",
            ),
        ];
        for (additional, expected_message) in incomplete {
            let listing = serde_json::json!({"success":true,"data":{"total":1,"files":[
                {"path":"/share/root/file.bin","name":"file.bin","isdir":false,"additional":additional}
            ]}})
            .to_string();
            let (url, server) = scripted_server(vec![
                required_discovery(),
                login_response(),
                getinfo_directories(&["/share", "/share/root"]),
                listing,
            ]);
            let mut client = connect_test_client(url);
            client.login("alice", "password", None).unwrap();
            let error = client
                .remote_inventory(
                    &RemoteRoot::parse("/share/root").unwrap(),
                    &IgnoreRules::none(),
                    &CancellationToken::default(),
                )
                .expect_err("an unusable file snapshot must not be stored as zero");
            let Error::InvalidResponse { operation, message } = &error else {
                panic!("expected a malformed-response error, got {error}");
            };
            assert_eq!(operation, "SYNO.FileStation.List.list");
            assert_eq!(message, expected_message);
            assert_eq!(server.join().unwrap().len(), 4);
        }
    }

    /// Directories are exempt: File Station omits both fields for them, and an empty
    /// `additional` object is the shape it actually sends. Rejecting those would fail every
    /// inventory containing a subdirectory.
    #[test]
    fn remote_inventory_accepts_directories_without_size_or_mtime() {
        let root_listing = serde_json::json!({"success":true,"data":{"total":2,"files":[
            {"path":"/share/root/sub","name":"sub","isdir":true,"additional":{}},
            {"path":"/share/root/plain","name":"plain","isdir":true}
        ]}})
        .to_string();
        let empty = serde_json::json!({"success":true,"data":{"total":0,"files":[]}}).to_string();
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            getinfo_directories(&["/share", "/share/root"]),
            root_listing,
            empty.clone(),
            empty,
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let inventory = client
            .remote_inventory(
                &RemoteRoot::parse("/share/root").unwrap(),
                &IgnoreRules::none(),
                &CancellationToken::default(),
            )
            .unwrap();
        for relative in ["sub", "plain"] {
            let entry = &inventory.entries[relative];
            assert_eq!(
                (entry.kind, entry.size, entry.mtime_seconds),
                (EntryKind::Directory, 0, 0)
            );
        }
        assert_eq!(server.join().unwrap().len(), 6);
    }

    /// The pre-delete re-verify must fail closed on the same absence, including against the
    /// all-zero snapshot that the previous coercion would have accepted unconditionally.
    #[test]
    fn live_metadata_snapshot_rejects_absent_file_metadata_against_a_zero_snapshot() {
        let absent = [
            serde_json::json!({}),
            serde_json::json!({"time": {"mtime": 0}}),
            serde_json::json!({"size": 0}),
        ];
        for additional in absent {
            let response = serde_json::json!({"success":true,"data":{"files":[
                {"path":"/share/root/file.bin","name":"file.bin","isdir":false,"additional":additional}
            ]}})
            .to_string();
            let (url, server) =
                scripted_server(vec![required_discovery(), login_response(), response]);
            let mut client = connect_test_client(url);
            client.login("alice", "password", None).unwrap();
            let error = client
                .verify_remote_metadata_snapshot(
                    "/share/root/file.bin",
                    EntryKind::File,
                    0,
                    0,
                    true,
                    &CancellationToken::default(),
                )
                .expect_err("absent metadata must never satisfy a stored snapshot");
            assert!(
                matches!(&error, Error::InvalidResponse { operation, .. }
                    if operation == "SYNO.FileStation.List.getinfo"),
                "expected a malformed-response error, got {error}"
            );
            assert_eq!(server.join().unwrap().len(), 3);
        }

        // The fully populated response the NAS actually sends still satisfies its snapshot.
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            getinfo_file("/share/root/file.bin", 9, Some(123)),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        client
            .verify_remote_metadata_snapshot(
                "/share/root/file.bin",
                EntryKind::File,
                9,
                123,
                true,
                &CancellationToken::default(),
            )
            .unwrap();
        assert_eq!(server.join().unwrap().len(), 3);
    }

    #[test]
    fn an_http_date_is_read_as_the_nas_clock_and_anything_else_is_no_clock() {
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            parse_http_date("Tue, 29 Feb 2028 23:59:59 GMT"),
            Some(1_835_481_599)
        );
        // The obsolete forms, a local zone, and malformed fields are no clock at all, which makes
        // evidence racy (never served) rather than wrongly dated.
        for rejected in [
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
            "Sun, 06 Nov 1994 08:49:37 +0000",
            "Sun, 6 Nov 1994 08:49:37 GMT",
            "Sun, 06 Nov 1994 24:00:00 GMT",
            "Sun, 06 Foo 1994 08:49:37 GMT",
            "",
        ] {
            assert_eq!(parse_http_date(rejected), None, "{rejected:?}");
        }
    }

    #[test]
    fn a_listing_keeps_the_change_and_creation_times_dsm_reports() {
        let additional: RemoteAdditionalWire = serde_json::from_value(serde_json::json!({
            "size": 3,
            "time": {"mtime": 10, "ctime": 11, "crtime": 9, "atime": 12}
        }))
        .unwrap();
        assert_eq!(remote_change_times(&additional), (Some(11), Some(9)));
        let without: RemoteAdditionalWire =
            serde_json::from_value(serde_json::json!({"size": 3, "time": {"mtime": 10}})).unwrap();
        assert_eq!(remote_change_times(&without), (None, None));
    }

    #[test]
    fn file_metadata_fails_closed_for_files_and_defaults_only_for_directories() {
        let complete = RemoteAdditionalWire {
            size: Some(9),
            time: Some(RemoteTimeWire {
                mtime: Some(13),
                ctime: None,
                crtime: None,
            }),
            mount_point_type: None,
            real_path: None,
            perm: None,
        };
        for kind in [EntryKind::File, EntryKind::Directory] {
            assert_eq!(
                file_metadata("op", kind, &complete).unwrap(),
                (9, 13),
                "a complete response is read the same way for either kind"
            );
        }
        assert_eq!(
            file_metadata("op", EntryKind::Directory, &RemoteAdditionalWire::default()).unwrap(),
            (0, 0)
        );
        assert!(matches!(
            file_metadata("op", EntryKind::File, &RemoteAdditionalWire::default()),
            Err(Error::InvalidResponse { .. })
        ));
    }

    #[test]
    fn remote_inventory_rejects_inconsistent_directory_pages() {
        let bad_pages = [
            serde_json::json!({"success":true,"data":{"total":1,"files":[{"path":"/share/root","name":"root","isdir":true}]}}),
            serde_json::json!({"success":true,"data":{"total":1,"files":[{"path":"/share/root/a","name":"wrong","isdir":false,"additional":{"size":1,"time":{"mtime":1}}}]}}),
            serde_json::json!({"success":true,"data":{"total":2,"files":[
                {"path":"/share/root/a","name":"a","isdir":false,"additional":{"size":1,"time":{"mtime":1}}},
                {"path":"/share/root/a","name":"a","isdir":false,"additional":{"size":1,"time":{"mtime":1}}}
            ]}}),
        ];
        for page in bad_pages {
            let (url, server) = scripted_server(vec![
                required_discovery(),
                login_response(),
                getinfo_directories(&["/share", "/share/root"]),
                page.to_string(),
            ]);
            let mut client = connect_test_client(url);
            client.login("alice", "password", None).unwrap();
            assert!(matches!(
                client.remote_inventory(
                    &RemoteRoot::parse("/share/root").unwrap(),
                    &IgnoreRules::none(),
                    &CancellationToken::default()
                ),
                Err(Error::InvalidResponse { .. })
            ));
            assert_eq!(server.join().unwrap().len(), 4);
        }
    }

    /// A directory large enough to paginate used to be walked to completion no matter what, so a
    /// Ctrl-C during the remote scan was swallowed until the whole listing had been drained.
    #[test]
    fn remote_inventory_stops_between_directory_pages_once_cancellation_arrives() {
        let cancellation = CancellationToken::default();
        let hook_cancellation = cancellation.clone();
        let first_page = serde_json::json!({
            "success": true,
            "data": {"total": 2, "files": [
                {"path":"/share/root/a","name":"a","isdir":false,"additional":{"size":1,"time":{"mtime":1}}}
            ]}
        })
        .to_string();
        let responses = vec![
            (StatusCode::OK, required_discovery()),
            (StatusCode::OK, login_response()),
            (
                StatusCode::OK,
                getinfo_directories(&["/share", "/share/root"]),
            ),
            (StatusCode::OK, first_page),
        ];
        // Cancel while the first page is being served, exactly as the signal handler would.
        let (url, server) = scripted_server_with_status_hook(responses, move |index| {
            if index == 3 {
                hook_cancellation.cancel();
            }
        });
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();

        assert!(matches!(
            client.remote_inventory(
                &RemoteRoot::parse("/share/root").unwrap(),
                &IgnoreRules::none(),
                &cancellation,
            ),
            Err(Error::Cancelled)
        ));
        // The server script holds no reply for a second page: the client never asked for one.
        assert_eq!(server.join().unwrap().len(), 4);
    }

    /// Control-request backoff runs deep inside `send_form_with_retry`, where no per-operation
    /// token is in scope. The client carries the process token so a cancelled run abandons the
    /// pause instead of sleeping through it and retrying work nobody is waiting for.
    #[test]
    fn control_request_backoff_is_abandoned_once_the_client_is_cancelled() {
        let (url, server) = scripted_server_with_status(vec![
            (StatusCode::OK, required_discovery()),
            (StatusCode::OK, login_response()),
            (
                StatusCode::BAD_GATEWAY,
                "temporary proxy failure".to_owned(),
            ),
        ]);
        let mut client = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 1,
        })
        .unwrap();
        client.login("alice", "password", None).unwrap();

        let cancelled = CancellationToken::default();
        cancelled.cancel();
        let client = client.with_cancellation(&cancelled);

        // The per-operation token stays live, so only the client-held one can end this call.
        assert!(matches!(
            client.remote_inventory(
                &RemoteRoot::parse("/share/root").unwrap(),
                &IgnoreRules::none(),
                &CancellationToken::default()
            ),
            Err(Error::Cancelled)
        ));
        // A retryable gateway failure would otherwise have been retransmitted after a pause.
        assert_eq!(server.join().unwrap().len(), 3);
    }

    /// Cancellation must stop retransmission without stopping the single request a cleanup path
    /// depends on. A guard at the top of the retry loop would break exactly this: `allow_retry`
    /// is false for the non-recursive delete and the task-stop requests, so their attempt budget
    /// is zero and a loop-top check would abandon remote state instead of tidying it.
    #[test]
    fn a_cancelled_client_still_sends_the_one_request_a_non_retrying_call_owes() {
        let (url, server) = scripted_server(vec![
            write_probe_discovery(false),
            login_response(),
            r#"{"success":true}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();

        let cancelled = CancellationToken::default();
        cancelled.cancel();
        let client = client.with_cancellation(&cancelled);

        client
            .delete_non_recursive(
                &RemoteRoot::parse("/share/root").unwrap(),
                "/share/root/stale.bin",
            )
            .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(String::from_utf8_lossy(&requests[2].body).contains("method=delete"));
    }

    #[test]
    fn remote_inventory_distinguishes_missing_roots_from_invalid_ancestors() {
        let missing = r#"{"success":false,"error":{"code":408}}"#.to_owned();
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            getinfo_combined(&[getinfo_absent("/share"), getinfo_absent("/share/root")]),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let inventory = client
            .remote_inventory(
                &RemoteRoot::parse("/share/root").unwrap(),
                &IgnoreRules::none(),
                &CancellationToken::default(),
            )
            .unwrap();
        assert!(!inventory.root_exists && inventory.entries.is_empty());
        assert_eq!(server.join().unwrap().len(), 3);

        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            getinfo_combined(&[
                getinfo_file("/share", 1, None),
                getinfo_absent("/share/root"),
            ]),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        assert!(
            client
                .remote_inventory(
                    &RemoteRoot::parse("/share/root").unwrap(),
                    &IgnoreRules::none(),
                    &CancellationToken::default()
                )
                .unwrap_err()
                .to_string()
                .contains("not a directory")
        );
        assert_eq!(server.join().unwrap().len(), 3);

        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            getinfo_directories(&["/share", "/share/root"]),
            missing,
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let inventory = client
            .remote_inventory(
                &RemoteRoot::parse("/share/root").unwrap(),
                &IgnoreRules::none(),
                &CancellationToken::default(),
            )
            .unwrap();
        assert!(!inventory.root_exists && inventory.entries.is_empty());
        assert_eq!(server.join().unwrap().len(), 4);
    }

    #[test]
    fn discovery_falls_back_to_query_cgi_and_mutations_use_bounded_forms() {
        let (url, server) = scripted_server_with_status(vec![
            (StatusCode::BAD_GATEWAY, "backend unavailable".to_owned()),
            (StatusCode::OK, write_probe_discovery(false)),
            (StatusCode::OK, login_response()),
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        client.create_folder("/share/root/new").unwrap();
        client
            .delete_non_recursive(
                &RemoteRoot::parse("/share/root").unwrap(),
                "/share/root/new",
            )
            .unwrap();
        let requests = server.join().unwrap();
        assert!(
            requests[0]
                .request_line
                .contains("/prefix/webapi/entry.cgi")
        );
        assert!(
            requests[1]
                .request_line
                .contains("/prefix/webapi/query.cgi")
        );
        assert!(String::from_utf8_lossy(&requests[3].body).contains("method=create"));
        assert!(String::from_utf8_lossy(&requests[4].body).contains("recursive=false"));
    }

    #[test]
    fn copy_tasks_are_stopped_after_timeout_missing_status_and_poll_failure() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let digest = ContentMd5::from_bytes([0_u8; 16]);
        let copy = |client: &ApiClient| {
            client.copy_file_verified(
                &root,
                "/share/root/a/file.bin",
                "/share/root/b/file.bin",
                1,
                digest,
                &CancellationToken::default(),
            )
        };

        let (url, server) = scripted_server(vec![
            write_probe_discovery(true),
            login_response(),
            task_start_response("timeout-copy"),
            r#"{"success":true}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        client.operation_timeout = Duration::ZERO;
        assert!(matches!(
            copy(&client),
            Err(Error::OperationTimedOut {
                operation: "server-side file copy"
            })
        ));
        assert!(String::from_utf8_lossy(&server.join().unwrap()[3].body).contains("method=stop"));

        for status in [
            r#"{"success":true}"#.to_owned(),
            r#"{"success":false,"error":{"code":402}}"#.to_owned(),
        ] {
            let (url, server) = scripted_server(vec![
                write_probe_discovery(true),
                login_response(),
                task_start_response("failed-copy"),
                status,
                r#"{"success":true}"#.to_owned(),
            ]);
            let mut client = connect_test_client(url);
            client.login("alice", "password", None).unwrap();
            assert!(copy(&client).is_err());
            assert!(
                String::from_utf8_lossy(&server.join().unwrap()[4].body).contains("method=stop")
            );
        }

        let cancellation = CancellationToken::default();
        let hook = cancellation.clone();
        let (url, server) = scripted_server_with_status_hook(
            vec![
                (StatusCode::OK, write_probe_discovery(true)),
                (StatusCode::OK, login_response()),
                (StatusCode::OK, task_start_response("poll-copy")),
                (
                    StatusCode::OK,
                    r#"{"success":true,"data":{"finished":false}}"#.to_owned(),
                ),
                (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            ],
            move |index| {
                if index == 3 {
                    hook.cancel()
                }
            },
        );
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        assert!(matches!(
            client.copy_file_verified(
                &root,
                "/share/root/a/file.bin",
                "/share/root/b/file.bin",
                1,
                digest,
                &cancellation,
            ),
            Err(Error::Cancelled)
        ));
        assert!(String::from_utf8_lossy(&server.join().unwrap()[4].body).contains("method=stop"));
    }

    #[test]
    fn remote_content_verification_fails_closed_for_missing_directory_and_size_mismatch() {
        let root_digest = ContentMd5::from_content(b"payload");
        let cases = [
            r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            getinfo_directory("/share/file.bin"),
            getinfo_file("/share/file.bin", 8, None),
        ];
        for response in cases {
            let (url, server) =
                scripted_server(vec![required_discovery(), login_response(), response]);
            let mut client = connect_test_client(url);
            client.login("alice", "password", None).unwrap();
            assert!(matches!(client.verify_remote_content(
                "/share/file.bin", 7, root_digest, &CancellationToken::default(),
            ), Err(Error::ContentVerificationFailed(path)) if path == "/share/file.bin"));
            assert_eq!(server.join().unwrap().len(), 3);
        }

        let missing_size = serde_json::json!({"success":true,"data":{"files":[{
            "path":"/share/file.bin","name":"file.bin","isdir":false,"additional":{}
        }]}})
        .to_string();
        let (url, server) =
            scripted_server(vec![required_discovery(), login_response(), missing_size]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        assert!(matches!(
            client.verify_remote_content(
                "/share/file.bin",
                7,
                root_digest,
                &CancellationToken::default(),
            ),
            Err(Error::InvalidResponse { .. })
        ));
        assert_eq!(server.join().unwrap().len(), 3);
    }

    #[test]
    fn metadata_revalidation_rejects_missing_ambiguous_and_misdirected_results() {
        let responses = [
            r#"{"success":true}"#.to_owned(),
            r#"{"success":true,"data":{"files":[]}}"#.to_owned(),
            getinfo_file("/share/other.bin", 7, None),
            r#"{"success":false,"error":{"code":408}}"#.to_owned(),
        ];
        for response in responses {
            let (url, server) =
                scripted_server(vec![required_discovery(), login_response(), response]);
            let mut client = connect_test_client(url);
            client.login("alice", "password", None).unwrap();
            assert!(
                client
                    .verify_remote_metadata_snapshot(
                        "/share/file.bin",
                        EntryKind::File,
                        7,
                        0,
                        false,
                        &CancellationToken::default(),
                    )
                    .is_err()
            );
            assert_eq!(server.join().unwrap().len(), 3);
        }

        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            getinfo_directory("/share/folder"),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        client
            .verify_remote_metadata_snapshot(
                "/share/folder",
                EntryKind::Directory,
                0,
                0,
                false,
                &CancellationToken::default(),
            )
            .unwrap();
        assert_eq!(server.join().unwrap().len(), 3);
    }

    #[test]
    fn failed_relogin_clears_session_and_logout_without_session_is_idempotent() {
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            r#"{"success":true}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        assert!(matches!(
            client.login("alice", "new-password", Some("123456")),
            Err(Error::InvalidResponse { .. })
        ));
        assert!(client.required_session().is_err());
        client.logout().unwrap();
        assert_eq!(server.join().unwrap().len(), 3);

        let (url, server) = scripted_server(vec![
            required_discovery(),
            r#"{"success":true,"data":{"sid":""}}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        assert!(matches!(
            client.login("alice", "password", None),
            Err(Error::InvalidResponse { .. })
        ));
        assert_eq!(server.join().unwrap().len(), 2);

        let (url, server) = scripted_server(vec![required_discovery()]);
        let mut client = connect_test_client(url);
        let auth = client.apis.get_mut("SYNO.API.Auth").unwrap();
        auth.min_version = 1;
        auth.max_version = 2;
        assert!(matches!(
            client.login("alice", "password", None),
            Err(Error::UnsupportedApiVersion { .. })
        ));
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn tls_configuration_and_probe_failures_keep_diagnostics_bounded() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let missing = std::env::temp_dir().join(format!("missing-sdsync-ca-{nonce}.pem"));
        let options = |path| ClientOptions {
            base_url: "https://files.example.test".to_owned(),
            allow_http: false,
            accept_invalid_certs: false,
            ca_certificate: Some(path),
            connect_timeout: Duration::from_secs(1),
            request_timeout: Duration::from_secs(1),
            retries: 0,
        };
        assert!(
            matches!(ApiClient::connect(&options(missing.clone())), Err(Error::FileIo { path, .. }) if path == missing)
        );
        let invalid = std::env::temp_dir().join(format!("invalid-sdsync-ca-{nonce}.pem"));
        fs::write(
            &invalid,
            b"-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        // reqwest defers certificate parsing, so a PEM block with an unusable payload is caught
        // when the TLS client is built rather than when the file is read. Either way the client
        // must not come up with an unverifiable trust anchor.
        let Err(error) = ApiClient::connect(&options(invalid.clone())) else {
            panic!("an unparsable CA certificate must never produce a client");
        };
        let Error::Http { operation, .. } = &error else {
            panic!("expected a TLS setup failure, got {error}");
        };
        assert_eq!(operation, "building HTTP client");
        fs::remove_file(invalid).unwrap();

        // A file that parses cleanly but yields no certificate is the dangerous case: the
        // operator asked for a pinned CA and would otherwise get one that was never added.
        for (label, contents) in [
            ("empty", &b""[..]),
            ("textual", &b"this file is not a certificate\n"[..]),
            (
                "key-only",
                &b"-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEIA==\n-----END PRIVATE KEY-----\n"[..],
            ),
        ] {
            let path = std::env::temp_dir().join(format!("{label}-sdsync-ca-{nonce}.pem"));
            fs::write(&path, contents).unwrap();
            let Err(error) = ApiClient::connect(&options(path.clone())) else {
                panic!("a {label} CA file must never produce a client");
            };
            let Error::Message(message) = &error else {
                panic!("expected a rejected CA file, got {error}");
            };
            assert_eq!(
                *message,
                format!(
                    "CA certificate file {path:?} contains no certificate; --ca-certificate must name a PEM file with at least one CERTIFICATE block"
                )
            );
            assert!(
                message.contains(&format!("{path:?}")),
                "the rejected CA path must be named: {message}"
            );
            fs::remove_file(&path).unwrap();
        }

        let root = RemoteRoot::parse("/share/root").unwrap();
        let mut report = initial_write_probe_report(
            &root,
            "/share/root/probe".to_owned(),
            1,
            ContentMd5::from_bytes([0_u8; 16]),
            0,
            false,
        );
        report.leftover_remote_probe_path = Some("/share/root/probe".to_owned());
        let failure = WriteProbeFailure {
            cause: Error::Cancelled,
            cleanup_error: Some(Error::Message("cleanup failed".to_owned())),
            report,
        };
        let rendered = failure.to_string();
        assert!(rendered.contains("operation cancelled"));
        assert!(rendered.contains("cleanup also failed"));
        assert!(rendered.contains("leftover probe path"));
        assert_eq!(
            std::error::Error::source(&failure).unwrap().to_string(),
            "operation cancelled"
        );
    }

    #[test]
    fn operator_diagnostics_distinguish_proxy_auth_and_storage_failures() {
        assert!(http_status_hint(StatusCode::FOUND, b"").contains("redirects are disabled"));
        assert!(http_status_hint(StatusCode::PAYLOAD_TOO_LARGE, b"").contains("body-size limit"));
        assert!(http_status_hint(StatusCode::BAD_GATEWAY, b"").contains("could not reach"));
        assert!(http_status_hint(StatusCode::GATEWAY_TIMEOUT, b"").contains("timed out"));
        assert_eq!(
            http_status_hint(StatusCode::BAD_REQUEST, b""),
            "empty response body"
        );
        assert_eq!(
            http_status_hint(StatusCode::BAD_REQUEST, b"bad\nbody"),
            "bad\\nbody"
        );
        assert!(looks_like_html(b"  <!DOCTYPE HTML><title>proxy</title>"));
        assert!(!looks_like_html(b"{\"success\":false}"));

        for (api, code, expected) in [
            ("SYNO.API.Auth", 400, "password is incorrect"),
            ("SYNO.API.Auth", 403, "OTP is required"),
            ("SYNO.API.Auth", 407, "source IP is blocked"),
            ("SYNO.API.Auth", 410, "must be changed"),
            ("SYNO.FileStation.List", 106, "session timed out"),
            ("SYNO.FileStation.List", 150, "reverse-proxy routing"),
            ("SYNO.FileStation.List", 408, "does not exist"),
            ("SYNO.FileStation.List", 415, "quota"),
            ("SYNO.FileStation.List", 418, "illegal remote name"),
            ("SYNO.FileStation.Delete", 900, "delete failed"),
            (
                "SYNO.FileStation.CreateFolder",
                1100,
                "folder creation failed",
            ),
            ("SYNO.FileStation.Upload", 1800, "Content-Length"),
            ("SYNO.FileStation.Upload", 1805, "overwrite/skip policy"),
        ] {
            assert!(api_error_description(api, code).unwrap().contains(expected));
        }
        assert!(api_error_description("SYNO.API.Auth", 9999).is_none());
        assert!(api_error_description("SYNO.FileStation.List", 9999).is_none());
    }

    #[test]
    fn authenticated_responses_never_echo_raw_server_content() {
        let session_marker = "reflected-secret-sid-and-synotoken";

        let status_error = decode_scripted_error(
            StatusCode::BAD_GATEWAY,
            format!("proxy reflected _sid={session_marker}&SynoToken={session_marker}"),
            "SYNO.FileStation.List",
            "list",
        );
        let rendered = rendered_error(&status_error);
        assert!(rendered.contains("HTTP 502 Bad Gateway"));
        // The fixed proxy hint carries nothing from the response, so it survives (ADV3-P-8).
        assert!(rendered.contains(BAD_GATEWAY_HINT), "{rendered}");
        assert!(!rendered.contains(session_marker));

        // A status with no fixed hint still withholds the body.
        let unhinted = decode_scripted_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("proxy reflected _sid={session_marker}"),
            "SYNO.FileStation.List",
            "list",
        );
        let rendered = rendered_error(&unhinted);
        assert!(rendered.contains("authenticated API response body withheld"));
        assert!(!rendered.contains(session_marker));

        let malformed_error = decode_scripted_error(
            StatusCode::OK,
            format!("<html>reflected {session_marker}</html>"),
            "SYNO.FileStation.Upload",
            "upload",
        );
        let rendered = rendered_error(&malformed_error);
        assert!(rendered.contains("authenticated API response body withheld"));
        assert!(rendered.contains("proxy returned HTML"));
        assert!(!rendered.contains(session_marker));

        let api_error = decode_scripted_error(
            StatusCode::OK,
            serde_json::json!({
                "success": false,
                "error": {"code": 900, "errors": {"reflected": session_marker}}
            })
            .to_string(),
            "SYNO.FileStation.Delete",
            "delete",
        );
        let rendered = rendered_error(&api_error);
        assert!(rendered.contains("code 900: delete failed"));
        assert!(!rendered.contains(session_marker));
        assert!(matches!(api_error, Error::Api { details, .. } if details.is_empty()));
    }

    #[test]
    fn authentication_is_redacted_while_discovery_keeps_safe_route_diagnostics() {
        let password_marker = "reflected-password-marker";
        let auth_error = decode_scripted_error(
            StatusCode::OK,
            format!("<html>passwd={password_marker}&otp_code=654321</html>"),
            "SYNO.API.Auth",
            "login",
        );
        let rendered = rendered_error(&auth_error);
        assert!(rendered.contains("authentication response body withheld"));
        assert!(rendered.contains("proxy returned HTML"));
        assert!(!rendered.contains(password_marker));
        assert!(!rendered.contains("654321"));

        let discovery_marker = "safe-unauthenticated-route-diagnostic";
        let discovery_error = decode_scripted_error(
            StatusCode::OK,
            format!("<html>{discovery_marker}</html>"),
            "SYNO.API.Info",
            "query",
        );
        let rendered = rendered_error(&discovery_error);
        assert!(rendered.contains(discovery_marker));
        assert!(rendered.contains("proxy returned HTML"));
    }

    #[test]
    fn observed_reader_reports_bytes_and_can_cancel() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        let observer: UploadObserver = Arc::new(move |event| {
            captured.lock().unwrap().push(event);
            true
        });
        let mut reader = ObservedReader {
            inner: std::io::Cursor::new(b"payload"),
            observer: Some(observer),
            cancelled: Arc::new(AtomicBool::new(false)),
            throttle: None,
            cancellation: CancellationToken::default(),
            streamed: None,
            source_guard: None,
            retired: None,
        };
        let mut output = Vec::new();
        reader.read_to_end(&mut output).unwrap();
        assert_eq!(output, b"payload");
        assert_eq!(
            events.lock().unwrap().as_slice(),
            &[UploadTransferEvent::Advanced { bytes: 7 }]
        );

        let observer: UploadObserver = Arc::new(|_| false);
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut reader = ObservedReader {
            inner: std::io::Cursor::new(b"cancel"),
            observer: Some(observer),
            cancelled: Arc::clone(&cancelled),
            throttle: None,
            cancellation: CancellationToken::default(),
            streamed: None,
            source_guard: None,
            retired: None,
        };
        let error = reader.read(&mut [0_u8; 8]).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        assert!(cancelled.load(Ordering::Acquire));

        let wrapped = Err(Error::Message(
            "reqwest wrapped the interrupted body read".to_owned(),
        ));
        assert!(matches!(
            prioritize_observer_cancellation(&cancelled, wrapped),
            Err(Error::Cancelled)
        ));
    }

    fn rate(bytes_per_second: u64) -> NonZeroU64 {
        NonZeroU64::new(bytes_per_second).expect("test rates are non-zero")
    }

    /// The bucket is a pure function of the instants it is handed, so its whole behaviour is
    /// pinned here without waiting on a real clock.
    #[test]
    fn a_token_bucket_starts_full_and_refills_at_the_configured_rate() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(rate(1000), start);

        // It opens holding one second of traffic and hands that burst over in one grant.
        assert_eq!(bucket.take(1000, start), RateGrant::Ready(1000));
        // Drained, it quotes the wait for a whole chunk rather than granting nothing.
        assert_eq!(
            bucket.take(1000, start),
            RateGrant::Wait(Duration::from_secs(1))
        );
        // Half a second of refill affords exactly half the chunk.
        assert_eq!(
            bucket.take(1000, start + Duration::from_millis(500)),
            RateGrant::Ready(500)
        );
        // An idle minute does not bank a minute of credit: refill stops at the burst size.
        assert_eq!(
            bucket.take(4000, start + Duration::from_secs(60)),
            RateGrant::Ready(1000)
        );
    }

    /// The wait a starved reader is quoted is what bounds how long it sleeps between
    /// cancellation checks, so it must never scale with the size of the read.
    #[test]
    fn a_token_bucket_never_queues_a_reader_for_more_than_one_burst() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(rate(4), start);

        assert_eq!(bucket.take(u64::MAX, start), RateGrant::Ready(4));
        assert_eq!(
            bucket.take(u64::MAX, start),
            RateGrant::Wait(Duration::from_secs(1))
        );
        // A partial refill is credited to the byte instead of being rounded away.
        let quarter = start + Duration::from_millis(250);
        assert_eq!(bucket.take(2, quarter), RateGrant::Ready(1));
        assert_eq!(
            bucket.take(2, quarter),
            RateGrant::Wait(Duration::from_millis(500))
        );
        // A clock that fails to advance must not mint credit out of nothing.
        assert_eq!(
            bucket.take(2, start),
            RateGrant::Wait(Duration::from_millis(500))
        );
        // An empty read never waits.
        assert_eq!(bucket.take(0, quarter), RateGrant::Ready(0));
    }

    #[test]
    fn an_absent_or_zero_rate_leaves_uploads_unlimited() {
        assert!(upload_rate_bucket(None).is_none());
        assert!(upload_rate_bucket(Some(0)).is_none());
        assert!(upload_rate_bucket(Some(1)).is_some());
        assert!(upload_throttle(None, &CancellationToken::default()).is_none());
    }

    /// The budget has to be shared by the worker clones, not handed out per clone -- otherwise
    /// `--jobs` would quietly multiply the limit instead of dividing it.
    #[test]
    fn worker_clones_report_and_share_one_budget() {
        let client = ApiClient {
            http: crate::blocking_client_builder()
                .expect("ring provider installs")
                .build()
                .expect("client builds"),
            download_http: crate::async_client_builder()
                .expect("ring provider installs")
                .build()
                .expect("client builds"),
            upload_http: crate::async_client_builder()
                .expect("ring provider installs")
                .build()
                .expect("client builds"),
            base: Url::parse("https://files.example.test/webapi/").unwrap(),
            apis: HashMap::new(),
            session: Arc::new(RwLock::new(None)),
            reauthenticator: None,
            reauthentication: Arc::new(Mutex::new(ReauthenticationLedger::new(Instant::now()))),
            retries: 0,
            control_timeout: Duration::from_secs(1),
            control_deadline: None,
            upload_timeout: Duration::from_secs(1),
            operation_timeout: Duration::from_secs(1),
            upload_rate_limit: None,
            cancellation: CancellationToken::default(),
            observer: None,
            remote_mtime_unhonoured: Arc::new(AtomicUsize::new(0)),
            md5_tasks: Arc::new(TaskGate::new(REMOTE_MD5_CONCURRENCY)),
            counters: Arc::new(ClientCounters::default()),
            forward_proxy: None,
            floor: Arc::new(RequestFloor::new()),
        };
        assert_eq!(client.max_upload_rate(), None);

        let limited = client.clone().with_max_upload_rate(Some(4096));
        assert_eq!(limited.max_upload_rate(), Some(4096));
        // A zero rate is not a limit of zero, it is no limit at all.
        assert_eq!(
            limited
                .clone()
                .with_max_upload_rate(Some(0))
                .max_upload_rate(),
            None
        );

        // Spending the budget through one clone must leave nothing for the other.
        let worker = limited.clone();
        let budget = limited.upload_rate_limit.clone().unwrap();
        let worker_budget = worker.upload_rate_limit.clone().unwrap();
        assert!(Arc::ptr_eq(&budget, &worker_budget));
        let now = Instant::now();
        assert_eq!(
            budget.lock().unwrap().take(4096, now),
            RateGrant::Ready(4096)
        );
        assert_eq!(
            worker_budget.lock().unwrap().take(4096, now),
            RateGrant::Wait(Duration::from_secs(1)),
            "a clone must draw on the same drained budget, not a fresh one"
        );
    }

    fn throttled_reader(
        payload: &[u8],
        bytes_per_second: Option<u64>,
        cancellation: &CancellationToken,
        cancelled: &Arc<AtomicBool>,
    ) -> ObservedReader<std::io::Cursor<Vec<u8>>> {
        let bucket = upload_rate_bucket(bytes_per_second);
        ObservedReader {
            inner: std::io::Cursor::new(payload.to_vec()),
            observer: None,
            cancelled: Arc::clone(cancelled),
            throttle: upload_throttle(bucket.as_ref(), cancellation),
            cancellation: cancellation.clone(),
            streamed: None,
            source_guard: None,
            retired: None,
        }
    }

    /// The regression that matters most: with no limit configured the reader must behave
    /// exactly as it always has -- full-buffer reads, byte-identical payload.
    #[test]
    fn an_unlimited_observed_reader_is_unchanged_by_the_rate_limiter() {
        let payload: Vec<u8> = (0..64_u32 * 1024).map(|index| index as u8).collect();
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut reader =
            throttled_reader(&payload, None, &CancellationToken::default(), &cancelled);

        // The first read fills the whole buffer: nothing shortens it.
        let mut window = [0_u8; 4096];
        assert_eq!(reader.read(&mut window).unwrap(), window.len());
        assert_eq!(window.as_slice(), &payload[..window.len()]);

        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert_eq!(rest.as_slice(), &payload[window.len()..]);
        assert!(!cancelled.load(Ordering::Acquire));
    }

    /// A limit that the opening burst already covers must change the bytes not at all -- only
    /// the pace at which they are handed over.
    #[test]
    fn a_throttled_reader_delivers_the_same_bytes_as_an_unlimited_one() {
        let payload: Vec<u8> = (0..64_u32 * 1024).map(|index| index as u8).collect();
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut reader = throttled_reader(
            &payload,
            Some(1024 * 1024),
            &CancellationToken::default(),
            &cancelled,
        );

        let mut delivered = Vec::new();
        reader.read_to_end(&mut delivered).unwrap();
        assert_eq!(delivered, payload);
        assert!(!cancelled.load(Ordering::Acquire));
    }

    /// A reader that outruns the budget waits for refill and then continues, rather than
    /// reporting a short read as end of file.
    #[test]
    fn a_throttled_reader_waits_for_refill_and_then_continues() {
        let payload = vec![9_u8; 4096];
        let cancelled = Arc::new(AtomicBool::new(false));
        // One kilobyte per second: one millisecond of refill buys one byte.
        let mut reader = throttled_reader(
            &payload,
            Some(1000),
            &CancellationToken::default(),
            &cancelled,
        );

        // The opening burst is exactly one second of traffic, however large the buffer.
        let mut window = [0_u8; 4096];
        assert_eq!(reader.read(&mut window).unwrap(), 1000);

        // The budget is spent, so this read can only be served after a real wait.
        let mut next = [0_u8; 4];
        let count = reader.read(&mut next).unwrap();
        assert!(
            (1..=next.len()).contains(&count),
            "a waiting reader must return bytes, not end of file: {count}"
        );
        assert!(next[..count].iter().all(|byte| *byte == 9));
    }

    /// Throttling must not blunt cancellation: a reader parked on the bucket has to notice the
    /// token and surface the same interruption an unthrottled reader does.
    #[test]
    fn a_throttled_reader_is_interrupted_promptly_by_cancellation() {
        // A waiting reader re-checks the token at least this often, so a limit can never park
        // a cancelled transfer behind one long sleep.
        assert!(RATE_LIMIT_POLL_INTERVAL <= Duration::from_millis(50));

        let cancellation = CancellationToken::default();
        let cancelled = Arc::new(AtomicBool::new(false));
        // One byte per second: after the opening byte every read has to wait.
        let mut reader = throttled_reader(&[7_u8; 64], Some(1), &cancellation, &cancelled);
        assert_eq!(reader.read(&mut [0_u8; 64]).unwrap(), 1);

        let signal = cancellation.clone();
        let canceller = thread::spawn(move || signal.cancel());
        let error = reader
            .read(&mut [0_u8; 64])
            .expect_err("a cancelled transfer must not keep waiting on the bucket");
        canceller.join().unwrap();

        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        // The interruption has to reach the caller as a cancellation, not as a transport error.
        assert!(cancelled.load(Ordering::Acquire));
        assert!(matches!(
            prioritize_observer_cancellation(&cancelled, Ok(())),
            Err(Error::Cancelled)
        ));
    }

    #[test]
    fn endpoint_preserves_reverse_proxy_prefix() {
        let base = normalize_base_url("https://files.example.test/nas", false).unwrap();
        assert_eq!(
            endpoint_url(&base, "entry.cgi").unwrap().as_str(),
            "https://files.example.test/nas/webapi/entry.cgi"
        );
        let root = normalize_base_url("https://files.example.test", false).unwrap();
        assert_eq!(
            endpoint_url(&root, "FileStation/file_share.cgi")
                .unwrap()
                .as_str(),
            "https://files.example.test/webapi/FileStation/file_share.cgi"
        );
        let encoded = normalize_base_url("https://files.example.test/nas%20one", false).unwrap();
        assert_eq!(
            endpoint_url(&encoded, "entry.cgi").unwrap().as_str(),
            "https://files.example.test/nas%20one/webapi/entry.cgi"
        );
    }

    #[test]
    fn endpoint_rejects_discovery_escape() {
        let base = normalize_base_url("https://files.example.test/nas/", false).unwrap();
        for path in [
            "/entry.cgi",
            "../entry.cgi",
            "https://evil.test/x",
            "x?secret=1",
        ] {
            assert!(endpoint_url(&base, path).is_err(), "{path}");
        }
    }

    #[test]
    fn url_security_defaults_are_strict() {
        assert!(normalize_base_url("http://nas.test", false).is_err());
        assert!(normalize_base_url("http://nas.test", true).is_ok());
        assert!(normalize_base_url("https://user:pass@nas.test", false).is_err());
        assert!(normalize_base_url("https://nas.test/?x=1", false).is_err());
    }

    #[test]
    fn session_headers_are_exact_sensitive_and_injection_safe() {
        let session = Session {
            sid: Zeroizing::new("sid-with_-safe.characters".to_owned()),
            syno_token: Some(Zeroizing::new("token-with.+/=".to_owned())),
        };
        let headers = session.request_headers().unwrap();
        assert_eq!(
            headers.cookie.to_str().unwrap(),
            "id=sid-with_-safe.characters"
        );
        assert_eq!(
            headers.syno_token.as_ref().unwrap().to_str().unwrap(),
            "token-with.+/="
        );
        assert!(headers.cookie.is_sensitive());
        assert!(headers.syno_token.as_ref().unwrap().is_sensitive());
        let rendered = format!(
            "{:?}{:?}",
            headers.cookie,
            headers.syno_token.as_ref().unwrap()
        );
        assert!(!rendered.contains("sid-with"));
        assert!(!rendered.contains("token-with"));

        for sid in [
            "sid; forged=value",
            "sid,forged",
            "sid\\forged",
            "sid\r\nX-Forged: value",
        ] {
            let invalid = Session {
                sid: Zeroizing::new(sid.to_owned()),
                syno_token: None,
            };
            let error = invalid
                .request_headers()
                .err()
                .expect("unsafe SID must be rejected");
            let rendered = format!("{error:?}");
            assert!(rendered.contains("cannot be used safely"));
            assert!(!rendered.contains(sid));
        }

        let invalid_token = Session {
            sid: Zeroizing::new("safe-sid".to_owned()),
            syno_token: Some(Zeroizing::new("token\r\nX-Forged: value".to_owned())),
        };
        let error = invalid_token
            .request_headers()
            .err()
            .expect("unsafe SynoToken must be rejected");
        let rendered = format!("{error:?}");
        assert!(rendered.contains("cannot be used safely"));
        assert!(!rendered.contains("X-Forged"));
    }

    #[test]
    fn control_requests_are_capped_below_long_upload_timeouts() {
        assert_eq!(
            control_request_timeout(Duration::from_secs(7_200)),
            Duration::from_secs(10)
        );
        assert_eq!(
            control_request_timeout(Duration::from_secs(2)),
            Duration::from_secs(2)
        );
        assert_eq!(STOP_REQUEST_TIMEOUT, Duration::from_secs(3));
    }

    #[test]
    fn live_metadata_snapshot_rejects_a_replaced_file_without_retry() {
        let responses = vec![
            required_discovery(),
            r#"{"success":true,"data":{"sid":"secret-sid"}}"#.to_owned(),
            r#"{"success":true,"data":{"files":[{"path":"/share/root/file.bin","name":"file.bin","isdir":false,"additional":{"size":9,"time":{"mtime":123}}}]}}"#.to_owned(),
            r#"{"success":true}"#.to_owned(),
        ];
        let (url, server) = scripted_server(responses);
        let mut client = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 3,
        })
        .unwrap();
        client.login("mirror-user", "password", None).unwrap();

        let error = client
            .verify_remote_metadata_snapshot(
                "/share/root/file.bin",
                EntryKind::File,
                8,
                123,
                true,
                &CancellationToken::default(),
            )
            .unwrap_err();
        assert!(
            matches!(error, Error::RemoteSnapshotChanged(path) if path == "/share/root/file.bin")
        );
        client.logout().unwrap();

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 4);
        let metadata_probe = String::from_utf8_lossy(&requests[2].body);
        assert!(metadata_probe.contains("method=getinfo"));
        assert!(metadata_probe.contains("%2Fshare%2Froot%2Ffile.bin"));
    }

    #[test]
    fn destination_permission_checks_the_exact_existing_root_without_mutation() {
        let responses = vec![
            required_discovery(),
            r#"{"success":true,"data":{"sid":"secret-sid","synotoken":"csrf-secret"}}"#.to_owned(),
            getinfo_directories(&["/share", "/share/restricted"]),
            r#"{"success":true}"#.to_owned(),
            r#"{"success":true}"#.to_owned(),
        ];
        let (url, server) = scripted_server(responses);
        let mut client = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        })
        .unwrap();
        client.login("mirror-user", "password", None).unwrap();

        let check = client
            .verify_destination_writable(&RemoteRoot::parse("/share/restricted").unwrap())
            .unwrap();
        assert_eq!(
            check,
            DestinationWriteCheck {
                checked_directory: "/share/restricted".to_owned(),
                destination_exists: true,
            }
        );
        client.logout().unwrap();

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 5);
        assert!(
            requests.iter().all(|request| {
                request.request_line == "POST /prefix/webapi/entry.cgi HTTP/1.1"
            })
        );
        let permission = String::from_utf8_lossy(&requests[3].body);
        assert!(permission.contains("api=SYNO.FileStation.CheckPermission"));
        assert!(permission.contains("version=3"));
        assert!(permission.contains("method=write"));
        assert!(permission.contains("path=%22%2Fshare%2Frestricted%22"));
        assert!(permission.contains("filename=%22.synology-drive-sync-write-check-"));
        assert!(permission.contains("create_only=true"));
        assert!(!permission.contains("list_share"));
    }

    #[test]
    fn destination_permission_rejects_a_mounted_ancestor_before_the_write_check() {
        let responses = vec![
            required_discovery(),
            r#"{"success":true,"data":{"sid":"secret-sid"}}"#.to_owned(),
            getinfo_combined(&[
                r#"{"success":true,"data":{"files":[{"path":"/share","name":"share","isdir":true,"additional":{"mount_point_type":"cifs"}}]}}"#.to_owned(),
                getinfo_absent("/share/nested"),
                getinfo_absent("/share/nested/destination"),
            ]),
            r#"{"success":true}"#.to_owned(),
        ];
        let (url, server) = scripted_server(responses);
        let mut client = connect_test_client(url);
        client.login("mirror-user", "password", None).unwrap();
        assert!(matches!(
            client.verify_destination_writable(
                &RemoteRoot::parse("/share/nested/destination").unwrap()
            ),
            Err(Error::RemoteMountRoot { path, mount_type })
                if path == "/share" && mount_type == "cifs"
        ));
        client.logout().unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(
            requests.iter().all(|request| {
                !String::from_utf8_lossy(&request.body).contains("method=write")
            })
        );
    }

    #[test]
    fn missing_destination_checks_first_missing_child_at_nearest_existing_ancestor() {
        let responses = vec![
            required_discovery(),
            r#"{"success":true,"data":{"sid":"secret-sid"}}"#.to_owned(),
            getinfo_combined(&[
                getinfo_directories(&["/share", "/share/team"]),
                getinfo_absent("/share/team/new"),
                getinfo_absent("/share/team/new/deeper"),
            ]),
            r#"{"success":true}"#.to_owned(),
            r#"{"success":true}"#.to_owned(),
        ];
        let (url, server) = scripted_server(responses);
        let mut client = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        })
        .unwrap();
        client.login("mirror-user", "password", None).unwrap();

        let check = client
            .verify_destination_writable(&RemoteRoot::parse("/share/team/new/deeper").unwrap())
            .unwrap();
        assert_eq!(
            check,
            DestinationWriteCheck {
                checked_directory: "/share/team".to_owned(),
                destination_exists: false,
            }
        );
        client.logout().unwrap();

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 5);
        let missing_probe = String::from_utf8_lossy(&requests[2].body);
        assert!(missing_probe.contains("method=getinfo"));
        assert!(missing_probe.contains("%2Fshare%2Fteam%2Fnew"));
        let permission = String::from_utf8_lossy(&requests[3].body);
        assert!(permission.contains("api=SYNO.FileStation.CheckPermission"));
        assert!(permission.contains("path=%22%2Fshare%2Fteam%22"));
        assert!(permission.contains("filename=%22new%22"));
        assert!(permission.contains("create_only=true"));
        // The ancestors are read in one request, but no write check is ever aimed below the
        // first missing component.
        assert!(requests.iter().all(|request| {
            let body = String::from_utf8_lossy(&request.body);
            !body.contains("method=write") || !body.contains("new%2Fdeeper")
        }));
    }

    #[test]
    fn destination_permission_denial_is_redacted_and_never_falls_back_to_share_access() {
        let reflected_marker = "reflected-session-or-proxy-secret";
        let responses = vec![
            required_discovery(),
            r#"{"success":true,"data":{"sid":"secret-sid"}}"#.to_owned(),
            getinfo_directories(&["/share", "/share/restricted"]),
            serde_json::json!({
                "success": false,
                "error": {"code": 105, "errors": {"reflected": reflected_marker}}
            })
            .to_string(),
            r#"{"success":true}"#.to_owned(),
        ];
        let (url, server) = scripted_server(responses);
        let mut client = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        })
        .unwrap();
        client.login("mirror-user", "password", None).unwrap();

        let error = client
            .verify_destination_writable(&RemoteRoot::parse("/share/restricted").unwrap())
            .unwrap_err();
        let rendered = rendered_error(&error);
        assert!(rendered.contains("SYNO.FileStation.CheckPermission.write"));
        assert!(rendered.contains("code 105"));
        assert!(!rendered.contains(reflected_marker));
        assert!(matches!(error, Error::Api { details, .. } if details.is_empty()));
        client.logout().unwrap();

        let requests = server.join().unwrap();
        assert!(requests.iter().all(|request| {
            !String::from_utf8_lossy(&request.body).contains("method=list_share")
        }));
    }

    #[test]
    fn connection_requires_check_permission_v3_capability() {
        let discovery = serde_json::json!({
            "success": true,
            "data": {
                "SYNO.API.Auth": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7},
                "SYNO.FileStation.List": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CreateFolder": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.Upload": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2}
            }
        })
        .to_string();
        let (url, server) = scripted_server(vec![discovery]);
        let result = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        });
        assert!(
            matches!(result, Err(Error::MissingApi(api)) if api == "SYNO.FileStation.CheckPermission")
        );
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn disposable_write_probe_verifies_upload_copy_and_non_recursive_cleanup() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let probe_path = "/share/root/.synology-drive-sync-probe-test-success";
        let upload_path = format!("{probe_path}/{WRITE_PROBE_FILE_NAME}");
        let copy_directory = format!("{probe_path}/{WRITE_PROBE_COPY_DIRECTORY}");
        let copy_path = format!("{copy_directory}/{WRITE_PROBE_FILE_NAME}");
        let local = ProbeLocalFile::create(write_probe_fingerprint()).unwrap();
        let local_path = local.entry.full_path.clone();
        let size = local.entry.size;
        let mtime_seconds = local.entry.mtime_ms.div_euclid(1000);
        let digest = local.entry.content_md5.unwrap().to_string();
        let responses = vec![
            write_probe_discovery(true),
            r#"{"success":true,"data":{"sid":"secret-sid","synotoken":"csrf-secret"}}"#.to_owned(),
            getinfo_directory("/share"),
            getinfo_directory("/share/root"),
            r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            r#"{"success":true}"#.to_owned(),
            getinfo_directory(probe_path),
            r#"{"success":true,"data":{"total":0,"offset":0,"files":[]}}"#.to_owned(),
            r#"{"success":true}"#.to_owned(),
            getinfo_file(&upload_path, size, None),
            md5_of(WRITE_PROBE_PAYLOAD)[0].clone(),
            md5_of(WRITE_PROBE_PAYLOAD)[1].clone(),
            getinfo_file(&upload_path, size, None),
            scripted_binary_response(WRITE_PROBE_PAYLOAD),
            getinfo_file(&upload_path, size, Some(mtime_seconds)),
            r#"{"success":true}"#.to_owned(),
            getinfo_directory(&copy_directory),
            r#"{"success":true,"data":{"total":0,"offset":0,"files":[]}}"#.to_owned(),
            r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            r#"{"success":true,"data":{"taskid":"copy-task"}}"#.to_owned(),
            r#"{"success":true,"data":{"finished":true}}"#.to_owned(),
            getinfo_file(&copy_path, size, None),
            scripted_binary_response(WRITE_PROBE_PAYLOAD),
            getinfo_file(&copy_path, size, Some(mtime_seconds)),
            r#"{"success":true}"#.to_owned(),
            r#"{"success":true}"#.to_owned(),
            r#"{"success":true}"#.to_owned(),
            r#"{"success":true}"#.to_owned(),
            r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            r#"{"success":true}"#.to_owned(),
        ];
        let (url, server) = scripted_server(responses);
        let mut client = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        })
        .unwrap();
        client.login("mirror-user", "password", None).unwrap();

        let report = client
            .run_write_probe_with_local(
                &root,
                probe_path,
                &local.entry,
                &CancellationToken::default(),
            )
            .unwrap();
        assert_eq!(report.target_path, "/share/root");
        assert_eq!(report.probe_path, probe_path);
        assert!(report.target_verified);
        assert!(report.directory_created);
        assert!(report.upload_attempted);
        assert!(report.upload_verified);
        assert_eq!(report.uploaded_size, size);
        assert_eq!(report.uploaded_md5.to_string(), digest);
        assert_eq!(report.uploaded_mtime_seconds, mtime_seconds);
        assert!(report.server_copy_supported);
        assert!(report.server_copy_attempted);
        assert!(report.server_copy_verified);
        assert!(report.cleanup_completed);
        assert_eq!(report.leftover_remote_probe_path, None);
        client.logout().unwrap();
        drop(local);
        assert!(!local_path.exists());

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 30);
        for index in [5, 15] {
            let create = String::from_utf8_lossy(&requests[index].body);
            assert!(create.contains("api=SYNO.FileStation.CreateFolder"));
            assert!(create.contains("force_parent=false"));
        }
        let upload = &requests[8];
        assert!(find_bytes(&upload.body, b"name=\"overwrite\"").is_some());
        assert!(find_bytes(&upload.body, b"\r\n\r\nfalse\r\n").is_some());
        assert!(find_bytes(&upload.body, WRITE_PROBE_PAYLOAD).is_some());
        // The probe verifies its upload twice, deliberately: once the way a sync does, against
        // File Station's own MD5, and once by reading the bytes back. It is the only caller that
        // exercises the Download API, which sync's mirror-delete guards depend on and which this
        // probe declares required.
        let digest_start = String::from_utf8_lossy(&requests[10].body);
        assert!(digest_start.contains("api=SYNO.FileStation.MD5"));
        assert!(digest_start.contains("method=start"));
        let read_back = String::from_utf8_lossy(&requests[13].body);
        assert!(read_back.contains("api=SYNO.FileStation.Download"));
        let copy = String::from_utf8_lossy(&requests[19].body);
        assert!(copy.contains("api=SYNO.FileStation.CopyMove"));
        assert!(copy.contains("remove_src=false"));
        assert!(!copy.contains("overwrite"));
        for delete in &requests[24..=27] {
            let body = String::from_utf8_lossy(&delete.body);
            assert!(body.contains("api=SYNO.FileStation.Delete"));
            assert!(body.contains("recursive=false"));
        }
    }

    #[test]
    fn cancelled_write_probe_attempts_cleanup_and_surfaces_a_leftover_path() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let probe_path = "/share/root/.synology-drive-sync-probe-test-cancel";
        let copy_directory = format!("{probe_path}/{WRITE_PROBE_COPY_DIRECTORY}");
        let local = ProbeLocalFile::create(write_probe_fingerprint()).unwrap();
        let cancellation = CancellationToken::default();
        let cancel_before_create_response = cancellation.clone();
        let responses = vec![
            (StatusCode::OK, write_probe_discovery(false)),
            (
                StatusCode::OK,
                r#"{"success":true,"data":{"sid":"secret-sid"}}"#.to_owned(),
            ),
            (StatusCode::OK, getinfo_directory("/share")),
            (StatusCode::OK, getinfo_directory("/share/root")),
            (
                StatusCode::OK,
                r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            ),
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            (
                StatusCode::OK,
                r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            ),
            (
                StatusCode::OK,
                r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            ),
            (
                StatusCode::OK,
                r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            ),
            (
                StatusCode::OK,
                r#"{"success":false,"error":{"code":421}}"#.to_owned(),
            ),
            (StatusCode::OK, getinfo_directory(probe_path)),
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
        ];
        let (url, server) = scripted_server_with_status_hook(responses, move |index| {
            if index == 5 {
                cancel_before_create_response.cancel();
            }
        });
        let mut client = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        })
        .unwrap();
        client.login("mirror-user", "password", None).unwrap();

        let failure = client
            .run_write_probe_with_local(&root, probe_path, &local.entry, &cancellation)
            .unwrap_err();
        assert!(matches!(failure.cause, Error::Cancelled));
        assert!(matches!(
            failure.cleanup_error,
            Some(Error::Api { code: 421, .. })
        ));
        assert!(failure.report.target_verified);
        assert!(failure.report.directory_created);
        assert!(!failure.report.upload_attempted);
        assert!(!failure.report.cleanup_completed);
        assert_eq!(
            failure.report.leftover_remote_probe_path.as_deref(),
            Some(probe_path)
        );
        assert!(failure.to_string().contains(probe_path));
        client.logout().unwrap();

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 12);
        for (request, expected_path) in requests[6..=9].iter().zip([
            format!("{copy_directory}/{WRITE_PROBE_FILE_NAME}"),
            copy_directory,
            format!("{probe_path}/{WRITE_PROBE_FILE_NAME}"),
            probe_path.to_owned(),
        ]) {
            let body = String::from_utf8_lossy(&request.body);
            assert!(body.contains("api=SYNO.FileStation.Delete"));
            assert!(body.contains("recursive=false"));
            assert!(body.contains(&expected_path.replace('/', "%2F")));
        }
    }

    #[test]
    fn write_probe_refuses_an_absent_target_before_any_remote_mutation() {
        let root = RemoteRoot::parse("/share/missing").unwrap();
        let probe_path = "/share/missing/.synology-drive-sync-probe-test-missing";
        let local = ProbeLocalFile::create(write_probe_fingerprint()).unwrap();
        let responses = vec![
            write_probe_discovery(false),
            r#"{"success":true,"data":{"sid":"secret-sid"}}"#.to_owned(),
            getinfo_directory("/share"),
            r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            r#"{"success":true}"#.to_owned(),
        ];
        let (url, server) = scripted_server(responses);
        let mut client = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        })
        .unwrap();
        client.login("mirror-user", "password", None).unwrap();

        let failure = client
            .run_write_probe_with_local(
                &root,
                probe_path,
                &local.entry,
                &CancellationToken::default(),
            )
            .unwrap_err();
        assert!(failure.cause.to_string().contains("must already exist"));
        assert!(!failure.report.target_verified);
        assert!(!failure.report.directory_created);
        assert!(failure.report.cleanup_completed);
        assert_eq!(failure.report.leftover_remote_probe_path, None);
        client.logout().unwrap();

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 5);
        assert!(requests.iter().skip(1).all(|request| {
            let body = String::from_utf8_lossy(&request.body);
            !body.contains("SYNO.FileStation.CreateFolder")
                && !body.contains("SYNO.FileStation.Upload")
                && !body.contains("SYNO.FileStation.Delete")
        }));
    }

    #[test]
    fn full_flow_keeps_secrets_out_of_urls_and_streams_known_length_upload() {
        let discovery = serde_json::json!({
            "success": true,
            "data": {
                "SYNO.API.Auth": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7},
                "SYNO.FileStation.List": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2, "requestFormat": "JSON"},
                "SYNO.FileStation.CreateFolder": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2, "requestFormat": "JSON"},
                "SYNO.FileStation.Upload": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CheckPermission": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 3},
                "SYNO.FileStation.MD5": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.Download": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2}
            }
        })
        .to_string();
        let responses = vec![
            discovery,
            r#"{"success":false,"error":{"code":403,"errors":{"token":"challenge-secret","types":[{"type":"otp"}]}}}"#.to_owned(),
            r#"{"success":true,"data":{"sid":"secret-sid","synotoken":"csrf-secret"}}"#.to_owned(),
            r#"{"success":true,"data":{"shares":[{"path":"/share"}]}}"#.to_owned(),
            getinfo_combined(&[
                getinfo_directory("/share"),
                r#"{"success":true,"data":{"files":[{"path":"/share/root","name":"root","isdir":true,"additional":{"mount_point_type":""}}]}}"#.to_owned(),
            ]),
            r#"{"success":true,"data":{"total":2,"offset":0,"files":[{"path":"/share/root/a.txt","name":"a.txt","isdir":false,"additional":{"size":1,"time":{"mtime":1}}}]}}"#.to_owned(),
            r#"{"success":true,"data":{"total":2,"offset":1,"files":[{"path":"/share/root/b.txt","name":"b.txt","isdir":false,"additional":{"size":1,"time":{"mtime":1}}}]}}"#.to_owned(),
            r#"{"success":true}"#.to_owned(),
            r#"{"success":true,"data":{"files":[{"path":"/share/root/folder/upload.bin","name":"upload.bin","isdir":false,"additional":{"size":31}}]}}"#.to_owned(),
            r#"{"success":true,"data":{"taskid":"md5-task"}}"#.to_owned(),
            format!(
                r#"{{"success":true,"data":{{"finished":true,"md5":"{}"}}}}"#,
                ContentMd5::from_content(b"\0multipart payload\r\nwith binary")
            ),
            r#"{"success":true}"#.to_owned(),
        ];
        let (url, server) = scripted_server(responses);
        let mut client = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        })
        .unwrap();
        let error = client.login("mirror-user", "p@ss word", None).unwrap_err();
        assert_eq!(error.api_code(), Some(403));
        assert!(!format!("{error:?}").contains("challenge-secret"));
        client
            .login("mirror-user", "p@ss word", Some("123456"))
            .unwrap();

        let root = RemoteRoot::parse("/share/root").unwrap();
        client.verify_share_writable(&root).unwrap();
        let inventory = client
            .remote_inventory(&root, &IgnoreRules::none(), &CancellationToken::default())
            .unwrap();
        assert!(inventory.root_exists);
        assert_eq!(inventory.entries.len(), 2);

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("sdsync-upload-{nonce}.bin"));
        let payload = b"\0multipart payload\r\nwith binary";
        fs::write(&path, payload).unwrap();
        let metadata = fs::metadata(&path).unwrap();
        let mtime_ms = i64::try_from(
            metadata
                .modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();
        let local = LocalEntry {
            relative: "folder/upload.bin".to_owned(),
            full_path: path.clone(),
            kind: EntryKind::File,
            size: metadata.len(),
            mtime_ms,
            identity: Default::default(),
            times: Default::default(),
            content_md5: Some(ContentMd5::from_content(payload)),
        };
        client
            .upload(&local, "/share/root/folder/upload.bin")
            .unwrap();
        client.logout().unwrap();
        fs::remove_file(path).unwrap();

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 12);
        assert!(
            requests
                .iter()
                .all(|request| request.request_line == "POST /prefix/webapi/entry.cgi HTTP/1.1")
        );
        for request in &requests {
            assert!(!request.request_line.contains("p@ss"));
            assert!(!request.request_line.contains("123456"));
            assert!(!request.request_line.contains("secret-sid"));
            assert!(!request.request_line.contains("csrf-secret"));
        }

        let first_login = String::from_utf8_lossy(&requests[1].body);
        assert!(first_login.contains("passwd=p%40ss+word"));
        assert!(!first_login.contains("otp_code"));
        let otp_login = String::from_utf8_lossy(&requests[2].body);
        assert!(otp_login.contains("otp_code=123456"));
        let get_info = String::from_utf8_lossy(&requests[4].body);
        assert!(get_info.contains("method=getinfo"));
        assert!(get_info.contains("mount_point_type"));
        assert!(get_info.contains("%2Fshare%2Froot"));
        let list = String::from_utf8_lossy(&requests[5].body);
        assert!(list.contains("_sid=secret-sid"));
        assert!(list.contains("SynoToken=csrf-secret"));
        let second_page = String::from_utf8_lossy(&requests[6].body);
        assert!(second_page.contains("offset=1"));

        let upload = &requests[7];
        assert!(
            upload
                .headers
                .iter()
                .any(|(name, value)| name == "content-length"
                    && value.parse::<usize>().unwrap() == upload.body.len())
        );
        assert!(!upload.headers.iter().any(|(name, value)| {
            name == "transfer-encoding" && value.eq_ignore_ascii_case("chunked")
        }));
        let token_position = find_bytes(&upload.body, b"name=\"SynoToken\"").unwrap();
        let file_position = find_bytes(&upload.body, b"name=\"file\"").unwrap();
        let payload_position = find_bytes(&upload.body, payload).unwrap();
        assert!(token_position < file_position && file_position < payload_position);
        // Post-upload verification: the destination's size, then File Station's own MD5 of it.
        // Nothing downloads the file back -- see `verify_uploaded_content` for why an MD5 the
        // server computed is the right standard of proof for bytes this process just sent.
        let size_check = String::from_utf8_lossy(&requests[8].body);
        assert!(size_check.contains("method=getinfo"));
        assert!(size_check.contains("%2Fshare%2Froot%2Ffolder%2Fupload.bin"));
        let digest_start = String::from_utf8_lossy(&requests[9].body);
        assert!(digest_start.contains("SYNO.FileStation.MD5"));
        assert!(digest_start.contains("method=start"));
        assert!(digest_start.contains("%2Fshare%2Froot%2Ffolder%2Fupload.bin"));
        let digest_status = String::from_utf8_lossy(&requests[10].body);
        assert!(digest_status.contains("method=status"));
        assert!(
            !requests.iter().any(|request| {
                let body = String::from_utf8_lossy(&request.body);
                body.contains("api=SYNO.FileStation.Download")
            }),
            "an upload must not be verified by transferring it back"
        );
    }

    #[test]
    fn retryable_upload_response_is_reconciled_before_retransmission() {
        let discovery = serde_json::json!({
            "success": true,
            "data": {
                "SYNO.API.Auth": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7},
                "SYNO.FileStation.List": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CreateFolder": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.Upload": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CheckPermission": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 3},
                "SYNO.FileStation.MD5": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.Download": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2}
            }
        })
        .to_string();
        let responses = vec![
            (StatusCode::OK, discovery),
            (
                StatusCode::OK,
                r#"{"success":true,"data":{"sid":"secret-sid","synotoken":"csrf-secret"}}"#
                    .to_owned(),
            ),
            (StatusCode::BAD_GATEWAY, "temporary proxy failure".to_owned()),
            (
                StatusCode::OK,
                r#"{"success":true,"data":{"files":[{"path":"/share/root/abc.bin","name":"abc.bin","isdir":false,"additional":{"size":3}}]}}"#.to_owned(),
            ),
            (
                StatusCode::OK,
                r#"{"success":true,"data":{"taskid":"md5-task"}}"#.to_owned(),
            ),
            (
                StatusCode::OK,
                format!(
                    r#"{{"success":true,"data":{{"finished":true,"md5":"{}"}}}}"#,
                    ContentMd5::from_content(b"abc")
                ),
            ),
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
        ];
        let (url, server) = scripted_server_with_status(responses);
        let mut client = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 1,
        })
        .unwrap();
        client.login("mirror-user", "password", None).unwrap();

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("sdsync-reconcile-{nonce}.bin"));
        fs::write(&path, b"abc").unwrap();
        let metadata = fs::metadata(&path).unwrap();
        let local = LocalEntry {
            relative: "abc.bin".to_owned(),
            full_path: path.clone(),
            kind: EntryKind::File,
            size: 3,
            mtime_ms: i64::try_from(
                metadata
                    .modified()
                    .unwrap()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis(),
            )
            .unwrap(),
            identity: Default::default(),
            times: Default::default(),
            content_md5: Some(ContentMd5::from_content(b"abc")),
        };
        client.upload(&local, "/share/root/abc.bin").unwrap();
        client.logout().unwrap();
        fs::remove_file(path).unwrap();

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 7);
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.headers.iter().any(|(name, value)| {
                    name == "content-type" && value.starts_with("multipart/form-data")
                }))
                .count(),
            1
        );
        let probe = String::from_utf8_lossy(&requests[3].body);
        assert!(probe.contains("method=getinfo"));
        // The reconciliation that decides against re-transmitting asks the server for its own MD5
        // instead of pulling the file down to compute one. Re-transferring a file in order to find
        // out whether it needs re-transferring was the worst shape this check could have.
        let digest = String::from_utf8_lossy(&requests[4].body);
        assert!(digest.contains("api=SYNO.FileStation.MD5"));
        assert!(
            !requests.iter().any(|request| {
                String::from_utf8_lossy(&request.body).contains("api=SYNO.FileStation.Download")
            }),
            "reconciling a failed attempt must not transfer the file"
        );
    }

    #[test]
    fn server_copy_is_non_overwriting_and_destination_content_is_verified() {
        let discovery = serde_json::json!({
            "success": true,
            "data": {
                "SYNO.API.Auth": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7},
                "SYNO.FileStation.List": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CreateFolder": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.Upload": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CheckPermission": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 3},
                "SYNO.FileStation.MD5": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.Download": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CopyMove": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 3}
            }
        })
        .to_string();
        let responses = vec![
            discovery,
            r#"{"success":true,"data":{"sid":"secret-sid","synotoken":"csrf-secret"}}"#.to_owned(),
            r#"{"success":true,"data":{"taskid":"copy-task"}}"#.to_owned(),
            r#"{"success":true,"data":{"finished":true}}"#.to_owned(),
            r#"{"success":true,"data":{"files":[{"path":"/share/root/new/report.bin","name":"report.bin","isdir":false,"additional":{"size":3}}]}}"#.to_owned(),
            scripted_binary_response(b"abc"),
            r#"{"success":true}"#.to_owned(),
        ];
        let (url, server) = scripted_server(responses);
        let mut client = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        })
        .unwrap();
        client.login("mirror-user", "password", None).unwrap();
        client
            .copy_file_verified(
                &RemoteRoot::parse("/share/root").unwrap(),
                "/share/root/old/report.bin",
                "/share/root/new/report.bin",
                3,
                ContentMd5::from_content(b"abc"),
                &CancellationToken::default(),
            )
            .unwrap();
        client.logout().unwrap();

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 7);
        let copy_start = String::from_utf8_lossy(&requests[2].body);
        assert!(copy_start.contains("SYNO.FileStation.CopyMove"));
        assert!(copy_start.contains("remove_src=false"));
        assert!(!copy_start.contains("overwrite"));
        let size_check = String::from_utf8_lossy(&requests[4].body);
        assert!(size_check.contains("method=getinfo"));
        let download = String::from_utf8_lossy(&requests[5].body);
        assert!(download.contains("SYNO.FileStation.Download"));
        assert!(download.contains("%5B%22%2Fshare%2Froot%2Fnew%2Freport.bin%22%5D"));
    }

    #[test]
    fn delete_guard_rejects_root_escape_and_traversal() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        for path in [
            "/share/root",
            "/share/root/a/../outside",
            "/share/rooted/file",
            "/share/other/file",
        ] {
            assert!(validate_delete_target(&root, path).is_err(), "{path}");
        }
        assert!(validate_delete_target(&root, "/share/root/folder/file").is_ok());
    }

    #[test]
    fn refuses_a_mounted_remote_root() {
        let discovery = serde_json::json!({
            "success": true,
            "data": {
                "SYNO.API.Auth": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7},
                "SYNO.FileStation.List": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CreateFolder": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.Upload": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CheckPermission": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 3}
            }
        })
        .to_string();
        let responses = vec![
            discovery,
            r#"{"success":true,"data":{"sid":"sid"}}"#.to_owned(),
            getinfo_combined(&[
                getinfo_directory("/share"),
                r#"{"success":true,"data":{"files":[{"path":"/share/mounted","name":"mounted","isdir":true,"additional":{"mount_point_type":"cifs"}}]}}"#.to_owned(),
                getinfo_absent("/share/mounted/child"),
            ]),
        ];
        let (url, server) = scripted_server(responses);
        let mut client = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        })
        .unwrap();
        client.login("user", "password", None).unwrap();
        let error = client
            .remote_inventory(
                &RemoteRoot::parse("/share/mounted/child").unwrap(),
                &IgnoreRules::none(),
                &CancellationToken::default(),
            )
            .unwrap_err();
        assert!(matches!(error, Error::RemoteMountRoot { .. }));
        assert_eq!(server.join().unwrap().len(), 3);
    }

    /// Every mapped DSM code must render the exact operator-facing sentence, because that string
    /// is the whole contract a user has when a sync fails against a NAS they cannot inspect.
    #[test]
    fn dsm_error_codes_map_to_their_exact_operator_facing_descriptions() {
        for (code, expected) in [
            (400, "account does not exist or password is incorrect"),
            (401, "account is disabled"),
            (402, "account is not permitted to sign in"),
            (403, "two-factor OTP is required"),
            (404, "two-factor OTP is invalid or expired"),
            (406, "two-factor OTP is enforced"),
            (407, "source IP is blocked"),
            (408, "password has expired"),
            (409, "password has expired"),
            (410, "password must be changed"),
        ] {
            assert_eq!(
                api_error_description("SYNO.API.Auth", code),
                Some(expected),
                "SYNO.API.Auth code {code}"
            );
        }

        for (code, expected) in [
            (100, "unknown error"),
            (101, "missing API, method, or version parameter"),
            (102, "requested API does not exist"),
            (103, "requested method does not exist"),
            (104, "requested API version is unsupported"),
            (105, "session does not have permission"),
            (106, "session timed out; rerun to authenticate again"),
            (107, "session was interrupted by a duplicate login"),
            (119, "session is invalid; rerun to authenticate again"),
            (
                150,
                "request source IP differs from login IP; fix reverse-proxy routing",
            ),
            (400, "invalid file-operation parameter"),
            (402, "file subsystem is busy"),
            (407, "operation is not permitted"),
            (408, "remote file or directory does not exist"),
            (411, "remote filesystem is read-only"),
            (414, "remote item already exists"),
            (415, "disk quota exceeded"),
            (416, "no space left on the device"),
            (417, "remote input/output error"),
            (418, "illegal remote name or path"),
            (421, "remote resource is busy"),
            (900, "delete failed"),
            (1100, "folder creation failed"),
            (1101, "parent folder item-count limit exceeded"),
            (1800, "upload Content-Length is missing or mismatched"),
            (1801, "upload receive timeout"),
            (1802, "upload file part has no filename"),
            (1803, "upload was cancelled"),
            (1804, "file is too large for the destination filesystem"),
            (1805, "upload overwrite/skip policy is missing"),
        ] {
            assert_eq!(
                api_error_description("SYNO.FileStation.List", code),
                Some(expected),
                "File Station code {code}"
            );
        }

        // The two tables overlap numerically and must never be confused: 408 means an expired
        // password during authentication and a missing path everywhere else.
        assert_eq!(
            api_error_description("SYNO.API.Auth", 408),
            Some("password has expired")
        );
        assert_eq!(
            api_error_description("SYNO.FileStation.Delete", 408),
            Some("remote file or directory does not exist")
        );
        // Auth never falls through to the File Station table for codes it does not define.
        for code in [106, 119, 150, 414, 1100] {
            assert_eq!(
                api_error_description("SYNO.API.Auth", code),
                None,
                "SYNO.API.Auth must not borrow File Station code {code}"
            );
        }
        for api in ["SYNO.API.Auth", "SYNO.FileStation.Upload"] {
            assert_eq!(api_error_description(api, -1), None);
            assert_eq!(api_error_description(api, 0), None);
        }

        // Redirect refusal is a credential-safety guarantee: every redirect status must produce
        // the refusal hint rather than a reflected body.
        for status in [
            StatusCode::MOVED_PERMANENTLY,
            StatusCode::FOUND,
            StatusCode::SEE_OTHER,
            StatusCode::TEMPORARY_REDIRECT,
            StatusCode::PERMANENT_REDIRECT,
        ] {
            assert_eq!(
                http_status_hint(status, b"Location: https://attacker.example/"),
                "redirects are disabled to prevent credentials crossing origins; expose /webapi/* directly at the configured HTTPS URL",
                "status {status}"
            );
        }
        assert_eq!(
            http_status_hint(StatusCode::PAYLOAD_TOO_LARGE, b"ignored"),
            "request body is larger than the reverse proxy permits; raise its upload/body-size limit"
        );
        assert_eq!(
            http_status_hint(StatusCode::BAD_GATEWAY, b"ignored"),
            "reverse proxy could not reach the File Station backend"
        );
        assert_eq!(
            http_status_hint(StatusCode::GATEWAY_TIMEOUT, b"ignored"),
            "reverse proxy timed out; raise its send/read timeout for large uploads"
        );
        // Unmapped statuses fall back to a bounded, escaped snippet of the body.
        assert_eq!(
            http_status_hint(StatusCode::SERVICE_UNAVAILABLE, b"  maintenance\tmode  "),
            "maintenance\\tmode"
        );
        let long = vec![b'x'; 4096];
        assert_eq!(http_status_hint(StatusCode::IM_A_TEAPOT, &long).len(), 512);
    }

    #[test]
    fn connect_rejects_an_api_whose_advertised_range_excludes_the_required_version() {
        let discovery = serde_json::json!({
            "success": true,
            "data": {
                "SYNO.API.Auth": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7},
                "SYNO.FileStation.List": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CreateFolder": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.Upload": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CheckPermission": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2}
            }
        })
        .to_string();
        let (url, server) = scripted_server(vec![discovery]);
        let Err(error) = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        }) else {
            panic!("connect must reject an unsupported CheckPermission version range");
        };
        assert!(
            matches!(
                &error,
                Error::UnsupportedApiVersion { api, version: 3, min: 1, max: 2 }
                    if api == "SYNO.FileStation.CheckPermission"
            ),
            "unexpected error: {error}"
        );
        assert_eq!(
            error.to_string(),
            "required Synology API SYNO.FileStation.CheckPermission version 3 is not available (server offers 1..=2)"
        );
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn transport_failures_name_the_operation_and_stay_retryable() {
        let responses = vec![required_discovery(), login_response()];
        let (url, server) = scripted_server(responses);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        // The scripted server stops listening after its final response, so the next control
        // request cannot connect at all.
        server.join().unwrap();

        let error = client
            .verify_destination_writable(&RemoteRoot::parse("/share/root").unwrap())
            .unwrap_err();
        let Error::Http { operation, source } = &error else {
            panic!("expected a transport error, got {error}");
        };
        assert_eq!(operation, "SYNO.FileStation.List.getinfo");
        assert!(
            error.to_string().contains("SYNO.FileStation.List.getinfo"),
            "the reported failure must name the operation: {error}"
        );
        assert!(
            retryable(&error),
            "a failure to reach the NAS must remain retryable so a flapping proxy is retried: \
             {source:?}"
        );
    }

    /// A started MD5 task is server-side work. Every abandonment path must stop it, and a start
    /// response without a task ID must fail closed rather than poll a task that may not exist.
    #[test]
    fn md5_task_abandonment_always_stops_the_task_and_missing_ids_fail_closed() {
        let (url, server) = scripted_server(vec![
            write_probe_discovery(false),
            login_response(),
            r#"{"success":true}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let error = client
            .remote_content_md5("/share/file.bin", &CancellationToken::default())
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "unexpected response during SYNO.FileStation.MD5.start: successful response contained no task ID"
        );
        let requests = server.join().unwrap();
        assert_eq!(
            requests.len(),
            3,
            "no task exists, so nothing may be stopped"
        );

        // A failing status poll abandons the task, so it must be stopped before returning.
        let (url, server) = scripted_server(vec![
            write_probe_discovery(false),
            login_response(),
            task_start_response("failing-status-md5"),
            r#"{"success":false,"error":{"code":417}}"#.to_owned(),
            r#"{"success":true}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let error = client
            .remote_content_md5("/share/file.bin", &CancellationToken::default())
            .unwrap_err();
        assert!(
            matches!(error, Error::Api { code: 417, .. }),
            "unexpected error: {error}"
        );
        assert_eq!(
            error.to_string(),
            "Synology API SYNO.FileStation.MD5.status failed with code 417: remote input/output error"
        );
        let requests = server.join().unwrap();
        let stop = String::from_utf8_lossy(&requests[4].body);
        assert!(stop.contains("method=stop"));
        assert!(stop.contains("failing-status-md5"));

        // Cancelling while the poll loop is sleeping must also stop the task.
        let cancellation = CancellationToken::default();
        let cancel_before_status_response = cancellation.clone();
        let (url, server) = scripted_server_with_status_hook(
            vec![
                (StatusCode::OK, write_probe_discovery(false)),
                (StatusCode::OK, login_response()),
                (StatusCode::OK, task_start_response("sleeping-md5")),
                (
                    StatusCode::OK,
                    r#"{"success":true,"data":{"finished":false}}"#.to_owned(),
                ),
                (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            ],
            move |index| {
                if index == 3 {
                    cancel_before_status_response.cancel();
                }
            },
        );
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        assert!(matches!(
            client.remote_content_md5("/share/file.bin", &cancellation),
            Err(Error::Cancelled)
        ));
        let requests = server.join().unwrap();
        let stop = String::from_utf8_lossy(&requests[4].body);
        assert!(stop.contains("method=stop"));
        assert!(stop.contains("sleeping-md5"));
    }

    #[test]
    fn copy_start_without_a_task_id_fails_closed_and_cancellation_stops_the_task() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let (url, server) = scripted_server(vec![
            write_probe_discovery(true),
            login_response(),
            r#"{"success":true}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let error = client
            .copy_file_verified(
                &root,
                "/share/root/a/report.bin",
                "/share/root/b/report.bin",
                7,
                ContentMd5::from_bytes([1_u8; 16]),
                &CancellationToken::default(),
            )
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "unexpected response during SYNO.FileStation.CopyMove.start: successful response contained no task ID"
        );
        assert_eq!(server.join().unwrap().len(), 3);

        let cancellation = CancellationToken::default();
        let cancel_before_start_response = cancellation.clone();
        let (url, server) = scripted_server_with_status_hook(
            vec![
                (StatusCode::OK, write_probe_discovery(true)),
                (StatusCode::OK, login_response()),
                (StatusCode::OK, task_start_response("cancelled-copy")),
                (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            ],
            move |index| {
                if index == 2 {
                    cancel_before_start_response.cancel();
                }
            },
        );
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        assert!(matches!(
            client.copy_file_verified(
                &root,
                "/share/root/a/report.bin",
                "/share/root/b/report.bin",
                7,
                ContentMd5::from_bytes([1_u8; 16]),
                &cancellation,
            ),
            Err(Error::Cancelled)
        ));
        let requests = server.join().unwrap();
        let stop = String::from_utf8_lossy(&requests[3].body);
        assert!(stop.contains("method=stop"));
        assert!(stop.contains("cancelled-copy"));
    }

    #[test]
    fn share_and_destination_write_checks_fail_closed_without_mutating_the_nas() {
        let root = RemoteRoot::parse("/share/root").unwrap();

        // A successful envelope with no share list is not evidence of a writable share.
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            r#"{"success":true}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        assert_eq!(
            client.verify_share_writable(&root).unwrap_err().to_string(),
            "unexpected response during SYNO.FileStation.List.list_share: successful response contained no share list"
        );
        server.join().unwrap();

        // A share list that omits the configured share must name that share, not another one.
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            r#"{"success":true,"data":{"shares":[{"path":"/other"},{"path":"/shared"}]}}"#
                .to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let error = client.verify_share_writable(&root).unwrap_err();
        assert!(matches!(&error, Error::ShareNotWritable(share) if share == "share"));
        assert_eq!(
            error.to_string(),
            "DSM shared folder /share is unavailable or not writable by this account"
        );
        server.join().unwrap();

        // An ancestor that exists as a file is a configuration error, not a permission error.
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            getinfo_combined(&[
                getinfo_file("/share", 4, None),
                getinfo_absent("/share/root"),
            ]),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        assert_eq!(
            client
                .verify_destination_writable(&root)
                .unwrap_err()
                .to_string(),
            "remote destination ancestor /share exists but is not a directory"
        );
        server.join().unwrap();

        // Nothing exists at all: report the unavailable share rather than probing a missing tree.
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            getinfo_combined(&[getinfo_absent("/share"), getinfo_absent("/share/root")]),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        assert!(matches!(
            client.verify_destination_writable(&root),
            Err(Error::ShareNotWritable(ref share)) if share == "share"
        ));
        server.join().unwrap();

        // A non-"missing path" DSM failure is surfaced verbatim instead of being reinterpreted.
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            r#"{"success":false,"error":{"code":105}}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let error = client.verify_destination_writable(&root).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Synology API SYNO.FileStation.List.getinfo failed with code 105: session does not have permission"
        );
        server.join().unwrap();
    }

    #[test]
    fn remote_inventory_surfaces_non_missing_ancestor_failures() {
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            r#"{"success":false,"error":{"code":105}}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let error = client
            .remote_inventory(
                &RemoteRoot::parse("/share/root").unwrap(),
                &IgnoreRules::none(),
                &CancellationToken::default(),
            )
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Synology API SYNO.FileStation.List.getinfo failed with code 105: session does not have permission"
        );
        assert_eq!(server.join().unwrap().len(), 3);
    }

    #[test]
    fn upload_preflight_rejects_missing_resized_and_rewritten_sources() {
        let (url, server) = scripted_server(vec![required_discovery(), login_response()]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        server.join().unwrap();

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let missing = std::env::temp_dir().join(format!("sdsync-preflight-missing-{nonce}.bin"));
        let absent = LocalEntry {
            relative: "missing.bin".to_owned(),
            full_path: missing.clone(),
            kind: EntryKind::File,
            size: 3,
            mtime_ms: 0,
            identity: Default::default(),
            times: Default::default(),
            content_md5: None,
        };
        let error = client
            .preflight_upload_source(&absent, &CancellationToken::default())
            .unwrap_err();
        assert!(
            matches!(&error, Error::FileIo { path, .. } if *path == missing),
            "unexpected error: {error}"
        );

        let path = std::env::temp_dir().join(format!("sdsync-preflight-{nonce}.bin"));
        fs::write(&path, b"payload").unwrap();
        let metadata = fs::metadata(&path).unwrap();
        let mtime_ms = i64::try_from(
            metadata
                .modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();

        // A stale size in the planning snapshot means the file changed under us.
        let resized = LocalEntry {
            relative: "payload.bin".to_owned(),
            full_path: path.clone(),
            kind: EntryKind::File,
            size: metadata.len() + 1,
            mtime_ms,
            identity: Default::default(),
            times: Default::default(),
            content_md5: None,
        };
        assert!(matches!(
            client.preflight_upload_source(&resized, &CancellationToken::default()),
            Err(Error::SourceChanged(ref changed)) if *changed == path
        ));

        // Same size and mtime, different bytes: only the digest can catch this.
        let rewritten = LocalEntry {
            relative: "payload.bin".to_owned(),
            full_path: path.clone(),
            kind: EntryKind::File,
            size: metadata.len(),
            mtime_ms,
            identity: Default::default(),
            times: Default::default(),
            content_md5: Some(ContentMd5::from_bytes([0_u8; 16])),
        };
        assert!(matches!(
            client.preflight_upload_source(&rewritten, &CancellationToken::default()),
            Err(Error::SourceChanged(ref changed)) if *changed == path
        ));

        let unchanged = LocalEntry {
            relative: "payload.bin".to_owned(),
            full_path: path.clone(),
            kind: EntryKind::File,
            size: metadata.len(),
            mtime_ms,
            identity: Default::default(),
            times: Default::default(),
            content_md5: Some(ContentMd5::from_content(b"payload")),
        };
        client
            .preflight_upload_source(&unchanged, &CancellationToken::default())
            .unwrap();
        fs::remove_file(&path).unwrap();
    }

    fn write_probe_client(responses: Vec<String>) -> (ApiClient, JoinHandle<Vec<CapturedRequest>>) {
        let (url, server) = scripted_server(responses);
        let mut client = connect_test_client(url);
        client.login("probe-user", "password", None).unwrap();
        (client, server)
    }

    /// One refusal case: the responses that follow login, the total request count they should
    /// produce, and an assertion over the resulting probe failure cause.
    type ProbeRefusalCase = (Vec<String>, usize, Box<dyn Fn(&Error)>);

    /// The probe must prove its target is a real, unmounted directory and that its unique child
    /// name is free before it creates anything. Each refusal happens before the first mutation.
    #[test]
    fn write_probe_verifies_its_target_before_creating_anything() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let probe_path = "/share/root/.synology-drive-sync-probe-test-target";
        let local = ProbeLocalFile::create(write_probe_fingerprint()).unwrap();
        let cancellation = CancellationToken::default();

        let cases: Vec<ProbeRefusalCase> = vec![
            (
                vec![getinfo_file("/share", 4, None)],
                3,
                Box::new(|error: &Error| {
                    assert_eq!(
                        error.to_string(),
                        "write-probe target ancestor \"/share\" is not a directory"
                    );
                }),
            ),
            (
                vec![r#"{"success":false,"error":{"code":105}}"#.to_owned()],
                3,
                Box::new(|error: &Error| {
                    assert_eq!(
                        error.to_string(),
                        "Synology API SYNO.FileStation.List.getinfo failed with code 105: session does not have permission"
                    );
                }),
            ),
            (
                vec![
                    getinfo_directory("/share"),
                    r#"{"success":true,"data":{"files":[{"path":"/share/root","name":"root","isdir":true,"additional":{"mount_point_type":"nfs"}}]}}"#.to_owned(),
                ],
                4,
                Box::new(|error: &Error| {
                    assert!(
                        matches!(error, Error::RemoteMountRoot { path, mount_type }
                            if path == "/share/root" && mount_type == "nfs"),
                        "unexpected error: {error}"
                    );
                }),
            ),
            (
                vec![
                    getinfo_directory("/share"),
getinfo_directory("/share/root"),
                    getinfo_directory(probe_path),
                ],
                5,
                Box::new(move |error: &Error| {
                    assert_eq!(
                        error.to_string(),
                        format!(
                            "refusing write probe because unique path {probe_path:?} already exists"
                        )
                    );
                }),
            ),
            (
                vec![
                    getinfo_directory("/share"),
getinfo_directory("/share/root"),
                    r#"{"success":false,"error":{"code":407}}"#.to_owned(),
                ],
                5,
                Box::new(|error: &Error| {
                    assert_eq!(
                        error.to_string(),
                        "Synology API SYNO.FileStation.List.getinfo failed with code 407: operation is not permitted"
                    );
                }),
            ),
        ];

        for (index, (tail, expected_requests, check)) in cases.into_iter().enumerate() {
            let mut responses = vec![write_probe_discovery(false), login_response()];
            responses.extend(tail);
            let (client, server) = write_probe_client(responses);
            let failure = client
                .run_write_probe_with_local(&root, probe_path, &local.entry, &cancellation)
                .unwrap_err();
            check(&failure.cause);
            assert!(!failure.report.directory_created, "case {index}");
            assert!(failure.report.cleanup_completed, "case {index}");
            assert_eq!(
                failure.report.leftover_remote_probe_path, None,
                "case {index}"
            );
            let requests = server.join().unwrap();
            assert_eq!(requests.len(), expected_requests, "case {index}");
            // Match the `api=` form field rather than a bare API name: the discovery request
            // legitimately lists every API in its `query` parameter, and a substring test would
            // mistake that for a mutation.
            assert!(
                requests.iter().all(|request| {
                    let body = String::from_utf8_lossy(&request.body);
                    !body.contains("api=SYNO.FileStation.CreateFolder")
                        && !body.contains("api=SYNO.FileStation.Delete")
                        && !body.contains("api=SYNO.FileStation.Upload")
                }),
                "case {index} must not mutate the NAS"
            );
        }
    }

    /// A decode failure has to explain itself, in schema terms and without republishing the body.
    ///
    /// The four bodies are the shapes that actually cost round trips against a live NAS. What is
    /// pinned is the *member path*: `decode` on its own tells an operator only that something did
    /// not match, and the path is what turns the next occurrence into a one-line diagnosis.
    #[test]
    fn a_decode_failure_names_the_member_its_type_and_never_the_value() {
        #[derive(Debug, Deserialize)]
        struct Info {
            #[allow(dead_code)]
            #[serde(default, alias = "support_virtual")]
            support_virtual_protocol: Option<String>,
        }
        #[derive(Debug, Deserialize)]
        struct Files {
            #[allow(dead_code)]
            files: Vec<Item>,
        }
        #[derive(Debug, Deserialize)]
        struct Item {
            #[allow(dead_code)]
            path: String,
            #[allow(dead_code)]
            name: String,
        }

        // The DSM 7 `Info.get` body, against the schema this tool used to carry.
        let dsm_seven_info = br#"{"data":{"hostname":"NAS","support_virtual":{"enable_iso_mount":true},"support_virtual_protocol":["cifs","nfs"]},"success":true}"#;
        let error = serde_json::from_slice::<Envelope<Info>>(dsm_seven_info).unwrap_err();
        let fault = decode_fault(dsm_seven_info, &error);
        assert_eq!(fault.kind, DecodeFaultKind::TypeMismatch);
        assert_eq!(fault.path.as_str(), "data.support_virtual");
        assert_eq!(fault.found, JsonKind::Object);
        assert_eq!(
            fault.describe(),
            "type-mismatch at data.support_virtual; expected a_string, found object"
        );

        // The same member when only the documented spelling is present, which is an array.
        let array_form =
            br#"{"data":{"support_virtual_protocol":["cifs","nfs"]},"success":true}"#.as_slice();
        let error = serde_json::from_slice::<Envelope<Info>>(array_form).unwrap_err();
        let fault = decode_fault(array_form, &error);
        assert_eq!(fault.path.as_str(), "data.support_virtual_protocol");
        assert_eq!(fault.found, JsonKind::Array);

        // The `getinfo` per-entry status shape: the index is part of the path, so a body with
        // several requested paths still names which one disagreed.
        let per_entry = br#"{"data":{"files":[{"path":"/a","name":"a"},{"code":408,"isdir":false,"path":"/home/x"}]},"success":true}"#;
        let error = serde_json::from_slice::<Envelope<Files>>(per_entry).unwrap_err();
        let fault = decode_fault(per_entry, &error);
        assert_eq!(fault.kind, DecodeFaultKind::MissingField);
        assert_eq!(fault.path.as_str(), "data.files.1.name");
        assert_eq!(fault.field.as_str(), "name");
        assert_eq!(fault.found, JsonKind::Absent);

        // A value of the wrong type is described by its type alone. The value here is the shape a
        // session identifier would arrive in, and it must not appear anywhere in the diagnosis.
        let secret_shaped =
            br#"{"data":{"files":[{"path":"/a","name":"WQwvhBqfrOM4gPcQ"}]},"success":true}"#;
        let error = serde_json::from_slice::<Envelope<Files>>(secret_shaped).unwrap();
        assert!(error.success, "this body decodes; it is the control");
        let mistyped =
            br#"{"data":{"files":[{"path":"/a","name":9223372036854775807}]},"success":true}"#;
        let error = serde_json::from_slice::<Envelope<Files>>(mistyped).unwrap_err();
        let fault = decode_fault(mistyped, &error);
        assert_eq!(fault.path.as_str(), "data.files.0.name");
        assert_eq!(fault.found, JsonKind::Number);
        let rendered = format!("{} {:?}", fault.describe(), fault);
        for forbidden in ["9223372036854775807", "WQwvhBqfrOM4gPcQ", "/a"] {
            assert!(
                !rendered.contains(forbidden),
                "a decode diagnosis rendered response content: {rendered}"
            );
        }
    }

    /// The diagnosis has to reach the call record, or no operator will ever see it.
    #[test]
    fn a_decode_failure_reaches_the_recorded_call() {
        let completed: Arc<Mutex<Vec<ApiCallDetail>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&completed);
        let observer: RequestObserver = Arc::new(move |observation| {
            if let ApiObservation::CallCompleted(call) = observation
                && let Ok(mut sink) = sink.lock()
            {
                sink.push(call);
            }
        });
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            // `files` is an object where the client requires an array.
            r#"{"success":true,"data":{"files":{"path":"/share/root"}}}"#.to_owned(),
        ]);
        let mut client = ApiClient::connect_observed(
            &ClientOptions {
                base_url: url,
                allow_http: true,
                accept_invalid_certs: false,
                ca_certificate: None,
                connect_timeout: Duration::from_secs(2),
                request_timeout: Duration::from_secs(5),
                retries: 0,
            },
            Some(observer),
        )
        .unwrap();
        client.login("alice", "password", None).unwrap();
        let error = client.get_info("/share/root").unwrap_err();
        assert!(matches!(error, Error::InvalidResponse { .. }));
        // The operator-facing message carries the schema diagnosis and withholds the body.
        assert!(
            error.to_string().contains("type-mismatch at data.files"),
            "unexpected message: {error}"
        );
        assert!(error.to_string().contains("response body withheld"));

        let calls = completed.lock().unwrap();
        let record = calls
            .iter()
            .find(|call| call.method == "getinfo")
            .expect("the failing call is recorded");
        assert_eq!(record.outcome, RequestOutcome::Decode);
        let fault = record.decode.expect("a decode outcome carries its reason");
        assert_eq!(fault.path.as_str(), "data.files");
        assert_eq!(fault.found, JsonKind::Object);
        drop(calls);
        server.join().unwrap();
    }

    /// The absence check must read File Station's *per-entry* status, not only its envelope one.
    ///
    /// This is the response a live DSM 7.2 sends for `getinfo` on a path that is not there: the
    /// envelope succeeds, and the single entry carries `code: 408` with neither a `name` nor an
    /// `isdir`. Requiring those two members made the third `getinfo` of a `--write-test` run --
    /// the one that asks whether the probe's own unique directory already exists -- fail to
    /// deserialize, which reported the destination as returning an invalid response when what it
    /// had actually returned was "no, that path is free".
    #[test]
    fn a_per_entry_408_reads_as_an_absent_path_rather_than_as_a_decode_failure() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let probe_path = "/share/root/.synology-drive-sync-probe-test-absent";
        let local = ProbeLocalFile::create(write_probe_fingerprint()).unwrap();
        let cancellation = CancellationToken::default();
        let per_entry_absent = serde_json::json!({
            "success": true,
            "data": {"files": [{"code": 408, "path": probe_path}]}
        })
        .to_string();

        let responses = vec![
            write_probe_discovery(false),
            login_response(),
            getinfo_directory("/share"),
            getinfo_directory("/share/root"),
            per_entry_absent,
            // Reached only because the absence check answered "free"; the collision code ends the
            // probe here without mutating anything, which keeps this test's blast radius at zero.
            r#"{"success":false,"error":{"code":414}}"#.to_owned(),
        ];
        let (client, server) = write_probe_client(responses);
        let failure = client
            .run_write_probe_with_local(&root, probe_path, &local.entry, &cancellation)
            .unwrap_err();
        assert!(
            matches!(failure.cause, Error::Api { code: 414, .. }),
            "the run must reach folder creation, not stop at the absence check: {}",
            failure.cause
        );
        assert!(failure.report.target_verified);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 6);
        assert!(
            String::from_utf8_lossy(&requests[5].body)
                .contains("api=SYNO.FileStation.CreateFolder")
        );
    }

    /// A per-entry status is a DSM verdict and stays one; a genuinely malformed entry stays an
    /// error, with a message that names what was missing.
    #[test]
    fn per_entry_statuses_and_malformed_entries_are_told_apart() {
        let permission_denied = RemoteItemWire {
            path: "/share/root/secret".to_owned(),
            name: None,
            isdir: None,
            code: Some(407),
            disable_list: false,
            additional: None,
        };
        let error = permission_denied
            .into_item("SYNO.FileStation.List", "getinfo")
            .unwrap_err();
        assert!(
            matches!(&error, Error::Api { code: 407, api, operation, .. }
                if api == "SYNO.FileStation.List" && operation == "getinfo"),
            "unexpected error: {error}"
        );
        assert_eq!(error.api_code(), Some(407));

        // `code: 0` is File Station saying the entry is fine, so the entry still has to describe
        // itself. Nothing here may be defaulted into existence.
        let nameless = RemoteItemWire {
            path: "/share/root/child".to_owned(),
            name: None,
            isdir: Some(false),
            code: Some(0),
            disable_list: false,
            additional: None,
        };
        let error = nameless
            .into_item("SYNO.FileStation.List", "list")
            .unwrap_err();
        assert!(
            matches!(&error, Error::InvalidResponse { operation, message }
                if operation == "SYNO.FileStation.List.list" && message == "entry described no name"),
            "unexpected error: {error}"
        );

        let complete = RemoteItemWire {
            path: "/share/root/child".to_owned(),
            name: Some("child".to_owned()),
            isdir: Some(true),
            code: None,
            disable_list: true,
            additional: None,
        };
        let item = complete.into_item("SYNO.FileStation.List", "list").unwrap();
        assert_eq!(item.name, "child");
        assert!(item.isdir);
        assert!(item.disable_list);
    }

    /// A deterministic name collision (414) is somebody else's directory and must never be
    /// cleaned up. Any other creation failure may have partially landed, so cleanup must run.
    #[test]
    fn write_probe_cleans_up_after_ambiguous_creation_but_never_after_a_collision() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let probe_path = "/share/root/.synology-drive-sync-probe-test-create";
        let local = ProbeLocalFile::create(write_probe_fingerprint()).unwrap();
        let cancellation = CancellationToken::default();
        let preamble = || {
            vec![
                write_probe_discovery(false),
                login_response(),
                getinfo_directory("/share"),
                getinfo_directory("/share/root"),
                r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            ]
        };

        let mut responses = preamble();
        responses.push(r#"{"success":false,"error":{"code":414}}"#.to_owned());
        let (client, server) = write_probe_client(responses);
        let failure = client
            .run_write_probe_with_local(&root, probe_path, &local.entry, &cancellation)
            .unwrap_err();
        assert_eq!(
            failure.cause.to_string(),
            "Synology API SYNO.FileStation.CreateFolder.create failed with code 414: remote item already exists"
        );
        assert!(!failure.report.directory_created);
        assert!(failure.report.cleanup_completed);
        assert_eq!(failure.report.leftover_remote_probe_path, None);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 6);
        assert!(
            !String::from_utf8_lossy(&requests[5].body).contains("Delete"),
            "a colliding directory belongs to someone else and must never be deleted"
        );

        // A non-collision failure may have landed, so cleanup runs; a failing final absence check
        // is reported as an independent cleanup error alongside the original cause.
        let mut responses = preamble();
        responses.push(r#"{"success":false,"error":{"code":407}}"#.to_owned());
        responses.extend(std::iter::repeat_n(
            r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            4,
        ));
        responses.push(r#"{"success":false,"error":{"code":105}}"#.to_owned());
        let (client, server) = write_probe_client(responses);
        let failure = client
            .run_write_probe_with_local(&root, probe_path, &local.entry, &cancellation)
            .unwrap_err();
        assert!(
            matches!(failure.cause, Error::Api { code: 407, .. }),
            "unexpected cause: {}",
            failure.cause
        );
        assert!(
            matches!(failure.cleanup_error, Some(Error::Api { code: 105, .. })),
            "an unverifiable cleanup must be reported separately from the original cause"
        );
        assert!(!failure.report.cleanup_completed);
        assert_eq!(
            failure.report.leftover_remote_probe_path.as_deref(),
            Some(probe_path)
        );
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 11);
        for request in &requests[6..=9] {
            let body = String::from_utf8_lossy(&request.body);
            assert!(body.contains("api=SYNO.FileStation.Delete"));
            assert!(body.contains("recursive=false"));
        }
    }

    #[test]
    fn write_probe_refuses_a_directory_it_did_not_get_exclusively() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let probe_path = "/share/root/.synology-drive-sync-probe-test-exclusive";
        let local = ProbeLocalFile::create(write_probe_fingerprint()).unwrap();
        let cancellation = CancellationToken::default();
        let preamble = || {
            vec![
                write_probe_discovery(false),
                login_response(),
                getinfo_directory("/share"),
                getinfo_directory("/share/root"),
                r#"{"success":false,"error":{"code":408}}"#.to_owned(),
                r#"{"success":true}"#.to_owned(),
            ]
        };
        let cleanup = || {
            let mut responses =
                std::iter::repeat_n(r#"{"success":false,"error":{"code":408}}"#.to_owned(), 4)
                    .collect::<Vec<_>>();
            responses.push(r#"{"success":false,"error":{"code":408}}"#.to_owned());
            responses
        };

        // "Created" but readable as a file: refuse rather than upload into an unknown object.
        let mut responses = preamble();
        responses.push(getinfo_file(probe_path, 9, None));
        responses.extend(cleanup());
        let (client, server) = write_probe_client(responses);
        let failure = client
            .run_write_probe_with_local(&root, probe_path, &local.entry, &cancellation)
            .unwrap_err();
        assert_eq!(
            failure.cause.to_string(),
            format!("write-probe path {probe_path:?} was not created as a directory")
        );
        assert!(failure.report.directory_created);
        assert!(!failure.report.upload_attempted);
        assert!(failure.report.cleanup_completed);
        assert_eq!(server.join().unwrap().len(), 12);

        // A non-empty "fresh" directory means the name was not exclusively ours.
        let mut responses = preamble();
        responses.push(getinfo_directory(probe_path));
        responses.push(
            serde_json::json!({
                "success": true,
                "data": {"total": 1, "files": [{
                    "path": format!("{probe_path}/stranger.txt"),
                    "name": "stranger.txt",
                    "isdir": false,
                    "additional": {}
                }]}
            })
            .to_string(),
        );
        responses.extend(cleanup());
        let (client, server) = write_probe_client(responses);
        let failure = client
            .run_write_probe_with_local(&root, probe_path, &local.entry, &cancellation)
            .unwrap_err();
        assert_eq!(
            failure.cause.to_string(),
            format!("write-probe directory {probe_path:?} was not empty after creation")
        );
        assert!(!failure.report.upload_attempted);
        assert!(failure.report.cleanup_completed);
        assert_eq!(server.join().unwrap().len(), 13);
    }

    /// When the probe itself succeeds but cleanup cannot prove the directory is gone, the caller
    /// must still get a failure naming the leftover path -- a silent success would leave litter.
    #[test]
    fn successful_write_probe_still_fails_when_cleanup_leaves_the_directory_behind() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let probe_path = "/share/root/.synology-drive-sync-probe-test-leftover";
        let upload_path = format!("{probe_path}/{WRITE_PROBE_FILE_NAME}");
        let local = ProbeLocalFile::create(write_probe_fingerprint()).unwrap();
        let size = local.entry.size;
        let mtime_seconds = local.entry.mtime_ms.div_euclid(1000);
        let responses = vec![
            write_probe_discovery(false),
            login_response(),
            getinfo_directory("/share"),
            getinfo_directory("/share/root"),
            r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            r#"{"success":true}"#.to_owned(),
            getinfo_directory(probe_path),
            r#"{"success":true,"data":{"total":0,"files":[]}}"#.to_owned(),
            r#"{"success":true}"#.to_owned(),
            getinfo_file(&upload_path, size, None),
            md5_of(WRITE_PROBE_PAYLOAD)[0].clone(),
            md5_of(WRITE_PROBE_PAYLOAD)[1].clone(),
            getinfo_file(&upload_path, size, None),
            scripted_binary_response(WRITE_PROBE_PAYLOAD),
            getinfo_file(&upload_path, size, Some(mtime_seconds)),
            r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            r#"{"success":true}"#.to_owned(),
            r#"{"success":true}"#.to_owned(),
            getinfo_directory(probe_path),
        ];
        let (client, server) = write_probe_client(responses);
        let failure = client
            .run_write_probe_with_local(
                &root,
                probe_path,
                &local.entry,
                &CancellationToken::default(),
            )
            .unwrap_err();
        assert_eq!(
            failure.cause.to_string(),
            format!("write-probe cleanup left remote path {probe_path:?}")
        );
        assert!(
            failure.cleanup_error.is_none(),
            "the cleanup failure is already the cause and must not be duplicated"
        );
        assert!(failure.report.upload_verified);
        assert!(!failure.report.server_copy_supported);
        assert!(!failure.report.server_copy_attempted);
        assert!(!failure.report.cleanup_completed);
        assert_eq!(
            failure.report.leftover_remote_probe_path.as_deref(),
            Some(probe_path)
        );
        assert!(failure.to_string().contains("inspect and remove leftover"));
        assert_eq!(server.join().unwrap().len(), 20);
    }

    fn temp_upload_source(tag: &str, contents: &[u8]) -> (PathBuf, LocalEntry) {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("sdsync-upload-{tag}-{nonce}.bin"));
        fs::write(&path, contents).unwrap();
        let metadata = fs::metadata(&path).unwrap();
        let entry = LocalEntry {
            relative: "abc.bin".to_owned(),
            full_path: path.clone(),
            kind: EntryKind::File,
            size: metadata.len(),
            mtime_ms: i64::try_from(
                metadata
                    .modified()
                    .unwrap()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis(),
            )
            .unwrap(),
            identity: Default::default(),
            times: Default::default(),
            content_md5: Some(ContentMd5::from_content(contents)),
        };
        (path, entry)
    }

    fn upload_client(
        responses: Vec<(StatusCode, String)>,
        retries: u32,
    ) -> (ApiClient, JoinHandle<Vec<CapturedRequest>>) {
        let (url, server) = scripted_server_with_status(responses);
        let mut client = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries,
        })
        .unwrap();
        client.login("mirror-user", "password", None).unwrap();
        (client, server)
    }

    fn upload_preamble() -> Vec<(StatusCode, String)> {
        vec![
            (StatusCode::OK, write_probe_discovery(false)),
            (StatusCode::OK, login_response()),
        ]
    }

    /// One page of a directory listing, claiming `total` entries in the directory overall.
    fn list_page(folder: &str, total: usize, names: &[&str]) -> String {
        let files = names
            .iter()
            .map(|name| {
                serde_json::json!({
                    "path": format!("{folder}/{name}"),
                    "name": name,
                    "isdir": false,
                    "additional": {"size": 1, "time": {"mtime": 1}}
                })
            })
            .collect::<Vec<_>>();
        serde_json::json!({"success": true, "data": {"total": total, "files": files}}).to_string()
    }

    /// A concurrent deletion between two pages hides an entry while keeping the counts consistent.
    ///
    /// The scenario the arrival count cannot see: page one returns the first entries, something
    /// else deletes one of them, and every later entry shifts down by one — so the entry that was
    /// at the next offset is never returned, and `total` drops by one too, leaving arrivals equal
    /// to the final claim. The disagreement between the two pages' `total` is the only evidence
    /// there is, and returning the short listing as complete would plan an upload over a remote
    /// file the inventory does not know exists.
    #[test]
    fn a_listing_whose_pages_disagree_is_taken_again_rather_than_returned_short() {
        let folder = "/share/root";
        let mut responses = upload_preamble();
        responses.extend([
            // First pass: the directory shrinks under it.
            (StatusCode::OK, list_page(folder, 4, &["a", "b"])),
            (StatusCode::OK, list_page(folder, 3, &["d"])),
            // Second pass: one settled answer.
            (StatusCode::OK, list_page(folder, 3, &["a", "b", "d"])),
        ]);
        let (client, server) = upload_client(responses, 0);

        let items = client
            .list_directory(folder, &CancellationToken::default())
            .expect("a re-listed directory is not an error")
            .items;

        assert_eq!(
            items
                .iter()
                .map(|item| item.name.clone())
                .collect::<Vec<_>>(),
            ["a", "b", "d"],
            "the settled listing is the one that must be returned"
        );
        let requests = server.join().unwrap();
        let listings = requests
            .iter()
            .filter(|request| String::from_utf8_lossy(&request.body).contains("method=list"))
            .count();
        assert_eq!(listings, 3, "two pages, then one whole re-listing");
    }

    /// A directory that will not hold still twice is returned as an incomplete listing, not an
    /// error: one written to that steadily is written to on every run, and failing the run (or
    /// calling it partial) re-ran a realtime profile forever (ADV3-P-7). Not whole, so the walk
    /// withholds every deletion in it.
    #[test]
    fn a_listing_that_disagrees_twice_is_returned_incomplete() {
        let folder = "/share/root";
        let mut responses = upload_preamble();
        responses.extend([
            (StatusCode::OK, list_page(folder, 4, &["a", "b"])),
            (StatusCode::OK, list_page(folder, 3, &["d"])),
            (StatusCode::OK, list_page(folder, 6, &["a", "b"])),
            (StatusCode::OK, list_page(folder, 5, &["d"])),
        ]);
        let (client, server) = upload_client(responses, 0);

        let read = client
            .list_directory(folder, &CancellationToken::default())
            .expect("a churning folder is not an error");

        assert!(!read.whole);
        assert_eq!(
            read.items
                .iter()
                .map(|item| item.name.clone())
                .collect::<Vec<_>>(),
            ["a", "b"],
            "what the second pass returned before its total moved"
        );
        assert_eq!(server.join().unwrap().len(), 6);
    }

    /// The walk records a protected directory and does not descend into it.
    ///
    /// `@eaDir` holds one subdirectory per indexed media file, so a ten-thousand-photo share cost
    /// roughly ten thousand extra `List.list` round trips per inventory on a two-core armv7 — and the
    /// planner threw every entry away, because `is_protected` already keeps them out of deletion,
    /// comparison digests, copy sources and copy destinations. On the `status` path it was worse than
    /// cost: those entries were charged against the 20,000-entry scan budget, so a large recycle bin
    /// could exhaust it before the walk reached any payload, and every real file was then reported
    /// `missing-remote`. The local walk has pruned these names since it was written.
    #[test]
    fn the_remote_walk_records_protected_directories_without_descending_into_them() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let mut responses = upload_preamble();
        responses.extend([
            (
                StatusCode::OK,
                getinfo_directories(&["/share", "/share/root"]),
            ),
            (
                StatusCode::OK,
                serde_json::json!({
                    "success": true,
                    "data": {"total": 4, "files": [
                        {"path": "/share/root/@eaDir", "name": "@eaDir", "isdir": true,
                         "additional": {"mount_point_type": ""}},
                        {"path": "/share/root/#recycle", "name": "#recycle", "isdir": true,
                         "additional": {"mount_point_type": ""}},
                        {"path": "/share/root/cache", "name": "cache", "isdir": true,
                         "additional": {"mount_point_type": ""}},
                        {"path": "/share/root/payload.txt", "name": "payload.txt", "isdir": false,
                         "additional": {"size": 1, "time": {"mtime": 1}}},
                    ]}
                })
                .to_string(),
            ),
        ]);
        let (client, server) = upload_client(responses, 0);
        let rules = ignore_rules_excluding(&["cache/"]);

        let scoped = client
            .remote_inventory_scoped(
                &root,
                &Scope::root(),
                &rules,
                usize::MAX,
                &CancellationToken::default(),
            )
            .expect("a pruned walk still answers");

        // All four are recorded, so `protected_entries` still counts them and `status` still reports
        // them as excluded.
        assert_eq!(scoped.inventory.entries.len(), 4);
        assert!(scoped.complete);
        let requests = server.join().unwrap();
        // Discovery, login, two ancestor `getinfo`s and exactly one `List.list`: no folder below the
        // root was listed at all.
        assert_eq!(requests.len(), 4);
        for request in &requests {
            let body = String::from_utf8_lossy(&request.body);
            assert!(
                !body.contains("eaDir") && !body.contains("recycle") && !body.contains("cache"),
                "a protected directory must not be listed: {body}"
            );
        }
    }

    /// Build rules from a throwaway directory, for the walks that take them.
    fn ignore_rules_excluding(patterns: &[&str]) -> IgnoreRules {
        let root = std::env::temp_dir().join(format!(
            "sdsync-api-rules-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let owned = patterns
            .iter()
            .map(|pattern| (*pattern).to_owned())
            .collect::<Vec<_>>();
        let rules = IgnoreRules::build(&root, &owned).expect("fixture rules build");
        let _ = fs::remove_dir_all(&root);
        rules
    }

    /// A remote tree of exactly the scan budget is complete, not truncated.
    ///
    /// The same boundary as the local walk's. It is reached whenever the last directories of a tree
    /// are empty: the budget filled, and the walk then refused to look at folders that would have
    /// added nothing. One extra listing is what buys the true answer.
    #[test]
    fn a_remote_tree_of_exactly_the_budget_is_complete() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let mut responses = upload_preamble();
        responses.extend([
            (
                StatusCode::OK,
                getinfo_directories(&["/share", "/share/root"]),
            ),
            // Two entries, one of them a directory, against a budget of two.
            (
                StatusCode::OK,
                serde_json::json!({
                    "success": true,
                    "data": {"total": 2, "files": [
                        {"path": "/share/root/a", "name": "a", "isdir": true,
                         "additional": {"mount_point_type": ""}},
                        {"path": "/share/root/b.txt", "name": "b.txt", "isdir": false,
                         "additional": {"size": 1, "time": {"mtime": 1}}},
                    ]}
                })
                .to_string(),
            ),
            // The empty subdirectory. Listing it is what proves nothing was left behind.
            (
                StatusCode::OK,
                serde_json::json!({"success": true, "data": {"total": 0, "files": []}}).to_string(),
            ),
        ]);
        let (client, server) = upload_client(responses, 0);

        let scoped = client
            .remote_inventory_scoped(
                &root,
                &Scope::root(),
                &IgnoreRules::none(),
                2,
                &CancellationToken::default(),
            )
            .expect("a walk within budget");

        assert_eq!(scoped.inventory.entries.len(), 2);
        assert!(
            scoped.complete,
            "a walk that kept every entry it found is not partial"
        );
        assert_eq!(server.join().unwrap().len(), 5);
    }

    /// One entry more than the budget is truncated, and keeps exactly the budget.
    #[test]
    fn a_remote_tree_past_the_budget_is_reported_truncated() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let mut responses = upload_preamble();
        responses.extend([
            (
                StatusCode::OK,
                getinfo_directories(&["/share", "/share/root"]),
            ),
            (
                StatusCode::OK,
                serde_json::json!({
                    "success": true,
                    "data": {"total": 3, "files": [
                        {"path": "/share/root/a.txt", "name": "a.txt", "isdir": false,
                         "additional": {"size": 1, "time": {"mtime": 1}}},
                        {"path": "/share/root/b.txt", "name": "b.txt", "isdir": false,
                         "additional": {"size": 1, "time": {"mtime": 1}}},
                        {"path": "/share/root/c.txt", "name": "c.txt", "isdir": false,
                         "additional": {"size": 1, "time": {"mtime": 1}}},
                    ]}
                })
                .to_string(),
            ),
        ]);
        let (client, server) = upload_client(responses, 0);

        let scoped = client
            .remote_inventory_scoped(
                &root,
                &Scope::root(),
                &IgnoreRules::none(),
                2,
                &CancellationToken::default(),
            )
            .expect("a truncated walk is not an error");

        assert_eq!(scoped.inventory.entries.len(), 2);
        assert!(!scoped.complete);
        assert_eq!(server.join().unwrap().len(), 4);
    }

    /// A listing that agrees with itself still costs exactly one pass.
    /// N6: DSM counting entries it does not return (Access-Based Enumeration, filtered managed
    /// names) is a stable disagreement. Both passes return the same entries, so the listing is
    /// accepted, and the directory is named as incomplete so nothing in it is deleted on the
    /// strength of its absence. Before, every run failed on such a directory, forever.
    #[test]
    fn a_stable_short_listing_is_accepted_and_named_incomplete() {
        let folder = "/share/root";
        let mut responses = upload_preamble();
        responses.extend([
            (StatusCode::OK, getinfo_directories(&["/share", folder])),
            // Two hidden entries: counted, never returned.
            (StatusCode::OK, list_page(folder, 3, &["a"])),
            (StatusCode::OK, list_page(folder, 3, &[])),
            (StatusCode::OK, list_page(folder, 3, &["a"])),
            (StatusCode::OK, list_page(folder, 3, &[])),
        ]);
        let (client, server) = upload_client(responses, 0);

        let scoped = client
            .remote_inventory_scoped(
                &RemoteRoot::parse(folder).unwrap(),
                &Scope::root(),
                &IgnoreRules::none(),
                usize::MAX,
                &CancellationToken::default(),
            )
            .expect("a stable short listing is not an error");

        assert_eq!(scoped.inventory.entries.keys().collect::<Vec<_>>(), ["a"]);
        assert_eq!(scoped.incomplete_directories, [String::new()]);
        assert_eq!(server.join().unwrap().len(), 7);
    }

    /// A short listing whose two passes disagree about *which* entries exist is a directory
    /// changing under the walk. It is returned incomplete, so nothing in it is deleted, rather
    /// than failing every run on a folder that is always being written (ADV3-P-7).
    #[test]
    fn a_short_listing_that_changes_between_passes_is_returned_incomplete() {
        let folder = "/share/root";
        let mut responses = upload_preamble();
        responses.extend([
            (StatusCode::OK, list_page(folder, 3, &["a"])),
            (StatusCode::OK, list_page(folder, 3, &[])),
            (StatusCode::OK, list_page(folder, 3, &["b"])),
            (StatusCode::OK, list_page(folder, 3, &[])),
        ]);
        let (client, server) = upload_client(responses, 0);

        let read = client
            .list_directory(folder, &CancellationToken::default())
            .expect("a changing folder is an incomplete listing, not an error");
        assert!(!read.whole);
        assert_eq!(
            read.items
                .iter()
                .map(|item| item.name.clone())
                .collect::<Vec<_>>(),
            ["b"]
        );
        assert_eq!(server.join().unwrap().len(), 6);
    }

    /// S2-B9: a DSM refusal while listing names the folder it refused.
    #[test]
    fn a_failed_listing_names_its_folder_and_keeps_its_code() {
        let folder = "/share/root/private";
        let mut responses = upload_preamble();
        responses.push((
            StatusCode::OK,
            r#"{"success":false,"error":{"code":407}}"#.to_owned(),
        ));
        let (client, server) = upload_client(responses, 0);

        let error = client
            .list_directory(folder, &CancellationToken::default())
            .unwrap_err();
        assert_eq!(error.api_code(), Some(407));
        assert!(error.to_string().contains(folder), "{error}");
        server.join().unwrap();
    }

    /// Session expiry with a re-authenticator installed: one login, and the refused request is
    /// sent again under the new session.
    #[test]
    fn an_expired_session_is_replaced_once_and_the_request_resent() {
        let folder = "/share/root";
        let mut responses = upload_preamble();
        responses.extend([
            (
                StatusCode::OK,
                r#"{"success":false,"error":{"code":119}}"#.to_owned(),
            ),
            (StatusCode::OK, login_response()),
            (StatusCode::OK, list_page(folder, 1, &["a"])),
        ]);
        let (client, server) = upload_client(responses, 0);
        let logins = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&logins);
        let client = client.with_reauthenticator(Arc::new(move |fresh: &mut ApiClient| {
            counted.fetch_add(1, Ordering::AcqRel);
            fresh.login("mirror-user", "password", None)
        }));

        let listing = client
            .list_directory(folder, &CancellationToken::default())
            .expect("an expired session is renewed, not fatal");
        assert_eq!(listing.items.len(), 1);
        assert_eq!(logins.load(Ordering::Acquire), 1);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 5);
        assert!(String::from_utf8_lossy(&requests[3].body).contains("method=login"));
    }

    /// When the re-login itself fails, its cause is the error the run reports: "a one-time code
    /// is required" or "the password changed" is what an operator acts on, not DSM's 119.
    #[test]
    fn a_failed_re_login_reports_its_own_cause() {
        let mut responses = upload_preamble();
        responses.push((
            StatusCode::OK,
            r#"{"success":false,"error":{"code":119}}"#.to_owned(),
        ));
        let (client, server) = upload_client(responses, 0);
        let client = client.with_reauthenticator(Arc::new(|_: &mut ApiClient| {
            Err(Error::Message(
                "DSM requires a one-time code for this account".to_owned(),
            ))
        }));

        let error = client
            .list_directory("/share/root", &CancellationToken::default())
            .unwrap_err();
        assert!(
            error.to_string().contains("one-time code"),
            "the re-login's cause is kept: {error}"
        );
        assert_eq!(client.transport_counters().reauthentication_failures, 1);
        server.join().unwrap();
    }

    /// A digest pass that keeps failing for one cause stops, once, naming the files: three timeouts
    /// in a row, or three failures before any success. A missing file or an unreadable one is
    /// about that file however many there are, and success resets the run.
    #[test]
    fn the_digest_breaker_trips_on_a_shared_cause_and_names_the_files() {
        let timeout = || Error::OperationTimedOut {
            operation: "remote MD5 calculation",
        };
        let api = |code| Error::Api {
            api: "SYNO.FileStation.MD5".to_owned(),
            operation: "start".to_owned(),
            code,
            description: String::new(),
            details: Vec::new(),
        };

        let mut breaker = DigestBreaker::default();
        breaker.succeeded();
        breaker.failed("a", &timeout()).unwrap();
        breaker.failed("b", &timeout()).unwrap();
        breaker.succeeded();
        breaker.failed("c", &timeout()).unwrap();
        breaker.failed("d", &api(408)).unwrap();
        breaker.failed("e", &api(105)).unwrap();
        breaker.failed("f", &timeout()).unwrap();
        let tripped = breaker.failed("g", &timeout()).unwrap_err();
        match &tripped {
            Error::RemoteDigestsFailing { cause, paths } => {
                assert!(matches!(**cause, Error::OperationTimedOut { .. }));
                assert_eq!(paths, &["c", "f", "g"]);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            crate::observability::EventReason::of(&tripped),
            crate::observability::EventReason::of(&timeout()),
            "the run fails with its cause's own reason"
        );

        let mut cold = DigestBreaker::default();
        cold.failed("x", &timeout()).unwrap();
        cold.failed("y", &api(1100)).unwrap();
        assert!(matches!(
            cold.failed("z", &Error::InvalidContentHash),
            Err(Error::RemoteDigestsFailing { .. })
        ));
    }

    /// A fatal digest failure names the file it was for.
    #[test]
    fn a_digest_failure_names_its_remote_file() {
        let named = naming_remote_file(
            Error::Api {
                api: "SYNO.FileStation.MD5".to_owned(),
                operation: "start".to_owned(),
                code: 407,
                description: String::new(),
                details: Vec::new(),
            },
            "/share/root/private/report.pdf",
        );
        assert_eq!(named.api_code(), Some(407));
        assert!(named.to_string().contains("/share/root/private/report.pdf"));
    }

    /// S2-3: only a cause confined to one file defers that file. A transport, session, permission
    /// or missing-API failure is about every file and fails the run once.
    #[test]
    fn only_per_file_digest_failures_are_deferrable() {
        let api = |code| Error::Api {
            api: "SYNO.FileStation.MD5".to_owned(),
            operation: "status".to_owned(),
            code,
            description: String::new(),
            details: Vec::new(),
        };
        for per_file in [
            api(408),
            api(400),
            api(599),
            api(1100),
            Error::OperationTimedOut {
                operation: "remote MD5 calculation",
            },
            Error::InvalidContentHash,
        ] {
            assert!(digest_failure_is_per_file(&per_file), "{per_file}");
        }
        for run_level in [
            api(105),
            api(106),
            api(119),
            api(407),
            api(402),
            Error::MissingApi("SYNO.FileStation.MD5".to_owned()),
            Error::Message("transport".to_owned()),
            Error::Cancelled,
        ] {
            assert!(!digest_failure_is_per_file(&run_level), "{run_level}");
        }
    }

    /// Without a re-authenticator the session codes stay exactly as fatal as they were.
    #[test]
    fn without_a_reauthenticator_an_expired_session_is_still_fatal() {
        let mut responses = upload_preamble();
        responses.push((
            StatusCode::OK,
            r#"{"success":false,"error":{"code":119}}"#.to_owned(),
        ));
        let (client, server) = upload_client(responses, 0);

        let error = client
            .list_directory("/share/root", &CancellationToken::default())
            .unwrap_err();
        assert_eq!(error.api_code(), Some(119));
        assert_eq!(server.join().unwrap().len(), 3);
    }

    /// 105 is also a real permission refusal. When the session still answers a request every
    /// account may make, no login is spent on it.
    #[test]
    fn a_permission_refusal_from_a_live_session_does_not_reauthenticate() {
        let mut responses = upload_preamble();
        responses.extend([
            (
                StatusCode::OK,
                r#"{"success":false,"error":{"code":105}}"#.to_owned(),
            ),
            (
                StatusCode::OK,
                r#"{"success":true,"data":{"total":1,"shares":[]}}"#.to_owned(),
            ),
        ]);
        let (client, server) = upload_client(responses, 0);
        let logins = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&logins);
        let client = client.with_reauthenticator(Arc::new(move |fresh: &mut ApiClient| {
            counted.fetch_add(1, Ordering::AcqRel);
            fresh.login("mirror-user", "password", None)
        }));

        let error = client
            .list_directory("/share/root/private", &CancellationToken::default())
            .unwrap_err();
        assert_eq!(error.api_code(), Some(105));
        assert_eq!(logins.load(Ordering::Acquire), 0);
        assert_eq!(server.join().unwrap().len(), 4);
    }

    /// S2-B11: a copy task DSM finished with an error is reported as a failed copy, not as a
    /// content mismatch an operator would go looking for corruption over.
    #[test]
    fn a_copy_task_that_finished_with_an_error_is_named_as_such() {
        let mut responses = vec![
            (StatusCode::OK, write_probe_discovery(true)),
            (StatusCode::OK, login_response()),
        ];
        responses.extend([
            (
                StatusCode::OK,
                r#"{"success":true,"data":{"taskid":"copy-1"}}"#.to_owned(),
            ),
            (
                StatusCode::OK,
                r#"{"success":true,"data":{"finished":true,"error":{"code":1000}}}"#.to_owned(),
            ),
        ]);
        let (client, server) = upload_client(responses, 0);

        let error = client
            .copy_file_verified(
                &RemoteRoot::parse("/share/root").unwrap(),
                "/share/root/old/file.bin",
                "/share/root/new/file.bin",
                3,
                ContentMd5::from_content(b"abc"),
                &CancellationToken::default(),
            )
            .unwrap_err();
        assert!(
            matches!(&error, Error::ServerCopyFailed { destination, .. }
                if destination == "/share/root/new/file.bin"),
            "{error:?}"
        );
        assert_eq!(server.join().unwrap().len(), 4);
    }

    /// P1: server-side MD5 tasks are bounded across every path that starts one, and a wait for a
    /// place ends with the run.
    #[test]
    fn the_md5_task_gate_bounds_holders_and_releases_on_drop() {
        let gate = TaskGate::new(1);
        let running = CancellationToken::default();
        let held = gate.acquire(&running).expect("a free gate admits");
        let cancelled = CancellationToken::default();
        cancelled.cancel();
        assert!(matches!(gate.acquire(&cancelled), Err(Error::Cancelled)));
        drop(held);
        assert!(gate.acquire(&cancelled).is_ok(), "a released place is free");
    }

    /// The pre-upload precondition reads what is at the destination right now.
    #[test]
    fn remote_path_state_reads_absent_directories_and_files() {
        let mut responses = upload_preamble();
        responses.extend([
            (
                StatusCode::OK,
                r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            ),
            (StatusCode::OK, getinfo_directory("/share/root/dir")),
            (
                StatusCode::OK,
                getinfo_file("/share/root/file.bin", 7, Some(1_700_000_000)),
            ),
        ]);
        let (client, server) = upload_client(responses, 0);

        assert_eq!(
            client.remote_path_state("/share/root/absent").unwrap(),
            RemotePathState::Absent
        );
        assert_eq!(
            client.remote_path_state("/share/root/dir").unwrap(),
            RemotePathState::Directory
        );
        assert_eq!(
            client.remote_path_state("/share/root/file.bin").unwrap(),
            RemotePathState::File {
                size: 7,
                mtime_seconds: Some(1_700_000_000)
            }
        );
        server.join().unwrap();
    }

    #[test]
    fn a_settled_listing_is_read_once() {
        let folder = "/share/root";
        let mut responses = upload_preamble();
        responses.extend([(StatusCode::OK, list_page(folder, 2, &["a", "b"]))]);
        let (client, server) = upload_client(responses, 0);

        let items = client
            .list_directory(folder, &CancellationToken::default())
            .expect("a settled listing")
            .items;

        assert_eq!(items.len(), 2);
        assert_eq!(server.join().unwrap().len(), 3);
    }

    /// One transient failure on one digest poll must not abandon the file, or the batch it is in.
    ///
    /// A digest batch stops claiming work as soon as any file in it fails, so before the poll went
    /// through the retry predicate a single 502 from a reverse proxy cost up to `REMOTE_MD5_BATCH`
    /// files' comparison digests and aborted the sync.
    #[test]
    fn a_transient_failure_on_a_digest_poll_is_retried_rather_than_abandoning_the_file() {
        let [start, status] = md5_of(b"abc");
        let mut responses = upload_preamble();
        responses.extend([
            (
                StatusCode::BAD_GATEWAY,
                "temporary proxy failure".to_owned(),
            ),
            (StatusCode::OK, start),
            (
                StatusCode::BAD_GATEWAY,
                "temporary proxy failure".to_owned(),
            ),
            (StatusCode::OK, status),
        ]);
        let (client, server) = upload_client(responses, 1);

        let digest = client
            .remote_content_md5("/share/root/abc.bin", &CancellationToken::default())
            .expect("a retried poll still answers");

        // MD5-only, as File Station computes it: the value carries no strong digests.
        assert!(digest.md5_matches(&ContentMd5::from_content(b"abc")));
        assert!(!digest.has_full_proof());
        // Both the start and the status were retried, so the answer cost four requests rather than
        // two. That is the trade: a stray read-only digest task on the NAS at worst, against a
        // whole comparison batch.
        assert_eq!(server.join().unwrap().len(), 6);
    }

    /// A DSM with no server-side MD5 verifies its uploads the way every upload used to.
    ///
    /// The cheaper evidence is an optimisation, and an optimisation may not turn a configuration
    /// that worked into one that fails every upload it completes.
    #[test]
    fn an_upload_to_a_dsm_without_the_md5_api_is_verified_by_reading_it_back() {
        let discovery = serde_json::json!({
            "success": true,
            "data": {
                "SYNO.API.Auth": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7},
                "SYNO.FileStation.List": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CreateFolder": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.Upload": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.Delete": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CheckPermission": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 3},
                "SYNO.FileStation.Download": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2}
            }
        })
        .to_string();
        let (path, local) = temp_upload_source("no-md5-api", b"abc");
        let responses = vec![
            (StatusCode::OK, discovery),
            (StatusCode::OK, login_response()),
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            (
                StatusCode::OK,
                getinfo_file("/share/root/abc.bin", local.size, None),
            ),
            (StatusCode::OK, scripted_binary_response(b"abc")),
        ];
        let (client, server) = upload_client(responses, 0);

        client.upload(&local, "/share/root/abc.bin").unwrap();

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 5);
        assert!(
            String::from_utf8_lossy(&requests[4].body).contains("api=SYNO.FileStation.Download"),
            "with no digest API the destination must be read back instead"
        );
        fs::remove_file(path).unwrap();
    }

    /// An entry carrying no digest is still verified — by its length, always.
    ///
    /// Before this the whole post-condition sat inside `if let Some(expected) = local.content_md5`,
    /// so `upload` returned `Ok(())` on the strength of DSM's `success: true` and nothing else: no
    /// `getinfo`, no size, no digest. `LocalEntry` is public and every field of it is, so a library
    /// or FFI consumer that built one from its own scan had a truncating reverse proxy, or a
    /// fabricated success, reported to it as a completed upload.
    #[test]
    fn a_digest_less_upload_is_still_proved_by_the_destination_length() {
        let (path, mut local) = temp_upload_source("no-digest-short", b"abcdef");
        local.content_md5 = None;
        let mut responses = upload_preamble();
        responses.extend([
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            // DSM accepted the request and holds two of the six bytes.
            (
                StatusCode::OK,
                getinfo_file(
                    "/share/root/abc.bin",
                    2,
                    Some(local.mtime_ms.div_euclid(1000)),
                ),
            ),
        ]);
        let (client, server) = upload_client(responses, 0);

        let failure = client.upload(&local, "/share/root/abc.bin").unwrap_err();

        assert!(
            matches!(&failure, Error::ContentVerificationFailed(reported) if reported == "/share/root/abc.bin"),
            "{failure:?}"
        );
        let requests = server.join().unwrap();
        // Exactly one `getinfo` follows the multipart request, and no digest work at all: the
        // length is the only claim a digest-less entry supports.
        assert_eq!(requests.len(), 4);
        let follow_up = String::from_utf8_lossy(&requests[3].body);
        assert!(follow_up.contains("method=getinfo"), "{follow_up}");
        assert!(
            !requests
                .iter()
                .any(|request| String::from_utf8_lossy(&request.body)
                    .contains("api=SYNO.FileStation.MD5")),
            "a digest-less entry must not ask for a digest"
        );
        fs::remove_file(path).unwrap();
    }

    /// A digest-less upload whose destination is absent is a failure, not a success.
    #[test]
    fn a_digest_less_upload_whose_destination_is_absent_fails() {
        let (path, mut local) = temp_upload_source("no-digest-absent", b"abc");
        local.content_md5 = None;
        let mut responses = upload_preamble();
        responses.extend([
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            (
                StatusCode::OK,
                r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            ),
        ]);
        let (client, server) = upload_client(responses, 0);

        let failure = client.upload(&local, "/share/root/abc.bin").unwrap_err();

        assert!(
            matches!(&failure, Error::ContentVerificationFailed(reported) if reported == "/share/root/abc.bin"),
            "{failure:?}"
        );
        assert_eq!(server.join().unwrap().len(), 4);
        fs::remove_file(path).unwrap();
    }

    /// A digest-less upload of the right length succeeds, and costs exactly one follow-up request.
    #[test]
    fn a_digest_less_upload_of_the_right_length_succeeds() {
        let (path, mut local) = temp_upload_source("no-digest-ok", b"abc");
        local.content_md5 = None;
        let mut responses = upload_preamble();
        responses.extend([
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            (
                StatusCode::OK,
                getinfo_file(
                    "/share/root/abc.bin",
                    local.size,
                    Some(local.mtime_ms.div_euclid(1000)),
                ),
            ),
        ]);
        let (client, server) = upload_client(responses, 0);

        client.upload(&local, "/share/root/abc.bin").unwrap();

        assert!(!client.remote_mtime_unhonoured());
        assert_eq!(server.join().unwrap().len(), 4);
        fs::remove_file(path).unwrap();
    }

    /// A destination whose modification time is not the one the upload sent is reported, once per
    /// run, and does not fail the upload.
    ///
    /// This is the single question about a destination the repository cannot answer: the upload
    /// writes `mtime` in milliseconds and every comparison reads whole seconds back, and the only
    /// in-tree evidence that the two agree is a mock written from the same assumption. If DSM
    /// discards the field, every `metadata` and `content` run reports unchanged files as differing,
    /// re-uploads the whole tree, and can never reconcile. The bytes still landed, so failing the
    /// upload would be the wrong answer; latching the fact for the run to report is the right one.
    #[test]
    fn a_destination_that_discards_the_uploaded_mtime_is_reported_without_failing_the_upload() {
        let (path, local) = temp_upload_source("mtime-dropped", b"abc");
        let [start, status] = md5_of(b"abc");
        let mut responses = upload_preamble();
        responses.extend([
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            // The length and the digest are right; the modification time is DSM's own clock rather
            // than the one the upload sent — exactly what a DSM reading `mtime` as seconds does.
            (
                StatusCode::OK,
                getinfo_file("/share/root/abc.bin", local.size, Some(1_700_000_000)),
            ),
            (StatusCode::OK, start),
            (StatusCode::OK, status),
        ]);
        let (client, server) = upload_client(responses, 0);

        assert!(!client.remote_mtime_unhonoured());
        client.upload(&local, "/share/root/abc.bin").unwrap();

        assert!(
            client.remote_mtime_unhonoured(),
            "the run must be able to report that modification times are not preserved"
        );
        assert_eq!(server.join().unwrap().len(), 6);
        fs::remove_file(path).unwrap();
    }

    /// A DSM that reports no modified time answers the question with nothing, not with "no".
    #[test]
    fn a_destination_that_reports_no_mtime_latches_nothing() {
        let (path, local) = temp_upload_source("mtime-absent", b"abc");
        let [start, status] = md5_of(b"abc");
        let mut responses = upload_preamble();
        responses.extend([
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            (
                StatusCode::OK,
                getinfo_file("/share/root/abc.bin", local.size, None),
            ),
            (StatusCode::OK, start),
            (StatusCode::OK, status),
        ]);
        let (client, server) = upload_client(responses, 0);

        client.upload(&local, "/share/root/abc.bin").unwrap();

        assert!(!client.remote_mtime_unhonoured());
        assert_eq!(server.join().unwrap().len(), 6);
        fs::remove_file(path).unwrap();
    }

    /// The latch is shared with the worker clones, because each upload worker holds one.
    #[test]
    fn the_unhonoured_mtime_latch_is_shared_with_every_worker_clone() {
        let (path, local) = temp_upload_source("mtime-shared", b"abc");
        let [start, status] = md5_of(b"abc");
        let mut responses = upload_preamble();
        responses.extend([
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            (
                StatusCode::OK,
                getinfo_file("/share/root/abc.bin", local.size, Some(1_700_000_000)),
            ),
            (StatusCode::OK, start),
            (StatusCode::OK, status),
        ]);
        let (client, server) = upload_client(responses, 0);
        let worker = client.clone();

        worker.upload(&local, "/share/root/abc.bin").unwrap();

        assert!(
            client.remote_mtime_unhonoured(),
            "a fact about the destination observed by one worker must reach the run"
        );
        server.join().unwrap();
        fs::remove_file(path).unwrap();
    }

    /// A zero-byte file is verified by the digest of the bytes it sent, which is none of them.
    ///
    /// The case a streaming hash is most likely to get wrong: the transport may never call `read` at
    /// all for an empty body, so the accumulator has to answer with the empty fingerprint rather
    /// than with nothing.
    #[test]
    fn a_zero_byte_upload_is_verified_by_the_digest_of_no_bytes() {
        let (path, local) = temp_upload_source("empty", b"");
        assert_eq!(local.size, 0);
        let [start, status] = md5_of(b"");
        let mut responses = upload_preamble();
        responses.extend([
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            (
                StatusCode::OK,
                getinfo_file(
                    "/share/root/abc.bin",
                    0,
                    Some(local.mtime_ms.div_euclid(1000)),
                ),
            ),
            (StatusCode::OK, start),
            (StatusCode::OK, status),
        ]);
        let (client, server) = upload_client(responses, 0);

        client
            .upload(&local, "/share/root/abc.bin")
            .expect("an empty file is a file");

        assert!(!client.remote_mtime_unhonoured());
        assert_eq!(server.join().unwrap().len(), 6);
        fs::remove_file(path).unwrap();
    }

    /// A body the transport abandoned part-way must not pass as a prefix that happens to hash.
    ///
    /// The length of what was streamed is compared as well as its digest, so a short body is
    /// reported as a changed source rather than verified against whatever it managed to send.
    #[test]
    fn a_short_streamed_body_is_not_accepted_as_the_whole_file() {
        let mut streamed = StreamedBody::new();
        streamed.update(b"abc");
        let expected = ContentMd5::from_content(b"abcdef");

        assert_ne!(streamed.bytes, 6);
        assert!(!content_evidence_matches(
            expected,
            streamed.hasher.fingerprint()
        ));
        // And the prefix's own digest is what it hashed, so the length is the check that catches a
        // truncation whose prefix an attacker chose.
        assert!(content_evidence_matches(
            ContentMd5::from_content(b"abc"),
            streamed.hasher.fingerprint()
        ));
    }

    /// A DSM error code outside the retry predicate still fails immediately.
    #[test]
    fn a_decisive_digest_failure_is_not_retried() {
        let mut responses = upload_preamble();
        responses.extend([(
            StatusCode::OK,
            r#"{"success":false,"error":{"code":105}}"#.to_owned(),
        )]);
        let (client, server) = upload_client(responses, 1);

        let failure = client
            .remote_content_md5("/share/root/abc.bin", &CancellationToken::default())
            .unwrap_err();

        assert_eq!(failure.api_code(), Some(105));
        assert_eq!(server.join().unwrap().len(), 3);
    }

    /// An observer that declines the attempt must stop the upload before a single byte reaches
    /// the network, and must still be told the transfer failed.
    #[test]
    fn an_observer_can_refuse_an_attempt_before_any_bytes_are_sent() {
        let (path, local) = temp_upload_source("observer", b"abc");
        let (client, server) = upload_client(upload_preamble(), 0);
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&events);
        let observer: UploadObserver = Arc::new(move |event| {
            recorded.lock().unwrap().push(event);
            !matches!(event, UploadTransferEvent::AttemptStarted { .. })
        });
        assert!(matches!(
            client.upload_observed(
                &local,
                "/share/root/abc.bin",
                Some(observer),
                &CancellationToken::default(),
            ),
            Err(Error::Cancelled)
        ));
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                UploadTransferEvent::AttemptStarted { attempt: 1 },
                UploadTransferEvent::Failed
            ]
        );
        assert_eq!(
            server.join().unwrap().len(),
            2,
            "discovery and login only: the upload must never be sent"
        );
        fs::remove_file(path).unwrap();
    }

    /// A configured limit must still deliver the whole file. The throttle works by shortening
    /// reads, and a shortened read must never be mistaken for the end of the body.
    #[test]
    fn a_rate_limited_client_still_uploads_the_complete_file() {
        let (path, local) = temp_upload_source("throttled", b"abc");
        let mut responses = upload_preamble();
        let [digest_start, digest_status] = md5_of(b"abc");
        responses.extend([
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            (
                StatusCode::OK,
                getinfo_file("/share/root/abc.bin", local.size, None),
            ),
            (StatusCode::OK, digest_start),
            (StatusCode::OK, digest_status),
        ]);
        let (client, server) = upload_client(responses, 0);
        // A megabyte per second: the opening burst covers this payload outright, so the limited
        // path is exercised without the test depending on any wall-clock delay.
        let client = client.with_max_upload_rate(Some(1024 * 1024));
        client.upload(&local, "/share/root/abc.bin").unwrap();
        assert_eq!(server.join().unwrap().len(), 6);
        fs::remove_file(&path).unwrap();
    }

    /// A transport failure must fail the upload, name the file it was carrying, and consume
    /// exactly the configured attempt budget -- no silent extra retransmission of a file the NAS
    /// may already have. Which reqwest error kind a dead peer produces is an implementation
    /// detail of the transport and varies with timing, so it is deliberately not asserted here;
    /// the retry classification itself is pinned by
    /// `transport_failures_name_the_operation_and_stay_retryable`.
    #[test]
    fn upload_transport_failures_name_the_file_and_are_not_retried_past_the_budget() {
        let (path, local) = temp_upload_source("transport", b"abc");
        // A budget of zero retries: the single permitted attempt must also be the last one.
        let (client, server) = upload_client(upload_preamble(), 0);
        // The scripted server stops listening once the preamble is served, so the upload has no
        // peer left to talk to.
        assert_eq!(server.join().unwrap().len(), 2, "discovery and login only");
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&attempts);
        let observer: UploadObserver = Arc::new(move |event| {
            recorded.lock().unwrap().push(event);
            true
        });
        let error = client
            .upload_observed(
                &local,
                "/share/root/abc.bin",
                Some(observer),
                &CancellationToken::default(),
            )
            .expect_err("a dead peer must not look like a completed upload");
        let Error::Http { operation, .. } = &error else {
            panic!("expected a transport error, got {error}");
        };
        assert_eq!(
            operation,
            "uploading abc.bin (path \"/share/root/abc.bin\")"
        );
        assert!(
            error.to_string().contains("abc.bin"),
            "the reported failure must name the file: {error}"
        );
        // How far the multipart body is read before a dead peer surfaces the failure is timing
        // dependent, so only the attempt and outcome events are pinned.
        let events = attempts.lock().unwrap();
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    UploadTransferEvent::AttemptStarted { attempt } => Some(*attempt),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec![1],
            "a zero-retry budget allows exactly one attempt: {events:?}"
        );
        assert_eq!(
            events.last(),
            Some(&UploadTransferEvent::Failed),
            "the transfer must be reported failed: {events:?}"
        );
        assert!(
            !events.contains(&UploadTransferEvent::Completed),
            "a failed transfer must never be announced as completed: {events:?}"
        );
        fs::remove_file(path).unwrap();
    }

    /// After a retryable failure the client must never blindly retransmit: it re-reads the local
    /// file and asks the NAS what actually landed. Each answer drives a different decision.
    #[test]
    fn a_retryable_upload_failure_reconciles_remote_state_before_deciding() {
        // The remote object is absent, so the upload genuinely has to be retransmitted.
        let (path, local) = temp_upload_source("absent", b"abc");
        let mut responses = upload_preamble();
        responses.extend([
            (
                StatusCode::BAD_GATEWAY,
                "temporary proxy failure".to_owned(),
            ),
            (
                StatusCode::OK,
                r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            ),
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            (
                StatusCode::OK,
                getinfo_file("/share/root/abc.bin", local.size, None),
            ),
            (StatusCode::OK, md5_of(b"abc")[0].clone()),
            (StatusCode::OK, md5_of(b"abc")[1].clone()),
        ]);
        let (client, server) = upload_client(responses, 1);
        client.upload(&local, "/share/root/abc.bin").unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 8);
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.headers.iter().any(|(name, value)| {
                    name == "content-type" && value.starts_with("multipart/form-data")
                }))
                .count(),
            2,
            "an absent remote object must be retransmitted exactly once more"
        );
        fs::remove_file(path).unwrap();

        // The reconciliation probe itself fails transiently: the read is retried like every
        // read (ADV3-P-2), and its answer drives the decision.
        let (path, local) = temp_upload_source("flaky-probe", b"abc");
        let mut responses = upload_preamble();
        responses.extend([
            (
                StatusCode::BAD_GATEWAY,
                "temporary proxy failure".to_owned(),
            ),
            (StatusCode::GATEWAY_TIMEOUT, "probe also failed".to_owned()),
            (
                StatusCode::OK,
                r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            ),
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            (
                StatusCode::OK,
                getinfo_file("/share/root/abc.bin", local.size, None),
            ),
            (StatusCode::OK, md5_of(b"abc")[0].clone()),
            (StatusCode::OK, md5_of(b"abc")[1].clone()),
        ]);
        let (client, server) = upload_client(responses, 1);
        client.upload(&local, "/share/root/abc.bin").unwrap();
        assert_eq!(server.join().unwrap().len(), 9);
        fs::remove_file(path).unwrap();

        // A permission failure during reconciliation is decisive and must surface immediately
        // instead of being masked by another upload attempt.
        let (path, local) = temp_upload_source("denied-probe", b"abc");
        let mut responses = upload_preamble();
        responses.extend([
            (
                StatusCode::BAD_GATEWAY,
                "temporary proxy failure".to_owned(),
            ),
            (
                StatusCode::OK,
                r#"{"success":false,"error":{"code":105}}"#.to_owned(),
            ),
            // The session answers a request every account may make, so the 105 is about the
            // path (RR-7).
            (
                StatusCode::OK,
                r#"{"success":true,"data":{"total":0,"shares":[]}}"#.to_owned(),
            ),
        ]);
        let (client, server) = upload_client(responses, 1);
        let error = client.upload(&local, "/share/root/abc.bin").unwrap_err();
        // The account may not read that one path: a refusal of it, named (ADV-R-1).
        assert_eq!(
            error.to_string(),
            "NAS refused SYNO.FileStation.List.getinfo of \"/share/root/abc.bin\" with code 105: session does not have permission"
        );
        assert_eq!(server.join().unwrap().len(), 5);
        fs::remove_file(path).unwrap();
    }

    /// A server that answers discovery and login, then records every byte of the upload
    /// connections that follow until each closes, answering none of them.
    fn upload_body_recording_server() -> (String, JoinHandle<Vec<Vec<u8>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for (index, (status, body)) in upload_preamble().into_iter().enumerate() {
                let mut stream = accept_scripted_connection(&listener, index);
                read_scripted_request(&mut stream, index);
                write_scripted_response(&mut stream, status, &body);
            }
            let mut bodies = Vec::new();
            let deadline = Instant::now() + Duration::from_millis(1_500);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_millis(500)))
                            .unwrap();
                        let mut received = Vec::new();
                        let _ = stream.read_to_end(&mut received);
                        bodies.push(received);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("recording server accept failed: {error}"),
                }
            }
            bodies
        });
        (format!("http://{address}/prefix/"), handle)
    }

    /// The planning digest is authoritative. If the bytes being sent are not the planned bytes,
    /// the upload must abort *before* DSM holds a complete body, so nothing torn is ever written.
    ///
    /// The reader checks the bytes it streamed against the planned fingerprint when the file ends,
    /// and the multipart encoder asks for that end before it writes the closing boundary. So the
    /// request is abandoned with the body unterminated, which DSM discards, and the failure is the
    /// change it was rather than a transport fault worth retrying.
    #[test]
    fn upload_aborts_when_the_source_no_longer_matches_its_planned_digest() {
        for retries in [0, 1] {
            let (path, mut local) = temp_upload_source("rewritten", b"abc");
            local.content_md5 = Some(ContentMd5::from_bytes([0_u8; 16]));
            let (url, server) = upload_body_recording_server();
            let mut client = ApiClient::connect(&ClientOptions {
                base_url: url,
                allow_http: true,
                accept_invalid_certs: false,
                ca_certificate: None,
                connect_timeout: Duration::from_secs(2),
                request_timeout: Duration::from_secs(5),
                retries,
            })
            .unwrap();
            client.login("mirror-user", "password", None).unwrap();

            assert!(matches!(
                client.upload(&local, "/share/root/abc.bin"),
                Err(Error::SourceChanged(ref changed)) if *changed == path
            ));
            let bodies = server.join().unwrap();
            assert!(
                bodies.len() <= 1,
                "a changed source must not be retransmitted: {} attempts",
                bodies.len()
            );
            for body in bodies {
                assert!(
                    !body.windows(4).any(|window| window == b"--\r\n"),
                    "the multipart body must never be terminated: {}",
                    String::from_utf8_lossy(&body)
                );
            }
            fs::remove_file(&path).unwrap();
        }

        // The upload reported success but the NAS holds something else: fail closed.
        let (path, local) = temp_upload_source("mismatched", b"abc");
        let mut responses = upload_preamble();
        responses.extend([
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            (
                StatusCode::OK,
                getinfo_file("/share/root/abc.bin", local.size + 5, None),
            ),
        ]);
        let (client, server) = upload_client(responses, 0);
        let error = client.upload(&local, "/share/root/abc.bin").unwrap_err();
        assert!(
            matches!(&error, Error::ContentVerificationFailed(remote)
                if remote == "/share/root/abc.bin"),
            "unexpected error: {error}"
        );
        assert_eq!(server.join().unwrap().len(), 4);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn discovery_failures_report_both_routes_and_reject_unusable_payloads() {
        // Neither CGI endpoint answers usefully; the operator needs to see both attempts.
        let (url, server) = scripted_server_with_status(vec![
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
            (StatusCode::OK, r#"{"success":true}"#.to_owned()),
        ]);
        let Err(error) = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        }) else {
            panic!("a discovery response with no API map must not produce a client");
        };
        assert!(is_discovery_response_failure(&error));
        let rendered = error.to_string();
        // Named for the route it took (a direct connection here), not "the reverse proxy".
        assert!(
            rendered.starts_with(
                "unexpected response during File Station API discovery: File Station API discovery failed at http://127.0.0.1:"
            ),
            "{rendered}"
        );
        assert!(rendered.contains("entry.cgi: unexpected response during SYNO.API.Info.query"));
        assert!(rendered.contains("query.cgi fallback:"));
        assert_eq!(
            rendered
                .matches("successful response contained no API map")
                .count(),
            2
        );
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[0]
                .request_line
                .contains("/prefix/webapi/entry.cgi")
        );
        assert!(
            requests[1]
                .request_line
                .contains("/prefix/webapi/query.cgi")
        );

        // Discovery is unauthenticated, so a malformed body may be quoted back verbatim -- but
        // only a bounded snippet, and the HTML hint must not fire for non-HTML noise.
        let (url, server) = scripted_server_with_status(vec![
            (StatusCode::OK, "not json at all".to_owned()),
            (StatusCode::OK, "not json at all".to_owned()),
        ]);
        let Err(error) = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        }) else {
            panic!("a non-JSON discovery response must not produce a client");
        };
        assert!(is_discovery_response_failure(&error));
        let rendered = error.to_string();
        assert!(rendered.contains("expected a DSM JSON envelope"));
        assert!(rendered.contains("response: not json at all"));
        assert!(
            !rendered.contains("proxy returned HTML"),
            "the HTML routing hint must only appear for actual HTML"
        );
        server.join().unwrap();

        // A discovery-time DSM error keeps its unauthenticated detail, which is safe to show.
        let (url, server) = scripted_server_with_status(vec![
            (
                StatusCode::OK,
                r#"{"success":false,"error":{"code":102,"errors":[{"api":"SYNO.FileStation.List"}]}}"#
                    .to_owned(),
            ),
            (
                StatusCode::OK,
                r#"{"success":false,"error":{"code":102}}"#.to_owned(),
            ),
        ]);
        let Err(error) = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        }) else {
            panic!("a discovery DSM error must not produce a client");
        };
        assert!(
            error
                .to_string()
                .contains("code 102: requested API does not exist")
        );
        assert!(is_discovery_response_failure(&error));
        server.join().unwrap();

        assert!(!is_discovery_response_failure(&Error::Message(
            "both discovery routes failed before receiving a response".to_owned()
        )));
    }

    #[test]
    fn error_detail_shapes_are_normalized_without_dropping_information() {
        assert!(error_details(Value::Null).is_empty());
        assert_eq!(
            error_details(serde_json::json!([{"code": 1}, {"code": 2}])),
            vec![
                serde_json::json!({"code": 1}),
                serde_json::json!({"code": 2})
            ]
        );
        assert_eq!(
            error_details(serde_json::json!({"path": "/share"})),
            vec![serde_json::json!({"path": "/share"})]
        );
        assert_eq!(
            error_details(Value::String("scalar".to_owned())),
            vec![Value::String("scalar".to_owned())]
        );
    }

    #[test]
    fn retry_classification_covers_body_and_non_transport_failures() {
        assert!(retryable(&Error::HttpBody {
            operation: "SYNO.FileStation.List.list".to_owned(),
            source: std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "truncated"),
        }));
        for error in [
            Error::Cancelled,
            Error::HttpsRequired,
            Error::MissingApi("SYNO.FileStation.MD5".to_owned()),
            Error::SourceChanged(PathBuf::from("/tmp/a")),
            Error::InvalidResponse {
                operation: "SYNO.FileStation.List.list".to_owned(),
                message: "malformed".to_owned(),
            },
        ] {
            assert!(!retryable(&error), "must not retry: {error}");
        }
    }

    /// DSM's session codes are not retryable, and this pins that they stay that way.
    ///
    /// 106, 107 and 119 all mean the session this client holds is gone, so sending the same request
    /// again sends the same dead session — three times, with backoff, for nothing. Recovering means
    /// re-authenticating, which needs `Session` behind a shared cell all worker clones can see and
    /// the credentials retained in memory for the whole run; see `retryable`'s own comment for why
    /// that is not a footnote to a bug fix. Adding them here instead would look like a fix and be a
    /// slower failure.
    #[test]
    fn dsm_session_codes_are_not_retried_because_the_session_is_what_is_wrong() {
        for code in [106, 107, 119] {
            let error = Error::Api {
                api: "SYNO.FileStation.List".to_owned(),
                operation: "list".to_owned(),
                code,
                description: api_error_description("SYNO.FileStation.List", code)
                    .map(|text| format!(": {text}"))
                    .unwrap_or_default(),
                details: Vec::new(),
            };
            assert!(
                !retryable(&error),
                "code {code} must fail rather than be resent on the same dead session"
            );
            // And it still describes itself, so the operator is told to rerun rather than shown a
            // bare number.
            assert!(
                error.to_string().contains("session"),
                "code {code} must name the session: {error}"
            );
        }
        // The codes that *are* retryable are transient server-side states, not session states.
        for code in [109, 110, 111, 117, 118, 402] {
            assert!(
                retryable(&Error::Api {
                    api: "SYNO.FileStation.List".to_owned(),
                    operation: "list".to_owned(),
                    code,
                    description: String::new(),
                    details: Vec::new(),
                }),
                "code {code} is a transient server state and is worth resending"
            );
        }
    }

    #[test]
    fn legacy_md5_and_complete_fingerprint_capability_gates_remain_distinct() {
        let client_for = |api: &str| ApiClient {
            http: crate::blocking_client_builder()
                .expect("ring provider installs")
                .build()
                .expect("client builds"),
            download_http: crate::async_client_builder()
                .expect("ring provider installs")
                .build()
                .expect("client builds"),
            upload_http: crate::async_client_builder()
                .expect("ring provider installs")
                .build()
                .expect("client builds"),
            base: Url::parse("https://files.example.test/webapi/").unwrap(),
            apis: HashMap::from([(
                api.to_owned(),
                ApiSpec {
                    path: "entry.cgi".to_owned(),
                    min_version: 1,
                    max_version: 2,
                    _request_format: None,
                },
            )]),
            session: Arc::new(RwLock::new(None)),
            reauthenticator: None,
            reauthentication: Arc::new(Mutex::new(ReauthenticationLedger::new(Instant::now()))),
            retries: 0,
            control_timeout: Duration::from_secs(1),
            control_deadline: None,
            upload_timeout: Duration::from_secs(1),
            operation_timeout: Duration::from_secs(1),
            upload_rate_limit: None,
            cancellation: CancellationToken::default(),
            observer: None,
            remote_mtime_unhonoured: Arc::new(AtomicUsize::new(0)),
            md5_tasks: Arc::new(TaskGate::new(REMOTE_MD5_CONCURRENCY)),
            counters: Arc::new(ClientCounters::default()),
            forward_proxy: None,
            floor: Arc::new(RequestFloor::new()),
        };

        let md5_only = client_for("SYNO.FileStation.MD5");
        assert!(md5_only.require_content_api().is_ok());
        assert!(matches!(
            md5_only.require_content_fingerprint_api(),
            Err(Error::MissingApi(api)) if api == "SYNO.FileStation.Download"
        ));

        let download_only = client_for("SYNO.FileStation.Download");
        assert!(download_only.require_content_fingerprint_api().is_ok());
        assert!(matches!(
            download_only.require_content_api(),
            Err(Error::MissingApi(api)) if api == "SYNO.FileStation.MD5"
        ));
    }

    #[test]
    fn discovered_cgi_paths_that_change_origin_are_refused() {
        let base = Url::parse("http://files.example.test/prefix/").unwrap();
        let error = endpoint_url(&base, "a:b").unwrap_err();
        assert_eq!(
            error.to_string(),
            "unexpected response during API endpoint discovery: server returned escaping CGI path \"a:b\""
        );
    }

    /// Both TLS relaxations are opt-in and must be honoured exactly as configured: a supplied CA
    /// is loaded, and `--insecure` never becomes the default.
    #[test]
    fn tls_options_load_a_supplied_ca_and_stay_opt_in() {
        const TEST_CA_PEM: &[u8] = b"-----BEGIN CERTIFICATE-----
MIIDLzCCAhegAwIBAgIUcLvianya9E7OvdW+lA817dSrDWcwDQYJKoZIhvcNAQEL
BQAwJjEkMCIGA1UEAwwbc3lub2xvZ3ktZHJpdmUtc3luYyB0ZXN0IENBMCAXDTI2
MDgxMDAwMjIzNVoYDzIxMjYwNzE3MDAyMjM1WjAmMSQwIgYDVQQDDBtzeW5vbG9n
eS1kcml2ZS1zeW5jIHRlc3QgQ0EwggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEK
AoIBAQCrmm7c6Tv4rJvcbgQ7GaKAcab3gRjHI/dkh3XxNl/Qtbvm8wq1Ap7mxYIM
tKXGShFpmYgu67aqtLc1CEYrpc7vSqcCyHDzGBEzc7MCtKz4wuVT+pzqD2YuFOqB
Oi9lrmTIk+Odl8CaBb1/okMOSKjQvh7YTW7TMPXW8+cP+1yts+jQwfYgco3Awgfl
Ptfkh+mXioRzcEkqE7yNL/VFRjAFxDzb3Ld4UHyQzMnGdUm7eelWpO7vn5oE3VFp
x4eJZG6lG26TdnJC/TJArMimQmJds+gV39JS4Lop5z0Ys6kgFba4S5N7dF4Ugsum
KxuFSPq9WqLK8xdpo4/MylNhrOy5AgMBAAGjUzBRMB0GA1UdDgQWBBTsj7InEyT+
U/HEZYBh/HRx6zejbjAfBgNVHSMEGDAWgBTsj7InEyT+U/HEZYBh/HRx6zejbjAP
BgNVHRMBAf8EBTADAQH/MA0GCSqGSIb3DQEBCwUAA4IBAQAC/dCDOIZwNInXqSYL
8b+a2VD9eq7VlI9l5IZIsrs5ps9xJ90NrHCyetFVP2Uue3e9vz1njlMeQ7ktPtlc
fSMaMJxq1zQEAvj7aQU6xllOI8JapViZeyBkC2+RU+gKnHPrtA4KhFv8TgdLgBE+
N48JfJ7rV01YAIfcMhoyeQ3tGz7PMJkGKR9hxcAN/mfxt8cgySZ5mjqUuoaGaGih
Y8afjx8rE5f79lV35/dT77PX2v5VjT6ONqbnIoATrI6spez5vvTL2MsFLk9Tmrvz
OkbEiszT+gQ1PhePf0E73iXu+Zlfch80DMdAOdgzxZ1UVvkZAjsaisQ4po1WxSYn
FplE
-----END CERTIFICATE-----
";
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let ca_path = std::env::temp_dir().join(format!("sdsync-test-ca-{nonce}.pem"));
        fs::write(&ca_path, TEST_CA_PEM).unwrap();

        // A well-formed CA is accepted and the client is usable afterwards.
        let (url, server) = scripted_server(vec![required_discovery()]);
        ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: Some(ca_path.clone()),
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        })
        .expect("a valid PEM certificate must be accepted");
        assert_eq!(server.join().unwrap().len(), 1);
        fs::remove_file(&ca_path).unwrap();

        // Surrounding commentary is ordinary in distributed CA bundles; the certificate-present
        // check must not turn that into a spurious rejection.
        let annotated_path = std::env::temp_dir().join(format!("sdsync-test-ca-notes-{nonce}.pem"));
        let mut annotated = b"issued by the lab CA, rotate before 2126\n".to_vec();
        annotated.extend_from_slice(TEST_CA_PEM);
        annotated.extend_from_slice(b"trailing operator notes, not a PEM section\n");
        fs::write(&annotated_path, &annotated).unwrap();
        let (url, server) = scripted_server(vec![required_discovery()]);
        ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: Some(annotated_path.clone()),
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        })
        .expect("a certificate surrounded by comments must still be accepted");
        assert_eq!(server.join().unwrap().len(), 1);
        fs::remove_file(&annotated_path).unwrap();

        // Certificate validation may be disabled only when explicitly requested.
        let (url, server) = scripted_server(vec![required_discovery()]);
        ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: true,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        })
        .expect("explicitly disabled certificate validation must build a client");
        assert_eq!(server.join().unwrap().len(), 1);

        // HTTPS remains mandatory regardless of either TLS relaxation.
        for accept_invalid_certs in [false, true] {
            let Err(error) = ApiClient::connect(&ClientOptions {
                base_url: "http://files.example.test".to_owned(),
                allow_http: false,
                accept_invalid_certs,
                ca_certificate: None,
                connect_timeout: Duration::from_secs(1),
                request_timeout: Duration::from_secs(1),
                retries: 0,
            }) else {
                panic!("plaintext HTTP must be refused without --allow-http");
            };
            assert!(matches!(error, Error::HttpsRequired));
        }
    }

    #[test]
    fn a_rejected_md5_start_never_polls_and_a_failing_stop_never_masks_the_cause() {
        let (url, server) = scripted_server(vec![
            write_probe_discovery(false),
            login_response(),
            r#"{"success":false,"error":{"code":402}}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let error = client
            .remote_content_md5("/share/file.bin", &CancellationToken::default())
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Synology API SYNO.FileStation.MD5.start failed with code 402: file subsystem is busy"
        );
        assert_eq!(
            server.join().unwrap().len(),
            3,
            "a task that never started must not be polled or stopped"
        );

        // Best-effort task cleanup must not replace the cancellation the caller asked for.
        let cancellation = CancellationToken::default();
        let cancel_before_status_response = cancellation.clone();
        let (url, server) = scripted_server_with_status_hook(
            vec![
                (StatusCode::OK, write_probe_discovery(false)),
                (StatusCode::OK, login_response()),
                (StatusCode::OK, task_start_response("unstoppable-md5")),
                (
                    StatusCode::OK,
                    r#"{"success":true,"data":{"finished":false}}"#.to_owned(),
                ),
                (
                    StatusCode::OK,
                    r#"{"success":false,"error":{"code":407}}"#.to_owned(),
                ),
            ],
            move |index| {
                if index == 3 {
                    cancel_before_status_response.cancel();
                }
            },
        );
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        assert!(matches!(
            client.remote_content_md5("/share/file.bin", &cancellation),
            Err(Error::Cancelled)
        ));
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 5);
        assert!(String::from_utf8_lossy(&requests[4].body).contains("method=stop"));
    }

    #[test]
    fn a_directory_listing_without_data_is_not_treated_as_empty() {
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            getinfo_directories(&["/share", "/share/root"]),
            r#"{"success":true}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let error = client
            .remote_inventory(
                &RemoteRoot::parse("/share/root").unwrap(),
                &IgnoreRules::none(),
                &CancellationToken::default(),
            )
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "unexpected response during SYNO.FileStation.List.list: successful response contained no directory data for \"/share/root\""
        );
        assert_eq!(server.join().unwrap().len(), 4);
    }

    #[test]
    fn folder_creation_failures_are_reported_to_the_caller() {
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            r#"{"success":false,"error":{"code":1101}}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let error = client.create_folder("/share/root/new").unwrap_err();
        // A refusal of that one folder, naming it (ADV-R-1).
        assert_eq!(
            error.to_string(),
            "NAS refused SYNO.FileStation.CreateFolder.create of \"/share/root/new\" with code 1101: parent folder item-count limit exceeded"
        );
        assert_eq!(error.refused_remote_path(), Some("/share/root/new"));
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        let create = String::from_utf8_lossy(&requests[2].body);
        assert!(create.contains("api=SYNO.FileStation.CreateFolder"));
        assert!(create.contains("force_parent=true"));
    }

    #[test]
    fn a_server_copy_is_polled_until_it_finishes_before_content_is_verified() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let destination = "/share/root/new/report.bin";
        let digest = ContentMd5::from_content(b"report");
        let (url, server) = scripted_server(vec![
            write_probe_discovery(true),
            login_response(),
            task_start_response("slow-copy"),
            r#"{"success":true,"data":{"finished":false}}"#.to_owned(),
            r#"{"success":true,"data":{"finished":true}}"#.to_owned(),
            getinfo_file(destination, 6, None),
            scripted_binary_response(b"report"),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        client
            .copy_file_verified(
                &root,
                "/share/root/old/report.bin",
                destination,
                6,
                digest,
                &CancellationToken::default(),
            )
            .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 7);
        for index in [3, 4] {
            assert!(String::from_utf8_lossy(&requests[index].body).contains("method=status"));
        }
    }

    /// One transient failure on one poll of a copy that is running fine must not fail the run.
    ///
    /// The same fault, the same mechanism and the same remedy as
    /// `a_transient_failure_on_a_digest_poll_is_retried_rather_than_abandoning_the_file` — a 502
    /// from a reverse proxy on a status poll. The MD5 polls were routed through the retry predicate
    /// and these were left behind, so a copy-heavy content run failed on a fault its sibling
    /// survived, after its pre-deletes and directory creates had already happened.
    #[test]
    fn a_transient_failure_on_a_copy_status_poll_is_retried_rather_than_stopping_the_task() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let destination = "/share/root/new/report.bin";
        let digest = ContentMd5::from_content(b"report");
        let (url, server) = scripted_server_with_status(vec![
            (StatusCode::OK, write_probe_discovery(true)),
            (StatusCode::OK, login_response()),
            (StatusCode::OK, task_start_response("retried-copy")),
            (
                StatusCode::BAD_GATEWAY,
                "temporary proxy failure".to_owned(),
            ),
            (
                StatusCode::OK,
                r#"{"success":true,"data":{"finished":true}}"#.to_owned(),
            ),
            (StatusCode::OK, getinfo_file(destination, 6, None)),
            (StatusCode::OK, scripted_binary_response(b"report")),
        ]);
        let mut client = ApiClient::connect(&ClientOptions {
            base_url: url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 1,
        })
        .unwrap();
        client.login("alice", "password", None).unwrap();

        client
            .copy_file_verified(
                &root,
                "/share/root/old/report.bin",
                destination,
                6,
                digest,
                &CancellationToken::default(),
            )
            .expect("a retried poll still answers");

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 7);
        // Two status polls, the first retried, and no `method=stop` anywhere: the task was never
        // abandoned.
        assert_eq!(
            requests
                .iter()
                .filter(|request| String::from_utf8_lossy(&request.body).contains("method=status"))
                .count(),
            2
        );
        assert!(
            !requests
                .iter()
                .any(|request| String::from_utf8_lossy(&request.body).contains("method=stop"))
        );
    }

    /// The body reader itself is a cancellation point, with no observer and no rate limit.
    ///
    /// Those were the only two ways out before, and the copy fallback supplied neither: a Ctrl-C
    /// during a fallback upload kept streaming until `--timeout` expired.
    #[test]
    fn an_unobserved_unthrottled_read_still_observes_cancellation() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancellation = CancellationToken::default();
        let mut reader = ObservedReader {
            inner: std::io::Cursor::new(b"payload".to_vec()),
            observer: None,
            cancelled: Arc::clone(&cancelled),
            throttle: None,
            cancellation: cancellation.clone(),
            streamed: None,
            source_guard: None,
            retired: None,
        };
        assert_eq!(reader.read(&mut [0_u8; 3]).unwrap(), 3);

        cancellation.cancel();
        let error = reader.read(&mut [0_u8; 3]).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        // Latched, so `prioritize_observer_cancellation` reports the abandonment as cancellation
        // rather than as whatever transport error the aborted request produced.
        assert!(cancelled.load(Ordering::Acquire));
    }

    /// Every verification step after the upload lands is a fail-closed gate: if any of them cannot
    /// be proven, the probe reports failure and still cleans up after itself.
    #[test]
    fn write_probe_copy_phase_failures_all_fail_closed_and_clean_up() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let probe_path = "/share/root/.synology-drive-sync-probe-test-copy";
        let upload_path = format!("{probe_path}/{WRITE_PROBE_FILE_NAME}");
        let copy_directory = format!("{probe_path}/{WRITE_PROBE_COPY_DIRECTORY}");
        let copy_path = format!("{copy_directory}/{WRITE_PROBE_FILE_NAME}");
        let local = ProbeLocalFile::create(write_probe_fingerprint()).unwrap();
        let size = local.entry.size;
        let mtime_seconds = local.entry.mtime_ms.div_euclid(1000);
        let missing = r#"{"success":false,"error":{"code":408}}"#.to_owned();
        let succeeded = r#"{"success":true}"#.to_owned();

        // Responses 0..=10: everything up to and including the uploaded file's full fingerprint.
        let uploaded = || {
            vec![
                write_probe_discovery(true),
                login_response(),
                getinfo_directory("/share"),
                getinfo_directory("/share/root"),
                missing.clone(),
                succeeded.clone(),
                getinfo_directory(probe_path),
                r#"{"success":true,"data":{"total":0,"files":[]}}"#.to_owned(),
                succeeded.clone(),
                getinfo_file(&upload_path, size, None),
                md5_of(WRITE_PROBE_PAYLOAD)[0].clone(),
                md5_of(WRITE_PROBE_PAYLOAD)[1].clone(),
                getinfo_file(&upload_path, size, None),
                scripted_binary_response(WRITE_PROBE_PAYLOAD),
            ]
        };
        // Cleanup: four non-recursive deletes then a final absence check that succeeds.
        let cleanup = || {
            vec![
                missing.clone(),
                missing.clone(),
                succeeded.clone(),
                succeeded.clone(),
                missing.clone(),
            ]
        };

        // The uploaded file's own length does not match what was sent. The modification time it
        // reports is a fact rather than a gate (see
        // `a_write_probe_reports_a_destination_that_discards_the_uploaded_mtime`), so the length is
        // what this read is still allowed to refuse on.
        let mut responses = uploaded();
        responses.push(getinfo_file(&upload_path, size + 1, Some(mtime_seconds)));
        responses.extend(cleanup());
        let (client, server) = write_probe_client(responses);
        let failure = client
            .run_write_probe_with_local(
                &root,
                probe_path,
                &local.entry,
                &CancellationToken::default(),
            )
            .unwrap_err();
        assert!(
            matches!(&failure.cause, Error::ContentVerificationFailed(path) if *path == upload_path),
            "unexpected cause: {}",
            failure.cause
        );
        assert!(failure.report.upload_attempted);
        assert!(!failure.report.upload_verified);
        assert!(!failure.report.server_copy_attempted);
        assert!(failure.report.cleanup_completed);
        assert_eq!(server.join().unwrap().len(), 20);

        // The copy directory cannot be created.
        let mut responses = uploaded();
        responses.push(getinfo_file(&upload_path, size, Some(mtime_seconds)));
        responses.push(r#"{"success":false,"error":{"code":411}}"#.to_owned());
        responses.extend(cleanup());
        let (client, server) = write_probe_client(responses);
        let failure = client
            .run_write_probe_with_local(
                &root,
                probe_path,
                &local.entry,
                &CancellationToken::default(),
            )
            .unwrap_err();
        assert_eq!(
            failure.cause.to_string(),
            "Synology API SYNO.FileStation.CreateFolder.create failed with code 411: remote filesystem is read-only"
        );
        assert!(failure.report.upload_verified);
        assert!(!failure.report.server_copy_attempted);
        assert!(failure.report.cleanup_completed);
        assert_eq!(server.join().unwrap().len(), 21);

        // The copy task itself fails after the destination was prepared.
        let mut responses = uploaded();
        responses.extend([
            getinfo_file(&upload_path, size, Some(mtime_seconds)),
            succeeded.clone(),
            getinfo_directory(&copy_directory),
            r#"{"success":true,"data":{"total":0,"files":[]}}"#.to_owned(),
            missing.clone(),
            r#"{"success":false,"error":{"code":417}}"#.to_owned(),
        ]);
        responses.extend(cleanup());
        let (client, server) = write_probe_client(responses);
        let failure = client
            .run_write_probe_with_local(
                &root,
                probe_path,
                &local.entry,
                &CancellationToken::default(),
            )
            .unwrap_err();
        assert_eq!(
            failure.cause.to_string(),
            "Synology API SYNO.FileStation.CopyMove.start failed with code 417: remote input/output error"
        );
        assert!(failure.report.server_copy_attempted);
        assert!(!failure.report.server_copy_verified);
        assert!(failure.report.cleanup_completed);
        assert_eq!(server.join().unwrap().len(), 25);

        // The copy completes and its content matches, but its metadata does not.
        let mut responses = uploaded();
        responses.extend([
            getinfo_file(&upload_path, size, Some(mtime_seconds)),
            succeeded.clone(),
            getinfo_directory(&copy_directory),
            r#"{"success":true,"data":{"total":0,"files":[]}}"#.to_owned(),
            missing.clone(),
            task_start_response("probe-copy-task"),
            r#"{"success":true,"data":{"finished":true}}"#.to_owned(),
            getinfo_file(&copy_path, size, None),
            scripted_binary_response(WRITE_PROBE_PAYLOAD),
            getinfo_file(&copy_path, size, Some(mtime_seconds + 60)),
        ]);
        responses.extend(cleanup());
        let (client, server) = write_probe_client(responses);
        let failure = client
            .run_write_probe_with_local(
                &root,
                probe_path,
                &local.entry,
                &CancellationToken::default(),
            )
            .unwrap_err();
        assert!(
            matches!(&failure.cause, Error::RemoteSnapshotChanged(path) if *path == copy_path),
            "unexpected cause: {}",
            failure.cause
        );
        assert!(failure.report.server_copy_attempted);
        assert!(!failure.report.server_copy_verified);
        assert!(failure.report.cleanup_completed);
        assert_eq!(server.join().unwrap().len(), 29);
    }

    /// The write probe answers, rather than fails on, the one question about a destination the
    /// repository cannot decide: does DSM keep the modification time an upload sends?
    ///
    /// `Upload` sends `mtime` in milliseconds and every comparison reads whole seconds back from
    /// File Station, and no test outside a mock written from the same assumption asserts the two
    /// agree. A destination that discards the field makes every `metadata` and `content` run report
    /// unchanged files as differing, re-upload the whole tree, and never reconcile — so the probe
    /// reports it as a finding an operator can read on their own NAS, and does not turn the write
    /// test into a failure whose message names a snapshot rather than the cause.
    #[test]
    fn a_write_probe_reports_a_destination_that_discards_the_uploaded_mtime() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let probe_path = "/share/root/.synology-drive-sync-probe-test-mtime";
        let upload_path = format!("{probe_path}/{WRITE_PROBE_FILE_NAME}");
        let local = ProbeLocalFile::create(write_probe_fingerprint()).unwrap();
        let size = local.entry.size;
        let mtime_seconds = local.entry.mtime_ms.div_euclid(1000);
        let missing = r#"{"success":false,"error":{"code":408}}"#.to_owned();
        let succeeded = r#"{"success":true}"#.to_owned();

        // No server copy, so the probe ends after the uploaded file is read back.
        let responses = vec![
            write_probe_discovery(false),
            login_response(),
            getinfo_directory("/share"),
            getinfo_directory("/share/root"),
            missing.clone(),
            succeeded.clone(),
            getinfo_directory(probe_path),
            r#"{"success":true,"data":{"total":0,"files":[]}}"#.to_owned(),
            succeeded.clone(),
            getinfo_file(&upload_path, size, None),
            md5_of(WRITE_PROBE_PAYLOAD)[0].clone(),
            md5_of(WRITE_PROBE_PAYLOAD)[1].clone(),
            getinfo_file(&upload_path, size, None),
            scripted_binary_response(WRITE_PROBE_PAYLOAD),
            // DSM reports its own clock rather than the second the upload sent.
            getinfo_file(&upload_path, size, Some(mtime_seconds + 3_600)),
            // Cleanup: the copy paths are absent, the upload and directory are removed, and the
            // final absence check succeeds.
            missing.clone(),
            missing.clone(),
            succeeded.clone(),
            succeeded.clone(),
            missing.clone(),
        ];
        let (client, server) = write_probe_client(responses);

        let report = client
            .run_write_probe_with_local(
                &root,
                probe_path,
                &local.entry,
                &CancellationToken::default(),
            )
            .expect("a destination that dropped the mtime still passed the write probe");

        assert!(report.upload_verified);
        assert_eq!(report.mtime_preserved, Some(false));
        assert_eq!(report.reported_mtime_seconds, Some(mtime_seconds + 3_600));
        assert_eq!(report.uploaded_mtime_seconds, mtime_seconds);
        assert!(report.cleanup_completed);
        // The same fact reaches a sync run through the client, because the probe uses the same
        // observation the upload path does.
        assert!(client.remote_mtime_unhonoured());
        server.join().unwrap();
    }

    /// A destination that keeps the modification time says so, and says it positively: `None`
    /// would mean the question was never asked.
    #[test]
    fn a_write_probe_reports_a_destination_that_preserves_the_uploaded_mtime() {
        let root = RemoteRoot::parse("/share/root").unwrap();
        let probe_path = "/share/root/.synology-drive-sync-probe-test-mtime-ok";
        let upload_path = format!("{probe_path}/{WRITE_PROBE_FILE_NAME}");
        let local = ProbeLocalFile::create(write_probe_fingerprint()).unwrap();
        let size = local.entry.size;
        let mtime_seconds = local.entry.mtime_ms.div_euclid(1000);
        let missing = r#"{"success":false,"error":{"code":408}}"#.to_owned();
        let succeeded = r#"{"success":true}"#.to_owned();

        let responses = vec![
            write_probe_discovery(false),
            login_response(),
            getinfo_directory("/share"),
            getinfo_directory("/share/root"),
            missing.clone(),
            succeeded.clone(),
            getinfo_directory(probe_path),
            r#"{"success":true,"data":{"total":0,"files":[]}}"#.to_owned(),
            succeeded.clone(),
            getinfo_file(&upload_path, size, None),
            md5_of(WRITE_PROBE_PAYLOAD)[0].clone(),
            md5_of(WRITE_PROBE_PAYLOAD)[1].clone(),
            getinfo_file(&upload_path, size, None),
            scripted_binary_response(WRITE_PROBE_PAYLOAD),
            getinfo_file(&upload_path, size, Some(mtime_seconds)),
            missing.clone(),
            missing.clone(),
            succeeded.clone(),
            succeeded.clone(),
            missing.clone(),
        ];
        let (client, server) = write_probe_client(responses);

        let report = client
            .run_write_probe_with_local(
                &root,
                probe_path,
                &local.entry,
                &CancellationToken::default(),
            )
            .expect("a healthy destination passes the write probe");

        assert_eq!(report.mtime_preserved, Some(true));
        assert!(!client.remote_mtime_unhonoured());
        server.join().unwrap();
    }

    /// `query=all` returns entries authored by whoever wrote each installed package, so one bad
    /// entry must cost a line of output rather than the whole enumeration.
    #[test]
    fn full_api_enumeration_skips_entries_it_cannot_read_instead_of_failing() {
        let catalogue_body = serde_json::json!({
            "success": true,
            "data": {
                "SYNO.API.Auth": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7},
                "SYNO.FileStation.List": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                // A third-party package advertising a shape the documented map does not use.
                "SYNO.Third.Party": 42,
                // Present, but with no version range: reportable, and honestly unanswerable.
                "SYNO.Partial.Entry": {"path": "entry.cgi"},
            }
        })
        .to_string();
        let (url, server) = scripted_server(vec![browser_discovery(), catalogue_body]);
        let client = browsing_test_client(url);

        let catalogue = client.enumerate_all_apis().unwrap();
        assert_eq!(catalogue.apis.len(), 3);
        assert_eq!(catalogue.unusable_entries, 1);
        assert_eq!(
            catalogue.apis["SYNO.FileStation.List"].offers_version(2),
            Some(true)
        );
        assert_eq!(
            catalogue.apis["SYNO.FileStation.List"].offers_version(3),
            Some(false)
        );
        // No range advertised is not the same answer as "no".
        assert_eq!(catalogue.apis["SYNO.Partial.Entry"].offers_version(1), None);

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(String::from_utf8_lossy(&requests[1].body).contains("query=all"));
    }

    /// The enumeration reuses discovery's `entry.cgi` to `query.cgi` fallback: this request is
    /// subject to exactly the same reverse-proxy misrouting the fallback exists to survive.
    #[test]
    fn full_api_enumeration_falls_back_to_query_cgi_and_reports_both_routes() {
        let catalogue_body = serde_json::json!({
            "success": true,
            "data": {"SYNO.API.Auth": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7}}
        })
        .to_string();
        let (url, server) = scripted_server_with_status(vec![
            (StatusCode::OK, browser_discovery()),
            (StatusCode::BAD_GATEWAY, "no route".to_owned()),
            (StatusCode::OK, catalogue_body),
        ]);
        let client = browsing_test_client(url);
        let catalogue = client.enumerate_all_apis().unwrap();
        assert_eq!(catalogue.apis.len(), 1);
        let requests = server.join().unwrap();
        assert!(requests[1].request_line.contains("/webapi/entry.cgi"));
        assert!(requests[2].request_line.contains("/webapi/query.cgi"));

        // Both routes failing is reported as one message naming both, not as a bare timeout.
        let (url, server) = scripted_server_with_status(vec![
            (StatusCode::OK, browser_discovery()),
            (StatusCode::BAD_GATEWAY, "no route".to_owned()),
            (StatusCode::BAD_GATEWAY, "no route".to_owned()),
        ]);
        let client = browsing_test_client(url);
        let error = client.enumerate_all_apis().unwrap_err();
        let rendered = rendered_error(&error);
        assert!(
            rendered.contains("entry.cgi"),
            "unexpected error: {rendered}"
        );
        assert!(
            rendered.contains("query.cgi fallback"),
            "unexpected error: {rendered}"
        );
        server.join().unwrap();
    }

    /// The ablation must vary only the channel, and it must vary it on the wire.
    #[test]
    fn the_session_channel_probe_presents_exactly_the_channels_it_names() {
        let ok = r#"{"success":true,"data":{"total":0,"shares":[]}}"#.to_owned();
        let rejected = r#"{"success":false,"error":{"code":119}}"#.to_owned();
        let (url, server) = scripted_server(vec![
            browser_discovery(),
            login_response(),
            ok.clone(),
            ok,
            rejected.clone(),
            rejected,
        ]);
        let mut client = browsing_test_client(url);
        client.login("alice", "password", None).unwrap();

        let probes = client
            .probe_session_channels("no second login was attempted at this level")
            .unwrap();
        assert_eq!(
            probes.map(|probe| probe.channels),
            SessionChannels::ABLATION_ORDER
        );
        assert!(probes[0].accepted() && probes[1].accepted());
        assert!(!probes[2].accepted() && probes[2].session_rejected());
        assert_eq!(probes[2].dsm_code, Some(119));
        assert_eq!(probes[3].http_status, Some(200));
        // The tokenless-login variant needs a session this client cannot create, so it reports
        // that it did not run rather than contributing a rejection nothing observed.
        assert!(!probes[4].ran());
        assert_eq!(
            probes[4].skipped,
            Some("no second login was attempted at this level")
        );

        let requests = server.join().unwrap();
        let shape = |request: &CapturedRequest| {
            let body = String::from_utf8_lossy(&request.body).into_owned();
            let header = |name: &str| {
                request
                    .headers
                    .iter()
                    .any(|(key, _)| key.eq_ignore_ascii_case(name))
            };
            (
                body.contains("_sid="),
                body.contains("SynoToken="),
                header("cookie"),
                header(X_SYNO_TOKEN_HEADER),
            )
        };
        // All, then the SID field alone, then the cookie alone, then the token header alone.
        assert_eq!(
            requests[2..].iter().map(shape).collect::<Vec<_>>(),
            [
                (true, true, true, true),
                (true, true, false, false),
                (false, false, true, false),
                (false, false, false, true),
            ]
        );
        // No probe ever presents a session identifier the login did not produce.
        for request in &requests[2..] {
            let body = String::from_utf8_lossy(&request.body);
            assert!(
                body.contains("method=list_share"),
                "unexpected body: {body}"
            );
            assert!(body.contains("limit=1"), "unexpected body: {body}");
        }
    }

    /// The tokenless ablation variant is only worth anything if the login really omits the flag.
    ///
    /// `enable_syno_token=yes` is what makes DSM treat a session as the browser-style,
    /// cookie-and-header kind. The variant exists to find out whether that is why a DSM refuses
    /// the documented `_sid` parameter path, so a login that quietly kept sending the flag would
    /// answer a different question while looking like it answered this one.
    #[test]
    fn a_tokenless_login_omits_the_flag_and_presents_only_the_documented_field() {
        let (url, server) = scripted_server(vec![
            required_discovery(),
            // DSM issues no SynoToken to a login that did not ask for one.
            r#"{"success":true,"data":{"sid":"tokenless-session"}}"#.to_owned(),
            r#"{"success":true,"data":{"total":0,"shares":[]}}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client
            .login_without_syno_token("alice", "password", None)
            .unwrap();
        let probe = client.probe_tokenless_sid_field().unwrap();
        assert!(probe.ran());
        assert!(probe.accepted());
        assert_eq!(
            probe.channels,
            SessionChannels::SidFieldOnlyTokenlessLogin,
            "the probe must report the variant it actually ran"
        );

        let requests = server.join().unwrap();
        let login = String::from_utf8_lossy(&requests[1].body).into_owned();
        assert!(
            !login.contains("enable_syno_token"),
            "the tokenless login must not ask for a token: {login}"
        );
        assert!(login.contains("format=sid"));
        let probed = String::from_utf8_lossy(&requests[2].body).into_owned();
        assert!(probed.contains("_sid="), "unexpected probe body: {probed}");
        assert!(
            !probed.contains("SynoToken="),
            "the variant presents the documented field alone: {probed}"
        );
        for header in ["cookie", X_SYNO_TOKEN_HEADER] {
            assert!(
                !requests[2]
                    .headers
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case(header)),
                "the variant must attach no {header} header"
            );
        }
    }

    /// The ordinary login is unchanged by the tokenless one existing.
    #[test]
    fn the_ordinary_login_still_negotiates_a_syno_token() {
        let (url, server) = scripted_server(vec![required_discovery(), login_response()]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let requests = server.join().unwrap();
        let login = String::from_utf8_lossy(&requests[1].body).into_owned();
        assert!(
            login.contains("enable_syno_token=yes"),
            "unexpected login body: {login}"
        );
    }

    #[test]
    fn session_channel_selectors_and_probe_placeholders_are_self_consistent() {
        for channels in SessionChannels::ABLATION_ORDER {
            let probe = ChannelProbe::unrun(channels);
            assert!(!probe.accepted());
            assert!(!probe.session_rejected());
            assert_eq!(probe.channels, channels);
            assert!(!channels.as_str().is_empty());
            assert!(!channels.describe().is_empty());
        }
        assert!(SessionChannels::All.sends_cookie_header());
        assert!(SessionChannels::All.sends_token_header());
        assert!(SessionChannels::All.sends_sid_field());
        assert!(SessionChannels::All.sends_token_field());
        assert!(SessionChannels::SidFieldOnly.sends_sid_field());
        assert!(SessionChannels::SidFieldOnly.sends_token_field());
        assert!(!SessionChannels::SidFieldOnly.sends_cookie_header());
        assert!(!SessionChannels::SidFieldOnly.sends_token_header());
        assert!(SessionChannels::CookieOnly.sends_cookie_header());
        assert!(!SessionChannels::CookieOnly.sends_sid_field());
        assert!(SessionChannels::TokenHeaderOnly.sends_token_header());
        assert!(!SessionChannels::TokenHeaderOnly.sends_cookie_header());
        // Every ablation variant has a distinct name, or the report could not tell them apart.
        let names = SessionChannels::ABLATION_ORDER
            .map(SessionChannels::as_str)
            .into_iter()
            .collect::<BTreeSet<_>>();
        assert_eq!(names.len(), SESSION_CHANNEL_VARIANTS);
        // An unauthenticated client has no session to ablate and says so rather than sending one.
        let (url, server) = scripted_server(vec![browser_discovery()]);
        let client = browsing_test_client(url);
        assert!(client.probe_session_channels("unavailable").is_err());
        server.join().unwrap();
    }

    /// `SYNO.FileStation.Info.get` is the only documented non-admin call that names the host.
    ///
    /// The third response is the one a real DSM 7.2 sends, and the reason this probe reported
    /// `decode` twice per run against a healthy NAS: `support_virtual_protocol` arrives as a JSON
    /// array rather than the comma-separated string the guide documents, and `support_virtual` --
    /// which the guide's worked example uses for the same list -- is an unrelated object of mount
    /// toggles. Reading both through one serde alias made every DSM 7 answer undecodable.
    #[test]
    fn file_station_info_reads_every_shape_dsm_answers_with() {
        let documented = serde_json::json!({
            "success": true,
            "data": {
                "hostname": "DiskStation",
                "is_manager": true,
                "support_sharing": true,
                "support_virtual_protocol": "cifs,nfs,iso"
            }
        })
        .to_string();
        // Synology's own guide uses the other spelling in its worked example.
        let worked_example = serde_json::json!({
            "success": true,
            "data": {"hostname": "Other Station", "support_virtual": "cifs"}
        })
        .to_string();
        let dsm_seven = serde_json::json!({
            "success": true,
            "data": {
                "enable_list_usergrp": false,
                "hostname": "nascheckoffice",
                "is_manager": true,
                "items": [{"gid": 100}],
                "support_file_request": true,
                "support_sharing": true,
                "support_vfs": true,
                "support_virtual": {"enable_iso_mount": true, "enable_remote_mount": true},
                "support_virtual_protocol": ["cifs", "nfs", "iso"],
                "system_codepage": "enu",
                "uid": 1026
            }
        })
        .to_string();
        // Nothing but the envelope: every member is optional, so a probe degrades to "not
        // reported" instead of failing the section it is diagnosing.
        let bare = serde_json::json!({"success": true, "data": {}}).to_string();
        let (url, server) = scripted_server(vec![
            info_discovery(),
            login_response(),
            documented,
            worked_example,
            dsm_seven,
            bare,
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();

        let first = client.file_station_info().unwrap();
        assert_eq!(
            first.hostname.map(|host| host.as_str().to_owned()),
            Some("DiskStation".to_owned())
        );
        assert_eq!(first.is_manager, Some(true));
        assert_eq!(first.support_sharing, Some(true));
        assert_eq!(
            first
                .support_virtual_protocol
                .map(|protocols| protocols.as_str().to_owned()),
            Some("cifs,nfs,iso".to_owned())
        );

        let second = client.file_station_info().unwrap();
        // Sanitized on the way in: a host name is server-supplied text, not terminal formatting.
        assert_eq!(
            second.hostname.map(|host| host.as_str().to_owned()),
            Some("Other_Station".to_owned())
        );
        assert_eq!(second.is_manager, None, "DSM did not say, so neither do we");
        assert_eq!(second.support_sharing, None);
        assert_eq!(
            second
                .support_virtual_protocol
                .map(|protocols| protocols.as_str().to_owned()),
            Some("cifs".to_owned()),
            "the guide's worked-example spelling still reads when it carries protocol names"
        );

        let third = client.file_station_info().unwrap();
        assert_eq!(
            third.hostname.map(|host| host.as_str().to_owned()),
            Some("nascheckoffice".to_owned())
        );
        assert_eq!(third.is_manager, Some(true));
        assert_eq!(
            third
                .support_virtual_protocol
                .map(|protocols| protocols.as_str().to_owned()),
            Some("cifs,nfs,iso".to_owned()),
            "the array form is joined the way the guide's prose describes the value"
        );

        let fourth = client.file_station_info().unwrap();
        assert_eq!(fourth, FileStationInfo::default());
        server.join().unwrap();
    }

    /// A capability probe names its own API and reports how DSM answered, nothing more.
    #[test]
    fn a_capability_probe_reports_the_dsm_answer_without_interpreting_it() {
        let (url, server) = scripted_server(vec![
            info_discovery(),
            login_response(),
            r#"{"success":true,"data":{"total":0,"folders":[]}}"#.to_owned(),
            r#"{"success":false,"error":{"code":105}}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();

        let spec = || CapabilityProbeSpec {
            api: "SYNO.FileStation.VirtualFolder",
            method: "list",
            version: 2,
            cgi_path: "entry.cgi",
            parameters: vec![pair("limit", "1")],
        };
        let works = client.probe_capability(spec()).unwrap();
        assert_eq!(works.api, "SYNO.FileStation.VirtualFolder");
        assert_eq!(works.method, "list");
        assert_eq!(works.version, 2);
        assert_eq!(works.outcome, RequestOutcome::Ok);
        assert_eq!(works.dsm_code, None);

        let refused = client.probe_capability(spec()).unwrap();
        assert_eq!(refused.outcome, RequestOutcome::DsmError);
        assert_eq!(refused.dsm_code, Some(105));

        // A CGI path that would leave the configured origin is refused before any request.
        let escaping = client.probe_capability(CapabilityProbeSpec {
            api: "SYNO.FileStation.VirtualFolder",
            method: "list",
            version: 2,
            cgi_path: "../../elsewhere.cgi",
            parameters: Vec::new(),
        });
        assert!(escaping.is_err());
        server.join().unwrap();
    }

    /// The permission check's walk is the resolution: reporting it costs no extra request.
    #[test]
    fn the_destination_walk_is_reported_component_by_component() {
        let root = RemoteRoot::parse("/team/year/quarter").unwrap();

        // Every component exists.
        let (url, server) = scripted_server(vec![
            write_probe_discovery(false),
            login_response(),
            getinfo_directories(&["/team", "/team/year", "/team/year/quarter"]),
            r#"{"success":true}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let (resolution, check) = client.verify_destination_writable_with_resolution(&root);
        assert!(check.unwrap().destination_exists);
        assert!(resolution.fully_resolved());
        assert!(!resolution.share_root_missing());
        assert_eq!(resolution.total_components, 3);
        assert_eq!(
            resolution
                .segments
                .iter()
                .map(|segment| (segment.path.as_str(), segment.depth, segment.exists))
                .collect::<Vec<_>>(),
            [
                ("/team", 1, true),
                ("/team/year", 2, true),
                ("/team/year/quarter", 3, true)
            ]
        );
        assert_eq!(
            resolution
                .nearest_existing()
                .map(|segment| segment.path.as_str()),
            Some("/team/year/quarter")
        );
        server.join().unwrap();

        // The last component is missing: the walk stops there and names it.
        let (url, server) = scripted_server(vec![
            write_probe_discovery(false),
            login_response(),
            getinfo_combined(&[
                getinfo_directories(&["/team", "/team/year"]),
                getinfo_absent("/team/year/quarter"),
            ]),
            r#"{"success":true}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let (resolution, check) = client.verify_destination_writable_with_resolution(&root);
        assert!(!check.unwrap().destination_exists);
        assert!(!resolution.fully_resolved());
        assert_eq!(resolution.first_missing, Some(3));
        assert!(!resolution.share_root_missing());
        assert_eq!(resolution.segments.last().unwrap().dsm_code, Some(408));
        assert_eq!(
            resolution
                .nearest_existing()
                .map(|segment| segment.path.as_str()),
            Some("/team/year")
        );
        server.join().unwrap();

        // The share itself is missing: a different fault, and the walk says so.
        let (url, server) = scripted_server(vec![
            write_probe_discovery(false),
            login_response(),
            getinfo_combined(&[
                getinfo_absent("/team"),
                getinfo_absent("/team/year"),
                getinfo_absent("/team/year/quarter"),
            ]),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let (resolution, check) = client.verify_destination_writable_with_resolution(&root);
        assert!(matches!(check.unwrap_err(), Error::ShareNotWritable(share) if share == "team"));
        assert!(resolution.share_root_missing());
        assert!(resolution.nearest_existing().is_none());
        server.join().unwrap();
    }

    /// A mount boundary and a non-directory ancestor both stop the walk, and both are recorded.
    #[test]
    fn the_destination_walk_records_the_component_that_stopped_it() {
        let root = RemoteRoot::parse("/team/mounted/child").unwrap();
        let mounted = serde_json::json!({
            "success": true,
            "data": {"files": [{
                "path": "/team/mounted",
                "name": "mounted",
                "isdir": true,
                "additional": {"mount_point_type": "cifs"}
            }]}
        })
        .to_string();
        let (url, server) = scripted_server(vec![
            write_probe_discovery(false),
            login_response(),
            getinfo_combined(&[
                getinfo_directory("/team"),
                mounted,
                getinfo_absent("/team/mounted/child"),
            ]),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let (resolution, check) = client.verify_destination_writable_with_resolution(&root);
        assert!(matches!(check.unwrap_err(), Error::RemoteMountRoot { .. }));
        assert_eq!(resolution.segments.len(), 2);
        assert!(resolution.segments[1].mount_boundary);
        assert!(resolution.segments[1].exists);
        server.join().unwrap();

        // An ancestor that exists but is a file stops the walk too, and is recorded as existing
        // and not a directory rather than as absent.
        let (url, server) = scripted_server(vec![
            write_probe_discovery(false),
            login_response(),
            getinfo_combined(&[
                getinfo_file("/team", 12, None),
                getinfo_absent("/team/mounted"),
                getinfo_absent("/team/mounted/child"),
            ]),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let (resolution, check) = client.verify_destination_writable_with_resolution(&root);
        assert!(check.is_err());
        assert!(resolution.segments[0].exists);
        assert!(!resolution.segments[0].is_directory);
        assert_eq!(resolution.first_missing, None);
        server.join().unwrap();

        // A transport-shaped failure mid-walk records the component it stopped on.
        let (url, server) = scripted_server(vec![
            write_probe_discovery(false),
            login_response(),
            getinfo_combined(&[
                getinfo_directory("/team"),
                serde_json::json!({"success": true, "data": {"files": [{"code": 105, "path": "/team/mounted"}]}})
                    .to_string(),
                getinfo_absent("/team/mounted/child"),
            ]),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let (resolution, check) = client.verify_destination_writable_with_resolution(&root);
        assert_eq!(check.unwrap_err().api_code(), Some(105));
        assert_eq!(resolution.segments.len(), 2);
        assert_eq!(resolution.segments[1].dsm_code, Some(105));
        assert!(!resolution.segments[1].exists);
        server.join().unwrap();
    }

    /// Every requirement this tool declares is one it can actually name a version for.
    #[test]
    fn the_declared_api_requirements_are_coherent() {
        let mut seen = BTreeSet::new();
        for requirement in API_REQUIREMENTS {
            assert!(
                seen.insert(requirement.api),
                "{} is declared twice",
                requirement.api
            );
            assert!(requirement.version >= 1);
            assert!(!requirement.purpose.is_empty());
            assert!(
                DISCOVERY_APIS.contains(&requirement.api),
                "{} is required but never discovered",
                requirement.api
            );
        }
        // The allowlist and the requirement table describe the same set, so neither can drift.
        assert_eq!(seen.len(), DISCOVERY_APIS.len());
    }

    /// A least-privilege client, for the diagnostics that need only Auth and List.
    fn browsing_test_client(base_url: String) -> ApiClient {
        ApiClient::connect_for_browsing(&ClientOptions {
            base_url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(5),
            retries: 0,
        })
        .unwrap()
    }

    /// Discovery covering only the APIs the info and capability probes need.
    fn info_discovery() -> String {
        serde_json::json!({
            "success": true,
            "data": {
                "SYNO.API.Auth": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7},
                "SYNO.FileStation.Info": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.List": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CreateFolder": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.Upload": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
                "SYNO.FileStation.CheckPermission": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 3}
            }
        })
        .to_string()
    }

    fn variables(pairs: &[(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        let map = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect::<HashMap<_, _>>();
        move |name| map.get(name).cloned()
    }

    /// ADV-R-9: the forward proxy reported is the one reqwest will use, by reqwest's own rules.
    #[test]
    fn the_reported_forward_proxy_follows_the_rules_reqwest_applies() {
        let https = Url::parse("https://nas.example.com:5001/").unwrap();
        let http = Url::parse("http://192.168.1.20:5000/").unwrap();
        let proxy = |variable: &'static str, url: &str| {
            Some(ForwardProxy {
                variable,
                url: url.to_owned(),
            })
        };

        assert_eq!(forward_proxy_from(&https, variables(&[])), None);
        // Credentials are never kept.
        assert_eq!(
            forward_proxy_from(
                &https,
                variables(&[("HTTPS_PROXY", "http://user:secret@proxy:3128")])
            ),
            proxy("HTTPS_PROXY", "http://proxy:3128/")
        );
        // A scheme's own variable only; ALL_PROXY is the fallback for both.
        assert_eq!(
            forward_proxy_from(&https, variables(&[("HTTP_PROXY", "http://proxy:3128")])),
            None
        );
        assert_eq!(
            forward_proxy_from(&http, variables(&[("all_proxy", "socks5://proxy:1080")])),
            proxy("all_proxy", "socks5://proxy:1080")
        );
        assert_eq!(
            forward_proxy_from(&http, variables(&[("http_proxy", "proxy:3128")])),
            proxy("http_proxy", "proxy:3128")
        );
        // The upper-case spelling wins when it is set, even empty; empty means none.
        assert_eq!(
            forward_proxy_from(
                &http,
                variables(&[("HTTP_PROXY", ""), ("http_proxy", "http://proxy:3128")])
            ),
            None
        );
        // NO_PROXY: a domain suffix, `*`, an address and a network all exempt.
        let set = [
            ("HTTPS_PROXY", "http://proxy:3128"),
            ("HTTP_PROXY", "http://proxy:3128"),
        ];
        for no_proxy in [".example.com", "example.com", "*", "nas.example.com"] {
            let mut pairs = set.to_vec();
            pairs.push(("NO_PROXY", no_proxy));
            assert_eq!(
                forward_proxy_from(&https, variables(&pairs)),
                None,
                "{no_proxy}"
            );
        }
        for no_proxy in [
            "192.168.1.20",
            "192.168.0.0/16",
            "localhost, 192.168.1.0/24",
        ] {
            let mut pairs = set.to_vec();
            pairs.push(("no_proxy", no_proxy));
            assert_eq!(
                forward_proxy_from(&http, variables(&pairs)),
                None,
                "{no_proxy}"
            );
        }
        for no_proxy in ["ample.com", "192.168.2.0/24", "10.0.0.1"] {
            let mut pairs = set.to_vec();
            pairs.push(("NO_PROXY", no_proxy));
            assert!(
                forward_proxy_from(&https, variables(&pairs)).is_some(),
                "{no_proxy}"
            );
            assert!(
                forward_proxy_from(&http, variables(&pairs)).is_some(),
                "{no_proxy}"
            );
        }
        // A CGI environment uses no proxy at all.
        assert_eq!(
            forward_proxy_from(
                &https,
                variables(&[
                    ("HTTPS_PROXY", "http://proxy:3128"),
                    ("REQUEST_METHOD", "GET")
                ])
            ),
            None
        );
    }

    /// ADV-R-1: which DSM codes are a refusal of one path, and which concern every path.
    /// RE-10: a 1100 is split by the inner code DSM gave with it.
    #[test]
    fn a_folder_creation_failure_is_classed_by_its_inner_code() {
        let create = |inner: Option<i64>| Error::Api {
            api: "SYNO.FileStation.CreateFolder".to_owned(),
            operation: "create".to_owned(),
            code: 1100,
            description: ": folder creation failed".to_owned(),
            details: inner
                .map(|code| vec![serde_json::json!({ "code": code })])
                .unwrap_or_default(),
        };
        let permission = classify_path_refusal(create(Some(407)), "/share/x");
        assert_eq!(
            permission.refusal_class(),
            Some(crate::error::RefusalClass::Permission)
        );
        assert!(permission.to_string().contains("1100"), "{permission}");
        let name = classify_path_refusal(create(Some(418)), "/share/x");
        assert_eq!(name.refusal_class(), Some(crate::error::RefusalClass::Name));
        for inner in [411, 415, 416] {
            let full = classify_path_refusal(create(Some(inner)), "/share/x");
            assert!(
                matches!(full, Error::Api { code: 1100, .. }),
                "{inner}: a full or read-only volume fails the run: {full:?}"
            );
        }
        let unknown = classify_path_refusal(create(None), "/share/x");
        assert_eq!(
            unknown.refusal_class(),
            Some(crate::error::RefusalClass::CreateFailed)
        );
    }

    /// G-5: every code that becomes a refusal of one path has a class of its own; only 1100
    /// without an inner code, and any code added later without one, take the catch-all, which
    /// trips like every class.
    #[test]
    fn every_per_path_refusal_code_has_a_class() {
        for code in 0..=2000 {
            if is_per_path_refusal_code(code) && code != 1100 {
                assert_ne!(
                    crate::error::RefusalClass::of_code(code),
                    crate::error::RefusalClass::CreateFailed,
                    "{code}"
                );
            }
        }
    }

    /// DSM's inner codes survive as bare numbers for authenticated APIs; nothing else does.
    #[test]
    fn inner_error_codes_keep_only_the_numbers() {
        let kept = inner_error_codes(serde_json::json!([
            {"code": 407, "path": "/share/reflected-secret"},
            {"path": "/share/no-code"}
        ]));
        assert_eq!(kept, [serde_json::json!({ "code": 407 })]);
    }

    #[test]
    fn only_codes_about_the_path_become_a_per_path_refusal() {
        let api = |code| Error::Api {
            api: "SYNO.FileStation.Upload".to_owned(),
            operation: "upload".to_owned(),
            code,
            description: api_error_description("SYNO.FileStation.Upload", code)
                .map(|text| format!(": {text}"))
                .unwrap_or_default(),
            details: Vec::new(),
        };
        for code in [105, 400, 407, 414, 418, 1100, 1101, 1802, 1804] {
            let error = classify_path_refusal(api(code), "/share/x");
            assert_eq!(error.refused_remote_path(), Some("/share/x"), "{code}");
            assert_eq!(error.api_code(), Some(code));
            assert!(
                error.to_string().starts_with(
                    "NAS refused SYNO.FileStation.Upload.upload of \"/share/x\" with code"
                ),
                "{error}"
            );
        }
        for code in [106, 107, 119, 402, 408, 411, 415, 416, 417] {
            let error = classify_path_refusal(api(code), "/share/x");
            assert!(matches!(error, Error::Api { .. }), "{code}");
            assert!(error.to_string().contains("(path \"/share/x\")"), "{error}");
        }
        let local = classify_path_refusal(Error::SourceChanged(PathBuf::from("a")), "/share/x");
        assert!(matches!(local, Error::SourceChanged(_)));
    }

    /// ADV-R-3: a CopyMove status error that reports the task failed, as DSM documents it.
    #[test]
    fn copy_status_codes_that_report_a_failed_task_are_recognised() {
        let status = |code| Error::Api {
            api: "SYNO.FileStation.CopyMove".to_owned(),
            operation: "status".to_owned(),
            code,
            description: String::new(),
            details: Vec::new(),
        };
        for code in [
            1000, 1001, 1002, 1003, 1004, 1005, 1006, 1007, 414, 415, 416, 418,
        ] {
            assert!(copy_status_reports_failed_task(&status(code)), "{code}");
        }
        for code in [105, 106, 119, 408, 599, 1100] {
            assert!(!copy_status_reports_failed_task(&status(code)), "{code}");
        }
    }

    #[test]
    fn a_skipped_remote_entry_displays_its_name_escaped() {
        let entry = SkippedRemoteEntry {
            parent: "photos".to_owned(),
            name: "Icon\r".to_owned(),
            remote_path: "/share/photos/Icon\r".to_owned(),
            kind: EntryKind::File,
            reason: RemoteSkipReason::UnrepresentableName,
            excluded: false,
            cause: "control characters are not allowed".to_owned(),
        };
        assert_eq!(entry.display(), "photos/Icon\\r");
        assert!(
            entry
                .detail()
                .contains("control characters are not allowed")
        );
        assert_eq!(
            RemoteSkipReason::UnrepresentableName.as_str(),
            "unrepresentable-remote-name"
        );
    }

    /// ADV-R-5: realistic DSM real paths for ordinary entries are never mistaken for links. Only the
    /// relation to the folder's real path is checked, in a spelling-insensitive form.
    #[test]
    fn ordinary_real_paths_are_not_links_however_dsm_spells_them() {
        let nfd = "cafe\u{301}";
        let nfc = "caf\u{e9}";
        let ordinary = [
            // Volume-prefixed real paths for a walked `/share/dir`.
            ("/volume1/share/dir", "a.txt", "/volume1/share/dir/a.txt"),
            // Trailing slashes on either side.
            ("/volume1/share/dir/", "a.txt", "/volume1/share/dir/a.txt"),
            ("/volume1/share/dir", "sub", "/volume1/share/dir/sub/"),
            // A name listed NFD whose real path is reported NFC, and the reverse.
            ("/volume1/share", nfd, "/volume1/share/caf\u{e9}"),
            ("/volume1/share", nfc, "/volume1/share/cafe\u{301}"),
            // A share on another volume, and an encrypted share's own prefix.
            ("/volume2/backup", "a.txt", "/volume2/backup/a.txt"),
            (
                "/volume1/@secret@/docs",
                "a.txt",
                "/volume1/@secret@/docs/a.txt",
            ),
            (
                "/volumeUSB1/usbshare1-2",
                "a.txt",
                "/volumeUSB1/usbshare1-2/a.txt",
            ),
        ];
        for (parent, name, real) in ordinary {
            assert_eq!(
                linked_entry_cause(parent, name, Some(real)),
                None,
                "{parent:?} + {name:?} vs {real:?}"
            );
        }
        let linked = [
            ("/volume1/share/dir", "link", Some("/volume1/other")),
            (
                "/volume1/share/dir",
                "link",
                Some("/volume2/share/dir/link"),
            ),
            ("/volume1/share/dir", "link", Some("share/dir/link")),
            ("/volume1/share/dir", "link", None),
        ];
        for (parent, name, real) in linked {
            assert!(
                linked_entry_cause(parent, name, real).is_some(),
                "{parent:?} + {name:?} vs {real:?}"
            );
        }
        // RR-6: letter case is not folded. On a case-sensitive volume a real path that differs
        // only in case is another folder, and the cause says so.
        let (_, cause) = linked_entry_cause(
            "/volume1/team/cs",
            "Photos",
            Some("/volume1/team/CS/Photos"),
        )
        .expect("a case-variant real path is a link");
        assert!(cause.contains("only in letter case"), "{cause}");
        assert!(!cause.contains("  "), "{cause}");
        // The revisit key keeps case: `Photos` and `photos` are two folders on DSM's volumes.
        assert_ne!(
            walked_real_path_key("/volume1/share/Photos"),
            walked_real_path_key("/volume1/share/photos")
        );
        assert_eq!(
            walked_real_path_key("/volume1/share/caf\u{e9}/"),
            walked_real_path_key("/volume1/share/cafe\u{301}")
        );
    }
    // -----------------------------------------------------------------------------------------
    // ADV3-P-4: an upload attempt is bounded by a stall window, a ceiling and a response wait,
    // not by one total deadline.
    // -----------------------------------------------------------------------------------------

    /// How the upload server treats an upload's body.
    #[derive(Clone, Copy, Debug)]
    enum UploadServerBehaviour {
        /// Read the body at about this many bytes per second, then answer success.
        ReadAt(u64),
        /// Read this many body bytes, then stop reading and hold the connection open.
        StopAfter(usize),
        /// Read the whole body, then hold the connection without answering.
        NeverAnswer,
        /// Read nothing of the body for this long, then read it all and answer success: a body
        /// small enough for the socket buffers is handed over at once, and reaches the server
        /// only later.
        ReadAfter(Duration),
    }

    /// A server answering discovery, login and `getinfo` like DSM, and every upload as
    /// `behaviour` says, until `window` passes or [`UploadServer::finish`] is called.
    fn behaving_upload_server(
        behaviour: UploadServerBehaviour,
        size: u64,
        mtime_seconds: i64,
        window: Duration,
    ) -> UploadServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let uploads = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&uploads);
        let stopping = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            // Until the test ends it. `window` is only a backstop for a test that never does, and
            // is far beyond any run: a server that left on a timer while a starved client was
            // still uploading made the client's next request a connection refusal.
            let deadline = Instant::now() + window;
            let mut connections = Vec::new();
            while Instant::now() < deadline && !stopping.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let seen = Arc::clone(&seen);
                        let stopping = Arc::clone(&stopping);
                        connections.push(thread::spawn(move || {
                            serve_upload_connection(
                                stream,
                                behaviour,
                                size,
                                mtime_seconds,
                                &seen,
                                &stopping,
                            );
                        }));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("upload server accept failed: {error}"),
                }
            }
            for connection in connections {
                connection.join().unwrap();
            }
        });
        UploadServer {
            url: format!("http://{address}/prefix/"),
            uploads,
            stop,
            handle,
        }
    }

    struct UploadServer {
        url: String,
        uploads: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: JoinHandle<()>,
    }

    impl UploadServer {
        /// Stop accepting, release every held connection, and wait for the server to end.
        fn finish(self) -> usize {
            self.stop.store(true, Ordering::Release);
            self.handle.join().unwrap();
            self.uploads.load(Ordering::Acquire)
        }
    }

    /// Hold a connection open without reading or answering, as a wedged proxy does, until the
    /// test ends: a hold that ended on a timer turned a slow client's bound into a closed
    /// connection.
    fn hold(stop: &AtomicBool) {
        while !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn serve_upload_connection(
        mut stream: TcpStream,
        behaviour: UploadServerBehaviour,
        size: u64,
        mtime_seconds: i64,
        uploads: &AtomicUsize,
        stop: &AtomicBool,
    ) {
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut received = Vec::new();
        let header_end = loop {
            let mut buffer = [0_u8; 8192];
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(count) => received.extend_from_slice(&buffer[..count]),
            }
            if let Some(end) = received.windows(4).position(|window| window == b"\r\n\r\n") {
                break end + 4;
            }
        };
        let head = String::from_utf8_lossy(&received[..header_end]).to_ascii_lowercase();
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = received.split_off(header_end);
        if head.contains("multipart/form-data") {
            uploads.fetch_add(1, Ordering::AcqRel);
            if let UploadServerBehaviour::ReadAfter(delay) = behaviour {
                thread::sleep(delay);
            }
            // Large reads, so the pacing sleeps stay well above the platform timer resolution.
            let chunk = 256 * 1024;
            loop {
                if body.len() >= length {
                    break;
                }
                if let UploadServerBehaviour::StopAfter(limit) = behaviour
                    && body.len() >= limit
                {
                    // Stop reading, and keep the connection: a proxy wedged mid-body.
                    hold(stop);
                    return;
                }
                let mut buffer = vec![0_u8; chunk];
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => return,
                    Ok(count) => body.extend_from_slice(&buffer[..count]),
                }
                if let UploadServerBehaviour::ReadAt(rate) = behaviour {
                    thread::sleep(Duration::from_secs_f64(chunk as f64 / rate as f64));
                }
            }
            if let UploadServerBehaviour::NeverAnswer = behaviour {
                hold(stop);
                return;
            }
            write_json(&mut stream, r#"{"success":true}"#);
            return;
        }
        while body.len() < length {
            let mut buffer = [0_u8; 8192];
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(count) => body.extend_from_slice(&buffer[..count]),
            }
        }
        let fields = String::from_utf8_lossy(&body).into_owned();
        let response = if fields.contains("method=query") {
            write_probe_discovery(false)
        } else if fields.contains("method=login") {
            login_response()
        } else if fields.contains("method=getinfo") {
            getinfo_file("/share/root/abc.bin", size, Some(mtime_seconds))
        } else {
            r#"{"success":false,"error":{"code":408}}"#.to_owned()
        };
        write_json(&mut stream, &response);
    }

    fn write_json(stream: &mut TcpStream, json: &str) {
        let written = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
            json.len()
        );
        // The client may already have given up on this connection; that is what some tests prove.
        if written.is_err() {}
    }

    /// A local file of `size` bytes with no planned digest, so a successful upload is verified by
    /// its size and time alone and the server needs no MD5 task.
    fn sized_upload_source(tag: &str, size: usize) -> (PathBuf, LocalEntry) {
        // Written directly rather than through `temp_upload_source`, which also fingerprints the
        // contents: tens of megabytes hashed in a debug build was load enough to starve the
        // timing tests running beside it.
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("sdsync-upload-{tag}-{nonce}.bin"));
        fs::write(&path, vec![7_u8; size]).unwrap();
        let metadata = fs::metadata(&path).unwrap();
        let entry = LocalEntry {
            relative: "abc.bin".to_owned(),
            full_path: path.clone(),
            kind: EntryKind::File,
            size: metadata.len(),
            mtime_ms: i64::try_from(
                metadata
                    .modified()
                    .unwrap()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis(),
            )
            .unwrap(),
            identity: Default::default(),
            times: Default::default(),
            content_md5: None,
        };
        (path, entry)
    }

    fn bounded_upload_client(base_url: String, timeout: Duration, retries: u32) -> ApiClient {
        let mut client = ApiClient::connect(&ClientOptions {
            base_url,
            allow_http: true,
            accept_invalid_certs: false,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(2),
            request_timeout: timeout,
            retries,
        })
        .unwrap();
        client.login("mirror-user", "password", None).unwrap();
        client
    }

    #[test]
    fn a_progressing_upload_slower_than_the_timeout_succeeds() {
        // 8 MiB read at 2 MiB/s: the server alone needs four seconds, twice the timeout, however
        // fast the machine is, and a slower (starved) machine only makes it longer. Under the old
        // total deadline every attempt was cut at two seconds. Whatever the loopback socket
        // buffers still hold when the last byte is handed over is allowed for in the wait for the
        // answer.
        let size = 8 * 1024 * 1024;
        let (path, local) = sized_upload_source("p4-progress", size);
        let server = behaving_upload_server(
            UploadServerBehaviour::ReadAt(2 * 1024 * 1024),
            local.size,
            local.mtime_ms.div_euclid(1000),
            UPLOAD_SERVER_BACKSTOP,
        );
        let timeout = Duration::from_secs(2);
        let client = bounded_upload_client(server.url.clone(), timeout, 0);

        let started = Instant::now();
        let result = client.upload(&local, "/share/root/abc.bin");
        let elapsed = started.elapsed();

        assert!(result.is_ok(), "{result:?} after {elapsed:?}");
        assert!(elapsed > timeout, "{elapsed:?}: the timeout was outlasted");
        drop(client);
        assert_eq!(server.finish(), 1);
        fs::remove_file(path).unwrap();
    }

    /// The body is handed over long before DSM has read it when the socket buffers can hold
    /// it: the last byte leaves the client, and the server takes it later. The wait for the answer
    /// used to start at that hand-off, so a transfer still on its way was ended as "DSM did not
    /// answer".
    ///
    /// Modelled exactly rather than with a slow reader: a 48 KiB body fits the default loopback
    /// socket buffers of Linux, macOS and Windows, so the client hands it all over at once, and
    /// the server takes none of it for two seconds, twice the timeout. The old wait ends the
    /// attempt at one second; the drain allowance for 48 KiB at the 16 KiB/s floor (three
    /// seconds) lets it succeed. A slow *reader* instead made the platforms' different socket
    /// buffering decide when the client could next hand bytes over, which tripped the one-second
    /// stall window on macOS x86_64 before any answer was due.
    #[test]
    fn an_upload_still_draining_from_the_socket_buffers_is_not_cut_by_the_response_wait() {
        let size = 48 * 1024;
        let (path, local) = sized_upload_source("p4-drain", size);
        let server = behaving_upload_server(
            UploadServerBehaviour::ReadAfter(Duration::from_secs(2)),
            local.size,
            local.mtime_ms.div_euclid(1000),
            UPLOAD_SERVER_BACKSTOP,
        );
        let client = bounded_upload_client(server.url.clone(), Duration::from_secs(1), 0);

        let result = client.upload(&local, "/share/root/abc.bin");

        assert!(result.is_ok(), "{result:?}");
        drop(client);
        assert_eq!(server.finish(), 1);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn an_upload_the_server_stops_reading_is_ended_by_the_stall_window() {
        let size = 32 * 1024 * 1024;
        let (path, local) = sized_upload_source("p4-stall", size);
        let server = behaving_upload_server(
            UploadServerBehaviour::StopAfter(256 * 1024),
            local.size,
            local.mtime_ms.div_euclid(1000),
            UPLOAD_SERVER_BACKSTOP,
        );
        let timeout = Duration::from_secs(1);
        let client = bounded_upload_client(server.url.clone(), timeout, 0);

        let started = Instant::now();
        let error = client.upload(&local, "/share/root/abc.bin").unwrap_err();
        let elapsed = started.elapsed();

        // Which bound ended it is the property, not how fast a starved machine got there: the
        // stall window, long before the ceiling this size earns.
        assert!(
            elapsed < UploadBounds::for_upload(timeout, size as u64).ceiling,
            "{elapsed:?}"
        );
        assert_eq!(upload_bound_of(&error), Some(UploadBound::Stall), "{error}");
        let message = error.to_string();
        assert!(message.contains("stalled"), "{message}");
        assert!(message.contains(&size.to_string()), "{message}");
        assert!(retryable(&error), "a stall is retried like a timeout");
        drop(client);
        assert_eq!(server.finish(), 1);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn an_upload_the_server_never_answers_is_ended_by_the_response_wait() {
        let (path, local) = sized_upload_source("p4-silent", 16 * 1024);
        let server = behaving_upload_server(
            UploadServerBehaviour::NeverAnswer,
            local.size,
            local.mtime_ms.div_euclid(1000),
            UPLOAD_SERVER_BACKSTOP,
        );
        let client = bounded_upload_client(server.url.clone(), Duration::from_secs(1), 0);

        let error = client.upload(&local, "/share/root/abc.bin").unwrap_err();

        assert_eq!(
            upload_bound_of(&error),
            Some(UploadBound::Response),
            "{error}"
        );
        let message = error.to_string();
        assert!(message.contains("did not answer"), "{message}");
        assert!(message.contains("--timeout"), "{message}");
        drop(client);
        assert_eq!(server.finish(), 1);
        fs::remove_file(path).unwrap();
    }

    /// Far beyond any run of these tests; only a test that never ends its server meets it.
    const UPLOAD_SERVER_BACKSTOP: Duration = Duration::from_secs(600);

    /// The bound an upload error says ended the attempt.
    fn upload_bound_of(error: &Error) -> Option<UploadBound> {
        match error {
            Error::HttpBody { source, .. } => upload_bound_hit(source),
            _ => None,
        }
    }

    /// The answer is awaited for `--timeout` plus what the connection may still have been
    /// carrying when the last byte was handed over, never less.
    #[test]
    fn the_response_wait_allows_for_bytes_still_in_the_connection() {
        let size = 64 * 1024;
        let bounds = UploadBounds::for_upload(Duration::from_secs(1), size);
        // 64 KiB at the 16 KiB/s floor: four seconds to drain, on top of the one-second timeout.
        assert_eq!(
            UploadProgress::drain_allowance(size),
            Duration::from_secs(4)
        );
        // Started ten seconds ago; the body ended `ago` before now.
        let finished_ago = |ago: Duration| {
            let progress = progress_at(Duration::from_secs(10), ago, size);
            progress.finished_ms.store(
                duration_millis_saturating(Duration::from_secs(10) - ago).saturating_add(1),
                Ordering::Release,
            );
            progress
        };
        assert!(
            finished_ago(Duration::from_secs(3))
                .broken_bound(bounds, &label(size))
                .is_none(),
            "still within the drain allowance"
        );
        let aborted = finished_ago(Duration::from_secs(6))
            .broken_bound(bounds, &label(size))
            .expect("past timeout and drain allowance");
        assert_eq!(aborted.bound, UploadBound::Response);
        assert!(
            aborted.message.contains("allowing 4 s more"),
            "{}",
            aborted.message
        );
        // Huge bodies are not allowed unbounded drains.
        assert_eq!(
            UploadProgress::drain_allowance(1 << 40),
            Duration::from_secs(UPLOAD_DRAIN_ALLOWANCE_BYTES / UPLOAD_MINIMUM_RATE)
        );
    }

    fn label(size: u64) -> UploadLabel {
        UploadLabel {
            operation: "uploading big.bin".to_owned(),
            relative: "big.bin".to_owned(),
            size,
        }
    }

    /// Progress that started `ago`, last moved `moved_ago`, and has carried `taken` bytes.
    fn progress_at(ago: Duration, moved_ago: Duration, taken: u64) -> UploadProgress {
        let progress = UploadProgress::new();
        let progress = UploadProgress {
            started: Instant::now().checked_sub(ago).unwrap(),
            ..progress
        };
        progress.last_taken_ms.store(
            duration_millis_saturating(ago - moved_ago),
            Ordering::Release,
        );
        progress.taken.store(taken, Ordering::Release);
        progress
    }

    #[test]
    fn the_ceiling_ends_a_trickle_and_is_not_retried() {
        // 64 KiB at the 16 KiB/s floor may take four seconds; five have passed, and bytes are
        // still arriving, so it is the ceiling and not the stall window that ends it.
        let size = 64 * 1024;
        let bounds = UploadBounds::for_upload(Duration::from_secs(1), size);
        assert_eq!(bounds.ceiling, Duration::from_secs(4));
        let progress = progress_at(Duration::from_secs(5), Duration::ZERO, 40 * 1024);

        let aborted = progress.broken_bound(bounds, &label(size)).unwrap();

        assert_eq!(aborted.bound, UploadBound::Ceiling);
        assert!(aborted.message.contains("too slow"), "{}", aborted.message);
        let error = Error::HttpBody {
            operation: "uploading big.bin".to_owned(),
            source: std::io::Error::new(std::io::ErrorKind::TimedOut, aborted),
        };
        assert!(
            !retryable(&error),
            "the next attempt would end the same way"
        );
    }

    #[test]
    fn a_moving_upload_past_the_timeout_and_under_the_ceiling_is_not_ended() {
        let size = 64 * 1024 * 1024;
        let bounds = UploadBounds::for_upload(Duration::from_secs(2), size);
        let progress = progress_at(Duration::from_secs(30), Duration::from_millis(100), 1 << 20);

        assert!(progress.broken_bound(bounds, &label(size)).is_none());
    }

    #[test]
    fn upload_bounds_follow_the_timeout_and_the_size() {
        let small = UploadBounds::for_upload(Duration::from_secs(7200), 1024);
        assert_eq!(small.stall, Duration::from_secs(300));
        assert_eq!(small.ceiling, Duration::from_secs(7200));
        assert_eq!(small.response, Duration::from_secs(7200));
        // 1 TiB at 16 KiB/s is 2^26 seconds: a large file earns a ceiling to match its size.
        let huge = UploadBounds::for_upload(Duration::from_secs(7200), 1 << 40);
        assert_eq!(huge.ceiling, Duration::from_secs(1 << 26));
        let short = UploadBounds::for_upload(Duration::from_secs(30), 1024);
        assert_eq!(short.stall, Duration::from_secs(30));
    }

    // ---- The request floor: skipped touches, batched ancestors, parallel walks, adaptive lanes.

    /// A server that answers each request with `handler(form fields)`, one thread per connection,
    /// until `stop` is set. The scripted server answers in arrival order, which concurrent clients
    /// do not have; this one answers by what was asked.
    struct KeyedServer {
        url: String,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
        peak: Arc<AtomicUsize>,
        requests: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
    }

    impl KeyedServer {
        fn start(
            delay: Duration,
            handler: impl Fn(&BTreeMap<String, String>) -> String + Send + Sync + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let peak = Arc::new(AtomicUsize::new(0));
            let in_flight = Arc::new(AtomicUsize::new(0));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let handler = Arc::new(handler);
            let thread = {
                let (stop, peak, requests) =
                    (Arc::clone(&stop), Arc::clone(&peak), Arc::clone(&requests));
                std::thread::spawn(move || {
                    let mut workers = Vec::new();
                    while !stop.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((mut stream, _)) => {
                                stream.set_nonblocking(false).unwrap();
                                let (handler, peak, in_flight, requests) = (
                                    Arc::clone(&handler),
                                    Arc::clone(&peak),
                                    Arc::clone(&in_flight),
                                    Arc::clone(&requests),
                                );
                                workers.push(std::thread::spawn(move || {
                                    let request = read_scripted_request(&mut stream, 0);
                                    let now = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
                                    peak.fetch_max(now, Ordering::AcqRel);
                                    let body = String::from_utf8_lossy(&request.body).into_owned();
                                    let fields: BTreeMap<String, String> =
                                        Url::parse(&format!("http://form.invalid/?{body}"))
                                            .unwrap()
                                            .query_pairs()
                                            .map(|(key, value)| {
                                                (key.into_owned(), value.into_owned())
                                            })
                                            .collect();
                                    requests.lock().unwrap().push(fields.clone());
                                    std::thread::sleep(delay);
                                    let response = handler(&fields);
                                    in_flight.fetch_sub(1, Ordering::AcqRel);
                                    write_scripted_response(&mut stream, StatusCode::OK, &response);
                                }));
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(1));
                            }
                            Err(error) => panic!("keyed server accept failed: {error}"),
                        }
                    }
                    for worker in workers {
                        let _ = worker.join();
                    }
                })
            };
            Self {
                url: format!("http://{address}/prefix/"),
                stop,
                thread: Some(thread),
                peak,
                requests,
            }
        }

        fn finish(mut self) -> (usize, Vec<BTreeMap<String, String>>) {
            self.stop.store(true, Ordering::Release);
            self.thread.take().unwrap().join().unwrap();
            let requests = self.requests.lock().unwrap().clone();
            (self.peak.load(Ordering::Acquire), requests)
        }
    }

    fn listing_of(folder: &str, directories: &[&str], files: &[&str]) -> String {
        let mut entries: Vec<serde_json::Value> = directories
            .iter()
            .map(|name| {
                serde_json::json!({
                    "path": format!("{folder}/{name}"), "name": name,
                    "isdir": true, "additional": {}
                })
            })
            .collect();
        entries.extend(files.iter().map(|name| {
            serde_json::json!({
                "path": format!("{folder}/{name}"), "name": name,
                "isdir": false, "additional": {"size": 1, "time": {"mtime": 1}}
            })
        }));
        serde_json::json!({"success": true, "data": {"total": entries.len(), "files": entries}})
            .to_string()
    }

    /// A tree of `/share/root` with `folders` subfolders, each holding `a.txt`, plus the answers
    /// for discovery, login and the ancestors, served by name.
    fn wide_tree_server(folders: usize, delay: Duration) -> KeyedServer {
        let names: Vec<String> = (0..folders).map(|index| format!("f{index:02}")).collect();
        KeyedServer::start(delay, move |fields| {
            match (
                fields.get("api").map(String::as_str),
                fields.get("method").map(String::as_str),
            ) {
                (Some("SYNO.API.Info"), _) => required_discovery(),
                (Some("SYNO.API.Auth"), _) => login_response(),
                (Some("SYNO.FileStation.List"), Some("getinfo")) => {
                    let paths: Vec<String> = serde_json::from_str(&fields["path"]).unwrap();
                    getinfo_combined(
                        &paths
                            .iter()
                            .map(|path| getinfo_directory(path))
                            .collect::<Vec<_>>(),
                    )
                }
                (Some("SYNO.FileStation.List"), Some("list")) => {
                    let folder: String = serde_json::from_str(&fields["folder_path"]).unwrap();
                    if folder == "/share/root" {
                        let directories: Vec<&str> = names.iter().map(String::as_str).collect();
                        listing_of(&folder, &directories, &[])
                    } else {
                        listing_of(&folder, &[], &["a.txt"])
                    }
                }
                other => panic!("unexpected request {other:?}"),
            }
        })
    }

    fn lanes_client(url: &str, lanes: usize) -> ApiClient {
        let mut client = connect_test_client(url.to_owned());
        client.login("alice", "password", None).unwrap();
        client.floor.list_lanes.store(lanes, Ordering::Release);
        client
    }

    fn walk(client: &ApiClient) -> ScopedRemoteInventory {
        client
            .remote_inventory_scoped(
                &RemoteRoot::parse("/share/root").unwrap(),
                &Scope::root(),
                &IgnoreRules::none(),
                usize::MAX,
                &CancellationToken::default(),
            )
            .unwrap()
    }

    #[test]
    fn a_touch_right_after_an_answered_request_is_skipped_and_counted() {
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            r#"{"success":true,"data":{"total":1,"shares":[{"path":"/share"}]}}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();

        // The login was answered a moment ago: nothing is sent.
        client.touch_session();
        assert_eq!(client.request_floor_counters().session_touches_skipped, 1);

        // A session nothing has used for longer than the window is touched as before.
        client.floor.last_ok_ms.store(0, Ordering::Release);
        client.touch_session();
        let counters = client.request_floor_counters();
        assert_eq!(counters.session_touches_skipped, 1);
        assert_eq!(server.join().unwrap().len(), 3);
        // The touch itself was an answered request, so the next one is skipped again.
        client.touch_session();
        assert_eq!(client.request_floor_counters().session_touches_skipped, 2);
    }

    #[test]
    fn the_recent_answer_window_is_a_minute_and_a_failure_never_opens_it() {
        let floor = RequestFloor::new();
        assert!(!floor.recently_answered(SESSION_RECENT_ACTIVITY));
        floor.note_success();
        assert!(floor.recently_answered(SESSION_RECENT_ACTIVITY));
        assert!(!floor.recently_answered(Duration::ZERO));
        assert_eq!(SESSION_RECENT_ACTIVITY, Duration::from_secs(60));

        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            r#"{"success":false,"error":{"code":105}}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        client.floor.last_ok_ms.store(0, Ordering::Release);
        assert!(client.confirm_file_station_session().is_err());
        assert!(
            !client.floor.recently_answered(SESSION_RECENT_ACTIVITY),
            "a refused request is no proof the session is alive"
        );
        server.join().unwrap();
    }

    #[test]
    fn ancestors_are_read_in_one_request_and_the_inventory_reuses_them_once() {
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            getinfo_directories(&["/share", "/share/root"]),
            r#"{"success":true}"#.to_owned(),
            list_page("/share/root", 1, &["a.txt"]),
            // The reconciliation after execution asks again: the run may have created folders.
            getinfo_directories(&["/share", "/share/root"]),
            list_page("/share/root", 1, &["a.txt"]),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let root = RemoteRoot::parse("/share/root").unwrap();
        client.verify_destination_writable(&root).unwrap();
        let first = client
            .remote_inventory(&root, &IgnoreRules::none(), &CancellationToken::default())
            .unwrap();
        assert_eq!(first.entries.len(), 1);
        let counters = client.request_floor_counters();
        assert_eq!(counters.getinfo_batches, 1);
        assert_eq!(counters.ancestor_cache_hits, 1);
        // One batch replaced one request, and the cache replaced two more.
        assert_eq!(counters.getinfo_requests_saved, 3);

        let second = client
            .remote_inventory(&root, &IgnoreRules::none(), &CancellationToken::default())
            .unwrap();
        assert_eq!(second.entries.len(), 1);
        let counters = client.request_floor_counters();
        assert_eq!(counters.ancestor_cache_hits, 1, "the cache is single-use");
        assert_eq!(counters.getinfo_batches, 2);
        // discovery, login, getinfo, CheckPermission, list, getinfo, list
        assert_eq!(server.join().unwrap().len(), 7);
    }

    #[test]
    fn a_stale_ancestor_cache_is_not_used() {
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            getinfo_directories(&["/share", "/share/root"]),
            r#"{"success":true}"#.to_owned(),
            getinfo_directories(&["/share", "/share/root"]),
            list_page("/share/root", 0, &[]),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let root = RemoteRoot::parse("/share/root").unwrap();
        client.verify_destination_writable(&root).unwrap();
        // Age the cache past its bound.
        {
            let mut cached = client.floor.prefixes.lock().unwrap();
            let entry = cached.as_mut().unwrap();
            entry.read_at = Instant::now() - PREFIX_CACHE_TTL - Duration::from_secs(1);
        }
        client
            .remote_inventory(&root, &IgnoreRules::none(), &CancellationToken::default())
            .unwrap();
        assert_eq!(client.request_floor_counters().ancestor_cache_hits, 0);
        server.join().unwrap();
    }

    #[test]
    fn a_scope_below_the_destination_asks_only_for_the_components_the_check_did_not_read() {
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            getinfo_directories(&["/share", "/share/root"]),
            r#"{"success":true}"#.to_owned(),
            // Only the two scope components are asked about.
            getinfo_directories(&["/share/root/2026", "/share/root/2026/11"]),
            list_page("/share/root/2026/11", 0, &[]),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let root = RemoteRoot::parse("/share/root").unwrap();
        client.verify_destination_writable(&root).unwrap();
        let scope = Scope::parse("2026/11").unwrap();
        let scoped = client
            .remote_inventory_scoped(
                &root,
                &scope,
                &IgnoreRules::none(),
                usize::MAX,
                &CancellationToken::default(),
            )
            .unwrap();
        assert!(scoped.inventory.entries.contains_key("2026"));
        assert!(scoped.inventory.entries.contains_key("2026/11"));
        let requests = server.join().unwrap();
        let last_info = String::from_utf8_lossy(&requests[4].body);
        assert!(last_info.contains("2026%2F11"));
        assert!(!last_info.contains("%22%2Fshare%22"), "{last_info}");
    }

    #[test]
    fn a_getinfo_answer_in_another_order_is_matched_by_path() {
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            getinfo_directories(&["/share/root", "/share"]),
            r#"{"success":true}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let check = client
            .verify_destination_writable(&RemoteRoot::parse("/share/root").unwrap())
            .unwrap();
        assert!(check.destination_exists);
        assert_eq!(client.request_floor_counters().getinfo_batch_fallbacks, 0);
        server.join().unwrap();
    }

    #[test]
    fn a_dsm_that_rejects_the_multi_path_form_costs_one_request_once_and_is_counted() {
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            // The batch is refused as a bad parameter.
            r#"{"success":false,"error":{"code":400}}"#.to_owned(),
            getinfo_directory("/share"),
            getinfo_directory("/share/root"),
            r#"{"success":true}"#.to_owned(),
            // The second call goes straight to the serial form.
            getinfo_directory("/share"),
            getinfo_directory("/share/root"),
            r#"{"success":true}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let root = RemoteRoot::parse("/share/root").unwrap();
        client.verify_destination_writable(&root).unwrap();
        client.verify_destination_writable(&root).unwrap();
        let counters = client.request_floor_counters();
        assert_eq!(counters.getinfo_batch_fallbacks, 1);
        assert_eq!(counters.getinfo_batches, 0);
        assert_eq!(server.join().unwrap().len(), 9);
    }

    #[test]
    fn an_answer_that_does_not_match_the_paths_asked_falls_back_to_the_serial_form() {
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            // Two paths asked, one entry answered.
            getinfo_directory("/share"),
            getinfo_directory("/share"),
            getinfo_directory("/share/root"),
            r#"{"success":true}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        client
            .verify_destination_writable(&RemoteRoot::parse("/share/root").unwrap())
            .unwrap();
        assert_eq!(client.request_floor_counters().getinfo_batch_fallbacks, 1);
        server.join().unwrap();
    }

    #[test]
    fn a_refusal_that_is_about_the_request_is_not_mistaken_for_a_shape_problem() {
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            r#"{"success":false,"error":{"code":105}}"#.to_owned(),
        ]);
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        let error = client
            .verify_destination_writable(&RemoteRoot::parse("/share/root").unwrap())
            .unwrap_err();
        assert_eq!(error.api_code(), Some(105));
        assert_eq!(client.request_floor_counters().getinfo_batch_fallbacks, 0);
        assert_eq!(server.join().unwrap().len(), 3);
    }

    fn observed_client(url: String) -> (ApiClient, Arc<Mutex<Vec<ApiObservation>>>) {
        let seen: Arc<Mutex<Vec<ApiObservation>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let observer: RequestObserver = Arc::new(move |observation| {
            if let Ok(mut sink) = sink.lock() {
                sink.push(observation);
            }
        });
        let client = ApiClient::connect_observed(
            &ClientOptions {
                base_url: url,
                allow_http: true,
                accept_invalid_certs: false,
                ca_certificate: None,
                connect_timeout: Duration::from_secs(2),
                request_timeout: Duration::from_secs(5),
                retries: 0,
            },
            Some(observer),
        )
        .unwrap();
        (client, seen)
    }

    fn fallbacks(seen: &Mutex<Vec<ApiObservation>>) -> Vec<ApiCallDetail> {
        seen.lock()
            .unwrap()
            .iter()
            .filter_map(|observation| match observation {
                ApiObservation::GetinfoBatchFallback(call) => Some(*call),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_latched_getinfo_fallback_is_named_once_with_the_code_that_refused_it() {
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            r#"{"success":false,"error":{"code":400}}"#.to_owned(),
            getinfo_directory("/share"),
            getinfo_directory("/share/root"),
            r#"{"success":true}"#.to_owned(),
            // The second walk never tries the batch again.
            getinfo_directory("/share"),
            getinfo_directory("/share/root"),
            r#"{"success":true}"#.to_owned(),
        ]);
        let (mut client, seen) = observed_client(url);
        client.login("alice", "password", None).unwrap();
        let root = RemoteRoot::parse("/share/root").unwrap();
        client.verify_destination_writable(&root).unwrap();
        client.verify_destination_writable(&root).unwrap();
        server.join().unwrap();
        let named = fallbacks(&seen);
        assert_eq!(named.len(), 1, "once per latch, never per request");
        let call = named[0];
        assert_eq!(call.api, "SYNO.FileStation.List");
        assert_eq!(call.method, "getinfo");
        assert_eq!(call.outcome, RequestOutcome::DsmError);
        assert_eq!(call.dsm_code, Some(400));
        assert_eq!(call.route.as_str(), "", "no WebAPI path below debug");
    }

    #[test]
    fn a_getinfo_answer_of_the_wrong_shape_is_named_as_a_decode_outcome() {
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            // Two paths asked, one entry answered.
            getinfo_directory("/share"),
            getinfo_directory("/share"),
            getinfo_directory("/share/root"),
            r#"{"success":true}"#.to_owned(),
        ]);
        let (mut client, seen) = observed_client(url);
        client.login("alice", "password", None).unwrap();
        client
            .verify_destination_writable(&RemoteRoot::parse("/share/root").unwrap())
            .unwrap();
        server.join().unwrap();
        let named = fallbacks(&seen);
        assert_eq!(named.len(), 1);
        assert_eq!(named[0].outcome, RequestOutcome::Decode);
        assert_eq!(named[0].dsm_code, None);
    }

    #[test]
    fn an_envelope_level_not_found_is_not_named_and_does_not_latch() {
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            r#"{"success":false,"error":{"code":408}}"#.to_owned(),
            getinfo_absent("/share"),
        ]);
        let (mut client, seen) = observed_client(url);
        client.login("alice", "password", None).unwrap();
        // The serial answer follows the batch; the second path is never asked after the first
        // is absent.
        let answers = client
            .get_info_many(&["/share".to_owned(), "/share/root".to_owned()])
            .unwrap();
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].as_ref().unwrap_err().api_code(), Some(408));
        server.join().unwrap();
        assert!(fallbacks(&seen).is_empty());
        assert!(!client.floor.batch_getinfo_unusable.load(Ordering::Acquire));
    }

    #[test]
    fn a_dropped_dns_pin_is_named_once_per_drop_and_only_when_something_was_pinned() {
        let (url, server) = scripted_server(vec![required_discovery(), login_response()]);
        let url = url.replace("127.0.0.1", "localhost");
        let (mut client, seen) = observed_client(url);
        client.login("alice", "password", None).unwrap();
        server.join().unwrap();
        let dropped = |seen: &Mutex<Vec<ApiObservation>>| {
            seen.lock()
                .unwrap()
                .iter()
                .filter(|observation| matches!(observation, ApiObservation::DnsPinDropped))
                .count()
        };
        assert_eq!(dropped(&seen), 0);
        // The server is gone: the next connect is refused, which ends the pin and says so.
        assert!(client.confirm_file_station_session().is_err());
        assert_eq!(dropped(&seen), 1);
        // The lookup that followed pinned the name again, so a second refusal is a second drop.
        assert!(client.confirm_file_station_session().is_err());
        assert_eq!(dropped(&seen), 2);
        // With nothing pinned there is nothing to drop and nothing to name.
        assert!(!client.floor.dns.forget());
        assert_eq!(client.request_floor_counters().dns_pins_dropped, 2);
        assert_eq!(dropped(&seen), 2);
    }

    #[test]
    fn a_wide_tree_is_listed_in_waves_bounded_by_the_lanes() {
        let server = wide_tree_server(10, Duration::from_millis(40));
        let client = lanes_client(&server.url, LIST_LANES);
        let scanned = walk(&client);
        assert_eq!(scanned.inventory.entries.len(), 10 + 10);
        assert!(scanned.complete);
        let counters = client.request_floor_counters();
        // Ten folders in waves of four, four and two.
        assert_eq!(counters.list_waves_parallel, 3);
        assert_eq!(counters.list_folders_parallel, 10);
        let (peak, requests) = server.finish();
        assert!(peak <= LIST_LANES, "{peak} requests were in flight at once");
        assert!(peak >= 2, "the waves never overlapped ({peak})");
        let lists = requests
            .iter()
            .filter(|fields| fields.get("method").map(String::as_str) == Some("list"))
            .count();
        assert_eq!(lists, 11, "the root and each of its folders, once");
    }

    #[test]
    fn the_inventory_does_not_depend_on_how_many_lanes_listed_it() {
        let server = wide_tree_server(9, Duration::from_millis(5));
        let serial = walk(&lanes_client(&server.url, 1));
        let parallel = walk(&lanes_client(&server.url, LIST_LANES));
        server.finish();
        assert_eq!(
            serial.inventory.entries.keys().collect::<Vec<_>>(),
            parallel.inventory.entries.keys().collect::<Vec<_>>()
        );
        for (relative, entry) in &serial.inventory.entries {
            let other = &parallel.inventory.entries[relative];
            assert_eq!(
                (
                    entry.kind,
                    entry.size,
                    entry.mtime_seconds,
                    &entry.remote_path
                ),
                (
                    other.kind,
                    other.size,
                    other.mtime_seconds,
                    &other.remote_path
                )
            );
        }
        assert_eq!(
            serial.incomplete_directories,
            parallel.incomplete_directories
        );
        assert_eq!(serial.link_guard_unchecked, parallel.link_guard_unchecked);
        assert_eq!(serial.complete, parallel.complete);
    }

    #[test]
    fn a_folder_that_vanishes_mid_walk_is_handled_the_same_in_a_wave() {
        let names = ["f0", "f1", "f2", "f3"];
        let server = KeyedServer::start(Duration::from_millis(5), move |fields| {
            match (
                fields.get("api").map(String::as_str),
                fields.get("method").map(String::as_str),
            ) {
                (Some("SYNO.API.Info"), _) => required_discovery(),
                (Some("SYNO.API.Auth"), _) => login_response(),
                (Some("SYNO.FileStation.List"), Some("getinfo")) => {
                    let paths: Vec<String> = serde_json::from_str(&fields["path"]).unwrap();
                    getinfo_combined(
                        &paths
                            .iter()
                            .map(|path| getinfo_directory(path))
                            .collect::<Vec<_>>(),
                    )
                }
                (Some("SYNO.FileStation.List"), Some("list")) => {
                    let folder: String = serde_json::from_str(&fields["folder_path"]).unwrap();
                    match folder.as_str() {
                        "/share/root" => listing_of(&folder, &names, &[]),
                        "/share/root/f2" => r#"{"success":false,"error":{"code":408}}"#.to_owned(),
                        _ => listing_of(&folder, &[], &["a.txt"]),
                    }
                }
                other => panic!("unexpected request {other:?}"),
            }
        });
        for lanes in [1, LIST_LANES] {
            let scanned = walk(&lanes_client(&server.url, lanes));
            assert_eq!(scanned.vanished_directories, ["f2"], "lanes {lanes}");
            assert_eq!(
                scanned.incomplete_directories,
                [String::new()],
                "lanes {lanes}"
            );
            assert!(!scanned.inventory.entries.contains_key("f2"));
            assert!(scanned.inventory.entries.contains_key("f3/a.txt"));
        }
        server.finish();
    }

    #[test]
    fn an_error_in_a_wave_is_the_first_one_in_walk_order_and_cancellation_is_honoured() {
        let server = KeyedServer::start(Duration::from_millis(5), move |fields| {
            match (
                fields.get("api").map(String::as_str),
                fields.get("method").map(String::as_str),
            ) {
                (Some("SYNO.API.Info"), _) => required_discovery(),
                (Some("SYNO.API.Auth"), _) => login_response(),
                (Some("SYNO.FileStation.List"), Some("getinfo")) => {
                    let paths: Vec<String> = serde_json::from_str(&fields["path"]).unwrap();
                    getinfo_combined(
                        &paths
                            .iter()
                            .map(|path| getinfo_directory(path))
                            .collect::<Vec<_>>(),
                    )
                }
                (Some("SYNO.FileStation.List"), Some("list")) => {
                    let folder: String = serde_json::from_str(&fields["folder_path"]).unwrap();
                    match folder.as_str() {
                        "/share/root" => listing_of(&folder, &["f0", "f1", "f2"], &[]),
                        // Neither is a "missing folder": each is a refusal that must surface.
                        "/share/root/f0" => r#"{"success":false,"error":{"code":402}}"#.to_owned(),
                        "/share/root/f1" => r#"{"success":false,"error":{"code":119}}"#.to_owned(),
                        _ => listing_of(&folder, &[], &["a.txt"]),
                    }
                }
                other => panic!("unexpected request {other:?}"),
            }
        });
        let client = lanes_client(&server.url, LIST_LANES);
        let error = client
            .remote_inventory_scoped(
                &RemoteRoot::parse("/share/root").unwrap(),
                &Scope::root(),
                &IgnoreRules::none(),
                usize::MAX,
                &CancellationToken::default(),
            )
            .unwrap_err();
        assert!(error.api_code().is_some(), "{error}");

        let cancelled = CancellationToken::default();
        cancelled.cancel();
        assert!(matches!(
            client.remote_inventory_scoped(
                &RemoteRoot::parse("/share/root").unwrap(),
                &Scope::root(),
                &IgnoreRules::none(),
                usize::MAX,
                &cancelled,
            ),
            Err(Error::Cancelled)
        ));
        server.finish();
    }

    #[test]
    fn the_md5_lanes_widen_on_quick_small_digests_and_narrow_on_strain() {
        let client = connect_test_client(scripted_server(vec![required_discovery()]).0);
        let judged = |client: &ApiClient, done: usize, first: usize, slow: usize, failed: usize| {
            client.floor.md5_window_done.store(done, Ordering::Release);
            client
                .floor
                .md5_window_first_poll
                .store(first, Ordering::Release);
            client.floor.md5_window_slow.store(slow, Ordering::Release);
            client.adapt_md5_lanes(failed);
            client.floor.md5_lanes.load(Ordering::Acquire)
        };
        assert_eq!(client.floor.md5_lanes.load(Ordering::Acquire), 4);
        // Too small a sample to widen on.
        assert_eq!(judged(&client, 8, 8, 0, 0), 4);
        // Quick and small: widen by two, up to the ceiling, and no further.
        assert_eq!(judged(&client, 32, 32, 0, 0), 6);
        assert_eq!(judged(&client, 32, 32, 0, 0), 8);
        assert_eq!(judged(&client, 32, 32, 0, 0), 8);
        // Half at the first poll is still "median at the first poll".
        assert_eq!(judged(&client, 32, 16, 0, 0), 8);
        // A tenth of the digests needing more than two polls narrows.
        assert_eq!(judged(&client, 32, 20, 4, 0), 6);
        // One failed digest narrows, and the base is the floor.
        assert_eq!(judged(&client, 32, 32, 0, 1), 4);
        assert_eq!(judged(&client, 32, 32, 0, 1), 4);
        // Mostly slow digests never widen the lanes.
        assert_eq!(judged(&client, 32, 3, 0, 0), 4);
        let counters = client.request_floor_counters();
        assert_eq!(counters.md5_lanes, 4);
        assert_eq!(counters.md5_lanes_widened, 2);
        assert_eq!(counters.md5_lanes_narrowed, 2);
    }

    #[test]
    fn a_retried_request_narrows_the_md5_lanes_and_the_gate_follows_them() {
        let client = connect_test_client(scripted_server(vec![required_discovery()]).0);
        client.floor.md5_window_done.store(32, Ordering::Release);
        client
            .floor
            .md5_window_first_poll
            .store(32, Ordering::Release);
        client.adapt_md5_lanes(0);
        assert_eq!(client.floor.md5_lanes.load(Ordering::Acquire), 6);
        assert_eq!(client.md5_tasks.capacity.load(Ordering::Acquire), 6);
        client.count_retry();
        client.floor.md5_window_done.store(32, Ordering::Release);
        client
            .floor
            .md5_window_first_poll
            .store(32, Ordering::Release);
        client.adapt_md5_lanes(0);
        assert_eq!(client.floor.md5_lanes.load(Ordering::Acquire), 4);
        assert_eq!(client.md5_tasks.capacity.load(Ordering::Acquire), 4);
        // The retry was judged once; the next quiet batch widens again.
        client.floor.md5_window_done.store(32, Ordering::Release);
        client
            .floor
            .md5_window_first_poll
            .store(32, Ordering::Release);
        client.adapt_md5_lanes(0);
        assert_eq!(client.floor.md5_lanes.load(Ordering::Acquire), 6);
    }

    #[test]
    fn a_digest_counts_its_polls_for_the_lane_judgement() {
        let floor = RequestFloor::new();
        floor.note_md5_finished(1);
        floor.note_md5_finished(2);
        floor.note_md5_finished(3);
        floor.note_md5_finished(40);
        assert_eq!(floor.md5_window_done.load(Ordering::Acquire), 4);
        assert_eq!(floor.md5_window_first_poll.load(Ordering::Acquire), 1);
        assert_eq!(floor.md5_window_slow.load(Ordering::Acquire), 2);
    }

    #[test]
    fn a_task_gate_widened_while_full_admits_the_waiter() {
        let gate = Arc::new(TaskGate::new(1));
        let token = CancellationToken::default();
        let held = gate.acquire(&token).unwrap();
        let waiter = {
            let (gate, token) = (Arc::clone(&gate), token.clone());
            std::thread::spawn(move || {
                let _slot = gate.acquire(&token).unwrap();
            })
        };
        std::thread::sleep(Duration::from_millis(60));
        assert!(!waiter.is_finished());
        gate.set_capacity(2);
        waiter.join().unwrap();
        drop(held);
    }

    #[test]
    fn the_pinned_resolver_looks_a_name_up_once_and_forgets_it_after_a_failed_connect() {
        let resolver = Arc::new(PinnedResolver::default());
        let shared = SharedResolver(Arc::clone(&resolver));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let resolve = |name: &str| {
            let name: Name = name.parse().unwrap();
            runtime
                .block_on(shared.resolve(name))
                .unwrap()
                .collect::<Vec<_>>()
        };
        let first = resolve("localhost");
        assert!(!first.is_empty());
        assert_eq!(resolver.lookups.load(Ordering::Acquire), 1);
        assert_eq!(resolve("localhost"), first);
        assert_eq!(resolve("localhost"), first);
        assert_eq!(resolver.lookups.load(Ordering::Acquire), 1);
        assert_eq!(resolver.reused.load(Ordering::Acquire), 2);

        resolver.forget();
        assert_eq!(resolver.forgotten.load(Ordering::Acquire), 1);
        resolve("localhost");
        assert_eq!(resolver.lookups.load(Ordering::Acquire), 2);
        // Nothing pinned, nothing to forget, so nothing is counted.
        let empty = PinnedResolver::default();
        empty.forget();
        assert_eq!(empty.forgotten.load(Ordering::Acquire), 0);
    }

    #[test]
    fn a_pinned_answer_expires() {
        let resolver = PinnedResolver::default();
        let address: SocketAddr = "127.0.0.1:0".parse().unwrap();
        resolver
            .answers
            .lock()
            .unwrap()
            .insert("nas".to_owned(), (Instant::now(), vec![address]));
        assert_eq!(resolver.pinned("nas"), Some(vec![address]));
        resolver.answers.lock().unwrap().insert(
            "nas".to_owned(),
            (
                Instant::now() - DNS_PIN_TTL - Duration::from_secs(1),
                vec![address],
            ),
        );
        assert_eq!(resolver.pinned("nas"), None);
        assert_eq!(resolver.pinned("other"), None);
    }

    #[test]
    fn every_pool_of_a_client_shares_one_lookup_of_the_name() {
        let (url, server) = scripted_server(vec![
            required_discovery(),
            login_response(),
            r#"{"success":true,"data":{"total":1,"shares":[{"path":"/share"}]}}"#.to_owned(),
        ]);
        let url = url.replace("127.0.0.1", "localhost");
        let mut client = connect_test_client(url);
        client.login("alice", "password", None).unwrap();
        client.confirm_file_station_session().unwrap();
        server.join().unwrap();
        let counters = client.request_floor_counters();
        assert_eq!(counters.dns_lookups, 1);
        assert!(counters.dns_reused >= 1, "{counters:?}");
        assert_eq!(counters.dns_pins_dropped, 0);
    }
}

#[cfg(test)]
mod protocol_round_three_tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    /// ADV3-P-6: four re-logins fit in any ten minutes, and the fifth inside them is refused,
    /// naming how many sessions DSM ended and how fast.
    #[test]
    fn re_authentication_is_capped_by_rate_and_names_the_cap() {
        let start = Instant::now();
        let mut ledger = ReauthenticationLedger::new(start);
        for minute in 0..4 {
            ledger.admit(start + MINUTE * minute).unwrap();
        }
        let refused = ledger.admit(start + MINUTE * 5).unwrap_err();
        assert!(
            refused.contains("DSM ended 5 sessions in 5 minutes"),
            "{refused}"
        );
        assert!(refused.contains("re-authentication stopped"), "{refused}");
    }

    /// A long run whose sessions die at a realistic spacing keeps re-authenticating: the cap is a
    /// rate, not the old four-per-lifetime.
    #[test]
    fn sessions_ending_at_a_realistic_spacing_are_renewed_for_a_long_run() {
        let start = Instant::now();
        let mut ledger = ReauthenticationLedger::new(start);
        // One expiry every twenty minutes for eight hours.
        for step in 1..=24 {
            ledger
                .admit(start + MINUTE * (20 * step))
                .unwrap_or_else(|reason| panic!("step {step}: {reason}"));
        }
    }

    /// The absolute allowance: four, plus one per fifteen minutes the run has lasted, so sessions
    /// dying just outside every rolling window still cannot make a run log in without end.
    #[test]
    fn re_authentication_has_an_allowance_growing_with_the_run() {
        let start = Instant::now();
        let mut ledger = ReauthenticationLedger::new(start);
        // Four in the first seconds; then the rolling window is never full again, but the run has
        // earned only one more per fifteen minutes.
        for second in [0, 1, 2, 3] {
            ledger.admit(start + Duration::from_secs(second)).unwrap();
        }
        assert!(
            ledger.admit(start + MINUTE * 10).is_err(),
            "4 + 0 at ten minutes"
        );
        ledger
            .admit(start + MINUTE * 15 + Duration::from_secs(4))
            .unwrap();
        ledger
            .admit(start + MINUTE * 30 + Duration::from_secs(5))
            .unwrap();
        let refused = ledger
            .admit(start + MINUTE * 40 + Duration::from_secs(6))
            .unwrap_err();
        assert!(refused.contains("of this run"), "{refused}");
        assert!(refused.contains("DSM ended 7 sessions"), "{refused}");
    }

    /// The refusal keeps the session error's kind and code, so every caller still treats it as a
    /// session failure, and only adds why it stopped.
    #[test]
    fn the_cap_refusal_is_still_the_session_error() {
        let error = Error::Api {
            api: "SYNO.FileStation.List".to_owned(),
            operation: "getinfo".to_owned(),
            code: 119,
            description: ": session is invalid; rerun to authenticate again".to_owned(),
            details: Vec::new(),
        };
        let named = session_error_naming(
            &error,
            "DSM ended 5 sessions in 3 minutes, so re-authentication stopped",
        );
        assert!(named.is_session_failure());
        assert_eq!(named.api_code(), Some(119));
        assert!(
            named.to_string().ends_with("so re-authentication stopped"),
            "{named}"
        );
    }

    /// ADV3-P-10: the codes the client already acts on are described, not rendered bare.
    #[test]
    fn task_and_copy_failure_codes_are_described() {
        for code in [599, 1000, 1001, 1002, 1003, 1004, 1006, 1007] {
            assert!(
                api_error_description("SYNO.FileStation.CopyMove", code).is_some(),
                "{code}"
            );
        }
        assert_eq!(
            api_error_description("SYNO.FileStation.MD5", 599),
            Some("no such background task")
        );
    }

    /// ADV3-P-10: a long server-side copy is polled on a ramp, not ten times a second.
    #[test]
    fn the_copy_poll_ramps_to_a_two_second_ceiling() {
        let mut interval = COPY_FIRST_POLL_INTERVAL;
        let mut polls_in_first_minute = 0;
        let mut elapsed = Duration::ZERO;
        while elapsed < MINUTE {
            elapsed += interval;
            polls_in_first_minute += 1;
            interval = next_copy_poll_interval(interval);
        }
        assert_eq!(interval, COPY_MAX_POLL_INTERVAL);
        assert!(polls_in_first_minute < 40, "{polls_in_first_minute}");
        assert!(COPY_FIRST_POLL_INTERVAL <= Duration::from_millis(100));
    }

    /// N1: the part before the first comma, the only part a split list could address.
    #[test]
    fn the_comma_prefix_is_the_absolute_path_before_the_first_comma() {
        assert_eq!(comma_split_prefix("/team/t/a,b.txt"), Some("/team/t/a"));
        assert_eq!(comma_split_prefix("/team/t/a,b,c.txt"), Some("/team/t/a"));
        assert_eq!(
            comma_split_prefix("/team/Smith, John/x.txt"),
            Some("/team/Smith")
        );
        assert_eq!(comma_split_prefix("/team/t/,x"), Some("/team/t"));
        assert_eq!(comma_split_prefix("/team/t/plain.txt"), None);
        assert_eq!(comma_split_prefix("/,x"), None);
    }
}
