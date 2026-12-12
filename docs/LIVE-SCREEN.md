# Rustudio iOS: live screen frames for MCP

Implementation of live screen vision: an MCP tool that returns a **fresh frame
of the live iPhone screen as an image** the AI can look at. The code is
`tools/ios/Sources/LiveFrameBridge.swift`, its Rust side is
`crates/rustudio-core/src/ios_ffi.rs`, and the tools are in `src/mcp/tools.rs`
and `src/mcp/exec.rs`. The recording recorder it sits beside is in
[RECORDING.md](RECORDING.md); MCP while Rustudio is in the background is in
[MCP-BACKGROUND.md](MCP-BACKGROUND.md).

## Status: compiled in CI, not run on a device

- **Compiled.** Job `150738302440` on `1f59390` (Xcode 27.2, iPhoneOS 27.2
  SDK) built the IPA with the capture session, the scope, the background
  handling and the suspended MCP pump, and its check read back
  `ScreenCaptureKit (…, weak)`, `RustudioLiveScreenBridge symbols`, the four
  `_rustudio_ios_live_*` entry points, `platform IOS`, `minos 15.0`,
  `sdk 27.x`, and the built plist's `screen-capture` background mode. The
  same job compiled the Rust iOS static library, so `ios_ffi.rs`,
  `native_loop.rs`'s wake, `mcp/mod.rs`'s gate and suspend, and the iOS arms
  of the MCP tools built too.
- **Compiled before it.** Job `150669218790` on `0b4a238` built the first
  frame bridge (no session, no scope), and its check read back the same
  bridge class and entry points.
- **One build before those failed.** Job `150658158815` on `dd008ad` built no
  IPA: the file set `SCStreamConfiguration.minimumFrameInterval`, which Apple
  lists for macOS and Mac Catalyst and **not** for iOS, and that job's pipe to
  `tee` hid the compiler's message. The line is gone (the frame is kept as a
  sample buffer instead) and the build step now uses `set -o pipefail`, so a
  failed build reports the compiler's own error.
- **Not run:** no frame has been captured on a phone, no suspend or resume has
  been observed. Everything below about behaviour at runtime is Apple's
  documented behaviour or read from the source, not a measurement, and it says
  so where it matters.
- **Not compiled yet:** the test modules (`native_loop`'s `redraw_asked`
  tests, `tools.rs`'s allowlist test, `ios_ffi`'s error tests) and the
  desktop, Android and Web arms of the tools are built by `ci.yml`, which
  runs for pull requests and `main` pushes, not for this branch. That is the
  next check to run.

## The API, and why it is a stream

- ScreenCaptureKit is listed for **iOS 27.0** and later; the deployment target is
  iOS 15, so every use is behind `@available(iOS 27.0, *)` and each C entry
  point checks `#available` first.
- **`SCScreenshotManager` is not available on iOS.** Apple lists it for macOS
  14.0 and Mac Catalyst 18.2 only, and not for iOS, so there is no one-shot
  "capture this frame" call. A frame therefore comes from a running
  `SCStream`.
- What iOS 27 does provide, and is used here:
  `SCContentSharingPicker` (iOS 27.0), `presentForCurrentApplication()`,
  `present()`, `SCStreamOutput` (iOS 27.0+), `SCStreamOutputType.screen`
  (iOS 27.0+), `SCStream.addStreamOutput(_:type:sampleHandlerQueue:)`
  (iOS 27.0+), `SCStreamFrameInfo.status` and `SCFrameStatus` (iOS 27.0+). A
  frame is only stored when its status is `.complete`; `.idle` means the screen
  didn't change and no sample is sent for it.

## The capture session

One selection, one picker:

- `RustudioLiveScreenBridge.start(scope:)` is **idempotent**. In `picking`,
  `starting` and `streaming` it answers `0` and presents nothing; a second
  `screen_capture_start` cannot open a second picker.
- The `SCContentFilter` the picker returns is **kept for the session**
  (`filterKept` in the status). The stream is rebuilt from it by
  `beginCapture(_:scope:reason:)` on every path that isn't a new person's
  choice: returning from the background, retrying after a stream failure,
  retrying after `start()` failed. Apple's sample rebuilds streams from one
  filter the same way.
