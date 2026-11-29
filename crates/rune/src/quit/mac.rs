//! AppKit asks the app delegate `applicationShouldTerminate:` before every quit: ⌘Q, the Dock's
//! Quit, logout, restart and shutdown. winit's delegate doesn't implement it, so Rune adds the
//! method to the delegate's class once (as `platform::reopen` does for reopening).
//!
//! When no live host registers `App::on_quit_request` (or a quit is already under way), the
//! delegate marks the app quitting and returns `NSTerminateNow` immediately — bit-identical to
//! an app without the hook. When at least one live host registers `App::on_quit_request`, the
//! delegate steps `quit::request` to `Asking`, wakes the event loop with `WakeEvent::QuitRequest`,
//! and returns `NSTerminateLater`. AppKit enters `NSModalPanelRunLoopMode`, where winit's
//! common-mode proxy and observers still deliver the wake. Once hooks decide, Rune schedules one
//! `CFRunLoopPerformBlock` in `kCFRunLoopCommonModes` so `replyToApplicationShouldTerminate:`
//! runs outside any winit handler (`Loop::Idle`) and synchronous `applicationWillTerminate:` can
//! never re-enter winit's `EventHandler` borrow.

#![allow(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_void};
use std::sync::atomic::{AtomicBool, Ordering};

use block2::{Block, RcBlock};
use objc2::rc::autoreleasepool;
use objc2::runtime::{AnyClass, AnyObject, Bool, Sel};
use objc2::{MainThreadMarker, class, msg_send, sel};
use objc2_app_kit::NSApplication;

use crate::QuitReason;
use super::request::{self, RequestEffect, RequestEvent};

const fn four_cc(bytes: &[u8; 4]) -> u32 { u32::from_be_bytes(*bytes) }

/// `kCoreEventClass` (`'aevt'`).
const K_CORE_EVENT_CLASS: u32 = four_cc(b"aevt");
/// `kAEQuitApplication` (`'quit'`).
const K_AE_QUIT_APPLICATION: u32 = four_cc(b"quit");
/// `kAEQuitReason` (`'why?'`, CoreServices `AERegistry.h`).
const K_AE_QUIT_REASON: u32 = four_cc(b"why?");

const K_AE_LOG_OUT: u32 = four_cc(b"logo");
const K_AE_REALLY_LOG_OUT: u32 = four_cc(b"rlgo");
const K_AE_SHOW_RESTART_DIALOG: u32 = four_cc(b"rrst");
const K_AE_RESTART: u32 = four_cc(b"rest");
const K_AE_SHOW_SHUTDOWN_DIALOG: u32 = four_cc(b"rsdn");
const K_AE_SHUT_DOWN: u32 = four_cc(b"shut");

const TYPE_ENUMERATED: u32 = four_cc(b"enum");
const TYPE_TYPE: u32 = four_cc(b"type");
const TYPE_SINT32: u32 = four_cc(b"long");
const TYPE_UINT32: u32 = four_cc(b"magn");
const TYPE_NULL: u32 = four_cc(b"null");

fn classify_reason_code(code: u32) -> QuitReason {
    match code {
        K_AE_LOG_OUT
        | K_AE_REALLY_LOG_OUT
        | K_AE_SHOW_RESTART_DIALOG
        | K_AE_RESTART
        | K_AE_SHOW_SHUTDOWN_DIALOG
        | K_AE_SHUT_DOWN => QuitReason::SessionEnd,
        0 => QuitReason::User,
        _ => QuitReason::Unknown,
    }
}

fn classify_reason_descriptor(desc: &AnyObject) -> QuitReason {
    // SAFETY: `desc` is a live `NSAppleEventDescriptor` reference valid for this autorelease pool;
    // `descriptorType` and `enumCodeValue` return `OSType` (`u32`) values.
    let (desc_type, code): (u32, u32) = unsafe {
        let desc_type: u32 = msg_send![desc, descriptorType];
        let code: u32 = msg_send![desc, enumCodeValue];
        (desc_type, code)
    };
    match desc_type {
        TYPE_NULL => QuitReason::User,
        TYPE_ENUMERATED | TYPE_TYPE | TYPE_SINT32 | TYPE_UINT32 => classify_reason_code(code),
        _ => QuitReason::Unknown,
    }
}

