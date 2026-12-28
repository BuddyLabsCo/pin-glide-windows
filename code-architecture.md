# Code architecture

This document defines the Windows Receiver workspace layout, host boundaries,
persistent state, Core release consumption, and quality gates. Product behavior
follows the [functional decision][functional], [message ordering decision][time],
and [UI decision][ui]. Core domain definitions (`Receiver`, `Sender`, `Pairing`,
`Service`, `Delivery`, `Original`, `Receipt`, `Latest OTP`, `Enrollment`, and
`Core Source Bundle`) live in [`BuddyLabsCo/pin-glide-receiver-core`'s
`GLOSSARY.md`][core-glossary] and are not duplicated here.

## 1. Runtime shape

Pin Glide runs as one single-member Cargo workspace and one app process per
Windows user. Before entering the Slint event loop, `windows-app` starts one
`receiver-core` instance using `Storage::from_fns` (supplying Local AppData and
current-user DPAPI protection), the configured Service origin, a wake callback,
an `Arc<dyn SessionStateProvider>`, and platform connectivity via
`ConnectivitySource`.

The Windows host calls `start_receiver` before Slint initialization and drains
typed Core events with `next_event` on the Slint thread. Closing a window,
activating the tray instance, or retrying the UI loop reuses the running Core
and its operations. During a Slint backend outage, the native tray loop updates
readiness, discards undisplayable originals, and keeps reception alive until a
retry attaches the UI. Exit stops commands, clears queued events, cancels work,
joins Core workers, and waits for accepted cleanup intents before releasing the
runtime.

## 2. Repository layout

```text
.cargo/config.toml      # Cargo env defaults (AWS_LC_SYS_PREBUILT_NASM = "1")
core.lock.json          # Pinned BuddyLabsCo/pin-glide-receiver-core release and hashes
.core/                  # Gitignored hydrated Core Source Bundle (crates/ and generated/)
crates/
└── windows-app/
    ├── build.rs        # Compile the Slint UI and embed bilingual PE resources
    ├── src/
    │   ├── main.rs     # Wire modules and start the app
    │   ├── service/    # Pairing view adapter and connectivity notifications
    │   ├── ui/         # View state, user actions, and popup lifetime
    │   ├── platform/   # Clipboard, shortcut, tray, windows, session state, and startup
    │   └── storage/    # Windows preferences, Local AppData, and DPAPI
    └── ui/             # Slint views and assets
scripts/
├── core/               # Zero-dependency Node 24 Core Source Bundle sync CLI and tests
├── quality/            # Cross-platform tool lockfile, quality gates, and CI gate evaluator
└── release/            # Release proposal automation and tests
packaging/windows/      # NSIS installer, PE resource/import checks, policy, and publication
.github/workflows/      # CI, auto-release proposal, development packaging, and production release
docs/prototypes/        # Approved UI references
```

Use `snake_case` Rust filenames and name modules by responsibility. Keep
handwritten Rust and Slint files in `crates/windows-app/` within 500 physical
lines.

## 3. Module rules

- `Cargo.toml` defines a single-member workspace containing only
  `crates/windows-app`, with `exclude = [".core"]`. `windows-app` depends on
  `receiver-core` by path at `.core/crates/receiver-core` and forwards
  `test-support` and `development-transport` features to it. See the
  [Core decision][core] and [host decision][host].
- `scripts/quality/check.mjs dependencies` runs `cargo metadata --locked
  --format-version 1` and enforces five graph invariants:
  - Only `windows-app` is a workspace member.
  - `windows-app` has no direct dependencies on `pin-glide-http`,
    `pin-glide-wss`, `receiver-core-ffi`, or `native-tls`.
  - `receiver-core` resolves exclusively from `.core/crates/receiver-core`.
  - The resolved dependency graph contains zero `native-tls` packages.
  - Shared cryptography and TLS crates (`aes-gcm`, `hpke`, and `rustls`) each
    resolve to a single version.
