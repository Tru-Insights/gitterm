//! WebKit host: local Viewer documents in a nonpersistent store, or a remote
//! Page in GPUI's own login store. The only local message asks to close a viewer.
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    ptr::NonNull,
    rc::Rc,
    sync::Arc,
};

use block2::{DynBlock, RcBlock};
use gpui::{Image, ImageFormat, Window};
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, ProtocolObject},
};
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSEvent, NSEventMask, NSEventModifierFlags, NSImage,
    NSView,
};
use objc2_foundation::{
    NSDictionary, NSError, NSObject, NSObjectProtocol, NSOperatingSystemVersion, NSPoint,
    NSProcessInfo, NSRect, NSSize, NSString, NSURL, NSURLRequest, NSUUID,
};
use objc2_web_kit::{
    WKNavigation, WKNavigationAction, WKNavigationActionPolicy, WKNavigationDelegate,
    WKScriptMessage, WKScriptMessageHandler, WKSnapshotConfiguration, WKUserContentController,
    WKWebView, WKWebViewConfiguration, WKWebsiteDataStore,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use gitterm_core::{
    page_navigation::{PageNavigationContext, PageNavigationDecision, page_navigation_decision},
    page_store::PageStore,
};

use super::{
    Document,
    overlay::{Geometry, LoadTicket, Snapshot, SnapshotTicket},
};

/// UI-thread interface. `hide` MUST synchronously hide/detach the native view;
/// snapshot initiation and completion must never control native visibility.
pub trait SurfaceHost {
    /// Start injection; report native navigation completion separately. Returning
    /// Ok does not permit display or capture of the still-loading document.
    fn load(&mut self, ticket: LoadTicket, document: &Document) -> Result<(), String>;
    fn show(&mut self, geometry: Geometry) -> Result<(), String>;
    fn hide(&mut self);
    fn clear(&mut self);
    fn snapshot(&mut self, ticket: SnapshotTicket) -> Result<(), String>;
}

pub type SnapshotResult = (SnapshotTicket, Result<Snapshot, String>);
pub type NavigationResult = (LoadTicket, Result<(), String>);

#[derive(Default)]
struct NavigationState {
    injection: Cell<bool>,
    close_requested: Cell<bool>,
    /// A remote Page: navigation follows its `PagePolicy`, not the local policy.
    page: Option<Rc<RefCell<PagePolicy>>>,
    /// The Page URL just requested; its own first navigation always loads.
    page_request: RefCell<Option<String>>,
    pending: RefCell<Option<(Retained<WKNavigation>, LoadTicket)>>,
    results: RefCell<VecDeque<NavigationResult>>,
    external: RefCell<Vec<String>>,
}

impl NavigationState {
    fn finish(&self, navigation: Option<&WKNavigation>, result: Result<(), String>) {
        let mut pending = self.pending.borrow_mut();
        if let Some((expected, _)) = pending.as_ref()
            && navigation.is_some_and(|navigation| std::ptr::eq(&**expected, navigation))
        {
            let (_, ticket) = pending.take().expect("matched pending navigation");
            self.results.borrow_mut().push_back((ticket, result));
        }
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = NavigationState]
    struct LocalNavigation;

    unsafe impl NSObjectProtocol for LocalNavigation {}
    unsafe impl WKScriptMessageHandler for LocalNavigation {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn received(&self, _: &WKUserContentController, message: &WKScriptMessage) {
            // A child frame cannot dismiss the dedicated viewer.
            if unsafe { message.frameInfo().isMainFrame() }
                && unsafe { message.body() }
                    .downcast_ref::<NSString>()
                    .is_some_and(|body| body.to_string() == "close")
            {
                self.ivars().close_requested.set(true);
            }
        }
    }
    unsafe impl WKNavigationDelegate for LocalNavigation {
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        unsafe fn decide(
            &self,
            _view: &WKWebView,
            action: &WKNavigationAction,
            decision: &DynBlock<dyn Fn(WKNavigationActionPolicy)>,
        ) {
            let url = unsafe { action.request().URL() }.and_then(|url| url.absoluteString());
            // targetFrame is nil for target=_blank/window.open. No new native
            // window or persistent Page surface is created for local documents.
            let target: Option<Retained<NSObject>> = unsafe { msg_send![action, targetFrame] };
            let url = url.as_ref().map(|url| url.to_string());
            let policy = if let Some(page) = &self.ivars().page {
                // SAFETY: targetFrame is a WKFrameInfo, which answers isMainFrame.
                let main_frame = target
                    .as_ref()
                    .is_some_and(|frame| unsafe { msg_send![&**frame, isMainFrame] });
                let requested = main_frame
                    .then(|| self.ivars().page_request.borrow_mut().take())
                    .flatten();
                let allowed = if requested.is_some() && requested == url {
                    true
                } else if let Ok(mut page) = page.try_borrow_mut() {
                    page.decide(url.as_deref(), target.is_none(), main_frame)
                } else {
                    // An unavailable policy fails closed, as Iced's does.
                    eprintln!("[page] navigation policy busy; cancelled");
                    false
                };
                // The policy queued any browser open or reopen itself.
                return decision.call((if allowed {
                    WKNavigationActionPolicy::Allow
                } else {
                    WKNavigationActionPolicy::Cancel
                },));
            } else {
                document_navigation(&self.ivars().injection, url.as_deref(), target.is_none())
            };
            if policy == DocumentNavigation::External
                && let Some(url) = url
            {
                self.ivars().external.borrow_mut().push(url);
            }
            decision.call((if policy == DocumentNavigation::Allow {
                WKNavigationActionPolicy::Allow
            } else {
                WKNavigationActionPolicy::Cancel
            },));
        }

        #[unsafe(method(webView:didFinishNavigation:))]
        unsafe fn finished(&self, _view: &WKWebView, navigation: Option<&WKNavigation>) {
            self.ivars().finish(navigation, Ok(()));
        }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        unsafe fn failed(
            &self,
            _view: &WKWebView,
            navigation: Option<&WKNavigation>,
            error: &NSError,
        ) {
            self.ivars().finish(
                navigation,
                Err(format!(
                    "Retained content navigation failed: {}",
                    error.localizedDescription()
                )),
            );
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        unsafe fn provisional_failed(
            &self,
            _view: &WKWebView,
            navigation: Option<&WKNavigation>,
            error: &NSError,
        ) {
            self.ivars().finish(
                navigation,
                Err(format!(
                    "Retained content navigation failed: {}",
                    error.localizedDescription()
                )),
            );
        }
    }
);

pub(super) fn allow_injected_document(pending: &Cell<bool>, url: Option<&str>) -> bool {
    pending.replace(false) && url == Some("about:blank")
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum DocumentNavigation {
    Allow,
    External,
    Cancel,
}

pub(super) fn document_navigation(
    pending: &Cell<bool>,
    url: Option<&str>,
    new_window: bool,
) -> DocumentNavigation {
    if allow_injected_document(pending, url) {
        return DocumentNavigation::Allow;
    }
    let Some(url) = url else {
        return DocumentNavigation::Cancel;
    };
    if !new_window && url.starts_with("about:blank#") {
        return DocumentNavigation::Allow;
    }
    let parsed = NSURL::URLWithString(&NSString::from_str(url));
    let network = parsed.as_ref().is_some_and(|url| {
        url.scheme().is_some_and(|scheme| {
            matches!(
                scheme.to_string().to_ascii_lowercase().as_str(),
                "http" | "https"
            )
        }) && url.host().is_some_and(|host| !host.is_empty())
    });
    // Iced's Viewer has a new-window handler only: a popup opens http(s) in
    // the browser and drops every other scheme. Navigation inside the frame
    // has no policy, so file:, mailto:, custom and javascript: links go to
    // WebKit as they do there.
    if !new_window {
        DocumentNavigation::Allow
    } else if network {
        DocumentNavigation::External
    } else {
        DocumentNavigation::Cancel
    }
}

/// What an embedded Page's navigation asks its window to do afterwards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageRequest {
    /// An allowed main-frame navigation: the Page now shows this URL.
    Navigated(String),
    /// Open this HTTP(S) URL in the default browser.
    External(String),
    /// Open this URL in the Page with that store (Iced `open_page_in_store`).
    Reopen(String, PageStore),
}

/// A Page's link policy: Iced's wry handlers around the shared
/// `page_navigation_decision`. Popups open in the browser; main-frame
/// navigations follow the decision; embedded frames open externally, as in wry.
#[derive(Debug)]
pub struct PagePolicy {
    pub context: PageNavigationContext,
    requests: Vec<PageRequest>,
}

impl PagePolicy {
    pub fn new(context: PageNavigationContext) -> Self {
        Self {
            context,
            requests: Vec::new(),
        }
    }

    /// Whether WebKit may load `url`; queues the other effects for the window.
    pub fn decide(&mut self, url: Option<&str>, new_window: bool, main_frame: bool) -> bool {
        let Some(url) = url else {
            return false;
        };
        if new_window || !main_frame {
            if gitterm_core::page_navigation::page_new_window_decision(url)
                == PageNavigationDecision::External
            {
                self.requests.push(PageRequest::External(url.to_owned()));
            }
            return false;
        }
        match page_navigation_decision(url, &self.context) {
            PageNavigationDecision::Allow => {
                // Redirects are decided against the page they leave.
                self.context.url = url.to_owned();
                self.requests.push(PageRequest::Navigated(url.to_owned()));
                true
            }
            PageNavigationDecision::Reopen(store) => {
                self.requests
                    .push(PageRequest::Reopen(url.to_owned(), store));
                false
            }
            PageNavigationDecision::External => {
                self.requests.push(PageRequest::External(url.to_owned()));
                false
            }
            PageNavigationDecision::Cancel => false,
        }
    }

    pub fn drain(&mut self) -> Vec<PageRequest> {
        std::mem::take(&mut self.requests)
    }
}

/// The WebKit store a Page uses: GPUI's own default store, or the persistent
/// store with Iced's identifier for that login, held in GPUI's app data.
fn page_data_store(
    store: &PageStore,
    mtm: MainThreadMarker,
) -> Result<Retained<WKWebsiteDataStore>, String> {
    let unavailable = || format!("Page {} · not available in preview", store.label());
    let Some(bytes) = store.identifier() else {
        return Ok(unsafe { WKWebsiteDataStore::defaultDataStore(mtm) });
    };
    // dataStoreForIdentifier: is macOS 14+.
    let version = NSOperatingSystemVersion {
        majorVersion: 14,
        minorVersion: 0,
        patchVersion: 0,
    };
    if !NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(version) {
        return Err(unavailable());
    }
    let identifier =
        NSUUID::from_string(&NSString::from_str(&uuid_string(bytes))).ok_or_else(unavailable)?;
    Ok(unsafe { WKWebsiteDataStore::dataStoreForIdentifier(&identifier, mtm) })
}

/// RFC 4122 text form, so NSUUID parses the bytes without a raw-pointer init.
pub(super) fn uuid_string(bytes: [u8; 16]) -> String {
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditKey {
    Copy,
    SelectAll,
}

/// `key` ignores modifiers; Caps Lock does not change the command. A web page may
/// have its own Cmd+A, so only a local document gives that one to WebKit.
fn edit_key(key: &str, modifiers: NSEventModifierFlags, local: bool) -> Option<EditKey> {
    let held = modifiers & NSEventModifierFlags::DeviceIndependentFlagsMask;
    if held & !NSEventModifierFlags::CapsLock != NSEventModifierFlags::Command {
        return None;
    }
    match key.to_ascii_lowercase().as_str() {
        "c" => Some(EditKey::Copy),
        "a" if local => Some(EditKey::SelectAll),
        _ => None,
    }
}

/// WebKit takes Copy and Select All from an Edit menu, which GitTerm does not
/// have, so the page never saw them. Give them to it while it holds the keyboard.
struct EditKeys(Option<Retained<AnyObject>>);

impl EditKeys {
    fn new(view: Retained<WKWebView>, local: bool) -> Self {
        let handler = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
            // SAFETY: AppKit passes a live event, on the main thread.
            let key = unsafe { event.as_ref() };
            let focused = view
                .window()
                .and_then(|window| window.firstResponder())
                .is_some_and(|responder| {
                    responder
                        .downcast_ref::<NSView>()
                        .is_some_and(|responder| responder.isDescendantOf(&view))
                });
            let command = (focused
                && key.windowNumber() == view.window().map_or(0, |w| w.windowNumber()))
            .then(|| key.charactersIgnoringModifiers())
            .flatten()
            .and_then(|text| edit_key(&text.to_string(), key.modifierFlags(), local));
            let sender = None::<&AnyObject>;
            // SAFETY: WKWebView implements both standard responder actions.
            match command {
                Some(EditKey::Copy) => unsafe { msg_send![&*view, copy: sender] },
                Some(EditKey::SelectAll) => unsafe { msg_send![&*view, selectAll: sender] },
                None => return event.as_ptr(),
            }
            std::ptr::null_mut()
        });
        // SAFETY: the handler returns the event it was given, or null.
        Self(unsafe {
            NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &handler)
        })
    }
}