- Only `stop()` **forgets** the filter: it clears the stream, the frame and the
  selection, so the next `screen_capture_start` presents Apple's picker again.
  That is a new session, and `session` counts it.
- A **scope mismatch is refused** (`kLiveScreenScopeMismatch`, 7): a running
  session keeps its scope, and changing it needs `stop` first. App capture is
  never silently widened to the whole display.
- A failure keeps the selection (`state` `failed`, `filterKept` true): the next
  `start` retries with the kept filter instead of asking the person again.
  `stop` still ends the session from there.
- Every transition is logged: `lastTransition`/`transitionAgeMs` in the status
  JSON, and an `NSLog` line
  `[RustudioLiveScreen] session=… state=… scope=… background=… pickers=… text`
  for the sequence, including why the picker was presented
  (`lastPickerReason`: `no selection for this session`, `suspended without a
  selection`, …).

## Scope: what a frame shows

- `scope: "app"` (the default) is the in-app picker,
  `presentForCurrentApplication()`, the one the gameplay recorder already uses:
  Apple's iOS guide says it "limits the picker to windows and layers owned by
  the running app". A frame shows **the live Rustudio screen** — ribbon, panels,
  Output, the 3D view, in Play too — and **never another app's screen**.
- `scope: "display"` is the full-display picker, `present()`, which captures
  **the whole iPhone screen**: Rustudio, Minis, and anything else on it. That is
  a wider privacy meaning, and it is opt-in per session: the tool says so, and
  the first call needs the `screen-capture` background mode the app declares
  (see [MCP-BACKGROUND.md](MCP-BACKGROUND.md)).
- A running session keeps its scope; a scope change needs a stop. Nothing widens
  from app to display without a new, deliberate call.
- Rustudio still does not claim `com.apple.developer.persistent-content-capture`
  (Apple's entitlement for apps whose main function is capturing the screen,
  such as VNC clients). That is a separate decision, and it is not a bug here.

## Flow

1. `screen_capture_start` → `rustudio_ios_live_start(scope)` →
   `start(scope:)`. **The person's choice is the permission**; nothing is
   captured before it, and no permission UI is bypassed. Only when the session
   has no kept selection does it present the picker on the main queue
   (`presentForCurrentApplication()` for app, `present()` for display).
2. `contentSharingPicker(_:didUpdateWith:for:)` hands back an
   `SCContentFilter`; the bridge keeps it and starts the stream.
3. `SCStream(filter:configuration:delegate:)` with `capturesAudio = false`,
   plus `try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue:)`,
   then `startCapture`. `minimumFrameInterval` and `captureResolution` are
   **macOS and Mac Catalyst only** — Apple's pages list no iOS for them — so
   the rate and size stay the system's defaults.
4. Each complete frame is kept as its **sample buffer**, not as an image: only
   the latest one is held (the one before is released), so a stream at the
   display's rate costs no JPEG work. `screen_capture` makes the JPEG when it
   is asked (at most 1280 wide, quality 0.7 — the cap `screenshot` applies),
   and its size and age come with it.
5. `screen_capture` returns it as an MCP **image content item** (base64 JPEG)
   plus a text item with the size and age. `screen_capture_status` returns the
   state without the image and without encoding anything.

The base64 is made in Swift and travels as a `strdup`'d JSON string freed by
`rustudio_ios_free_str`, so there is one ownership rule, the same one the rest
of the bridge uses; Rust never copies the image again.

## Freshness, and what "no frame" means

- ScreenCaptureKit sends a frame **when the screen changes**. A still screen
  therefore keeps the frame it last showed, and that frame is still what the
  screen displays; `ageMs` says how long ago it arrived, and the tool's note
  says so when the age is over 2 s.
