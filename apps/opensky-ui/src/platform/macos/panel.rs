//! Non-activating macOS `NSPanel` surfaces configured with
//! `NSWindowStyleMaskNonactivatingPanel`, `NSWindowSharingNone`
//! (`CaptureExclusionMode::NativeVerified`), and `NSImageView` backing layers.

use std::ffi::c_void;
use std::ptr::null_mut;

use tiny_skia::Pixmap;

use super::appkit::{
    class, class_addMethod, make_rgba_bitmap, msg, objc_allocateClassPair, objc_disposeClassPair,
    objc_registerClassPair, sel_registerName, CGRect, CGSize, Id, MacDisplay, ObjcBool, NO, YES,
};

/// `NSWindowStyleMaskNonactivatingPanel` (`1 << 7`).
const STYLE_NONACTIVATING_PANEL: usize = 1 << 7;
/// `NSBackingStoreBuffered` (`2`).
const BACKING_BUFFERED: usize = 2;
/// `NSWindowSharingNone` (`0`) — excludes panel from ScreenCaptureKit / CGWindowList.
const SHARING_NONE: usize = 0;
/// `NSStatusWindowLevel` (`25`) — floats cleanly above normal windows.
const STATUS_WINDOW_LEVEL: isize = 25;
/// `NSWindowCollectionBehaviorCanJoinAllSpaces | FullScreenAuxiliary`.
const COLLECTION_ALL_SPACES_AUX: usize = 1 | (1 << 8);

extern "C" fn can_become_key(_this: Id, _cmd: Id) -> ObjcBool {
    YES
}

fn command_panel_class() -> Id {
    let name = c"OpenSkyCommandPanel";
    let existing = class(name);
    if !existing.is_null() {
        return existing;
    }
    let encoding = if cfg!(target_arch = "aarch64") {
        c"B@:"
    } else {
        c"c@:"
    };
    unsafe {
        let cls = objc_allocateClassPair(class(c"NSPanel"), name.as_ptr(), 0);
        if cls.is_null() {
            return class(c"NSPanel");
        }
        if class_addMethod(
            cls,
            sel_registerName(c"canBecomeKeyWindow".as_ptr()),
            can_become_key as *const c_void,
            encoding.as_ptr(),
        ) == NO
        {
            objc_disposeClassPair(cls);
            return class(c"NSPanel");
        }
        objc_registerClassPair(cls);
        cls
    }
}

/// Owned AppKit `NSPanel` with capture exclusion (`NSWindowSharingNone`).
pub struct MacPanel {
    pub window: Id,
    image_view: Id,
    pub can_be_key: bool,
    pub visible: bool,
}

impl MacPanel {
    pub fn new(click_through: bool, can_be_key: bool) -> Result<Self, String> {
        let cls = if can_be_key {
            command_panel_class()
        } else {
            class(c"NSPanel")
        };
        unsafe {
            let panel = msg!(cls, c"alloc", Id);
            let panel = msg!(
                panel,
                c"initWithContentRect:styleMask:backing:defer:",
                Id,
                CGRect => CGRect::new(0.0, 0.0, 1.0, 1.0),
                usize => STYLE_NONACTIVATING_PANEL,
                usize => BACKING_BUFFERED,
                ObjcBool => NO
            );
            if panel.is_null() {
                return Err("failed creating macOS NSPanel".into());
            }
            msg!(panel, c"setReleasedWhenClosed:", (), ObjcBool => NO);
            msg!(panel, c"setOpaque:", (), ObjcBool => NO);
            msg!(panel, c"setBackgroundColor:", (), Id => msg!(class(c"NSColor"), c"clearColor", Id));
            msg!(panel, c"setHasShadow:", (), ObjcBool => NO);
            msg!(panel, c"setHidesOnDeactivate:", (), ObjcBool => NO);
            msg!(panel, c"setLevel:", (), isize => STATUS_WINDOW_LEVEL);
            msg!(panel, c"setCollectionBehavior:", (), usize => COLLECTION_ALL_SPACES_AUX);
            msg!(panel, c"setBecomesKeyOnlyIfNeeded:", (), ObjcBool => YES);
            msg!(panel, c"setSharingType:", (), usize => SHARING_NONE);
            msg!(panel, c"setIgnoresMouseEvents:", (), ObjcBool => if click_through { YES } else { NO });

            let image_view = msg!(msg!(class(c"NSImageView"), c"alloc", Id), c"initWithFrame:", Id, CGRect => CGRect::new(0.0, 0.0, 1.0, 1.0));
            if !can_be_key && !image_view.is_null() {
                msg!(panel, c"setContentView:", (), Id => image_view);
            }

            Ok(Self {
                window: panel,
                image_view,
                can_be_key,
                visible: false,
            })
        }
    }

    /// Returns the window's `CGWindowID` (`[panel windowNumber]`) for host
    /// capture-exclusion tracking.
    pub fn cg_window_id(&self) -> u64 {
        unsafe {
            let num = msg!(self.window, c"windowNumber", isize);
            u64::try_from(num).unwrap_or(0)
        }
    }

