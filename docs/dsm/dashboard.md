# Dashboard and navigation

[Open the real DSM dashboard in the public demo](../demo/dsm/index.html) to browse fictional
profiles, routines and outcomes without connecting to a NAS.


The SPK registers **Synology Drive Sync** as an administrator-only native DSM Vue AppWindow. Package
Center's **Open** action targets the same application class. It is self-contained inside the SPK:
the bundle loads no CDN scripts, fonts, images, analytics, or hosted search service.

## Native DSM AppWindow contract

`INFO` binds `dsmuidir="synology-drive-sync:ui"` and
`dsmappname="SYNO.SDS.App.SynologyDriveSync.Instance"`. The installed `ui/config` is keyed first by
the exact content-addressed `SynologyDriveSync.<bundle-sha256-prefix>.js` filename, then by that
application class. Its entry declares `type="app"` and
the matching `appWindow`; it is not a `type=url` pop-up or an iframe around a standalone HTML page.
The bundle registers the class through `SYNO.namespace` and `Vue.extend`, then renders the dashboard
inside DSM's `v-app-instance` and `v-app-window` components. DSM loads that packaged module and
`style.css`; a changed bundle receives a changed URL so DSM or a reverse proxy cannot reuse the
previous JavaScript across an upgrade. The module-keyed native AppWindow is the only
application UI: there is no `type=url` entry, standalone `ui/index.html`, or undocumented
`launchApp` redirect. Opening the third-party directory in a separate browser tab is not the DSM
AppWindow launch contract and may legitimately return DSM's generic page-not-found response.

The AppWindow calls the canonical same-origin CGI endpoint
`/webman/3rdparty/synology-drive-sync/api.cgi` directly. The explicit
`dsmuidir="synology-drive-sync:ui"` mapping lets DSM expose that package-owned endpoint through its
framework-managed third-party path while the rootless CGI/socket authentication boundary remains
unchanged.

