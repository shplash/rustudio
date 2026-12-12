# Rustudio iOS: CaptureService and native gameplay recording

Repository: https://github.com/shplash/rustudio (cloned into the project `rustudio`)

## 1. Source state

- Fork `main` is at `89980d7` ("Expand BeeAnimate, add Explorer search and introduce Beta Features with UIBlur"). It matches `origin/main` and the working tree is clean.
- Upstream `rustudio-org/rustudio` `main` is at `7f529bd` (after "Prepare Rustudio 0.11.0"). It has many commits that are not in the fork. The fork's commit messages match upstream's, but the SHAs differ (for example `89980d7` vs upstream `6bce970`). So the fork is a diverged copy, not a fast-forward of upstream.
- The four capture files I compared (`assets_cloud_capture.rs`, `services_core.luau`, `api_stubs.rs`, `tools/ios/project.yml`) are byte-identical between the fork and upstream `main`. So the CaptureService behaviour is the same whichever of the two the installed build came from.
- I could not establish which build is installed on the phone. The build SHA is compiled in (`RUSTUDIO_GIT_SHA`) and can be read from the diagnostic log.

## 2. How the CaptureService paths interact

Four separate things exist, and they do not all agree with each other.

1. `crates/rustudio-engine/src/domains/assets_cloud_capture.rs:153-159` (real, installed at startup via `install()`). This is a Lua method table override (`__rs_lua_methods`):
   - `StartVideoCaptureAsync` validates the callback, waits one tick, then `return Enum.VideoCaptureStartedResult.NoDeviceSupport`. It never calls the callback.
   - `StopVideoCapture` is a no-op.
   This explains the observed result exactly: `NoDeviceSupport`, and no callback fires. The comment says "Desktop Studio has no video capture device". The `NoDeviceSupport` value comes from this line. It is not a default.
2. `crates/rustudio-core/src/api_stubs.rs:1591-1593` (generated stub table). `StartVideoCaptureAsync`, `StartVideoCaptureForMCPAsync` and `StartVideoCaptureInternalAsync` default to `Success`. The stub's default is never returned at runtime, because the observed `NoDeviceSupport` could not come from it. This is a stub table entry, not the active implementation. `crates/rustudio-engine/src/stubs.rs:612` puts `StartVideoCaptureAsync` in the pre-validation list, which affects argument checks only.
3. `crates/rustudio-engine/src/domains/services_core.luau:562-591` (CoreScript members). `CanCaptureVideo` returns `false`. `StartVideoCaptureForMCPAsync` and `StartVideoCaptureInternalAsync` return `OtherError`. Many other members are no-ops. These are CoreScript-only entry points.
4. `services.rs:272-310` lists the CoreScript members, including `CanCaptureVideo`, and `security.rs` enforces the `RobloxScript` capability. That is why `CanCaptureVideo` fails with "lacking capability RobloxScript" for a game script, before its hardcoded `false` is reached.

Answers to the four questions:

1. The observed `NoDeviceSupport` comes from a real, hand-written implementation (assets_cloud_capture.rs:157), not from the generated stub default. It is a deliberate "no device" stub, not an accident.
2. The installed build and the repository agree on these files (see section 1).
3. CaptureService is not intended to record video in Rustudio. Real screenshot capture exists (`CaptureScreenshot`, `TakeScreenshotCaptureAsync`, `__ac_capture_*` in assets_cloud_capture.rs:43-93). It reads back the editor's own egui frame and encodes a PNG. Video capture has no implementation anywhere in the source.
4. Yes. The `RobloxScript` error is the expected capability check. It is unrelated to the native capture, which was never built. The correct response is not to grant the capability. Video needs a new implementation, not a capability change.

## 3. Existing native and render pieces

- `tools/ios/project.yml`: deployment target iOS 15.0 (the README says iOS 16+). Links AVFoundation and Metal, with no ReplayKit. No microphone usage key was visible in project.yml (Info.plist not inspected).
- `crates/rustudio-core/src/ios_ffi.rs`: Rust calls into Swift through `@_cdecl` symbols (`rustudio_ios_*`). The pattern is clear and easy to extend.
- `tools/ios/Sources/IosBridge.swift`: `RustudioIosBridge` (line 590) is the native bridge. It imports AVFoundation for audio session setup.
- `crates/rustudio-render/src/render.rs:6106` `read_frame` (synchronous readback, wgpu to CPU) and `:6165` `read_frame_async` (non-blocking). These are the only GPU-to-CPU frame paths.
- `src/mcp/exec.rs:1895` `mcp_poll_shot`: the existing MCP screenshot is an async operation polled between frames (`Step::Wait(Op::Shot{..})`). This is the template for start and stop operations that complete later.
- `src/mcp/exec.rs:1564` `Op::Play`: waits for the play state to change.
- `src/mcp/mod.rs:931` `mcp_mode()` returns the current mode, for validating a Play session.
- `src/mcp/tools.rs`: tool definitions, with groups (Read, Edit, Play, Places, Live).
- `src/mcp/server.rs:1`: the MCP transport binds 127.0.0.1 only. An agent on another machine cannot reach it without a relay. I did not confirm that the MCP server is started on iOS.

