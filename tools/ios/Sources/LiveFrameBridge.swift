//
//  LiveFrameBridge.swift
//  Frames of the live Rustudio screen for Rustudio's MCP tools (iOS 27 and later).
//
//  Flow, as Apple's "Capturing screen content on iOS" sample does it:
//    SCContentSharingPicker.shared.presentForCurrentApplication() (scope app)
//    or .present() (scope display)
//    -> the observer receives an SCContentFilter
//    -> SCStream + addStreamOutput(self, type: .screen, sampleHandlerQueue:)
//    -> the latest complete CMSampleBuffer -> a JPEG
//
//  API names checked against Apple's ScreenCaptureKit documentation (2026):
//  `SCContentSharingPicker` (iOS 27.0+), `presentForCurrentApplication()`,
//  `present()`, `SCStreamOutput` (iOS 27.0+), `SCStreamOutputType.screen`
//  (iOS 27.0+), `SCStreamFrameInfo.status` and `SCFrameStatus` (iOS 27.0+),
//  and `SCStream.addStreamOutput(_:type:sampleHandlerQueue:)` (iOS 27.0+).
//  `SCScreenshotManager` is macOS and Mac Catalyst only, so a frame comes from
//  a running stream. `minimumFrameInterval` and `captureResolution` are macOS
//  and Mac Catalyst only too, so the rate and size stay the system's defaults.
//
//  One capture session, one Apple picker. The `SCContentFilter` the picker
//  returns is kept for the session: the stream is rebuilt from it after a
//  background or a failure without showing the picker again (the sample rebuilds
//  streams from one filter the same way). Only `stop` ends the session and
//  forgets the filter, so the next `start` presents the picker again. See
//  docs/LIVE-SCREEN.md, "The capture session".
//
//  Scope: `app` (default) is the in-app picker, which iOS limits to windows
//  and layers this app owns; `display` is the full-display picker, with the
//  wider privacy meaning (the whole iPhone screen, Minis included) and the
//  `screen-capture` background mode that Info.plist declares. A running
//  session keeps its scope; changing it takes a `stop` first, so capture is
//  never silently widened.
//
//  The deployment target is iOS 15, so every use is gated on iOS 27.
//  Nothing is invented: a frame is only served while the stream is streaming,
//  and `ageMs` says how long ago it arrived. ScreenCaptureKit sends a frame
//  when the screen changes, so a still screen keeps the frame it last showed.
//
//  Not run on a device yet: see docs/LIVE-SCREEN.md.
//

import Foundation

let kLiveScreenOK: Int32 = 0
let kLiveScreenUnsupported: Int32 = 1 // iOS below 27, or no ScreenCaptureKit in the SDK
let kLiveScreenBusy: Int32 = 2 // picking, starting, streaming or suspended
let kLiveScreenNotStreaming: Int32 = 4 // stop with nothing running
let kLiveScreenUnavailable: Int32 = 5 // screen capture not allowed on this device
let kLiveScreenBadScope: Int32 = 6 // not "app" or "display"
let kLiveScreenScopeMismatch: Int32 = 7 // running with the other scope; stop first

// ScreenCaptureKit first ships on iOS 27, and Xcode 26.6's iPhoneOS 26.5 SDK has
// no such module, so the stream is compiled only where the SDK provides it.
// The C entry points exist either way, so Rust links and the app still builds.
#if canImport(ScreenCaptureKit)
import CoreImage
import CoreMedia
import CoreVideo
import ScreenCaptureKit
import UIKit

@available(iOS 27.0, *)
enum RustudioCaptureScope: String {
    case app
    case display
}

@available(iOS 27.0, *)
final class RustudioLiveScreenBridge: NSObject, SCStreamOutput, SCStreamDelegate {
    static let shared = RustudioLiveScreenBridge()

    enum State: String {
        case idle, picking, starting, streaming, suspended, failed
    }

