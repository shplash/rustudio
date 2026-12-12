# Rustudio iOS: native gameplay recording

Implementation of native recording in `tools/ios/Sources/RecordingBridge.swift`.
The source investigation that came first is in
[RECORDING-INVESTIGATION.md](RECORDING-INVESTIGATION.md).

## Status: implemented, built in CI, not run on a device

- **Built.** The `xcode-27` workflow built this file, and its IPA links
  `ScreenCaptureKit` with `RustudioRecordingBridge` symbols in it (job
  `150638271892` on `d1527f1`, `minos 15.0`, `sdk 27.2`). That run's step then
  failed on its own check, which read `otool -l` where the platform is printed
  by number (`platform 2`); it now reads `otool -lv` and checks both bridges.
- **Not run.** Nothing here has been recorded on a device, so every statement
  about behaviour is either about the source or about Apple's published
  documentation, and each one says which.

## The API, and why it is supported on the target device

ScreenCaptureKit, not ReplayKit.

- Apple's ScreenCaptureKit documentation lists the framework for **iOS 27.0**,
  iPadOS 27.0, Mac Catalyst 18.2, macOS 12.3, tvOS 27.0 and visionOS 27.0, and
  states: "ScreenCaptureKit replaces ReplayKit for screen streaming and
  mirroring. A broadcast extension is no longer necessary."
- `SCRecordingOutput`, `SCRecordingOutputConfiguration` and
  `SCRecordingOutputDelegate` are listed for iOS 27.0, and the iPhoneOS 27.2 SDK
  headers carry `API_AVAILABLE(ios(27.0), ...)` on them. So **iOS 27.0.1 on the
  iPhone 15 Pro includes them**; the earlier report's doubt about 27.0 versus
  27.2 was unfounded, because the introduction version is 27.0.
- The iOS 27.2 SDK marks every ReplayKit capture entry point deprecated in
  favour of ScreenCaptureKit (`RPScreenRecorder.h`, `ios(9.0, 27.0)`), so new
  work on ReplayKit would ship deprecated.

## Required configuration

- **`NSScreenCaptureUsageDescription` in `tools/ios/Info.plist`.** Apple's
  framework overview says to request screen recording permission before
  capturing and to add this key "with a description of why your app requires
  screen recording access". It was missing and has been added.
- **No entitlement.** `com.apple.developer.persistent-content-capture` is for
  VNC apps needing persistent background capture; not used here.
- **No microphone key.** Microphone capture stays off, so
  `NSMicrophoneUsageDescription` is not added.
- **No ScreenCaptureKit `screen-capture` background mode for recording.**
  The recorder stops when Rustudio enters the background. The separate optional
  MCP keep-alive declares the Core Location `location` mode; the recorder does
  not use that mode.

## Build requirement: an SDK with ScreenCaptureKit

ScreenCaptureKit is absent from older SDKs rather than merely unavailable, so
`import ScreenCaptureKit` fails to resolve there. The first CI run of this branch
failed exactly so: GitHub's `macos-latest` runner builds with **Xcode 26.6 and
iPhoneOS 26.5**, and reported
`RecordingBridge.swift:27:8: error: Unable to resolve module dependency:
'ScreenCaptureKit'`.

The recorder is therefore wrapped in `#if canImport(ScreenCaptureKit)`. Where the
module is missing, the three C entry points still exist and return
"unsupported" (code 1), so the app builds on every SDK and the recorder compiles
in only when the SDK provides it. `package-linux.py` passes `-weak_framework
ScreenCaptureKit` only when that framework is in the SDK, and `project.yml`
leaves the framework to Swift's autolink. Building the recorder itself needs a
machine with the iOS 27 SDK (`tools/ios/bundle-linux.sh` against x86sim's SDK, or
Xcode 27); CI's Xcode 26.6 can only build the app without it.

## Flow

1. `SCContentSharingPicker.shared.presentForCurrentApplication()` shows
   **system** UI, limited to windows and layers this app owns.
2. `contentSharingPicker(_:didUpdateWith:for:)` hands back an `SCContentFilter`.
3. `SCStream(filter:configuration:delegate:)` with `capturesAudio = false`.
4. `SCStream.addRecordingOutput(_:)` with an `SCRecordingOutput` whose
   `outputURL` is `Documents/Recordings/<uuid>.mp4`, added **before**
   `startCapture` as the header requires, so the first sample reaches the file.
5. `stopCapture` ends capture; `recordingOutputDidFinishRecording(_:)` is when
   the file is final, `recordingOutput(_:didFailWithError:)` is a failure.

The file is checked for existence and a non-zero size before the state becomes
`finished`, so a stop that wrote nothing reports a failure. Defaults come from
`SCRecordingOutputConfiguration`: `AVVideoCodecTypeH264`, `AVFileTypeMPEG4`.

## Decisions

- **ScreenCaptureKit over ReplayKit**: not deprecated, and it writes the MP4
  itself instead of needing an `AVAssetWriter` and `CMSampleBuffer` handling.
