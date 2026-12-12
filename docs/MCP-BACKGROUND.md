# Rustudio iOS: MCP calls while Rustudio is in the background

What happens to an MCP call when Rustudio is not the app on screen, and what
the app is allowed to do then. The code is `src/native_loop.rs` (the wake, the
suspend hook, the background pump), `src/mcp/mod.rs` (`Editor::mcp_tick`,
`Editor::mcp_suspend`, `Editor::mcp_gate`), `src/mcp/tools.rs`
(`tools::background_safe`), `src/mcp/native_relay.rs` (the relay) and
`tools/ios/Info.plist` (the background mode). Live screen frames are in
[LIVE-SCREEN.md](LIVE-SCREEN.md).

## Status: compiled in CI, not run

- **Compiled.** Job `150738302440` on `1f59390` (Xcode 27.2, iPhoneOS 27.2
  SDK) built the IPA with `mcp_suspend`, the gate, the pump and `wake`, and
  its check read back `ScreenCaptureKit (…, weak)`, the live bridge's symbols
  and four C entry points, `platform IOS`, `minos 15.0`, `sdk 27.x` and the
  built plist's `screen-capture` mode.
- **Not run on a phone.** No suspend, no resume, no background call and no
  picker has been observed. Everything below is read from the source or from
  Apple's documentation, and says which.
