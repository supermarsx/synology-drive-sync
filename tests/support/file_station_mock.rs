use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use md5::{Digest, Md5};
use serde_json::{Value, json};

const SESSION_ID: &str = "e2e-session-secret";
const SYNO_TOKEN: &str = "e2e-syno-token-secret";

#[derive(Clone, Debug)]
pub struct CapturedRequest {
    pub request_path: String,
    pub headers: BTreeMap<String, String>,
    pub api: String,
    pub method: String,
    pub fields: BTreeMap<String, String>,
    pub upload_filename: Option<String>,
    pub upload_bytes: Option<usize>,
}

impl CapturedRequest {
    pub fn operation(&self) -> String {
        format!("{}.{}", self.api, self.method)
    }

    /// Whether this is the atomic deposit's own bookkeeping: a `Rename` or `Delete` of one of its
    /// reserved names (publishing a temporary copy, moving a previous version aside, deleting it).
    /// Not a rename or deletion of user data. The upload of a temporary copy is not bookkeeping:
    /// it is the upload.
    #[allow(dead_code)]
    pub fn is_deposit_bookkeeping(&self) -> bool {
        matches!(
            self.api.as_str(),
            "SYNO.FileStation.Rename" | "SYNO.FileStation.Delete"
        ) && self
            .fields
            .values()
            .any(|value| value.contains("/~sdsync-") || value.contains("\"~sdsync-"))
    }
}

/// What a reader of one path could have seen: its content (`None`: absent) after each request
/// that changed it, with that request's operation.
pub type FileHistory = Vec<(String, Option<Vec<u8>>)>;

#[derive(Clone, Debug)]
struct FileNode {
    contents: Vec<u8>,
    mtime_seconds: i64,
    /// `time.ctime`: moves on every write, as `st_ctime` does, whatever mtime the writer kept.
    ctime_seconds: i64,
    /// `time.crtime`: set when the file is created.
    crtime_seconds: i64,
}

/// Seconds the mock's clock stands from this host's: a NAS whose clock is off, read by its `Date`
/// header and the change times it stamps alike. Process-wide, so only a test binary of its own
/// (`tests/reconcile_clock.rs`) moves it; every other binary keeps 0.
static CLOCK_OFFSET_SECONDS: AtomicI64 = AtomicI64::new(0);

/// The mock's clock, in Unix seconds, as its `Date` header and change times read it.
fn mock_now_seconds() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_secs(),
    )
    .expect("seconds fit i64")
        + CLOCK_OFFSET_SECONDS.load(Ordering::SeqCst)
}

impl FileNode {
    /// A file a client wrote now: its change and creation times are now, its mtime is the
    /// writer's.
    fn written(contents: Vec<u8>, mtime_seconds: i64) -> Self {
        let now = mock_now_seconds();
        Self {
            contents,
            mtime_seconds,
            ctime_seconds: now,
            crtime_seconds: now,
        }
    }
}

#[derive(Debug)]
struct ServerState {
    directories: BTreeSet<String>,
    list_disabled_directories: BTreeSet<String>,
    files: BTreeMap<String, FileNode>,
    requests: Vec<CapturedRequest>,
    expected_account: String,
    expected_password: String,
    reflected_login_failure: Option<String>,
    login_cookie: Option<String>,
    /// Operation whose *successful* response also sets a cookie, as DSM does when it rotates a
    /// session mid-run.
    rotate_session_on: Option<(String, String)>,
    /// Whether the configured rotation is still owed. Armed by each login and spent by the first
    /// matching response after it.
    rotation_pending: bool,
    require_header_session_transport: bool,
    require_totp: bool,
    reject_next_valid_otp: bool,
    next_task: u64,
    md5_tasks: BTreeMap<String, String>,
    /// How many status calls each MD5 task reports unfinished before returning a digest.
    md5_unfinished_statuses: u32,
    /// Status calls already answered per MD5 task, so the count above applies per task.
    md5_status_calls: BTreeMap<String, u32>,
    copy_tasks: BTreeSet<String>,
    mutation_after_listing: Option<PendingMutation>,
    faults: Vec<InjectedFault>,
    /// What `SYNO.FileStation.Info.get` reports as the host serving the request.
    hostname: String,
    /// Whether `query=all` also advertises an entry the documented API map cannot describe.
    advertise_malformed_api: bool,
    /// Whether the cookie-borne session stops being resolvable after its first use.
    reject_cookie_sessions: bool,
    /// How many more cookie-borne requests this login may make. Re-armed by each login.
    cookie_uses_remaining: u32,
    /// Host name to switch to after the next `SYNO.FileStation.Info.get` is answered.
    next_hostname: Option<String>,
    /// Whether a second login invalidates the session the first one established.
    ///
    /// DSM binds one session per (account, session name) and both this client's logins name
    /// `session=FileStation`, so a duplicate login is a real collision with a dedicated error:
    /// `107`, "session interrupted by duplicate login". Modelling it is the only way to prove a
    /// diagnostic that opens a second session cannot break the run it is diagnosing.
    invalidate_on_duplicate_login: bool,
    /// How many logins this server has answered.
    logins_seen: u32,
    /// Incremented each time the session expires. Zero keeps the historical session identifier,
    /// so every existing test sees exactly the identifier it always did; later generations make
    /// each re-login issue a new one, the way DSM does.
    session_generation: u32,
    /// Authenticated requests left before the session expires, when expiry is armed.
    session_expires_after: Option<u32>,
    /// Entries per folder that `List.list` counts in `total` but does not return, the way
    /// Access-Based Enumeration hides what the account may not read.
    hidden_list_entries: BTreeMap<String, usize>,
    /// When set, `CopyMove` stamps the copy with this time instead of keeping the source's.
    copy_stamps_mtime: Option<i64>,
    /// Copy tasks that finish with an error member instead of a result.
    failing_copy_tasks: BTreeSet<String>,
    /// Whether the next `CopyMove.start` creates a task that finishes with an error.
    fail_next_copy: bool,
    /// Whether `Upload` rounds the millisecond `mtime` to the nearest second rather than flooring.
    round_upload_mtime: bool,
    /// ADV: refuse uploads/creates whose final name exceeds this many UTF-8 bytes (ext4/btrfs 255,
    /// eCryptfs ~143), answering with the given DSM code.
    refuse_names_over_bytes: Option<(usize, i64)>,
    /// ADV: copy tasks whose `status` fails with an envelope error, the shape DSM documents for
    /// CopyMove failures (codes 1000-1007), rather than an `error` member inside `data`.
    envelope_failing_copy_tasks: BTreeMap<String, i64>,
    fail_next_copy_envelope: Option<i64>,
    /// ADV: DSM ignores the upload `mtime` and stamps this time instead.
    upload_stamps_mtime: Option<i64>,
    /// ADV: expire the session when the first request for this operation arrives.
    expire_session_on: Option<String>,
    /// Folder symbolic links, link path to target folder, the way a link made over SSH inside a
    /// share appears to File Station: listed as a folder, and every path through it resolved to
    /// the target. Each entry's `real_path` (when asked for) is where it really is.
    symlinks: BTreeMap<String, String>,
    /// Paths whose `real_path` the mock leaves out even when asked, the way an entry DSM cannot
    /// resolve might be described.
    real_path_withheld: BTreeSet<String>,
    /// Whether every `real_path` is wrong: the entry's name under one unrelated folder, the shape a
    /// DSM whose real paths mean something other than the link guard assumes would produce.
    misreport_real_paths: bool,
    /// Actions to run once, when the first request for an operation arrives and before it is
    /// answered: the way a test changes the local tree at a known point in a run.
    request_hooks: Vec<RequestHook>,
    /// NAS-side content edits to make when the first request for an operation arrives:
    /// `(operation, path, contents, keep_ctime)`. `keep_ctime` is a change no listing fact shows.
    remote_edits_on: Vec<(String, String, Vec<u8>, bool)>,
    /// NAS-side writes to make when the first request for an operation arrives:
    /// `(operation, path, contents, mtime_seconds)`. A file another writer puts there mid-run,
    /// replacing whatever was at the path.
    remote_writes_on: Vec<(String, String, Vec<u8>, i64)>,
    /// Folders whose `List.list` DSM refuses with a code, the way an ACL that denies this account
    /// a sub-folder looks: the folder is still listed in its parent, and listing it is refused.
    refused_listings: BTreeMap<String, i64>,
    /// Once the first folder's `List.list` is answered, the second folder's tree is deleted: a
    /// folder removed on the NAS while a walk is running.
    vanish_after_listing: Option<(String, String)>,
    /// Re-arm the session expiry after every expiry, so the session dies every N requests.
    expire_every: Option<u32>,
    /// Once `trigger` is answered, the next `operation` gets this HTTP status: a proxy failing the
    /// read that follows a mutation.
    http_fault_after: Option<(String, String, u16)>,
    /// What `MD5.status` and `CopyMove.status` answer for a task id the mock never issued (or no
    /// longer holds). `408` by default; DSM is believed to answer `599` (NAS question N3).
    unknown_task_code: i64,
    /// The next upload writes the file's full size and the sent `mtime`, but only this many of
    /// the new bytes, keeping the old content (or zeros) after them, and then drops the connection
    /// without answering: an in-place overwrite torn by a lost link (ADV-R-6).
    tear_next_upload: Vec<usize>,
    /// `getinfo` of a path answered with an HTTP status once, optionally after the file there is
    /// changed: a proxy failing the read that verifies or guards a mutation.
    getinfo_faults: Vec<GetinfoFault>,
    /// Folders whose `total` grows by one on every page DSM answers for them: a folder written to
    /// so steadily that no two pages ever agree.
    churning_listings: BTreeMap<String, usize>,
    /// Whether the client may keep a connection open for further requests. True by default, as
    /// nginx in front of DSM does.
    keep_alive: bool,
    /// The code a request on a dead session is refused with. `119` by default; DSM also answers
    /// `105`, which is why the client proves a 105 is about the session before it logs in again.
    dead_session_code: i64,
    /// The next copy task fails on `status` with this envelope code, after leaving this many
    /// bytes of the source at the destination: a failed copy that did not clean up after itself.
    fail_next_copy_leaving_partial: Option<(i64, usize)>,
    /// Copy tasks that leave a partial destination when their status is first asked for.
    partial_copy_tasks: BTreeMap<String, (String, FileNode)>,
    /// Requests whose client closed or reset the connection part-way through the body: a
    /// cancelled or stopped upload. Legitimate client behaviour, so counted rather than a panic.
    aborted_requests: usize,
    /// Whether `Rename` onto an existing *file* replaces it, the way rename(2) does, instead of
    /// refusing with 414 as DSM is documented to (NAS question W2). Off by default.
    rename_replaces_files: bool,
    /// Paths whose content is recorded after every request that changes it: what a reader of the
    /// NAS could have seen at each request boundary. `None` is "absent".
    watched: BTreeMap<String, FileHistory>,
    /// APIs discovery leaves out, the way a DSM that does not offer them answers.
    withheld_apis: BTreeSet<String>,
}

