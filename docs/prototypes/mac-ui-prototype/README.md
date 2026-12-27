# Pin Glide macOS UI Prototype (Approved Reference — Issue #153)

This throwaway interactive HTML prototype captures the approved visual design,
layout metrics, materials, motion, and bilingual copy for `pin-glide-mac` from
[[mac] Prototype and approve macOS UI visuals and interactions](https://github.com/BuddyLabsCo/pin-glide-windows/issues/153).

## Approved design

- **Standard windows, Menu Bar, controls & display overlays**: Variant A
  (`Mac Native Calm` — HIG Classic), with fixed-height Main window (scrollable
  device list + auto-reveal on expand/error) and dynamic-height Settings window
  (smooth height transition with transient scrollbars suppressed until settled).
- **Floating SMS popups (`NSPanel`)**: Variant B (`Liquid Glass Floating`),
  concentric `22 pt` glass surface, top-right downward stacking (max 5), tinted
  inner OTP capsule with brand-teal pill `Copy code` button, hover `×`, and
  smooth downward height expansion on AI extraction completion.
- **Menu Bar & Main titlebar**: No readiness status indicator, dot, or status
  row; clean Menu Bar `NSMenu` (`Open Pin Glide`, `Settings… ⌘,` [disabled while
  `Unregistered`], separator, `Quit Pin Glide ⌘Q`).
- **App Icon**: Standard `AppIcon.appiconset` generated from the existing
  original `app-icon.png`.

## How to run

Open [`index.html`](index.html) directly in any modern browser (zero build step
and zero external dependencies; original `app-icon.png` is embedded inline).