- Pure Core protocol, enrollment, recovery, delivery, receipt, and extraction
  mechanics belong to `BuddyLabsCo/pin-glide-receiver-core` (see its
  [`GLOSSARY.md`][core-glossary]). `windows-app` interacts with Core strictly
  through Core's portable Rust boundary and renders Core snapshots, progress,
  and targeted original/extraction events.
- Windows tests reuse Core's loopback `rustls` PEM support fixtures from
  `.core/crates/receiver-core/tests/support/` and
  `.core/crates/receiver-core/tests/fixtures/service/`.
- Slint renders state and emits actions; Rust owns popup copy and shortcut copy
  decisions, routing worker results through the Slint event loop. Keep
  clipboard writes, global shortcut registration, tray notifications, display
  enumeration, startup registry access, and Windows session events in
  `crates/windows-app/src/platform/`.
- Settings identifies active Windows work areas through one ordered display
  list: primary display first, followed by extended areas from left to right
  and top to bottom. Each incoming SMS resolves the saved display number
  against that list and falls back to primary. Visible popups retain their
  display unless it disappears, then reflow onto primary. Popups stack within
  each work area with a global limit of five.
- Apply the confirmed Windows session state before starting reception and keep
  the tray retry timer active while session state is unknown. Publish session
  lock and unlock transitions through `SessionStateProvider` and Core's
  synchronized state path. Locking Windows clears visible SMS popups and
  invalidates pending display callbacks; unlocking restores the copy shortcut
  and displays any settled locked-interval unlock candidate once ready.
  Ordinary snapshots exclude message content, OTPs, keys, and credentials.

## 4. Persistent state

