//
//  McpBackgroundKeepAlive.swift
//  Optional iOS background servicing for Rustudio's MCP server.
//
//  The user explicitly opts in. Location permission is requested immediately,
//  independently of whether an MCP client is already connected. Once a client
//  is connected, the Core Location activity and live-updates stream are started
//  while the app is foregrounded so iOS can continue them after backgrounding.
//  Update payloads are discarded: no coordinates are read, stored, logged or sent.
//

import CoreLocation
import Foundation
import UIKit

@MainActor
private final class RustudioMcpBackgroundKeepAlive: NSObject, CLLocationManagerDelegate {
    static let shared = RustudioMcpBackgroundKeepAlive()

    private let locationManager = CLLocationManager()
    private var enabled = false
    private var hasConnectedClient = false
    private var backgroundActivitySession: AnyObject?
    private var serviceSession: AnyObject?
    private var liveUpdatesTask: Task<Void, Never>?
    private var observers: [NSObjectProtocol] = []

    private override init() {
        super.init()
        locationManager.delegate = self
        installLifecycleObservers()
    }

    func setConfiguration(enabled newEnabled: Bool, clientActive newClientActive: Bool) {
        let enabledChanged = enabled != newEnabled
        let clientChanged = hasConnectedClient != newClientActive
        guard enabledChanged || clientChanged else { return }
        enabled = newEnabled
        hasConnectedClient = newClientActive
        NSLog("[RustudioMCPKeepAlive] enabled=%@ client=%@",
              enabled ? "yes" : "no", hasConnectedClient ? "yes" : "no")

        guard enabled else {
            stopBackgroundLocation()
            invalidateServiceSession()
            return
        }

        // Do not gate the permission prompt on an already-paired MCP client.
        requestOrPrepareAuthorization()
        guard hasConnectedClient else {
            stopBackgroundLocation()
            return
        }
        if locationManager.authorizationStatus == .authorizedWhenInUse
            || locationManager.authorizationStatus == .authorizedAlways {
            startBackgroundLocation()
        }
    }

    private func installLifecycleObservers() {
        let center = NotificationCenter.default
        observers.append(center.addObserver(forName: UIApplication.didEnterBackgroundNotification, object: nil, queue: .main) { [weak self] _ in
            Task { @MainActor [weak self] in self?.enteredBackground() }
        })
        observers.append(center.addObserver(forName: UIApplication.willEnterForegroundNotification, object: nil, queue: .main) { [weak self] _ in
            Task { @MainActor [weak self] in self?.enteredForeground() }
        })
        observers.append(center.addObserver(forName: UIApplication.didBecomeActiveNotification, object: nil, queue: .main) { [weak self] _ in
            Task { @MainActor [weak self] in self?.enteredForeground() }
        })
        observers.append(center.addObserver(forName: UIApplication.willTerminateNotification, object: nil, queue: .main) { [weak self] _ in
            Task { @MainActor [weak self] in
                self?.stopBackgroundLocation()
                self?.invalidateServiceSession()
            }
        })
    }

    private func requestOrPrepareAuthorization() {
        // Request app-level authorization even if the device-wide Location
        // Services switch is currently off. The old early return prevented
        // iOS from presenting the permission flow at all in that state.
        switch locationManager.authorizationStatus {
        case .notDetermined:
            locationManager.requestWhenInUseAuthorization()
        case .authorizedWhenInUse, .authorizedAlways:
            guard CLLocationManager.locationServicesEnabled() else {
                NSLog("[RustudioMCPKeepAlive] Location Services are disabled")
                return
            }
            prepareServiceSession()
            if hasConnectedClient { startBackgroundLocation() }
        case .denied, .restricted:
            NSLog("[RustudioMCPKeepAlive] Permission unavailable; enable Location access in iOS Settings")
        @unknown default:
            NSLog("[RustudioMCPKeepAlive] Unknown location authorization status")
        }
    }

