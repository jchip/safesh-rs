//! macOS visual alerts: Dock icon and badge, menu bar indicator, and floating toast panel.
//!
//! All `AppKit` objects live on the main thread in `STATE`, created after winit starts
//! `NSApplication`. Non-macOS builds compile no-op stubs instead of this module.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AllocAnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSButton, NSColor, NSFont, NSImage, NSImageScaling,
    NSImageView, NSLineBreakMode, NSPanel, NSScreen, NSStatusBar, NSStatusItem,
    NSStatusWindowLevel, NSTextField, NSVariableStatusItemLength, NSView,
    NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView,
    NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSData, NSObject, NSString};

const TOAST_W: f64 = 360.0;
const TOAST_H: f64 = 84.0;
const TOAST_MARGIN: f64 = 16.0;

static ACTIVATED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static STATE: RefCell<Option<MacState>> = const { RefCell::new(None) };
}

struct Toast {
    panel: Retained<NSPanel>,
    title: Retained<NSTextField>,
    body: Retained<NSTextField>,
    sub: Retained<NSTextField>,
}

struct MacState {
    status_item: Retained<NSStatusItem>,
    toast: Toast,
    /// Retained so `AppKit`'s weak target pointer stays valid for the lifetime of the app.
    _target: Retained<ActionTarget>,
    last_waiting: Option<usize>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "SafeshDashActionTarget"]
    struct ActionTarget;

    impl ActionTarget {
        #[unsafe(method(activate:))]
        fn activate(&self, _sender: Option<&AnyObject>) {
            activate_from_ui();
        }
    }
);

impl ActionTarget {
    #[allow(unsafe_code, reason = "Objective-C super init has no safe wrapper")]
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(());
        // SAFETY: NSObject's init is valid on a freshly allocated subclass instance.
        unsafe { msg_send![super(this), init] }
    }
}

/// Initializes the Dock icon, menu bar indicator, and floating toast panel.
/// Must be called on the main thread after winit has initialized `NSApplication`.
pub fn init() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    STATE.with(|slot| {
        if slot.borrow().is_some() {
            return;
        }
        let icon = app_icon();
        if let Some(img) = &icon {
            set_dock_icon(mtm, img);
        }
        let target = ActionTarget::new(mtm);
        let status_item = build_status_item(mtm, &target);
        let toast = build_toast(mtm, icon.as_deref(), &target);
        *slot.borrow_mut() = Some(MacState {
            status_item,
            toast,
            _target: target,
            last_waiting: None,
        });
    });
    set_waiting(0);
}

/// Updates the Dock badge and menu bar indicator for the current waiting count.
pub fn set_waiting(count: usize) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    STATE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return;
        };
        if state.last_waiting == Some(count) {
            return;
        }
        state.last_waiting = Some(count);

        let app = NSApplication::sharedApplication(mtm);
        let dock_label = (count > 0).then(|| NSString::from_str(&count.to_string()));
        app.dockTile().setBadgeLabel(dock_label.as_deref());

        if let Some(button) = state.status_item.button(mtm) {
            update_status_button(&button, count);
        }
    });
}

/// Shows the floating toast in the top-right corner of the active screen.
pub fn show_toast(title: &str, body: &str, sub: &str) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    STATE.with(|slot| {
        let guard = slot.borrow();
        let Some(state) = guard.as_ref() else {
            return;
        };
        state.toast.title.setStringValue(&NSString::from_str(title));
        state.toast.body.setStringValue(&NSString::from_str(body));
        state.toast.sub.setStringValue(&NSString::from_str(sub));

        if let Some(frame) = top_right_frame(mtm) {
            state.toast.panel.setFrame_display(frame, true);
        }
        state.toast.panel.orderFrontRegardless();
    });
}

/// Hides the floating toast if it is on screen.
pub fn hide_toast() {
    if MainThreadMarker::new().is_none() {
        return;
    }
    STATE.with(|slot| {
        if let Some(state) = slot.borrow().as_ref() {
            state.toast.panel.orderOut(None);
        }
    });
}

