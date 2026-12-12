# Rustudio iOS: live screen frames for MCP

Implementation of live screen vision: an MCP tool that returns a **fresh frame
of the live iPhone screen as an image** the AI can look at. The code is
`tools/ios/Sources/LiveFrameBridge.swift`, its Rust side is
`crates/rustudio-core/src/ios_ffi.rs`, and the tools are in `src/mcp/tools.rs`
and `src/mcp/exec.rs`. The recording recorder it sits beside is in
[RECORDING.md](RECORDING.md).

## Status: compiled in CI, not run on a device

- **Compiled.** Job `150669218790` on `0b4a238` (Xcode 27.2, iPhoneOS 27.2 SDK)
  built `rustudio-0.11.0-ios.ipa`, and its check read back
  `ScreenCaptureKit (…, weak)`, `RustudioLiveScreenBridge symbols: 8`, the four
  `_rustudio_ios_live_*` entry points, `platform IOS`, `minos 15.0` and
  `sdk 27.2`. The same job compiled the Rust iOS static library, so
  `ios_ffi.rs` and the iOS arm of the MCP tools built too.
- **One build before it failed.** Job `150658158815` on `dd008ad` built no IPA:
  the file set `SCStreamConfiguration.minimumFrameInterval`, which Apple lists
  for macOS and Mac Catalyst and **not** for iOS, and that job's pipe to `tee`
  hid the compiler's message. The line is gone (the frame is kept as a sample
  buffer instead) and the build step now uses `set -o pipefail`, so a failed
  build reports the compiler's own error.
- **Not run:** no frame has been captured on a phone. Everything below about
  behaviour at runtime is Apple's documented behaviour, not a measurement, and
  it says so where it matters.
- **Not compiled here:** the desktop, Android and Web arms of the tools (the
  refusal arm, the tool list filtering and the test) are built by `ci.yml`,
  which runs for pull requests and `main` pushes, not for this branch. That is
  the next check to run.

## The API, and why it is a stream

- ScreenCaptureKit is listed for **iOS 27.0** and later; the deployment target is
  iOS 15, so every use is behind `@available(iOS 27.0, *)` and each C entry
  point checks `#available` first.
- **`SCScreenshotManager` is not available on iOS.** Apple lists it for macOS
  14.0 and Mac Catalyst 18.2 only, and not for iOS, so there is no one-shot
  "capture this frame" call. A frame therefore comes from a running
  `SCStream`.
- What iOS 27 does provide, and is used here:
  `SCStreamOutput` (iOS 27.0+), `SCStreamOutputType.screen` (iOS 27.0+),
  `SCStream.addStreamOutput(_:type:sampleHandlerQueue:)` (iOS 27.0+),
  `SCStreamFrameInfo.status` and `SCFrameStatus` (iOS 27.0+). A frame is only
  stored when its status is `.complete`; `.idle` means the screen didn't
  change and no sample is sent for it.

## What a frame shows

This is the boundary that matters most, so it is stated plainly:

- The picker is `SCContentSharingPicker.shared.presentForCurrentApplication()`,
  the **in-app** one the gameplay recorder already uses: Apple's iOS guide says
  it "limits the picker to windows and layers owned by the running app".
- So a frame shows **the live Rustudio screen** — ribbon, panels, Output, and
  the 3D view, in Play too — and **never another app's screen**.
- Seeing the whole device takes the full-display picker (`present()`), the
  `screen-capture` `UIBackgroundModes` value so the stream survives
  backgrounding, and, for persistent access, Apple's
  `com.apple.developer.persistent-content-capture` entitlement. Rustudio claims
  none of the three, as it does not for recording ([RECORDING.md](RECORDING.md),
  "Required configuration"). That is a separate decision, not a bug here.

## Flow

1. `screen_capture_start` → `rustudio_ios_live_start` → the bridge presents the
   system picker on the main queue. **The person's choice is the permission**;
   nothing is captured before it, and no permission UI is bypassed.
2. `contentSharingPicker(_:didUpdateWith:for:)` hands back an `SCContentFilter`.
3. `SCStream(filter:configuration:delegate:)` with `capturesAudio = false`, plus
   `try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue:)`, then
   `startCapture`. `minimumFrameInterval` and `captureResolution` are **macOS
   and Mac Catalyst only** — Apple's pages list no iOS for them — so the rate
   and size stay the system's defaults.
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
- No frame is ever invented or reused across runs: stopping, failing, or the app
  entering the background clears the stored frame. `screen_capture` then
  returns an **error saying which state** the stream is in (off, picker open,
  starting, failed, or an SDK without ScreenCaptureKit) — never a path, never a
  stale picture passed off as live.