- No frame is ever invented or reused across runs: the stored frame is cleared
  by `stop`, by a failure, and by backgrounding (the display-scope stream
  keeps running, so the next frame is the next change on screen, not the one
  from before). `screen_capture` then returns an **error saying which state**
  the stream is in (off, picker open, starting, suspended, failed, or an SDK
  without ScreenCaptureKit) — never a path, never a stale picture passed off
  as live.
- Only a `streaming` stream serves a frame: `frameJSON()` answers the status
  alone in every other state, so `starting`, `suspended` and `failed` can't
  hand back an old one.

## Background and foreground

- `appDidEnterBackground()` keeps the **state machine** honest:
  - `app` scope: the stream is stopped, the filter kept, `state` `suspended`
    and the frame cleared. Apple's in-app capture has nothing to show while
    Rustudio's window isn't on screen, so this is deliberate, not a bug.
  - `display` scope: the stream is kept (Apple's sample: the
    `screen-capture` background mode is what lets a full-display stream keep
    running while the app isn't frontmost) and only the stored frame is
    cleared.
  - `picking`: the picker is dismissed (`state` `idle`), because UIKit shows
    Apple's picker only from the foreground app.
- `stream(_:didStopWithError:)` while `background`: `state` `suspended`, the
  filter kept, and the error kept for `screen_capture_status`; outside the
  background it is `failed` with the same kept filter.
- `willEnterForegroundNotification` → `appWillEnterForeground()`: `suspended`
  rebuilds from the kept filter with **no picker**; `idle` goes idle; a
  `streaming` or `picking` session is left alone. A foreground that fails
  lands in `failed` (selection kept).
- A `display`-scope session that iOS killed with the process has no kept
  filter: the next start presents the picker, which is a new session.

## MCP tools

All four are in the `read` group (they change nothing in the place, and the
person's picker is the consent, so there is no write confirmation):

| tool | what it does |
| --- | --- |
| `screen_capture_start` | turns the session on; presents Apple's picker only when there is no kept selection; returns the state |
| `screen_capture` | the latest frame as an image, with size, `ageMs` and session |
| `screen_capture_stop` | ends the session, stops the stream, forgets the selection and the frame |
| `screen_capture_status` | state, scope, background, `filterKept`, session, `pickerPresentations`, frames, size, age, transition, error — no image |

`screen_capture_start` takes `scope` (`app` by default, `display` as the
deliberate whole-screen choice). It is idempotent for the whole session: the
second call says "already on … no picker was shown", and the only picker a
person sees is the first one of a session.

They are listed **only in the iOS app** (`available_on_target`): every other
target has no bridge, and a call there answers with that reason instead of
pretending. They are also in `tools::background_safe`: a frame comes from
Swift's stream, not from the wgpu view, so it answers while Rustudio is
suspended ([MCP-BACKGROUND.md](MCP-BACKGROUND.md)). `screenshot` (the 3D view,
PNG) is unchanged and is **not** background-safe.

## Configuration

`tools/ios/Info.plist` declares `NSScreenCaptureUsageDescription`, which the
framework requires for both this and recording, and `UIBackgroundModes` =
`screen-capture`, the mode Apple's "Capturing screen content on iOS" sample
declares so a full-display stream keeps running while the app isn't
frontmost. It is used only while a `display`-scope session runs. No
entitlement, no microphone key, no audio background mode, and no
`com.apple.developer.persistent-content-capture`.

## Files changed

- `tools/ios/Sources/LiveFrameBridge.swift`: the session state machine
  (`idle`, `picking`, `starting`, `streaming`, `suspended`, `failed`), the
  kept `SCContentFilter`, the scope (`app` / `display`), the idempotent start,
  the rebuilds after background and failure, the picker observer, the frame
  handler and the four C entry points, with a compatibility branch for SDKs
  without ScreenCaptureKit.
- `crates/rustudio-core/src/ios_ffi.rs`: declarations, `LiveScreenError`
  (codes 0, 1, 2, 4, 5, 6, 7 and the messages the editor shows),
  `live_screen_start(scope)`, `live_screen_stop`, `live_screen_status`,
  `live_screen_frame`, and tests.
- `src/mcp/tools.rs`: the four tools (hidden off iOS), their scope and
  session descriptions, `BACKGROUND_SAFE` / `background_safe`, tests.
- `src/mcp/exec.rs`: `mcp_screen_frames` (iOS), the state notes, and a clear
  refusal elsewhere.
- `src/mcp/mod.rs`: `mcp_gate` refusing a tool that needs the window while
  iOS has the app suspended, and `mcp_suspend` failing the calls in flight.
- `.github/workflows/ios-recording.yml`: asserts this file's symbols too,
  reads `otool -lv` so its own `platform IOS` check can pass, and checks the
  built plist's `screen-capture` background mode.
- `tools/ios/Info.plist` + `src/native_loop.rs`, `src/app.rs`: the
  background mode and the suspended MCP pump — see
  [MCP-BACKGROUND.md](MCP-BACKGROUND.md).

## What was verified, and how

Verified against Apple's documentation (2026): the iOS 27.0 availability of
`SCContentSharingPicker`, `SCStreamOutput`, `SCStreamOutputType.screen`,
`SCStreamFrameInfo`, `SCFrameStatus` and `addStreamOutput`; that
`SCStreamConfiguration.capturesAudio`, `width` and `height` are iOS 27.0; that
its `minimumFrameInterval` (Catalyst 18.2, macOS 12.3) and `captureResolution`
(Catalyst 18.2, macOS 14.0) are **not** iOS; that `SCScreenshotManager` is
macOS 14.0 / Mac Catalyst 18.2 and **not** iOS; the iOS guide's split between
`present()` for full-display capture and `presentForCurrentApplication()` for
in-app capture; and the sample's `screen-capture` background mode for a
full-display stream.

Verified by CI: job `150738302440` on `1f59390` compiled the file against
the iPhoneOS 27.2 SDK with the session, scope and background code, linked
`ScreenCaptureKit` weakly, carried its class and all four C entry points
into the IPA, and read the `screen-capture` background mode from the built
plist. Job `150669218790` on `0b4a238` had built the first bridge the same
way.

Verified from the source: the repeated-picker cause and the fix (see "The
capture session"), the state transitions, the frame rule, and the tool wiring.

Not verified: any runtime behaviour — the picker, the first frame, the JPEG,
the shape of a still screen, background survival, battery cost — and the test
modules and desktop, Android and Web arms that await `ci.yml`. That needs the
phone and that run.

## Limitations

- iOS 27 and later only; the app still runs on iOS 15.
- `app` scope shows Rustudio's own screen, not other apps. `display` scope
  shows everything, with the wider privacy meaning, and is opt-in.
- The person must pick in system UI; no MCP tool can capture silently, and no
  choice is permanent.
- Frames arrive on change, so a still screen re-sends the same picture with its
  age.
- No audio.
- `app`: stops while the app is in the background (the selection is kept).
  `display`: keeps running in the background only while the `screen-capture`
  mode is honoured; a suspended app still answers no `screen_capture`.
- A frame is a JPEG of at most 1280 wide: enough to read a game screen, not to
  read small text.
- Recording and live frames both present the same system picker; run one at a
  time. This is untested on a device, so treat a mixed run as unsupported
  rather than as working.

## Still to do

1. ~~Build the iOS app with the `xcode-27` workflow.~~ Done: job
   `150669218790` built the first bridge, and job `150738302440` built the
   session, scope, background and pump code and checked the plist's
   `screen-capture` mode.
2. Install that IPA on the iPhone 15 Pro (iOS 27.0.1), call
   `screen_capture_start`, pick the window, then `screen_capture`, and confirm
   the image is the screen.
3. The session and background steps in
   [MCP-BACKGROUND.md](MCP-BACKGROUND.md), "What the phone test has to show":
   one picker per session, the app and display scopes in the background, the
   refused tools, a call in flight across a suspend, and the return.
4. Run `ci.yml` (a pull request or a `main` push) for the desktop, Android and
   Web arms of the Rust tools.
5. Only if a watching loop is wanted: Level 2, repeated observation (a frame
   every N seconds while Play runs), which needs a scheduler on top of these
   tools and nothing new below them.