#[derive(Debug)]
struct GetinfoFault {
    path: String,
    status: u16,
    /// Contents and modification time the file takes as the failure is answered.
    change_to: Option<(Vec<u8>, i64)>,
}

struct RequestHook {
    operation: String,
    action: Box<dyn FnOnce() + Send>,
}

impl std::fmt::Debug for RequestHook {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RequestHook")
            .field("operation", &self.operation)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct PendingMutation {
    path: String,
    contents: Vec<u8>,
    mtime_seconds: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FaultPhase {
    BeforeOperation,
    AfterCommit,
}

#[derive(Clone, Copy, Debug)]
enum FaultResponse {
    HttpStatus(u16),
    ApiError(i64),
    /// Close the connection without answering, after reading the whole request: a keep-alive
    /// close race, a proxy reload, or a reset after the last upload byte.
    DropConnection,
}

#[derive(Debug)]
struct InjectedFault {
    operation: String,
    request_path: Option<String>,
    /// Only a request one of whose fields contains this, when set.
    subject: Option<String>,
    phase: FaultPhase,
    response: FaultResponse,
    remaining: usize,
}

pub struct MockFileStation {
    base_url: String,
    state: Arc<Mutex<ServerState>>,
    shutdown: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    /// One thread per accepted connection, so a client holding a connection open between
    /// requests (keep-alive) does not stall every other connection. Joined on drop, so a
    /// connection handler's assertion still fails the test that caused it.
    connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl MockFileStation {
    /// How many TCP connections the mock has accepted, so a test can tell reuse from reconnecting.
    #[allow(dead_code)]
    pub fn accepted_connections(&self) -> usize {
        self.connections
            .lock()
            .expect("mock connection list lock")
            .len()
    }
}

impl MockFileStation {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock File Station");
        listener
            .set_nonblocking(true)
            .expect("make mock listener nonblocking");
        let address = listener.local_addr().expect("read mock address");
        let state = Arc::new(Mutex::new(ServerState {
            directories: BTreeSet::from(["/team".to_owned()]),
            list_disabled_directories: BTreeSet::new(),
            files: BTreeMap::new(),
            requests: Vec::new(),
            expected_account: "e2e-user".to_owned(),
            expected_password: "correct horse battery staple".to_owned(),
            reflected_login_failure: None,
            login_cookie: None,
            rotate_session_on: None,
            rotation_pending: false,
            require_header_session_transport: false,
            require_totp: false,
            reject_next_valid_otp: false,
            next_task: 1,
            md5_tasks: BTreeMap::new(),
            md5_unfinished_statuses: 0,
            md5_status_calls: BTreeMap::new(),
            copy_tasks: BTreeSet::new(),
            mutation_after_listing: None,
            faults: Vec::new(),
            hostname: "MOCKSTATION".to_owned(),
            advertise_malformed_api: false,
            reject_cookie_sessions: false,
            cookie_uses_remaining: 0,
            next_hostname: None,
            invalidate_on_duplicate_login: false,
            logins_seen: 0,
            session_generation: 0,
            session_expires_after: None,
            hidden_list_entries: BTreeMap::new(),
            copy_stamps_mtime: None,
            failing_copy_tasks: BTreeSet::new(),
            fail_next_copy: false,
            round_upload_mtime: false,
            refuse_names_over_bytes: None,
            envelope_failing_copy_tasks: BTreeMap::new(),
            fail_next_copy_envelope: None,
            upload_stamps_mtime: None,
            expire_session_on: None,
            symlinks: BTreeMap::new(),
            real_path_withheld: BTreeSet::new(),
            misreport_real_paths: false,
            request_hooks: Vec::new(),
            remote_edits_on: Vec::new(),
            remote_writes_on: Vec::new(),
            refused_listings: BTreeMap::new(),
            vanish_after_listing: None,
            expire_every: None,
            http_fault_after: None,
            unknown_task_code: 408,
            tear_next_upload: Vec::new(),
            getinfo_faults: Vec::new(),
            churning_listings: BTreeMap::new(),
            keep_alive: true,
            dead_session_code: 119,
            fail_next_copy_leaving_partial: None,
            partial_copy_tasks: BTreeMap::new(),
            aborted_requests: 0,
            rename_replaces_files: false,
            watched: BTreeMap::new(),
            withheld_apis: BTreeSet::new(),
        }));
        let shutdown = Arc::new(AtomicBool::new(false));
        let connections = Arc::new(Mutex::new(Vec::new()));
        let worker_state = Arc::clone(&state);
        let worker_shutdown = Arc::clone(&shutdown);
        let worker_connections = Arc::clone(&connections);
        let worker = thread::spawn(move || {
            while !worker_shutdown.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if worker_shutdown.load(Ordering::Acquire) {
                            break;
                        }
                        stream
                            .set_nonblocking(false)
                            .expect("make accepted mock connection blocking");
                        let state = Arc::clone(&worker_state);
                        let shutdown = Arc::clone(&worker_shutdown);
                        let handle =
                            thread::spawn(move || serve_connection(stream, &state, &shutdown));
                        worker_connections
                            .lock()
                            .expect("mock connection list lock")
                            .push(handle);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("mock File Station accept failed: {error}"),
                }
            }
        });
        Self {
            base_url: format!("http://{address}/prefix/"),
            state,
            shutdown,
            worker: Some(worker),
            connections,
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn add_directory(&self, path: &str) {
        self.state
            .lock()
            .expect("mock state lock")
            .directories
            .insert(path.to_owned());
    }

    pub fn remove_directory(&self, path: &str) {
        self.state
            .lock()
            .expect("mock state lock")
            .directories
            .remove(path);
    }

    pub fn disable_directory_listing(&self, path: &str) {
        self.state
            .lock()
            .expect("mock state lock")
            .list_disabled_directories
            .insert(path.to_owned());
    }

    /// Set the clock of every mock in this process `seconds` from this host's (negative: behind).
    /// See [`CLOCK_OFFSET_SECONDS`]: a test binary that moves it runs alone.
    #[allow(dead_code)]
    pub fn set_process_clock_offset(seconds: i64) {
        CLOCK_OFFSET_SECONDS.store(seconds, Ordering::SeqCst);
    }

    pub fn add_file(&self, path: &str, contents: &[u8], mtime_seconds: i64) {
        self.state.lock().expect("mock state lock").files.insert(
            path.to_owned(),
            FileNode {
                contents: contents.to_vec(),
                mtime_seconds,
                // A fixture is old: its change and creation times are its mtime.
                ctime_seconds: mtime_seconds,
                crtime_seconds: mtime_seconds,
            },
        );
    }

    /// Delete a file from the NAS, as another client would.
    #[allow(dead_code)]
    pub fn remove_file(&self, path: &str) {
        self.state
            .lock()
            .expect("mock state lock")
            .files
            .remove(path)
            .expect("removed file exists");
    }

    /// When the first `operation` request arrives, replace `path`'s content as a second writer
    /// would: keeping size and mtime, and moving ctime unless `keep_ctime` (a change no fact
    /// shows, which only a live digest can catch).
    #[allow(dead_code)]
    pub fn edit_file_on_next(
        &self,
        operation: &str,
        path: &str,
        contents: &[u8],
        keep_ctime: bool,
    ) {
        self.state
            .lock()
            .expect("mock state lock")
            .remote_edits_on
            .push((
                operation.to_owned(),
                path.to_owned(),
                contents.to_vec(),
                keep_ctime,
            ));
    }

    /// When the first `operation` request arrives, write `path` as a second writer would: a new
    /// file there, or a replacement of the one there, with `contents` and `mtime_seconds`.
    #[allow(dead_code)]
    pub fn write_file_on_next(
        &self,
        operation: &str,
        path: &str,
        contents: &[u8],
        mtime_seconds: i64,
    ) {
        self.state
            .lock()
            .expect("mock state lock")
            .remote_writes_on
            .push((
                operation.to_owned(),
                path.to_owned(),
                contents.to_vec(),
                mtime_seconds,
            ));
    }

    /// Replace a file's content keeping its size-independent mtime, as a second writer that
    /// preserves times would (`rsync -t`, a Drive client): only `ctime` moves, to now.
    #[allow(dead_code)]
    pub fn rewrite_file_keeping_mtime(&self, path: &str, contents: &[u8]) {
        let mut state = self.state.lock().expect("mock state lock");
        let file = state.files.get_mut(path).expect("rewritten file exists");
        file.contents = contents.to_vec();
        file.ctime_seconds = mock_now_seconds();
    }

    /// Set a file's change and creation times, for a test that needs evidence older than the
    /// racy window without waiting for it.
    #[allow(dead_code)]
    pub fn set_file_times(&self, path: &str, ctime_seconds: i64, crtime_seconds: i64) {
        let mut state = self.state.lock().expect("mock state lock");
        let file = state.files.get_mut(path).expect("file exists");
        file.ctime_seconds = ctime_seconds;
        file.crtime_seconds = crtime_seconds;
    }

    /// Replace a file's content keeping every listing fact, change times included: a change the
    /// facts cannot show, which only a live digest (the canary) can catch.
    #[allow(dead_code)]
    pub fn corrupt_file_keeping_every_fact(&self, path: &str, contents: &[u8]) {
        let mut state = self.state.lock().expect("mock state lock");
        let file = state.files.get_mut(path).expect("corrupted file exists");
        assert_eq!(
            file.contents.len(),
            contents.len(),
            "facts include the size"
        );
        file.contents = contents.to_vec();
    }

    pub fn reflect_login_failure(&self, marker: &str) {
        self.state
            .lock()
            .expect("mock state lock")
            .reflected_login_failure = Some(marker.to_owned());
    }

    /// Model DSM 7 behind a reverse proxy: the login response advertises a
    /// misleading cookie, while every authenticated request must construct the
    /// exact cookie and SynoToken header from the JSON login response.
    pub fn require_header_session_transport(&self, advertised_cookie: &str) {
        let mut state = self.state.lock().expect("mock state lock");
        state.login_cookie = Some(advertised_cookie.to_owned());
        state.require_header_session_transport = true;
    }

    pub fn require_totp(&self) {
        self.state.lock().expect("mock state lock").require_totp = true;
    }

    /// Stop resolving the cookie-borne session after its first use.
    ///
    /// This reproduces the reported live failure exactly: login succeeds, the first authenticated
    /// call succeeds, and every later call that presents the SID as an `id` cookie answers 119 --
    /// while the documented `_sid` request field keeps working. Without a mode like this the
    /// cookie can only ever *help*, so the whole bug class is untestable by construction.
    pub fn reject_cookie_sessions_after_first_use(&self) {
        self.state
            .lock()
            .expect("mock state lock")
            .reject_cookie_sessions = true;
    }

    /// Invalidate the first session as soon as a second login arrives, the way DSM's error 107
    /// describes.
    ///
    /// The newest session is the one established without `enable_syno_token`, so it is the one
    /// with no `SynoToken`; every later request that still carries one belongs to the session the
    /// duplicate login displaced and is answered `107`.
    pub fn invalidate_session_on_duplicate_login(&self) {
        self.state
            .lock()
            .expect("mock state lock")
            .invalidate_on_duplicate_login = true;
    }

    /// How many logins this server has answered.
    pub fn logins_seen(&self) -> u32 {
        self.state.lock().expect("mock state lock").logins_seen
    }

    /// Expire the session after `requests` more authenticated requests, the way DSM's idle timer
    /// does: every later request carrying it is answered `119`, and the next login issues a new
    /// session identifier.
    #[allow(dead_code)]
    pub fn expire_session_after(&self, requests: u32) {
        self.state
            .lock()
            .expect("mock state lock")
            .session_expires_after = Some(requests);
    }

    /// Count `hidden` entries in `folder`'s `total` without returning them, as Access-Based
    /// Enumeration does for entries the account may not read.
    #[allow(dead_code)]
    pub fn hide_list_entries(&self, folder: &str, hidden: usize) {
        self.state
            .lock()
            .expect("mock state lock")
            .hidden_list_entries
            .insert(folder.to_owned(), hidden);
    }

    /// Make `CopyMove` stamp every copy with `mtime_seconds` rather than keep the source's time.
    #[allow(dead_code)]
    pub fn stamp_copies_with(&self, mtime_seconds: i64) {
        self.state
            .lock()
            .expect("mock state lock")
            .copy_stamps_mtime = Some(mtime_seconds);
    }

    /// Make the next `CopyMove` task finish with an error member, having copied nothing.
    #[allow(dead_code)]
    pub fn fail_next_copy_task(&self) {
        self.state.lock().expect("mock state lock").fail_next_copy = true;
    }

    /// Make `Rename` onto an existing file replace it (rename(2) semantics) instead of refusing
    /// with 414 (DSM's documented answer). The atomic deposit is tested under both, so the NAS's
    /// answer to W2 only flips this.
    #[allow(dead_code)]
    pub fn rename_replaces_existing_files(&self) {
        self.state
            .lock()
            .expect("mock state lock")
            .rename_replaces_files = true;
    }

    /// Leave `api` out of discovery, as a DSM that does not offer it does.
    #[allow(dead_code)]
    pub fn withhold_api(&self, api: &str) {
        self.state
            .lock()
            .expect("mock state lock")
            .withheld_apis
            .insert(api.to_owned());
    }

    /// Record `path`'s content after every request that changes it, starting from now.
    #[allow(dead_code)]
    pub fn watch_file(&self, path: &str) {
        let mut state = self.state.lock().expect("mock state lock");
        let now = state.files.get(path).map(|file| file.contents.clone());
        state
            .watched
            .insert(path.to_owned(), vec![("start".to_owned(), now)]);
    }

    /// What a reader of `path` could have seen: its content after each request that changed it,
    /// with that request's operation, from [`Self::watch_file`] on.
    #[allow(dead_code)]
    pub fn file_history(&self, path: &str) -> FileHistory {
        self.state
            .lock()
            .expect("mock state lock")
            .watched
            .get(path)
            .cloned()
            .unwrap_or_default()
    }

    /// Make `Upload` round the millisecond `mtime` to the nearest second, as a DSM might.
    #[allow(dead_code)]
    pub fn round_upload_mtime(&self) {
        self.state
            .lock()
            .expect("mock state lock")
            .round_upload_mtime = true;
    }

    #[allow(dead_code)]
    pub fn refuse_names_over_bytes(&self, limit: usize, code: i64) {
        self.state
            .lock()
            .expect("mock state lock")
            .refuse_names_over_bytes = Some((limit, code));
    }

    #[allow(dead_code)]
    pub fn fail_next_copy_status_with_envelope(&self, code: i64) {
        self.state
            .lock()
            .expect("mock state lock")
            .fail_next_copy_envelope = Some(code);
    }

    #[allow(dead_code)]
    pub fn expire_session_on(&self, operation: &str) {
        self.state
            .lock()
            .expect("mock state lock")
            .expire_session_on = Some(operation.to_owned());
    }

    #[allow(dead_code)]
    pub fn stamp_uploads_with(&self, mtime_seconds: i64) {
        self.state
            .lock()
            .expect("mock state lock")
            .upload_stamps_mtime = Some(mtime_seconds);
    }

    /// Make `link` a symbolic link to the folder `target`, the way `ln -s` over SSH does. Opt-in:
    /// without one, every path resolves to itself.
    #[allow(dead_code)]
    pub fn add_directory_symlink(&self, link: &str, target: &str) {
        self.state
            .lock()
            .expect("mock state lock")
            .symlinks
            .insert(link.to_owned(), target.to_owned());
    }

    /// Report every entry's `real_path` wrongly. See the field.
    #[allow(dead_code)]
    pub fn misreport_real_paths(&self) {
        self.state
            .lock()
            .expect("mock state lock")
            .misreport_real_paths = true;
    }

    /// Describe `path` without a `real_path`, even when one is asked for.
    #[allow(dead_code)]
    pub fn withhold_real_path(&self, path: &str) {
        self.state
            .lock()
            .expect("mock state lock")
            .real_path_withheld
            .insert(path.to_owned());
    }

    /// Run `action` once, when the next `operation` request arrives and before it is answered.
    #[allow(dead_code)]
    pub fn on_next_request(&self, operation: &str, action: impl FnOnce() + Send + 'static) {
        self.state
            .lock()
            .expect("mock state lock")
            .request_hooks
            .push(RequestHook {
                operation: operation.to_owned(),
                action: Box::new(action),
            });
    }

    /// Refuse `List.list` of `folder` with DSM `code` (105 or 407: an ACL that denies this
    /// account the folder), while its parent still lists it.
    #[allow(dead_code)]
    pub fn refuse_listing(&self, folder: &str, code: i64) {
        self.state
            .lock()
            .expect("mock state lock")
            .refused_listings
            .insert(folder.to_owned(), code);
    }

    /// Once `parent` has been listed, delete `child` and everything beneath it.
    #[allow(dead_code)]
    pub fn vanish_after_listing(&self, parent: &str, child: &str) {
        self.state
            .lock()
            .expect("mock state lock")
            .vanish_after_listing = Some((parent.to_owned(), child.to_owned()));
    }

    /// Expire the session after every `requests` authenticated requests, uploads included.
    #[allow(dead_code)]
    pub fn expire_session_every(&self, requests: u32) {
        let mut state = self.state.lock().expect("mock state lock");
        state.expire_every = Some(requests);
        state.session_expires_after = Some(requests);
    }

    /// Once `trigger` has been answered, answer the next `operation` with HTTP `status`.
    #[allow(dead_code)]
    pub fn fail_http_after_operation(&self, trigger: &str, operation: &str, status: u16) {
        self.state.lock().expect("mock state lock").http_fault_after =
            Some((trigger.to_owned(), operation.to_owned(), status));
    }

    /// Answer a status poll for a task id the mock does not hold with `code` instead of `408`.
    #[allow(dead_code)]
    pub fn answer_unknown_tasks_with(&self, code: i64) {
        self.state
            .lock()
            .expect("mock state lock")
            .unknown_task_code = code;
    }

    /// Forget every MD5 and CopyMove task, the way a DSM restart loses them.
    #[allow(dead_code)]
    pub fn forget_tasks(&self) {
        let mut state = self.state.lock().expect("mock state lock");
        state.md5_tasks.clear();
        state.copy_tasks.clear();
    }

    /// Read the next `operation` request in full and close the connection without answering.
    #[allow(dead_code)]
    pub fn drop_next_connection_on(&self, operation: &str) {
        self.inject_fault(InjectedFault {
            operation: operation.to_owned(),
            request_path: None,
            subject: None,
            phase: FaultPhase::BeforeOperation,
            response: FaultResponse::DropConnection,
            remaining: 1,
        });
    }

    /// Commit the next upload, then close the connection without answering.
    #[allow(dead_code)]
    pub fn drop_upload_connection_after_commit(&self) {
        self.inject_fault(InjectedFault {
            operation: "SYNO.FileStation.Upload.upload".to_owned(),
            request_path: None,
            subject: None,
            phase: FaultPhase::AfterCommit,
            response: FaultResponse::DropConnection,
            remaining: 1,
        });
    }

    /// Tear the next upload after `bytes` of new content (each call tears one more upload). See
    /// the field.
    #[allow(dead_code)]
    pub fn tear_next_upload_after(&self, bytes: usize) {
        self.state
            .lock()
            .expect("mock state lock")
            .tear_next_upload
            .push(bytes);
    }

    /// Answer the next `getinfo` of `path` with HTTP `status`.
    #[allow(dead_code)]
    pub fn fail_next_getinfo_of(&self, path: &str, status: u16) {
        self.state
            .lock()
            .expect("mock state lock")
            .getinfo_faults
            .push(GetinfoFault {
                path: path.to_owned(),
                status,
                change_to: None,
            });
    }

    /// Answer the next `getinfo` of `path` with HTTP `status`, and change the file there as it
    /// is answered, so the retried read sees a different file.
    #[allow(dead_code)]
    pub fn fail_next_getinfo_of_then_change(
        &self,
        path: &str,
        status: u16,
        contents: &[u8],
        mtime_seconds: i64,
    ) {
        self.state
            .lock()
            .expect("mock state lock")
            .getinfo_faults
            .push(GetinfoFault {
                path: path.to_owned(),
                status,
                change_to: Some((contents.to_vec(), mtime_seconds)),
            });
    }

    /// Make the next copy fail on `status` with envelope `code`, leaving the first `bytes` of the
    /// source at the destination.
    #[allow(dead_code)]
    pub fn fail_next_copy_status_with_envelope_leaving_partial(&self, code: i64, bytes: usize) {
        self.state
            .lock()
            .expect("mock state lock")
            .fail_next_copy_leaving_partial = Some((code, bytes));
    }

    /// How many requests the client abandoned part-way through their body (a cancelled or
    /// stopped upload). They are never routed, so nothing they carried was committed.
    #[allow(dead_code)]
    pub fn aborted_requests(&self) -> usize {
        self.state.lock().expect("mock state lock").aborted_requests
    }

    /// Refuse requests on a dead session with `code` instead of `119`.
    #[allow(dead_code)]
    pub fn answer_dead_sessions_with(&self, code: i64) {
        self.state
            .lock()
            .expect("mock state lock")
            .dead_session_code = code;
    }

    /// Make `folder`'s `total` grow by one on every page answered for it. See the field.
    #[allow(dead_code)]
    pub fn churn_listing(&self, folder: &str) {
        self.state
            .lock()
            .expect("mock state lock")
            .churning_listings
            .insert(folder.to_owned(), 0);
    }

    /// Close every connection after its response, as the mock did before it kept them open.
    #[allow(dead_code)]
    pub fn close_every_connection(&self) {
        self.state.lock().expect("mock state lock").keep_alive = false;
    }

    /// The modification time the mock holds for a file.
    #[allow(dead_code)]
    pub fn file_mtime(&self, path: &str) -> Option<i64> {
        self.state
            .lock()
            .expect("mock state lock")
            .files
            .get(path)
            .map(|file| file.mtime_seconds)
    }

    /// Advertise an API entry the documented map cannot describe, in the `query=all` response
    /// only. A strict decoder fails the whole map on one of these; the diagnostic read must not.
    pub fn advertise_malformed_api(&self) {
        self.state
            .lock()
            .expect("mock state lock")
            .advertise_malformed_api = true;
    }

    /// Answer the next `SYNO.FileStation.Info.get` under a different host name.
    ///
    /// This is what a path with no session affinity looks like from the client's side, and it is
    /// the one observation that proves consecutive requests reached different DSM hosts.
    pub fn change_hostname_after_next_info_read(&self, hostname: &str) {
        self.state.lock().expect("mock state lock").next_hostname = Some(hostname.to_owned());
    }

    /// Make every MD5 task report unfinished for `count` status calls before it completes.
    ///
    /// Without this the mock answers the first status with a digest, so a client's polling
    /// path is never exercised at all -- the sleep between polls, and any backoff applied to
    /// it, would be dead code in every test that looks like it covers server-side MD5.
    #[allow(dead_code)]
    pub fn defer_md5_completion(&self, count: u32) {
        self.state
            .lock()
            .expect("mock state lock")
            .md5_unfinished_statuses = count;
    }

    #[allow(dead_code)]
    pub fn reject_next_valid_otp(&self) {
        self.state
            .lock()
            .expect("mock state lock")
            .reject_next_valid_otp = true;
    }

    pub fn mutate_file_after_next_listing(&self, path: &str, contents: &[u8], mtime_seconds: i64) {
        self.state
            .lock()
            .expect("mock state lock")
            .mutation_after_listing = Some(PendingMutation {
            path: path.to_owned(),
            contents: contents.to_vec(),
            mtime_seconds,
        });
    }

    pub fn fail_entry_discovery_once(&self, status: u16) {
        self.inject_fault(InjectedFault {
            operation: "SYNO.API.Info.query".to_owned(),
            request_path: Some("/prefix/webapi/entry.cgi".to_owned()),
            subject: None,
            phase: FaultPhase::BeforeOperation,
            response: FaultResponse::HttpStatus(status),
            remaining: 1,
        });
    }

    pub fn fail_next_http_operation(&self, operation: &str, status: u16) {
        self.inject_fault(InjectedFault {
            operation: operation.to_owned(),
            request_path: None,
            subject: None,
            phase: FaultPhase::BeforeOperation,
            response: FaultResponse::HttpStatus(status),
            remaining: 1,
        });
    }

    /// Make `operation`'s successful response carry `cookie`, the way DSM rotates a session.
    ///
    /// This is the case that decides whether a client holding the previous identifier goes stale,
    /// so instrumentation has to observe it on an ordinary authenticated call, not only on login.
    /// Re-issue the session cookie once per login, on the first response to this operation.
    ///
    /// Once per login rather than on every matching response: DSM hands out a new identifier and
    /// then stops setting one. Re-setting it on every later response would make the ledger's
    /// counts a function of how many requests the diagnostic happens to make.
    pub fn rotate_session_on(&self, operation: &str, cookie: &str) {
        let mut state = self.state.lock().expect("mock state lock");
        state.rotate_session_on = Some((operation.to_owned(), cookie.to_owned()));
    }

    pub fn fail_next_api_operation(&self, operation: &str, code: i64) {
        self.inject_fault(InjectedFault {
            operation: operation.to_owned(),
            request_path: None,
            subject: None,
            phase: FaultPhase::BeforeOperation,
            response: FaultResponse::ApiError(code),
            remaining: 1,
        });
    }

    /// Answer the next request for `operation` one of whose fields contains `subject` (a JSON
    /// array such as `["photos"]` names one entry exactly) with DSM error `code`, before acting: a
    /// refusal of one entry, not of every request of its kind.
    #[allow(dead_code)]
    pub fn fail_next_api_operation_on(&self, operation: &str, subject: &str, code: i64) {
        self.inject_fault(InjectedFault {
            operation: operation.to_owned(),
            request_path: None,
            subject: Some(subject.to_owned()),
            phase: FaultPhase::BeforeOperation,
            response: FaultResponse::ApiError(code),
            remaining: 1,
        });
    }

    /// Answer the next `times` requests for `operation` with DSM error `code`, before acting.
    #[allow(dead_code)]
    pub fn fail_api_operation_times(&self, operation: &str, code: i64, times: usize) {
        self.inject_fault(InjectedFault {
            operation: operation.to_owned(),
            request_path: None,
            subject: None,
            phase: FaultPhase::BeforeOperation,
            response: FaultResponse::ApiError(code),
            remaining: times,
        });
    }

    pub fn fail_next_upload_response_after_commit(&self, status: u16) {
        self.inject_fault(InjectedFault {
            operation: "SYNO.FileStation.Upload.upload".to_owned(),
            request_path: None,
            subject: None,
            phase: FaultPhase::AfterCommit,
            response: FaultResponse::HttpStatus(status),
            remaining: 1,
        });
    }

    fn inject_fault(&self, fault: InjectedFault) {
        self.state
            .lock()
            .expect("mock state lock")
            .faults
            .push(fault);
    }

    pub fn pending_faults(&self) -> usize {
        self.state
            .lock()
            .expect("mock state lock")
            .faults
            .iter()
            .map(|fault| fault.remaining)
            .sum()
    }

    /// Every DSM API request this server answered.
    ///
    /// The doctor's transport probe issues plain HTTP requests that carry no DSM API fields, so
    /// they are not DSM API requests and do not appear here. [`Self::connections`] returns the
    /// unfiltered list for the checks that are about the probe itself.
    pub fn requests(&self) -> Vec<CapturedRequest> {
        self.state
            .lock()
            .expect("mock state lock")
            .requests
            .iter()
            .filter(|request| !request.api.is_empty())
            .cloned()
            .collect()
    }

    /// Every request this server answered, DSM API call and transport probe alike.
    pub fn connections(&self) -> Vec<CapturedRequest> {
        self.state.lock().expect("mock state lock").requests.clone()
    }

    pub fn directories(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("mock state lock")
            .directories
            .iter()
            .cloned()
            .collect()
    }

    pub fn file_contents(&self, path: &str) -> Option<Vec<u8>> {
        self.state
            .lock()
            .expect("mock state lock")
            .files
            .get(path)
            .map(|file| file.contents.clone())
    }

    pub fn file_paths(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("mock state lock")
            .files
            .keys()
            .cloned()
            .collect()
    }
}

impl Drop for MockFileStation {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.join().expect("mock File Station worker panicked");
        }
        let connections = std::mem::take(
            &mut *self
                .connections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let mut panicked = false;
        for connection in connections {
            panicked |= connection.join().is_err();
        }
        // Not while already unwinding: a second panic would abort and hide the first.
        if panicked && !thread::panicking() {
            panic!("a mock File Station connection handler panicked");
        }
    }
}

/// Answer requests on one connection until the client closes it, asks for it to be closed, or
/// the mock shuts down.
fn serve_connection(mut stream: TcpStream, state: &Arc<Mutex<ServerState>>, shutdown: &AtomicBool) {
    while handle_connection(&mut stream, state, shutdown) {}
}

/// Answer one request, and say whether the connection stays open for another.
/// `SDSYNC_MOCK_LATENCY_MS`, read once: how long every request waits before it is served.
fn injected_latency() -> Duration {
    static LATENCY: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *LATENCY.get_or_init(|| {
        std::env::var("SDSYNC_MOCK_LATENCY_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .map_or(Duration::ZERO, Duration::from_millis)
    })
}

fn handle_connection(
    stream: &mut TcpStream,
    state: &Arc<Mutex<ServerState>>,
    shutdown: &AtomicBool,
) -> bool {
    // A connection that carried no request is not a request: it is recorded nowhere and answered
    // with nothing, exactly as a real server would leave it.
    let (request_path, headers, body) = match read_request(stream, shutdown) {
        Some(RequestRead::Complete(request)) => request,
        Some(RequestRead::AbortedBody) => {
            state.lock().expect("mock state lock").aborted_requests += 1;
            return false;
        }
        None => return false,
    };
    // Off unless a timing is being taken: a round trip with a NAS-shaped delay in it, served
    // outside the state lock so concurrent requests overlap as they would against a real NAS.
    let latency = injected_latency();
    if !latency.is_zero() {
        thread::sleep(latency);
    }
    let client_closes = headers
        .get("connection")
        .is_some_and(|value| value.eq_ignore_ascii_case("close"));
    let content_type = headers
        .get("content-type")
        .map(String::as_str)
        .unwrap_or("");
    let (fields, upload) = if content_type.starts_with("application/x-www-form-urlencoded") {
        (parse_urlencoded(&body), None)
    } else if content_type.starts_with("multipart/form-data") {
        parse_multipart(content_type, &body)
    } else {
        (BTreeMap::new(), None)
    };
    let api = fields.get("api").cloned().unwrap_or_default();
    let method = fields.get("method").cloned().unwrap_or_default();
    let captured = CapturedRequest {
        request_path,
        headers: headers.clone(),
        api: api.clone(),
        method: method.clone(),
        fields: fields.clone(),
        upload_filename: upload.as_ref().map(|file| file.filename.clone()),
        upload_bytes: upload.as_ref().map(|file| file.contents.len()),
    };

    let (response, keep_alive) = {
        let mut state = state.lock().expect("mock state lock");
        let operation = format!("{api}.{method}");
        if let Some(index) = state
            .request_hooks
            .iter()
            .position(|hook| hook.operation == operation)
        {
            (state.request_hooks.remove(index).action)();
        }
        if let Some(index) = state
            .remote_edits_on
            .iter()
            .position(|(trigger, ..)| *trigger == operation)
        {
            let (_, path, contents, keep_ctime) = state.remote_edits_on.remove(index);
            let file = state.files.get_mut(&path).expect("edited file exists");
            file.contents = contents;
            if !keep_ctime {
                file.ctime_seconds = mock_now_seconds();
            }
        }
        while let Some(index) = state
            .remote_writes_on
            .iter()
            .position(|(trigger, ..)| *trigger == operation)
        {
            let (_, path, contents, mtime_seconds) = state.remote_writes_on.remove(index);
            state
                .files
                .insert(path, FileNode::written(contents, mtime_seconds));
        }
        let captured_path = captured.request_path.clone();
        state.requests.push(captured);
        let routed = route_request(
            &mut state,
            &captured_path,
            &api,
            &method,
            &fields,
            &headers,
            upload,
        );
        record_watched(&mut state, &operation);
        if state
            .http_fault_after
            .as_ref()
            .is_some_and(|(trigger, _, _)| *trigger == operation)
        {
            let (_, target, status) = state.http_fault_after.take().expect("checked above");
            state.faults.push(InjectedFault {
                operation: target,
                request_path: None,
                subject: None,
                phase: FaultPhase::BeforeOperation,
                response: FaultResponse::HttpStatus(status),
                remaining: 1,
            });
        }
        (
            rotate_session_if_configured(&mut state, &api, &method, routed),
            state.keep_alive,
        )
    };
    if matches!(response, MockResponse::Drop) {
        // Everything was read; nothing is answered. A FIN, which reqwest reports exactly as it
        // does a reset: the request was sent and no response arrived. The connection is over
        // either way, so a failed shutdown changes nothing.
        let _ = stream.shutdown(std::net::Shutdown::Both);
        return false;
    }
    let keep_open = keep_alive && !client_closes;
    write_response(stream, response, keep_open);
    keep_open
}

enum MockResponse {
    /// Close the connection without a response. See [`FaultResponse::DropConnection`].
    Drop,
    Json(Value),
    JsonWithCookie {
        value: Value,
        cookie: String,
    },
    Raw(String),
    Bytes(Vec<u8>),
    HttpStatus {
        status: u16,
        body: String,
    },
}

fn route_request(
    state: &mut ServerState,
    request_path: &str,
    api: &str,
    method: &str,
    fields: &BTreeMap<String, String>,
    headers: &BTreeMap<String, String>,
    upload: Option<MultipartFile>,
) -> MockResponse {
    if let Some(response) = take_injected_fault(
        state,
        request_path,
        api,
        method,
        FaultPhase::BeforeOperation,
        fields,
    ) {
        return response;
    }
    if api == "SYNO.API.Info" && method == "query" {
        // `query=all` is a different question from the ten-name allowlist query, and this mock
        // answers it differently so a test can tell which one the client asked.
        let mut answer = if fields.get("query").map(String::as_str) == Some("all") {
            full_api_map(state.advertise_malformed_api)
        } else {
            discovery()
        };
        if let Some(map) = answer["data"].as_object_mut() {
            for api in &state.withheld_apis {
                map.remove(api);
            }
        }
        return MockResponse::Json(answer);
    }
    if api == "SYNO.API.Auth" && method == "login" {
        if let Some(marker) = &state.reflected_login_failure {
            return MockResponse::Raw(format!(
                "<html>reflected passwd={marker}&otp_code=654321</html>"
            ));
        }
        if fields.get("account") != Some(&state.expected_account)
            || fields.get("passwd") != Some(&state.expected_password)
        {
            return api_error(400);
        }
        if state.require_totp {
            match fields.get("otp_code") {
                None => return api_error_with_marker(403, "challenge-token-must-not-leak"),
                Some(code) if code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit()) => {
                    if std::mem::take(&mut state.reject_next_valid_otp) {
                        return api_error_with_marker(404, "rejected-otp-must-not-leak");
                    }
                }
                Some(_) => return api_error_with_marker(404, "rejected-otp-must-not-leak"),
            }
        }
        state.logins_seen = state.logins_seen.saturating_add(1);
        // A `SynoToken` is issued only to a login that asked for one, the way DSM does it. The
        // ablation's tokenless variant depends on this: a mock that handed out a token regardless
        // would let a client that had stopped omitting `enable_syno_token` pass unnoticed.
        let sid = current_session_id(state);
        let data = if fields.get("enable_syno_token").map(String::as_str) == Some("yes") {
            json!({"sid": sid, "synotoken": SYNO_TOKEN})
        } else {
            json!({"sid": sid})
        };
        state.rotation_pending = state.rotate_session_on.is_some();
        state.cookie_uses_remaining = 1;
        return match &state.login_cookie {
            Some(cookie) => success_with_cookie(data, cookie),
            None => success(data),
        };
    }
    if api == "SYNO.API.Auth" && method == "logout" {
        return authenticated(state, fields, headers, || success(Value::Null));
    }

    // A session displaced by a duplicate login, answered the way DSM answers it. Placed before
    // the ordinary session check so the run sees `107` rather than a generic `119`.
    if state.invalidate_on_duplicate_login
        && state.logins_seen > 1
        && fields.contains_key("SynoToken")
    {
        return api_error(107);
    }
    if state.expire_session_on.as_deref() == Some(&format!("{api}.{method}")) {
        state.expire_session_on = None;
        state.session_generation += 1;
    }
    if !valid_session(state, fields, headers) {
        return api_error(state.dead_session_code);
    }
    if let Some(remaining) = state.session_expires_after {
        if remaining == 0 {
            state.session_expires_after = state.expire_every;
            state.session_generation += 1;
            return api_error(state.dead_session_code);
        }
        state.session_expires_after = Some(remaining - 1);
    }
    match (api, method) {
        ("SYNO.FileStation.List", "list_share") => {
            let mut shares = state
                .directories
                .iter()
                .filter_map(|path| {
                    let name = path.strip_prefix('/')?;
                    (!name.is_empty() && !name.contains('/')).then(|| {
                        let disable_list = state.list_disabled_directories.contains(path);
                        json!({
                            "name": name,
                            "path": path,
                            "disable_list": disable_list,
                            "additional": {"perm": {
                                "adv_right": {"disable_list": disable_list},
                                "acl": {"read": !disable_list, "exec": !disable_list}
                            }}
                        })
                    })
                })
                .collect::<Vec<_>>();
            shares.sort_by(|left, right| left["name"].as_str().cmp(&right["name"].as_str()));
            let total = shares.len();
            let offset = fields
                .get("offset")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);
            let limit = fields
                .get("limit")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(total);
            let shares = shares
                .into_iter()
                .skip(offset)
                .take(limit)
                .collect::<Vec<_>>();
            success(json!({"total": total, "shares": shares}))
        }
        ("SYNO.FileStation.List", "getinfo") => {
            let paths = json_strings(fields.get("path"));
            let path = paths.first().cloned();
            if let Some(index) = state
                .getinfo_faults
                .iter()
                .position(|fault| paths.contains(&fault.path))
            {
                let fault = state.getinfo_faults.remove(index);
                if let Some((contents, mtime_seconds)) = fault.change_to {
                    state
                        .files
                        .insert(fault.path, FileNode::written(contents, mtime_seconds));
                }
                return MockResponse::HttpStatus {
                    status: fault.status,
                    body: "injected transient mock failure".to_owned(),
                };
            }
            let real_path = wants_real_path(fields);
            if paths.len() > 1 {
                // As DSM answers a call naming several paths: the envelope succeeds and each path
                // is described, or carries its own `408`, in the order asked.
                let files: Vec<Value> = paths
                    .iter()
                    .map(|path| {
                        listed_node(state, path, real_path)
                            .unwrap_or_else(|| json!({"code": 408, "path": path}))
                    })
                    .collect();
                return success(json!({"files": files}));
            }
            match path.and_then(|path| listed_node(state, &path, real_path)) {
                Some(node) => success(json!({"files": [node]})),
                None => api_error(408),
            }
        }
        ("SYNO.FileStation.List", "list") => {
            let folder = json_string(fields.get("folder_path")).unwrap_or_default();
            if let Some(code) = state.refused_listings.get(&folder) {
                return api_error(*code);
            }
            if !state.directories.contains(&resolve_links(state, &folder)) {
                return api_error(408);
            }
            // Paged the way DSM pages: `offset` and `limit` select from a stable order, and
            // `total` counts the whole directory, including entries DSM withholds from the page.
            let files = listed_children(state, &folder, wants_real_path(fields));
            let hidden = state.hidden_list_entries.get(&folder).copied().unwrap_or(0);
            let churn = match state.churning_listings.get_mut(&folder) {
                Some(grown) => {
                    *grown += 1;
                    *grown
                }
                None => 0,
            };
            let total = files.len() + hidden + churn;
            let offset = fields
                .get("offset")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);
            let limit = fields
                .get("limit")
                .and_then(|value| value.parse::<usize>().ok())
                .filter(|limit| *limit > 0)
                .unwrap_or(usize::MAX);
            let page = files
                .into_iter()
                .skip(offset)
                .take(limit)
                .collect::<Vec<_>>();
            let response = success(json!({"total": total, "files": page}));
            if state
                .vanish_after_listing
                .as_ref()
                .is_some_and(|(parent, _)| *parent == folder)
            {
                let (_, child) = state.vanish_after_listing.take().expect("checked above");
                let prefix = format!("{child}/");
                state
                    .directories
                    .retain(|directory| *directory != child && !directory.starts_with(&prefix));
                state.files.retain(|file, _| !file.starts_with(&prefix));
            }
            if let Some(mutation) = state.mutation_after_listing.take()
                && state.files.contains_key(&mutation.path)
            {
                state.files.insert(
                    mutation.path,
                    FileNode::written(mutation.contents, mutation.mtime_seconds),
                );
            }
            response
        }
        ("SYNO.FileStation.CheckPermission", "write") => success(Value::Null),
        ("SYNO.FileStation.Info", "get") => {
            let response = success(json!({
                "hostname": state.hostname,
                "is_manager": false,
                "support_sharing": true,
                "support_virtual_protocol": "cifs,nfs,iso",
            }));
            if let Some(hostname) = state.next_hostname.take() {
                state.hostname = hostname;
            }
            response
        }
        ("SYNO.FileStation.VirtualFolder", "list") => success(json!({"total": 0, "folders": []})),
        ("SYNO.FileStation.BackgroundTask", "list") => success(json!({"total": 0, "tasks": []})),
        ("SYNO.FileStation.CreateFolder", "create") => {
            let Some(parent) = first_json_string(fields.get("folder_path")) else {
                return api_error(101);
            };
            let Some(name) = first_json_string(fields.get("name")) else {
                return api_error(101);
            };
            let parent = resolve_links(state, &parent);
            if let Some((limit, code)) = state.refuse_names_over_bytes
                && name.len() > limit
            {
                return api_error(code);
            }
            let path = format!("{}/{}", parent.trim_end_matches('/'), name);
            if fields.get("force_parent").map(String::as_str) == Some("true") {
                insert_directory_tree(&mut state.directories, &parent);
            }
            if !state.directories.contains(&parent)
                || state.directories.contains(&path)
                || state.files.contains_key(&path)
            {
                return api_error(414);
            }
            state.directories.insert(path);
            success(Value::Null)
        }
        ("SYNO.FileStation.Upload", "upload") => {
            let Some(upload) = upload else {
                return api_error(1802);
            };
            let Some(parent) = fields.get("path") else {
                return api_error(101);
            };
            let parent = &resolve_links(state, parent);
            if let Some((limit, code)) = state.refuse_names_over_bytes
                && upload.filename.len() > limit
            {
                return api_error(code);
            }
            if fields.get("create_parents").map(String::as_str) == Some("true") {
                insert_directory_tree(&mut state.directories, parent);
            }
            if !state.directories.contains(parent) {
                return api_error(408);
            }
            let path = format!("{}/{}", parent.trim_end_matches('/'), upload.filename);
            if fields.get("overwrite").map(String::as_str) != Some("true")
                && state.files.contains_key(&path)
            {
                return api_error(414);
            }
            let mtime_ms = fields
                .get("mtime")
                .and_then(|value| value.parse::<i64>().ok())
                .unwrap_or(0);
            let mtime_seconds = if let Some(stamp) = state.upload_stamps_mtime {
                stamp
            } else if state.round_upload_mtime {
                (mtime_ms + 500).div_euclid(1000)
            } else {
                mtime_ms.div_euclid(1000)
            };
            if !state.tear_next_upload.is_empty() {
                let written = state.tear_next_upload.remove(0);
                let new = upload.contents;
                let mut torn = state
                    .files
                    .get(&path)
                    .map(|file| file.contents.clone())
                    .unwrap_or_default();
                torn.resize(new.len(), 0);
                let written = written.min(new.len());
                torn[..written].copy_from_slice(&new[..written]);
                state
                    .files
                    .insert(path, FileNode::written(torn, mtime_seconds));
                return MockResponse::Drop;
            }
            state
                .files
                .insert(path, FileNode::written(upload.contents, mtime_seconds));
            if let Some(response) = take_injected_fault(
                state,
                request_path,
                api,
                method,
                FaultPhase::AfterCommit,
                fields,
            ) {
                return response;
            }
            success(Value::Null)
        }
        ("SYNO.FileStation.MD5", "start") => {
            let Some(path) = json_string(fields.get("file_path")) else {
                return api_error(101);
            };
            // Links followed, as for every other path File Station is handed.
            let path = resolve_links(state, &path);
            if !state.files.contains_key(&path) {
                return api_error(408);
            }
            let task = format!("md5-task-{}", state.next_task);
            state.next_task += 1;
            state.md5_tasks.insert(task.clone(), path);
            success(json!({"taskid": task}))
        }
        ("SYNO.FileStation.MD5", "status") => {
            let Some(task) = json_string(fields.get("taskid")) else {
                return api_error(101);
            };
            let Some(path) = state.md5_tasks.get(&task).cloned() else {
                return api_error(state.unknown_task_code);
            };
            let answered = state.md5_status_calls.entry(task.clone()).or_insert(0);
            *answered += 1;
            if *answered <= state.md5_unfinished_statuses {
                return success(json!({"finished": false}));
            }
            let Some(file) = state.files.get(&path) else {
                return api_error(408);
            };
            let digest = Md5::digest(&file.contents);
            let digest = digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            success(json!({"finished": true, "md5": digest}))
        }
        ("SYNO.FileStation.Download", "download") => {
            let Some(path) = first_json_string(fields.get("path")) else {
                return api_error(101);
            };
            let path = resolve_links(state, &path);
            match state.files.get(&path) {
                Some(file) => MockResponse::Bytes(file.contents.clone()),
                None => api_error(408),
            }
        }
        ("SYNO.FileStation.CopyMove", "start") => {
            let Some(source) = first_json_string(fields.get("path")) else {
                return api_error(101);
            };
            let Some(destination_parent) = json_string(fields.get("dest_folder_path")) else {
                return api_error(101);
            };
            let source = resolve_links(state, &source);
            let destination_parent = resolve_links(state, &destination_parent);
            let Some(source_file) = state.files.get(&source).cloned() else {
                return api_error(408);
            };
            if !state.directories.contains(&destination_parent) {
                return api_error(408);
            }
            let name = source.rsplit('/').next().unwrap_or(&source);
            let destination = format!("{}/{}", destination_parent.trim_end_matches('/'), name);
            // `overwrite=true` replaces an existing file; otherwise an existing entry refuses the
            // copy. `remove_src=true` makes it a move.
            let overwrite = fields.get("overwrite").map(String::as_str) == Some("true");
            if state.directories.contains(&destination)
                || (state.files.contains_key(&destination) && !overwrite)
            {
                return api_error(414);
            }
            let remove_source = fields.get("remove_src").map(String::as_str) == Some("true");
            let task = format!("copy-task-{}", state.next_task);
            state.next_task += 1;
            state.copy_tasks.insert(task.clone());
            if let Some(code) = state.fail_next_copy_envelope.take() {
                state.envelope_failing_copy_tasks.insert(task.clone(), code);
                return success(json!({"taskid": task}));
            }
            if let Some((code, bytes)) = state.fail_next_copy_leaving_partial.take() {
                state.envelope_failing_copy_tasks.insert(task.clone(), code);
                let mut partial = source_file;
                partial.contents.truncate(bytes);
                state
                    .partial_copy_tasks
                    .insert(task.clone(), (destination, partial));
                return success(json!({"taskid": task}));
            }
            if std::mem::take(&mut state.fail_next_copy) {
                state.failing_copy_tasks.insert(task.clone());
                return success(json!({"taskid": task}));
            }
            let mut copy = FileNode::written(source_file.contents, source_file.mtime_seconds);
            if let Some(mtime_seconds) = state.copy_stamps_mtime {
                copy.mtime_seconds = mtime_seconds;
            }
            state.files.insert(destination, copy);
            if remove_source {
                state.files.remove(&source);
            }
            success(json!({"taskid": task}))
        }
        ("SYNO.FileStation.CopyMove", "status") => {
            let Some(task) = json_string(fields.get("taskid")) else {
                return api_error(101);
            };
            if !state.copy_tasks.contains(&task) {
                return api_error(state.unknown_task_code);
            }
            if let Some((destination, partial)) = state.partial_copy_tasks.remove(&task) {
                state.files.insert(destination, partial);
            }
            if let Some(code) = state.envelope_failing_copy_tasks.get(&task) {
                return api_error(*code);
            }
            if state.failing_copy_tasks.contains(&task) {
                return success(json!({
                    "finished": true,
                    "error": {"code": 1000, "errors": [{"code": 1000, "path": "copy"}]}
                }));
            }
            success(json!({"finished": true}))
        }
        ("SYNO.FileStation.Rename", "rename") => {
            let Some(path) = first_json_string(fields.get("path")) else {
                return api_error(101);
            };
            let Some(name) = first_json_string(fields.get("name")) else {
                return api_error(101);
            };
            let path = resolve_links(state, &path);
            let Some((parent, _)) = path.rsplit_once('/') else {
                return api_error(400);
            };
            if name.is_empty() || name.contains('/') {
                return api_error(418);
            }
            // The volume's name limit holds for a rename as it does for an upload: the atomic
            // deposit uploads under a short temporary name and meets the limit here.
            if let Some((limit, code)) = state.refuse_names_over_bytes
                && name.len() > limit
            {
                return api_error(code);
            }
            let renamed = format!("{parent}/{name}");
            if renamed == path {
                return success(json!({"files": [{"path": renamed, "name": name}]}));
            }
            // Case-sensitive, as ext4 and btrfs are: a case-only rename is an ordinary rename,
            // and only an entry that already holds the exact new name refuses it -- unless the
            // mock models rename(2), which replaces a file with a file in one step.
            let replaces = state.rename_replaces_files
                && state.files.contains_key(&renamed)
                && state.files.contains_key(&path);
            if !replaces
                && (state.files.contains_key(&renamed) || state.directories.contains(&renamed))
            {
                return api_error(414);
            }
            if let Some(mut file) = state.files.remove(&path) {
                // A rename changes the inode's status: ctime moves, as on ext4 and btrfs.
                file.ctime_seconds = mock_now_seconds();
                state.files.insert(renamed.clone(), file);
            } else if state.directories.contains(&path) {
                let prefix = format!("{path}/");
                let moved_directories = state
                    .directories
                    .iter()
                    .filter(|candidate| **candidate == path || candidate.starts_with(&prefix))
                    .cloned()
                    .collect::<Vec<_>>();
                for directory in moved_directories {
                    state.directories.remove(&directory);
                    state
                        .directories
                        .insert(format!("{renamed}{}", &directory[path.len()..]));
                }
                let moved_files = state
                    .files
                    .keys()
                    .filter(|candidate| candidate.starts_with(&prefix))
                    .cloned()
                    .collect::<Vec<_>>();
                for file in moved_files {
                    let node = state.files.remove(&file).expect("listed above");
                    state
                        .files
                        .insert(format!("{renamed}{}", &file[path.len()..]), node);
                }
            } else {
                return api_error(408);
            }
            success(json!({"files": [{"path": renamed, "name": name}]}))
        }
        ("SYNO.FileStation.Delete", "delete") => {
            let Some(path) = first_json_string(fields.get("path")) else {
                return api_error(101);
            };
            let path = resolve_links(state, &path);
            if state.files.remove(&path).is_some() {
                return success(Value::Null);
            }
            if state.directories.contains(&path) {
                let prefix = format!("{}/", path.trim_end_matches('/'));
                if state
                    .directories
                    .iter()
                    .any(|child| child.starts_with(&prefix))
                    || state.files.keys().any(|child| child.starts_with(&prefix))
                {
                    return api_error(416);
                }
                state.directories.remove(&path);
                return success(Value::Null);
            }
            api_error(408)
        }
        _ => api_error(103),
    }
}