/// Returns whether the user clicked the menu bar item or toast since the last check.
pub fn take_activated() -> bool {
    ACTIVATED.swap(false, Ordering::Relaxed)
}

fn activate_from_ui() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let toast_ptr: Option<*const NSWindow> = STATE.with(|slot| {
        let guard = slot.borrow();
        let state = guard.as_ref()?;
        state.toast.panel.orderOut(None);
        let w: &NSWindow = &state.toast.panel;
        Some(std::ptr::from_ref(w))
    });
    let app = NSApplication::sharedApplication(mtm);
    #[allow(
        deprecated,
        reason = "activateIgnoringOtherApps focuses reliably across Spaces when triggered from a nonactivating panel"
    )]
    app.activateIgnoringOtherApps(true);
    let windows = app.windows();
    for i in 0..windows.count() {
        let win = windows.objectAtIndex(i);
        if toast_ptr.is_some_and(|p| std::ptr::eq(std::ptr::from_ref(&*win), p)) {
            continue;
        }
        if win.canBecomeMainWindow() {
            win.deminiaturize(None);
            win.makeKeyAndOrderFront(None);
        }
    }
    ACTIVATED.store(true, Ordering::Relaxed);
}

fn app_icon() -> Option<Retained<NSImage>> {
    let data = NSData::with_bytes(include_bytes!("../assets/icon.png"));
    NSImage::initWithData(NSImage::alloc(), &data)
}

#[allow(unsafe_code, reason = "setApplicationIconImage has no safe binding")]
fn set_dock_icon(mtm: MainThreadMarker, image: &NSImage) {
    // SAFETY: on the main thread, with a valid image.
    unsafe { NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(image)) };
}

#[allow(
    unsafe_code,
    reason = "NSControl setTarget/setAction have no safe bindings"
)]
fn wire_activate(button: &NSButton, target: &ActionTarget) {
    // SAFETY: `target` is retained in `MacState` for the lifetime of the app and implements
    // `activate:` with a single `Option<&AnyObject>` sender parameter.
    unsafe {
        button.setTarget(Some(target));
        button.setAction(Some(sel!(activate:)));
    }
}

fn build_status_item(mtm: MainThreadMarker, target: &ActionTarget) -> Retained<NSStatusItem> {
    let bar = NSStatusBar::systemStatusBar();
    let item = bar.statusItemWithLength(NSVariableStatusItemLength);
    if let Some(button) = item.button(mtm) {
        wire_activate(&button, target);
    }
    item
}

fn update_status_button(button: &NSButton, count: usize) {
    let symbol_name = if count > 0 {
        "exclamationmark.shield.fill"
    } else {
        "checkmark.shield"
    };
    let desc = NSString::from_str("Safesh approval status");
    let symbol = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(symbol_name),
        Some(&desc),
    );
    if let Some(img) = symbol {
        img.setTemplate(true);
        button.setImage(Some(&img));
        if count > 0 {
            button.setTitle(&NSString::from_str(&format!(" {count}")));
            button.setContentTintColor(Some(&NSColor::systemOrangeColor()));
        } else {
            button.setTitle(&NSString::from_str(""));
            button.setContentTintColor(None);
        }
    } else {
        button.setImage(None);
        let label = if count > 0 {
            format!("safesh {count}")
        } else {
            "safesh".into()
        };
        button.setTitle(&NSString::from_str(&label));
        let tint = (count > 0).then(NSColor::systemOrangeColor);
        button.setContentTintColor(tint.as_deref());
    }
}

