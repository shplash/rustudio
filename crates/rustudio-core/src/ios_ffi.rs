//! FFI bindings to the native Swift/UIKit bridge (`tools/ios/Sources/IosBridge.swift`).
//!
//! Only compiled for `target_os = "ios"`. The companion Swift file exports
//! `@_cdecl("rustudio_ios_*")` symbols linked into the iOS app bundle.

use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::path::PathBuf;

unsafe extern "C" {
    fn rustudio_ios_free_str(ptr: *mut c_char);

    fn rustudio_ios_safe_insets(out_ltrb: *mut f32);
    fn rustudio_ios_ime_height() -> f32;
    fn rustudio_ios_take_input_blurred() -> bool;
    fn rustudio_ios_show_keyboard();
    fn rustudio_ios_hide_keyboard();
    fn rustudio_ios_set_keyboard_accessory_hidden(hidden: bool);
    fn rustudio_ios_set_orientation(mode: u8);
    fn rustudio_ios_haptic(kind: u8);

    fn rustudio_ios_clipboard_set(text: *const c_char);
    fn rustudio_ios_clipboard_get() -> *mut c_char;
    fn rustudio_ios_share_text(title: *const c_char, text: *const c_char) -> bool;
    fn rustudio_ios_open_url(url: *const c_char);

    fn rustudio_ios_low_memory() -> bool;
    fn rustudio_ios_memory_stats(out_footprint_mb: *mut u64, out_avail_mb: *mut u64);
    fn rustudio_ios_memory_breakdown(
        out_heap_used_mb: *mut u64,
        out_heap_alloc_mb: *mut u64,
        out_metal_mb: *mut u64,
    );
    fn rustudio_ios_take_pending_open_url() -> *mut c_char;

    /// Presents `UIDocumentPickerViewController` on the main queue and blocks
    /// the calling worker thread until the user selects or cancels.
    ///
    /// - `mode`: 0 = pick single file, 1 = pick multiple files, 2 = pick folder,
    ///   3 = save file (picks destination folder / filename in Documents or Files).
    /// - `extensions_csv`: comma-separated file extensions (e.g. `"rbxl,rbxlx"`), or empty.
    /// Returns a newly allocated UTF-8 string (newline-separated paths) or null on cancel.
    fn rustudio_ios_file_dialog(
        mode: u8,
        title: *const c_char,
        default_name: *const c_char,
        extensions_csv: *const c_char,
    ) -> *mut c_char;

    fn rustudio_ios_alert(title: *const c_char, body: *const c_char);

    /// ScreenCaptureKit gameplay recording (`RecordingBridge.swift`): 0 started,
    /// 1 iOS below 27, 2 already recording, 3 too little free storage,
    /// 4 stop requested while nothing is recording, 5 screen recording not
    /// allowed on this device.
    fn rustudio_ios_recording_start() -> i32;
    fn rustudio_ios_recording_stop() -> i32;
    /// The recording state as JSON: `state`, `id`, `file` (its name in the
    /// app's Documents/Recordings folder), `bytes`, `error`, `stopReason`.
    fn rustudio_ios_recording_status() -> *mut c_char;

    /// ScreenCaptureKit live screen frames (`LiveFrameBridge.swift`): 0 started
    /// (or already running: one picker per session), 1 iOS below 27 (or an SDK
    /// without ScreenCaptureKit), 2 already picking, starting, streaming or
    /// suspended, 4 stop with nothing running, 5 screen capture not allowed on
    /// this device, 6 an unknown scope, 7 already running with the other scope.
    /// `scope` is "app" (this app's windows and layers) or "display" (the whole
    /// display: the full-display picker).
    fn rustudio_ios_live_start(scope: *const c_char) -> i32;
    fn rustudio_ios_live_stop() -> i32;
    /// The stream state as JSON: `state` (idle / picking / starting /
    /// streaming / suspended / failed), `frames`, `session`, `scope`,
    /// `background`, `filterKept`, `pickerPresentations`, the last picker
    /// reason and transition, and when frames have arrived `width`, `height`
    /// and `ageMs`, else `error`.
    fn rustudio_ios_live_status() -> *mut c_char;
    /// The latest frame as JSON: the status above plus `image` (the frame as
    /// base64 JPEG), `mimeType` and `bytes`; without a frame, the status alone.
    fn rustudio_ios_live_frame() -> *mut c_char;

    fn rustudio_ios_fallback_fonts() -> *mut c_char;
    fn rustudio_ios_is_ipad() -> bool;
    fn rustudio_ios_has_hardware_keyboard() -> bool;
    fn rustudio_ios_modifier_flags() -> u32;
    fn rustudio_ios_pop_input_event() -> *mut c_char;
    fn rustudio_ios_set_input_wake_cb(cb: Option<extern "C" fn()>);
    fn rustudio_ios_set_objc_exception_cb(
        cb: Option<extern "C" fn(*const c_char, *const c_char, *const c_char)>,
    );
}