/// Append each watched path's content when this request changed it.
fn record_watched(state: &mut ServerState, operation: &str) {
    let ServerState { watched, files, .. } = state;
    for (path, history) in watched.iter_mut() {
        let now = files.get(path).map(|file| file.contents.clone());
        if history.last().map(|(_, seen)| seen) != Some(&now) {
            history.push((operation.to_owned(), now));
        }
    }
}

fn take_injected_fault(
    state: &mut ServerState,
    request_path: &str,
    api: &str,
    method: &str,
    phase: FaultPhase,
    fields: &BTreeMap<String, String>,
) -> Option<MockResponse> {
    let operation = format!("{api}.{method}");
    let fault = state.faults.iter_mut().find(|fault| {
        fault.remaining > 0
            && fault.phase == phase
            && fault.operation == operation
            && fault
                .request_path
                .as_deref()
                .is_none_or(|expected| expected == request_path)
            && fault
                .subject
                .as_deref()
                .is_none_or(|subject| fields.values().any(|value| value.contains(subject)))
    })?;
    fault.remaining -= 1;
    Some(match fault.response {
        FaultResponse::HttpStatus(status) => MockResponse::HttpStatus {
            status,
            body: "injected transient mock failure".to_owned(),
        },
        FaultResponse::ApiError(code) => api_error(code),
        FaultResponse::DropConnection => MockResponse::Drop,
    })
}

