//
//  RecordingBridge.swift
//  Native gameplay recording for Rustudio (iOS 27 and later).
//
//  Flow, as Apple's "Capturing screen content on iOS" sample does it:
//    SCContentSharingPicker.shared.presentForCurrentApplication()
//    -> the observer receives an SCContentFilter for this app
//    -> SCStream + addRecordingOutput(SCRecordingOutput) -> an MP4 on disk
//
//  API names checked against Apple's ScreenCaptureKit documentation and the
//  iPhoneOS 27.2 SDK headers: `shared`, `add(_:)`, `isActive`,
//  `presentForCurrentApplication()`,
//  `contentSharingPicker(_:didUpdateWith:for:)`,
//  `contentSharingPicker(_:didCancelFor:)`,
//  `contentSharingPickerStartDidFailWithError(_:)`. Info.plist declares
//  NSScreenCaptureUsageDescription, which the framework requires.
//
//  The deployment target is iOS 15, so every use is gated on iOS 27.
//  Microphone and app audio stay off. Files go to Documents/Recordings, which
//  UIFileSharingEnabled already exposes in the Files app. Nothing is deleted
//  automatically; a failed recording removes its own partial file.
//
//  Not compiled or run on a device yet: see docs/RECORDING.md.
//

import Foundation

let kRecordingOK: Int32 = 0
let kRecordingUnsupported: Int32 = 1 // iOS below 27
let kRecordingBusy: Int32 = 2 // picking, starting, recording or stopping
let kRecordingNoStorage: Int32 = 3 // less free space than a recording needs
let kRecordingNotRecording: Int32 = 4 // stop with nothing recording
let kRecordingUnavailable: Int32 = 5 // screen recording not allowed here

// ScreenCaptureKit first ships on iOS 27, and Xcode 26.6's iPhoneOS 26.5 SDK has
// no such module, so the recorder is compiled only where the SDK provides it.
// The C entry points exist either way, so Rust links and the app still builds.
#if canImport(ScreenCaptureKit)
import ScreenCaptureKit
import UIKit

@available(iOS 27.0, *)
final class RustudioRecordingBridge: NSObject, SCStreamDelegate, SCRecordingOutputDelegate {
    static let shared = RustudioRecordingBridge()

    enum State: String {
        case idle, picking, starting, recording, stopping, finished, failed
    }

    // Several minutes of 1080p H.264. Raise once a real recording is measured.
    private static let minimumFreeBytes: Int64 = 500 * 1024 * 1024
    private static let stopTimeoutSeconds: Double = 15