    // At most 1280 wide, the cap shot_result applies, so a frame reads without
    // filling a tool result. JPEG, because frames are asked for again and again.
    private static let maximumWidth = 1280
    private static let jpegQuality: CGFloat = 0.7

    // Every state change happens on this queue: the picker's callbacks and
    // Rust's calls hop onto it.
    private let queue = DispatchQueue(label: "io.github.rippelz.rustudio.live")
    // Screen sample buffers arrive here, so a frame never waits on Rust.
    private let frameQueue = DispatchQueue(label: "io.github.rippelz.rustudio.live.frames")
    private let ciContext = CIContext()

    private var state: State = .idle
    /// The capture session's selection, kept until `stop` (one picker per session).
    private var filter: SCContentFilter?
    private var scope: RustudioCaptureScope = .app
    private var stream: SCStream?
    /// When the stream last started (a rebuilt stream in the same session counts).
    private var streamStartedAt: Date?
    /// 1 for each selection: the session the frames belong to.
    private var session: UInt64 = 0
    /// How many times Apple's picker was presented: the interruptions.
    private var pickerPresentations: UInt64 = 0
    private var lastPickerReason: String?
    private var background = false
    // The last complete frame, kept as its sample buffer: nothing is encoded
    // until a tool asks for it, so no JPEG per frame is made.
    private var latestBuffer: CMSampleBuffer?
    private var latestSize: (width: Int, height: Int)?
    private var latestAt: Date?
    private var frames: UInt64 = 0
    private var lastError: String?
    private var lastTransition: String?
    private var lastTransitionAt: Date?
    // Main thread only; held so the picker's weak observer list keeps it alive.
    private var pickerObserver: RustudioLiveScreenPickerObserver?
    private var lifecycleObservers: [NSObjectProtocol] = []

    private override init() {
        super.init()
        let center = NotificationCenter.default
        lifecycleObservers.append(
            center.addObserver(
                forName: UIApplication.didEnterBackgroundNotification,
                object: nil,
                queue: .main
            ) { [weak self] _ in
                self?.appDidEnterBackground()
            }
        )
        lifecycleObservers.append(
            center.addObserver(
                forName: UIApplication.willEnterForegroundNotification,
                object: nil,
                queue: .main
            ) { [weak self] _ in
                self?.appWillEnterForeground()
            }
        )
    }

    // MARK: - Entry points (called from the C entry points below)

    /// `scope`: "app" (the default) or "display". One picker per session.
    func start(scope requested: String) -> Int32 {
        queue.sync { () -> Int32 in
            guard let requested = RustudioCaptureScope(rawValue: requested) else {
                lastError = "Unknown capture scope \"\(requested)\" (use \"app\" or \"display\")"
                log("start: bad scope \"\(requested)\"")
                return kLiveScreenBadScope
            }
            if state != .idle && requested != scope {
                lastError =
                    "Capture is already on with scope \"\(scope.rawValue)\"; stop it before switching to \"\(requested.rawValue)\""
                log("start: scope mismatch requested=\(requested.rawValue) current=\(scope.rawValue)")
                return kLiveScreenScopeMismatch
            }
            switch state {
            case .picking, .starting, .streaming:
                // Idempotent: the picker is up, the stream is starting, or it
                // is running. Never a second picker.
                log("start: already \(state.rawValue), no picker")
                return kLiveScreenOK
            case .suspended:
                // The selection is kept: rebuild the stream with no picker.
                if background {
                    log("start: suspended in the background, waiting for Rustudio")
                    return kLiveScreenOK
                }
                guard let filter else {
                    log("start: suspended without a filter, presenting the picker")
                    return presentPicker(scope: requested, reason: "suspended without a selection")
                }
                beginCapture(filter, scope: requested, reason: "foreground with the kept selection")
                return kLiveScreenOK
            case .idle, .failed:
                if let filter {
                    beginCapture(filter, scope: scope, reason: "retry with the kept selection")
                    return kLiveScreenOK
                }
                return presentPicker(scope: requested, reason: "no selection for this session")
            }
        }
    }