fn authenticated(
    state: &mut ServerState,
    fields: &BTreeMap<String, String>,
    headers: &BTreeMap<String, String>,
    operation: impl FnOnce() -> MockResponse,
) -> MockResponse {
    if valid_session(state, fields, headers) {
        operation()
    } else {
        api_error(119)
    }
}

/// Whether this request presents a session the mock still recognises.
///
/// Takes `&mut` because rejecting a cookie-borne session is *destructive*: DSM deleting a session
/// record is what makes the reported failure permanent for the rest of a run, and a mock that only
/// ever answered one request badly could not reproduce it.
fn valid_session(
    state: &mut ServerState,
    fields: &BTreeMap<String, String>,
    headers: &BTreeMap<String, String>,
) -> bool {
    // The live-bug mode: a `format=sid` login is documented as "cookie will not be set", so a
    // request that nonetheless carries an `id` cookie asks DSM to resolve a cookie session it
    // never issued. This models a DSM that honours such a request once and then stops, which is
    // the sequence actually observed against a real NAS.
    if state.reject_cookie_sessions
        && headers
            .get("cookie")
            .is_some_and(|cookie| cookie.starts_with("id="))
    {
        if state.cookie_uses_remaining == 0 {
            return false;
        }
        state.cookie_uses_remaining -= 1;
    }
    let sid = current_session_id(state);
    let valid_fields = fields.get("_sid") == Some(&sid)
        && fields.get("SynoToken").map(String::as_str) == Some(SYNO_TOKEN);
    let valid_headers = !state.require_header_session_transport
        || (headers.get("cookie") == Some(&format!("id={sid}"))
            && headers.get("x-syno-token").map(String::as_str) == Some(SYNO_TOKEN));
    valid_fields && valid_headers
}

