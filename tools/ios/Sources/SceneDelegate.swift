//
//  SceneDelegate.swift
//  Rustudio's scene delegate for UIKit's scene-based life cycle.
//
//  Apps built with the iOS 27 SDK must adopt scenes: UIKit refuses to launch
//  one without `UIApplicationSceneManifest` in Info.plist, and only a window
//  placed in a scene is shown. `vendor/winit` is patched for that: its
//  `WinitUIWindow` joins the connected `UIWindowScene` (and fills it) and
//  watches `UISceneWillConnectNotification`, so this delegate deliberately
//  creates no window and owns no root view controller. Winit keeps the window,
//  the `WinitViewController` and the event loop it already had.
//
//  It exists for the one thing winit's observer cannot do: document opens. In a
//  scene app `application(_:open:options:)` is not called, so a cold launch's
//  document arrives in the connection options here and a warm one in
//  `scene(_:openURLContexts:)`. Both take the same path as the app delegate's
//  open handler, which also drops the launch URL the app delegate may have
//  stored, and `handleIncomingOpenURL` dedupes the two launch routes.
//
//  Activation, backgrounding and foregrounding stay with the app-level
//  notifications winit already observes (`UIApplicationDidBecomeActive`,
//  `UIApplicationWillResignActive`, `UIApplicationDidEnterBackground`,
//  `UIApplicationWillEnterForeground`), which UIKit still posts for a
//  scene-based app; this delegate does not forward them a second time.
//

import UIKit

@objc(RustudioSceneDelegate)
public final class RustudioSceneDelegate: UIResponder, UIWindowSceneDelegate {
    public func scene(
        _ scene: UIScene,
        willConnectTo session: UISceneSession,
        options connectionOptions: UIScene.ConnectionOptions
    ) {
        // Cold launch: Files, AirDrop, Discord or the Share Sheet opened a place.
        for context in connectionOptions.urlContexts {
            handle(context.url)
        }
    }

    public func scene(_ scene: UIScene, openURLContexts URLContexts: Set<UIOpenURLContext>) {
        // The app is already running and a document is opened into it.
        for context in URLContexts {
            handle(context.url)
        }
    }

    private func handle(_ url: URL) {
        // `RustudioIosBridge` stays private to IosBridge.swift; this is its
        // scene entry point.
        rustudioHandleSceneOpenURL(url)
    }
}