    // Every state change happens on this queue: callbacks from ScreenCaptureKit,
    // the picker and UIKit hop onto it, so this queue owns the state.
    private let queue = DispatchQueue(label: "io.github.rippelz.rustudio.recording")
    private var state: State = .idle
    private var recordingId: String?
    private var fileURL: URL?
    private var stream: SCStream?
    private var output: SCRecordingOutput?
    private var lastBytes = 0
    private var lastError: String?
    private var lastStopReason: String?
    private var stopTimeout: DispatchWorkItem?
    // Main thread only; held so the picker's weak observer list keeps it alive.
    private var pickerObserver: RustudioRecordingPickerObserver?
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
            case .idle, .finished, .failed:
                break
            default:
                return kRecordingBusy
            }
            guard SCContentSharingPicker.shared.isAvailable else {
                lastError = "Screen recording is not allowed on this device"
                return kRecordingUnavailable
            }
            guard RustudioRecordingBridge.hasFreeStorage() else {
                lastError = "Not enough free storage to start a recording"
                return kRecordingNoStorage
            }
            let id = UUID().uuidString
            recordingId = id
            fileURL = RustudioRecordingBridge.recordingsDirectory()
                .appendingPathComponent("\(id).mp4")
            lastBytes = 0
            lastError = nil
            lastStopReason = nil
            state = .picking
            DispatchQueue.main.async { [weak self] in self?.presentPicker() }
            return kRecordingOK
        }
    }

    /// Returns once the stop is under way; the file is final in `finished`.
    func stop(reason: String) -> Int32 {
        queue.sync { () -> Int32 in
            switch state {
            case .recording:
                return beginStop(reason: reason)
            case .stopping:
                return kRecordingOK
            case .picking, .starting:
                // The picker may still be on screen; ignore any late filter.
                lastError = "Stopped before the recording started"
                state = .idle
                recordingId = nil
                fileURL = nil
                setPickerInactive()
                return kRecordingOK
            default:
                return kRecordingNotRecording
            }
        }
    }

    func statusJSON() -> String {
        queue.sync { () -> String in
            var info: [String: Any] = ["state": state.rawValue]
            if let id = recordingId { info["id"] = id }
            if state == .finished, let url = fileURL {
                info["file"] = url.lastPathComponent
                info["bytes"] = lastBytes
            }
            if let error = lastError { info["error"] = error }
            if let reason = lastStopReason { info["stopReason"] = reason }
            guard let data = try? JSONSerialization.data(
                withJSONObject: info,
                options: [.sortedKeys]
            ), let text = String(data: data, encoding: .utf8) else {
                return "{\"state\":\"unknown\"}"
            }
            return text
        }
    }

    // MARK: - Picker (main thread entry, queue callbacks)

    private func presentPicker() {
        let picker = SCContentSharingPicker.shared
        if pickerObserver == nil {
            let observer = RustudioRecordingPickerObserver(owner: self)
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
            self.recordingId = nil
            self.fileURL = nil
            self.lastError = "The recording picker was dismissed"
            self.state = .idle
            self.setPickerInactive()
        }
    }

    fileprivate func pickerFailed(_ error: Error) {
        queue.async { self.fail(error, stage: "picker") }
    }

    // MARK: - Capture (queue only)

    private func beginCapture(_ filter: SCContentFilter) {
        guard state == .picking, let url = fileURL else { return }
        state = .starting

        let config = SCStreamConfiguration()
        config.capturesAudio = false // no microphone, no app audio

        let newStream = SCStream(filter: filter, configuration: config, delegate: self)
        let outputConfig = SCRecordingOutputConfiguration()
        outputConfig.outputURL = url
        let newOutput = SCRecordingOutput(configuration: outputConfig, delegate: self)
        do {
            // The header asks for the recording output before startCapture, so
            // the first sample reaches the file.
            try newStream.addRecordingOutput(newOutput)
        } catch {
            // Nothing is capturing yet: stop the stream and drop the attempt.
            newStream.stopCapture { _ in }
            fail(error, stage: "addRecordingOutput")
            return
        }
        stream = newStream
        output = newOutput
        newStream.startCapture { [weak self] error in
            guard let error else { return }
            self?.queue.async { self?.fail(error, stage: "startCapture") }
        }
    }

    private func beginStop(reason: String) -> Int32 {
        guard state == .recording, let current = stream else { return kRecordingNotRecording }
        state = .stopping
        lastStopReason = reason
        // stopCapture stops the recording output and finishes the file; the
        // delegate's didFinish callback is when the file is final.
        current.stopCapture { [weak self] error in
            guard let error else { return }
            self?.queue.async { self?.fail(error, stage: "stopCapture") }
        }
        let timeout = DispatchWorkItem { [weak self] in self?.stopTimedOut() }
        stopTimeout = timeout
        queue.asyncAfter(
            deadline: .now() + RustudioRecordingBridge.stopTimeoutSeconds,
            execute: timeout
        )
        return kRecordingOK
    }

    private func stopTimedOut() {
        guard state == .stopping else { return }
        fail(message: "Timed out while finalising the recording")
    }

    /// The recording output finished writing the file.
    private func finish() {
        guard state == .stopping || state == .recording || state == .starting,
              let url = fileURL
        else { return }
        stopTimeout?.cancel()
        stopTimeout = nil
        release()
        let attributes = try? FileManager.default.attributesOfItem(atPath: url.path)
        let bytes = (attributes?[.size] as? NSNumber)?.intValue ?? 0
        guard bytes > 0 else {
            try? FileManager.default.removeItem(at: url)
            lastError = "The recording file is empty"
            state = .failed
            setPickerInactive()
            return
        }
        lastBytes = bytes
        state = .finished
        setPickerInactive()
    }

    private func appDidEnterBackground() {
        queue.async {
            switch self.state {
            case .recording:
                _ = self.beginStop(reason: "the app entered the background")
            case .picking, .starting:
                self.fail(message: "The app went to the background before recording started")
            default:
                // A stop already under way is left to finish on its own.
                break
            }
        }
    }

    private var isActive: Bool {
        switch state {
        case .picking, .starting, .recording, .stopping: return true
        default: return false
        }
    }

    private func fail(_ error: Error, stage: String) {
        let ns = error as NSError
        fail(
            message: "\(stage) failed (\(ns.domain) \(ns.code)): "
                + ns.localizedDescription
        )
    }

    /// Removes the partial file, so a failure never leaves something that looks
    /// like a finished recording.
    private func fail(message: String) {
        guard isActive else { return }
        stopTimeout?.cancel()
        stopTimeout = nil
        if let running = stream {
            running.stopCapture { _ in }
        }
        if let url = fileURL {
            try? FileManager.default.removeItem(at: url)
        }
        lastError = message
        state = .failed
        release()
        setPickerInactive()
    }

    private func release() {
        stream = nil
        output = nil
    }

    private func setPickerInactive() {
        DispatchQueue.main.async { SCContentSharingPicker.shared.isActive = false }
    }

    // MARK: - Delegates

    func recordingOutputDidStartRecording(_ recordingOutput: SCRecordingOutput) {
        queue.async {
            if self.state == .starting { self.state = .recording }
        }
    }

    func recordingOutput(_ recordingOutput: SCRecordingOutput, didFailWithError error: Error) {
        queue.async { self.fail(error, stage: "recording") }
    }

    func recordingOutputDidFinishRecording(_ recordingOutput: SCRecordingOutput) {
        queue.async { self.finish() }
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        queue.async {
            // A stop we asked for ends in recordingOutputDidFinishRecording.
            if self.state == .starting || self.state == .recording {
                self.fail(error, stage: "stream")
            }
        }
    }

    // MARK: - Storage

    private static func recordingsDirectory() -> URL {
        let documents = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
        let directory = documents.appendingPathComponent("Recordings", isDirectory: true)
        try? FileManager.default.createDirectory(
            at: directory,
            withIntermediateDirectories: true
        )
        return directory
    }

    private static func hasFreeStorage() -> Bool {
        let values = try? recordingsDirectory()
            .resourceValues(forKeys: [.volumeAvailableCapacityForImportantUsageKey])
        guard let free = values?.volumeAvailableCapacityForImportantUsage else { return false }
        return free >= minimumFreeBytes
    }
}