/// The session identifier the mock currently honours and issues.
fn current_session_id(state: &ServerState) -> String {
    match state.session_generation {
        0 => SESSION_ID.to_owned(),
        generation => format!("{SESSION_ID}-{generation}"),
    }
}

fn discovery() -> Value {
    json!({
        "success": true,
        "data": {
            "SYNO.API.Auth": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7},
            "SYNO.FileStation.Info": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
            "SYNO.FileStation.List": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
            "SYNO.FileStation.CreateFolder": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
            "SYNO.FileStation.Upload": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
            "SYNO.FileStation.Delete": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
            "SYNO.FileStation.MD5": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
            "SYNO.FileStation.Download": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2},
            "SYNO.FileStation.CopyMove": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 3},
            "SYNO.FileStation.CheckPermission": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 3},
            "SYNO.FileStation.Rename": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2}
        }
    })
}

/// The wider map DSM answers `query=all` with, as opposed to the ten-name allowlist query.
///
/// Deliberately a superset of [`discovery`]: it adds the File Station APIs this tool never calls,
/// two other namespaces, and -- when a test asks for it -- one entry whose value is not an object
/// at all, so the lenient enumeration path is exercised against a map a strict decoder would
/// reject outright.
fn full_api_map(advertise_malformed: bool) -> Value {
    let mut map = discovery();
    let entries = map["data"]
        .as_object_mut()
        .expect("discovery data is an object");
    for (name, min, max) in [
        ("SYNO.FileStation.Rename", 1, 2),
        ("SYNO.FileStation.VirtualFolder", 1, 2),
        ("SYNO.FileStation.BackgroundTask", 1, 3),
        ("SYNO.Core.System", 1, 1),
        ("SYNO.Core.Share", 1, 1),
        ("SYNO.DownloadStation.Task", 1, 3),
    ] {
        entries.insert(
            name.to_owned(),
            json!({"path": "entry.cgi", "minVersion": min, "maxVersion": max}),
        );
    }
    if advertise_malformed {
        entries.insert("SYNO.Broken.Api".to_owned(), json!(42));
    }
    map
}

