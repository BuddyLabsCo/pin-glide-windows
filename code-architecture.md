# Code Architecture

This document defines where Windows Receiver code belongs. Product behavior
follows the [functional decision][functional], [message ordering decision][time],
and [UI decision][ui].

## 1. Runtime shape

One Cargo workspace and one app process per Windows user. The process starts
one `receiver-core` before entering the Slint loop. Core owns its private
runtime. The host supplies a `Storage` directory and protection functions,
the configured Service origin, a wake callback and platform session state.
It submits user commands and reports power and network changes through
`ConnectivitySource`. The Windows host drains typed events with `next_event`
on the Slint thread. Closing a window, activating the tray
instance or retrying the UI loop reuses the running Core and its operations.
Exit stops commands, clears queued events, cancels work and joins the workers
before releasing the runtime. The host waits for accepted cleanup intents.
The Windows host calls `start_receiver` before Slint initialization.
Core starts registered reception or returns the pending enrollment operation
and its typed progress. The host can attach a pairing view later. Core checks pending enrollment and committed registration for both
visible and tray startup. A pending operation takes precedence over committed
registration. Repeated startup attaches to live enrollment even before the
pending record exists.
With no pending operation, Core starts registered reception with the usable
saved credential. It reports missing, rejected or revoked credentials so
Windows can offer explicit recovery or replacement. A visible launch with
empty storage opens Welcome.
Unreadable storage, or an enrollment that disappears before resume can load it,
produces a retryable result without starting a Service session or changing
either registration record. The same rule applies when the pre-redemption
check rereads either record. Retry checks storage again and resumes the saved
operation when available. If enrollment already promoted, retry starts
registered reception. A late resume without a pending record leaves running
reception attached. First use, QR refresh after a terminal pairing result,
replacement and recovery are explicit actions.
During a backend outage the native tray loop updates readiness, discards
undisplayable originals and keeps the connection alive. A retry attaches
the pending view to the existing operation.

## 2. Repository layout

```text
crates/
├── receiver-core/src/
│   ├── lib.rs          # Public core interface
│   ├── process.rs      # Runtime, commands, snapshots, events and shutdown
│   ├── storage.rs      # Per-user storage capabilities and atomic JSON writes
│   ├── registration/   # Registration, Sender names, staged enrollment and cleanup
│   ├── service/        # Shared HTTP and WSS client, Pairing sessions and Delivery worker
│   ├── pairing/        # Pairing state, QR payload and key confirmation
│   └── delivery/       # Decryption, message validation and latest OTP
└── windows-app/
    ├── build.rs        # Compile the Slint UI
    ├── src/
    │   ├── main.rs     # Wire modules and start the app
    │   ├── service/    # Pairing view adapter and connectivity notifications
    │   ├── ui/         # View state, user actions and popup lifetime
    │   ├── platform/   # Clipboard, shortcut, tray, windows and startup
    │   └── storage/    # Windows preferences, Local AppData and DPAPI
    └── ui/             # Slint views and assets
generated/
├── http-client/        # OpenAPI client
└── wss-models/         # AsyncAPI payload models
scripts/
├── contracts/          # Contract pins and generation
└── quality/            # Local and CI checks
packaging/windows/      # Installer and signing configuration
.github/workflows/     # Invoke repository scripts
docs/prototypes/        # Approved UI references
```

Create module directories as their code lands. Use `snake_case` Rust filenames
and name modules by responsibility. Keep handwritten Rust and Slint files
within 500 lines.

## 3. Module rules

- `windows-app` depends on `receiver-core`. Core can use the portable Service
  libraries and the two generated clients internally. Its public boundary
  uses portable Rust types. Cargo metadata checks the allowed dependencies
  and generated crate paths, including renamed and target-specific edges.
  See the [Core decision][core] and [host decision][host].
