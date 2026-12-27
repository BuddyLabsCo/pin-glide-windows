# macOS Apple Silicon host stack, native system APIs, and GitHub Release distribution

This report maps every Windows Receiver host capability in `pin-glide-windows` to primary Apple Silicon (`arm64`) macOS APIs for a direct-download, non-sandboxed `pin-glide-mac` Receiver distributed via GitHub Releases. The findings recommend a SwiftUI + AppKit hybrid host (`NSStatusItem` for the menu bar, `NSPanel` for non-activating floating SMS popups and display overlays, SwiftUI for standard views), a single Keychain-backed Key Encryption Key (KEK) with `CryptoKit` `AES.GCM` wrapping to match `receiver-core`'s stateless `Storage` contract, Carbon `RegisterEventHotKey` for permission-free global shortcuts, `SMAppService.mainApp` for login items, and a signed, notarized, stapled Universal Disk Image Format (UDIF) `.dmg` built on GitHub-hosted `macos-15` or `macos-26` Apple Silicon runners.

## Windows host capability mapping

Each platform capability in `crates/windows-app/src/platform/`, `crates/windows-app/src/storage/`, and `packaging/windows/README.md` has a direct Apple Silicon macOS equivalent, though several APIs behave differently under direct distribution and modern macOS privacy rules.

| Capability | Windows host (`pin-glide-windows`) | Recommended macOS host (`pin-glide-mac`) | Key parity difference |
| --- | --- | --- | --- |
| Secret protection | Current-user Data Protection API (DPAPI) via `CryptProtectData` / `CryptUnprotectData` (`storage/windows.rs`) | One 256-bit KEK in Keychain Services + `CryptoKit` `AES.GCM` blob wrapper | `receiver-core` expects stateless `protect(&[u8])` / `unprotect(&[u8])`; Data Protection Keychain requires an embedded provisioning profile |
| App data directory | `%LOCALAPPDATA%\Pin Glide\` (`SHGetKnownFolderPath`) | `~/Library/Application Support/Pin Glide/` (`FileManager.url(for: .applicationSupportDirectory, in: .userDomainMask, …)`) | Same atomic JSON staging and replacement in `receiver-core` |
| Tray / menu bar | `Shell_NotifyIconW` + hidden Win32 window + `CreatePopupMenu` (`platform/tray.rs`) | AppKit `NSStatusItem` (`NSStatusBar.system`) + `NSMenu` | macOS 26 lets users hide app icons in **System Settings > Menu Bar** |
| Dock / taskbar policy | Hidden tray host + window-only taskbar entry (`shell_metadata.rs`) | `LSUIElement = YES` (`.accessory`) with optional `.regular` switch while standard windows are open | macOS 14+ deprecates `activate(ignoringOtherApps:)` in favor of cooperative `activate()` |
| Single instance | Per-SID `Global\` `CreateMutexW` + `CreateEventW` (`platform/instance.rs`) | LaunchServices reopen (`applicationShouldHandleReopen`) + `NSRunningApplication` check + advisory `flock` | Needed to guard duplicate `.app` copies launched from different paths |
| Launch at login | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` (`--startup`) + `StartupApproved\Run` check (`platform/launch_at_login.rs`) | `SMAppService.mainApp` (`ServiceManagement`) + `kAELaunchedAsLogInItem` Apple Event | Requires a signed `.app` outside App Translocation; passes no CLI args |
| Global copy shortcut | Win32 `RegisterHotKey` + common-shortcut confirmation + subclass recorder (`platform/shortcut.rs`) | Carbon `RegisterEventHotKey` + `CopySymbolicHotKeys` + macOS common-chord list + `NSEvent` local monitor | Zero Accessibility/Input Monitoring permissions; blocked during Secure Event Input |
| Floating SMS popups | Borderless `WS_EX_NOACTIVATE` + `WS_EX_LAYERED` + `CreateRoundRectRgn` (`platform/popup.rs`) | Borderless `NSPanel` (`.nonactivatingPanel`, `.floating`, `.canJoinAllSpaces`, `.fullScreenAuxiliary`) | Native focusless appearance across Spaces and full-screen apps |
| Multi-display & overlays | `EnumDisplayMonitors` + `rcWork` + `WS_EX_TRANSPARENT` GDI+ layered window (`platform/displays.rs`) | `NSScreen.screens` + `NSScreen.visibleFrame` + `safeAreaInsets` + click-through `NSPanel` | macOS screen origin is bottom-left; Y coordinates must be inverted for top-down numbering parity |
| Session lock / unlock | `WTSRegisterSessionNotification` + `WTSQuerySessionInformationW` (`platform/session.rs`) | `DistributedNotificationCenter` (`com.apple.screenIsLocked` / `Unlocked`) + `CGSessionCopyCurrentDictionary` + `NSWorkspace` session notifications | Lock notifications and `CGSSessionScreenIsLocked` are undocumented SPI; fail closed when unknown |
| Sleep / wake & network | `WM_POWERBROADCAST` + `NotifyNetworkConnectivityHintChange` (`platform/tray.rs`, `platform/session.rs`) | `NSWorkspace.willSleepNotification` / `didWakeNotification` + `Network.framework` `NWPathMonitor` | Register sleep/wake on `NSWorkspace.shared.notificationCenter`, not `NotificationCenter.default` |
| Clipboard write | `OpenClipboard` / `SetClipboardData(CF_UNICODETEXT)` (`platform/clipboard.rs`) | `NSPasteboard.general.clearContents()` + `setString(_:forType: .string)` | macOS 15.4+ pasteboard privacy gates programmatic reads, not writes |
| Localization | `GetUserDefaultUILanguage` + runtime toggle in `settings.json` (`platform/mod.rs`) | Xcode String Catalogs (`.xcstrings`) + SwiftUI `.environment(\.locale, resolvedLocale)` + `.lproj` bundle lookup for AppKit menus | Must reconcile in-app toggle with macOS per-app language in **System Settings > Language & Region** |
| Release distribution | NSIS `.exe` + Windows SDK SignTool (`packaging/windows/README.md`) | UDIF `.dmg` + Developer ID `codesign` (Hardened Runtime + timestamp) + `xcrun notarytool` + `xcrun stapler` | macOS 15+ removed Control-click -> Open for unsigned downloads |