fn success(data: Value) -> MockResponse {
    MockResponse::Json(json!({"success": true, "data": data}))
}

/// Attach a `Set-Cookie` to the first response to this operation after each login.
fn rotate_session_if_configured(
    state: &mut ServerState,
    api: &str,
    method: &str,
    response: MockResponse,
) -> MockResponse {
    let Some((operation, cookie)) = &state.rotate_session_on else {
        return response;
    };
    if !state.rotation_pending || *operation != format!("{api}.{method}") {
        return response;
    }
    let cookie = cookie.clone();
    state.rotation_pending = false;
    match response {
        MockResponse::Json(value) => MockResponse::JsonWithCookie { value, cookie },
        other => other,
    }
}

fn success_with_cookie(data: Value, cookie: &str) -> MockResponse {
    MockResponse::JsonWithCookie {
        value: json!({"success": true, "data": data}),
        cookie: cookie.to_owned(),
    }
}

fn api_error(code: i64) -> MockResponse {
    MockResponse::Json(json!({
        "success": false,
        "error": {"code": code, "errors": {"mock": "redacted authenticated detail"}}
    }))
}

fn api_error_with_marker(code: i64, marker: &str) -> MockResponse {
    MockResponse::Json(json!({
        "success": false,
        "error": {"code": code, "errors": {"token": marker}}
    }))
}