- The app entering the background stops the stream, as the recorder does: an
  in-app capture has nothing to show while Rustudio isn't on screen.

## MCP tools

All four are in the `read` group (they change nothing in the place, and the
person's picker is the consent, so there is no write confirmation):

| tool | what it does |
| --- | --- |
| `screen_capture_start` | presents Apple's picker; returns the state |
| `screen_capture` | the latest frame as an image, with size and age |
| `screen_capture_stop` | stops the stream and forgets the frame |
| `screen_capture_status` | state, frames, size, age, error — no image |

They are listed **only in the iOS app** (`available_on_target`): every other
target has no bridge, and a call there answers with that reason instead of
pretending. `screenshot` (the 3D view, PNG) is unchanged.

## Configuration

`tools/ios/Info.plist` already declares `NSScreenCaptureUsageDescription`, which
the framework requires for both this and recording. No entitlement, no
microphone key, no `UIBackgroundModes`.

## Files changed

- `tools/ios/Sources/LiveFrameBridge.swift` (new): the stream, the frame
  handler, the picker observer and the four C entry points, with a
  compatibility branch for SDKs without ScreenCaptureKit.
- `crates/rustudio-core/src/ios_ffi.rs`: declarations, `LiveScreenError`
  (codes 0, 1, 2, 4, 5 and the messages the editor shows), `live_screen_start`,
  `live_screen_stop`, `live_screen_status`, `live_screen_frame`, and tests.
- `src/mcp/tools.rs`: the four tools, hidden off iOS.
- `src/mcp/exec.rs`: `mcp_screen_frames` (iOS) and a clear refusal elsewhere.
- `.github/workflows/ios-recording.yml`: asserts this file's symbols too, and
  reads `otool -lv` so its own `platform IOS` check can pass.

## What was verified, and how

Verified against Apple's documentation (2026): the iOS 27.0 availability of
`SCContentSharingPicker`, `SCStreamOutput`, `SCStreamOutputType.screen`,
`SCStreamFrameInfo`, `SCFrameStatus` and `addStreamOutput`; that
`SCStreamConfiguration.capturesAudio`, `width` and `height` are iOS 27.0; that
its `minimumFrameInterval` (Catalyst 18.2, macOS 12.3) and `captureResolution`
(Catalyst 18.2, macOS 14.0) are **not** iOS; that `SCScreenshotManager` is
macOS 14.0 / Mac Catalyst 18.2 and **not** iOS; and the iOS guide's split
between `present()` for full-display capture and
`presentForCurrentApplication()` for in-app capture.

Verified by CI: this file compiles against the iPhoneOS 27.2 SDK, links
`ScreenCaptureKit` weakly and carries its class and all four C entry points into
the IPA.

Not verified: any runtime behaviour — the picker, the first frame, the JPEG, the
shape of a still screen, or battery cost. That needs the phone. The
cross-platform Rust arms of the tools await `ci.yml`.

## Limitations

- iOS 27 and later only; the app still runs on iOS 15.
- Shows Rustudio's own screen, not other apps (see "What a frame shows").
- The person must pick in system UI; no MCP tool can capture silently.
- Frames arrive on change, so a still screen re-sends the same picture with its
  age.
- No audio.
- Stops when the app enters the background.
- A frame is a JPEG of at most 1280 wide: enough to read a game screen, not to
  read small text.
- Recording and live frames both present the same system picker; run one at a
  time. This is untested on a device, so treat a mixed run as unsupported
  rather than as working.

## Still to do

1. ~~Build the iOS app with the `xcode-27` workflow.~~ Done: job
   `150669218790` shows both bridges' symbols and the IPA.
2. Install that IPA on the iPhone 15 Pro (iOS 27.0.1), call
   `screen_capture_start`, pick the window, then `screen_capture`, and confirm
   the image is the screen.
3. Run `ci.yml` (a pull request or a `main` push) for the desktop, Android and
   Web arms of the Rust tools.
4. Only if a watching loop is wanted: Level 2, repeated observation (a frame
   every N seconds while Play runs), which needs a scheduler on top of these
   tools and nothing new below them.