## Host UI stack and macOS version baseline

A SwiftUI + AppKit hybrid host satisfies every native macOS requirement of `pin-glide-mac`, whereas Rust + Slint hits structural windowing and visual-integration barriers on macOS.

### SwiftUI + AppKit versus Rust + Slint on macOS

Slint on macOS renders through its `winit` backend using Skia or FemtoVG (`renderer-skia` or `renderer-femtovg-wgpu` over Metal) and emulates macOS controls through its `cupertino` widget style ([Slint Widget Styles](https://docs.slint.dev/latest/docs/slint/reference/std-widgets/style/), [Slint Winit Backend](https://docs.slint.dev/latest/docs/slint/guide/backends-and-renderers/backend_winit/)). That architecture creates four concrete gaps for `pin-glide-mac`:

- **Non-activating floating panels**: True non-activating floating panels on macOS require `NSPanel` with `NSWindow.StyleMask.nonactivatingPanel` ([Apple NSPanel documentation](https://developer.apple.com/documentation/appkit/nspanel)). Winit allocates standard `NSWindow` instances, AppKit does not support converting an already allocated `NSWindow` into an `NSPanel` in place, and Slint's `unstable-winit-030` accessor warns that Slint continues to manage and override window state ([Slint `winit_030` crate docs](https://docs.rs/slint/latest/slint/winit_030/index.html)). Achieving focusless SMS popups over full-screen macOS apps in Slint requires maintaining a custom `winit` fork or bypassing Slint entirely for popups.
- **Native materials and Liquid Glass**: SwiftUI and AppKit render real compositor-backed materials (`NSVisualEffectView` on macOS 14 and 15, and Liquid Glass via `.glassEffect(_:in:)` and `NSGlassEffectView` on macOS 26 Tahoe) ([Apple `glassEffect(_:in:)`](https://developer.apple.com/documentation/swiftui/view/glasseffect(_:in:)), [Apple `NSGlassEffectView`](https://developer.apple.com/documentation/appkit/nsglasseffectview)). Slint's `cupertino` style draws static approximations and cannot adopt macOS 26 Liquid Glass chrome or dynamic vibrancy.
- **Menu bar and app lifecycle**: Slint's `SystemTrayIcon` wraps `NSStatusItem` with a menu-only surface and no direct API for dynamic status tooltips, activation-policy toggling, or click-mode customization ([Slint `SystemTrayIcon`](https://docs.slint.dev/latest/docs/slint/reference/window/systemtrayicon/)). AppKit exposes `NSStatusItem`, `NSApplication.setActivationPolicy(_:)`, and `NSApplicationDelegate` lifecycle callbacks directly ([Apple `NSStatusItem`](https://developer.apple.com/documentation/appkit/nsstatusitem)).
- **Accessibility and system conventions**: SwiftUI and AppKit views expose native `NSAccessibility` trees to VoiceOver automatically. Slint's `accessibility` feature bridges custom elements through `accessible-*` properties that authors must annotate manually, and Slint's own documentation notes macOS Accessibility Inspector testing requires app-bundle packaging ([Slint Best Practices](https://docs.slint.dev/latest/docs/slint/guide/development/best-practices/)).

The SwiftUI + AppKit hybrid splits cleanly by responsibility: AppKit owns `NSApplicationDelegate`, `NSStatusItem`, `NSPanel` floating SMS popups, and click-through display-number overlays, while SwiftUI (hosted in standard windows and `NSHostingView` inside panels) builds Welcome, Pairing, Inbox, Settings, and SMS card layouts.

### macOS 14 Sonoma, macOS 15 Sequoia, and macOS 26 Tahoe milestones

Selecting a minimum deployment target balances Apple Silicon user reach, API ergonomics, CI runner longevity, and Liquid Glass adoption.

| Milestone | macOS 14 Sonoma (2023) | macOS 15 Sequoia (2024) | macOS 26 Tahoe (2025) |
| --- | --- | --- | --- |
| Visual language | Classic macOS vibrancy (`NSVisualEffectView`, SwiftUI `Material`) | Classic macOS vibrancy with minor control refinements | Liquid Glass across system chrome; SwiftUI `.glassEffect(_:in:)`, `GlassEffectContainer`, AppKit `NSGlassEffectView` |
| SwiftUI & AppKit APIs | `@Observable`, `SettingsLink`, `OpenSettingsAction`, cooperative `NSApplication.activate()` (deprecates `activate(ignoringOtherApps:)`) | Scene `.windowLevel(_:)` modifier; `syspolicy_check`; `NSPasteboard.AccessBehavior` (macOS 15.4+) | Menu bar per-app visibility controls in **System Settings > Menu Bar** |
| Security & Gatekeeper | Control-click -> Open still bypasses Gatekeeper for unsigned downloads | Removed Control-click -> Open bypass; temporary `RegisterEventHotKey` Option/Option+Shift block in 15.0–15.1 (reverted in 15.2) | File-based keychains may reference `/var/db/SystemKeys` protected entropy files (macOS 26.4+) |
| GitHub Actions `arm64` runner status (Dec 2026) | Retired November 2, 2026 (`macos-14`) | Active (`macos-15`, deprecation starts Aug 2, 2027, EOL Nov 29, 2027) | Active default (`macos-26` / `macos-latest`) |

Key primary references: [Apple `SettingsLink`](https://developer.apple.com/documentation/swiftui/settingslink), [Apple `OpenSettingsAction`](https://developer.apple.com/documentation/swiftui/opensettingsaction), [Apple `NSApplication.activate()`](https://developer.apple.com/documentation/appkit/nsapplication/activate()), [Apple `Scene.windowLevel(_:)`](https://developer.apple.com/documentation/swiftui/scene/windowlevel(_:)), [Apple `NSPasteboard.AccessBehavior`](https://developer.apple.com/documentation/appkit/nspasteboard/accessbehavior-swift.enum), [Apple `glassEffect(_:in:)`](https://developer.apple.com/documentation/swiftui/view/glasseffect(_:in:)), [Apple TN3137](https://developer.apple.com/documentation/technotes/tn3137-on-mac-keychains), and [GitHub `actions/runner-images`](https://github.com/actions/runner-images/blob/main/images/macos/macos-15-arm64-Readme.md).

Deployment target trade-offs:

- **macOS 14.0 baseline**: Covers the broadest Apple Silicon user base and already includes `@Observable`, `SettingsLink`, `OpenSettingsAction`, `SMAppService.mainApp`, and `NSScreen.safeAreaInsets`. Requires `#available(macOS 26, *)` styling branches for Liquid Glass and cannot run on a native `macos-14` GitHub-hosted runner (must build with macOS 15 or 26 SDKs targeting `MACOSX_DEPLOYMENT_TARGET=14.0`).
- **macOS 15.0 baseline**: Matches the oldest live GitHub-hosted Apple Silicon runner (`macos-15`), simplifies testing on hosted CI, and unlocks `.windowLevel(_:)` (though AppKit `NSPanel` is still required for `.nonactivatingPanel`). Still requires `#available(macOS 26, *)` guards for Liquid Glass and drops Sonoma machines.
- **macOS 26.0 baseline**: Eliminates pre-Tahoe material fallbacks and uses Liquid Glass unconditionally, but excludes all macOS 14 and macOS 15 Apple Silicon users.

For `pin-glide-mac`, **macOS 14.0** (for maximum Apple Silicon reach) or **macOS 15.0** (for CI-tested runtime parity) with progressive `#available(macOS 26, *)` Liquid Glass adoption is the lowest-risk baseline.

## Secret protection with Keychain Services

`receiver-core` expects a stateless blob protector (`Storage { protect: fn(&[u8]) -> io::Result<Vec<u8>>, unprotect: fn(&[u8]) -> io::Result<Zeroizing<Vec<u8>>> }` in `crates/receiver-core/src/storage.rs`) that encrypts and decrypts `B`, `R`, provisional and active Pairing keys, Custom AI API keys, and in-memory Built-in AI temporary keys without creating per-secret OS entries. Storing a single 256-bit KEK in macOS Keychain Services and wrapping opaque blobs with Apple `CryptoKit` `AES.GCM` reproduces Windows DPAPI semantics while confining Keychain access to one item ([Apple `CryptoKit.AES.GCM`](https://developer.apple.com/documentation/cryptokit/aes/gcm)).

### Data Protection Keychain versus legacy file-based keychain

Apple Technical Note TN3137 (revised September 24, 2026) documents two distinct keychain implementations behind the `SecItem` API on macOS ([Apple TN3137](https://developer.apple.com/documentation/technotes/tn3137-on-mac-keychains), [Apple `kSecUseDataProtectionKeychain`](https://developer.apple.com/documentation/security/ksecusedataprotectionkeychain)):

| Dimension | Data Protection Keychain (`kSecUseDataProtectionKeychain = true`) | File-based Keychain (default `SecItem` target, `login.keychain-db`) |
| --- | --- | --- |
| Access control model | Keychain access groups (`com.apple.application-identifier` / `keychain-access-groups`) + optional `SecAccessControl` | Access Control Lists (`SecAccess`) bound to code-signing Designated Requirements (DR) |
| Provisioning profile requirement | **Mandatory**: TN3137 states entitlements authorizing access groups must be authorized by `Contents/embedded.provisionprofile` | **None**: works with plain Developer ID signing and no provisioning profile |
| Non-sandboxed Developer ID app | Supported **only** if a Developer ID provisioning profile is generated in Apple Developer Portal and embedded in the `.app` bundle | Supported out of the box; default ACL binds to the app's stable Developer ID DR |
| Unsigned / ad-hoc signed build | **Fails** (`errSecMissingEntitlement` / `-34018`) because no provisioning profile can authorize restricted entitlements | Works, but ad-hoc DR uses binary `cdhash`, which changes on every rebuild and triggers repeated Keychain password prompts |
| `kSecAttrAccessible*` support | Supported (e.g., `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`) | Ignored by the file-based keychain shim |
| Apple deprecation status | Recommended modern implementation; only implementation supporting Secure Enclave keys and biometrics | On the road to deprecation (`SecKeychainCreate` deprecated in macOS 12 SDK), though still supported through macOS 26 |
| macOS 26.4+ storage caveat | Managed per-user by the system | May reference `/var/db/SystemKeys` protected entropy files (transparent to app APIs; relevant to manual backups) |

Key primary references: [Apple TN3137](https://developer.apple.com/documentation/technotes/tn3137-on-mac-keychains), [Apple Sharing Access to Keychain Items](https://developer.apple.com/documentation/security/sharing-access-to-keychain-items-among-a-collection-of-apps), and [Apple `SecAccess`](https://developer.apple.com/documentation/security/secaccess).

### Avoiding repeated Keychain password prompts across upgrades and rebuilds

Keychain prompts happen when the signing identity or Designated Requirement (DR) of the calling binary stops matching the item's authorization boundary:

- **Developer ID production upgrades**: Under the Data Protection Keychain (with an embedded Developer ID provisioning profile), macOS isolates items by the `$(TeamIdentifierPrefix)$(CFBundleIdentifier)` access group, so every version signed by the same Apple Developer team reads the KEK silently without prompts. Under the file-based login keychain, `codesign` generates a default DR referencing the Apple Developer ID certificate chain, Team ID (`subject.OU`), and bundle ID; subsequent upgrades signed with the same Developer ID certificate satisfy the existing ACL without prompting. Never change the Team ID or `CFBundleIdentifier` across upgrades, and avoid `kSecAttrSynchronizable = true` so Receiver credentials stay local to the Mac.
- **Unsigned and local development builds**: Ad-hoc signing (`codesign -s -`) produces a `cdhash`-pinned DR that invalidates on every recompile, causing file-based keychain prompts on every launch and failing Data Protection Keychain outright. Local development and unsigned CI builds therefore need either: (1) an Apple Development certificate (or consistent local self-signed code-signing identity in the login keychain) to keep a stable DR across rebuilds, or (2) a compile-time/test-only substitute protector for isolated automated tests (mirroring `receiver-core`'s substitute protector in `crates/receiver-core/src/settings/tests.rs`).

Decision input for `pin-glide-mac`: if production CI will provision and embed a Developer ID provisioning profile (`Contents/embedded.provisionprofile`), use **Data Protection Keychain** (`kSecUseDataProtectionKeychain = true`, `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`) for signed releases and fall back to a file-based or dev-isolated store only in explicitly marked unsigned development builds. If production CI avoids provisioning profiles (storing only a Developer ID Application `.p12` certificate and notarization API key), the **file-based login keychain** with a single KEK avoids `-34018` entitlement failures while keeping prompt-free Developer ID upgrades.

## Menu bar, Dock policy, and single-instance lifecycle

`pin-glide-mac` mirrors Windows's tray-resident lifecycle best with an AppKit `NSStatusItem`, `LSUIElement = YES`, explicit activation-policy management, and LaunchServices plus file-lock single-instance enforcement.

### `NSStatusItem` versus SwiftUI `MenuBarExtra`

Although SwiftUI introduced `MenuBarExtra` in macOS 13 ([Apple `MenuBarExtra`](https://developer.apple.com/documentation/swiftui/menubarextra)), `NSStatusItem` ([Apple `NSStatusItem`](https://developer.apple.com/documentation/appkit/nsstatusitem)) avoids three operational pitfalls for a resident Receiver:

- **Automatic termination when hidden**: Apple's `MenuBarExtra` documentation explicitly warns that an app showing only a `MenuBarExtra` terminates automatically if the user removes the extra from the menu bar. In macOS 26 Tahoe, users can toggle third-party app icons off in **System Settings > Menu Bar**; an AppKit `NSStatusItem` keeps the Receiver process alive even if the OS hides its status icon, allowing incoming SMS popups and global shortcut copying to continue working.
- **Live tooltip and status rendering**: `pin-glide-windows` updates the tray tooltip whenever `DeliveryStatus` changes (`Pin Glide · Ready`, `Pin Glide · Not Ready: Service unavailable`, and equivalent states in `crates/windows-app/src/platform/tray.rs`). `NSStatusItem.button?.toolTip` updates synchronously on state changes, and `NSMenuDelegate.menuNeedsUpdate(_:)` rebuilds localized menu labels on demand without stale SwiftUI view state.
- **Opening Settings and Main windows reliably**: In accessory-mode apps with no foreground window, SwiftUI's `SettingsLink` and `@Environment(\.openSettings)` can fail to activate or surface the Settings window cleanly from a `MenuBarExtra`. An `NSStatusItem` action calls AppKit window controllers and `NSApplication.shared.activate()` directly.

### `LSUIElement` and dynamic activation policy

Setting `LSUIElement` to `true` in `Info.plist` starts the process in `NSApplication.ActivationPolicy.accessory` mode: no Dock icon, no `Cmd+Tab` entry, and no app menu bar during silent login startup. When the user opens Welcome, Pairing, Inbox, or Settings:

1. Switch `NSApplication.shared.setActivationPolicy(.regular)` if the product design wants a visible Dock icon, `Cmd+Tab` entry, and standard macOS menu bar (**Pin Glide**, **Edit**, **Window**) while standard windows are open, then call `NSApplication.shared.activate()` (replacing the macOS 14-deprecated `activate(ignoringOtherApps:)` per [Apple `NSApplication.activate()`](https://developer.apple.com/documentation/appkit/nsapplication/activate())).
2. Revert to `.accessory` in `NSWindowDelegate.windowWillClose(_:)` once all standard windows close, keeping floating SMS `NSPanel` windows unaffected.
3. Alternatively, stay `.accessory` permanently if Pin Glide should remain strictly menu-bar-only even when Settings is open; note that `.accessory` windows still accept keyboard focus when activated, but do not appear in `Cmd+Tab`.

### Single-instance enforcement

LaunchServices enforces single-instance launches for normal Finder, Dock, Spotlight, and `open` invocations of the same `.app` bundle, forwarding repeat launches to `NSApplicationDelegate.applicationShouldHandleReopen(_:hasVisibleWindows:)` where the Receiver opens or focuses its main window. LaunchServices does **not** prevent a second process when a user launches a duplicate copy from another path (such as a mounted `.dmg` or `~/Downloads`), runs `open -n`, or executes `Pin Glide.app/Contents/MacOS/Pin Glide` directly. To close that gap:

- Check `NSRunningApplication.runningApplications(withBundleIdentifier:)` ([Apple `NSRunningApplication`](https://developer.apple.com/documentation/appkit/nsrunningapplication/runningapplications(withbundleidentifier:))) at startup; if another process with the same bundle ID exists, post an activation notification (or local IPC signal), call `existing.activate()`, and exit.
- Acquire a non-blocking advisory lock (`flock(fd, LOCK_EX | LOCK_NB)`) on a lockfile inside `~/Library/Application Support/Pin Glide/` before initializing `receiver-core` so two builds with different bundle paths cannot open the same registration files concurrently.

## Launch at login

`SMAppService.mainApp` (macOS 13+, `ServiceManagement` framework) replaces legacy `SMLoginItemSetEnabled` helper bundles and manual `~/Library/LaunchAgents` plists ([Apple `SMAppService`](https://developer.apple.com/documentation/servicemanagement/smappservice), [Apple `SMAppService.mainApp`](https://developer.apple.com/documentation/servicemanagement/smappservice/mainapp)).

### Registration, status states, and System Settings overrides

`SMAppService.mainApp.status` reports four `SMAppService.Status` values ([Apple `SMAppService.Status`](https://developer.apple.com/documentation/servicemanagement/smappservice/status-swift.enum)):

- **`enabled`**: The app is registered and approved to launch at login.
- **`requiresApproval`**: The app is registered, but macOS requires user approval in **System Settings > General > Login Items & Extensions** (or the user toggled the item off in System Settings). Call `SMAppService.openSystemSettingsLoginItems()` from an explicit Settings button so the user can re-enable it.
- **`notRegistered`**: The app is not registered or was unregistered via `try SMAppService.mainApp.unregister()`.
- **`notFound`**: Service Management cannot resolve the bundle metadata (caused by an invalid bundle structure, missing app path, or broken code signature).

Never assume `try SMAppService.mainApp.register()` results in `.enabled`. Always re-read `SMAppService.mainApp.status` on Settings open and after every toggle so Settings reflects the effective macOS state, mirroring how `crates/windows-app/src/platform/launch_at_login.rs` checks `StartupApproved\Run`. Unlike Windows, macOS does not need an installer-written login registry entry; first-run onboarding or Settings calls `SMAppService.mainApp.register()` directly.

### Detecting login startup and signed versus unsigned caveats

`SMAppService.mainApp` launches the app bundle without command-line arguments like `--startup`. To start silently in the menu bar on login while opening Welcome or Inbox on explicit user launch, inspect the launching Apple Event inside `applicationDidFinishLaunching(_:)`:

```swift
let event = NSAppleEventManager.shared().currentAppleEvent
let launchedAtLogin = event?.eventID == kAEOpenApplication
    && event?.paramDescriptor(forKeyword: keyAEPropData)?.enumCodeValue
        == UInt32(kAELaunchedAsLogInItem)
```

Also honor an explicit `--startup` CLI flag for automated lifecycle tests.

Code signing and install location constraints:

- **Unsigned builds**: `SMAppService.mainApp.register()` requires a code-signed `.app` bundle; completely unsigned builds fail registration.
- **Ad-hoc signed builds**: `codesign -s -` allows local testing, but `launchd` and Background Task Management identify items by code signature and path, so repeated local rebuilds or unsigned upgrades can reset approval to `.requiresApproval` or fail silently.
- **App Translocation**: Launching a downloaded `.app` directly from `~/Downloads` or a mounted `.dmg` causes Gatekeeper to translocate the bundle to a randomized read-only path, breaking login-item registration stability until the user drags the `.app` into `/Applications`.

## Global copy shortcut

Carbon's `RegisterEventHotKey` (`HIToolbox`) is the only macOS global hotkey API that requires neither Accessibility nor Input Monitoring privacy permissions, making it the right default for `pin-glide-mac`.

| API | Privacy permission required | Consumes keystroke | Notes for macOS 14–26 |
| --- | --- | --- | --- |
| Carbon `RegisterEventHotKey` | **None** | Yes (system dispatches `kEventHotKeyPressed`) | Works on Apple Silicon (`arm64`); blocked while Secure Event Input is active |
| `NSEvent.addGlobalMonitorForEvents(matching:)` | **Accessibility** | No (read-only copy) | Silently receives no keyboard events if Accessibility permission is not granted |
| `CGEvent.tapCreate` (`.listenOnly`) | **Input Monitoring** | No | Requires user approval and relaunch in **System Settings > Privacy & Security > Input Monitoring** |
| `CGEvent.tapCreate` (`.defaultTap`) | **Input Monitoring + Accessibility** | Yes | Highest friction; unwarranted for a single OTP-copy shortcut |

Key behaviors and edge cases for `RegisterEventHotKey`:

- **Secure Event Input**: While any app activates Secure Event Input (for example a password input field or Terminal with Secure Keyboard Entry enabled, detectable via `IsSecureEventInputEnabled()`), macOS blocks global hotkey delivery to protect keystrokes. This is expected macOS security behavior and cannot be bypassed without violating platform policy.
- **macOS 15.0–15.1 modifier restriction (reverted in 15.2)**: Early macOS 15 Sequoia releases rejected `Option`-only and `Option+Shift` hotkeys with `eventInternalErr` (`-9868`), requiring `Command` or `Control`. Apple reverted that restriction in macOS 15.2, restoring `Option` and `Option+Shift` chords. Still handle `-9868` gracefully in case a user runs macOS 15.0 or 15.1.
- **Conflict detection**: `RegisterEventHotKey` returns `eventHotKeyExistsErr` (`-9878`) for certain duplicate registrations, but macOS does not guarantee conflict errors against every system or third-party shortcut. Pair registration checks with `CopySymbolicHotKeys` (to inspect enabled macOS system shortcuts such as Spotlight, Screenshots, and Mission Control) and a curated macOS common-shortcut confirmation list (`⌘C`, `⌘V`, `⌘Q`, `⌘W`, `⌘H`, `⌘Tab`, `⌘Space`, and similar chords, paralleling `crates/windows-app/src/platform/shortcut/common.rs`).
- **Shortcut recorder UX**: Mirror Windows's atomic replacement rule (`crates/windows-app/src/platform/shortcut.rs`): temporarily pause active hotkey dispatch while the Settings recorder is focused, capture key events locally with `NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .flagsChanged])`, require at least one modifier (`⌘`, `⌃`, `⌥`, `⇧`) plus a non-modifier key, register the candidate before committing `settings.json`, and keep the prior registration intact if registration or save fails.

## Non-activating floating SMS popups and multi-display geometry

AppKit `NSPanel` and `NSScreen` provide first-class support for focusless floating SMS cards, full-screen Space overlays, work-area clamping, and click-through display identification badges.

### Floating `NSPanel` configuration

Configure each SMS popup as an `NSPanel` subclass (not `NSWindow`) so appearing, hovering, scrolling, or clicking **Copy** never activates Pin Glide or pulls focus from the user's active app ([Apple `NSPanel`](https://developer.apple.com/documentation/appkit/nspanel), [Apple `NSWindow.CollectionBehavior`](https://developer.apple.com/documentation/appkit/nswindow/collectionbehavior-swift.struct)):

```swift
final class SmsPopupPanel: NSPanel {
    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }
}
```

Apply these panel attributes before calling `orderFrontRegardless()`:

- **`styleMask`**: `[.borderless, .nonactivatingPanel]` so clicking **Copy** or **Close** delivers mouse events without activating the app.
- **`isFloatingPanel` & `hidesOnDeactivate`**: Set `isFloatingPanel = true` and `hidesOnDeactivate = false` so popups remain visible while other apps are active.
- **`level`**: `.floating` places popups above normal application windows; `.statusBar` places popups above menu-bar-level overlays as well. Use `.floating` (or `.popUpMenu` if popups must appear over Spotlight/popovers) and verify layering over native full-screen apps during prototyping.
- **`collectionBehavior`**: `[.canJoinAllSpaces, .fullScreenAuxiliary, .stationary, .ignoresCycle]` so popups appear on the current Space, float over native macOS full-screen apps, stay pinned during Mission Control/Exposé, and stay out of `Cmd+\`` window cycling.
- **Transparency and shape**: Set `isOpaque = false`, `backgroundColor = .clear`, and `hasShadow = true` (or render shadow/corner radius inside the SwiftUI or `NSVisualEffectView` / `NSGlassEffectView` content view), avoiding Windows's `CreateRoundRectRgn` clip-region workaround.

### Multi-display work areas, numbering, and identification overlays

`NSScreen` exposes the geometry needed to reproduce `crates/windows-app/src/platform/displays.rs` ([Apple `NSScreen`](https://developer.apple.com/documentation/appkit/nsscreen)):

- **Coordinate system and primary screen**: macOS global screen coordinates put `(0, 0)` at the **bottom-left** of the primary screen (`NSScreen.screens.first`, the display holding the menu bar), with Y increasing upward. To match Windows's deterministic numbering (primary display = `1`, then extended displays left-to-right and top-to-bottom), identify the primary screen by `screen.frame.origin == .zero` (or `NSScreen.screens.first`), then sort remaining displays by `(frame.minX, -frame.maxY, displayID)` where `displayID` comes from `screen.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? CGDirectDisplayID`.
- **Work area and notch handling**: `NSScreen.visibleFrame` already excludes the menu bar, the Dock (bottom, left, or right), and the MacBook camera housing when the menu bar occupies the notch band. If placing any UI near the top edge in full-screen contexts, also check `NSScreen.safeAreaInsets`, `auxiliaryTopLeftArea`, and `auxiliaryTopRightArea` (macOS 12+).
- **Display change handling**: Observe `NSApplication.didChangeScreenParametersNotification` on `NotificationCenter.default` ([Apple `didChangeScreenParametersNotification`](https://developer.apple.com/documentation/appkit/nsapplication/didchangescreenparametersnotification)). The notification carries no `userInfo`; re-read `NSScreen.screens`, recompute numbered displays, keep the user's saved display number intact if temporarily unavailable, and reflow visible popups onto Display 1 if their assigned display disappears.
- **Display identification overlays**: Reproduce `crates/windows-app/src/platform/displays/identify.rs` with one borderless, transparent `NSPanel` per active screen with `ignoresMouseEvents = true`, `styleMask = [.borderless, .nonactivatingPanel]`, `level = .statusBar`, and `collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .stationary, .ignoresCycle]`, positioned `48 pt` from the bottom-left corner of each screen's `visibleFrame`.

## System lifecycle, network, clipboard, and localization

Every background observer in `crates/windows-app/src/platform/` maps to a macOS system notification or framework, with important privacy and API-stability constraints on screen lock, clipboard reads, and runtime language switching.

### Screen lock/unlock and Fast User Switching

macOS has no formal public AppKit notification specifically for screen lock and unlock. Standard macOS apps combine three signals:

- **Screen lock/unlock notifications**: Observe `com.apple.screenIsLocked` and `com.apple.screenIsUnlocked` on `DistributedNotificationCenter.default()` ([Apple `DistributedNotificationCenter`](https://developer.apple.com/documentation/foundation/distributednotificationcenter)).
- **Initial lock-state query**: Read `CGSessionCopyCurrentDictionary()` and check `"CGSSessionScreenIsLocked"` (`Bool` / `Int` equal to `1`) at startup and before revealing buffered popups or executing a shortcut copy.
- **Fast User Switching and display sleep**: Also observe `NSWorkspace.sessionDidResignActiveNotification`, `NSWorkspace.sessionDidBecomeActiveNotification`, `NSWorkspace.screensDidSleepNotification`, and `NSWorkspace.screensDidWakeNotification` on `NSWorkspace.shared.notificationCenter`.

Because `com.apple.screenIsLocked`, `com.apple.screenIsUnlocked`, and `"CGSSessionScreenIsLocked"` are undocumented SPI behaviors rather than guaranteed public contracts, keep Windows's fail-closed design (`crates/windows-app/src/platform/session.rs`): treat unknown or unreadable session state as locked, clear visible SMS panels immediately on lock or session resign, and re-verify lock notifications against each new macOS release.

### Sleep/wake and network connectivity

- **Sleep and wake**: Register observers for `NSWorkspace.willSleepNotification` and `NSWorkspace.didWakeNotification` on `NSWorkspace.shared.notificationCenter` (not `NotificationCenter.default`), forwarding transitions directly to `receiver-core`'s `ConnectivitySource.set_suspended(true)` and `set_suspended(false)` ([Apple `willSleepNotification`](https://developer.apple.com/documentation/appkit/nsworkspace/willsleepnotification), [Apple `didWakeNotification`](https://developer.apple.com/documentation/appkit/nsworkspace/didwakenotification)).
- **Network reachability**: Run `Network.framework`'s `NWPathMonitor` on a serial background `DispatchQueue` ([Apple `NWPathMonitor`](https://developer.apple.com/documentation/network/nwpathmonitor)). Trigger `ConnectivitySource.improved()` when `path.status` transitions to `.satisfied` or when the active interface changes (for example switching between Wi-Fi and Ethernet), letting `receiver-core` probe or replace its Delivery WebSocket.

### Clipboard writes and macOS 15.4+ pasteboard privacy

Write OTPs to `NSPasteboard.general` using `clearContents()` followed by `setString(code, forType: .string)` ([Apple `NSPasteboard`](https://developer.apple.com/documentation/appkit/nspasteboard)). Optionally tagging OTP writes with `org.nspasteboard.TransientType` or `org.nspasteboard.ConcealedType` tells third-party clipboard history managers to exclude one-time codes, though this should be weighed against users who expect OTPs in their clipboard manager.

Starting in macOS 15.4, Apple introduced `NSPasteboard.AccessBehavior` and per-app pasteboard read controls in System Settings ([Apple `NSPasteboard.AccessBehavior`](https://developer.apple.com/documentation/appkit/nspasteboard/accessbehavior-swift.enum)). Programmatic **writes** (Pin Glide copying an OTP via popup button or global hotkey) do not trigger privacy prompts; only programmatic **reads** without a user-originated paste event can prompt. Production Pin Glide never needs to read the general pasteboard, so runtime OTP copying is unaffected; automated integration tests that verify clipboard output should account for this behavior or run with a test pasteboard / capture hook.

### Runtime English and Simplified Chinese switching versus macOS per-app language

macOS supports native per-app language selection in **System Settings > General > Language & Region** (stored under `AppleLanguages` in the app's `UserDefaults` domain), backed by Xcode String Catalogs (`.xcstrings`) containing `en` and `zh-Hans` resources. Apple advises apps to rely on this system setting, which applies cleanly across both SwiftUI and AppKit after relaunch.

If `pin-glide-mac` maintains parity with Windows's in-app `System / English / 简体中文` switcher in Settings without requiring a restart:

- **SwiftUI views**: Inject `.environment(\.locale, resolvedLocale)` at each scene and `NSHostingView` root; `Text("key")` (`LocalizedStringKey`) and `LocalizedStringResource(key, locale: resolvedLocale)` re-render immediately on language change. Avoid passing pre-evaluated raw `String` values into `Text(value)`.
- **AppKit surfaces**: `NSStatusItem` tooltips, `NSMenu` items, window titles, and standard menu bar items do not observe SwiftUI's environment locale. Load strings for those surfaces from the matching `.lproj` bundle (`Bundle(path: Bundle.main.path(forResource: langCode, ofType: "lproj")!)`) and refresh menus and tooltips immediately when the language preference changes.
- **Interaction with macOS per-app language**: When `settings.json` is set to `system`, resolve from `Locale.preferredLanguages` (which automatically honors macOS's per-app language override). Explicit `english` or `chinese` overrides `Locale.preferredLanguages` inside the app without mutating `UserDefaults`'s `AppleLanguages` key.

## CI, packaging, signing, notarization, and Gatekeeper for GitHub Releases

Direct GitHub Release distribution on modern macOS requires Apple Silicon CI runners, a stapled UDIF `.dmg`, optional Developer ID signing and notarization, and clear user guidance for unsigned development builds under macOS 15+ Gatekeeper.

### GitHub-hosted Apple Silicon runners (verified December 2026)

GitHub retired `macos-14` Sonoma arm64 runners on November 2, 2026 ([`actions/runner-images#13518`](https://github.com/actions/runner-images/issues/13518)). Current GitHub-hosted Apple Silicon runners and specifications ([GitHub-hosted runners reference](https://docs.github.com/en/actions/reference/runners/github-hosted-runners), [`actions/runner-images` README](https://github.com/actions/runner-images/blob/main/README.md)):

| Workflow label | Hardware (standard public & private) | OS version (Dec 2026) | Preinstalled Xcode / SDKs | Lifecycle status |
| --- | --- | --- | --- | --- |
| `macos-15` | 3 vCPU (M1), 7 GB RAM, 14 GB SSD (`arm64`) | macOS 15.8.3 | Xcode 16.4 (default, macOS 15.5 SDK), Xcode 16.0–16.3, Xcode 26.0.1–26.3 (macOS 26.0–26.2 SDKs) | GA; deprecation begins Aug 2, 2027, unsupported Nov 29, 2027 ([`#15456`](https://github.com/actions/runner-images/issues/15456)) |
| `macos-26` / `macos-latest` | 3 vCPU (M1), 7 GB RAM, 14 GB SSD (`arm64`) | macOS 26.7.3 | Xcode 26.6 (default, macOS 26.5 SDK), Xcode 26.0.1–26.5 | Current GA default |
| `xcode-27` | 3 vCPU (M1), 7 GB RAM, 14 GB SSD (`arm64`) | Apple Silicon (`arm64`) | Xcode 27 GA | GA ([`#15397`](https://github.com/actions/runner-images/issues/15397)) |

All three images preinstall Rust/Cargo, `hdiutil`, `codesign`, `xcrun notarytool`, `xcrun stapler`, `syspolicy_check`, `spctl`, Homebrew, and GitHub CLI (`gh`). GitHub notes that `arm64` macOS runners have no static hardware UDID, which does not affect Developer ID distribution certificates or Developer ID provisioning profiles (only device-locked development profiles). Pin workflows to an explicit label (`macos-26` or `macos-15`) rather than `macos-latest` so Xcode SDK upgrades are deliberate.

### Container format comparison: `.dmg` versus `.pkg` versus `.zip`

| Format | Creation tool in CI | Signing certificate required | Supports `xcrun stapler staple` | End-user UX & caveats |
| --- | --- | --- | --- | --- |
| **UDIF `.dmg` (recommended)** | `hdiutil create` (built-in) or `create-dmg` | Developer ID Application only (signs `.app` and `.dmg`) | **Yes** (staple `.app` and `.dmg`) | Familiar drag-to-`/Applications` install, no admin password prompt, avoids App Translocation once dragged to `/Applications` |
| Flat `.pkg` | `pkgbuild` + `productbuild` | Developer ID Application (`.app`) **plus** Developer ID Installer (`.pkg`) | **Yes** | Prompts for installer wizard and admin credentials; harder to uninstall cleanly; suited for MDM rather than consumer GitHub Releases |
| `.zip` | `ditto -c -k --sequesterRsrc --keepParent` | Developer ID Application (`.app`) | **No** (must staple `.app` first, then re-zip) | Users launching directly from `~/Downloads` trigger App Translocation, breaking `SMAppService` login-item path stability |

Primary reference: [Apple Customizing the Notarization Workflow](https://developer.apple.com/documentation/security/customizing-the-notarization-workflow).

### Developer ID signing, notarization, stapling, and verification pipeline

To mirror `pin-glide-windows`'s optional signing model (`packaging/windows/README.md`), configure signing credentials strictly inside the `production` GitHub Environment (fail if partially configured; fall back to unsigned packaging only when all signing secrets are absent and never on a signing failure):

1. **Import signing identity into a temporary CI keychain**: Decode the base64 Developer ID Application `.p12` into a newly created keychain (`security create-keychain`), unlock it, import with `security import`, and run `security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k keychain_password build.keychain-db` so `codesign` never blocks waiting for a GUI prompt. If using Data Protection Keychain, embed the Developer ID provisioning profile at `Pin Glide.app/Contents/embedded.provisionprofile`.
2. **Sign inside-out with Hardened Runtime and secure timestamp**: Sign every nested library, framework, or helper Mach-O binary first, then sign the `.app` bundle with `codesign --force --options runtime --timestamp --sign "Developer ID Application: Your Team (your_team_id)"` (adding `--entitlements` if entitlements are present). Verify with `codesign --verify --deep --strict --verbose=2`.
3. **Package and sign the `.dmg`**: Create a read-only UDIF disk image (`hdiutil create -fs HFS+ -format UDZO` or APFS UDIF) containing `Pin Glide.app` and an `/Applications` symlink, verify integrity with `hdiutil verify`, and sign the `.dmg` with the same Developer ID Application identity and `--timestamp`.
4. **Notarize with `xcrun notarytool`**: Submit the `.dmg` via `xcrun notarytool submit Pin-Glide-arm64.dmg --key auth_key.p8 --key-id your_key_id --issuer your_issuer_id --wait` (App Store Connect API keys are preferred for CI over Apple ID + app-specific passwords). Apple's notary service accepts `.dmg`, `.pkg`, and `.zip`, generates tickets for both the `.dmg` and the nested `.app`, completes most submissions within 5 to 15 minutes, and enforces a 75-notarizations-per-day quota ([Apple Notarizing macOS Software](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution), [Apple Customizing the Notarization Workflow](https://developer.apple.com/documentation/security/customizing-the-notarization-workflow)).
5. **Staple and verify**: Run `xcrun stapler staple Pin-Glide-arm64.dmg` (and optionally staple `Pin Glide.app` prior to final packaging if also shipping a `.zip` archive), then validate with `xcrun stapler validate`, `syspolicy_check distribution Pin Glide.app`, and `spctl --assess --type execute --verbose=4 Pin Glide.app` (note that macOS 15 deprecated `spctl` policy-mutation flags like `--global-disable`, while retaining `--assess`).

### Gatekeeper behavior for unsigned downloaded builds on macOS 15 and macOS 26

When a user downloads an unsigned or ad-hoc signed `.dmg` or `.zip` from GitHub Releases in a browser, macOS attaches the `com.apple.quarantine` extended attribute. On macOS 15 Sequoia and macOS 26 Tahoe:

- **Control-click -> Open bypass is gone**: macOS 15 removed the legacy Finder Control-click -> Open override for unsigned and unnotarized apps. Double-clicking or Control-clicking a quarantined unsigned app displays a blocking Gatekeeper alert stating that Apple could not verify the app is free of malware, offering only **Done** or **Move to Trash**.
- **Required manual override**: To launch an unsigned development build, the user must drag `Pin Glide.app` into `/Applications`, attempt to open it once, open **System Settings > Privacy & Security**, scroll to the security section, click **Open Anyway**, and authenticate (or clear quarantine in Terminal with `xattr -dr com.apple.quarantine "/Applications/Pin Glide.app"`).
- **App Translocation hazard**: Running a quarantined `.app` directly from `~/Downloads` or a mounted `.dmg` without moving it via Finder into `/Applications` triggers App Translocation, executing the binary from a randomized read-only path and breaking `SMAppService.mainApp` stability.

Unsigned GitHub Release or Actions artifacts therefore work for developer testing with explicit documentation, while public end-user releases require Developer ID signing, notarization, and stapling for frictionless launch.