/// Whether the request asked for each entry's `real_path`.
fn wants_real_path(fields: &BTreeMap<String, String>) -> bool {
    fields
        .get("additional")
        .is_some_and(|additional| additional.contains("real_path"))
}

/// The path File Station really operates on: every folder link along `path` followed. Bounded, so
/// a link cycle resolves to *something* rather than hanging the mock.
fn resolve_links(state: &ServerState, path: &str) -> String {
    let mut resolved = path.to_owned();
    for _ in 0..32 {
        let Some((link, target)) = state
            .symlinks
            .iter()
            .find(|(link, _)| resolved == **link || resolved.starts_with(&format!("{link}/")))
        else {
            break;
        };
        resolved = format!("{target}{}", &resolved[link.len()..]);
    }
    resolved
}

/// One entry as File Station describes it at the path it was asked about, links followed.
fn listed_node(state: &ServerState, path: &str, real_path: bool) -> Option<Value> {
    let resolved = resolve_links(state, path);
    let mut node = node_value(state, &resolved)?;
    node["path"] = json!(path);
    node["name"] = json!(path.rsplit('/').next().unwrap_or(path));
    if real_path && !state.real_path_withheld.contains(path) {
        node["additional"]["real_path"] = if state.misreport_real_paths {
            let name = resolved.rsplit('/').next().unwrap_or(&resolved);
            json!(format!("/volume1/@misreported/{name}"))
        } else {
            json!(format!("/volume1{resolved}"))
        };
    }
    Some(node)
}

/// A folder's children as listed through `folder`, links followed, each with its listed path.
fn listed_children(state: &ServerState, folder: &str, real_path: bool) -> Vec<Value> {
    let resolved = resolve_links(state, folder);
    let prefix = format!("{}/", resolved.trim_end_matches('/'));
    let mut names = direct_children(state, &resolved)
        .iter()
        .filter_map(|child| child["name"].as_str().map(str::to_owned))
        .collect::<BTreeSet<_>>();
    names.extend(
        state
            .symlinks
            .keys()
            .filter(|link| link.starts_with(&prefix) && !link[prefix.len()..].contains('/'))
            .map(|link| link[prefix.len()..].to_owned()),
    );
    names
        .into_iter()
        .filter_map(|name| {
            listed_node(
                state,
                &format!("{}/{name}", folder.trim_end_matches('/')),
                real_path,
            )
        })
        .collect()
}

