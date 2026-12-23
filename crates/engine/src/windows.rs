//! WebView2-specific features: blocking ad and tracker requests, and telling
//! WebView2 when a tab is in the background so it can trim its memory.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use webview2_com::Microsoft::Web::WebView2::Win32::*;

use webview2_com::{
    CapturePreviewCompletedHandler, FrameChildFrameCreatedEventHandler, FrameCreatedEventHandler,
    FrameNavigationStartingEventHandler, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler, SourceChangedEventHandler,
    TrySuspendCompletedHandler, WebResourceRequestedEventHandler, take_pwstr,
};
use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{IStream, STATFLAG_NONAME, STREAM_SEEK_SET};
use windows::core::{Interface, PWSTR, w};
use wry::{MemoryUsageLevel, WebView, WebViewExtWindows};

use crate::RequestRules;

/// Per-page request rules, shared with the page's filter handlers. `None`
/// means a normal tab: the ad blocker as the settings say, nothing else.
type Rules = Option<Rc<Cell<RequestRules>>>;

/// Routes every sub-resource request of `view` through the ad blocker.
pub fn install_request_filter(view: &WebView) -> windows::core::Result<()> {
    install_filter(view, None)
}

/// Like [`install_request_filter`], but `rules` (which the caller can change
/// at any time) also decide which kinds of resources are refused and whether
/// ads are blocked.
pub fn install_request_filter_with(
    view: &WebView,
    rules: Rc<Cell<RequestRules>>,
) -> windows::core::Result<()> {
    install_filter(view, Some(rules))
}

fn install_filter(view: &WebView, rules: Rules) -> windows::core::Result<()> {
    let webview = view.webview();
    let environment = view.environment();
    unsafe {
        // One filter for every kind of request: WebView2 keeps only one
        // filter per address pattern, so adding "*" once per kind left just
        // the last kind and ads were never seen. `filter_request` skips the
        // kinds it does not block. The newer API also covers requests made
        // from iframes, where many ads live; older runtimes fall back.
        let webview22 = webview.cast::<ICoreWebView2_22>().ok();
        match &webview22 {
            Some(webview22) => webview22.AddWebResourceRequestedFilterWithRequestSourceKinds(
                w!("*"),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
            )?,
            None => webview
                .AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?,
        }

        let request_rules = rules.clone();
        let handler = WebResourceRequestedEventHandler::create(Box::new(move |sender, args| {
            let (Some(sender), Some(args)) = (sender, args) else {
                return Ok(());
            };
            filter_request(&environment, &sender, &args, &request_rules)
        }));
        let mut token = 0i64;
        webview.add_WebResourceRequested(&handler, &mut token)?;
    }
    install_frame_filter(&webview, rules)?;
    Ok(())
}

/// The ad blocker to use under `rules`, if any.
fn blocker_for(rules: &Rules) -> Option<&'static crate::blocker::Blocker> {
    match rules.as_ref().and_then(|r| r.get().ads) {
        None => crate::blocker::get(),
        Some(true) => crate::blocker::loaded(),
        Some(false) => None,
    }
}

/// Stops iframes from loading ad and tracker pages (doubleclick, pubmatic
/// and the like). Each such iframe would otherwise load a whole page of ad
/// scripts and, with site isolation, get a WebView2 process of its own.
fn install_frame_filter(webview: &ICoreWebView2, rules: Rules) -> windows::core::Result<()> {
    let Ok(webview4) = webview.cast::<ICoreWebView2_4>() else {
        return Ok(()); // runtime too old for frame events
    };
    // The page's own address, which decides what counts as third-party.
    // Kept up to date from the event's sender so the handlers never hold
    // the webview itself (that would keep it alive after its tab closes).
    let page = Rc::new(RefCell::new(String::new()));
    unsafe {
        let page_url = Rc::clone(&page);
        let handler = SourceChangedEventHandler::create(Box::new(move |sender, _| {
            if let Some(sender) = sender {
                let mut source = PWSTR::null();
                sender.Source(&mut source)?;
                *page_url.borrow_mut() = take_pwstr(source);
            }
            Ok(())
        }));
        let mut token = 0i64;
        webview.add_SourceChanged(&handler, &mut token)?;

        let handler = FrameCreatedEventHandler::create(Box::new(move |_, args| {
            if let Some(args) = args {
                watch_frame(&args.Frame()?, &page, &rules);
            }
            Ok(())
        }));
        webview4.add_FrameCreated(&handler, &mut token)?;
    }
    Ok(())
}