Package lifecycle scripts never create, replace, or repair that `/usr/syno` link. Doing so would
cross DSM's framework boundary and would require privileges the package deliberately does not have.
If Package Center's **Open** action shows DSM's “page not found” response, use the read-only
[AppWindow diagnostics](troubleshooting.md#dsm-says-the-page-is-not-found-when-opening-the-app)
instead of hand-creating a link or changing ownership.

> [!NOTE]
> The native AppWindow first uses the official same-origin
> `GET /webapi/entry.cgi?api=SYNO.API.Auth&version=6&method=token` bootstrap. It encodes a valid
> returned token exactly once, keeps it only in module memory, and sends it only as `X-SYNO-TOKEN`
> to the packaged CGI; the browser separately sends the DSM cookie through same-origin credentials.
> It never reads a token from or writes one to the launch URL, history, request body, persistent
> storage, or logs. Server-side authentication probes `X_OK` on the fixed DSM helper before metadata
> validation: an executable entry is fully validated/revalidated before direct execution, while
> `EACCES` skips the validator and selects the bounded loopback user-service path. Package mutation
> still requires the independently issued package CSRF token.

## Desktop widget

The same installed module registers a second DSM class,
`SYNO.SDS.App.SynologyDriveSync.Widget`, with `type="widget"`. DSM lists every registered widget
class in the desktop widget panel, so the card appears under the panel's **+** button once the
package is installed and started. Adding it pins a 318-pixel card that shows sync state at a glance;
clicking the card's header icon opens the full AppWindow.

The card has two sizes, both chosen by DSM rather than by the package:

| Card size | Shows |
| --- | --- |
| Medium (84 px) | Overall health headline, one supporting line, and the active-run banner |
| Expanded (168 px) | The same headline plus a scrolling per-profile list |

Each profile row reports the best evidence the package status snapshot actually carries. Where a
routine exists for the profile, the row reports that routine's own last execution state
(`Succeeded`, `Failed`, `Running`, `Deferred`, `Scheduled`, or `Not yet run`) and the age of its last
success. A row is led by the profile's own recorded outcome (`outcomes.profiles[]`), so a profile
whose last run failed no longer reads `Doctor passed`. Only where the profile has no recorded run does
the row fall back to the cached Doctor result and say so explicitly (`Not run` with `Doctor passed; no
sync recorded`, `Doctor failed`, or `No routine`). The headline reports the worst state present rather than an average: an untrusted
controller identity outranks everything; a failed, died or unknown last run (or unreadable failure
alerts) outranks a failing profile, which outranks a stopped service, which outranks profiles needing
attention, partial runs and unwritten records, which outrank a profile that has never run. A
snapshot with no `outcomes` block is never called healthy. After a failed read every row is marked
`(stale)` with an unknown level (failures stay red) and the headline says “Status is stale”, so a
retained snapshot never shows green under a dead bridge.

The widget is read-only. It calls only the `snapshot` read of the same authenticated CGI bridge the
AppWindow uses, and it can neither queue an operation nor reach a secret. Its refresh discipline is
deliberately conservative, because a pinned widget otherwise polls a NAS for the whole life of a DSM
session:

- it holds no timer at all until DSM activates the card, and drops the timer immediately when the
  card is minimised, the widget panel is closed, or the DSM browser tab is hidden;
- it rests at one read per 60 seconds, matching the interval DSM's own first-party desktop widgets
  register, and reads every 20 seconds only while a run is genuinely in flight;
- it never polls faster than the AppWindow's own **Status refresh** setting, which it reads from the
  same stored preference, so raising that setting also slows the widget;
- consecutive failures back the interval off to a five-minute floor, and one successful read clears
  the backoff. A failure the package did not name (the request never completed, or an HTTP 401, 429 or
  5xx without a package code) ramps the same way from the second consecutive failure. A DSM
  authentication refusal the package names stops the card instead (see below);
- a DSM window that has been minimised (its element reports no layout box) rests at the 60-second
  cadence and resumes at once when it is restored. This is a heuristic: if DSM hides a window another
  way, nothing slows, which costs load but not correctness; The card keeps displaying the last snapshot it did retrieve and marks itself
  `Retrying slowly` rather than blanking.

### When the widget cannot read the package

A pinned card outlives the package it reports on, so an unreachable or unauthenticated bridge is a
normal state for it rather than an error case. The card names the reason instead of showing a
generic failure, using the same titles the AppWindow's connection banner uses for the same
conditions:

| What happened | Card headline | What to do |
| --- | --- | --- |
| Package stopped, or its helper or web API could not start | Package service unavailable | Start the package in Package Center |
| DSM session no longer valid for the package CGI | DSM session expired | Sign in to DSM again |
| Account is not a DSM administrator, or HTTPS is required | DSM access denied | Use a DSM administrator account |
| DSM did not reach the package's native API route | Package UI route unavailable | Repair or reinstall the package release |
| Bundle and package API schemas disagree | UI and package versions differ | Repair or reinstall one complete release |
| Request did not complete at all | Package bridge unavailable | Confirm the package is running |

A single failed read never changes the headline; the card keeps showing the last status it did
retrieve. The reason takes over once two consecutive reads have failed, or immediately when the
widget has never had a successful read. Rows from the last good snapshot stay on screen underneath
with their ages attached, and the footer keeps the timestamp of that reading, so a stale card is
always distinguishable from a current one.

The card has no spinner and performs no retry inside a poll: one scheduled read is exactly one
request. A permanently failing bridge therefore settles at one snapshot request per five minutes
per open DSM desktop, plus at most one DSM token request alongside it, and stops entirely the moment
the card is minimised, the widget panel is closed, or the browser tab is hidden. A successful read
clears the backoff and the card recovers on its own without being removed and re-added.

The widget follows the AppWindow's **Theme** preference and adds no DSM taskbar tray button; desktop
alerts remain the only notification surface.

## Connection and read-only states

The footer distinguishes these states:

- **Authenticated control service** means the ordinary package-owned CGI passed its fail-closed
  exact non-root package-UID identity check and reached the package-user API service over its fixed private socket; the
  current session passed authentication, administrator membership, SynoToken validation when the
  bootstrap supplied one, and CSRF bootstrap checks; and the snapshot explicitly grants mutation
  capabilities.
- **Package status · read-only** means a snapshot was available but one or more mutation
  capabilities were not granted. Buttons that could change package state remain disabled.
- **Status unavailable** means snapshot refresh failed. Existing values may be stale; the interface
  does not silently treat them as current.

### Stale status carries its age and its cause

A failed refresh does not discard the snapshot already on screen — that document is the only
evidence the window has left, and blanking it would remove the very state an operator is trying to
read. What the failure changes is the label above it. **Status unavailable** is reserved for a
window that has never had a successful read. Once one document is held, the header instead reports
how long it has been held and why it stopped moving:

| Situation | Header |
| --- | --- |
| A document is held and the refresh failed | `Stale · as of 4 minutes ago; the package could not refresh it: the package is busy.` |
| The same, with no named cause from the package | `Stale · as of 4 minutes ago; the package could not refresh it.` |
| Nothing has been read for longer than five minutes | `Unanswered · the package has not answered for 6 minutes: the package is busy. These values are no longer current evidence.` |
| Nothing has ever been read | `Status unavailable` |

The age in this header is the browser's own receipt time, not the snapshot's `generated_at_epoch`. The
two answer different questions: the epoch is the package's clock and needs an agreement about skew
that a NAS with an unset clock cannot supply, while "how long have you been looking at this" is a
question about this window. The evidence ages inside the snapshot ("Observed", "Oldest evidence") are
the opposite case: they are measured against the snapshot's own clock, so a browser whose clock differs
from the NAS's no longer shows "121 minutes ago" for a fresh reading. The snapshot also carries
`nas_clock` (`now_epoch`, `utc_offset_seconds`, `zone`, read by the API service). When the NAS's UTC
offset differs from the browser's, absolute times (the last result, Activity rows) are followed by the
same instant in NAS time, for example `(NAS 2026-10-24 22:40)`. The fields are `null` with an `error`
(`clock_unavailable` or `timezone_unavailable`) when the NAS clock or zone cannot be read, never a
guessed UTC. Five minutes is not a new threshold — it is the widget's own failure-backoff
floor, the point past which the most patient surface in the bundle has given up on a fresh answer.

The cause comes from the code the package names in its failure envelope, and the same codes decide
whether the window keeps asking:

- a package that is **busy, slow, or answering badly** is retried on a bounded ramp that starts at
  the configured cadence, then holds at **60 seconds** from the second consecutive failure, and
  clears completely on the first success. The AppWindow never backs off past 60 seconds, so a bridge
  that returns is noticed within a minute. (The desktop widget keeps its own, slower
  60/120/240/300-second ramp.) One failed read is never treated as a verdict. An Activity or Logs read
  that succeeds while the status document is stale also reads the status again at once, instead of
  waiting for the next scheduled poll, and the window disables every action that would change
  something while the status shown is stale;
- a package that is **stopping or upgrading** is retried at the configured cadence with a
  twenty-second floor, because that condition clears on its own and a one-second poll against a
  ten-minute upgrade is pure load;
- a package that **will not vouch for its own runtime** — unsafe files, unsafe permissions, an
  unreadable security policy, a corrupt transition marker, an unset clock — is not retried at all.
  The header says automatic refresh has stopped, and **Retry** re-arms it once the package is
  repaired. Polling through a fault that waiting cannot fix only buries the operator's own repair
  under identical failures;
- a **DSM session that DSM refused** (any `dsm_authentication_*` 401: `dsm_authentication_rejected`,
  `dsm_authentication_webapi_rejected`, `dsm_authentication_quickconnect_unsupported`) is not asked
  about again by anything automatic, in the AppWindow or on the desktop card: no timer, visibility
  change or background read. Each request would present the refused session to DSM once more, and
  DSM's session check is exactly what failed (through a QuickConnect relay DSM may refuse it). The
  page answers further requests itself without touching the NAS, and the app does not retry by
  itself. Opening the app or selecting **Retry** sends one request; the card resumes when that one
  is accepted.

The Activity feed draws the newest 200 rows that match its filter and says "N older events not shown"
with a **Show older** button that draws 200 more (the heading still counts the whole filtered list,
and **Copy visible** copies every match), so a thousand-event feed does not stall the page.

By default the feed folds the rows of one run into one row with its outcome and duration (`Run of
nightly succeeded in 25 s · 5 events`): the run's audit records (`audit.*`/`module.*` rows of one
`[<transaction>]`) and its `run.started` with the next terminal `run.*` row of the same profile. An
audited change folds by its transaction the same way. **Show its events** opens a fold, **Show every
event** draws every row as recorded, and **Group by run** folds them again. A `warn` or `error` row is
never folded away: it is drawn under its run's row while the fold is closed. A run or change without a
terminal row yet is not folded. Searching, the filters and copying act on the recorded events.

