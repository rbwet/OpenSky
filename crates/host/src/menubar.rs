//! The menu-bar UI: a status item showing who is connected and how the stream
//! is doing, with the pairing details one click away.
//!
//! This owns the main thread (AppKit requires it); networking and the video
//! pipeline run on their own threads and are only observed from here.

use crate::SharedStatus;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSMenu, NSMenuItem, NSPasteboard, NSPasteboardTypeString, NSStatusBar,
    NSStatusItem, NSVariableStatusItemLength, NSWorkspace,
};
use objc2_foundation::{NSObject, NSObjectProtocol, NSString, NSTimer, NSURL};
use opensky_mac::cg;

/// What the menu needs from the rest of the host.
pub struct MenuModel {
    pub status: SharedStatus,
    /// The ready-to-paste `opensky …` command for a client.
    pub connect_command: String,
    pub token: String,
    pub fingerprint: String,
    /// Whether this host streams the real screen (and so needs Screen Recording).
    pub needs_screen_recording: bool,
    /// Called once when the user chooses Quit; must stop the server and return
    /// when it is safe to exit (sessions torn down, keys released).
    pub on_quit: Box<dyn Fn()>,
}

struct Ivars {
    model: MenuModel,
    status_item: Retained<NSStatusItem>,
    listening: Retained<NSMenuItem>,
    client: Retained<NSMenuItem>,
    stats: Retained<NSMenuItem>,
    screen_recording: Retained<NSMenuItem>,
    accessibility: Retained<NSMenuItem>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop impl.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "OpenSkyMenuController"]
    #[ivars = Ivars]
    struct MenuController;

    unsafe impl NSObjectProtocol for MenuController {}

    impl MenuController {
        #[unsafe(method(tick:))]
        fn tick(&self, _timer: Option<&AnyObject>) {
            self.refresh();
        }

        #[unsafe(method(copyConnectCommand:))]
        fn copy_connect_command(&self, _sender: Option<&AnyObject>) {
            copy_to_pasteboard(&self.ivars().model.connect_command);
        }

        #[unsafe(method(copyToken:))]
        fn copy_token(&self, _sender: Option<&AnyObject>) {
            copy_to_pasteboard(&self.ivars().model.token);
        }

        #[unsafe(method(copyFingerprint:))]
        fn copy_fingerprint(&self, _sender: Option<&AnyObject>) {
            copy_to_pasteboard(&self.ivars().model.fingerprint);
        }

        #[unsafe(method(openScreenRecording:))]
        fn open_screen_recording(&self, _sender: Option<&AnyObject>) {
            open_url("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture");
        }

        #[unsafe(method(openAccessibility:))]
        fn open_accessibility(&self, _sender: Option<&AnyObject>) {
            open_url("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility");
        }

        #[unsafe(method(quit:))]
        fn quit(&self, _sender: Option<&AnyObject>) {
            (self.ivars().model.on_quit)();
            NSApplication::sharedApplication(self.mtm()).terminate(None);
        }
    }
);

fn copy_to_pasteboard(text: &str) {
    let pasteboard = NSPasteboard::generalPasteboard();
    pasteboard.clearContents();
    pasteboard.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString });
}

fn open_url(url: &str) {
    if let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) {
        NSWorkspace::sharedWorkspace().openURL(&url);
    }
}