impl Drop for EditKeys {
    fn drop(&mut self) {
        if let Some(monitor) = self.0.take() {
            // SAFETY: AppKit returned this monitor, and it is removed once.
            unsafe { NSEvent::removeMonitor(&monitor) };
        }
    }
}

/// One hidden-on-construction child view with an immutable store: nonpersistent
/// for local documents, the Page's login store for a remote Page.
/// Drop before its GPUI window. PR9 drains results on the UI thread and feeds
/// them to `complete_snapshot`, then notifies the pane; callbacks never show it.
pub struct LocalWebKitHost {
    view: Retained<WKWebView>,
    parent: Retained<NSView>,
    navigation: Retained<LocalNavigation>,
    results: Rc<RefCell<VecDeque<SnapshotResult>>>,
    _edit_keys: EditKeys,
}

impl LocalWebKitHost {
    pub fn new(window: &Window, page: Option<Rc<RefCell<PagePolicy>>>) -> Result<Self, String> {
        let mtm = MainThreadMarker::new().ok_or("WebKit host requires the main thread")?;
        let store = match &page {
            Some(policy) => page_data_store(&policy.borrow().context.store, mtm)?,
            None => unsafe { WKWebsiteDataStore::nonPersistentDataStore(mtm) },
        };
        let handle = HasWindowHandle::window_handle(window)
            .map_err(|e| format!("Cannot get native window: {e}"))?;
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            return Err("Retained content requires a macOS window".into());
        };
        // SAFETY: GPUI's live AppKit handle is an NSView, borrowed on its main
        // thread. Retain it until this host detaches in Drop.
        let parent = unsafe { Retained::retain(handle.ns_view.as_ptr().cast::<NSView>()) }
            .ok_or("Missing native parent view")?;
        let local = page.is_none();
        let navigation: Retained<LocalNavigation> = unsafe {
            let allocated = LocalNavigation::alloc(mtm).set_ivars(NavigationState {
                page,
                ..NavigationState::default()
            });
            msg_send![super(allocated), init]
        };
        // SAFETY: configuration and all native view operations stay on the main
        // thread. Local content can only request close; only a Page persists data.
        let view = unsafe {
            let configuration = WKWebViewConfiguration::new(mtm);
            configuration.setWebsiteDataStore(&store);
            if local {
                configuration
                    .userContentController()
                    .addScriptMessageHandler_name(
                        ProtocolObject::from_ref(&*navigation),
                        &NSString::from_str("gittermViewer"),
                    );
            }
            let view = WKWebView::initWithFrame_configuration(
                WKWebView::alloc(mtm),
                NSRect::ZERO,
                &configuration,
            );
            view.setNavigationDelegate(Some(ProtocolObject::from_ref(&*navigation)));
            view
        };
        view.setHidden(true);
        parent.addSubview(&view);
        Ok(Self {
            _edit_keys: EditKeys::new(view.clone(), local),
            view,
            parent,
            navigation,
            results: Rc::default(),
        })
    }

    pub fn take_close_requested(&mut self) -> bool {
        self.navigation.ivars().close_requested.replace(false)
    }

    pub fn drain_external(&mut self) -> Vec<String> {
        std::mem::take(&mut *self.navigation.ivars().external.borrow_mut())
    }

    pub fn drain_snapshots(&mut self) -> Vec<SnapshotResult> {
        self.results.borrow_mut().drain(..).collect()
    }

    pub fn drain_navigation(&mut self) -> Vec<NavigationResult> {
        self.navigation
            .ivars()
            .results
            .borrow_mut()
            .drain(..)
            .collect()
    }
}

