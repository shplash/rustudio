# Rustudio iOS: the UIScene life cycle

Why Rustudio 0.11.0 (build 3) crashed at launch on iOS 27.0.1, and what now
puts the app on UIKit's scene-based life cycle. The code is
`tools/ios/Info.plist`, `tools/ios/Sources/SceneDelegate.swift` and the iOS
part of `vendor/winit` (patched, marked rustudio).

## Status: compiled in CI; not run on a device

The change is committed (`7ba211c`) and the `xcode-27` workflow built it: job
`150688190630`, 9m45s, `BUILD SUCCEEDED`, IPA `rustudio-0.11.0-ios.ipa` (about
38 MiB, uploaded as `rustudio-ios-recording-ipa`). The job's check printed the
scene manifest from the IPA's `Info.plist`
(`UISceneDelegateClassName` → `RustudioSceneDelegate`), found
`RustudioSceneDelegate` in the binary and `UISceneWillConnectNotification` in
it, and its Swift compile line lists `SceneDelegate.swift` beside the other
bridges. So the Rust iOS library (the patched winit included) and the Swift
scene delegate compile, and the manifest reaches the IPA.

Not run: nothing has launched on a phone, so the crash being gone, the window
appearing in the scene, and the regression list below are still untested.

## The crash, exactly

Incident `7E055A63-B5BC-479F-B7A7-6C47F25BB1A8`: `EXC_BREAKPOINT` / `SIGTRAP`
in `___UIApplicationEvaluateRuntimeIssueForNoSceneLifecycleAdoption_block_invoke`,
on the main thread under `UIApplicationMain`, called from winit's
`EventLoop::run_app` → `rustudio::native_loop::NativeLoop` → `rustudio::run` →
`rustudio_ios_main`. Same through Feather and LiveContainer, because it happens
before any Rust code of the app runs.

What it is: an app built with the iOS 27 SDK must adopt UIKit's scene-based
life cycle. UIKit breaks on launch in `UIApplicationMain` when it doesn't —
"UIScene life cycle is required for apps built with this SDK". `UIApplicationMain`
is winit's call, so the fix belongs there.

But a manifest is only half of it. `UIApplicationSceneManifest` alone gets past
the assert; winit 0.30 then creates its window with `initWithFrame:` and no
`windowScene`, so the connected `UIWindowScene` has zero windows: the app runs
and renders, and the screen stays black (rust-windowing/winit#4224,
comment from 2026-08).

## What was in place before

- `tools/ios/Sources/main.m` calls `rustudio_ios_main()`; winit's
  `EventLoop::run` calls `UIApplicationMain`, passing `RustudioAppDelegate`
  (a rustudio patch to `vendor/winit` for document opens).
- `vendor/winit` 0.30.13 had **no** scene support: no `UIWindowScene`, no
  `connectedScenes`, no scene notification, and windows were made key and
  visible with no scene (`app_state::did_finish_launching`).
- `Info.plist` had no `UIApplicationSceneManifest`. That was correct for the
  iOS 26 SDK and fatal for the iOS 27 SDK.

## The fix, in four parts

### 1. `Info.plist`: the scene manifest

`UIApplicationSceneManifest` with `UIApplicationSupportsMultipleScenes` false
and one `UIWindowSceneSessionRoleApplication` configuration, named Rustudio,
whose `UISceneDelegateClassName` is `RustudioSceneDelegate`. One scene: a
second window, a second event loop and a second delegate would all compete
with the editor's single window.

### 2. `SceneDelegate.swift`: the scene delegate, for document opens only

`RustudioSceneDelegate` (`@objc(RustudioSceneDelegate)`, `UIWindowSceneDelegate`)
**creates no window and owns no view controller**. Winit keeps its
`WinitUIWindow`, its `WinitViewController` and its event loop. The delegate
exists for the one job winit's observer cannot do: in a scene app
`application(_:open:options:)` is not called, so a document open arrives as
`connectionOptions.urlContexts` on a cold launch and in
`scene(_:openURLContexts:)` afterwards. Both go through
`handleIncomingOpenURL`, the path the app delegate already used, which imports
the file and dedupes the two launch routes.