- Core `service/` shares one origin, TLS policy and WebSocket upgrade
  path across Pairing and Delivery. Core binds each session to its mode,
  Receiver, ID and expiry. Limit the countdown to five minutes and the
  earlier of the session and B deadlines. Only the current attempt can
  publish progress. A returning window reads the current progress and
  requests the QR separately. Explicit refresh replaces the attempt.
  The Core pairing operation selects the authorized flow, verifies the
  claimed Sender and stages the protected provisional key before reporting
  confirmation. It retains progress independently of the view and serves the
  QR on demand. Cancellation and supersession are scoped to the attempt.
  Core schedules the worker and joins it on shutdown.
  Both crates use the local peer in `crates/receiver-core/tests/support/`.
- Core `pairing/` owns provisional and active keys and the transitions from
  `credential_ready` to `credential_issued`. The first delivery WSS upgrade
  completes enrollment. The service adapter uses R for add-Sender creation and
  delivery, and B for pairing WSS, completion, cancellation, and first-R
  redemption. Persist the operation ID and attempt before redemption, and R
  before first use. Resume a persisted R with a bounded delivery handshake
  independent of the redemption deadline. Retry timeouts and rate limits with
  the saved R and Delivery backoff. A terminal pairing state determines
  the outcome when followed by Close `1008`.
  In `add_sender`, save the new key provisionally before confirmation and
  promote it on `completed` with both confirmations on the existing
  Receiver. Core owns promotion, rollback, session cancellation and the
  pending-add guard, which also rolls back a staged key if the confirmation
  future is dropped. Retire a failed attempt's provisional key and held
  traffic before publishing its terminal result, including supersession.
  If rollback cannot write the registration, record a session-scoped cleanup
  intent and retry independently of the remote cancellation response.
  Shutdown reports cancellation and leaves journaled rollback for restart.
  Keep the delivery worker, Inbox and connection running throughout. Windows
  starts the operation, displays its QR and outcome, and edits the committed
  Sender name. Admit Add Sender once recovery reconciliation has cleared the
  pending state.
  In `recover_receiver`, the Service binds the Sender's fresh approval to the
  existing Receiver and session. The Receiver reports the active Pairing IDs
  whose local keys it can read. Both reports are required before redeeming with
  B. Recovery stages no Pairing. Save the replacement R before its first
  Delivery upgrade. The post-upgrade Pairings refresh intersects the Service
  snapshot with the local associations before exposing them or accepting SMS
  from them. The same order applies after a restart.