fn take_owned_string(ptr: *mut c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Swift allocated `ptr` with `strdup`, valid until `rustudio_ios_free_str`.
    let s = unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() };
    unsafe { rustudio_ios_free_str(ptr) };
    (!s.is_empty()).then_some(s)
}

fn to_cstring(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap_or_else(|_| CString::new("").unwrap())
}

pub fn safe_insets_dp() -> [f32; 4] {
    let mut out = [0.0f32; 4];
    unsafe { rustudio_ios_safe_insets(out.as_mut_ptr()) };
    out
}

pub fn ime_height_dp() -> f32 {
    unsafe { rustudio_ios_ime_height().max(0.0) }
}

pub fn take_input_blurred() -> bool {
    unsafe { rustudio_ios_take_input_blurred() }
}

pub fn show_keyboard() {
    unsafe { rustudio_ios_show_keyboard() };
}

pub fn hide_keyboard() {
    unsafe { rustudio_ios_hide_keyboard() };
}

pub fn set_keyboard_accessory_hidden(hidden: bool) {
    unsafe { rustudio_ios_set_keyboard_accessory_hidden(hidden) };
}

pub fn set_orientation(mode: u8) {
    unsafe { rustudio_ios_set_orientation(mode) };
}

pub fn haptic(kind: u8) {
    unsafe { rustudio_ios_haptic(kind) };
}

pub fn clipboard_set(text: &str) {
    let c = to_cstring(text);
    unsafe { rustudio_ios_clipboard_set(c.as_ptr()) };
}

pub fn clipboard_get() -> Option<String> {
    take_owned_string(unsafe { rustudio_ios_clipboard_get() })
}

pub fn share_text(title: &str, text: &str) -> bool {
    let t = to_cstring(title);
    let b = to_cstring(text);
    unsafe { rustudio_ios_share_text(t.as_ptr(), b.as_ptr()) }
}

pub fn open_url(url: &str) {
    let u = to_cstring(url);
    unsafe { rustudio_ios_open_url(u.as_ptr()) };
}

pub fn low_memory() -> bool {
    unsafe { rustudio_ios_low_memory() }
}

pub fn memory_stats_mb() -> (u64, u64) {
    let mut used = 0u64;
    let mut avail = 0u64;
    unsafe { rustudio_ios_memory_stats(&mut used, &mut avail) };
    (used, avail)
}

pub fn memory_breakdown_mb() -> (u64, u64, u64) {
    let mut heap_used = 0u64;
    let mut heap_alloc = 0u64;
    let mut metal = 0u64;
    unsafe { rustudio_ios_memory_breakdown(&mut heap_used, &mut heap_alloc, &mut metal) };
    (heap_used, heap_alloc, metal)
}

pub fn take_pending_open_url() -> Option<PathBuf> {
    take_owned_string(unsafe { rustudio_ios_take_pending_open_url() }).map(PathBuf::from)
}

pub fn file_dialog(
    mode: u8,
    title: &str,
    default_name: &str,
    extensions_csv: &str,
) -> Vec<PathBuf> {
    let t = to_cstring(title);
    let n = to_cstring(default_name);
    let e = to_cstring(extensions_csv);
    let Some(raw) = take_owned_string(unsafe {
        rustudio_ios_file_dialog(mode, t.as_ptr(), n.as_ptr(), e.as_ptr())
    }) else {
        return Vec::new();
    };
    raw.lines()
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .collect()
}

