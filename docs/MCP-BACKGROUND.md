# Rustudio iOS: MCP calls while Rustudio is in the background

This document describes the optional Core Location-backed background execution
path. The MCP service, cloud relay, suspend gate and background-safe tool pump
are separate pieces; this option keeps the process eligible to service the pump
after iOS would normally suspend it.

## Status

- The implementation adapts Minis' single-session Core Location keep-alive:
  one `CLBackgroundActivitySession`, one
  `CLLocationUpdate.liveUpdates(.otherNavigation)` task, and a 15-second delay
  after entering the background.
- It is opt-in in MCP Settings → Background Keep-Alive and off by default.
  MCP Server must also be enabled, and the relay must report at least one
  connected MCP client (for example, Minis).
- The iOS workflow checks the native bridge, location background mode, usage
  description, gameplay recorder and UIScene integration.
- A successful build does not prove iOS will keep the process alive on a
  particular device. The iPhone background test below is still required.

## Control and lifecycle

1. Enable **MCP Server** and **Background Keep-Alive** in Rustudio's MCP
   settings. The feature requests **When In Use** location permission only
   after this explicit opt-in, while Rustudio is in the foreground.
2. If permission is granted, Rustudio prepares an explicit Core Location
   service session on iOS 18 and later.
3. When Rustudio enters the background, it waits 15 seconds. A quick switch
   back cancels the timer without starting the location activity.
4. If the option remains enabled, permission is available, the relay is
   connected, and at least one MCP client is present, Rustudio starts one
   `CLBackgroundActivitySession` and one live-updates task.
5. The update payload is deliberately discarded. Rustudio does not read,
   store, log, or transmit coordinates or other location fields.
6. When the last MCP client disconnects, the relay disconnects, the app returns
   to the foreground, either MCP switch is disabled, or the app terminates,
   Rustudio cancels the task and invalidates the background activity session.
   Disabling the option also invalidates its explicit service session.

The system's location indicator is intentional and visible while this mechanism
is active. Location permission can be changed at any time in iOS Settings.
If permission is denied or Location Services are disabled, keep-alive cannot
start; the MCP relay may reconnect when Rustudio next becomes active.

## What can run while suspended

The suspended event-loop pump (`src/native_loop.rs`) ticks MCP work in
`src/app.rs` / `src/mcp/mod.rs`. The native cloud relay is
`src/mcp/native_relay.rs`. The allowlist in `src/mcp/tools.rs` remains
read-only and excludes anything that requires the window or GPU.

The ordinary `screenshot` MCP tool remains available in the foreground, but
it reads the wgpu view and cannot run without a foreground window. The live
ScreenCaptureKit visual-inspection stream and its four `screen_capture*` MCP
tools have been removed. Gameplay recording remains a separate feature and
stops when the app backgrounds.

## iOS requirements and limits

- The Core Location APIs used here require iOS 17 or later. The app's deployment
  target remains iOS 15; on older systems this optional feature does not start.
- `UIBackgroundModes` declares `location`, and
  `NSLocationWhenInUseUsageDescription` explains the optional setting.
- This is not a promise of indefinite background execution. iOS can still
  suspend or terminate apps, deliver updates irregularly, or stop the activity.
  Network connectivity and relay timeout behavior are independent constraints.
- Core Location background modes are intended for apps whose user-facing
  functionality genuinely needs background location updates. Using the mode
  primarily to keep an editor's MCP process alive may not satisfy App Store
  review requirements. Treat this as an experimental, user-enabled capability,
  not an App Store approval claim.

## Device test

1. Install the IPA produced by the iOS workflow on the iPhone.
2. Open Rustudio → MCP settings. Enable MCP Server and Background Keep-Alive.
3. Grant When In Use permission when iOS asks. Confirm the setting remains on
   and the app shows the Core Location background indicator once armed.
4. Switch to Minis and leave Rustudio backgrounded for at least 60 seconds.
5. From Minis, call a background-safe read tool such as `session_info` or
   `get_tree`. Confirm it returns while Rustudio remains backgrounded.
6. Call `screenshot` while Rustudio is backgrounded. It should be refused
   because the editor window/GPU view is unavailable.
7. Return to Rustudio. Confirm the location activity is stopped.
8. Disable Background Keep-Alive and repeat the switch. Confirm only the normal
   short iOS background grace period remains.

Record the device model, iOS version, elapsed background time, permission,
MCP relay state and exact tool result. Test multiple runs; one successful
response is not proof of indefinite background reliability.