    /// Ends the session: stops the stream and forgets the selection, so the
    /// next start presents Apple's picker again.
    func stop() -> Int32 {
        queue.sync { () -> Int32 in
            guard state != .idle else { return kLiveScreenNotStreaming }
            let running = stream
            stream = nil
            streamStartedAt = nil
            filter = nil
            clearFrame()
            state = .idle
            lastError = nil
            setPickerInactive()
            running?.stopCapture { _ in }
            log("stop: session ended, selection forgotten")
            return kLiveScreenOK
        }
    }

    func statusJSON() -> String {
        queue.sync { () -> String in statusLocked() }
    }

    /// The latest frame as a JPEG, only while the stream is streaming; the
    /// status alone otherwise (suspended, stopped, failed: no stale frame).
    func frameJSON() -> String {
        queue.sync { () -> String in
            guard state == .streaming else { return statusLocked() }
            guard let buffer = latestBuffer, let at = latestAt else {
                return statusLocked()
            }
            guard let pixels = CMSampleBufferGetImageBuffer(buffer), let frame = jpeg(from: pixels) else {
                var info = statusObject()
                info["error"] = "The last frame didn't make a JPEG"
                return json(info)
            }
            var info = statusObject()
            info["image"] = frame.data.base64EncodedString()
            info["mimeType"] = "image/jpeg"
            info["bytes"] = frame.data.count
            info["ageMs"] = Int(Date().timeIntervalSince(at) * 1000)
            info["width"] = frame.width
            info["height"] = frame.height
            return json(info)
        }
    }

    // MARK: - Picker (main thread entry, queue callbacks)

    private func presentPicker(scope requested: RustudioCaptureScope, reason: String) -> Int32 {
        guard SCContentSharingPicker.shared.isAvailable else {
            lastError = "Screen capture is not allowed on this device"
            log("picker: not available")
            return kLiveScreenUnavailable
        }
        scope = requested
        lastError = nil
        state = .picking
        pickerPresentations += 1
        lastPickerReason = reason
        log("picker: presenting for scope=\(requested.rawValue) reason=\(reason)")
        DispatchQueue.main.async { [weak self] in self?.presentPickerOnMain(reason: reason) }
        return kLiveScreenOK
    }

    private func presentPickerOnMain(reason: String) {
        // UIKit shows the picker only from the foreground app; saying so beats
        // waiting in "picking" for a picker that never appears.
        guard UIApplication.shared.applicationState == .active else {
            queue.async {
                guard self.state == .picking else { return }
                self.fail(message: "Rustudio is in the background, so Apple's picker can't appear; bring Rustudio to the foreground and call screen_capture_start again")
            }
            return
        }
        let picker = SCContentSharingPicker.shared
        if pickerObserver == nil {
            let observer = RustudioLiveScreenPickerObserver(owner: self)
            pickerObserver = observer
            picker.add(observer)
        }
        picker.isActive = true
        switch scope {
        case .app:
            picker.presentForCurrentApplication()
        case .display:
            picker.present()
        }
        log("picker: on screen for scope=\(scope.rawValue) reason=\(reason)")
    }

    fileprivate func pickerDidChoose(_ filter: SCContentFilter) {
        queue.async { self.beginCapture(filter, scope: self.scope, reason: "the person's pick") }
    }

    fileprivate func pickerCancelled() {
        queue.async {
            guard self.state == .picking else { return }
            self.lastError = "The screen picker was dismissed"
            self.state = .idle
            self.setPickerInactive()
            self.log("picker: dismissed")
        }
    }

    fileprivate func pickerFailed(_ error: Error) {
        queue.async { self.fail(error, stage: "picker") }
    }

    // MARK: - Stream (queue only)

