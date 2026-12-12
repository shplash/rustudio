//
//  LiveFrameBridge.swift
//  Frames of the live Rustudio screen for Rustudio's MCP tools (iOS 27 and later).
//
//  Flow, as Apple's "Capturing screen content on iOS" sample does it:
//    SCContentSharingPicker.shared.presentForCurrentApplication()
//    -> the observer receives an SCContentFilter for this app
//    -> SCStream + addStreamOutput(self, type: .screen, sampleHandlerQueue:)
//    -> the latest complete CMSampleBuffer -> a JPEG
//
//  API names checked against Apple's ScreenCaptureKit documentation (2026):
//  `SCContentSharingPicker` (iOS 27.0+), `presentForCurrentApplication()`,
//  `SCStreamOutput` (iOS 27.0+), `SCStreamOutputType.screen` (iOS 27.0+),
//  `SCStreamFrameInfo.status` and `SCFrameStatus` (iOS 27.0+), and
//  `SCStream.addStreamOutput(_:type:sampleHandlerQueue:)` (iOS 27.0+).
//  `SCScreenshotManager` is listed for macOS 14.0 and Mac Catalyst 18.2 and not
//  for iOS, so a frame comes from a running stream, not a one-shot call.
//  `SCStreamConfiguration.capturesAudio`, `width` and `height` are iOS 27.0+,
//  but `minimumFrameInterval` and `captureResolution` are macOS and Mac
//  Catalyst only (the first build of this file failed on the former), so the
//  rate and size stay the system's defaults.
//
//  The picker is the in-app one, as RecordingBridge.swift uses: iOS limits it
//  to windows and layers this app owns, so a frame shows the live Rustudio
//  screen (the ribbon, the panels, Output and the 3D view, in Play too).
//  Showing other apps would take the full-display picker (`present()`), the
//  `screen-capture` background mode and, for persistent access, Apple's
//  com.apple.developer.persistent-content-capture entitlement; Rustudio claims
//  none of them. Nothing here sees another app's screen.
//
//  The deployment target is iOS 15, so every use is gated on iOS 27.
//  Nothing is invented: until the stream delivers a complete frame there is no
//  image, and `frameJSON` says which state the stream is in instead.
//  ScreenCaptureKit sends a frame when the screen changes, so a still screen
//  keeps the frame it last showed; `ageMs` says how long ago that was.
//
//  Not run on a device yet: see docs/LIVE-SCREEN.md.
//

import Foundation

let kLiveScreenOK: Int32 = 0
let kLiveScreenUnsupported: Int32 = 1 // iOS below 27, or no ScreenCaptureKit in the SDK
let kLiveScreenBusy: Int32 = 2 // picking, starting or streaming
let kLiveScreenNotStreaming: Int32 = 4 // stop with nothing running
let kLiveScreenUnavailable: Int32 = 5 // screen capture not allowed on this device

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
final class RustudioLiveScreenBridge: NSObject, SCStreamOutput, SCStreamDelegate {
    static let shared = RustudioLiveScreenBridge()

    enum State: String {
        case idle, picking, starting, streaming, failed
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
    private var stream: SCStream?
    // The last complete frame, kept as its sample buffer: nothing is encoded
    // until a tool asks for it, so no JPEG per frame is made. ScreenCaptureKit
    // sends a frame when the screen changes, and a still screen keeps this one.
    private var latestBuffer: CMSampleBuffer?
    private var latestSize: (width: Int, height: Int)?
    private var latestAt: Date?
    private var frames: UInt64 = 0
    private var lastError: String?
    // Main thread only; held so the picker's weak observer list keeps it alive.
    private var pickerObserver: RustudioLiveScreenPickerObserver?
    private var lifecycleObservers: [NSObjectProtocol] = []

    private override init() {
        super.init()
        lifecycleObservers.append(
            NotificationCenter.default.addObserver(
                forName: UIApplication.didEnterBackgroundNotification,
                object: nil,
                queue: .main
            ) { [weak self] _ in
                self?.appDidEnterBackground()
            }
        )
    }