impl MenuController {
    fn refresh(&self) {
        let iv = self.ivars();
        let status = iv.model.status.lock().clone();
        let mtm = self.mtm();

        iv.listening.setTitle(&NSString::from_str(&format!("Listening on {}", status.listening)));
        let (title, client_line, stats_line) = match &status.client {
            Some(c) => (
                "OpenSky ●",
                format!("Connected: {} ({})", c.name, c.addr),
                format!(
                    "{}×{} · {:.0} fps · {:.1} Mbps · {:.1} ms latency · encode {:.1} ms · rtt {:.1} ms",
                    c.width, c.height, c.fps, c.bitrate_kbps as f32 / 1000.0, c.latency_ms, c.encode_ms, c.rtt_ms
                ),
            ),
            None => ("OpenSky", "No client connected".to_owned(), String::new()),
        };
        if let Some(button) = iv.status_item.button(mtm) {
            button.setTitle(&NSString::from_str(title));
        }
        iv.client.setTitle(&NSString::from_str(&client_line));
        iv.stats.setTitle(&NSString::from_str(&stats_line));
        iv.stats.setHidden(stats_line.is_empty());

        let describe = |name: &str, granted: bool| {
            if granted {
                format!("{name}: granted")
            } else {
                format!("{name}: NOT granted — open Settings…")
            }
        };
        iv.screen_recording.setTitle(&NSString::from_str(&describe("Screen Recording", cg::has_screen_capture_access())));
        iv.screen_recording.setHidden(!iv.model.needs_screen_recording);
        iv.accessibility.setTitle(&NSString::from_str(&describe("Accessibility (remote input)", cg::has_accessibility_access())));
    }
}

/// Adds an item. With an action it is clickable and targets `target` (set after
/// the controller exists); without one it is an informational line.
fn item(mtm: MainThreadMarker, menu: &NSMenu, title: &str, action: Option<objc2::runtime::Sel>) -> Retained<NSMenuItem> {
    // SAFETY: the selector, when given, is implemented by MenuController, which
    // becomes the item's target before the menu can be opened.
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(mtm.alloc(), &NSString::from_str(title), action, &NSString::from_str(""))
    };
    item.setEnabled(action.is_some());
    menu.addItem(&item);
    item
}

/// Runs the menu-bar app on the calling (main) thread until the user quits.
pub fn run(model: MenuModel) {
    let Some(mtm) = MainThreadMarker::new() else {
        tracing::error!("the menu bar must be started on the main thread");
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    // A menu-bar accessory: no Dock icon, no main menu.
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let status_item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    let menu = NSMenu::new(mtm);
    // We manage enabled state ourselves (informational lines stay greyed out).
    menu.setAutoenablesItems(false);

    let listening = item(mtm, &menu, "", None);
    let client = item(mtm, &menu, "", None);
    let stats = item(mtm, &menu, "", None);
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    let actions = [
        item(mtm, &menu, "Copy Connect Command", Some(sel!(copyConnectCommand:))),
        item(mtm, &menu, "Copy Pairing Token", Some(sel!(copyToken:))),
        item(mtm, &menu, "Copy Host Fingerprint", Some(sel!(copyFingerprint:))),
    ];
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    let screen_recording = item(mtm, &menu, "", Some(sel!(openScreenRecording:)));
    let accessibility = item(mtm, &menu, "", Some(sel!(openAccessibility:)));
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    let quit = item(mtm, &menu, "Quit OpenSky", Some(sel!(quit:)));

    let controller: Retained<MenuController> = {
        let this = mtm.alloc::<MenuController>().set_ivars(Ivars {
            model,
            status_item: status_item.clone(),
            listening,
            client,
            stats,
            screen_recording: screen_recording.clone(),
            accessibility: accessibility.clone(),
        });
        // SAFETY: plain NSObject init on a freshly allocated instance.
        unsafe { msg_send![super(this), init] }
    };
    for clickable in actions.iter().chain([&screen_recording, &accessibility, &quit]) {
        // SAFETY: the controller outlives the menu (both live until the app exits).
        unsafe { clickable.setTarget(Some(&controller)) };
    }
    status_item.setMenu(Some(&menu));
    controller.refresh();

    // Refresh once a second; cheap, and only does anything visible while the menu is open.
    // SAFETY: the controller implements tick: and outlives the timer.
    let _timer = unsafe {
        NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(1.0, &controller, sel!(tick:), None, true)
    };

    app.run();
}