/// Cancels `frame`'s navigations to blocked addresses, and does the same for
/// the iframes inside it.
fn watch_frame(frame: &ICoreWebView2Frame, page: &Rc<RefCell<String>>, rules: &Rules) {
    unsafe {
        let mut token = 0i64;
        if let Ok(frame2) = frame.cast::<ICoreWebView2Frame2>() {
            let page_url = Rc::clone(page);
            let frame_rules = rules.clone();
            let handler = FrameNavigationStartingEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let Some(blocker) = blocker_for(&frame_rules) else {
                    return Ok(());
                };
                let mut uri = PWSTR::null();
                args.Uri(&mut uri)?;
                let uri = take_pwstr(uri);
                if uri.starts_with("http")
                    && blocker.should_block(&uri, &page_url.borrow(), "sub_frame")
                {
                    crate::blocker::note_blocked(&uri);
                    args.SetCancel(true)?;
                }
                Ok(())
            }));
            let _ = frame2.add_NavigationStarting(&handler, &mut token);
        }
        if let Ok(frame7) = frame.cast::<ICoreWebView2Frame7>() {
            let page_url = Rc::clone(page);
            let child_rules = rules.clone();
            let handler = FrameChildFrameCreatedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    watch_frame(&args.Frame()?, &page_url, &child_rules);
                }
                Ok(())
            }));
            let _ = frame7.add_FrameCreated(&handler, &mut token);
        }
    }
}

/// Answers `args` with an empty 403 when its request is an ad or tracker,
/// or a kind of resource the page's `rules` refuse.
fn filter_request(
    environment: &ICoreWebView2Environment,
    sender: &ICoreWebView2,
    args: &ICoreWebView2WebResourceRequestedEventArgs,
    rules: &Rules,
) -> windows::core::Result<()> {
    unsafe {
        let request = args.Request()?;
        let mut uri = PWSTR::null();
        request.Uri(&mut uri)?;
        let uri = take_pwstr(uri);
        let mut context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_OTHER;
        args.ResourceContext(&mut context)?;
        let refuse = || -> windows::core::Result<()> {
            let response =
                environment.CreateWebResourceResponse(None, 403, w!("Blocked"), w!(""))?;
            args.SetResponse(&response)
        };
        if let Some(rules) = rules
            && uri.starts_with("http")
            && rules.get().refuses(request_type(context))
        {
            return refuse();
        }
        // Never block the page itself, only what it loads.
        if !FILTERED.contains(&context) || !uri.starts_with("http") {
            return Ok(());
        }
        let Some(blocker) = blocker_for(rules) else {
            return Ok(());
        };
        let mut source = PWSTR::null();
        sender.Source(&mut source)?;
        let source = take_pwstr(source);
        if blocker.should_block(&uri, &source, request_type(context)) {
            crate::blocker::note_blocked(&uri);
            refuse()?;
        }
    }
    Ok(())
}

/// Reports the page's own navigations (not its iframes') to `report` as JSON
/// text: `{"t":"navstart"}` when one starts, and `{"t":"navdone","ok":..,
/// "status":..,"error":..}` when it ends, with the main document's HTTP
/// status (0 when no response came) and WebView2's error name.
pub fn watch_navigation(view: &WebView, report: Rc<dyn Fn(String)>) -> windows::core::Result<()> {
    let webview = view.webview();
    unsafe {
        let mut token = 0i64;
        let started = Rc::clone(&report);
        let handler = NavigationStartingEventHandler::create(Box::new(move |_, _| {
            started(r#"{"t":"navstart"}"#.to_string());
            Ok(())
        }));
        webview.add_NavigationStarting(&handler, &mut token)?;

        let handler = NavigationCompletedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let mut ok = windows::core::BOOL(0);
            args.IsSuccess(&mut ok)?;
            let mut error = COREWEBVIEW2_WEB_ERROR_STATUS_UNKNOWN;
            args.WebErrorStatus(&mut error)?;
            let mut status = 0i32;
            if let Ok(args2) = args.cast::<ICoreWebView2NavigationCompletedEventArgs2>() {
                let _ = args2.HttpStatusCode(&mut status);
            }
            report(format!(
                r#"{{"t":"navdone","ok":{},"status":{},"error":{}}}"#,
                ok.as_bool(),
                status,
                crate::js_string(web_error_name(error))
            ));
            Ok(())
        }));
        webview.add_NavigationCompleted(&handler, &mut token)?;
    }
    Ok(())
}