    private func beginCapture(_ filter: SCContentFilter, scope requested: RustudioCaptureScope, reason: String) {
        guard state == .picking || state == .suspended || state == .failed else {
            log("stream: begin ignored in \(state.rawValue)")
            return
        }
        let newSession = state != .suspended && state != .failed
        self.filter = filter
        scope = requested
        state = .starting
        if newSession {
            session += 1
            frames = 0
        }
        lastError = nil
        streamStartedAt = Date()
        log("stream: starting session=\(session) scope=\(requested.rawValue) reason=\(reason)")
        let config = SCStreamConfiguration()
        config.capturesAudio = false // frames only: no microphone, no app audio
        // `minimumFrameInterval` and `captureResolution` are macOS and Mac
        // Catalyst only (Apple's pages list no iOS), so the rate and size stay
        // the system's defaults, and a frame is JPEG'd only when one is asked
        // for.
        let newStream = SCStream(filter: filter, configuration: config, delegate: self)
        do {
            try newStream.addStreamOutput(self, type: .screen, sampleHandlerQueue: frameQueue)
        } catch {
            newStream.stopCapture { _ in }
            fail(error, stage: "addStreamOutput")
            return
        }
        stream = newStream
        newStream.startCapture { [weak self] error in
            guard let error else { return }
            self?.queue.async { self?.fail(error, stage: "startCapture") }
        }
    }

    // MARK: - SCStreamOutput (frameQueue)

    func stream(
        _ stream: SCStream,
        didOutputSampleBuffer sampleBuffer: CMSampleBuffer,
        of outputType: SCStreamOutputType
    ) {
        guard outputType == .screen else { return }
        // `.complete` is a whole new image; `.idle` means the screen didn't
        // change, and no sample arrives for that.
        guard let attachments = CMSampleBufferGetSampleAttachmentsArray(
            sampleBuffer,
            createIfNecessary: false
        ) as? [[SCStreamFrameInfo: Any]],
            let first = attachments.first,
            let statusRaw = first[.status] as? Int,
            let status = SCFrameStatus(rawValue: statusRaw),
            status == .complete,
            let pixels = CMSampleBufferGetImageBuffer(sampleBuffer)
        else { return }
        let size = (width: CVPixelBufferGetWidth(pixels), height: CVPixelBufferGetHeight(pixels))
        queue.async {
            guard self.state == .starting || self.state == .streaming else { return }
            self.state = .streaming
            // Only the latest frame is kept: the one before it is released here.
            self.latestBuffer = sampleBuffer
            self.latestSize = size
            self.latestAt = Date()
            self.frames += 1
        }
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        queue.async {
            guard self.stream === stream else { return }
            // A stop we asked for cleared the stream first; only a running one
            // fails here. In the background the selection is kept, so the next
            // start (or the foreground) rebuilds the stream without a picker.
            if self.state == .starting || self.state == .streaming {
                self.stream = nil
                self.clearFrame()
                if self.background {
                    self.state = .suspended
                    self.lastError = "The screen stream stopped in the background: \(error.localizedDescription)"
                    self.log("stream: stopped in the background, selection kept")
                } else {
                    self.fail(error, stage: "stream")
                }
            }
        }
    }

    private struct FrameJPEG {
        let data: Data
        let width: Int
        let height: Int
    }

    private func jpeg(from pixels: CVPixelBuffer) -> FrameJPEG? {
        let image = CIImage(cvPixelBuffer: pixels)
        let width = image.extent.width
        guard width >= 1 else { return nil }
        let scale = min(1, CGFloat(RustudioLiveScreenBridge.maximumWidth) / width)
        let scaled = scale < 1
            ? image.transformed(by: CGAffineTransform(scaleX: scale, y: scale))
            : image
        guard let cg = ciContext.createCGImage(scaled, from: scaled.extent),
              let data = UIImage(cgImage: cg).jpegData(
                  compressionQuality: RustudioLiveScreenBridge.jpegQuality
              )
        else { return nil }
        return FrameJPEG(data: data, width: cg.width, height: cg.height)
    }