pub fn alert(title: &str, body: &str) {
    let t = to_cstring(title);
    let b = to_cstring(body);
    unsafe { rustudio_ios_alert(t.as_ptr(), b.as_ptr()) };
}

/// Why a recording did not start or stop, as `RecordingBridge.swift` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingError {
    /// iOS below 27, where ScreenCaptureKit's capture and recording output don't exist.
    Unsupported,
    /// A recording is already picking, starting, recording or stopping.
    Busy,
    /// Less free space than a recording needs.
    NoStorage,
    /// Stop was called while no recording was running.
    NotRecording,
    /// Screen recording is not allowed on this device.
    Unavailable,
    Other(i32),
}

impl RecordingError {
    /// None when the call succeeded.
    pub fn from_code(code: i32) -> Option<RecordingError> {
        Some(match code {
            0 => return None,
            1 => RecordingError::Unsupported,
            2 => RecordingError::Busy,
            3 => RecordingError::NoStorage,
            4 => RecordingError::NotRecording,
            5 => RecordingError::Unavailable,
            other => RecordingError::Other(other),
        })
    }

    /// What the person is told, in the words the rest of the editor uses.
    pub fn message(self) -> String {
        match self {
            RecordingError::Unsupported => {
                "Recording needs iOS 27 or later (ScreenCaptureKit)".into()
            }
            RecordingError::Busy => "A recording is already in progress".into(),
            RecordingError::NoStorage => "Not enough free storage to record".into(),
            RecordingError::NotRecording => "No recording is running".into(),
            RecordingError::Unavailable => {
                "Screen recording is not allowed for Rustudio on this device".into()
            }
            RecordingError::Other(code) => format!("Recording failed ({code})"),
        }
    }
}

/// Asks the person (in system UI) to pick this app, then starts the recording.
pub fn recording_start() -> Option<RecordingError> {
    RecordingError::from_code(unsafe { rustudio_ios_recording_start() })
}

/// Stops the recording; the file is final when `recording_status` says `finished`.
pub fn recording_stop() -> Option<RecordingError> {
    RecordingError::from_code(unsafe { rustudio_ios_recording_stop() })
}

/// The recording state as JSON, or None when the bridge returned nothing.
pub fn recording_status() -> Option<String> {
    take_owned_string(unsafe { rustudio_ios_recording_status() })
}

/// Why live screen frames aren't running, as `LiveFrameBridge.swift` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveScreenError {
    /// iOS below 27, or an SDK without ScreenCaptureKit.
    Unsupported,
    /// The picker is up, or the stream is starting, streaming or suspended.
    Busy,
    /// Stop with no picker and no stream.
    NotStreaming,
    /// Screen capture is not allowed on this device.
    Unavailable,
    /// Not "app" or "display".
    BadScope,
    /// Already running with the other scope: stop before switching.
    ScopeMismatch,
    Other(i32),
}

impl LiveScreenError {
    /// None when the call succeeded.
    pub fn from_code(code: i32) -> Option<LiveScreenError> {
        Some(match code {
            0 => return None,
            1 => LiveScreenError::Unsupported,
            2 => LiveScreenError::Busy,
            4 => LiveScreenError::NotStreaming,
            5 => LiveScreenError::Unavailable,
            6 => LiveScreenError::BadScope,
            7 => LiveScreenError::ScopeMismatch,
            other => LiveScreenError::Other(other),
        })
    }

    /// What the person is told, in the words the rest of the editor uses.
    pub fn message(self) -> String {
        match self {
            LiveScreenError::Unsupported => {
                "Live screen frames need iOS 27 or later (ScreenCaptureKit)".into()
            }
            LiveScreenError::Busy => {
                "Live screen frames are already picking, starting or streaming".into()
            }
            LiveScreenError::NotStreaming => {
                "No live screen stream is running: call screen_capture_start first".into()
            }
            LiveScreenError::Unavailable => {
                "Screen capture is not allowed for Rustudio on this device".into()
            }
            LiveScreenError::BadScope => {
                "Unknown capture scope: use \"app\" or \"display\"".into()
            }
            LiveScreenError::ScopeMismatch => {
                "Capture is already running with the other scope; stop it before switching scope".into()
            }
            LiveScreenError::Other(code) => format!("Live screen frames failed ({code})"),
        }
    }
}

