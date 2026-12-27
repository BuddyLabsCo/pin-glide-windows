# Cross-language FFI, packaging, and GitHub Release distribution for Receiver Core

This report evaluates how to distribute `receiver-core` from an independent `pin-glide-receiver-core` repository via GitHub Releases to `pin-glide-windows` (Windows x64, Rust and Slint), `pin-glide-mac` (macOS Apple Silicon `arm64`, SwiftUI and AppKit), and a future Android tablet Receiver (Kotlin and Java Virtual Machine, or JVM). Based on primary sources and the current `crates/receiver-core` API, **Option A (hybrid release artifacts)** avoids MSVC C Runtime (CRT) conflicts, duplicate Rust runtimes, and `test-support` regressions on Windows while delivering a prebuilt Apple Silicon `XCFramework` and future Android Archive (AAR) through **UniFFI** in a dedicated facade crate. In addition, migrating `receiver-core` from `native-tls` to `reqwest`'s `rustls` backend with `rustls-platform-verifier` resolves two concrete platform gaps: Apple's deprecated Secure Transport lacks Transport Layer Security (TLS) 1.3 on macOS, and `native-tls` requires cross-compiled OpenSSL on Android.

## Current Receiver Core surface and host constraints

Understanding the exact boundary between `crates/receiver-core` and `crates/windows-app` grounds every Foreign Function Interface (FFI) and packaging trade-off in real code rather than hypothetical wrappers.

- **Crate safety and dependencies**: `crates/receiver-core/src/lib.rs` enforces `#![forbid(unsafe_code)]`. Its dependencies in `crates/receiver-core/Cargo.toml` are pure Rust except for TLS (`reqwest` `0.13.5` with `native-tls` `0.2.18`), plus two generated workspace crates (`pin-glide-http` in `generated/http-client` and `pin-glide-wss` in `generated/wss-models`).
- **Single-stack TLS for HTTP and WebSockets**: `crates/receiver-core/src/service/websocket.rs` defines `type Socket = WebSocketStream<reqwest::Upgraded>` and uses `tokio-tungstenite` `0.30.0` with `default-features = false, features = ["handshake"]`. All TLS handshakes for REST APIs, `wss://` pairing and delivery upgrades, and AI model requests (`crates/receiver-core/src/service/model.rs`) run through `reqwest`'s `ClientBuilder` (`crates/receiver-core/src/service/mod.rs`).
- **Runtime and event loop**: `Core::start` (`crates/receiver-core/src/process.rs`) spawns a private two-thread Tokio runtime, owns background pairing and reception OS threads (`crates/receiver-core/src/process/reception.rs`), fires a host-supplied `wake: impl Fn() + Send + Sync + 'static` callback when the pending event queue transitions from empty to non-empty, and exposes pull-based `Core::next_event()` and `Core::snapshot()`. `Core::stop()` stops settings, cancels pairing and reception, joins worker threads, and flushes cleanup journals.
- **Host callbacks using plain function pointers**: `Storage` (`crates/receiver-core/src/storage.rs`) stores `directory: PathBuf` alongside plain Rust `fn` pointers (`protect: fn(&[u8]) -> io::Result<Vec<u8>>` and `unprotect: fn(&[u8]) -> io::Result<Zeroizing<Vec<u8>>>`). `PairingSettings` (`crates/receiver-core/src/process/pairing_operation.rs`) bundles `connectivity: ConnectivitySource` with two more plain `fn` pointers: `unlocked_epoch: fn() -> Option<u64>` and `test_code: fn() -> Option<&'static str>`.
- **Rust-specific public types**: `PairingOperation::qr()` returns `Option<(Arc<qrcode::QrCode>, u64)>`, `LatestOtp::with_current` (`crates/receiver-core/src/process/delivery_status.rs`) runs a host closure while holding `Mutex<Inbox>`, and `ReceiverRegistration::rename_sender` (`crates/receiver-core/src/registration/host.rs`) accepts UTF-16 slices (`&[u16]`).
- **Windows build and test coupling**: `packaging/windows/build.ps1` compiles `windows-app` into a single standalone `pin-glide.exe` using `CARGO_ENCODED_RUSTFLAGS="-C target-feature=+crt-static"` (static MSVC CRT, `/MT`) and signs that executable plus the NSIS installer. In contrast, `scripts/quality/check.mjs` builds Debug and runs tests with Rust's default dynamic MSVC CRT (`/MD`), and `crates/windows-app/Cargo.toml` enables `receiver-core/test-support` in `dev-dependencies` so host tests call `Core::start_with_registration`, `Core::start_host_pairing`, `ReceiverRegistration::for_test`, `Command::Delivery`, `Command::Received`, `Command::PopupUpdate`, and `service::test_support::monitored_service`.