- The Core delivery transport owns raw Service frames. It validates v2 events,
  captures arrival time and order, classifies pending add-Sender traffic, routes
  controls and attempts each Receipt before decryption. Core checks both the
  Pairing and Sender IDs before removing a known association, and checks the
  authenticated Receiver ID before accepting revocation. Registered startup
  schedules the reception task on Core. Enrollment promotes the registration
  after the first authenticated upgrade and starts that same reception task
  on the authenticated socket. Reception outlives the pairing view and
  naming. Windows receives typed status and registration notifications. The
  Core worker authenticates and resolves the Sender, then submits the targeted original
  event to Core's event receiver for the host to display.
  The worker handles the first authenticated connection after enrollment and
  subsequent reconnects. Registered startup uses the stored credential.
  Windows forwards power and connectivity notifications to Core independently
  of session lock. Core owns retry timers and occupied-slot backoff. A failed resume probe
  triggers an immediate replacement attempt. Keep control frames responsive
  during Receipt writes and authentication. Reserve space in the ordered
  authentication queue before writing a Receipt. Core owns that queue, starts
  and joins the authentication task, and manages its cancellation. Keep the
  queue across socket replacements. A denied reconnect stops new arrivals and drains
  accepted work. Shutdown or verified revocation cancels the backlog. Hold deliveries for the in-flight add-Sender
  association with a separate capacity. Discard deliveries held for failed
  attempts. Leave excess deliveries for that association unacknowledged
  and continue authenticating deliveries from active Pairings. Drain
  released deliveries before authenticating later arrivals for the same Pairing.
  Core publishes Ready only while connected with at least one usable active
  Pairing belonging to the authenticated Receiver and a usable Sender identity
  index. The authentication worker retries failed index initialization and
  refreshes readiness after upgrades, successful resume probes, registration
  changes and successful authentication following an unavailable key check,
  without delaying socket control frames. Cancellation and connectivity use
  portable Core operations.
  HTTP 401 or 403 on Delivery upgrade or add-Sender creation, and Delivery
  Close 1008, reject the R that authorized the request. Accept the rejection
  when the status or close frame arrives, before reading an HTTP error body
  or writing a close reply. Journal it against the protected credential,
  preserve registration and Pairings, and
  require explicit replacement. An already admitted Delivery connection can
  still drain originals. Rejecting its credential cancels model work that
  depends on that credential. A temporary registration read failure affects
  readiness and can recover on that connection. A verified `device_revoked`
  for the authenticated Receiver applies permanent revocation.
  Core `delivery/` authenticates ordinary and Test messages using the same
  Pairing key. A `verification_message` requires string `smsText`. Ignore any
  Sender-supplied `otp`. Each arrival has a process-wide sequence number, an
  arrival time and the unlocked session epoch, if any. Preserve a usable UTC
  `receivedAt` or fall back to arrival time. A targeted original event carries
  this metadata, the text and the local Sender name. Core captures committed
  model settings when accepting a Delivery frame and screens the authenticated
  original once when AI is on and configured. A maximal run of 4–8 ASCII
  alphanumerics with a digit makes the message eligible. Eligible originals
  carry targeted progress and finish
  once. Credential acquisition and inference each have a three-second limit.
  Built-in acquisition sends an empty Service request with the current R.
  The Delivery worker keeps the validated endpoint, model, actual expiry and
  host-protected temporary key together in memory. Reuse requires more than
  30 seconds remaining. Check Receiver and originating Pairing authority and
  the cache revision before publishing credentials or accepting results.
  Disabling AI, losing authority and stopping Core cancel outstanding work.
  Disabling AI invalidates queued and buffered loading events. The delivery
  worker joins its extraction tasks before returning. Core stops and joins
  reception from startup or enrollment, including authentication and
  reconciliation, before flushing accepted cleanup intents on exit.
  Dismissal, expiry and eviction cancel their own work. Session lock closes
  the view and allows extraction to finish. Only an independent nonempty
  result can update the latest OTP, ordered by source time and arrival sequence.
- Slint renders state and emits actions. Rust owns popup copy and shortcut
  copy decisions. Send worker results through the Slint event loop. Keep
  clipboard writes and system events in `platform/`.
  Settings identifies the active Windows work areas through one ordered
  display list. Number the primary display first, followed by extended areas
  from left to right and top to bottom. Each incoming SMS resolves the saved
  number against that list and falls back to the primary. Visible popups
  retain their display unless it disappears, then reflow onto the primary.
  Stack popups within each work area with a global limit of five.
  Apply the confirmed Windows session state before starting reception. Keep the
  tray's retry timer active while the session state is unknown. Publish
  later session transitions under the same Core lock used to classify arrivals.
  A Windows lock clears visible SMS popups and invalidates pending display
  callbacks. Core tracks locked arrivals through Receipts, authentication and
  extraction. An advancing OTP from the current locked interval can replace its
  one in-memory unlock candidate. Unlock restores the shortcut immediately and
  releases that candidate after the interval's outstanding work settles under
  the original stage deadlines. Show it fully rendered using the unlock epoch
  and start its display duration on appearance. New arrivals use independent
  popups during the wait. Pairing removal discards that Pairing's queued
  originals. Receiver revocation discards all of its originals. Core rejects late
  submissions from either source. A locked arrival still receives a Receipt and authentication.
  Ordinary snapshots exclude message content, OTPs, keys and credentials.

## 4. Persistent state

- Store settings and Receiver registration in separate versioned files.
  Windows supplies the Local AppData directory and current-user DPAPI
  operations at startup. Core supplies the shared staging, flush and atomic
  replacement helpers. Windows owns preference edits and rollback.
  Commit key references and protected blobs together.