    // MARK: - Lifecycle

    /// Apple's iOS sample: `screen-capture` is what keeps a full-display stream
    /// running while the app isn't frontmost. An in-app stream has nothing to
    /// show then (Rustudio's own window is not on screen), so it is stopped and
    /// the selection kept.
    private func appDidEnterBackground() {
        queue.async {
            self.background = true
            switch self.state {
            case .picking:
                self.lastError = "Rustudio went to the background before a window was chosen"
                self.state = .idle
                self.setPickerInactive()
                self.log("background: while picking, picker dismissed")
            case .streaming, .starting:
                if self.scope == .display {
                    // Keep the stream: the `screen-capture` background mode is
                    // what lets a full-display capture survive backgrounding.
                    self.clearFrame()
                    self.log("background: display scope keeps the stream")
                } else {
                    let running = self.stream
                    self.stream = nil
                    self.state = .suspended
                    self.clearFrame()
                    running?.stopCapture { _ in }
                    self.log("background: app scope stopped, selection kept")
                }
            case .suspended, .idle, .failed:
                self.log("background: nothing running (\(self.state.rawValue))")
            }
        }
    }

    private func appWillEnterForeground() {
        queue.async {
            self.background = false
            switch self.state {
            case .suspended:
                guard let filter = self.filter else {
                    self.state = .idle
                    self.log("foreground: no selection, idle")
                    return
                }
                self.beginCapture(filter, scope: self.scope, reason: "the app came back to the front")
            case .streaming, .starting, .picking:
                self.log("foreground: still \(self.state.rawValue), no picker")
            case .idle, .failed:
                self.log("foreground: \(self.state.rawValue), no picker")
            }
        }
    }

    // MARK: - Helpers (queue only)

    private func statusLocked() -> String {
        json(statusObject())
    }

    /// The stream's state as JSON: no image, so asking for it is cheap.
    private func statusObject() -> [String: Any] {
        var info: [String: Any] = [
            "state": state.rawValue,
            "frames": NSNumber(value: frames),
            "session": NSNumber(value: session),
            "scope": scope.rawValue,
            "background": background,
            "filterKept": filter != nil,
            "pickerPresentations": NSNumber(value: pickerPresentations),
        ]
        if let reason = lastPickerReason { info["lastPickerReason"] = reason }
        if let transition = lastTransition { info["transition"] = transition }
        if let at = lastTransitionAt {
            info["transitionAgeMs"] = Int(Date().timeIntervalSince(at) * 1000)
        }
        if let started = streamStartedAt {
            info["streamAgeMs"] = Int(Date().timeIntervalSince(started) * 1000)
        }
        if let size = latestSize {
            info["width"] = size.width
            info["height"] = size.height
        }
        if let at = latestAt {
            info["ageMs"] = Int(Date().timeIntervalSince(at) * 1000)
        }
        if let error = lastError { info["error"] = error }
        return info
    }

    private func json(_ info: [String: Any]) -> String {
        guard let data = try? JSONSerialization.data(withJSONObject: info, options: [.sortedKeys]),
              let text = String(data: data, encoding: .utf8)
        else {
            return "{\"state\":\"unknown\"}"
        }
        return text
    }

    private func clearFrame() {
        latestBuffer = nil
        latestSize = nil
        latestAt = nil
    }

    /// Every transition, and why the picker was presented: `screen_capture_status`
    /// reports the last one, and NSLog keeps the sequence for diagnosis.
    private func log(_ text: String) {
        lastTransition = text
        lastTransitionAt = Date()
        NSLog(
            "[RustudioLiveScreen] session=%llu state=%@ scope=%@ background=%@ pickers=%llu %@",
            session,
            state.rawValue,
            scope.rawValue,
            background ? "yes" : "no",
            pickerPresentations,
            text
        )
    }

    private func fail(_ error: Error, stage: String) {
        let ns = error as NSError
        fail(
            message: "\(stage) failed (\(ns.domain) \(ns.code)): "
                + ns.localizedDescription
        )
    }