    /// Returns `true` if `NSWindowSharingNone` is verified active on this panel.
    pub fn is_capture_excluded(&self) -> bool {
        unsafe { msg!(self.window, c"sharingType", usize) == SHARING_NONE }
    }

    pub fn present(&mut self, pixmap: &Pixmap, frame: CGRect) {
        let w = pixmap.width().max(1);
        let h = pixmap.height().max(1);
        unsafe {
            let rep = make_rgba_bitmap(w, h, pixmap.data());
            if rep.is_null() {
                return;
            }
            let pt_size = CGSize {
                width: frame.size.width,
                height: frame.size.height,
            };
            msg!(rep, c"setSize:", (), CGSize => pt_size);
            let image = msg!(
                msg!(class(c"NSImage"), c"alloc", Id),
                c"initWithSize:",
                Id,
                CGSize => pt_size
            );
            if image.is_null() {
                return;
            }
            msg!(image, c"autorelease", Id);
            msg!(image, c"addRepresentation:", (), Id => rep);

            msg!(self.window, c"setFrame:display:", (), CGRect => frame, ObjcBool => NO);
            if !self.image_view.is_null() {
                let local = CGRect::new(0.0, 0.0, frame.size.width, frame.size.height);
                msg!(self.image_view, c"setFrame:", (), CGRect => local);
                msg!(self.image_view, c"setImage:", (), Id => image);
                if self.can_be_key {
                    // Keep OpenSkyInputView as contentView and attach image_view once
                    // so firstResponder / active IME composition survives repaints.
                    let content = msg!(self.window, c"contentView", Id);
                    if !content.is_null() && msg!(self.image_view, c"superview", Id) != content {
                        msg!(content, c"addSubview:", (), Id => self.image_view);
                    }
                }
            }
            if !self.visible {
                msg!(self.window, c"orderFrontRegardless", ());
                self.visible = true;
            }
            msg!(self.window, c"displayIfNeeded", ());
        }
    }

    pub fn hide(&mut self) {
        if self.visible {
            unsafe {
                msg!(self.window, c"orderOut:", (), Id => null_mut());
            }
            self.visible = false;
        }
    }

    pub fn flush(&self) {
        unsafe {
            msg!(self.window, c"displayIfNeeded", ());
        }
    }
}

impl Drop for MacPanel {
    fn drop(&mut self) {
        unsafe {
            if !self.window.is_null() {
                msg!(self.window, c"orderOut:", (), Id => null_mut());
                msg!(self.window, c"close", ());
                msg!(self.window, c"release", ());
                self.window = null_mut();
            }
            if !self.image_view.is_null() {
                msg!(self.image_view, c"release", ());
                self.image_view = null_mut();
            }
        }
    }
}

fn safe_bounds(display: &MacDisplay) -> (f64, f64, f64, f64) {
    let safe_left =
        (display.frame.origin.x + display.safe_insets.left).max(display.visible_frame.origin.x);
    let safe_right = (display.frame.origin.x + display.frame.size.width
        - display.safe_insets.right)
        .min(display.visible_frame.origin.x + display.visible_frame.size.width);
    let safe_bottom =
        (display.frame.origin.y + display.safe_insets.bottom).max(display.visible_frame.origin.y);
    let safe_top = (display.frame.origin.y + display.frame.size.height - display.safe_insets.top)
        .min(display.visible_frame.origin.y + display.visible_frame.size.height);
    (safe_left, safe_right, safe_bottom, safe_top)
}

/// Computes a notch-safe top-center AppKit frame (bottom-left screen origin)
/// honoring `NSScreen.safeAreaInsets` and `visibleFrame`.
pub fn top_center_safe_frame(
    display: &MacDisplay,
    width_pt: f64,
    height_pt: f64,
    top_margin: f64,
) -> CGRect {
    let (safe_left, safe_right, safe_bottom, safe_top) = safe_bounds(display);
    let safe_width = (safe_right - safe_left).max(0.0);
    let max_x = (safe_right - width_pt).max(safe_left);
    let x = (safe_left + (safe_width - width_pt) * 0.5).clamp(safe_left, max_x);
    let y = (safe_top - top_margin - height_pt).max(safe_bottom);
    CGRect::new(x, y, width_pt, height_pt)
}

/// Computes a centered AppKit frame for the Native Local Approval Card.
pub fn centered_safe_frame(display: &MacDisplay, width_pt: f64, height_pt: f64) -> CGRect {
    let (safe_left, safe_right, safe_bottom, safe_top) = safe_bounds(display);
    let safe_width = (safe_right - safe_left).max(0.0);
    let safe_height = (safe_top - safe_bottom).max(0.0);
    let max_x = (safe_right - width_pt).max(safe_left);
    let max_y = (safe_top - height_pt).max(safe_bottom);
    let x = (safe_left + (safe_width - width_pt) * 0.5).clamp(safe_left, max_x);
    let y = (safe_bottom + (safe_height - height_pt) * 0.5).clamp(safe_bottom, max_y);
    CGRect::new(x, y, width_pt, height_pt)
}