impl SurfaceHost for LocalWebKitHost {
    fn load(&mut self, ticket: LoadTicket, document: &Document) -> Result<(), String> {
        self.hide();
        self.navigation.ivars().pending.borrow_mut().take();
        self.navigation.ivars().external.borrow_mut().clear();
        self.navigation.ivars().close_requested.set(false);
        // SAFETY: main-thread WebKit instance, owned string, no filesystem base
        // URL or read-access grant. The store never changes across replacements.
        let navigation = unsafe {
            self.view.stopLoading();
            if let Some(url) = document.page_url() {
                self.navigation.ivars().injection.set(false);
                let request = NSURL::URLWithString(&NSString::from_str(url))
                    .ok_or("WebKit refused the Page URL")?;
                // Record WebKit's own spelling, which the policy callback reports.
                *self.navigation.ivars().page_request.borrow_mut() =
                    request.absoluteString().map(|url| url.to_string());
                let url = request;
                self.view.loadRequest(&NSURLRequest::requestWithURL(&url))
            } else {
                self.navigation.ivars().injection.set(true);
                self.view
                    .loadHTMLString_baseURL(&NSString::from_str(document.html()), None)
            }
        }
        .ok_or("WebKit refused retained HTML")?;
        *self.navigation.ivars().pending.borrow_mut() = Some((navigation, ticket));
        Ok(())
    }