## Option A (hybrid artifacts) versus Option B (unified FFI binaries)

Choosing between Option A and Option B comes down to whether the existing Rust host (`pin-glide-windows`) should consume `receiver-core` as verified Rust source or cross a C Application Binary Interface (ABI) boundary into a prebuilt native binary.

### How Option A distributes Receiver Core

Under Option A, each `pin-glide-receiver-core` GitHub Release publishes platform-appropriate assets built from one tagged commit:

- **Windows (Rust host)**: a SHA-256 verified Rust source bundle containing `receiver-core`, `generated/http-client`, `generated/wss-models`, and their `Cargo.lock` (or a `cargo vendor` directory source) fetched and verified by a lockfile script modeled on `scripts/contracts/generate.mjs`.
- **macOS Apple Silicon (Swift host)**: a prebuilt `aarch64-apple-darwin` `XCFramework` zip (`ReceiverCoreFFI.xcframework.zip`) plus generated Swift wrapper sources built from a thin `receiver-core-ffi` crate.
- **Future Android tablet (Kotlin host)**: a prebuilt Android AAR (or `jniLibs/arm64-v8a/libreceiver_core_ffi.so` archive) plus generated Kotlin bindings built from the same `receiver-core-ffi` crate.

Cargo's official [Source Replacement reference](https://doc.rust-lang.org/cargo/reference/source-replacement.html) and [`cargo vendor` documentation](https://doc.rust-lang.org/cargo/commands/cargo-vendor.html) support offline, reproducible builds from extracted directory sources (`--locked --offline`), while warning that `.cargo-checksum.json` guards against accidental edits rather than supply-chain tampering. Pinning the release tag, commit SHA, and source archive SHA-256 in a checked-in lockfile (plus optional GitHub release attestation verification) closes that integrity gap in the same way `scripts/contracts/service.lock.json` already pins `pin-glide-service` `v1.0.4`.

### Why Option B creates friction for a Rust host on Windows

Under Option B, every host, including `pin-glide-windows`, links a prebuilt `x86_64-pc-windows-msvc` native binary across an FFI contract. Primary-source toolchain rules expose four structural obstacles for a Rust-to-Rust prebuilt binary:

1. **No stable Rust ABI**: [The Rust Reference on Linkage](https://doc.rust-lang.org/reference/linkage.html) confirms that Rust `rlib` and `dylib` formats carry compiler-specific metadata and an unstable ABI. Any prebuilt library shared across repositories and compiler upgrades must expose a C ABI (`staticlib` or `cdylib`), discarding native Rust generics, `Result`, `Zeroizing`, and `Arc<QrCode>`.
2. **Rust `staticlib` collisions and MSVC CRT mismatch (`LNK2038`)**: [The Rust Reference on Linkage](https://doc.rust-lang.org/reference/linkage.html) states that `rustc` never links to `staticlib` outputs, that a `staticlib` bundles all upstream dependencies including `std`, and that linking multiple Rust static runtimes into one executable causes symbol conflicts (such as duplicate `__rust_alloc` and panic personality symbols). Even if symbols were isolated, [Microsoft's `/MD, /MT, /LD` reference](https://learn.microsoft.com/en-us/cpp/build/reference/md-mt-ld-use-run-time-library) requires every object passed to the MSVC linker to use the same runtime library flag. Because `windows-app` compiles Debug and tests with Rust's default `/MD` (`-crt-static`) and Release installers with `/MT` (`+crt-static` in `packaging/windows/build.ps1`), a prebuilt `.lib` would force publishing paired `/MD` and `/MT` archives or fail with `LNK2038`.
3. **Rust `cdylib` (`.dll`) packaging, runtime duplication, and heap isolation**: A `cdylib` (`receiver_core_ffi.dll`) isolates its own Rust `std` and avoids `LNK2038`, but breaks `pin-glide-windows`'s single-executable (`pin-glide.exe`) design. The NSIS installer (`packaging/windows/installer.nsi`), Authenticode signing pipeline, resource checks, and upgrade rollback tests must ship and verify a second Portable Executable (PE) binary, and the host must guard against DLL search-order hijacking. [Microsoft's CRT boundary documentation](https://learn.microsoft.com/en-us/cpp/c-runtime-library/potential-errors-passing-crt-objects-across-dll-boundaries) warns that DLLs and executables built with separate CRTs (`/MT`) maintain independent heaps and CRT state, so every buffer crossing the FFI must be freed by its allocator. In addition, `windows-app` already depends on `tokio`, `serde`, `serde_json`, `time`, `tempfile`, `qrcode`, `getrandom`, and `zeroize`; a `cdylib` duplicates `std` and all shared crates across two binaries and blocks cross-crate Link-Time Optimization (LTO).
4. **Extra Windows FFI glue**: [UniFFI's README](https://github.com/mozilla/uniffi-rs/blob/main/README.md) lists Kotlin, Swift, Python, and Ruby as built-in targets, with no built-in Rust or C consumer generator. Consuming a prebuilt Windows DLL under Option B requires either maintaining a second C ABI via `cbindgen` plus an `unsafe` Rust wrapper in `windows-app`, or depending on third-party `uniffi-bindgen-c` plus `bindgen`.

### Side-by-side comparison of Option A and Option B

| Dimension | Option A: Hybrid release artifacts | Option B: Unified FFI prebuilt binaries |
| --- | --- | --- |
| Windows artifact | SHA-256 verified Rust source bundle (`receiver-core` + generated crates) | Prebuilt `x86_64-pc-windows-msvc` `cdylib` (`.dll` + `.lib`) or paired `/MD` and `/MT` `staticlib` |
| macOS and future Android artifacts | Prebuilt `aarch64-apple-darwin` `XCFramework` + Swift bindings; future AAR + Kotlin bindings | Same `XCFramework` and future AAR |
| Windows CRT and packaging impact | Zero change: single `pin-glide.exe` with `+crt-static` (`/MT`) in Release and `/MD` in Debug | `cdylib` adds a second signed PE binary and NSIS rollback surface; `staticlib` collides on Rust `std` symbols and needs `/MD` + `/MT` builds |
| Windows binary size and LTO | Single copy of `std`, `tokio`, `serde`, `time`, `qrcode`; full cross-crate optimization | Duplicates `std` and shared crates across `pin-glide.exe` and `receiver_core_ffi.dll` |
| Windows `unsafe` and glue maintenance | Zero new `unsafe` code; `windows-app` calls `receiver-core` directly | Requires `unsafe` `extern "C"` wrapper in `windows-app` (no built-in Rust target in UniFFI) |
| Feature flags (`development-transport`, `test-support`) | Native Cargo features on Windows; production macOS/Android binaries compile default features only | Must either publish extra dev/test DLLs (risking packaging errors) or rewrite `windows-app` tests without `test-support` |
| Cross-host API parity discipline | Risk of Windows using direct Rust APIs not yet exposed in `receiver-core-ffi`; mitigated by keeping `receiver-core`'s public boundary small and shared | Enforces one FFI surface across all hosts at the cost of Windows FFI overhead |

## FFI mechanisms compared against Receiver Core's API

Because `pin-glide-mac` (SwiftUI and AppKit) and a future Android tablet Receiver (Kotlin) require cross-language bindings under both Option A and Option B, the binding generator must fit `receiver-core`'s callbacks, typed events, and synchronous shutdown cleanly.

### UniFFI

[Mozilla UniFFI](https://github.com/mozilla/uniffi-rs/blob/main/README.md) (`v0.33.0`, released November 20, 2026 per the [UniFFI CHANGELOG](https://github.com/mozilla/uniffi-rs/blob/main/CHANGELOG.md)) ships first-party bindings for **Swift** and **Kotlin** (alongside Python and Ruby) and is deployed in production across Firefox iOS and Android. Key capabilities verified in `v0.29` through `v0.33`:

- **First-class Swift XCFramework tooling**: [`uniffi-bindgen-swift`](https://mozilla.github.io/uniffi-rs/latest/swift/uniffi-bindgen-swift.html) runs in library mode (supporting proc-macros without UDL files) and generates Swift sources, C headers, and XCFramework-compatible `module.modulemap` files via `--xcframework --modulemap`. Generated Swift protocols conform to `Sendable` (`v0.29.1`), and `v0.33` fixes Swift 6 strict concurrency and Swift 6.2 `Data.bytes` conflicts.
- **Mature Kotlin/Android support with an emerging JNI path**: Kotlin bindings use Java Native Access (JNA) direct mapping (`v0.30.0`, requiring `net.java.dev.jna:jna:5.12.0@aar` per the [UniFFI Kotlin Gradle guide](https://github.com/mozilla/uniffi-rs/blob/main/docs/manual/src/kotlin/gradle.md)), with per-thread call-status buffers removing per-call `Structure` allocations in `v0.33.0`. `v0.33.0` also introduces an experimental `uniffi-bindgen-kotlin-jni` backend for direct Java Native Interface (JNI) calls.
- **Foreign callback traits and zero-copy byte buffers**: `#[uniffi::export(foreign)]` (`v0.32.0`, superseding `with_foreign`) lets Swift classes and Kotlin objects implement Rust `Send + Sync` traits such as secret protection and wake notifications. Synchronous `&[u8]` parameters pass across FFI as borrowed `ForeignBytes` without copying (`v0.32.0`, Swift `Data` and Kotlin direct `ByteBuffer`).
- **Operational constraints**: UniFFI is pre-1.0 and validates runtime API checksums between generated bindings and compiled libraries (`v0.31.0` changed method checksums; `v0.33.0` uses metadata contract version 31), so bindings and native binaries must always come from the same release. Stripping release libraries with `strip = "symbols"` removes embedded UniFFI metadata; CI must generate bindings from an unstripped build (or via `v0.33.0`'s source-parsing `uniffi_parse_rs`) while shipping stripped release archives. Finally, UniFFI scaffolding macros emit `unsafe` FFI code and `#[unsafe(no_mangle)]` exports, so bindings must live in a separate `receiver-core-ffi` crate to keep `#![forbid(unsafe_code)]` intact on `receiver-core`.

### Handwritten C ABI with cbindgen

[`cbindgen`](https://github.com/mozilla/cbindgen/blob/master/README.md) generates C and C++11 headers from `#[repr(C)]` and `extern "C"` Rust declarations. It gives complete control over ABI stability and lets a Rust host call the same C interface without third-party generators, yet imposes heavy manual work for `receiver-core`:

- **Manual marshaling and ownership**: Tagged enums with payloads (`Event`, `Command`, `PairingProgress`, `PairingOutcome`, `CreateError`, `SenderNameError`) require handwritten C structs, discriminants, heap allocation wrappers, and matching free functions that zeroize secret buffers before deallocation.
- **Manual callback lifecycles**: Every foreign callback (`protect`, `unprotect`, `wake`, `unlocked_epoch`) needs a C vtable with opaque `void*` context plus thread-safe retain and release hooks bridged into Swift Automatic Reference Counting (ARC) and Kotlin/JVM Global References.
- **Two handwritten host wrappers**: `cbindgen` produces only C headers, so the team must hand-author and maintain idiomatic Swift and Kotlin wrapper layers (plus JNI glue for Android). Its README also notes ad-hoc development with no fixed release schedule.

### Diplomat

[Diplomat](https://github.com/rust-diplomat/diplomat/blob/main/README.md) targets zero-cost C ABI generation for C, C++, Dart, JavaScript/TypeScript, .NET (C#), Kotlin (JNA), and Python (`nanobind`). Two documented gaps make it unsuitable for `pin-glide-receiver-core`:

- **No first-party Swift backend**: Swift support remains an unimplemented tracking issue ([`rust-diplomat/diplomat#143`](https://github.com/rust-diplomat/diplomat/issues/143)), forcing `pin-glide-mac` to wrap Diplomat's raw C output by hand.
- **Constrained callbacks and no async generation**: Diplomat's [callbacks guide](https://github.com/rust-diplomat/diplomat/blob/main/book/src/types/callbacks.md) restricts callbacks to `impl FnMut(...) + 'static` with backend-specific parameter limits and no lifetime parsing for opaque references, and Diplomat intentionally omits cross-language `async/await` generation.

### Mapping Receiver Core's concrete API to a UniFFI facade

Exposing `receiver-core` through a thin `receiver-core-ffi` crate requires six specific adaptations to the current Rust surface:

1. **Generalize `Storage` protection callbacks**: Replace `protect` and `unprotect` plain `fn` pointers in `crates/receiver-core/src/storage.rs` with `Arc<dyn SecretProtector>` (or wrap plain `fn` pointers in an adapter struct for Windows) so stateful Swift Keychain and Android Keystore implementations can implement `#[uniffi::export(foreign)] pub trait SecretProtector: Send + Sync`. Keep `Zeroizing<Vec<u8>>` immediately inside Rust after `unprotect` returns.
2. **Replace plain `fn` pointers in `PairingSettings`**: Wrap `ConnectivitySource` directly as a UniFFI object exposing `set_suspended(bool)` and `improved()`. Replace `unlocked_epoch: fn() -> Option<u64>` with a foreign trait method (or derive the epoch from Core's internal `session` state updated by `Command::SessionLocked` / `Command::SessionUnlocked`), and keep `test_code: fn() -> Option<&'static str>` out of the production FFI surface.
3. **Keep the synchronous wake-and-drain model instead of cross-FFI async**: `receiver-core` already isolates its two-thread Tokio runtime inside `Core` and notifies the host with a non-blocking `wake()` callback so the host drains `Core::next_event()` on its UI thread. [UniFFI's async overview](https://github.com/mozilla/uniffi-rs/blob/main/docs/manual/src/internals/async-overview.md) supports Tokio-backed async functions, but bridging Rust futures into Swift concurrency and Kotlin coroutines is unnecessary when Core's event queue is already synchronous and pull-based. Using synchronous UniFFI methods plus a `#[uniffi::export(foreign)]` wake callback preserves exact behavioral parity with `pin-glide-windows` and avoids cross-runtime cancellation hazards.
4. **Convert Rust-only return types**: Map `PairingOperation::qr()` from `Arc<qrcode::QrCode>` to a portable record (`QrMatrix { width: u32, modules: Vec<u8> }` or the QR payload string) so SwiftUI and Compose draw native vector QR codes without re-encoding. Convert `ReceiverRegistration::rename_sender` to accept UTF-8 `String` (UniFFI's native string type) and encode to UTF-16 inside `receiver-core-ffi` if preserving `sender_names.rs` unchanged, or accept `&str` directly inside `receiver-core`.
5. **Avoid holding `Mutex<Inbox>` across FFI for `LatestOtp`**: `LatestOtp::with_current` (`crates/receiver-core/src/process/delivery_status.rs`) invokes a closure while holding `Inbox`'s mutex and documents that the callback must not reenter Core. Over FFI, holding a Rust lock across arbitrary Swift or Kotlin code invites deadlock. Expose `latest_otp() -> Option<LatestOtpSnapshot { order: u64, code: String }>` plus `is_otp_current(order: u64) -> bool` (or a dedicated atomic copy helper) instead.
6. **Require explicit synchronous shutdown**: Swift ARC deinitializers and JVM garbage collection do not guarantee deterministic teardown during app exit. Expose `Core::stop()` explicitly in `receiver-core-ffi` so macOS calls it from `NSApplicationDelegate.applicationWillTerminate` and Android calls it during service teardown, and document that hosts must never call `stop()` from inside a foreign callback fired by a Core worker thread (where joining the current thread would deadlock).

## Compile-time Cargo features and production security guarantees

`receiver-core` defines two compile-time Cargo features in `crates/receiver-core/Cargo.toml`: `development-transport` (enables cleartext HTTP origins and `ws://` upgrades in `crates/receiver-core/src/service/origin.rs`) and `test-support` (exposes internal modules, test hooks, `Command::Delivery` / `Command::Received` / `Command::PopupUpdate`, and `service::test_support::monitored_service`). Preserving the security invariant from `packaging/windows/README.md` (no cleartext HTTP/WS transport in production artifacts) differs sharply between Option A and Option B:

- **Production release artifacts always build default features only**: Under both options, tagged GitHub Releases for `pin-glide-receiver-core` compile prebuilt `XCFramework` and future AAR artifacts with `--no-default-features` (or default production features only), omitting `development-transport` and `test-support` completely.
- **How `pin-glide-windows` keeps full test and dev coverage under Option A**: Because `pin-glide-windows` builds `receiver-core` from the verified Rust source bundle, `cargo test --locked -p windows-app` continues enabling `receiver-core/test-support` only in `dev-dependencies`, `packaging/windows/build.ps1 -Unsigned -DevelopmentTransport` continues opting into `development-transport` only for unsigned local/Actions development installers, and signed production builds compile with `--no-default-features`.
- **Why prebuilt dev/test binaries under Option B weaken safety or break tests**: Shipping `development-transport` or `test-support` variants as prebuilt GitHub Release binaries triples the binary matrix and introduces a risk of accidentally bundling an HTTP-permitting DLL or XCFramework into a production installer. Excluding them forces rewriting `windows-app`'s `test-support` integration suite.
- **Handling `Service::with_trusted_root` and loopback testing on macOS and Android**: `Service::with_trusted_root` (`crates/receiver-core/src/service/mod.rs`) is currently compiled even without `test-support`. Production FFI bindings should **not** expose arbitrary custom root injection to end-user code; macOS and Android integration tests should either trust the synthetic loopback CA in a disposable test environment (matching `packaging/windows/README.md`'s disposable-profile test), build a local/CI-only `receiver-core-ffi` test artifact from source with `test-support`, or run protocol integration tests inside `pin-glide-receiver-core` itself.

## Cross-platform TLS and networking portability

Evaluating `receiver-core`'s current TLS stack against Windows, macOS Apple Silicon, and future Android exposes an immediate reason to reconsider `native-tls` before `pin-glide-mac` ships.

### Current stack behavior across target platforms

`crates/receiver-core/Cargo.toml` enables `reqwest = { version = "0.13", default-features = false, features = ["native-tls"] }` and calls `Client::builder().tls_backend_native()` in `crates/receiver-core/src/service/mod.rs`. Because `websocket.rs` upgrades `reqwest` connections into `tokio_tungstenite::WebSocketStream<reqwest::Upgraded>`, all production TLS depends solely on `reqwest` and `native-tls`:

- **Windows (`x86_64-pc-windows-msvc`)**: `native-tls` (`0.2.18`) delegates to Windows SChannel (`schannel` `0.1.30`), using the Windows certificate store and supporting TLS 1.3 on modern Windows 11 and Server 2025.
- **macOS (`aarch64-apple-darwin`)**: `native-tls` delegates to Apple's `Secure Transport` C API via `security-framework` (`3.7.0`). [Apple's Secure Transport documentation](https://developer.apple.com/documentation/security/secure-transport) marks every `SSLCreateContext` and `SSLHandshake` function **Deprecated** and specifies support only for SSLv3 and TLS 1.0 through **TLS 1.2**. [`reqwest`'s own `ClientBuilder` source](https://github.com/seanmonstar/reqwest/blob/master/src/async_impl/client.rs) explicitly notes that `native-tls` on Apple platforms lacks TLS 1.3 support.
- **Linux and future Android (`aarch64-linux-android`)**: [`native-tls` documentation](https://docs.rs/native-tls/latest/native_tls/) falls back to OpenSSL (`openssl` `0.10.82`) on non-Windows, non-Apple targets. On Android, this requires cross-compiling or vendoring OpenSSL (`libssl` and `libcrypto`) with the Android NDK and manually probing CA certificate directories instead of querying Android's `TrustManager`.

### Migrating to `reqwest` `rustls` with `rustls-platform-verifier`

In [`reqwest` `v0.13.0`](https://github.com/seanmonstar/reqwest/blob/master/CHANGELOG.md), `rustls` became the default TLS backend and delegates certificate verification to [`rustls-platform-verifier`](https://github.com/rustls/rustls-platform-verifier/blob/main/README.md) by default. That combination resolves every platform gap while keeping OS-native certificate verification:

| Platform | TLS engine | Certificate store and verifier | Revocation support | TLS 1.3 |
| --- | --- | --- | --- | --- |
| Windows | `rustls` | Windows API certificate verification | Yes | Yes |
| macOS (10.14+) | `rustls` | macOS `Security.framework` (`SecTrust`) | Yes | Yes |
| Android (future) | `rustls` | Android `TrustManager` (via JNI) | Partial (platform-dependent) | Yes |
| Linux (CI) | `rustls` | System CA bundle via `webpki` | No | Yes |

Four implementation details follow directly from the primary sources and this repository:

1. **Generated HTTP client already supports `rustls`**: `generated/http-client/Cargo.toml` (produced by OpenAPI Generator `7.27.0`) already declares `rustls = ["reqwest/rustls"]`. Switching `scripts/contracts/generate.mjs` from `reqwestDefaultFeatures=native-tls` to `reqwestDefaultFeatures=rustls` (or depending on `pin-glide-http` with `default-features = false, features = ["rustls"]`) aligns the generated client without altering `pin-glide-service` contracts.
2. **Loopback test CA compatibility**: `Service::with_trusted_root` calls `ClientBuilder::tls_certs_only([Certificate::from_pem(root)?])`. [`reqwest`'s `ClientBuilder` implementation](https://github.com/seanmonstar/reqwest/blob/master/src/async_impl/client.rs) confirms that `tls_certs_only` replaces platform roots with the supplied roots on all targets, whereas `tls_certs_merge` fails on Android because `rustls-platform-verifier` does not implement `new_with_extra_roots` there. `Service::with_trusted_root` therefore remains portable under `rustls`.
3. **Crypto provider choice for Windows `+crt-static`**: `reqwest`'s `rustls` feature defaults to `aws-lc-rs`. Per [`aws-lc-rs` documentation](https://aws.github.io/aws-lc-rs/requirements/windows.html), `aws-lc-rs` `v1.15.3+` (`aws-lc-sys` `v0.36.0+`) builds non-FIPS targets via the `cc` crate without CMake, tests Windows MSVC `+crt-static` in CI, and supports `prebuilt-nasm` (`AWS_LC_SYS_PREBUILT_NASM=1`) so Windows developers and runners do not need NASM installed. Alternatively, `reqwest`'s `rustls-no-provider` feature paired with `ring` avoids CMake and NASM entirely.
4. **Future Android initialization and test fixture cleanup**: On Android, [`rustls-platform-verifier`](https://github.com/rustls/rustls-platform-verifier/blob/main/README.md) requires adding the `org.rustls:rustls-platform-verifier` Maven dependency (version-locked to `Cargo.lock`), adding a ProGuard keep rule for `org.rustls.platformverifier.**`, and invoking `rustls_platform_verifier::android::init_with_env(env, context)` once at app startup before opening connections. Separately, `crates/receiver-core/tests/support/tls.rs` currently uses `native_tls::TlsAcceptor` with `server.p12`; replacing that dev-only fixture with `rustls` removes the last OpenSSL dependency on Linux CI runners as well.

## GitHub Actions matrix and verified Release distribution

Publishing from `pin-glide-receiver-core` through GitHub Releases can reuse the verified draft-to-publish discipline already proven in `pin-glide-windows` while adding GitHub's native supply-chain locks.

### GitHub-hosted runner matrix

Per [GitHub's hosted runners reference](https://docs.github.com/en/actions/reference/runners/github-hosted-runners), standard runners cover every required build target without self-hosted infrastructure:

| Job | Runner label | Architecture and resources (public / private) | Outputs |
| --- | --- | --- | --- |
| Portable lint, source bundle, contracts | `ubuntu-24.04` | x64, 4 CPU 16 GB RAM / 2 CPU 8 GB RAM | `receiver-core-source-vX.Y.Z.tar.gz` (+ `Cargo.lock`), contract drift check |
| Windows verification (and DLL if Option B) | `windows-2025` | x64, 4 CPU 16 GB RAM / 2 CPU 8 GB RAM | `x86_64-pc-windows-msvc` test pass (`+crt-static` check; Option B `.dll`/`.lib` if chosen) |
| macOS Apple Silicon XCFramework | `macos-15` or `macos-26` | Apple Silicon M1 `arm64`, 3 CPU 7 GB RAM | `ReceiverCoreFFI.xcframework.zip` + generated `.swift` bindings |
| Future Android native library | `ubuntu-24.04` | x64 (cross-compiling via Android NDK + `cargo-ndk`) | Android AAR or `jniLibs` (`arm64-v8a`, `x86_64`) + generated `.kt` bindings |

On the macOS Apple Silicon runner, the `XCFramework` pipeline builds `aarch64-apple-darwin` `staticlib` (`libreceiver_core_ffi.a`), generates Swift sources, headers, and an XCFramework modulemap via `uniffi-bindgen-swift --xcframework`, and bundles the static archive directly with `xcodebuild -create-xcframework -library target/aarch64-apple-darwin/release/libreceiver_core_ffi.a -headers build/swift/Headers -output ReceiverCoreFFI.xcframework` (per [Apple's XCFramework guidance](https://developer.apple.com/documentation/xcode/creating-a-multi-platform-binary-framework-bundle) and [`uniffi-bindgen-swift` docs](https://mozilla.github.io/uniffi-rs/latest/swift/uniffi-bindgen-swift.html)), then zips it for distribution.

### Immutable Releases and consumer verification

[GitHub's Immutable Releases documentation](https://docs.github.com/en/code-security/supply-chain-security/understanding-your-software-supply-chain/immutable-releases) specifies that enabling immutable releases on `pin-glide-receiver-core` locks both the Git tag and all attached release assets immediately upon publication and automatically generates a cryptographically signed Sigstore-format **release attestation** binding the tag, commit SHA, and asset digests.

To work with immutability, the release workflow must follow GitHub's draft-first pattern (matching `packaging/windows/README.md`):

1. Create a **draft** GitHub Release for tag `vX.Y.Z` at the exact verified commit SHA.
2. Upload all matrix assets (`receiver-core-source-vX.Y.Z.tar.gz`, `ReceiverCoreFFI.xcframework.zip`, Swift bindings archive, future Android AAR) plus a `SHA256SUMS.txt` manifest.
3. Verify every uploaded asset's SHA-256 digest against the build outputs, then publish the draft to seal the release immutably.

Each downstream host pins and verifies its consumed assets deterministically:

- **`pin-glide-windows`**: checks in a `core.lock.json` pinning tag, commit SHA, and `receiver-core-source-vX.Y.Z.tar.gz` SHA-256 (verified via `SHA256SUMS.txt` and `gh attestation verify`) and builds with `cargo --locked`.
- **`pin-glide-mac`**: declares a Swift Package Manager [`.binaryTarget(name:url:checksum:)`](https://developer.apple.com/documentation/xcode/distributing-binary-frameworks-as-swift-packages) pointing to the immutable release asset URL with the SHA-256 hash computed by `swift package compute-checksum`, paired with the generated `.swift` source from the same release tag (so UniFFI's runtime API checksum always matches).
- **Future Android**: verifies the downloaded AAR or `jniLibs` archive against `SHA256SUMS.txt` (or Gradle's `verification-metadata.xml` SHA-256 rules) alongside the matching Kotlin sources from the same tag.

## Recommended architectural baseline for Wayfinder #143

Primary-source constraints point to a clear three-part architecture for `pin-glide-receiver-core`:

- **Release strategy**: Adopt **Option A (hybrid release artifacts)** so `pin-glide-windows` compiles `receiver-core` natively from a SHA-256 verified Rust source bundle (preserving single-binary `+crt-static` packaging, `test-support`, and zero Windows FFI glue), while `pin-glide-mac` consumes a prebuilt `aarch64-apple-darwin` `XCFramework` and future Android consumes a prebuilt AAR.
- **FFI layer**: Adopt **UniFFI (`0.33.x`)** inside a dedicated `receiver-core-ffi` crate (preserving `#![forbid(unsafe_code)]` on `receiver-core`), exposing synchronous commands, `next_event()` polling, explicit `stop()`, and `#[uniffi::export(foreign)]` callbacks for secret protection, wake notifications, and session epoch queries.
- **TLS portability**: Switch `receiver-core` and `generated/http-client` from `native-tls` to `reqwest` `rustls` with `rustls-platform-verifier` (choosing either `aws-lc-rs` with `prebuilt-nasm` or `rustls-no-provider` with `ring`) so Windows, macOS, and future Android all share TLS 1.3 and native OS certificate verification.