`RustudioIosBridge.install()` references `RustudioSceneDelegate.self` next to
`RustudioAppDelegate.self`, so the class is linked and registered before
`UIApplicationMain` looks it up by name.

### 3. `vendor/winit`: the window joins the scene

`WinitUIWindow::new` no longer stops at `initWithFrame:`:

- If a `UIWindowScene` is already connected, the window joins it
  (`setWindowScene:`) and its frame becomes the scene's
  `coordinateSpace.bounds`. UIKit does not resize a window that joins a scene,
  and winit's `inner_size` is a desktop-sized frame on a phone; without this
  the window would be too wide, too short, and leave a black strip.
- Otherwise (the usual case: winit creates its window during
  `didFinishLaunching`, before UIKit connects a scene) the window waits in
  `PENDING_SCENE_WINDOWS`, and an observer on `UISceneWillConnectNotification`
  joins every waiting window and makes it key and visible.

Winit **observes** the scene notification; it is not the scene delegate. That
is upstream's design for the 0.31 migration (rust-windowing/winit#4888), and it
leaves `UISceneDelegateClassName` free for the app.

### 4. Activation, backgrounding and the event loop stay as they were

No scene transition is forwarded to Rust, because UIKit already posts the
app-level notifications winit observes: Apple's `sceneDidBecomeActive`
documentation says "In addition to calling this method, UIKit posts a
UISceneDidActivateNotification and a UIApplicationDidBecomeActiveNotification".
So `Resumed` / `Suspended`, foreground recovery, and the existing
`NativeLoop` behaviour come from the same observers as before, once each — not
twice from a second forwarding path. Touch, the software keyboard and IME,
orientation (the view controller's `supportedInterfaceOrientations`), and
resize (the window now sized to the scene) are untouched.

## Compatibility with older iOS

The deployment target stays **iOS 15**; nothing was raised. `UIScene`,
`UIApplication.connectedScenes`, `UIWindowScene` and `setWindowScene:` are
iOS 13 APIs, so the app's whole supported range has them. On iOS 15-26 the
manifest and the scene delegate work the same way, and the winit patch's
`initWithFrame:` fallback only runs if UIKit connects no scene at all.

## What was not changed

- The Rust event loop, the renderer, `NativeLoop`, and `rustudio::run`.
- `RustudioAppDelegate` (still the app delegate `UIApplicationMain` installs),
  and its open-URL hook.
- ScreenCaptureKit gameplay recording (`RecordingBridge.swift`) does not touch
  windows or the scene. The optional MCP keep-alive uses Core Location.
- The MCP server and its tools.
- Android, desktop and Web builds: only `platform_impl/ios` and the iOS
  `Info.plist` changed.

## Verification

The `xcode-27` workflow's "Verify gameplay recording and MCP background
keep-alive compiled in" step also checks:

- `UIApplicationSceneManifest` and `RustudioSceneDelegate` in the IPA's
  `Info.plist`;
- `RustudioSceneDelegate` in the binary;
- `UISceneWillConnectNotification` in the binary (the winit scene observer, so
  the window really has a scene to join).

That step passed on job `150688190630`: it printed the manifest from the IPA,
and both the delegate class and the notification were found.

Then, on the iPhone 15 Pro (iOS 27.0.1), the launch and regression checks:
launch, the editor renders, a project opens, touch works, Play works,
backgrounding and reopening work, the ordinary screenshot tool works, gameplay
recording starts and stops, and installing through both Feather and LiveContainer.

## Upstream, and when this patch goes

winit 0.30 has no UIScene support; the migration landed for 0.31
(rust-windowing/winit#4888). Rustudio uses eframe/egui-winit 0.36, which
depend on winit 0.30, so upgrading winit alone is not possible: it takes the
whole egui stack (egui, eframe, egui-winit, egui-wgpu), which is not a
launch fix. The layer here is the 0.30-compatible form of upstream's design,
following the tested 0.30 bridge described in winit#4224. It can be deleted
when the egui stack moves to winit 0.31.