fn node_value(state: &ServerState, path: &str) -> Option<Value> {
    let name = path.rsplit('/').next().unwrap_or(path);
    if state.directories.contains(path) {
        return Some(json!({
            "path": path,
            "name": name,
            "isdir": true,
            "additional": {"mount_point_type": ""}
        }));
    }
    state.files.get(path).map(|file| {
        json!({
            "path": path,
            "name": name,
            "isdir": false,
            "additional": {
                "size": file.contents.len(),
                "time": {
                    "mtime": file.mtime_seconds,
                    "ctime": file.ctime_seconds,
                    "crtime": file.crtime_seconds
                },
                "mount_point_type": ""
            }
        })
    })
}

fn direct_children(state: &ServerState, folder: &str) -> Vec<Value> {
    use std::ops::Bound;
    let prefix = format!("{}/", folder.trim_end_matches('/'));
    // Ranged from the prefix rather than filtered over every entry: a whole-store scan per page
    // made the mock O(entries) per listing, and a scale test measured the mock instead of the
    // client (scale-harness lesson).
    let mut children = state
        .directories
        .range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
        .take_while(|path| path.starts_with(&prefix))
        .filter(|path| !path[prefix.len()..].contains('/'))
        .filter_map(|path| node_value(state, path))
        .chain(
            state
                .files
                .range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
                .map(|(path, _)| path)
                .take_while(|path| path.starts_with(&prefix))
                .filter(|path| !path[prefix.len()..].contains('/'))
                .filter_map(|path| node_value(state, path)),
        )
        .collect::<Vec<_>>();
    children.sort_by(|left, right| left["name"].as_str().cmp(&right["name"].as_str()));
    children
}

fn insert_directory_tree(directories: &mut BTreeSet<String>, path: &str) {
    let mut current = String::new();
    for component in path.split('/').filter(|component| !component.is_empty()) {
        current.push('/');
        current.push_str(component);
        directories.insert(current.clone());
    }
}

#[derive(Debug)]
struct MultipartFile {
    filename: String,
    contents: Vec<u8>,
}

fn parse_multipart(
    content_type: &str,
    body: &[u8],
) -> (BTreeMap<String, String>, Option<MultipartFile>) {
    let boundary = content_type
        .split(';')
        .map(str::trim)
        .find_map(|part| part.strip_prefix("boundary="))
        .map(|value| value.trim_matches('"'))
        .expect("multipart request has a boundary");
    let delimiter = format!("--{boundary}").into_bytes();
    let mut fields = BTreeMap::new();
    let mut upload = None;
    for raw_part in split_bytes(body, &delimiter).into_iter().skip(1) {
        if raw_part.starts_with(b"--") {
            break;
        }
        let part = raw_part.strip_prefix(b"\r\n").unwrap_or(raw_part);
        let part = part.strip_suffix(b"\r\n").unwrap_or(part);
        let Some(header_end) = find_bytes(part, b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8(part[..header_end].to_vec())
            .expect("multipart headers are valid UTF-8");
        let disposition = headers
            .lines()
            .find(|line| {
                line.to_ascii_lowercase()
                    .starts_with("content-disposition:")
            })
            .expect("multipart part has Content-Disposition");
        let name = disposition_parameter(disposition, "name").expect("multipart part has a name");
        let contents = part[header_end + 4..].to_vec();
        if let Some(filename) = disposition_parameter(disposition, "filename") {
            upload = Some(MultipartFile { filename, contents });
        } else {
            fields.insert(
                name,
                String::from_utf8(contents).expect("multipart text field is valid UTF-8"),
            );
        }
    }
    (fields, upload)
}

fn disposition_parameter(line: &str, name: &str) -> Option<String> {
    line.split(';').map(str::trim).find_map(|part| {
        let (key, value) = part.split_once('=')?;
        (key == name).then(|| value.trim_matches('"').to_owned())
    })
}

fn split_bytes<'a>(haystack: &'a [u8], needle: &[u8]) -> Vec<&'a [u8]> {
    let mut output = Vec::new();
    let mut start = 0;
    while let Some(relative) = find_bytes(&haystack[start..], needle) {
        let end = start + relative;
        output.push(&haystack[start..end]);
        start = end + needle.len();
    }
    output.push(&haystack[start..]);
    output
}

/// Read one request, or `None` when the peer opened a connection and sent nothing on it.
///
/// A transport reachability probe legitimately completes a TCP handshake and closes without
/// writing a byte, and every real HTTP server tolerates that. Treating it as a protocol violation
/// would model something no server does, and would make the mock fail on traffic the client is
/// entitled to send.
/// What reading one request produced.
enum RequestRead {
    Complete((String, BTreeMap<String, String>, Vec<u8>)),
    /// The client closed or reset the connection after the headers and before the whole body: a
    /// cancelled or stopped upload, which a real server simply discards.
    AbortedBody,
}

/// Read one request, waiting as long as the client keeps the connection open and the mock runs.
///
/// `None` when the client closed (or reset) the connection between requests, or the mock is
/// shutting down.
fn read_request(stream: &mut TcpStream, shutdown: &AtomicBool) -> Option<RequestRead> {
    // A short poll, so an idle keep-alive connection notices the mock shutting down.
    stream
        .set_read_timeout(Some(Duration::from_millis(50)))
        .expect("set mock read timeout");
    let mut read = |buffer: &mut [u8], between_requests: bool| -> Option<usize> {
        loop {
            match stream.read(buffer) {
                Ok(count) => return Some(count),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if shutdown.load(Ordering::Acquire) {
                        return None;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                // A client that resets an idle connection simply ends it.
                Err(error)
                    if between_requests
                        && matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                        ) =>
                {
                    return Some(0);
                }
                Err(error) => panic!("read mock request: {error}"),
            }
        }
    };
    let mut received = Vec::new();
    let header_end = loop {
        let mut buffer = [0_u8; 8192];
        let count = read(&mut buffer, received.is_empty())?;
        if count == 0 {
            assert!(
                received.is_empty(),
                "client closed part-way through a request header block"
            );
            return None;
        }
        received.extend_from_slice(&buffer[..count]);
        if let Some(position) = find_bytes(&received, b"\r\n\r\n") {
            break position + 4;
        }
    };
    let header_text = String::from_utf8(received[..header_end].to_vec())
        .expect("request headers are valid UTF-8");
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().expect("request line");
    let request_path = request_line
        .split_whitespace()
        .nth(1)
        .expect("request path")
        .to_owned();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect::<BTreeMap<_, _>>();
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    while received.len() - header_end < content_length {
        let mut buffer = [0_u8; 8192];
        // A reset mid-body is the client giving the request up, as a close is.
        let count = read(&mut buffer, true)?;
        if count == 0 {
            return Some(RequestRead::AbortedBody);
        }
        received.extend_from_slice(&buffer[..count]);
    }
    Some(RequestRead::Complete((
        request_path,
        headers,
        received[header_end..header_end + content_length].to_vec(),
    )))
}

fn write_response(stream: &mut TcpStream, response: MockResponse, keep_open: bool) {
    let (status, reason, content_type, cookie, body) = match response {
        MockResponse::Drop => unreachable!("a dropped connection is never answered"),
        MockResponse::Json(value) => (
            200,
            "OK",
            "application/json",
            None,
            value.to_string().into_bytes(),
        ),
        MockResponse::JsonWithCookie { value, cookie } => (
            200,
            "OK",
            "application/json",
            Some(cookie),
            value.to_string().into_bytes(),
        ),
        MockResponse::Raw(body) => (200, "OK", "text/html", None, body.into_bytes()),
        MockResponse::Bytes(body) => (200, "OK", "application/octet-stream", None, body),
        MockResponse::HttpStatus { status, body } => (
            status,
            http_reason(status),
            "text/plain",
            None,
            body.into_bytes(),
        ),
    };
    let cookie_header = cookie
        .map(|cookie| format!("Set-Cookie: {cookie}\r\n"))
        .unwrap_or_default();
    // Persistent unless asked otherwise, as HTTP/1.1 and nginx are. Announcing `close` on every
    // response kept the client from ever reusing a connection, so its keep-alive paths were never
    // exercised.
    let connection_header = if keep_open {
        ""
    } else {
        "Connection: close\r\n"
    };
    // One write per response, with Nagle off: a header and a body in two writes stall on
    // delayed ACK, which skewed every timing taken against this mock (scale-harness lesson).
    let mut out = format!(
        "HTTP/1.1 {status} {reason}\r\nDate: {}\r\nContent-Type: {content_type}\r\n{cookie_header}Content-Length: {}\r\n{connection_header}\r\n",
        http_date(mock_now_seconds()),
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(&body);
    let _ = stream.set_nodelay(true);
    stream.write_all(&out).expect("write mock response");
    stream.flush().expect("flush mock response");
}

/// IMF-fixdate for `seconds`, as an HTTP server's `Date` header carries it.
fn http_date(seconds: i64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = seconds.div_euclid(86_400);
    let clock = seconds.rem_euclid(86_400);
    // Civil date from days (Howard Hinnant's algorithm).
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{}, {day:02} {} {year:04} {:02}:{:02}:{:02} GMT",
        DAYS[usize::try_from(days.rem_euclid(7)).expect("weekday index")],
        MONTHS[usize::try_from(month - 1).expect("month index")],
        clock / 3_600,
        clock % 3_600 / 60,
        clock % 60
    )
}

fn http_reason(status: u16) -> &'static str {
    match status {
        408 => "Request Timeout",
        425 => "Too Early",
        429 => "Too Many Requests",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Injected Failure",
    }
}

fn parse_urlencoded(body: &[u8]) -> BTreeMap<String, String> {
    String::from_utf8_lossy(body)
        .split('&')
        .filter_map(|field| field.split_once('='))
        .map(|(name, value)| (url_decode(name), url_decode(value)))
        .collect()
}

fn url_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                output.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let high = hex(bytes[index + 1]);
                let low = hex(bytes[index + 2]);
                if let (Some(high), Some(low)) = (high, low) {
                    output.push(high * 16 + low);
                    index += 3;
                } else {
                    output.push(bytes[index]);
                    index += 1;
                }
            }
            byte => {
                output.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(output).expect("form field is valid UTF-8")
}

fn hex(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

fn json_string(value: Option<&String>) -> Option<String> {
    serde_json::from_str::<String>(value?).ok()
}

fn json_strings(value: Option<&String>) -> Vec<String> {
    value
        .and_then(|value| serde_json::from_str::<Vec<String>>(value).ok())
        .unwrap_or_default()
}

fn first_json_string(value: Option<&String>) -> Option<String> {
    serde_json::from_str::<Vec<String>>(value?)
        .ok()
        .and_then(|mut values| values.drain(..).next())
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