    fn show(&mut self, geometry: Geometry) -> Result<(), String> {
        geometry
            .pixel_size()
            .ok_or("Invalid retained content geometry")?;
        // AppKit may use a bottom-left origin; GPUI reports top-left points.
        let y = if self.parent.isFlipped() {
            geometry.y
        } else {
            self.parent.bounds().size.height - geometry.y - geometry.height
        };
        self.view.setFrame(NSRect::new(
            NSPoint::new(geometry.x, y),
            NSSize::new(geometry.width, geometry.height),
        ));
        self.view.setHidden(false);
        Ok(())
    }

    fn hide(&mut self) {
        super::focus::reclaim_from(&self.parent, &self.view);
        self.view.setHidden(true);
    }

    fn clear(&mut self) {
        self.hide();
        self.navigation.ivars().pending.borrow_mut().take();
        self.navigation.ivars().external.borrow_mut().clear();
        self.navigation.ivars().close_requested.set(false);
        unsafe {
            self.view.stopLoading();
            self.navigation.ivars().injection.set(true);
            self.view
                .loadHTMLString_baseURL(&NSString::from_str(""), None);
        }
    }

    fn snapshot(&mut self, ticket: SnapshotTicket) -> Result<(), String> {
        let results = self.results.clone();
        let completion = RcBlock::new(move |image: *mut NSImage, error: *mut NSError| {
            // SAFETY: WebKit keeps callback arguments alive for this invocation
            // and invokes its snapshot completion on the main thread.
            let result = unsafe {
                if !error.is_null() {
                    Err(format!(
                        "WebKit snapshot failed: {}",
                        (*error).localizedDescription()
                    ))
                } else {
                    encode_snapshot(image)
                }
            };
            results.borrow_mut().push_back((ticket.clone(), result));
        });
        // Capture is initiated before the coordinator hides the native view.
        // There is deliberately no visibility mutation in the completion block.
        unsafe {
            let configuration = WKSnapshotConfiguration::new(self.view.mtm());
            // Capture the painted state, without waiting for the upcoming hide.
            configuration.setAfterScreenUpdates(false);
            self.view
                .takeSnapshotWithConfiguration_completionHandler(Some(&configuration), &completion);
        }
        Ok(())
    }
}