@available(iOS 27.0, *)
final class RustudioRecordingPickerObserver: NSObject, SCContentSharingPickerObserver {
    private weak var owner: RustudioRecordingBridge?

    init(owner: RustudioRecordingBridge) {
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

@_cdecl("rustudio_ios_recording_start")
public func rustudio_ios_recording_start() -> Int32 {
    guard #available(iOS 27.0, *) else { return kRecordingUnsupported }
    return RustudioRecordingBridge.shared.start()
}

@_cdecl("rustudio_ios_recording_stop")
public func rustudio_ios_recording_stop() -> Int32 {
    guard #available(iOS 27.0, *) else { return kRecordingUnsupported }
    return RustudioRecordingBridge.shared.stop(reason: "stopped on request")
}

/// A `strdup`'d JSON string; Rust frees it with `rustudio_ios_free_str`.
@_cdecl("rustudio_ios_recording_status")
public func rustudio_ios_recording_status() -> UnsafeMutablePointer<CChar>? {
    guard #available(iOS 27.0, *) else { return strdup("{\"state\":\"unsupported\"}") }
    return strdup(RustudioRecordingBridge.shared.statusJSON())
}


#else

// Built with an SDK older than iOS 27, so ScreenCaptureKit is absent and the
// recorder cannot be compiled in. These still link, and report "unsupported".

@_cdecl("rustudio_ios_recording_start")
public func rustudio_ios_recording_start() -> Int32 {
    kRecordingUnsupported
}

@_cdecl("rustudio_ios_recording_stop")
public func rustudio_ios_recording_stop() -> Int32 {
    kRecordingUnsupported
}

@_cdecl("rustudio_ios_recording_status")
public func rustudio_ios_recording_status() -> UnsafeMutablePointer<CChar>? {
    strdup("{\"state\":\"unsupported\"}")
}
#endif