Store Windows preferences and Core-managed Receiver records in separate
versioned JSON files under `%LOCALAPPDATA%\Pin Glide\`. Windows supplies the
directory and current-user DPAPI `protect` / `unprotect` functions to Core at
startup, and reuses Core's staging, flush, and atomic replacement helpers for
preference edits. Keep SMS bodies in their popups and the latest OTP in memory;
keep both out of persistent storage and logs, and leave the OS clipboard
untouched on cleanup.

- **`Pin Glide/settings.json` (Windows-owned)**: Version 1 stores interface
  language (default: follow Windows UI language) and launch-at-login (default:
  enabled). Version 2 adds popup duration in positive whole seconds (default:
  30), preserving the full integer and scheduling long durations in bounded
  timer intervals. Version 3 adds the optional global copy shortcut and
  optional popup display number (default: 1; unavailable numbers remain saved).
  Windows stages and flushes `settings.json` before updating the per-user Run
  entry for `--startup`, respects Windows Startup Apps overrides, and rolls
  back on replacement failure.
- **`Pin Glide/core-settings.json` (Core-managed)**: Version 1 stores
  Receiver-wide AI extraction permission (default: off), model source (default:
  Built-in), and Custom endpoint metadata with DPAPI-protected API key bytes.
  Protected key bytes stay out of Settings snapshots; Windows masks the key
  field on save and discards incomplete drafts on departure, source changes, or
  disabling AI.
- **`Pin Glide/registration.json`, `registration.pending.json`, and
  `registration.cleanup.json` (Core-managed)**: Core serializes registration
  (versions 1 through 6, migrated on next successful write), staged enrollment,
  and cleanup journal writes through one writer, protecting Receiver
  credentials and Pairing keys with Windows DPAPI. Main reads typed snapshots
  with status, Pairing IDs, local names, and repair flags.
- **`Pin Glide/diagnostics.log` (Core-managed)**: Fixed diagnostic categories
  with UTC timestamps, reset before exceeding 16 KiB while retaining the
  triggering record. Failed writes never interrupt reception.
- **Upgrade and uninstall**: In-place NSIS upgrades preserve all files under
  `%LOCALAPPDATA%\Pin Glide\` across upgrade and rollback, keeping pre-migration
  DPAPI-protected records and surviving Pairings compatible without re-pairing.
  Uninstall removes app-owned data and Windows registrations.

## 5. Core Source Bundle and Service contracts

`core.lock.json` pins the exact `BuddyLabsCo/pin-glide-receiver-core` Immutable
Release (`v0.1.0`, commit `a7775d70dd760573878a52121b473229ca6528bd`, Rust
toolchain `1.99.1`), its `BuddyLabsCo/pin-glide-service` contract pin
(`v1.0.4`, commit `a6a2426ffca2fcd00aea67595373195da9e5946c`), its
`release-manifest.json` SHA-256, and the **Core Source Bundle** tarball
filename, SHA-256, and exact byte size. The generated Service crates
(`pin-glide-http` and `pin-glide-wss`) are generated and drift-checked in
`BuddyLabsCo/pin-glide-receiver-core` and shipped inside the Core Source Bundle
rather than checked into `pin-glide-windows`.

Hydrate `.core/` with the zero-dependency Node 24 CLI `scripts/core/sync.mjs`
before running Cargo or Windows packaging commands:

| Command | Behavior |
| --- | --- |
| `node scripts/core/sync.mjs` | Hydrate `.core/` from the verified local tarball cache or public GitHub Release (`GH_TOKEN` attached when present), skipping work idempotently when `.sync-state.json` matches `core.lock.json` |
| `node scripts/core/sync.mjs --no-cache` | Clean-room download bypassing local cache reads and writes |
| `node scripts/core/sync.mjs --verify-attestation --no-cache` | Verify GitHub Immutable Release Sigstore attestations (`gh release verify` and `gh release verify-asset`), `release-manifest.json`, and `SHA256SUMS.txt` before hydrating |
| `node scripts/core/sync.mjs --update <vX.Y.Z>` | Verify a target Immutable Release, enforce the `rust-toolchain.toml` floor, re-hydrate `.core/`, and atomically update `core.lock.json` |
| `node scripts/core/sync.mjs --local <path>` | Mount a local `pin-glide-receiver-core` checkout at `.core` via Windows NTFS junction or POSIX symlink with zero writes inside `<path>`; rejected by `--check` |
| `node scripts/core/sync.mjs --check` | Offline verification of `.core/`, `.sync-state.json`, hydrated metadata, and `rust-toolchain.toml`; enforced by `scripts/quality/check.mjs` and `packaging/windows/build.ps1` |

Core uses single-stack `rustls` with `aws-lc-rs` (configured with
`AWS_LC_SYS_PREBUILT_NASM = "1"` in `.cargo/config.toml`), verifying
certificates and hostnames against the Windows trust store with redirects
disabled. Production builds accept HTTPS origins only. The compile-time Cargo
feature `development-transport` (forwarded to
`receiver-core/development-transport`) additionally permits HTTP/WS origins for
development packages. Unsigned packaging never enables `development-transport`
by itself.

## 6. Tests

Place Rust unit tests next to their modules in `crates/windows-app/src/` and
integration tests in `crates/windows-app/tests/`. Cover Windows DPAPI
persistence, pre-migration registration/settings compatibility, `rustls`
Delivery reconnection, Original display, Latest OTP copy, and Slint/desktop
flows at their crate boundaries.

Keep tooling tests beside their scripts:
- `scripts/core/*.test.mjs`: Core Source Bundle sync, cache, attestation,
  `--update`, `--local` junction, and `--check` tests.
- `scripts/quality/*.test.mjs`: cross-platform tool installer, quality gate,
  changed-path classification, and CI status-gate evaluator tests.
- `scripts/release/*.test.mjs`: Release Proposal automation and version checks.
- `packaging/windows/`: `production.test.ps1` (packaging policy, `.cargo/config.toml`,
  manifest version parsing, Core `--check` guardrail, and PE DLL import
  validation), `production-publication.test.mjs` (publication, recovery, and
  workflow guardrails), `resource-check.ps1` (brand icons, bilingual PE
  resources, and static-CRT DLL import checks), and `installer.test.ps1`
  (isolated NSIS lifecycle). See [Windows Receiver distribution](packaging/windows/README.md)
  for packaging and interactive first-use commands.

## 7. Local development and CI

| Command | Checks |
| --- | --- |
| `node scripts/core/sync.mjs` | Hydrate the locked Core Source Bundle into `.core/` |
| `node scripts/core/sync.mjs --check` | Verify hydrated `.core/`, `.sync-state.json`, and Rust toolchain offline |
| `node scripts/quality/install-tools.mjs [slint-lsp\|cargo-deny]` | Download pinned tools from `scripts/quality/tools.lock.json` for Linux or Windows and add them to `PATH` |
| `node scripts/quality/check.mjs` | Offline Core `--check`, Rust/Slint formatting, 500-line limit, workspace dependency graph, and Windows x64 MSVC Clippy with warnings denied |
| `node scripts/quality/check.mjs source` | Core `--check`, Rust/Slint formatting, and handwritten file size |
| `node scripts/quality/check.mjs dependencies` | Core `--check` and full `cargo metadata --locked` dependency invariants |
| `node scripts/quality/check.mjs lint` | Core `--check` and Windows x64 MSVC Clippy (`-D warnings`) |
| `node scripts/quality/check.mjs build` | Core `--check` and Windows x64 MSVC Debug link |
| `node scripts/quality/check.mjs release` | Core `--check` and Windows x64 MSVC Release link (`--no-default-features`) |
| `node scripts/quality/check.mjs service` | Core `--check`, `windows-app` `--lib`, `pairing_confirmation`, and `lifecycle` tests, plus `development-transport` compile check |
| `node scripts/quality/check.mjs advisories` | Core `--check` and RustSec advisories (`cargo deny`) |
| `node --test scripts/core/*.test.mjs` | Core sync CLI tests |
| `node --test scripts/quality/*.test.mjs` | Quality, tool installer, changed-path, and CI gate tests |
| `node --test scripts/release/*.test.mjs` | Release proposal tests |
| `.\packaging\windows\production.test.ps1` | Production packaging policy, `.cargo/config.toml`, version parsing, Core `--check` ordering, and PE import validator tests |
| `node --test packaging/windows/production-publication.test.mjs` | Production publication, recovery, and packaging workflow tests |
| `cargo run --locked -p windows-app` | Open Welcome on Windows or reactivate the tray instance |
| `cargo run --locked -p windows-app -- --startup` | Start in the tray without opening Welcome |
| `cargo test --locked -p windows-app --test lifecycle startup_stays_hidden_and_explicit_launch_reopens_the_same_process -- --ignored --exact` | Check single-instance activation, window size, and hide-to-tray on an interactive Windows desktop |
| `cargo test --locked -p windows-app --test settings_desktop -- --ignored --test-threads=1` | Check Settings navigation, language selection, startup rollback, and reduced motion on an unlocked Windows desktop |
| `cargo test --locked -p windows-app --test pairing_desktop -- --ignored` | Check key-check motion, QR removal, and terminal states on an interactive Windows desktop |
| `cargo test --locked -p windows-app --lib closes_reopens_and_refreshes_the_pairing_view -- --ignored` | Check QR continuity, countdown, expiry, and explicit refresh on an interactive Windows desktop |
| `cargo test --locked -p windows-app --test sms_desktop -- --ignored` | Check SMS popup rendering, scrolling, and dismissal on an unlocked Windows desktop |
| `cargo test --locked -p windows-app --lib sms_stack_matches_the_reference_timeline -- --ignored` | Check SMS stack motion, overflow, and work-area/DPI changes on an unlocked Windows desktop |

The source gates cover handwritten files in `crates/windows-app/`. `rustfmt.toml`,
`clippy.toml`, and `Cargo.toml` define the Rust rules, and CI compiles Slint
with `SLINT_COMPILER_DENY_WARNINGS=1`.

### CI execution boundaries

`.github/workflows/ci.yml` defines three jobs: `Format` (`ubuntu-24.04`),
`Windows` (`windows-2025`), and `CI` (`ci-gate`, `ubuntu-24.04`). `CI` is the
single Required Status Check on `main`; `scripts/quality/ci-gate.mjs` evaluates
job conclusions against the event route and `Format`'s changed-path outputs so
that only explicitly classified pull requests may skip `Windows`.

| Event or changed paths | Format (`ubuntu-24.04`) | Windows (`windows-2025`) | CI (`ci-gate`) |
| --- | --- | --- | --- |
| Documentation or unrelated files (including packaging Markdown) | Source, dependencies, quality & Core sync tests, version check | Skip | Pass (`quality=success, build=skipped`) |
| `scripts/release/**`, `.github/workflows/auto-release-pr.yml` | + release tests | Skip | Pass |
| `deny.toml` | + advisories | Skip | Pass |
| `crates/windows-app/**` (non-packaging), `clippy.toml`, `rustfmt.toml`, `docs/prototypes/ui-tool/data/messages.js` | Base Format | Lint, Debug link, service tests | Pass (`quality=success, build=success`) |
| `packaging/windows/**` (excluding `*.md`), `development-packaging.yml`, `production-release.yml`, `crates/windows-app/build.rs`, `crates/windows-app/ui/assets/**` | Base Format (+ release tests for `production-publication.mjs`) | + production policy/publication tests, unsigned `+crt-static` Release installer, PE resource/import checks, isolated installer lifecycle | Pass |
| `Cargo.toml`, `crates/windows-app/Cargo.toml`, `Cargo.lock`, `core.lock.json`, `scripts/core/**`, `rust-toolchain.toml`, `.cargo/**` | + advisories | + packaging checks | Pass |
| `scripts/quality/**`, `.github/workflows/ci.yml`, `.github/actions/**` | + release tests and advisories | + packaging checks | Pass |
| Push to `main` or `workflow_dispatch` | + release tests and advisories | Full baseline (links Release if packaging checks skipped) | Pass (`quality=success, build=success`) |

`Format` compares the PR base with the checked-out merge commit, or the
previous `main` revision with the new revision, using NUL-delimited Git diffs
with rename detection disabled. An unavailable comparison opts into all checks.
Both `Format` and `Windows` hydrate `.core/` via `node scripts/core/sync.mjs`
before running Cargo checks. `docs/prototypes/ui-tool/data/messages.js`
triggers `Windows` because Receiver tests include it at compile time; packaging
Markdown has no build consumers; `packaging/windows/production-publication.mjs`
exports `releaseIdentity` to release proposal tests and selects both groups.

`Windows` caches Cargo downloads and compiled dependencies with
`Swatinem/rust-cache@v2`, keying on `Cargo.toml`, `core.lock.json`,
`.cargo/config.toml`, `scripts/quality/check.mjs`, `packaging/windows/build.ps1`,
and whether packaging checks ran. The unsigned installer built during packaging
checks is deleted before cache save. Separate packaging workflows
(`.github/workflows/development-packaging.yml` using `node scripts/core/sync.mjs
--no-cache`, and `.github/workflows/production-release.yml` using `node
scripts/core/sync.mjs --verify-attestation --no-cache` only when
`steps.publication.outputs.plan == 'build'`) use no Cargo CI cache.

Set `PINGLIDE_SERVICE_URL` to the installation's HTTPS origin before building
to enable live pairing. Use the same origin in the Sender build.

[functional]: https://github.com/BuddyLabsCo/pin-glide-windows/issues/2#issuecomment-6875824783
[time]: https://github.com/BuddyLabsCo/pin-glide-windows/issues/2#issuecomment-6879752448
[ui]: https://github.com/BuddyLabsCo/pin-glide-windows/issues/3#issuecomment-7076999601
[core]: https://github.com/BuddyLabsCo/pin-glide-windows/issues/57#issuecomment-7934078026
[host]: https://github.com/BuddyLabsCo/pin-glide-windows/issues/59#issuecomment-7937429348
[core-glossary]: https://github.com/BuddyLabsCo/pin-glide-receiver-core/blob/main/GLOSSARY.md