- Core serializes registration, pending enrollment and cleanup journal writes
  through one writer. Main reads a registration snapshot with status, Pairing
  IDs, local names and repair flags. Rename by Pairing ID and display the
  committed name only after replacement succeeds.
  Deleting a Pairing whose key is unreadable also invalidates its popup
  sources and clears its latest code after the deletion commits.
  Stage and flush the new file before replacing the current
  one. Keep the previous committed data on failure. Read supported older
  formats and leave unreadable or newer unsupported files intact.
- Store interface language and launch-at-login preferences in
  `Pin Glide/settings.json`. Version 1 defaults to following the Windows UI
  language and enabling launch at login. Version 2 adds the popup duration
  in positive whole seconds, defaulting to 30. Preserve the full integer in
  settings. Each new SMS popup takes the saved duration at creation. Schedule
  long durations in bounded timer intervals. A duration beyond `u64` seconds
  has no reachable timeout during the run. Use the per-user Windows Run
  entry for `--startup` and show its effective state in Settings. Respect Windows
  Startup Apps overrides. Stage and flush the settings file before changing
  the Run entry. Restore the previous entry if replacement fails and show
  rollback failures in Settings.
  Version 3 adds the optional global copy shortcut. The tray window owns its
  Windows registration. Keep the previous registration until the candidate
  registers and the settings file commits.
  Store the optional popup display number in version 3 and default to 1
  when absent. Keep an unavailable number saved so a later arrival can use
  it when the layout contains that number again.
- Store Receiver-wide AI permission and model-source selection in version 1
  of `Pin Glide/core-settings.json`. Default to off and Built-in. Core loads
  the file at startup and serializes atomic replacements with shutdown.
  Publish the new committed setting only after replacement succeeds. Preserve
  saved Custom metadata and protected key bytes when changing either setting.
  Signal cancellation when disabling AI, before attempting the write. Keep
  protected key bytes out of Settings snapshots. Source selection performs
  only local I/O.
  Custom edits commit the complete valid configuration through the same
  writer. Accept HTTPS and HTTP loopback origins, a nonblank model and key,
  and optional Reasoning Effort. Reuse protected key bytes only for the saved
  scheme, host and effective port. The explicit Show action reads the saved
  key for the current origin; Windows masks the field on save and discards
  incomplete drafts on departure, source changes or disabling AI.
- Store Receiver registration in `Pin Glide/registration.json` under Local
  AppData. Version 2 adds `provisional_pairing` with the session, Receiver,
  Sender and Pairing IDs and the protected key blob. Preserve the active
  Receiver credential and Pairings when staging a provisional key. Version 3
  adds the in-flight enrollment with its Service origin, expiry and operation
  ID. Protect B until redemption finishes and protect R before opening
  delivery. Promote R and the provisional Pairing together after the
  authenticated delivery upgrade. Version 4 adds the local Sender name to
  each active Pairing. Commit the first available default name on promotion
  so reception and crash recovery do not depend on the naming window. Read
  versions 1 through 4 and migrate them on the next successful write.
  Version 5 records whether the saved Receiver credential was rejected.
  A replacement clears that flag when it promotes its own credential.
  Version 6 records recovery in the enrollment and marks promoted recovery
  credentials that still need post-upgrade reconciliation. Clear that marker
  in the same write that removes Pairings absent from the snapshot.
- Stage new-Receiver enrollment in `registration.pending.json`. A successful
  authenticated delivery upgrade promotes that record atomically. An explicit
  replacement can recover malformed registration data, including when startup
  resumes the confirmed replacement. Temporary read failures and unsupported
  versions leave the saved enrollment available for retry. After a successful
  redemption, keep the protected credential in the running operation and
  retry storage access before opening Delivery. A failed replacement
  leaves the previous registration, including any provisional Pairing, intact.
  Continue reading older in-file enrollment records on startup.
  Try to persist a terminal rejection beside the enrollment file before cleaning
  up the known attempt. Reject readable staged work even when the committed
  file is unreadable. A recorded rejection or successful cleanup prevents a
  retry. The sidecar retains one operation ID per enrollment file. Preserve
  unreadable sidecars and retire rejected in-file enrollment on the next
  registration edit.