fn web_error_name(status: COREWEBVIEW2_WEB_ERROR_STATUS) -> &'static str {
    match status {
        COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_COMMON_NAME_IS_INCORRECT
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_EXPIRED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CLIENT_CERTIFICATE_CONTAINS_ERRORS
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_REVOKED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_IS_INVALID => "certificate error",
        COREWEBVIEW2_WEB_ERROR_STATUS_SERVER_UNREACHABLE => "server unreachable",
        COREWEBVIEW2_WEB_ERROR_STATUS_TIMEOUT => "connection timed out",
        COREWEBVIEW2_WEB_ERROR_STATUS_ERROR_HTTP_INVALID_SERVER_RESPONSE => {
            "invalid server response"
        }
        COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED => "connection aborted",
        COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_RESET => "connection reset",
        COREWEBVIEW2_WEB_ERROR_STATUS_DISCONNECTED => "disconnected",
        COREWEBVIEW2_WEB_ERROR_STATUS_CANNOT_CONNECT => "cannot connect",
        COREWEBVIEW2_WEB_ERROR_STATUS_HOST_NAME_NOT_RESOLVED => "host name not resolved",
        COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED => "canceled",
        COREWEBVIEW2_WEB_ERROR_STATUS_REDIRECT_FAILED => "redirect failed",
        COREWEBVIEW2_WEB_ERROR_STATUS_UNEXPECTED_ERROR => "unexpected error",
        _ => "unknown",
    }
}

/// The kinds of requests ads and trackers use. Pages themselves and
/// video/audio streams are never blocked.
const FILTERED: [COREWEBVIEW2_WEB_RESOURCE_CONTEXT; 10] = [
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_EVENT_SOURCE,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_OTHER,
];

fn request_type(context: COREWEBVIEW2_WEB_RESOURCE_CONTEXT) -> &'static str {
    match context {
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT => "script",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE => "image",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET => "stylesheet",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT => "font",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA => "media",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST
        | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH
        | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_EVENT_SOURCE => "xhr",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET => "websocket",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING => "ping",
        _ => "other",
    }
}

/// Background tabs ask WebView2 to keep as little in memory as it can, and
/// are suspended (scripts and timers stop, memory is trimmed) unless they
/// are playing audio, so music or a YouTube video keeps going.
pub fn set_background(view: &WebView, background: bool) {
    let level = if background {
        MemoryUsageLevel::Low
    } else {
        MemoryUsageLevel::Normal
    };
    let _ = view.set_memory_usage_level(level);
    if !background {
        return; // a suspended webview resumes by itself once visible
    }
    let webview = view.webview();
    unsafe {
        let mut playing = windows::core::BOOL::default();
        if let Ok(webview8) = webview.cast::<ICoreWebView2_8>()
            && webview8.IsDocumentPlayingAudio(&mut playing).is_ok()
            && playing.as_bool()
        {
            return;
        }
        if let Ok(webview3) = webview.cast::<ICoreWebView2_3>() {
            let handler = TrySuspendCompletedHandler::create(Box::new(|_, _| Ok(())));
            let _ = webview3.TrySuspend(&handler);
        }
    }
}