/// Asks the person, in Apple's picker for `scope`, which screen to share, then
/// starts sending frames. Once a session has a selection, calling this again
/// keeps it: no second picker, and the stream is rebuilt from the kept filter.
pub fn live_screen_start(scope: &str) -> Option<LiveScreenError> {
    let scope = to_cstring(scope);
    LiveScreenError::from_code(unsafe { rustudio_ios_live_start(scope.as_ptr()) })
}

/// Stops the frames and forgets the last one.
pub fn live_screen_stop() -> Option<LiveScreenError> {
    LiveScreenError::from_code(unsafe { rustudio_ios_live_stop() })
}

/// The stream's state as JSON (`state`, `frames`, `width`, `height`, `ageMs`,
/// `error`), or None when the bridge returned nothing.
pub fn live_screen_status() -> Option<String> {
    take_owned_string(unsafe { rustudio_ios_live_status() })
}

/// The latest frame as JSON: the status plus `image` (base64 JPEG),
/// `mimeType` and `bytes`. Without a frame it is the status alone, so the
/// caller can say why there is none.
pub fn live_screen_frame() -> Option<String> {
    take_owned_string(unsafe { rustudio_ios_live_frame() })
}

pub fn fallback_font_files() -> Vec<String> {
    let Some(raw) = take_owned_string(unsafe { rustudio_ios_fallback_fonts() }) else {
        return Vec::new();
    };
    raw.lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// True when running on an iPad (`UIDevice.current.userInterfaceIdiom == .pad`).
pub fn is_ipad() -> bool {
    static IS_IPAD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *IS_IPAD.get_or_init(|| unsafe { rustudio_ios_is_ipad() })
}

/// True when a hardware keyboard is connected (`GCKeyboard.coalesced != nil`)
/// or has delivered a physical key press during this session.
pub fn has_hardware_keyboard() -> bool {
    unsafe { rustudio_ios_has_hardware_keyboard() }
}

/// Live hardware keyboard modifier bitmask:
/// bit 0 = Shift, bit 1 = Control, bit 2 = Alt/Option, bit 3 = Command.
pub fn modifier_flags() -> u32 {
    unsafe { rustudio_ios_modifier_flags() }
}

/// Drains queued hardware keyboard, `UITextInput` (text/backspace/floating cursor),
/// and UIKit edit-action events from `IosBridge.swift`.
pub fn take_input_events() -> Vec<String> {
    let mut out = Vec::new();
    for _ in 0..256 {
        let Some(ev) = take_owned_string(unsafe { rustudio_ios_pop_input_event() }) else {
            break;
        };
        out.push(ev);
    }
    out
}

static INPUT_WAKE: std::sync::RwLock<Option<Box<dyn Fn() + Send + Sync>>> =
    std::sync::RwLock::new(None);

extern "C" fn ios_input_wake_trampoline() {
    if let Ok(guard) = INPUT_WAKE.read() {
        if let Some(cb) = guard.as_ref() {
            cb();
        }
    }
}

/// Registers a callback invoked by `IosBridge.swift` whenever hardware keyboard,
/// `UITextInput` (text/backspace/floating cursor), or UIKit edit-action events
/// are enqueued, waking an idle winit/egui loop.
pub fn set_input_wake_callback(cb: impl Fn() + Send + Sync + 'static) {
    if let Ok(mut guard) = INPUT_WAKE.write() {
        *guard = Some(Box::new(cb));
    }
    unsafe { rustudio_ios_set_input_wake_cb(Some(ios_input_wake_trampoline)) };
}

/// Registers a callback invoked by `IosBridge.swift`'s `NSSetUncaughtExceptionHandler`
/// before Objective-C aborts the process.
pub fn set_objc_exception_callback(
    cb: extern "C" fn(*const c_char, *const c_char, *const c_char),
) {
    unsafe { rustudio_ios_set_objc_exception_cb(Some(cb)) };
}


#[cfg(test)]
mod recording_tests {
    use super::RecordingError;

    /// Every code `RecordingBridge.swift` returns maps to one error, and 0 is
    /// the only success. Covers duplicate start (2) and stop while idle (4).
    #[test]
    fn codes_map_to_errors() {
        assert_eq!(RecordingError::from_code(0), None);
        assert_eq!(
            RecordingError::from_code(1),
            Some(RecordingError::Unsupported)
        );
        assert_eq!(RecordingError::from_code(2), Some(RecordingError::Busy));
        assert_eq!(RecordingError::from_code(3), Some(RecordingError::NoStorage));
        assert_eq!(
            RecordingError::from_code(4),
            Some(RecordingError::NotRecording)
        );
        assert_eq!(
            RecordingError::from_code(5),
            Some(RecordingError::Unavailable)
        );
        // A code the bridge doesn't define is still reported, not dropped.
        assert_eq!(
            RecordingError::from_code(-5803),
            Some(RecordingError::Other(-5803))
        );
    }

    /// Each error says something the person can act on, and none of them claims
    /// a recording exists.
    #[test]
    fn messages_say_what_happened() {
        for error in [
            RecordingError::Unsupported,
            RecordingError::Busy,
            RecordingError::NoStorage,
            RecordingError::NotRecording,
            RecordingError::Unavailable,
            RecordingError::Other(-5803),
        ] {
            let message = error.message();
            assert!(!message.is_empty());
            assert!(!message.to_lowercase().contains("recorded"));
        }
        assert!(RecordingError::Busy.message().contains("already"));
        assert!(RecordingError::Other(-5803).message().contains("-5803"));
    }
}

#[cfg(test)]
mod live_screen_tests {
    use super::LiveScreenError;

    /// Every code `LiveFrameBridge.swift` returns maps to one error, and 0 is
    /// the only success. Live frames need no storage, so 3 (the recorder's
    /// "less free space" code) isn't one of theirs and stays `Other`.
    #[test]
    fn codes_map_to_errors() {
        assert_eq!(LiveScreenError::from_code(0), None);
        assert_eq!(
            LiveScreenError::from_code(1),
            Some(LiveScreenError::Unsupported)
        );
        assert_eq!(LiveScreenError::from_code(2), Some(LiveScreenError::Busy));
        assert_eq!(
            LiveScreenError::from_code(4),
            Some(LiveScreenError::NotStreaming)
        );
        assert_eq!(
            LiveScreenError::from_code(5),
            Some(LiveScreenError::Unavailable)
        );
        assert_eq!(
            LiveScreenError::from_code(6),
            Some(LiveScreenError::BadScope)
        );
        assert_eq!(
            LiveScreenError::from_code(7),
            Some(LiveScreenError::ScopeMismatch)
        );
        assert_eq!(LiveScreenError::from_code(3), Some(LiveScreenError::Other(3)));
        // A code the bridge doesn't define is still reported, not dropped.
        assert_eq!(
            LiveScreenError::from_code(-5803),
            Some(LiveScreenError::Other(-5803))
        );
    }

    /// Each error says what to do next, and none of them claims a frame was
    /// captured.
    #[test]
    fn messages_say_what_happened() {
        for error in [
            LiveScreenError::Unsupported,
            LiveScreenError::Busy,
            LiveScreenError::NotStreaming,
            LiveScreenError::Unavailable,
            LiveScreenError::BadScope,
            LiveScreenError::ScopeMismatch,
            LiveScreenError::Other(-5803),
        ] {
            let message = error.message();
            assert!(!message.is_empty());
            assert!(!message.to_lowercase().contains("captured"));
        }
        assert!(LiveScreenError::Busy.message().contains("already"));
        assert!(LiveScreenError::NotStreaming
            .message()
            .contains("screen_capture_start"));
        assert!(LiveScreenError::BadScope.message().contains("app"));
        assert!(LiveScreenError::ScopeMismatch.message().contains("stop"));
        assert!(LiveScreenError::Other(-5803).message().contains("-5803"));
    }
}