- Scope key loss and Pairing removal to the affected Pairing. Check the Pairing
  and Sender identities before applying a removal. Apply authoritative cleanup
  immediately, persist the intent in `registration.cleanup.json`, and retry
  registration replacement off the connection. On normal shutdown, stop
  delivery and flush accepted intents to the journal before exit. After Receiver
  revocation, the registration retains only a revocation marker. Keep settings.
  With R unavailable and an existing Receiver ID, start recovery through an
  authorized Sender. Offer explicit new registration when there is no usable
  Receiver ID, an authorized Sender is unavailable, or the Service reports
  that the Receiver cannot be recovered. Installation upgrades preserve data. Uninstall removes app-owned data and registrations.
- Keep SMS bodies in their popups and the latest OTP in memory. Keep both
  out of persistent storage and logs. Leave the OS clipboard alone on cleanup.
- Core writes UTC timestamps and fixed diagnostic categories to
  `Pin Glide/diagnostics.log` under Local AppData. Reset before an append would
  exceed 16 KiB and retain the triggering record. Failed writes do not interrupt reception.

## 5. Generated code

| Output | Generation input |
| --- | --- |
| `generated/http-client/` | `openapi.yaml`, OpenAPI Generator `7.27.0`, async `reqwest` with `native-tls` |
| `generated/wss-models/` | `asyncapi.yaml`, AsyncAPI Parser `3.6.6`, named payloads passed to Modelina `5.10.1` |

Use both [Service `v1.0.4` assets][service] from commit
`a6a2426ffca2fcd00aea67595373195da9e5946c`. The tag, commit, asset hashes,
and generator versions live in `scripts/contracts/service.lock.json`.
With Node, Java, and authenticated GitHub CLI available, run
`npm ci --prefix scripts/contracts --ignore-scripts` and
`node scripts/contracts/generate.mjs --check` to verify the checked-in
crates against a clean regeneration. Use `--write` to update the crates and
commit them with the workspace lockfile. CI runs the same drift check.

The Service adapter uses `/v2` routes and negotiates `pin-glide.v2` for both
Pairing and Receiver events. Check application frame type and version 2 in
both directions. The QR and encryption profiles remain at version 1.
Preserve optional wire fields. The Service adapter
creates `new_receiver` sessions using the installation's HTTPS origin and
native certificate and hostname verification. The explicit compile-time Cargo
feature `development-transport` additionally permits HTTP origins and WS
upgrades for development only. HTTPS origins continue to use HTTPS/WSS and
native verification in both modes. Redirects are disabled in both modes.
Unsigned packaging does not enable development transport by itself.

## 6. Tests

Place Rust unit tests next to their modules. Put integration tests and
synthetic fixtures in the owning crate's `tests/` directory. Exercise pairing,
interrupted redemption, restart and recovery through Core operations with a
loopback HTTPS/WSS peer, temporary storage and a substitute protector. Keep
Slint and DPAPI integration tests in Windows. Cover Receipt ordering,
original-only messages and storage upgrades at their interfaces. Keep quality
gate script tests in `scripts/quality/*.test.mjs`.
Keep the Windows installer lifecycle test with its NSIS source in
`packaging/windows/`. See [Windows Receiver distribution](packaging/windows/README.md)
for its invocation and the packaged Receiver's interactive first-use test.

## 7. Local development and CI