- **Over direct GPU readback**: `read_frame` / `read_frame_async` in
  `crates/rustudio-render/src/render.rs` copy each frame GPU to CPU (about 8 MB
  at 1080p) and there is no encoder; `SCRecordingOutput` encodes in place.
- **Whole app, not the viewport rect**: the picker exposes windows and layers of
  this app; cropping to `viewport_rect` needs the filter's geometry mapped
  through the view's scale, which is a separate piece of work.
- **Documents/Recordings, not Caches**: `UIFileSharingEnabled` and
  `LSSupportsOpeningDocumentsInPlace` are already `true` in
  `tools/ios/Info.plist`, so the file appears in the Files app under Rustudio
  without a new export path. Retention is manual: nothing is deleted, and a
  failed recording removes only its own partial file.
- **Weak link.** `ld64.lld` takes `-weak_framework ScreenCaptureKit`, and
  `package-linux.py` passes it only where the SDK has the framework. Every type
  used is iOS 27 and the deployment target is 15, so a strong link could stop
  the app launching on iOS 15-26. The Xcode-built IPA links it weakly as well:
  the CI run's `otool -L` reports `ScreenCaptureKit (…, weak)`. `project.yml`
  carries no `-weak_framework` line: the fallback build's iPhoneOS 26.5 SDK has
  no such framework to name, so the flag stays in `package-linux.py`, which
  checks the SDK first.
- **`@available(iOS 27.0, *)` plus a runtime guard in each C entry point**, so
  iOS 15-26 keeps working and `start` reports "unsupported" there.
- **Serial queue owns all state**, so there is no lock and no state read across
  threads. A 15 s timeout stops a stalled finalisation leaving the state stuck.

## Audio

None. `capturesAudio = false` and no stream output for audio or microphone is
added, regardless of what the person picks in the system picker: the filter's
`isMicrophoneEnabled` is not consulted.

## Output and retrieval

`Documents/Recordings/<uuid>.mp4`. The person opens Files, On My iPhone,
Rustudio, Recordings, and can play, share or export it. A Rust caller can also
read the state and file name through `recording_status`.

## Files changed

- `tools/ios/Sources/RecordingBridge.swift` (new): the recorder, the picker
  observer and the three C entry points.
- `tools/ios/Info.plist`: `NSScreenCaptureUsageDescription`.
- `tools/ios/package-linux.py`: `SWIFT_SOURCES` now globs `Sources/*.swift`, so
  a new file is compiled without editing the script; each file keeps its own
  object and cache key; `link` takes the object list; `-weak_framework
  ScreenCaptureKit` where the SDK has it.
- `tools/ios/project.yml`: unchanged in the end. An explicit `-weak_framework`
  line was added, then removed because the fallback build's SDK has no
  ScreenCaptureKit to name; the Xcode build links it weakly without the line.
- `crates/rustudio-core/src/ios_ffi.rs`: declarations, `RecordingError` (codes
  0-5 with the messages the editor shows) and `recording_start`,
  `recording_stop`, `recording_status`. Gated by `#[cfg(target_os = "ios")]`
  in `lib.rs:36`, so no other platform compiles it.

`CaptureService` in Luau is untouched: `StartVideoCaptureAsync` still returns
`NoDeviceSupport`, and `RobloxScript` is not granted to game scripts.

## Commands, not run here

```sh
./tools/ios/bundle-linux.sh     # unsigned IPA, prints its SHA-256
```

## What was verified, and how

Verified by reading Apple's documentation and the iPhoneOS 27.2 headers: the
platform list, the "replaces ReplayKit" statement, the
`NSScreenCaptureUsageDescription` requirement, and these Swift names:
`SCContentSharingPicker.shared`, `add(_:)`, `isActive`,
`presentForCurrentApplication()`, `contentSharingPicker(_:didUpdateWith:for:)`,
`contentSharingPicker(_:didCancelFor:)`,
`contentSharingPickerStartDidFailWithError(_:)`,
`SCRecordingOutput(configuration:delegate:)`, `addRecordingOutput(_:)`,
`recordedDuration`, `recordedFileSize`, `recordingOutputDidFinishRecording(_:)`.

Not verified: anything requiring a compiler or a device. See the report in the
chat for the exact list.

## Limitations

- iOS 27 and later only; the app itself still runs on iOS 15.
- The person must confirm recording in system UI. It cannot be started silently
  by an MCP tool.
- The whole app is recorded, editor chrome included.
- No audio.
- Recording stops when the app enters the background.
- The MP4 stays on the device; MCP would expose state and file name, not the file.

## Still to do

1. Build with `tools/ios/bundle-linux.sh` and fix what the compiler reports.
2. Install on the iPhone 15 Pro (iOS 27.0.1), start a Play session, record,
   stop, and confirm the MP4 plays.
3. Only then add the MCP tools (`start_recording`, `stop_recording`,
   `recording_status`, `get_recording`) and decide on artifact transfer.