fn classify_apple_event(event: Option<&AnyObject>) -> QuitReason {
    let Some(event) = event else {
        // No active AppleEvent: AppKit menu Quit or unhandled ⌘Q invoked
        // `-[NSApplication terminate:]` directly.
        return QuitReason::User;
    };
    // SAFETY: `event` is a live `NSAppleEventDescriptor` reference valid for this autorelease pool;
    // `eventClass`/`eventID` return `u32` four-character codes and both descriptor accessors return
    // nullable autoreleased `NSAppleEventDescriptor *` pointers.
    let (attr, param): (*mut AnyObject, *mut AnyObject) = unsafe {
        let class: u32 = msg_send![event, eventClass];
        let id: u32 = msg_send![event, eventID];
        if class != K_CORE_EVENT_CLASS || id != K_AE_QUIT_APPLICATION {
            return QuitReason::Unknown;
        }
        let attr: *mut AnyObject = msg_send![event, attributeDescriptorForKeyword: K_AE_QUIT_REASON];
        let param: *mut AnyObject = msg_send![event, paramDescriptorForKeyword: K_AE_QUIT_REASON];
        (attr, param)
    };
    // SAFETY: `attr` and `param` are autoreleased pointers from `event`, valid for this pool.
    let attr = unsafe { attr.as_ref() }.map(classify_reason_descriptor);
    // SAFETY: same as `attr`.
    let param = unsafe { param.as_ref() }.map(classify_reason_descriptor);
    match (attr, param) {
        (None, None) => QuitReason::User,
        (Some(reason), None) | (None, Some(reason)) => reason,
        (Some(QuitReason::SessionEnd), _) | (_, Some(QuitReason::SessionEnd)) => QuitReason::SessionEnd,
        (Some(QuitReason::Unknown), _) | (_, Some(QuitReason::Unknown)) => QuitReason::Unknown,
        (Some(QuitReason::User), Some(QuitReason::User)) => QuitReason::User,
    }
}

/// Synchronously captures the active quit source inside `applicationShouldTerminate:`.
/// Must run before returning `NSTerminateLater`, because `currentAppleEvent` is cleared once the
/// native callback unwinds.
fn current_quit_reason() -> QuitReason {
    autoreleasepool(|_| {
        // SAFETY: main-thread Foundation calls retrieving `NSAppleEventManager`'s shared instance
        // and its current AppleEvent inside `applicationShouldTerminate:`.
        unsafe {
            let manager: *mut AnyObject = msg_send![class!(NSAppleEventManager), sharedAppleEventManager];
            let Some(manager) = manager.as_ref() else {
                return QuitReason::Unknown;
            };
            let event: *mut AnyObject = msg_send![manager, currentAppleEvent];
            classify_apple_event(event.as_ref())
        }
    })
}

type WakeRequest = Box<dyn Fn() -> bool>;

thread_local! {
    /// The delegate class Rune added the method to.
    static HOOKED: Cell<*const AnyClass> = const { Cell::new(std::ptr::null()) };
    /// Wakes the event loop with `WakeEvent::QuitRequest`; `None` before `install`.
    static WAKE_REQUEST: RefCell<Option<WakeRequest>> = const { RefCell::new(None) };
}

