//! HTML drawn into PDF pages by WebKit's printing, the shell's side of
//! the engine's PDF writing. The page is loaded into a web view made for
//! the one job, in a window never shown, with JavaScript off and nothing
//! stored; it is printed to a file in the app's temporary folder, read
//! back, and the file removed.

use std::cell::RefCell;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use edge_core::office::pdf::Paper;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol};
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, Message as _, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSBackingStoreType, NSPrintHeaderAndFooter, NSPrintInfo, NSPrintJobSavingURL, NSPrintOperation,
    NSPrintSaveJob, NSPrintingPaginationMode, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{NSError, NSNumber, NSPoint, NSRect, NSSize, NSString, NSURL};
use objc2_web_kit::{
    WKNavigation, WKNavigationDelegate, WKWebView, WKWebViewConfiguration, WKWebpagePreferences,
    WKWebsiteDataStore,
};
use tauri::AppHandle;
use tokio::sync::oneshot;

const WAIT: Duration = Duration::from_secs(60);

type Reply = Result<Vec<u8>, String>;

struct Job {
    paper: Paper,
    out: PathBuf,
    window: RefCell<Option<Retained<NSWindow>>>,
    reply: RefCell<Option<oneshot::Sender<Reply>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "EdgeCoworkPdfPrinter"]
    #[ivars = Job]
    struct Printer;

    unsafe impl NSObjectProtocol for Printer {}

    unsafe impl WKNavigationDelegate for Printer {
        #[unsafe(method(webView:didFinishNavigation:))]
        fn did_finish(&self, view: &WKWebView, _navigation: Option<&WKNavigation>) {
            self.print(view);
        }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn did_fail(&self, _view: &WKWebView, _navigation: Option<&WKNavigation>, error: &NSError) {
            self.finish(Err(format!("the page could not be drawn ({})", error.localizedDescription())));
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn did_fail_early(&self, _view: &WKWebView, _navigation: Option<&WKNavigation>, error: &NSError) {
            self.finish(Err(format!("the page could not be drawn ({})", error.localizedDescription())));
        }

        #[unsafe(method(webViewWebContentProcessDidTerminate:))]
        fn stopped(&self, _view: &WKWebView) {
            self.finish(Err("the page drawing stopped before it finished".into()));
        }
    }

    impl Printer {
        #[unsafe(method(printOperationDidRun:success:contextInfo:))]
        fn did_print(&self, _operation: &NSPrintOperation, success: Bool, _context: *mut c_void) {
            let out = &self.ivars().out;
            let reply = if success.as_bool() {
                std::fs::read(out).map_err(|e| format!("the printed pages could not be read ({e})"))
            } else {
                Err("the pages could not be printed".into())
            };
            let _ = std::fs::remove_file(out);
            self.finish(reply);
        }
    }
);

thread_local! {
    /// Printers at work; the web view and the print operation hold their
    /// delegates weakly.
    static AT_WORK: RefCell<Vec<Retained<Printer>>> = const { RefCell::new(Vec::new()) };
}

impl Printer {
    fn print(&self, view: &WKWebView) {
        let Some(window) = self.ivars().window.borrow().clone() else {
            return;
        };
        let paper = self.ivars().paper;
        let info = NSPrintInfo::new();
        info.setPaperSize(NSSize::new(paper.width, paper.height));
        info.setTopMargin(paper.margin);
        info.setBottomMargin(paper.margin);
        info.setLeftMargin(paper.margin);
        info.setRightMargin(paper.margin);
        info.setHorizontallyCentered(false);
        info.setVerticallyCentered(false);
        info.setHorizontalPagination(NSPrintingPaginationMode::Fit);
        info.setVerticalPagination(NSPrintingPaginationMode::Automatic);
        unsafe {
            info.setJobDisposition(NSPrintSaveJob);
            let settings = info.dictionary();
            let url =
                NSURL::fileURLWithPath(&NSString::from_str(&self.ivars().out.to_string_lossy()));
            settings.insert(NSPrintJobSavingURL, url.as_ref() as &AnyObject);
            settings.insert(
                NSPrintHeaderAndFooter,
                NSNumber::new_bool(false).as_ref() as &AnyObject,
            );
        }
        let operation = unsafe { view.printOperationWithPrintInfo(&info) };
        operation.setShowsPrintPanel(false);
        operation.setShowsProgressPanel(false);
        unsafe {
            operation.runOperationModalForWindow_delegate_didRunSelector_contextInfo(
                &window,
                Some(self.as_ref()),
                Some(sel!(printOperationDidRun:success:contextInfo:)),
                std::ptr::null_mut(),
            );
        }
    }

    fn finish(&self, reply: Reply) {
        let _keep = self.retain();
        if let Some(tx) = self.ivars().reply.borrow_mut().take() {
            let _ = tx.send(reply);
        }
        if let Some(window) = self.ivars().window.borrow_mut().take() {
            window.close();
        }
        AT_WORK.with(|w| w.borrow_mut().retain(|p| !std::ptr::eq(&**p, self)));
    }
}

fn start(
    mtm: MainThreadMarker,
    html: String,
    paper: Paper,
    out: PathBuf,
    tx: oneshot::Sender<Reply>,
) {
    let frame = NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(paper.width, paper.height),
    );
    let config = unsafe { WKWebViewConfiguration::new(mtm) };
    unsafe {
        config.setWebsiteDataStore(&WKWebsiteDataStore::nonPersistentDataStore(mtm));
        let page = WKWebpagePreferences::new(mtm);
        page.setAllowsContentJavaScript(false);
        config.setDefaultWebpagePreferences(Some(&page));
    }
    let view =
        unsafe { WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), frame, &config) };
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            frame,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            true,
        )
    };
    unsafe { window.setReleasedWhenClosed(false) };
    window.setContentView(Some(&view));

    let printer = Printer::alloc(mtm).set_ivars(Job {
        paper,
        out,
        window: RefCell::new(Some(window)),
        reply: RefCell::new(Some(tx)),
    });
    let printer: Retained<Printer> = unsafe { msg_send![super(printer), init] };
    unsafe {
        view.setNavigationDelegate(Some(objc2::runtime::ProtocolObject::from_ref(&*printer)));
        view.loadHTMLString_baseURL(&NSString::from_str(&html), None);
    }
    AT_WORK.with(|w| w.borrow_mut().push(printer));
}

/// The PDF WebKit prints for `html` on `paper`.
pub async fn html_to_pdf(app: &AppHandle, html: String, paper: Paper) -> Reply {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let out = std::env::temp_dir().join(format!(
        "edge-print-{}-{}.pdf",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let (tx, rx) = oneshot::channel();
    app.run_on_main_thread(move || {
        if let Some(mtm) = MainThreadMarker::new() {
            start(mtm, html, paper, out, tx);
        }
    })
    .map_err(|e| format!("the page could not be drawn ({e})"))?;
    match tokio::time::timeout(WAIT, rx).await {
        Ok(Ok(reply)) => reply,
        Ok(Err(_)) => Err("the page drawing stopped before it finished".into()),
        Err(_) => Err(format!(
            "the pages were not drawn within {} seconds",
            WAIT.as_secs()
        )),
    }
}