    /// A failure keeps the selection: the next start retries with it instead of
    /// asking the person again ('failed' is not a new session).
    private func fail(message: String) {
        let running = stream
        stream = nil
        streamStartedAt = nil
        clearFrame()
        lastError = message
        state = .failed
        running?.stopCapture { _ in }
        setPickerInactive()
        log("failed: \(message)")
    }

    private func setPickerInactive() {
        DispatchQueue.main.async { SCContentSharingPicker.shared.isActive = false }
    }
}

@available(iOS 27.0, *)
final class RustudioLiveScreenPickerObserver: NSObject, SCContentSharingPickerObserver {
    private weak var owner: RustudioLiveScreenBridge?

    init(owner: RustudioLiveScreenBridge) {
        self.owner = owner
        super.init()
    }

    func contentSharingPicker(
        _ picker: SCContentSharingPicker,
        didUpdateWith filter: SCContentFilter,
        for stream: SCStream?
    ) {
        owner?.pickerDidChoose(filter)
    }

    func contentSharingPicker(
        _ picker: SCContentSharingPicker,
        didCancelFor stream: SCStream?
    ) {
        owner?.pickerCancelled()
    }

    func contentSharingPickerStartDidFailWithError(_ error: Error) {
        owner?.pickerFailed(error)
    }
}

// MARK: - C entry points (declared for Rust in crates/rustudio-core/src/ios_ffi.rs)

@_cdecl("rustudio_ios_live_start")
public func rustudio_ios_live_start(_ scope: UnsafePointer<CChar>?) -> Int32 {
    guard #available(iOS 27.0, *) else { return kLiveScreenUnsupported }
    let requested = scope.map { String(cString: $0) } ?? "app"
    return RustudioLiveScreenBridge.shared.start(scope: requested.isEmpty ? "app" : requested)
}

@_cdecl("rustudio_ios_live_stop")
public func rustudio_ios_live_stop() -> Int32 {
    guard #available(iOS 27.0, *) else { return kLiveScreenUnsupported }
    return RustudioLiveScreenBridge.shared.stop()
}

/// A `strdup`'d JSON string; Rust frees it with `rustudio_ios_free_str`.
@_cdecl("rustudio_ios_live_status")
public func rustudio_ios_live_status() -> UnsafeMutablePointer<CChar>? {
    guard #available(iOS 27.0, *) else { return strdup("{\"state\":\"unsupported\"}") }
    return strdup(RustudioLiveScreenBridge.shared.statusJSON())
}

/// A `strdup`'d JSON string holding the latest frame as base64 JPEG in
/// `image`, or the stream state when no frame has arrived.
@_cdecl("rustudio_ios_live_frame")
public func rustudio_ios_live_frame() -> UnsafeMutablePointer<CChar>? {
    guard #available(iOS 27.0, *) else { return strdup("{\"state\":\"unsupported\"}") }
    return strdup(RustudioLiveScreenBridge.shared.frameJSON())
}

#else

// Built with an SDK older than iOS 27, so ScreenCaptureKit is absent and the
// stream cannot be compiled in. These still link, and report "unsupported".

@_cdecl("rustudio_ios_live_start")
public func rustudio_ios_live_start(_ scope: UnsafePointer<CChar>?) -> Int32 {
    kLiveScreenUnsupported
}

@_cdecl("rustudio_ios_live_stop")
public func rustudio_ios_live_stop() -> Int32 {
    kLiveScreenUnsupported
}

@_cdecl("rustudio_ios_live_status")
public func rustudio_ios_live_status() -> UnsafeMutablePointer<CChar>? {
    strdup("{\"state\":\"unsupported\"}")
}

@_cdecl("rustudio_ios_live_frame")
public func rustudio_ios_live_frame() -> UnsafeMutablePointer<CChar>? {
    strdup("{\"state\":\"unsupported\"}")
}

#endif