/// True when an existing non-winit delegate already implements `applicationShouldTerminate:`.
static FOREIGN_DELEGATE: AtomicBool = AtomicBool::new(false);
/// Ensures the foreign-delegate warning logs at most once per process.
static WARNED_FOREIGN: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn class_addMethod(class: *const AnyClass, selector: Sel, implementation: *const c_void, types: *const c_char) -> Bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopCommonModes: *const c_void;
    fn CFRunLoopGetMain() -> *mut c_void;
    fn CFRunLoopPerformBlock(run_loop: *mut c_void, mode: *const c_void, block: &Block<dyn Fn()>);
    fn CFRunLoopWakeUp(run_loop: *mut c_void);
}

/// `NSTerminateNow`.
const TERMINATE_NOW: usize = 1;
/// `NSTerminateLater`.
const TERMINATE_LATER: usize = 2;

extern "C" fn should_terminate(_: *mut AnyObject, _: Sel, _: *mut AnyObject) -> usize {
    let reason = current_quit_reason();
    let already_quitting = super::quitting();
    let effects = request::send(RequestEvent::OsQuitRequested {
        has_hooks: request::has_hooks(),
        quitting: already_quitting,
        reason,
    });
    for effect in effects {
        match effect {
            RequestEffect::ReturnNow => {
                if !already_quitting {
                    super::record_quit_reason(reason);
                }
                // Windows::exiting carries out the quit's effects.
                let _ = super::send(super::Event::Start { ending: false, after: super::After::Exit });
                return TERMINATE_NOW;
            }
            RequestEffect::WakeAndReturnLater => {
                let woke = WAKE_REQUEST
                    .with(|w| w.try_borrow().ok().and_then(|w| w.as_ref().map(|f| f())))
                    .unwrap_or(false);
                if woke {
                    return TERMINATE_LATER;
                }
                let _ = request::send(RequestEvent::WakeFailed);
                if !super::quitting() {
                    super::record_quit_reason(reason);
                }
                let _ = super::send(super::Event::Start { ending: false, after: super::After::Exit });
                return TERMINATE_NOW;
            }
            RequestEffect::ReturnLater => return TERMINATE_LATER,
            RequestEffect::ScheduleReply | RequestEffect::SendReply { .. } | RequestEffect::SuppressExit => {}
        }
    }
    if !super::quitting() {
        super::record_quit_reason(reason);
    }
    let _ = super::send(super::Event::Start { ending: false, after: super::After::Exit });
    TERMINATE_NOW
}

pub(super) fn warn_if_foreign_delegate() {
    if FOREIGN_DELEGATE.load(Ordering::Relaxed) && !WARNED_FOREIGN.swap(true, Ordering::Relaxed) {
        eprintln!(
            "rune: app delegate already implements applicationShouldTerminate:; App::on_quit_request will not be called"
        );
    }
}

pub(super) fn finish_quit_request(allow: bool) {
    for effect in request::send(RequestEvent::Decided { allow }) {
        if effect == RequestEffect::ScheduleReply {
            schedule_reply();
        }
    }
}

pub(super) fn programmatic_quit() -> bool {
    let mut suppress_exit = false;
    for effect in request::send(RequestEvent::ProgrammaticQuit) {
        match effect {
            RequestEffect::ScheduleReply => schedule_reply(),
            RequestEffect::SuppressExit => suppress_exit = true,
            _ => {}
        }
    }
    suppress_exit
}

pub(super) fn on_loop_idle() {
    for effect in request::send(RequestEvent::LoopIdle) {
        if effect == RequestEffect::ScheduleReply {
            schedule_reply();
        }
    }
}

/// Schedules one main-run-loop block in `kCFRunLoopCommonModes` so it runs inside AppKit's
/// `NSModalPanelRunLoopMode` once the active winit handler has returned (`Loop::Idle`).
fn schedule_reply() {
    let ran = Cell::new(false);
    let block = RcBlock::new(move || {
        if ran.replace(true) {
            return;
        }
        flush_reply();
    });
    // SAFETY: called on the main thread; `CFRunLoopGetMain()` and `kCFRunLoopCommonModes` are
    // valid for the process lifetime, and `CFRunLoopPerformBlock` copies `block`.
    unsafe {
        let run_loop = CFRunLoopGetMain();
        CFRunLoopPerformBlock(run_loop, kCFRunLoopCommonModes, &block);
        CFRunLoopWakeUp(run_loop);
    }
}