- **Not compiled yet.** The test modules (`tools.rs`'s allowlist test) and the
  desktop, Android and Web arms are built by `ci.yml`, which runs for pull
  requests and `main` pushes, not for this branch.

## The path of a call

1. **The relay socket** (`src/mcp/native_relay.rs`, `WebTransport`). On iOS the
   relay is the cloud WebSocket, not localhost; no inbound listener can exist
   while the app is suspended. An incoming `request` becomes a `Job` and calls
   `SharedState::repaint` → `crate::native_loop::wake`. That is the port of
   upstream PR #130 (`fix(mcp): answer calls in a hidden window while the
   editor keeps repainting`): it requests a repaint *and* sends
   `UserEvent::RequestRepaint` through the stored `EventLoopProxy`, because
   egui drops a request that is not sooner than the one already pending, and a
   window that is drawing nothing never runs a pass to clear it. Without the
   direct event, a backgrounded relay could queue work with the loop asleep.
2. **The loop.** In the foreground, eframe's frames call `Editor::mcp_tick` at
   the end of every frame. With no frames, `NativeLoop::about_to_wait` calls
   the same tick through `RustudioApp::tick_between_frames(now, hidden)`; while
   iOS has the app suspended it calls `RustudioApp::tick_mcp_suspended(now)`
   instead. On iOS a suspended app gets no eframe frame, so only that last
   path runs then.
3. **The gate** (`Editor::mcp_gate`). Unknown tool, tool group off in the
   panel, live-Team-Create write with the live group off, the person's
   confirmation, and, on iOS while suspended, a tool that is not in
   `tools::background_safe` — each answers with its reason instead of running.
4. **The call** (`mcp_run`, `mcp_poll`). Most tools answer at once. Work that
   needs later frames (`Op`: yielding Luau, Play, screenshots, loads, waits)
   stays in `mcp.pending` and is polled each tick; the answer leaves through
   `deliver_reply` (relay reply on iOS).
5. **Suspend** (`NativeLoop::suspended`, iOS). The app sets `app_suspended`,
   autosaves, and calls `Editor::mcp_suspend`: pending operations and
   unanswered confirmations are failed at once, each with an error saying the
   app was suspended. A confirmation nobody can see must not run later as if
   the person had answered it, and a pending op cannot finish without a
   window.
6. **Asleep.** `NativeLoop::user_event` while suspended turns every repaint
   request into `ControlFlow::WaitUntil(now)` (it is never dropped), so
   `about_to_wait` runs the pump instead of eframe. No eframe pass, no WGPU
   submit, no window: those end a suspended app. With nothing to do the loop
   waits on the proxy event from step 1.
7. **Resume** (`NativeLoop::resumed`). `RustudioApp::on_resumed` clears
   `app_suspended`, calls `MCP::on_resumed` (the relay reconnects at once
   instead of waiting for its backoff), and normal frames take over; the
   Swift bridge rebuilds its stream from the kept `SCContentFilter` with no
   picker (LIVE-SCREEN.md, "The capture session").

## The pump's cadence

| situation | what ticks | how often |
| --- | --- | --- |
| foreground | every eframe frame, and `tick_between_frames` | per frame |
| hidden (another workspace, covered, minimized) | `tick_mcp_between_frames` only | at most every 16 ms with work, 200 ms idle; no deadline of its own |
| iOS suspended, relay on | `tick_mcp_suspended` → `tick_mcp_between_frames` | 25 ms with work, 200 ms idle |
| iOS suspended, relay off | nothing (`is_background_active` is false) | `ControlFlow::Wait` |

The 200 ms idle tick is a poll of the relay (auth requests, reconnect state,
lateness), not a busy loop: `about_to_wait` waits until its deadline. While
suspended it does keep waking the app 5 times a second for as long as the
relay exists, so it must be watched on the phone for battery cost; nothing
else in the app runs then.

`tick_between_frames` was built for plugin and simulation work, so only its
MCP part is used in a suspended app (`tick_mcp_between_frames`): never
`hidden_tick`, never an eframe redraw, never `wgpu` or a window call. The
Play simulation and Team Create pumps stay out of the suspended path.

## What runs while suspended

`tools::background_safe` is the whole allowlist. These change nothing in the
place and need no window, no GPU readback and no Play:

| group | tools |
| --- | --- |
| the window and the place | `session_info`, `get_tree`, `get_properties`, `get_source`, `get_bytecode`, `grep_scripts` |
| Output | `read_output` |
| Team Create state | `team_create_status` |
| File Sync state | `file_sync_status`, `file_sync_diff` |
| plugins loaded | `list_plugins` |
| screen frames | `screen_capture`, `screen_capture_start`, `screen_capture_stop`, `screen_capture_status` |

The screen tools are there because the frame comes from Swift's
ScreenCaptureKit stream, which already holds a sample buffer; the JPEG is
made in the bridge, not by a GPU readback. `screenshot` is **not** there: it
reads the wgpu view, which has no surface in the background.

Everything else is refused with a message naming the tool and saying it needs
the editor window. That is deliberate and broad: the reads that look harmless
still touch a frame of reference that does not exist while suspended:

- `screenshot` (wgpu readback), `inspect_pixel` (GPU pick), `capture_profile`
  (MicroProfiler and Luau profiler, render thread);
- `play`, `stop`, `send_input`, `set_camera` (Play needs frames and input);
- every write: `run_luau` (it may write, and a yielding chunk needs the frame
  loop), `set_properties`, `set_source`, `create_instance`, `clone_instance`,
  `delete_instances`, `move_instance`, `insert_model`, `apply_project`,
  `undo`, `redo`, `file_sync_attach`, `file_sync_apply`, `file_sync_detach`,
  `load_plugin`, `reload_plugin`, `unload_plugin`, `ui_action`;
- `open_place`, `open_roblox_place`, `join_team_create`, `save_place`,
  `upload_asset`, `upload_assets`;
- `team_create_commit_drafts`, `team_create_discard_drafts`,
  `team_create_wait`, `profile_diff`.

The list is a constant (`BACKGROUND_SAFE`) so a test can check it: every
entry is a real tool, every entry is in the read group and changes nothing,
and `screenshot`, `inspect_pixel`, `capture_profile`, `run_luau`, `play`,
`set_properties` and the writes are not in it. A tool added later is refused
in the background until it is put on the list on purpose — the safe default.

## The background mode, and what it does not grant

`tools/ios/Info.plist` declares:

```xml
<key>UIBackgroundModes</key>
<array>
    <string>screen-capture</string>
</array>
```

Apple's "Capturing screen content on iOS" sample declares the
`screen-capture` background mode so a full-display ScreenCaptureKit stream
keeps running while the app is not frontmost. Rustudio declares it for that
documented reason, and it is used only while a `display`-scope capture runs:
`RustudioLiveScreenBridge.appDidEnterBackground` keeps that stream and stops
an `app`-scope one (LIVE-SCREEN.md).

What that means for MCP, plainly:

- With display capture running, iOS keeps the process, so the suspend pump
  and the relay can answer the safe tools.
- Without any capture, iOS suspends the process: the relay socket is gone,
  nothing runs, and only `mcp_suspend` has already told the waiting clients
  that their calls did not finish. The mode is not a general background
  execution permission and is not used as one.
- The CPU an app gets in the background is a side effect of the capture mode,
  not its purpose. If App Review or iOS changes that, the background pump
  loses its reason to exist with it.

Not added, on purpose:

- `com.apple.developer.persistent-content-capture`: Apple's entitlement for
  apps that capture the screen continuously as their main function (VNC and
  remote-desktop apps). Rustudio is an editor, so the entitlement does not
  apply, and no request for it is made.
- audio, VoIP, location, fetch or processing background modes; they would
  widen what the app does in the background without this task needing it.
- `UIApplication.beginBackgroundTask`: it buys seconds, not a session, and
  would only hide the limit.
- There is no iOS API that makes a picker choice permanent. The selection is
  memory in the bridge; a new process or an explicit `stop` needs the picker
  again. That is Apple's consent model, not a gap here.

## Order of operations on a suspend and a resume

Suspend (`NativeLoop::suspended`):

1. wait for an in-flight background 3D render submission (`render_thread::wait`);
2. mark the loop suspended and `app_suspended`, remember when;
3. autosave;
4. `Editor::mcp_suspend`: fail pending ops and confirmations;
5. trim caches only on low-RAM devices (unchanged).

Resume (`NativeLoop::resumed`):

1. clear the suspended flags, reset frame timing and the FPS window;
2. `MCP::on_resumed`: the relay reconnects now rather than after its backoff;
3. the Swift bridge's `willEnterForegroundNotification` rebuilds the stream
   from the kept filter, with no picker; a `display`-scope stream was never
   stopped, so nothing is rebuilt there;
4. normal frames resume. A `screen_capture_start` after this is idempotent:
   it returns the running or resumed state and never a picker.

## What is still limited

- **Delivery waits while the app is frozen.** With no display capture there is
  no process: the relay server holds the request until the app returns (or
  the client gives up). There is no push notification and no local wake.
- **No tool runs while frozen**, safe or not. The allowlist decides what may
  run when the process survives, not whether it survives.
- **App scope is not a background path.** The in-app stream is stopped on
  backgrounding by design (Apple's in-app picker captures Rustudio's own
  windows, which are not on screen then), so its MCP tools get no frames.
- **A killed process loses the session.** If iOS ends the app, the filter is
  gone with the memory; the next `screen_capture_start` presents the picker
  again, which is a new session, not a regression.
- **No audio, no input, no Play** in the background: `capturesAudio = false`
  and those tools are refused.

## What the phone test has to show

Not done; the Part D steps and what each proves:

1. **One picker per session.** Start Rustudio, `screen_capture_start`; pick a
   window; then call `screen_capture_start` three times, `screen_capture` and
   `screen_capture_status`. Expected: exactly one picker, `pickerPresentations`
   stays 1, `session` stays 1, every start answers "already streaming" (or
   "resumed"), and frames arrive.
2. **Background, app scope.** Switch to Minis with the capture running. The
   bridge stops the stream, keeps the filter (`state` `suspended`,
   `filterKept` true, `background` true); `screen_capture_status` answers
   `suspended`; `screen_capture` returns an error naming `suspended`, never a
   picture. Return: no picker, frames again, `pickerPresentations` unchanged.
3. **Background, display scope.** Same with `scope: "display"`, with a
   harmless tool (`session_info`) and a read (`get_tree`) called from Minis:
   they answer while Rustudio is not on screen; `screen_capture` returns an
   image of the whole screen; frame counts keep rising. This is the only
   configuration that proves background MCP execution.
4. **An unsafe tool while backgrounded.** `screenshot` from Minis: an error
   saying Rustudio is off screen and the tool needs the window, not a hang
   and not a picture.
5. **A call in flight across a suspend.** Start a slow call (`play` or
   `screen_capture` on a still screen) and background the app before it
   finishes: it must return the "went to the background" error promptly, not
   after its 2-minute confirmation or 40-second timeout.
6. **Return and recover.** After every background step, Rustudio comes back
   with no picker and a working `screen_capture`, relay connected, a
   write/`run_luau` accepted again, and `pickerPresentations` still 1.
7. **Regressions.** `screenshot` in the foreground still a PNG of the 3D view;
   `screen_capture` fresh content; recording still works; UIScene launch;
   Play, editing and input unchanged.

A failure looks like: a picker on resume, `state` `streaming` with no frames,
a stale frame returned as live, `streaming` reported while the app is
suspended without a capture, or an unsafe tool that answers instead of
refusing.

## Verified, and how

- **From the source:** the cause of the repeated pickers (`stop`/`fail`/
  `appDidEnterBackground` forgot the filter; `start` then had nothing to
  resume), the state machine and its one-picker rule, the keep-on-failure and
  keep-on-background paths, the gate and the allowlist, the pump path and its
  cadence, `wake`, `mcp_suspend`, the plist, and the tests listed above.
- **From Apple's documentation:** `SCContentSharingPicker` (iOS 27),
  `presentForCurrentApplication()` vs `present()`, `SCStreamOutput`,
  `addStreamOutput`, `SCFrameStatus`, the macOS/Catalyst-only limits
  (`SCScreenshotManager`, `minimumFrameInterval`, `captureResolution`), and
  the `screen-capture` background mode (Apple's "Capturing screen content on
  iOS" sample).
- **By CI:** job `150738302440` on `1f59390` built the IPA with these
  changes and checked the dependency, the live bridge, its entry points and
  the background mode in the built plist.
- **Not verified:** any runtime behaviour, the test modules and the
  desktop/Android/Web arms (they await `ci.yml`), all of Part D, the battery
  cost of the idle background poll, and whether iOS keeps a display-capture
  process alive as documented on the iPhone 15 Pro with iOS 27.0.1.