## 4. ReplayKit vs direct capture vs AVFoundation

Apple's documentation pages did not load through the web fetch tool, so the ReplayKit facts below are from memory and need checking against the current SDK before implementation.

- ReplayKit (`RPScreenRecorder.startCapture(handler:completionHandler:)`). Delivers `CMSampleBuffer`s of the app's composited screen, including Metal layers, while the app is in the foreground. The system asks the user for consent, and the app cannot skip that prompt. Audio can come from the app or the microphone. Capture stops when the app is backgrounded or the screen is mirrored with protected content (`isAvailable` reports this). It captures the whole app window, so the editor chrome is included unless cropped to the viewport rect.
- Direct readback from the wgpu/Metal texture. Exact viewport, no consent prompt, deterministic timing. The cost is per-frame GPU-to-CPU copies (about 8 MB per 1080p frame), plus a video encode. Zero-copy would need wgpu HAL interop to get the Metal texture into a `CVPixelBuffer`. That is the most work and the most unsafe code.
- AVFoundation custom capture. Only useful with a pixel-buffer source. Without the zero-copy interop above, it reduces to the readback path.

Recommendation: ReplayKit for the first working version. It needs no changes to the render path, it captures what the user actually sees, and it hands over encoded-ready buffers. Crop to the viewport rect in Swift, and write H.264 MP4 with `AVAssetWriter` to a temporary directory inside the app sandbox. Leave microphone capture off by default. Check every claim above on a physical iPhone 15 Pro before relying on it.

## 5. Proposed architecture

Native (Swift, new file in tools/ios/Sources):
- `RecordingBridge`: a serial queue, a state machine (idle, starting, recording, stopping, finished, failed) and an `AVAssetWriter`.
- It checks `RPScreenRecorder.shared().isAvailable` before starting, and the completion handler reports permission denial and interruptions.
- Writes to `Caches/rustudio-recordings/<id>.mp4`. It checks free space before starting and treats a writer error as a failure.
- Background or Play stop finalises the file with a reason.
- Add `ReplayKit.framework` to `tools/ios/project.yml`. Add a microphone usage string only if mic capture is enabled.

FFI (ios_ffi.rs): `rustudio_ios_recording_start(x, y, w, h, mic) -> i32`, `rustudio_ios_recording_stop()`, `rustudio_ios_recording_status() -> *mut c_char`, `rustudio_ios_recording_result() -> *mut c_char`.

Rust state (new module, owned by the editor): validates the Play session with `mcp_mode()`, refuses duplicate starts, and uses the poll pattern from `mcp_poll_shot`. A fake backend under `#[cfg(test)]` covers the state machine on Linux CI.

MCP (tools.rs, Group::Play):
- `start_recording`: write. Fails unless in Play or Run. Refuses a second recording.
- `stop_recording`: write. Completes when the file is finalised.
- `recording_status`: read.
- `get_recording`: read. Returns metadata and an opaque id. It never returns a filesystem path that the caller chooses. Delivery to the Mac is open (section 7).

Play lifecycle: Play stop and app suspension finalise any active recording.

Tests:
- Rust unit tests (run in `ci.yml`): start and stop, duplicate starts, failures, missing permission, Play-session checks, artifact retrieval, MCP errors.
- Swift and the iOS build: `ios.yml` (manual dispatch), then a physical iPhone test. Nothing in this list can be run from the current environment.

## 6. AI playtesting, later

- Periodic screenshot streaming at 1 to 2 FPS is worth doing first. It reuses `read_frame` and the existing `screenshot` tool, needs no new native code, and gives the agent visual feedback immediately. The synchronous readback blocks the render thread once per frame, so keep the rate low.
- Full video transfer comes after that, and only once the transport question (section 7) is answered.
- The Xingchi gateway was not checked. It is not among the integrations available here, so video format support there is unverified.

## 7. Open questions

- Is the MCP server started on iOS at all? If it is, it binds the device's own loopback, so a Mac agent cannot reach it without a relay.
- How should a finished recording reach the Mac? Options: the share sheet (`rustudio_ios_share_text` exists; a file variant would be new), or a relay.
- Should recordings include the editor chrome (full window) or only the viewport?
- Microphone capture: on or off?

## 8. What was verified in this turn

- Verified by reading source: the fork and upstream capture files are identical; the `NoDeviceSupport` path; the stub defaults; the MCP tool table and screenshot pattern; the render readback functions.
- Not verified: any build (no Swift compiler or iOS target here), any run on a device, the ReplayKit API (documentation not reachable), the MCP server's start on iOS, the Xingchi gateway.
- No code was changed. The temporary remote used for the upstream comparison was removed.