The Activity and Logs feeds settle independently of each other and retain their rows the same way,
so the feed state beside them dates what is left on screen: `activity feed unavailable, retained
rows are 4 hours old`. A feed that fails shows the cause (HTTP status, the package's error code and
message) above the tabs, whichever is open, and the “no events recorded” text appears only after a
read that succeeded: a failed or still-running first read never reads as an empty history. A document
in an unexpected shape counts as a failed read. Status ages and the clock are kept moving between
polls (a 30-second tick), so an old reading does not look fresh just because nothing replaced it. `docs/dsm/troubleshooting.md` lists the codes and what each one means.

Every retained document lives in the window that read it. It is never keyed, never shared between
tabs, never written to browser storage, and gone when the window closes: a tab is one DSM session,
one package identity and one argument set, which is what makes holding the document safe at all.

A snapshot with a missing or non-object member (a `profiles`, `routines` or `health` entry that is
`null`) is read with those entries dropped rather than failing the page. If rendering throws, the window
shows an error banner and clears it by itself on the first later render that succeeds; an error in a
handler or watcher, which says nothing about the page, keeps the banner. A window whose root element has
been removed from the page without DSM destroying it (DSM did not call `$destroy`; see
[production acceptance](../production-acceptance.md#questions-only-a-real-nas-can-answer), probe 14) is
disposed after two consecutive 30-second clock ticks seeing it detached, which stops its polling.

Mutation controls require both a valid independent package CSRF token and
`capabilities.mutations=true`. Secret controls additionally require `capabilities.secrets=true`,
and **Disposable write test** requires `capabilities.write_test=true`. A direct package-user
`sdsync-dsm api snapshot` intentionally reports those capabilities as false; only the authenticated
API service can grant them after every server-side check passes.

## Overview

Overview is an operational summary, not a substitute for Doctor or a reviewed Plan. It shows:

| Card or panel | Meaning |
| --- | --- |
| Service | `running`, `stopped`, or `untrusted` controller evidence from the package snapshot |
| Profiles | Configured profile count and how many have protected password material |
| Next routine | Earliest reported `next_run_epoch` among enabled per-profile routines |
| Last result | The run outcome (`succeeded`, `partial`, `failed`, `busy`, `cancelled`, `stale`, `unknown`) with its reason in words and the runner's one-line cause, plus its completion time when known |
| Active scope | Named profile or `all` while an operation is running |
| Realtime | Count of enabled realtime routines and whether polling fallback is visible |
| Profiles | Profile name, logical destination, default marker, and password-presence status |
| Last operation | Operation (`plan` or `sync`), state, scope, start, and finish evidence |

An **attention list** above these cards (on Overview and Activity) names every run outcome that needs
a look: a failed or died run with its cause, consecutive failures against the alert threshold,
unreadable failure alerts, partial runs and skipped or deferred entries, records that could not be
written, a run that has been going for more than six hours or has shown no progress for 30 minutes,
a routine whose deletion limit can never be satisfied (*blocked*), a configuration saved but not yet
applied by the running controller, unreadable status figures, and the service itself: an
**untrusted** controller identity (failure), a **stopped** controller (warning) and a **silent**
controller (warning: it reports `running`, has no active child process and has not updated its record
for three minutes; a controller with an active child process and an old heartbeat, such as a long sync,
raises nothing). A wedged controller therefore no longer reads as "All profiles healthy" in the widget
either. It persists in every poll until a success clears it, so it
does not depend on having seen a notification, and a failure that happened while the page was closed
is announced once, by a toast, when it loads. A **chip in the top bar**, on every page, counts the
distinct problems (a failed all-profiles run and the profiles it failed count once) and opens the
Overview. A failure toast does not fade: it stays until dismissed, identical failures are not stacked,
and at most four are kept. Before the first status read the cards say **Not read**, and the Profiles
and Routines lists say they have not been read yet, instead of asserting that nothing is configured.
Starting a second full sync while one is running (or one was queued from this window in the last ten
minutes) says so in the confirmation: "A sync is already running (started 12 minutes ago). A second one
is queued behind it", with the button **Queue another**. Each profile shows a “Last run:” line, the
tree-comparison table notes “Last run failed: …” beside a profile whose last run failed (a comparison
is taken when someone asks, not a verdict on the last run), and while the bridge is unreachable the
page is dimmed rather than left looking current.

Three more items come from the daemon engine (see [Service engine](operations.md#service-engine)):

- **`<profile>`: not synced until you fix this** (amber) is a profile held after a lasting failure.
  For an out-of-memory kill it names the kill and the memory a run could use, and says that
  **Run now**, or a change to the profile's settings or the performance level, lets it run again; if
  the record that holds the profile cannot be read, it says automatic runs stay held and **Run now**
  clears it. See [Lasting block](operations.md#lasting-block-after-an-out-of-memory-kill).
- **`<profile>`: checksum index needs attention** (amber) is a verified-pair index problem named with
  its cause and path: damaged (set aside and rebuilt), locked, on a read-only location, unsafe,
  failed to save, bound to another source or destination, or a canary mismatch. An index retired
  because the profile was re-created is information on the profile's index line, not an item.
- **The service engine setting is not understood; the daemon runs** (amber) means
  `var/state/engine` holds something other than `daemon` or `shell`. The About page shows the engine
  in use: `daemon`, or `shell (fallback)`.

**Plan all profiles** and **Run all profiles** enqueue an action with scope `all`. The dashboard does
not enable deletion from these quick actions. Use the reviewed deletion flow documented under
[Deletion approval](routines.md#deletion-approval-is-layered).

## Profiles

Profiles lists every configured target and provides the graphical editor. Selecting an existing
profile makes its name read-only; renaming is not an implicit create-and-orphan operation. To use a
new name, create a new profile deliberately, validate it, and then remove the old profile.

The editor groups basic destination settings, deletion controls, advanced network/logging fields,
and three secret-state editors. See:

- [Profiles and destinations](profiles.md) for every displayed field and constraint;
- [Secrets and protected values](secrets.md) for keep, replace, clear, non-disclosure, and ordering.

Each profile's **Last run:** line also ends with what the run did with the checksum index, for
example `Checksum index: warm, 1,000 pairs; 975 reused, 25 checked live (25 canary)`: the state (`off`, `cold`, `warm`, `refreshed`,
`unusable` or `local-only`), the pairs held, how many were reused and how many were checked live, and
the canary. See [Verified-pair index](../pair-index.md).

The underlying save is queued, but the page polls its sanitized result and reports success only after
the controller completes it. A save made while a sync is running is committed too, and reads **Saved,
takes effect on the next run** (`applies_next_run`): the run in flight keeps the settings it started
with. Only a change that would touch a running profile is refused (exit `75`, `profile_running:`); see
[Saves beside a daemon run](operations.md#saves-beside-a-daemon-run). A save that completed but carries warnings (for example, the running
controller could not be told to reload, so the previous schedule or policy is still in effect) is shown
as saved with a persistent red *Saved, but it is not fully in effect* notice that names each warning
and can be dismissed; it is never reported as plain success. Configuration is applied first, followed by
each requested secret operation in order. A lost POST acknowledgement is recovered by replaying the exact serialized
request, request ID and authentication snapshot up to two times; the package returns the same job
instead of creating a duplicate. A replay carries a fresh CSRF token when the earlier one has gone
stale or was answered with a 403 the page could not read, and is not sent at all if no fresh token
can be had. Configuration and secret stages also have bounded result
observation so the editor cannot stay busy indefinitely.

If a later stage fails or remains outcome-unknown after recovery, the page reports the profile as
partially applied when an earlier stage completed and preserves the editor. Only confirmed secret
stages are cleared; unapplied values remain available while Activity, Logs, and a fresh package
snapshot are inspected. The preserved form is not overwritten by that evidence refresh. Only the
profile mutation scope and its autosave are paused; independent configuration scopes remain
available, while routine changes and Run/Doctor stay paused because they depend on settled profile
state. Reopen the AppWindow to clear the affected scope only after reconciling authoritative profile
and credential-presence state. Authentication testing and target browsing use an independent
incident scope, but an unresolved request blocks another authentication or File Station request so
two temporary sessions cannot overlap. The affected profile and credential fields are also frozen so
the exact submitted draft cannot drift. **Reconcile connection request** performs a read-only lookup
of the exact request/job/operation result. An exactly correlated terminal result unlocks the draft;
unresolved or mismatched evidence keeps it locked without submitting another request.

## Routines

Routines opens on **Configured routines**, a catalog of per-profile automation. **New routine** opens
the **Routine editor** beside the catalog; selecting a saved routine opens that same editor with the
profile's automation policy loaded. The page shows each routine's requested
mode, effective backend, state, next run, and last success. The Overview realtime card makes an
`inotify` backend or `polling` fallback visible, and each enabled realtime routine whose native
watcher is not in use (`watch_unavailable`, `watch_limit` or `watch_setup_failed`) is an amber item in
the Overview's attention list, and so in the top-bar chip, with the same guidance as the editor.

The editor shows only timing controls that affect the selected mode: interval cadence, daily
weekdays/window, or realtime debounce/polling. Manual Plan, manual Run, the legacy global interval
schedule, and per-profile routines share one host-local run lock. See
[Routines and scheduling](routines.md).

## Health / Doctor

Doctor can target one named profile or all profiles. The level selector is explicit:

- **Quick** skips the source and performs unauthenticated routing, TLS, reverse-proxy, and DSM/File
  Station discovery checks.
- **Standard** (the default) scans source names, metadata, boundaries, exclusions, and enumeration
  readability without hashing payloads, then authenticates and checks target capabilities,
  permission, bounded inventory, and logout.
- **Extensive** additionally hashes every source payload with MD5, CRC32, and SHA-256 and requires
  the fullest target capability evidence. It remains read-only by itself.

The package runs the target side independently even when the Standard/Extensive source scan fails,
then returns nonzero if either failed. This lets the AppWindow retain useful negotiation or
authentication evidence instead of stopping at the first local-source problem.

Each target result is shown as an overall verdict and a negotiation-to-target breakdown. Routing,
API discovery, authentication, File Station capabilities, destination permission, destination
inventory, write/verify/cleanup, and logout each show **OK**, **warning**, **not OK**, or **skipped**,
with elapsed time and bounded detail. The copy action exports the same credential-redacted evidence
for troubleshooting. A warning does not count as success for a missing check, and a skipped check is
never presented as healthy.

Standard and Extensive destination inventory displays no more than five deterministically selected
direct children plus File Station's total count and an explicit truncated marker. It is one bounded,
non-recursive page with safe metadata only: it does not read or hash remote payloads, expose ACLs or
secrets, or replace the full Plan/Run inventory. Extensive does not expand that listing.

The local **source browser** is bounded in time as well as in size: a listing that exhausts its
six-second budget (a slow SMB or USB mount, for example) returns what it has with `truncated` and
`time_limited` set to true, and the dashboard says the list is partial, rather than waiting on the
mount.

**Disposable write test** is a separate, capability-gated mutation opt-in. Enabling it locks the
level to Extensive and requires confirmation. It briefly creates and uploads a unique probe,
verifies size, MD5, CRC32, and SHA-256, reports whether the destination kept the uploaded
modification time, may exercise same-target copy, and removes the probe.
Use it only in a prepared non-critical existing destination.

The API initially queues the action, then the page polls its sanitized terminal result before
reporting the Doctor verdict. Pending Doctor observations have no overall client deadline, but they
do not run unwatched: while the browser tab is hidden the result is asked for every 15 seconds
instead of every few seconds (showing the tab ends the wait at once), and after ten minutes with no
progress published the page says so and offers **Stop waiting**. Stopping the wait frees the form and
ends that one observation; it cancels nothing, the NAS may still run the job, and the result is
recorded in Activity when it ends. The same holds for the sync status walk and Resync. An
`expired_or_missing` result, an invalid result document, or five consecutive result-observation
failures yields outcome-unknown; inspect Activity and refreshed cached health evidence to determine
what completed. Only the Run/Doctor operation scope is then paused in that AppWindow. Profile,
routine, notification, security, and interface work remains available.

The target-health table never fabricates evidence. Missing reachability, authentication,
writability, latency, or timestamp data is shown as **Unavailable**. Free space is displayed only
when the backend sets an explicit proof flag. See [Health and Doctor](operations.md#health-and-doctor).

## Activity / Logs

Activity presents structured, fixed-code events; Logs presents bounded lines from API/CGI, private
Doctor discovery, controller, scheduler, sync, and mandatory audit sources. The page separates them
into five keyboard-accessible subtabs. **All events** shows every recorded category. **Changes**
narrows to audit, configuration, secrets, and security — what saves and autosaves produced, and who
did them. **Operations** narrows to operations, routines, sync, and scheduler — Plan, Run, Resync,
Doctor, Clear, and scheduled runs. **Service** narrows to bridge, authentication, controller, and
notifications. **Package logs** holds the bounded log view. The four event tabs share one feed and
one Search/Level filter pair; the Category dropdown offers only the categories in the active lens
(plus "All categories" for that lens), and switching lenses resets an out-of-lens Category selection
back to all. Pause/resume live updates and Clear view act on the whole page and keep their meaning
on every tab.

Package logs supports `100`, `200`, `500`, or `1000` lines and can pause live updates without
stopping package logging. For each source the service reads the retained rotations backwards from the
newest line, so the newest requested suffix that fits the response budget is returned; a source whose
read stopped at its scan budget says *newest lines only; older history was not scanned*. A selected
source is read alone; the `all` response is globally bounded below the bridge capture limit. The
**Core error output** source shows the core's own stderr of the last few runs. Every error line is
shown whatever the log level, and a path in a sync-log record is shown decoded from its percent-encoded
form.
**Clear view** clears only the browser presentation; it does not delete package logs.

Snapshot polling pauses while the document is hidden. Log polling occurs only while the Package
logs tab is open and not paused: the event tabs poll only the Activity feed, since the event tabs never
render a log read's result. The next log read waits at least three times as long as the last one took,
rests at the 60-second cadence in a minimised window, and ramps like the status poll after two
consecutive failures. Opening the Package
logs tab fetches logs immediately rather than waiting for the next poll tick. Each full Activity
answer names its version; the timer's next read sends it back, and an unchanged feed is answered
with a one-line "unchanged" document, so an idle NAS neither re-reads nor re-sends the same events
every few seconds (opening the page, a filter, Resume and any read after a failure always fetch the
whole feed). Refresh intervals are
controlled in Settings. **Manual only** cancels the corresponding background timer while retaining
the explicit Refresh or Activity-page reload action. Full event and retention details are in
[Health, activity, logs, and notifications](operations.md).

## Notifications

Notifications separates **Package alerts** and **Session preferences** into two keyboard-accessible
subtabs. The package alert policy controls direct DSM desktop alerts. It is separate from the
optional open-browser fallback:

- DSM desktop alerts can be enabled, triggered on success and/or failure, delayed until a bounded
  consecutive failure threshold, and rate-limited by a cooldown. They are sent directly to logged-in
  DSM administrators through `synodsmnotify` with fixed, preloaded I18N keys.
- Open-session notifications and the audible cue are local interface preferences. They operate only
  while this application is open and the browser grants permission.

The desktop message never contains a profile name, exit code, path, URL, account name, password,
TOTP material, bearer token, or arbitrary log text. Inspect Activity and bounded package logs for the
specific operation and result. The package does not acquire the `sysnotify` resource or register
Notification Center rules, email, SMS, mobile, or CMS delivery channels.

A desktop alert is not durable. The package also carries an optional DSM system log channel covering
sync, Doctor, authentication, request, and service-lifecycle events. It is off by default, has no
dashboard field, and is configured over SSH with `configure-alerts`; see
[DSM system log](operations.md#dsm-system-log).

## Security

Security uses **Permissions & risk** as its first subtab. It contains dashboard-operation
permissions and profile risk ceilings. **Observability & limits** is second and keeps bounded CSRF,
result-retention, and outstanding-job controls together with every structured log-category level.
Arrow Left/Right, Home, and End move between the tabs. Saving still validates and applies one
complete security policy, regardless of which subtab is visible. See [DSM security](security.md).

## Settings

Settings presents compact native horizontal rows: label and field help first, then the input or
dropdown. On narrow windows the rows stack without changing their label-control order. Settings
changes only non-secret interface preferences:

| Preference | Values |
| --- | --- |
| Theme | Dark, follow system, or light; dark is the default |
| Status refresh | Manual only, or every 3, 5, 10, or 30 seconds |
| Log refresh | Manual only, or every 5, 10, or 30 seconds |
| Open-session notification | Off/on, subject to browser permission |
| Audible cue | Off/on, best effort |

These preferences use the browser's local storage. Package CSRF, DSM cookies, passwords,
TOTP seeds, and remote-log tokens are memory-only and are never included in that storage object.

## Accessibility and narrow windows

The application provides labeled controls, keyboard focus indicators, semantic tables and forms,
polite live regions, accessible internal tablists, and confirmation overlays marked with
`role=dialog` and `aria-modal`. Primary sections and internal subtabs fade out before the next panel
fades in; the reduced-motion preference disables those transitions. A
confirmation moves focus inside the dialog, traps Tab and Shift+Tab, cancels on Escape, and restores
the prior focus when it closes. Navigation collapses for narrow AppWindow widths. The application
does not currently implement a skip link. Verify keyboard
flow, focus behavior, contrast, zoom, and the exact DSM window sizes during
[live acceptance](troubleshooting.md#live-nas-acceptance).

## Queue and completion evidence

Every changing request receives a client request ID and is published into a private package queue.
The API service first returns HTTP `202` with state `queued`. The controller later claims and validates
the job, runs the package manager under a clean package identity, and writes a private response. The
daemon engine does this in lanes beside any running sync, each with a deadline of 3 minutes, 10
minutes or 6 hours; a job past its deadline is answered `consumer_failed`, or, for a save that may
have committed, left outcome-unknown (see
[What may run beside what](operations.md#what-may-run-beside-what)).
Configuration/secret/routine/policy calls and Doctor poll that response before reporting a terminal
result. Plan and Run remain asynchronous. Therefore:

1. Before declaring a POST outcome unknown, the AppWindow makes at most two automatic replays of the
   exact original request body, client request ID and DSM authentication snapshot. An accepted replay
   returns the original job ID. No retry creates a new request identity or changes the payload. A
   replay never repeats a CSRF token the package may already have refused (a 403 whose body could not
   be read) or one that has gone stale; it fetches a fresh one first, or is not sent.
2. A configuration success toast proves a sanitized terminal manager result, but the refreshed
   snapshot remains the authoritative displayed state.
3. Profile saves, profile-connection probes, and autosave calls use explicit overall observation
   limits. Transient result-read failures remain retryable until the applicable limit; the UI then
   reports outcome-unknown with both request and job correlation when available. Other terminal
   observers have no overall deadline and report outcome-unknown after five consecutive observation
   failures, invalid evidence, `expired_or_missing`, or AppWindow shutdown.
4. Outcome-unknown pauses its affected mutation/autosave scope and operations that depend on it;
   independent controls remain available. Connection-test and remote-browser incidents use an
   independent scope, but block another authentication or File Station request until **Reconcile
   connection request** obtains the exact request/job/operation result. The affected profile and
   credential fields remain frozen so that submitted draft cannot drift. Unresolved or mismatched
   evidence remains locked without dispatching a replacement. Closing the AppWindow stops observation,
   not the queued server job.
5. A multi-stage profile save can be partially applied when configuration or an earlier secret stage
   completed before a later failure or outcome-unknown result. The preserved form and unapplied
   secrets remain visible while Activity, Logs, and a fresh snapshot are inspected without
   overwriting the draft. Reopen the AppWindow to clear that profile scope only after reconciling
   configuration and every credential-presence marker.
6. For Plan and Run, “queued” is not success; follow run state, Activity, and logs.
7. Investigate a failed or stale job through the [CLI recovery path](cli-parity.md), not browser
   developer tools containing session material.

### What a queued job reports while it waits

A job that has not finished is never reported as the bare word “pending”. The AppWindow says either
what the operation is doing or why it has not started yet, and those are two different mechanisms.

**What it is doing.** The five operations that can exceed a couple of seconds on an armv7 unit —
sync status, Doctor, Plan/Run, Resync, and the connection probes — publish a bounded progress record
while they are pending. It is rendered as a phase counter, a phase label, and a running count:

> Step 5 of 7: Comparing file contents — 12,480 files so far.

`step` and `total` count the **phase**, never the work inside it. Phase counts are known before the
operation starts, so “step 5 of 7” is always true. The count of files examined within a phase is
genuinely unknown in advance, so it is shown as a running total and **never as a percentage or a
progress bar** — there is no denominator to compute one against, and inventing one would be a
confident lie on a tool that moves people’s files. A determinate phase carries no count and renders
as the phase alone (“Step 2 of 7: Connecting to DSM”).

The phase label is resolved from a catalogue shared with `src/lib.rs`, not supplied by the job. The
job contributes one untrusted datum — the phase id — and it is used only as a lookup key; the unit is
an enumeration (`files`, `entries`, `bytes`, or none) resolved the same way. The AppWindow checks the
resolved label against its own copy of that catalogue before rendering it.

A record that fails validation is reported as **“Progress unavailable”** rather than silently
dropped. Failing closed is correct — an unreviewed record must never reach the screen — but failing
closed and silently is indistinguishable from having no progress at all, which is how a broken
writer survives a release unnoticed.

A record that stops advancing is itself reported. If the published phase has not moved for two
minutes, the AppWindow says so and points at Logs: a progress record that stopped updating usually
means the job is wedged, and the phase it last reported is the most useful thing known about it.
Both timestamps in that comparison come from the NAS, so an unsynchronised NAS clock cannot produce
a false warning; with no package timestamp available, staleness is simply not claimed.

**Why it has not started.** When a job is queued and has published no phase, the AppWindow joins the
pending job against the controller liveness the snapshot already carries and says which of these it
is:

| What the snapshot shows | What the dashboard says |
| --- | --- |
| The controller is stopped | Queued, the controller is stopped since a named time, and the request runs when the package is started in Package Center |
| A live PID holds the controller’s PID file but is not the controller | Queued, nothing is servicing the queue; stop the package in Package Center, then run it again |
| The controller is running a job | Queued behind that operation, named with its scope and start time when the run state carries them |
| The controller is running, idle, and reporting normally | Queued, and it starts as soon as the work ahead of it finishes |
| The controller is running, idle, and has not reported for three minutes | Queued, the controller may be wedged, review Logs |
| No snapshot, or no controller block in it | Queued, and the dashboard says plainly that it cannot establish what the job is waiting on |

Liveness is read from the live PID check rather than from the controller’s own last self-report: a
controller killed outright leaves `state=running` behind in its state file. Staleness is read only
while nothing is active, because a controller executing a long job publishes its active PID and then
blocks for as long as that job takes — reading staleness there would have every slow sync report its
own controller as dead.

Progress and the wait explanation are rendered in polite live regions (`role="status"`,
`aria-live="polite"`), separate from the assertive reconciliation barrier, so a counter that changes
every couple of seconds never interrupts a screen reader.

### Named terminal failures

A queued job that ends without its operation having run reports the stage that dropped it, the exit
code where one exists, and a next step. These replace an `unresolved` verdict that carried no reason
and was indistinguishable from “this request ID was never accepted”. See
[Troubleshooting](troubleshooting.md#a-queued-action-remains-pending-or-becomes-outcome-unknown) for
the codes and what each one means.