    func locationManagerDidChangeAuthorization(_ manager: CLLocationManager) {
        guard enabled else { return }
        switch manager.authorizationStatus {
        case .authorizedWhenInUse, .authorizedAlways:
            prepareServiceSession()
            if hasConnectedClient { startBackgroundLocation() }
        case .denied, .restricted:
            stopBackgroundLocation()
            invalidateServiceSession()
            NSLog("[RustudioMCPKeepAlive] Location permission denied or restricted")
        case .notDetermined:
            break
        @unknown default:
            break
        }
    }

    private func prepareServiceSession() {
        if #available(iOS 18.0, *), serviceSession == nil {
            serviceSession = CLServiceSession(authorization: .whenInUse)
        }
    }

    private func enteredBackground() {
        // Normally already active from the foreground. Recovery must be
        // immediate; an ordinary timer may never fire after iOS suspends us.
        guard enabled, hasConnectedClient, liveUpdatesTask == nil else { return }
        startBackgroundLocation()
    }

    private func enteredForeground() {
        // Re-check global Location Services and authorization after returning
        // from Settings, then re-arm if the connected MCP client is still active.
        guard enabled else { return }
        requestOrPrepareAuthorization()
    }

    private func startBackgroundLocation() {
        guard enabled, hasConnectedClient, liveUpdatesTask == nil else { return }
        guard #available(iOS 17.0, *) else {
            NSLog("[RustudioMCPKeepAlive] Requires iOS 17 or later")
            return
        }
        guard CLLocationManager.locationServicesEnabled() else {
            NSLog("[RustudioMCPKeepAlive] Cannot start: Location Services disabled")
            return
        }
        let status = locationManager.authorizationStatus
        guard status == .authorizedWhenInUse || status == .authorizedAlways else {
            NSLog("[RustudioMCPKeepAlive] Cannot start: When In Use permission not granted")
            return
        }

        // Create both while foregrounded; Core Location continues the activity
        // when iOS backgrounds the app. Location values are intentionally unused.
        backgroundActivitySession = CLBackgroundActivitySession()
        liveUpdatesTask = Task { @MainActor [weak self] in
            do {
                for try await _ in CLLocationUpdate.liveUpdates(.otherNavigation) {
                    guard let self, self.enabled, self.hasConnectedClient, !Task.isCancelled else {
                        break
                    }
                }
            } catch {
                if !Task.isCancelled {
                    NSLog("[RustudioMCPKeepAlive] Updates ended: %@", error.localizedDescription)
                }
            }
            guard let self else { return }
            self.liveUpdatesTask = nil
            if self.backgroundActivitySession != nil {
                self.stopBackgroundLocation()
            }
        }
        NSLog("[RustudioMCPKeepAlive] Core Location background activity started")
    }

    private func stopBackgroundLocation() {
        let hadActivity = liveUpdatesTask != nil || backgroundActivitySession != nil
        liveUpdatesTask?.cancel()
        liveUpdatesTask = nil
        if #available(iOS 17.0, *) {
            (backgroundActivitySession as? CLBackgroundActivitySession)?.invalidate()
        }
        backgroundActivitySession = nil
        if hadActivity {
            NSLog("[RustudioMCPKeepAlive] Core Location background activity stopped")
        }
    }

    private func invalidateServiceSession() {
        if #available(iOS 18.0, *) {
            (serviceSession as? CLServiceSession)?.invalidate()
        }
        serviceSession = nil
    }
}

@_cdecl("rustudio_ios_mcp_background_keepalive_set_enabled")
public func rustudio_ios_mcp_background_keepalive_set_enabled(_ enabled: Int32, _ clientActive: Int32) {
    Task { @MainActor in
        RustudioMcpBackgroundKeepAlive.shared.setConfiguration(
            enabled: enabled != 0,
            clientActive: clientActive != 0
        )
    }
}