| Command | Checks |
| --- | --- |
| `node scripts/quality/install-tools.mjs [slint-lsp\|cargo-deny]` | Download all pinned tools or the named tool. Add the printed paths to local `PATH`. |
| `node scripts/quality/check.mjs` | Rust and Slint formatting, 500-line limit, crate dependencies, and Clippy with warnings denied |
| `node --test scripts/quality/*.test.mjs` | Quality and changed-path classification tests |
| `node scripts/quality/check.mjs source` | Rust and Slint formatting and handwritten file size |
| `node scripts/quality/check.mjs dependencies` | Workspace dependency direction |
| `node scripts/quality/check.mjs lint` | Windows x64 MSVC Clippy with warnings denied |
| `node scripts/quality/check.mjs core` | Standalone Core compilation and Clippy |
| `cargo test --locked -p receiver-core --features test-support` | Core tests, including staged Add Sender races, temporary storage, and substitute protection |
| `node scripts/quality/check.mjs build` | Windows x64 MSVC Debug link |
| `node scripts/quality/check.mjs release` | Windows x64 MSVC Release link |
| `node scripts/quality/check.mjs advisories` | RustSec advisories |
| `node scripts/quality/check.mjs service` | Windows library, pairing confirmation and automated lifecycle tests with default features, plus Core Service tests with `development-transport` (including local HTTPS certificate and hostname verification) |
| `cargo run --locked -p windows-app` | Open Welcome on Windows or reactivate the tray instance |
| `cargo run --locked -p windows-app -- --startup` | Start in the tray without opening Welcome |
| `cargo test --locked -p windows-app --test lifecycle startup_stays_hidden_and_explicit_launch_reopens_the_same_process -- --ignored --exact` | Check single-instance activation, window size, and hide-to-tray on an interactive Windows desktop using isolated settings |
| `cargo test --locked -p windows-app --test settings_desktop -- --ignored --test-threads=1` | Check Settings navigation, language selection, startup rollback and reduced motion on an unlocked Windows desktop |
| `cargo test --locked -p windows-app --test pairing_desktop -- --ignored` | Check key-check motion, QR removal and terminal states on an interactive Windows desktop |
| `cargo test --locked -p windows-app --lib closes_reopens_and_refreshes_the_pairing_view -- --ignored` | Check QR continuity, countdown, expiry and explicit refresh on an interactive Windows desktop |
| `cargo test --locked -p windows-app --test sms_desktop -- --ignored` | Check SMS popup rendering, scrolling and dismissal on an unlocked Windows desktop. Writes a synthetic OTP to the clipboard. |
| `cargo test --locked -p windows-app --lib sms_stack_matches_the_reference_timeline -- --ignored` | Check SMS stack motion, overflow, and work-area and DPI changes in an isolated process on an unlocked Windows desktop. |

The source gates cover handwritten files in `receiver-core` and `windows-app`.
Generated code is checked through regeneration and compilation when added.
`rustfmt.toml`, `clippy.toml`, and `Cargo.toml` define the Rust rules.
The Slint build treats compiler warnings as errors in CI.

### CI execution boundaries

| Event or changed paths | Format | Portable core | Windows | Service contracts |
| --- | --- | --- | --- | --- |
| Documentation or unrelated files (including packaging Markdown) | Yes | Yes | Skip | Skip |
| `scripts/release/`, auto-release workflow | + release tests | Yes | Skip | Skip |
| Receiver crates and Slint sources, generated crates, Clippy/Rustfmt config | Yes | Yes | Debug lint, link, tests | Generated crates only |
| `docs/prototypes/ui-tool/data/messages.js` (compile-time SMS test fixture) | Yes | Yes | Debug lint, link, tests | Skip |
| Packaging, `windows-app/build.rs`, UI assets, development/production packaging workflows | Yes | Yes | + installer, policy and publication tests | Skip |
| `packaging/windows/production-publication.mjs` | + release tests | Yes | + installer, policy and publication tests | Skip |
| Cargo manifests, lockfile, toolchain, `.cargo/` config | + advisories | Yes | + installer, policy and publication tests | Lockfile or generated manifests only |
| `.github/workflows/ci.yml` | + release tests and advisories | Yes | + installer, policy and publication tests | Yes |
| Quality scripts or shared local actions | + release tests and advisories | Yes | + installer, policy and publication tests | Skip |
| `deny.toml` | + advisories | Yes | Skip | Skip |
| Contract scripts | Yes | Yes | Skip | Yes |
| Push to main | + release tests and advisories | Yes | Full baseline; installer when applicable | Same classification as PRs |
| Weekly advisory schedule | Advisories only | Skip | Skip | Skip |