fn flush_reply() {
    let Some(mtm) = MainThreadMarker::new() else { return };
    for effect in request::send(RequestEvent::FlushReply { loop_state: super::loop_state() }) {
        if let RequestEffect::SendReply { allow, reason } = effect {
            if allow {
                super::record_quit_reason(reason);
                let _ = super::send(super::Event::Start { ending: false, after: super::After::Exit });
            }
            // SAFETY: on the main thread, outside any winit handler (`Loop::Idle`), replying once
            // to a prior `NSTerminateLater` return from `applicationShouldTerminate:`.
            unsafe {
                let app = NSApplication::sharedApplication(mtm);
                let _: () = msg_send![&app, replyToApplicationShouldTerminate: Bool::new(allow)];
            }
        }
    }
}

pub(super) fn install(wake_request: impl Fn() -> bool + 'static) {
    WAKE_REQUEST.with(|w| *w.borrow_mut() = Some(Box::new(wake_request)));
    let Some(mtm) = MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(mtm);
    let selector = sel!(applicationShouldTerminate:);
    // SAFETY: AppKit calls and runtime changes on the main thread. The added function has the
    // selector's ABI (`NSApplicationTerminateReply` is an `NSUInteger`, `Q` on 64-bit), and
    // adding a method the class lacks leaves its other methods and instances alone.
    unsafe {
        let delegate: *mut AnyObject = msg_send![&app, delegate];
        let Some(delegate) = delegate.as_ref() else { return };
        let class = delegate.class();
        if HOOKED.with(|hooked| std::ptr::eq(hooked.get(), class)) {
            return;
        }
        // A later winit, or an app's own delegate, decides itself.
        let answers: bool = msg_send![delegate, respondsToSelector: selector];
        if answers {
            FOREIGN_DELEGATE.store(true, Ordering::Relaxed);
            if request::has_hooks() {
                warn_if_foreign_delegate();
            }
            return;
        }
        let imp = should_terminate as extern "C" fn(*mut AnyObject, Sel, *mut AnyObject) -> usize;
        if !class_addMethod(class, selector, imp as *const c_void, c"Q@:@".as_ptr()).as_bool() {
            eprintln!("rune: could not add the terminate method to the app delegate");
            return;
        }
        HOOKED.with(|hooked| hooked.set(class));
        // AppKit caches which optional methods its delegate answers when it is set.
        let _: () = msg_send![&app, setDelegate: delegate];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_foundation::NSString;

    fn make_event(class: u32, id: u32) -> *mut AnyObject {
        // SAFETY: Foundation constructor inside an active autorelease pool; synthetic event only.
        unsafe {
            msg_send![
                class!(NSAppleEventDescriptor),
                appleEventWithEventClass: class,
                eventID: id,
                targetDescriptor: std::ptr::null_mut::<AnyObject>(),
                returnID: -1i16,
                transactionID: 0i32
            ]
        }
    }

    #[test]
    fn classify_apple_event_covers_direct_dock_session_end_and_unknown_cases() {
        assert_eq!(classify_apple_event(None), QuitReason::User);

        autoreleasepool(|_| {
            // Non-quit AppleEvent -> Unknown.
            // SAFETY: synthetic NSAppleEventDescriptor created in this autorelease pool.
            unsafe {
                let non_quit = make_event(K_CORE_EVENT_CLASS, four_cc(b"odoc"));
                assert_eq!(classify_apple_event(non_quit.as_ref()), QuitReason::Unknown);

                // Quit event without kAEQuitReason -> User (Dock / Finder / LaunchServices).
                let dock = make_event(K_CORE_EVENT_CLASS, K_AE_QUIT_APPLICATION);
                assert_eq!(classify_apple_event(dock.as_ref()), QuitReason::User);

                // All six macOS session-end reasons via attributeDescriptor (real loginwindow path)
                // and via paramDescriptor (fallback), across enum/type/int32 descriptor types.
                for code in [
                    K_AE_LOG_OUT,
                    K_AE_REALLY_LOG_OUT,
                    K_AE_SHOW_RESTART_DIALOG,
                    K_AE_RESTART,
                    K_AE_SHOW_SHUTDOWN_DIALOG,
                    K_AE_SHUT_DOWN,
                ] {
                    let ev_attr = make_event(K_CORE_EVENT_CLASS, K_AE_QUIT_APPLICATION);
                    let d_enum: *mut AnyObject = msg_send![class!(NSAppleEventDescriptor), descriptorWithEnumCode: code];
                    let _: () = msg_send![ev_attr, setAttributeDescriptor: d_enum, forKeyword: K_AE_QUIT_REASON];
                    assert_eq!(classify_apple_event(ev_attr.as_ref()), QuitReason::SessionEnd);

                    let ev_type = make_event(K_CORE_EVENT_CLASS, K_AE_QUIT_APPLICATION);
                    let d_type: *mut AnyObject = msg_send![class!(NSAppleEventDescriptor), descriptorWithTypeCode: code];
                    let _: () = msg_send![ev_type, setAttributeDescriptor: d_type, forKeyword: K_AE_QUIT_REASON];
                    assert_eq!(classify_apple_event(ev_type.as_ref()), QuitReason::SessionEnd);

                    let ev_param = make_event(K_CORE_EVENT_CLASS, K_AE_QUIT_APPLICATION);
                    let d_int: *mut AnyObject = msg_send![class!(NSAppleEventDescriptor), descriptorWithInt32: code as i32];
                    let _: () = msg_send![ev_param, setParamDescriptor: d_int, forKeyword: K_AE_QUIT_REASON];
                    assert_eq!(classify_apple_event(ev_param.as_ref()), QuitReason::SessionEnd);
                }

                // Zero reason -> User.
                let ev_zero = make_event(K_CORE_EVENT_CLASS, K_AE_QUIT_APPLICATION);
                let d_zero: *mut AnyObject = msg_send![class!(NSAppleEventDescriptor), descriptorWithEnumCode: 0u32];
                let _: () = msg_send![ev_zero, setAttributeDescriptor: d_zero, forKeyword: K_AE_QUIT_REASON];
                assert_eq!(classify_apple_event(ev_zero.as_ref()), QuitReason::User);

                // Unknown FourCharCode (e.g. kAEQuitAll 'quia' or custom 'xxxx') -> Unknown.
                for unknown in [four_cc(b"quia"), four_cc(b"xxxx")] {
                    let ev_unknown = make_event(K_CORE_EVENT_CLASS, K_AE_QUIT_APPLICATION);
                    let d_unknown: *mut AnyObject = msg_send![class!(NSAppleEventDescriptor), descriptorWithEnumCode: unknown];
                    let _: () = msg_send![ev_unknown, setAttributeDescriptor: d_unknown, forKeyword: K_AE_QUIT_REASON];
                    assert_eq!(classify_apple_event(ev_unknown.as_ref()), QuitReason::Unknown);
                }

                // Empty string descriptor must NOT coerce to 0 -> User; it must classify as Unknown.
                let ev_str = make_event(K_CORE_EVENT_CLASS, K_AE_QUIT_APPLICATION);
                let empty = NSString::from_str("");
                let d_str: *mut AnyObject = msg_send![class!(NSAppleEventDescriptor), descriptorWithString: &*empty];
                let _: () = msg_send![ev_str, setAttributeDescriptor: d_str, forKeyword: K_AE_QUIT_REASON];
                assert_eq!(classify_apple_event(ev_str.as_ref()), QuitReason::Unknown);
            }
        });
    }
}
