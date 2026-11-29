//! Off-screen macOS integration test for `App::on_quit_request` and `QuitResponse`.
//! Spawns child processes with `NSApplicationActivationPolicyProhibited` and windowless hosts
//! so ZERO windows, ZERO Dock icons, ZERO menu bar changes, and ZERO system dialogs appear,
//! while driving real `-[NSApplication terminate:]`, `applicationShouldTerminate:`, and
//! `replyToApplicationShouldTerminate:`.

#![allow(unsafe_code)]

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() { mac::main(); }

#[cfg(target_os = "macos")]
mod mac {
    use std::cell::Cell;
    use std::ffi::c_void;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    use block2::{Block, RcBlock};
    use objc2::declare::ClassBuilder;
    use objc2::rc::autoreleasepool;
    use objc2::{MainThreadMarker, class, msg_send, runtime::{AnyObject, Sel}, sel};
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    use rune::{App, AppSpec, QuitReason, QuitResponse, RunOptions, WindowSpec, el};

    const CASE: &str = "RUNE_MACOS_QUIT_REQUEST_CASE";
    const TERMINATE_NOW: usize = 1;
    const TERMINATE_LATER: usize = 2;

    const fn four_cc(bytes: &[u8; 4]) -> u32 { u32::from_be_bytes(*bytes) }
    const K_CORE_EVENT_CLASS: u32 = four_cc(b"aevt");
    const K_AE_QUIT_APPLICATION: u32 = four_cc(b"quit");
    const K_AE_QUIT_REASON: u32 = four_cc(b"why?");
    const K_AE_LOG_OUT: u32 = four_cc(b"logo");
    const K_AE_REALLY_LOG_OUT: u32 = four_cc(b"rlgo");
    const K_AE_SHOW_RESTART_DIALOG: u32 = four_cc(b"rrst");
    const K_AE_RESTART: u32 = four_cc(b"rest");
    const K_AE_SHOW_SHUTDOWN_DIALOG: u32 = four_cc(b"rsdn");
    const K_AE_SHUT_DOWN: u32 = four_cc(b"shut");
    const K_AE_QUIT_ALL: u32 = four_cc(b"quia");
    const NS_APPLE_EVENT_SEND_NO_REPLY: usize = 1;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopDefaultMode: *const c_void;
        fn CFRunLoopGetMain() -> *mut c_void;
        fn CFRunLoopPerformBlock(rl: *mut c_void, mode: *const c_void, block: &Block<dyn Fn()>);
        fn CFRunLoopWakeUp(rl: *mut c_void);
    }

    fn on_default_mode(f: impl FnOnce() + 'static) {
        let f = Cell::new(Some(f));
        let block = RcBlock::new(move || {
            if let Some(f) = f.take() {
                f();
            }
        });
        // SAFETY: main-thread CoreFoundation calls; kCFRunLoopDefaultMode is static and
        // CFRunLoopPerformBlock copies the block.
        unsafe {
            let rl = CFRunLoopGetMain();
            CFRunLoopPerformBlock(rl, kCFRunLoopDefaultMode, &block);
            CFRunLoopWakeUp(rl);
        }
    }

    fn check_hidden_app(mtm: MainThreadMarker) -> objc2::rc::Retained<NSApplication> {
        let app = NSApplication::sharedApplication(mtm);
        assert!(
            matches!(
                app.activationPolicy(),
                NSApplicationActivationPolicy::Accessory | NSApplicationActivationPolicy::Prohibited
            ),
            "unexpected activation policy: {:?}",
            app.activationPolicy(),
        );
        assert!(app.windows().is_empty(), "off-screen test must open no windows");
        app
    }

    /// Queues `f` to run on `kCFRunLoopDefaultMode` on the first idle turn after `Windows::resumed`
    /// (and `quit::install`) completes.
    fn after_resumed<S: 'static>(handle: &rune::AppHandle<S>, f: impl FnOnce() + Send + 'static) {
        let mut f = Some(f);
        handle.update(move |_, _| {
            if let Some(f) = f.take() {
                on_default_mode(f);
            }
        });
    }

    fn ask_delegate_directly(app: &NSApplication) -> usize {
        // SAFETY: main-thread AppKit calls on the live NSApplication and its winit delegate.
        unsafe {
            let delegate: *mut AnyObject = msg_send![app, delegate];
            assert!(!delegate.is_null(), "NSApplication delegate missing");
            msg_send![delegate, applicationShouldTerminate: app]
        }
    }

    fn trigger_real_terminate(app: &NSApplication) {
        // SAFETY: main-thread AppKit call sending real -[NSApplication terminate:nil].
        unsafe {
            let nil: *mut AnyObject = std::ptr::null_mut();
            let _: () = msg_send![app, terminate: nil];
        }
    }

    fn has_current_apple_event() -> bool {
        autoreleasepool(|_| {
            // SAFETY: main-thread Foundation calls inspecting NSAppleEventManager.currentAppleEvent.
            unsafe {
                let mgr: *mut AnyObject = msg_send![class!(NSAppleEventManager), sharedAppleEventManager];
                let Some(mgr) = mgr.as_ref() else { return false };
                let ev: *mut AnyObject = msg_send![mgr, currentAppleEvent];
                !ev.is_null()
            }
        })
    }

    fn send_quit_apple_event(reason_attr: Option<u32>, reason_param: Option<u32>) {
        autoreleasepool(|_| {
            // SAFETY: main-thread Foundation calls building and synchronously dispatching an
            // in-process `'aevt'/'quit'` AppleEvent targeting `currentProcessDescriptor`.
            unsafe {
                let target: *mut AnyObject = msg_send![class!(NSAppleEventDescriptor), currentProcessDescriptor];
                let event: *mut AnyObject = msg_send![
                    class!(NSAppleEventDescriptor),
                    appleEventWithEventClass: K_CORE_EVENT_CLASS,
                    eventID: K_AE_QUIT_APPLICATION,
                    targetDescriptor: target,
                    returnID: -1i16,
                    transactionID: 0i32
                ];
                let event = event.as_ref().expect("NSAppleEventDescriptor missing");
                if let Some(code) = reason_attr {
                    let desc: *mut AnyObject = msg_send![class!(NSAppleEventDescriptor), descriptorWithEnumCode: code];
                    let _: () = msg_send![event, setAttributeDescriptor: desc, forKeyword: K_AE_QUIT_REASON];
                }
                if let Some(code) = reason_param {
                    let desc: *mut AnyObject = msg_send![class!(NSAppleEventDescriptor), descriptorWithEnumCode: code];
                    let _: () = msg_send![event, setParamDescriptor: desc, forKeyword: K_AE_QUIT_REASON];
                }
                let mut err: *mut AnyObject = std::ptr::null_mut();
                let _: *mut AnyObject = msg_send![
                    event,
                    sendEventWithOptions: NS_APPLE_EVENT_SEND_NO_REPLY,
                    timeout: 5.0f64,
                    error: &mut err
                ];
                assert!(err.is_null(), "sendEventWithOptions failed for quit AppleEvent");
            }
        });
    }

    fn reason_label(r: QuitReason) -> &'static str {
        match r {
            QuitReason::User => "User",
            QuitReason::SessionEnd => "SessionEnd",
            QuitReason::Unknown => "Unknown",
        }
    }

    static HOOK_COUNT: AtomicUsize = AtomicUsize::new(0);
    static QUIT_COUNT: AtomicUsize = AtomicUsize::new(0);
    static ORDER: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
    static HOST1_DEFER: AtomicBool = AtomicBool::new(false);

    pub fn main() {
        if std::env::var_os(CASE).is_some() {
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_secs(15));
                eprintln!("macos_quit_request: child timed out");
                std::process::exit(99);
            });
        }
        match rune::env::var(CASE).as_deref() {
            Some("no_hook_delegate_now") => case_no_hook_delegate_now(),
            Some("no_hook_terminate") => case_no_hook_terminate(),
            Some("hook_delegate_later") => case_hook_delegate_later(),
            Some("hook_returns_quit") => case_hook_returns_quit(),
            Some("hook_defers_then_tx_quit") => case_hook_defers_then_tx_quit(),
            Some("tx_quit_inside_hook") => case_tx_quit_inside_hook(),
            Some("two_hosts_order_and_short_circuit") => case_two_hosts_order_and_short_circuit(),
            Some("reason_direct_terminate") => case_reason_direct_terminate(),
            Some("reason_apple_event_dock") => case_reason_apple_event(None, None),
            Some("reason_apple_event_logout_logo") => case_reason_apple_event(Some(K_AE_LOG_OUT), None),
            Some("reason_apple_event_logout_rlgo") => case_reason_apple_event(Some(K_AE_REALLY_LOG_OUT), None),
            Some("reason_apple_event_restart_rrst") => case_reason_apple_event(Some(K_AE_SHOW_RESTART_DIALOG), None),
            Some("reason_apple_event_restart_rest") => case_reason_apple_event(Some(K_AE_RESTART), None),
            Some("reason_apple_event_shutdown_rsdn") => case_reason_apple_event(Some(K_AE_SHOW_SHUTDOWN_DIALOG), None),
            Some("reason_apple_event_shutdown_shut") => case_reason_apple_event(Some(K_AE_SHUT_DOWN), None),
            Some("reason_apple_event_unknown_quia") => case_reason_apple_event(Some(K_AE_QUIT_ALL), None),
            Some("reason_apple_event_param_rest") => case_reason_apple_event(None, Some(K_AE_RESTART)),
            Some("reason_survives_cleared_apple_event") => case_reason_survives_cleared_apple_event(),
            _ => parent(),
        }
    }

    fn run_child(case: &str) -> (std::process::ExitStatus, String) {
        let out = Command::new(std::env::current_exe().expect("current_exe"))
            .env(CASE, case)
            .env("RUST_BACKTRACE", "0")
            .output()
            .expect("spawn child");
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        println!("--- {case}: {:?}\n{log}", out.status);
        (out.status, log)
    }

    fn parent() {
        for (case, expected_markers) in [
            ("no_hook_delegate_now", &["DELEGATE_ANSWER=1", "QUIT_RAN=1"][..]),
            ("no_hook_terminate", &["BEFORE_TERMINATE", "QUIT_RAN=1"][..]),
            ("hook_delegate_later", &["DELEGATE_ANSWER=2", "HOOK_RAN=1", "QUIT_RAN=1"][..]),
            ("hook_returns_quit", &["HOOK_RAN=1", "QUIT_RAN=1"][..]),
            (
                "hook_defers_then_tx_quit",
                &[
                    "TERMINATE1_RETURNED",
                    "DEFAULT_MODE_UPDATE=1",
                    "TERMINATE2_RETURNED",
                    "HOOK_TOTAL=2",
                    "QUIT_RAN=1",
                ][..],
            ),
            ("tx_quit_inside_hook", &["HOOK_RAN=1", "QUIT_RAN=1"][..]),
            (
                "two_hosts_order_and_short_circuit",
                &["AFTER_T1=h1,h2", "AFTER_T2=h1,h2,h1", "QUIT_TOTAL=2"][..],
            ),
            (
                "reason_direct_terminate",
                &["HOOK_REASON=User", "API_REASON=User", "SESSION_ENDING=false", "QUIT_REASON=User", "QUIT_SESSION_ENDING=false"][..],
            ),
            (
                "reason_apple_event_dock",
                &["HOOK_REASON=User", "API_REASON=User", "SESSION_ENDING=false", "QUIT_REASON=User", "QUIT_SESSION_ENDING=false"][..],
            ),
            (
                "reason_apple_event_logout_logo",
                &["HOOK_REASON=SessionEnd", "API_REASON=SessionEnd", "SESSION_ENDING=true", "QUIT_REASON=SessionEnd", "QUIT_SESSION_ENDING=true"][..],
            ),
            (
                "reason_apple_event_logout_rlgo",
                &["HOOK_REASON=SessionEnd", "API_REASON=SessionEnd", "SESSION_ENDING=true", "QUIT_REASON=SessionEnd", "QUIT_SESSION_ENDING=true"][..],
            ),
            (
                "reason_apple_event_restart_rrst",
                &["HOOK_REASON=SessionEnd", "API_REASON=SessionEnd", "SESSION_ENDING=true", "QUIT_REASON=SessionEnd", "QUIT_SESSION_ENDING=true"][..],
            ),
            (
                "reason_apple_event_restart_rest",
                &["HOOK_REASON=SessionEnd", "API_REASON=SessionEnd", "SESSION_ENDING=true", "QUIT_REASON=SessionEnd", "QUIT_SESSION_ENDING=true"][..],
            ),
            (
                "reason_apple_event_shutdown_rsdn",
                &["HOOK_REASON=SessionEnd", "API_REASON=SessionEnd", "SESSION_ENDING=true", "QUIT_REASON=SessionEnd", "QUIT_SESSION_ENDING=true"][..],
            ),
            (
                "reason_apple_event_shutdown_shut",
                &["HOOK_REASON=SessionEnd", "API_REASON=SessionEnd", "SESSION_ENDING=true", "QUIT_REASON=SessionEnd", "QUIT_SESSION_ENDING=true"][..],
            ),
            (
                "reason_apple_event_unknown_quia",
                &["HOOK_REASON=Unknown", "API_REASON=Unknown", "SESSION_ENDING=false", "QUIT_REASON=Unknown", "QUIT_SESSION_ENDING=false"][..],
            ),
            (
                "reason_apple_event_param_rest",
                &["HOOK_REASON=SessionEnd", "API_REASON=SessionEnd", "SESSION_ENDING=true", "QUIT_REASON=SessionEnd", "QUIT_SESSION_ENDING=true"][..],
            ),
            (
                "reason_survives_cleared_apple_event",
                &[
                    "HANDLER_SAW_AE=true",
                    "DELEGATE_ANSWER=2",
                    "AFTER_SEND_AE=false",
                    "HOOK_AE_PRESENT=false",
                    "HOOK_REASON=SessionEnd",
                    "API_REASON=SessionEnd",
                    "SESSION_ENDING=true",
                    "QUIT_RAN=1",
                ][..],
            ),
        ] {
            let (status, log) = run_child(case);
            assert_eq!(status.signal(), None, "{case} aborted with signal: {status:?}\n{log}");
            assert!(status.success(), "{case} failed: {status:?}\n{log}");
            for marker in expected_markers {
                assert!(log.contains(marker), "{case} missing {marker:?} in:\n{log}");
            }
        }
        println!("macos_quit_request: ok");
    }

    fn case_no_hook_delegate_now() {
        rune::orderly_exit();
        let app = App::new(AppSpec::new("no-hook-now", (120.0, 80.0), || (), |_, _| el()))
            .args(Vec::<String>::new())
            .accessory()
            .windowless()
            .on_quit(|_, _| {
                let n = QUIT_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                eprintln!("QUIT_RAN={n}");
            });
        let handle = app.handle();
        let quit_handle = handle.clone();
        after_resumed(&handle, move || {
            let mtm = MainThreadMarker::new().expect("main thread");
            let ns = check_hidden_app(mtm);
            let reply = ask_delegate_directly(&ns);
            eprintln!("DELEGATE_ANSWER={reply}");
            assert_eq!(reply, TERMINATE_NOW);
            quit_handle.quit();
        });
        app.run();
    }

    fn case_no_hook_terminate() {
        let app = App::new(AppSpec::new("no-hook-term", (120.0, 80.0), || (), |_, _| el()))
            .args(Vec::<String>::new())
            .accessory()
            .windowless()
            .on_quit(|_, _| {
                let n = QUIT_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                eprintln!("QUIT_RAN={n}");
            });
        let handle = app.handle();
        after_resumed(&handle, || {
            let mtm = MainThreadMarker::new().expect("main thread");
            let ns = check_hidden_app(mtm);
            eprintln!("BEFORE_TERMINATE");
            trigger_real_terminate(&ns);
        });
        app.run();
    }

    fn case_hook_delegate_later() {
        rune::orderly_exit();
        let app = App::new(AppSpec::new("hook-later", (120.0, 80.0), || (), |_, _| el()))
            .args(Vec::<String>::new())
            .accessory()
            .windowless()
            .on_quit_request(|_, _| {
                let n = HOOK_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                eprintln!("HOOK_RAN={n}");
                QuitResponse::Defer
            })
            .on_quit(|_, _| {
                let n = QUIT_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                eprintln!("QUIT_RAN={n}");
            });
        let handle = app.handle();
        let quit_handle = handle.clone();
        after_resumed(&handle, move || {
            let mtm = MainThreadMarker::new().expect("main thread");
            let ns = check_hidden_app(mtm);
            let reply = ask_delegate_directly(&ns);
            eprintln!("DELEGATE_ANSWER={reply}");
            assert_eq!(reply, TERMINATE_LATER);
            // Let WakeEvent::QuitRequest run and reply NO before exiting programmatically.
            std::thread::spawn(move || {
                let start = rune::time::now();
                while HOOK_COUNT.load(Ordering::SeqCst) == 0 && start.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                std::thread::sleep(Duration::from_millis(50));
                quit_handle.quit();
            });
        });
        app.run();
    }

    fn case_hook_returns_quit() {
        let app = App::new(AppSpec::new("hook-quit", (120.0, 80.0), || (), |_, _| el()))
            .args(Vec::<String>::new())
            .accessory()
            .windowless()
            .on_quit_request(|_, _| {
                assert!(!rune::quitting(), "quitting() must be false while on_quit_request runs");
                let n = HOOK_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                eprintln!("HOOK_RAN={n}");
                QuitResponse::Quit
            })
            .on_quit(|_, _| {
                assert!(rune::quitting(), "quitting() must be true in on_quit");
                let n = QUIT_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                eprintln!("QUIT_RAN={n}");
            });
        let handle = app.handle();
        after_resumed(&handle, || {
            let mtm = MainThreadMarker::new().expect("main thread");
            let ns = check_hidden_app(mtm);
            trigger_real_terminate(&ns);
        });
        app.run();
    }

    fn case_hook_defers_then_tx_quit() {
        rune::orderly_exit();
        let app = App::new(AppSpec::new("hook-defer", (120.0, 80.0), || 0u32, |_, _| el()))
            .args(Vec::<String>::new())
            .accessory()
            .windowless()
            .on_quit_request(|s, _| {
                assert!(!rune::quitting(), "quitting() must stay false on Defer");
                *s += 1;
                let n = HOOK_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                eprintln!("HOOK_CALL={n}");
                QuitResponse::Defer
            })
            .on_quit(|_, _| {
                let n = QUIT_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                eprintln!("QUIT_RAN={n}");
            });
        let handle = app.handle();
        let drive = handle.clone();
        after_resumed(&handle, move || {
            let handle = drive;
            let mtm = MainThreadMarker::new().expect("main thread");
            let ns = check_hidden_app(mtm);
            // 1. First real terminate: returns once replyToApplicationShouldTerminate:NO runs.
            trigger_real_terminate(&ns);
            eprintln!("TERMINATE1_RETURNED");
            assert_eq!(HOOK_COUNT.load(Ordering::SeqCst), 1);
            assert_eq!(QUIT_COUNT.load(Ordering::SeqCst), 0);
            assert!(!rune::quitting());

            // 2. Prove the loop returned to kCFRunLoopDefaultMode and processes normal updates,
            //    then fire a second real terminate: and finally exit via Tx::quit().
            let h = handle.clone();
            on_default_mode(move || {
                h.update(|s, _| {
                    assert_eq!(*s, 1);
                    eprintln!("DEFAULT_MODE_UPDATE=1");
                });
                let h2 = h.clone();
                on_default_mode(move || {
                    let mtm = MainThreadMarker::new().expect("main thread");
                    let ns = NSApplication::sharedApplication(mtm);
                    trigger_real_terminate(&ns);
                    eprintln!("TERMINATE2_RETURNED");
                    assert_eq!(HOOK_COUNT.load(Ordering::SeqCst), 2);
                    assert_eq!(QUIT_COUNT.load(Ordering::SeqCst), 0);
                    eprintln!("HOOK_TOTAL={}", HOOK_COUNT.load(Ordering::SeqCst));
                    // 3. Programmatic Tx::quit() exits cleanly without re-asking on_quit_request.
                    h2.update(|_, tx| tx.quit());
                });
            });
        });
        app.run();
        assert_eq!(HOOK_COUNT.load(Ordering::SeqCst), 2, "Tx::quit must not re-invoke on_quit_request");
        assert_eq!(QUIT_COUNT.load(Ordering::SeqCst), 1);
    }

    fn case_tx_quit_inside_hook() {
        let app = App::new(AppSpec::new("tx-quit-in-hook", (120.0, 80.0), || (), |_, _| el()))
            .args(Vec::<String>::new())
            .accessory()
            .windowless()
            .on_quit_request(|_, tx| {
                let n = HOOK_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                eprintln!("HOOK_RAN={n}");
                // Calling Tx::quit() inside on_quit_request must upgrade the pending
                // NSTerminateLater reply to YES even when the hook returns Defer.
                tx.quit();
                QuitResponse::Defer
            })
            .on_quit(|_, _| {
                let n = QUIT_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                eprintln!("QUIT_RAN={n}");
            });
        let handle = app.handle();
        after_resumed(&handle, || {
            let mtm = MainThreadMarker::new().expect("main thread");
            let ns = check_hidden_app(mtm);
            trigger_real_terminate(&ns);
        });
        app.run();
    }

    fn case_two_hosts_order_and_short_circuit() {
        rune::orderly_exit();
        let res = rune::try_run_windows_with_args(RunOptions { accessory: true }, std::iter::empty::<String>(), |_| {
            let h1 = App::new(AppSpec::new("h1", (120.0, 80.0), || (), |_, _| el()))
                .windowless()
                .on_quit_request(|_, _| {
                    ORDER.lock().unwrap().push("h1");
                    if HOST1_DEFER.load(Ordering::SeqCst) { QuitResponse::Defer } else { QuitResponse::Quit }
                })
                .on_quit(|_, _| {
                    let n = QUIT_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                    eprintln!("QUIT_TOTAL={n}");
                });
            let h1_handle = h1.handle();
            let h2 = App::new(AppSpec::new("h2", (120.0, 80.0), || (), |_, _| el()))
                .windowless()
                .on_quit_request(|_, _| {
                    ORDER.lock().unwrap().push("h2");
                    QuitResponse::Defer
                })
                .on_quit(|_, _| {
                    let n = QUIT_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                    eprintln!("QUIT_TOTAL={n}");
                });
            let drive = h1_handle.clone();
            after_resumed(&h1_handle, move || {
                let h1_handle = drive;
                let mtm = MainThreadMarker::new().expect("main thread");
                let ns = check_hidden_app(mtm);
                // First terminate: h1 allows, h2 defers -> both run in order.
                trigger_real_terminate(&ns);
                eprintln!("AFTER_T1={}", ORDER.lock().unwrap().join(","));

                // Second terminate: h1 defers -> short-circuits before h2.
                HOST1_DEFER.store(true, Ordering::SeqCst);
                let h = h1_handle.clone();
                on_default_mode(move || {
                    let mtm = MainThreadMarker::new().expect("main thread");
                    let ns = NSApplication::sharedApplication(mtm);
                    trigger_real_terminate(&ns);
                    eprintln!("AFTER_T2={}", ORDER.lock().unwrap().join(","));
                    h.quit();
                });
            });
            vec![WindowSpec::from_app("h1", h1), WindowSpec::from_app("h2", h2)]
        });
        assert!(res.is_ok(), "run_windows_with failed: {res:?}");
        assert_eq!(QUIT_COUNT.load(Ordering::SeqCst), 2);
    }

    fn case_reason_direct_terminate() {
        let app = App::new(AppSpec::new("reason-direct", (120.0, 80.0), || (), |_, _| el()))
            .args(Vec::<String>::new())
            .accessory()
            .windowless()
            .on_quit_request_with_reason(|_, reason, _| {
                eprintln!("HOOK_REASON={}", reason_label(reason));
                eprintln!("API_REASON={}", reason_label(rune::quit_reason()));
                eprintln!("SESSION_ENDING={}", rune::session_ending());
                QuitResponse::Quit
            })
            .on_quit(|_, _| {
                eprintln!("QUIT_REASON={}", reason_label(rune::quit_reason()));
                eprintln!("QUIT_SESSION_ENDING={}", rune::session_ending());
            });
        let handle = app.handle();
        after_resumed(&handle, || {
            let mtm = MainThreadMarker::new().expect("main thread");
            let ns = check_hidden_app(mtm);
            trigger_real_terminate(&ns);
        });
        app.run();
    }

    fn case_reason_apple_event(reason_attr: Option<u32>, reason_param: Option<u32>) {
        let app = App::new(AppSpec::new("reason-ae", (120.0, 80.0), || (), |_, _| el()))
            .args(Vec::<String>::new())
            .accessory()
            .windowless()
            .on_quit_request_with_reason(|_, reason, _| {
                eprintln!("HOOK_REASON={}", reason_label(reason));
                eprintln!("API_REASON={}", reason_label(rune::quit_reason()));
                eprintln!("SESSION_ENDING={}", rune::session_ending());
                QuitResponse::Quit
            })
            .on_quit(|_, _| {
                eprintln!("QUIT_REASON={}", reason_label(rune::quit_reason()));
                eprintln!("QUIT_SESSION_ENDING={}", rune::session_ending());
            });
        let handle = app.handle();
        after_resumed(&handle, move || {
            let mtm = MainThreadMarker::new().expect("main thread");
            let _ns = check_hidden_app(mtm);
            send_quit_apple_event(reason_attr, reason_param);
        });
        app.run();
    }

    extern "C" fn capture_quit_ae_and_return_later(
        _: *mut AnyObject,
        _: Sel,
        _: *mut AnyObject,
        _: *mut AnyObject,
    ) {
        let mtm = MainThreadMarker::new().expect("main thread");
        let ns = NSApplication::sharedApplication(mtm);
        eprintln!("HANDLER_SAW_AE={}", has_current_apple_event());
        let reply = ask_delegate_directly(&ns);
        eprintln!("DELEGATE_ANSWER={reply}");
        assert_eq!(reply, TERMINATE_LATER);
    }

    fn case_reason_survives_cleared_apple_event() {
        rune::orderly_exit();
        let app = App::new(AppSpec::new("reason-async", (120.0, 80.0), || (), |_, _| el()))
            .args(Vec::<String>::new())
            .accessory()
            .windowless()
            .on_quit_request_with_reason(|_, reason, _| {
                eprintln!("HOOK_AE_PRESENT={}", has_current_apple_event());
                eprintln!("HOOK_REASON={}", reason_label(reason));
                eprintln!("API_REASON={}", reason_label(rune::quit_reason()));
                eprintln!("SESSION_ENDING={}", rune::session_ending());
                HOOK_COUNT.fetch_add(1, Ordering::SeqCst);
                QuitResponse::Defer
            })
            .on_quit(|_, _| {
                let n = QUIT_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                eprintln!("QUIT_RAN={n}");
            });
        let handle = app.handle();
        let quit_handle = handle.clone();
        after_resumed(&handle, move || {
            let mtm = MainThreadMarker::new().expect("main thread");
            let _ns = check_hidden_app(mtm);
            // Install a temporary handler for `'aevt'/'quit'` that invokes Rune's
            // `applicationShouldTerminate:` while `currentAppleEvent` is populated and
            // immediately unwinds before `WakeEvent::QuitRequest` runs on the event loop,
            // proving the reason was captured synchronously before `currentAppleEvent` cleared.
            let mut builder = ClassBuilder::new(c"RuneQuitReasonTestHandler", class!(NSObject))
                .expect("register test AE handler class");
            // SAFETY: method signature matches `(id, SEL, NSAppleEventDescriptor*, NSAppleEventDescriptor*) -> void`.
            unsafe {
                builder.add_method(
                    sel!(handleQuitEvent:withReplyEvent:),
                    capture_quit_ae_and_return_later as extern "C" fn(_, _, _, _),
                );
            }
            let cls = builder.register();
            autoreleasepool(|_| {
                // SAFETY: main-thread Foundation calls installing the test AE handler and
                // dispatching a real `'aevt'/'quit'` with `kAEQuitReason = 'logo'`.
                unsafe {
                    let handler: *mut AnyObject = msg_send![cls, new];
                    let mgr: *mut AnyObject = msg_send![class!(NSAppleEventManager), sharedAppleEventManager];
                    let _: () = msg_send![
                        mgr,
                        setEventHandler: handler,
                        andSelector: sel!(handleQuitEvent:withReplyEvent:),
                        forEventClass: K_CORE_EVENT_CLASS,
                        andEventID: K_AE_QUIT_APPLICATION
                    ];
                }
            });
            send_quit_apple_event(Some(K_AE_LOG_OUT), None);
            eprintln!("AFTER_SEND_AE={}", has_current_apple_event());
            assert!(!has_current_apple_event(), "currentAppleEvent must be cleared after handler unwinds");
            std::thread::spawn(move || {
                let start = rune::time::now();
                while HOOK_COUNT.load(Ordering::SeqCst) == 0 && start.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                std::thread::sleep(Duration::from_millis(50));
                quit_handle.quit();
            });
        });
        app.run();
    }
}
