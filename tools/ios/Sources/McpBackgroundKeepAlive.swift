//
//  McpBackgroundKeepAlive.swift
//  Optional iOS background servicing for Rustudio's MCP server.
//
//  This adapts Minis' single-session Core Location keep-alive pattern. The
//  person must opt in from MCP settings. The service arms 15 seconds after
//  backgrounding, shows Apple's location-use indicator, and stops on foreground
//  return or when MCP/the setting is disabled. Update payloads are discarded:
//  no coordinates are read, stored, logged or sent.
//

import CoreLocation
import Foundation
import UIKit

@MainActor
private final class RustudioMcpBackgroundKeepAlive: NSObject, CLLocationManagerDelegate {
    static let shared = RustudioMcpBackgroundKeepAlive()

    private let locationManager = CLLocationManager()
    private var enabled = false
    private var appIsInBackground = UIApplication.shared.applicationState == .background
    private var armTimer: Timer?
    private var backgroundActivitySession: AnyObject?
    private var serviceSession: AnyObject?
    private var liveUpdatesTask: Task<Void, Never>?
    private var observers: [NSObjectProtocol] = []
    private let armDelay: TimeInterval = 15

    private override init() {
        super.init()
        locationManager.delegate = self
        installLifecycleObservers()
    }

    func setEnabled(_ value: Bool) {
        guard enabled != value else { return }
        enabled = value
        NSLog("[RustudioMCPKeepAlive] enabled=%@", value ? "yes" : "no")
        guard value else {
            stopBackgroundLocation()
            invalidateServiceSession()
            return
        }
        // Ask only after explicit opt-in, and only while Rustudio is foregrounded.
        if !appIsInBackground {
            requestOrPrepareAuthorization()
        } else {
            scheduleBackgroundArm()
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
        guard CLLocationManager.locationServicesEnabled() else {
            NSLog("[RustudioMCPKeepAlive] Location Services are disabled")
            return
        }
        switch locationManager.authorizationStatus {
        case .notDetermined:
            locationManager.requestWhenInUseAuthorization()
        case .authorizedWhenInUse, .authorizedAlways:
            prepareServiceSession()
            if appIsInBackground { scheduleBackgroundArm() }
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
            if appIsInBackground { scheduleBackgroundArm() }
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
        // iOS 18+ supports an explicit service-session declaration. iOS 17
        // uses Core Location's implicit When In Use authorization behavior.
        if #available(iOS 18.0, *), serviceSession == nil {
            serviceSession = CLServiceSession(authorization: .whenInUse)
        }
    }

    private func enteredBackground() {
        appIsInBackground = true
        guard enabled else { return }
        scheduleBackgroundArm()
    }

    private func enteredForeground() {
        appIsInBackground = false
        armTimer?.invalidate()
        armTimer = nil
        stopBackgroundLocation()
    }

    private func scheduleBackgroundArm() {
        guard enabled, appIsInBackground, armTimer == nil, liveUpdatesTask == nil else { return }
        NSLog("[RustudioMCPKeepAlive] arming in %ds", Int(armDelay))
        let timer = Timer(timeInterval: armDelay, repeats: false) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self else { return }
                self.armTimer = nil
                guard self.enabled, self.appIsInBackground else { return }
                self.startBackgroundLocation()
            }
        }
        armTimer = timer
        RunLoop.main.add(timer, forMode: .common)
    }

    private func startBackgroundLocation() {
        guard enabled, appIsInBackground, liveUpdatesTask == nil else { return }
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

        // The OS-visible Core Location activity indicator is intentional.
        backgroundActivitySession = CLBackgroundActivitySession()
        liveUpdatesTask = Task { @MainActor [weak self] in
            do {
                for try await _ in CLLocationUpdate.liveUpdates(.otherNavigation) {
                    guard let self, self.enabled, self.appIsInBackground, !Task.isCancelled else {
                        break
                    }
                    // Do not inspect any update field. Location is not part of
                    // Rustudio's MCP keep-alive data or network protocol.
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
        armTimer?.invalidate()
        armTimer = nil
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
public func rustudio_ios_mcp_background_keepalive_set_enabled(_ enabled: Int32) {
    Task { @MainActor in
        RustudioMcpBackgroundKeepAlive.shared.setEnabled(enabled != 0)
    }
}
