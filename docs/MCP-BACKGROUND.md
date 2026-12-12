# Rustudio iOS: MCP calls while Rustudio is in the background

This document describes the optional Core Location-backed background execution
path. The MCP service, cloud relay, suspend gate and background-safe tool pump
are separate pieces; this option keeps the process eligible to service the pump
after iOS would normally suspend it.

## Status

- The implementation adapts Minis' single-session Core Location keep-alive:
  one `CLBackgroundActivitySession` and one
  `CLLocationUpdate.liveUpdates(.otherNavigation)` task. Both are established
  while Rustudio is foregrounded, before iOS can suspend the process.
- It is opt-in in MCP Settings → Background Keep-Alive and off by default.
  MCP Server must also be enabled, and the relay must report at least one
  connected MCP client (for example, Minis).
- The iOS workflow checks the native bridge, location background mode, usage
  description, gameplay recorder and UIScene integration.
- A successful build does not prove iOS will keep the process alive on a
  particular device. The iPhone background test below is still required.

## Control and lifecycle

1. Enable **MCP Server** and **Background Keep-Alive** in Rustudio's MCP
   settings. The feature requests **When In Use** location permission
   immediately after explicit opt-in, even if no MCP client is connected yet.
2. If permission is granted, Rustudio prepares an explicit Core Location
   service session on iOS 18 and later.
3. Once permission is granted and an MCP client is connected, Rustudio starts
   one `CLBackgroundActivitySession` and one live-updates task while still in
   the foreground. An ordinary timer scheduled after backgrounding may never
   fire because iOS can suspend the app first.
4. The Core Location stream remains active while the option and MCP client
   remain active; disconnecting the last client stops it.
5. The update payload is deliberately discarded. Rustudio does not read,
   store, log, or transmit coordinates or other location fields.
6. When the last MCP client disconnects, the relay disconnects, the app returns
   to the foreground, either MCP switch is disabled, or the app terminates,
   Rustudio cancels the task and invalidates the background activity session.
   Disabling the option also invalidates its explicit service session.

The system's location indicator is intentional and visible while this mechanism
is active. Background App Refresh is separate: iOS chooses if and when to grant
short refresh opportunities, and Low Power Mode or the user setting can disable
it. It is not a substitute for the active Core Location session. Location permission can be changed at any time in iOS Settings.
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
- `UIBackgroundModes` declares `location` and `fetch`, and
  `NSLocationWhenInUseUsageDescription` explains the optional setting.
- The `fetch` mode makes iOS Background App Refresh available as an additional
  system-managed opportunity. It is best-effort and cannot keep the MCP process
  continuously running or guarantee that a tool request will be serviced.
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


## Live Activity assessment (not implemented)

A Live Activity could usefully display MCP state such as connected/disconnected, background servicing active/inactive, and the number of connected clients. It would be a status surface only: ActivityKit does not keep Rustudio alive, and a Live Activity cannot independently access the network or receive location updates. It can be updated only while the app executes or through ActivityKit push notifications. A Live Activity therefore does not repair background MCP execution and is intentionally not included in this change.