Format runs the source and dependency gates, quality script tests, and
Windows version check on every PR and main push. It compares the PR's base
with the checked-out merge commit, or the previous main revision with the
new revision. The NUL-delimited Git diff disables rename detection so both
paths participate in classification, including removed files. An unavailable
comparison opts into all checks. The SMS prototype message fixture is an
explicit exception to the documentation-only rule because Receiver tests
include its contents at compile time. Packaging Markdown has no build
consumers. The production publication helper supplies `releaseIdentity`
to the release-proposal tests, so its changes select both test groups.
The four required job names are `Format`, `Portable core`, `Windows` and
`Service contracts`. Portable core compiles and lints Core on Ubuntu.
Service contracts runs directly in `ci.yml` on Ubuntu and uses the same
complete Git comparison on `scripts/contracts/**`, `generated/**`,
`Cargo.lock` and `.github/workflows/ci.yml`. Its job condition skips
unrelated changes, cancellation and the weekly advisory schedule. A selected
regeneration still runs after an unrelated later Format failure. Before
merging, check the reported names and conclusions for both selected and
skipped paths and verify that regeneration failure blocks merging.

Windows runs Core tests, Clippy, Debug linking, default and development-transport tests
on one runner and in a single Cargo target directory. Main also links
Release unless the packaging checks already link the production-mode
Receiver. Packaging uses a synthetic HTTPS origin, unsigned
`packaging/windows/build.ps1` (including actual PE checks), and the isolated
`installer.test.ps1`. It discards the installer without publishing it.
Production signing and publication workflows are unchanged.

CI uses Rust Cache for Cargo downloads and compiled dependencies. The
cache distinguishes OS, Rust toolchain, manifests/lockfile, configuration
and compiler environment. Windows separates the Debug/default +
development-transport and optional normal Release cache from the packaging
cache (static CRT Release, including the rejected development-origin test).
Workspace crates are rebuilt; Cargo fingerprints distinguish profiles,
features, and flags within a cache. A miss builds normally. The installer
is removed before the cache save; the production pipelines use no CI cache.

For timing comparisons, record the Format, Portable core, Windows and
contracts durations plus the cache restore and post-job save step durations,
cache hit/miss and size, and Windows lint/build/test/packaging step durations
on equivalent cold and warm Actions runs. The baseline from PR #53 was
Format and lint 4m52s (3m32s dependency direction/Clippy),
Windows MSVC build 11m18s (7m49s check/Release link,
2m42s Service tests), Portable core 36s, and Service contracts 16s.
Hosted run/skip decisions, packaging verification and cold/warm measurements
are pending acceptance checks deferred to the formal PR CI stage by the
operator. Local build times are not comparable with the GitHub-hosted baseline.

Local Windows verification for this change (November 25, 2026): Clippy
38s, Debug link 2m35s, unsigned Release installer 12m53s, isolated installer
lifecycle 2m09s. With the same local target directory already populated,
Clippy took 3s, Debug link 8s, and Windows/default plus development transport
tests 20s. These measurements demonstrate local output reuse only; they
exclude GitHub cache transfer and cleanup overhead.

Set `PINGLIDE_SERVICE_URL` to the installation's HTTPS origin before building
to enable live pairing. Use the same origin in the Sender build.

[functional]: https://github.com/BuddyLabsCo/pin-glide-windows/issues/2#issuecomment-6875824783
[time]: https://github.com/BuddyLabsCo/pin-glide-windows/issues/2#issuecomment-6879752448
[ui]: https://github.com/BuddyLabsCo/pin-glide-windows/issues/3#issuecomment-7076999601
[service]: https://github.com/BuddyLabsCo/pin-glide-service/releases/tag/v1.0.4
[core]: https://github.com/BuddyLabsCo/pin-glide-windows/issues/57#issuecomment-7934078026
[host]: https://github.com/BuddyLabsCo/pin-glide-windows/issues/59#issuecomment-7937429348