unsafe fn encode_snapshot(image: *mut NSImage) -> Result<Snapshot, String> {
    let image = unsafe { image.as_ref() }.ok_or("WebKit returned no snapshot")?;
    let data = image
        .TIFFRepresentation()
        .ok_or("Cannot read WebKit snapshot pixels")?;
    let bitmap = NSBitmapImageRep::initWithData(NSBitmapImageRep::alloc(), &data)
        .ok_or("Cannot decode WebKit snapshot pixels")?;
    let width = u32::try_from(bitmap.pixelsWide()).map_err(|_| "Invalid snapshot width")?;
    let height = u32::try_from(bitmap.pixelsHigh()).map_err(|_| "Invalid snapshot height")?;
    let data = unsafe {
        bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    }
    .ok_or("Cannot encode WebKit snapshot")?;
    Ok(Snapshot {
        image: Arc::new(Image::from_bytes(ImageFormat::Png, data.to_vec())),
        pixel_size: (width, height),
    })
}

impl Drop for LocalWebKitHost {
    fn drop(&mut self) {
        self.hide();
        unsafe {
            self.view.stopLoading();
            self.view.setNavigationDelegate(None);
            self.view
                .configuration()
                .userContentController()
                .removeScriptMessageHandlerForName(&NSString::from_str("gittermViewer"));
        }
        self.view.removeFromSuperview();
    }
}