/// Takes a PNG picture of what `view` shows and passes it to `done` (empty
/// bytes on failure). Returns false if the capture could not start.
pub fn capture_png(view: &WebView, done: impl FnOnce(Vec<u8>) + 'static) -> bool {
    let start = || -> windows::core::Result<()> {
        let webview = view.webview();
        let stream = unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true)? };
        let target = stream.clone();
        let handler = CapturePreviewCompletedHandler::create(Box::new(move |result| {
            let png = result
                .and_then(|()| read_stream(&target))
                .unwrap_or_default();
            done(png);
            Ok(())
        }));
        unsafe {
            webview.CapturePreview(
                COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
                &stream,
                &handler,
            )
        }
    };
    match start() {
        Ok(()) => true,
        Err(err) => {
            eprintln!("rbz: page capture failed: {err}");
            false
        }
    }
}

fn read_stream(stream: &IStream) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let mut stat = Default::default();
        stream.Stat(&mut stat, STATFLAG_NONAME)?;
        stream.Seek(0, STREAM_SEEK_SET, None)?;
        let mut bytes = vec![0u8; stat.cbSize as usize];
        let mut read = 0u32;
        stream
            .Read(
                bytes.as_mut_ptr().cast(),
                bytes.len() as u32,
                Some(&mut read),
            )
            .ok()?;
        bytes.truncate(read as usize);
        Ok(bytes)
    }
}

/// Whether each new window `view` asks for came from a click or key press,
/// oldest first. wry decides about a new window a moment after WebView2 asks
/// and doesn't pass this on; it asks in the same order, so its handler takes
/// the front entry each time.
pub fn watch_new_windows(
    view: &WebView,
    clicked: Rc<RefCell<VecDeque<bool>>>,
) -> windows::core::Result<()> {
    let handler = NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
        let mut user = windows::core::BOOL::default();
        if let Some(args) = args {
            let _ = unsafe { args.IsUserInitiated(&mut user) };
        }
        clicked.borrow_mut().push_back(user.as_bool());
        Ok(())
    }));
    let mut token = 0i64;
    unsafe { view.webview().add_NewWindowRequested(&handler, &mut token) }
}

/// Stops loading the page.
pub fn stop(view: &WebView) {
    let _ = unsafe { view.webview().Stop() };
}

/// Raises `view` above the other webviews in the same window.
pub fn bring_to_front(view: &WebView) {
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
    };
    unsafe {
        let _ = SetWindowPos(
            view.hwnd(),
            Some(HWND_TOP),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// Lets WebView2's password manager offer to save passwords and fill in
/// saved ones (including passwords imported from other browsers).
pub fn enable_password_saving(view: &WebView) {
    unsafe {
        if let Ok(settings) = view
            .webview()
            .Settings()
            .and_then(|s| s.cast::<ICoreWebView2Settings4>())
        {
            let _ = settings.SetIsPasswordAutosaveEnabled(true);
            let _ = settings.SetIsGeneralAutofillEnabled(true);
        }
    }
}

/// Adds `cookies` to the shared cookie jar. Returns how many were taken.
pub fn add_cookies(view: &WebView, cookies: &[crate::Cookie]) -> usize {
    use windows::core::HSTRING;
    let Ok(manager) = (unsafe {
        view.webview()
            .cast::<ICoreWebView2_2>()
            .and_then(|w| w.CookieManager())
    }) else {
        return 0;
    };
    let mut added = 0;
    for c in cookies {
        unsafe {
            let Ok(cookie) = manager.CreateCookie(
                &HSTRING::from(&c.name),
                &HSTRING::from(&c.value),
                &HSTRING::from(&c.domain),
                &HSTRING::from(&c.path),
            ) else {
                continue;
            };
            if let Some(expires) = c.expires {
                let _ = cookie.SetExpires(expires);
            }
            let _ = cookie.SetIsSecure(c.secure);
            let _ = cookie.SetIsHttpOnly(c.http_only);
            let same_site = match c.same_site {
                Some(crate::SameSite::None) => Some(COREWEBVIEW2_COOKIE_SAME_SITE_KIND_NONE),
                Some(crate::SameSite::Lax) => Some(COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX),
                Some(crate::SameSite::Strict) => Some(COREWEBVIEW2_COOKIE_SAME_SITE_KIND_STRICT),
                None => None,
            };
            if let Some(kind) = same_site {
                let _ = cookie.SetSameSite(kind);
            }
            if manager.AddOrUpdateCookie(&cookie).is_ok() {
                added += 1;
            }
        }
    }
    added
}