    // MARK: - Entry points (called from the C entry points below)

    func start() -> Int32 {
        queue.sync { () -> Int32 in
            switch state {
            case .idle, .failed:
                break
            default:
                return kLiveScreenBusy
            }
            guard SCContentSharingPicker.shared.isAvailable else {
                lastError = "Screen capture is not allowed on this device"
                return kLiveScreenUnavailable
            }
            lastError = nil
            state = .picking
            DispatchQueue.main.async { [weak self] in self?.presentPicker() }
            return kLiveScreenOK
        }
    }

    func stop() -> Int32 {
        queue.sync { () -> Int32 in
            switch state {
            case .picking:
                state = .idle
                clearFrame()
                setPickerInactive()
                return kLiveScreenOK
            case .starting, .streaming:
                state = .idle
                clearFrame()
                setPickerInactive()
                if let running = stream {
                    stream = nil
                    running.stopCapture { _ in }
                }
                return kLiveScreenOK
            default:
                return kLiveScreenNotStreaming
            }
        }
    }

    func statusJSON() -> String {
        queue.sync { () -> String in statusLocked() }
    }

    /// The latest frame as a JPEG, or the status alone when no frame has
    /// arrived. Nothing is cached from an earlier run: the stream drops its
    /// frame when it stops. The JPEG is made here, when asked, rather than for
    /// every frame the stream delivers.
    func frameJSON() -> String {
        queue.sync { () -> String in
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

    private func presentPicker() {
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
        picker.presentForCurrentApplication()
    }

    fileprivate func pickerDidChoose(_ filter: SCContentFilter) {
        queue.async { self.beginCapture(filter) }
    }

    fileprivate func pickerCancelled() {
        queue.async {
            guard self.state == .picking else { return }
            self.lastError = "The screen picker was dismissed"
            self.state = .idle
            self.setPickerInactive()
        }
    }

    fileprivate func pickerFailed(_ error: Error) {
        queue.async { self.fail(error, stage: "picker") }
    }

    // MARK: - Stream (queue only)

    private func beginCapture(_ filter: SCContentFilter) {
        guard state == .picking else { return }
        state = .starting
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
            // A stop we asked for cleared the stream first; only a running one
            // fails here.
            if self.state == .starting || self.state == .streaming {
                self.fail(error, stage: "stream")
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

    private func appDidEnterBackground() {
        queue.async {
            switch self.state {
            case .picking:
                self.lastError = "Rustudio went to the background before a window was chosen"
            case .starting, .streaming:
                self.lastError = "Rustudio went to the background, so live frames stopped"
            default:
                // Nothing was being captured: nothing to stop.
                return
            }
            let running = self.stream
            self.state = .idle
            self.stream = nil
            self.clearFrame()
            running?.stopCapture { _ in }
            self.setPickerInactive()
        }
    }

    // MARK: - Helpers (queue only)

    private func statusLocked() -> String {
        json(statusObject())
    }

    /// The stream's state as JSON: no image, so asking for it is cheap.
    private func statusObject() -> [String: Any] {
        var info: [String: Any] = ["state": state.rawValue, "frames": NSNumber(value: frames)]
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

    private func fail(_ error: Error, stage: String) {
        let ns = error as NSError
        fail(
            message: "\(stage) failed (\(ns.domain) \(ns.code)): "
                + ns.localizedDescription
        )
    }

    private func fail(message: String) {
        let running = stream
        stream = nil
        clearFrame()
        lastError = message
        state = .failed
        running?.stopCapture { _ in }
        setPickerInactive()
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
public func rustudio_ios_live_start() -> Int32 {
    guard #available(iOS 27.0, *) else { return kLiveScreenUnsupported }
    return RustudioLiveScreenBridge.shared.start()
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
public func rustudio_ios_live_start() -> Int32 {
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