fn build_toast(mtm: MainThreadMarker, icon: Option<&NSImage>, target: &ActionTarget) -> Toast {
    let frame = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(TOAST_W, TOAST_H));
    let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        mtm.alloc::<NSPanel>(),
        frame,
        style,
        NSBackingStoreType::Buffered,
        false,
    );
    panel.setLevel(NSStatusWindowLevel);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::Transient,
    );
    panel.setHidesOnDeactivate(false);
    panel.setCanHide(false);
    panel.setHasShadow(true);
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));

    let backdrop = NSVisualEffectView::initWithFrame(mtm.alloc::<NSVisualEffectView>(), frame);
    backdrop.setMaterial(NSVisualEffectMaterial::HUDWindow);
    backdrop.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
    backdrop.setState(NSVisualEffectState::Active);
    backdrop.setWantsLayer(true);
    if let Some(layer) = backdrop.layer() {
        layer.setCornerRadius(12.0);
        layer.setMasksToBounds(true);
        layer.setBorderWidth(1.0);
        let border = NSColor::systemOrangeColor()
            .colorWithAlphaComponent(0.6)
            .CGColor();
        layer.setBorderColor(Some(&border));
    }

    // Left accent bar.
    let strip = NSView::initWithFrame(
        mtm.alloc::<NSView>(),
        CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(4.0, TOAST_H)),
    );
    strip.setWantsLayer(true);
    if let Some(layer) = strip.layer() {
        layer.setBackgroundColor(Some(&NSColor::systemOrangeColor().CGColor()));
    }
    backdrop.addSubview(&strip);

    // App icon on the left.
    if let Some(img) = icon {
        let img_view = NSImageView::imageViewWithImage(img, mtm);
        img_view.setTranslatesAutoresizingMaskIntoConstraints(true);
        img_view.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        img_view.setFrame(CGRect::new(
            CGPoint::new(16.0, (TOAST_H - 36.0) / 2.0),
            CGSize::new(36.0, 36.0),
        ));
        backdrop.addSubview(&img_view);
    }

    let text_x = 64.0;
    let text_w = TOAST_W - text_x - 14.0;
    let title = make_label(
        mtm,
        CGRect::new(CGPoint::new(text_x, 54.0), CGSize::new(text_w, 18.0)),
        &NSFont::boldSystemFontOfSize(13.0),
        &NSColor::labelColor(),
    );
    let body = make_label(
        mtm,
        CGRect::new(CGPoint::new(text_x, 34.0), CGSize::new(text_w, 18.0)),
        &NSFont::systemFontOfSize(12.0),
        &NSColor::labelColor(),
    );
    let sub = make_label(
        mtm,
        CGRect::new(CGPoint::new(text_x, 14.0), CGSize::new(text_w, 16.0)),
        &NSFont::systemFontOfSize(11.0),
        &NSColor::secondaryLabelColor(),
    );
    backdrop.addSubview(&title);
    backdrop.addSubview(&body);
    backdrop.addSubview(&sub);

    // Full-surface transparent button so clicking anywhere focuses safesh-dash.
    let click = NSButton::initWithFrame(mtm.alloc::<NSButton>(), frame);
    click.setTitle(&NSString::from_str(""));
    click.setBordered(false);
    click.setTransparent(true);
    wire_activate(&click, target);
    backdrop.addSubview(&click);

    panel.setContentView(Some(&backdrop));
    Toast {
        panel,
        title,
        body,
        sub,
    }
}

fn make_label(
    mtm: MainThreadMarker,
    frame: CGRect,
    font: &NSFont,
    color: &NSColor,
) -> Retained<NSTextField> {
    let field = NSTextField::labelWithString(&NSString::from_str(""), mtm);
    field.setTranslatesAutoresizingMaskIntoConstraints(true);
    field.setFrame(frame);
    field.setFont(Some(font));
    field.setTextColor(Some(color));
    field.setMaximumNumberOfLines(1);
    field.setUsesSingleLineMode(true);
    field.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    field
}

fn top_right_frame(mtm: MainThreadMarker) -> Option<CGRect> {
    let screen = NSScreen::mainScreen(mtm).or_else(|| NSScreen::screens(mtm).firstObject())?;
    let visible = screen.visibleFrame();
    let x = visible.origin.x + visible.size.width - TOAST_W - TOAST_MARGIN;
    let y = visible.origin.y + visible.size.height - TOAST_H - TOAST_MARGIN;
    Some(CGRect::new(
        CGPoint::new(x, y),
        CGSize::new(TOAST_W, TOAST_H),
    ))
}