#[cfg(test)]
mod page_policy_tests {
    use super::*;

    #[test]
    fn page_iframes_and_new_windows_open_externally_like_iced_wry() {
        let origin = "https://github.com/example/repo/pull/1";
        let mut policy = PagePolicy::new(PageNavigationContext {
            url: origin.into(),
            store: PageStore::Default,
            github_accounts: Default::default(),
            linear_workspaces: Default::default(),
        });
        for (popup, main) in [(false, false), (true, false), (true, true)] {
            for url in [
                origin,
                "http://example.com/frame",
                "https://example.com/frame",
            ] {
                assert!(!policy.decide(Some(url), popup, main));
                assert_eq!(policy.drain(), vec![PageRequest::External(url.into())]);
                assert_eq!(policy.context.url, origin);
            }
            for url in [
                None,
                Some("about:blank"),
                Some("file:///tmp/fixture"),
                Some("javascript:alert(1)"),
            ] {
                assert!(!policy.decide(url, popup, main));
                assert!(policy.drain().is_empty());
            }
        }
        assert!(policy.decide(Some(origin), false, true));
        assert_eq!(policy.drain(), vec![PageRequest::Navigated(origin.into())]);
    }
}

#[cfg(test)]
mod edit_key_tests {
    use super::*;

    #[test]
    fn only_plain_command_c_and_a_are_taken() {
        let command = NSEventModifierFlags::Command;
        assert_eq!(edit_key("c", command, true), Some(EditKey::Copy));
        assert_eq!(edit_key("c", command, false), Some(EditKey::Copy));
        assert_eq!(edit_key("a", command, true), Some(EditKey::SelectAll));
        // A web page keeps its own Cmd+A.
        assert_eq!(edit_key("a", command, false), None);
        let caps = command | NSEventModifierFlags::CapsLock;
        assert_eq!(edit_key("C", caps, true), Some(EditKey::Copy));
        for modifiers in [
            NSEventModifierFlags::empty(),
            NSEventModifierFlags::Control,
            command | NSEventModifierFlags::Shift,
            command | NSEventModifierFlags::Option,
        ] {
            assert_eq!(edit_key("c", modifiers, true), None);
        }
        assert_eq!(edit_key("k", command, true), None);
    }
}
