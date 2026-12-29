//! macOS native system tray backed by `NSStatusBar` + `NSMenu` dispatched onto
//! the AppKit main thread with fixed action tags preventing stale toggle inversion.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::{c_char, c_void, CString};
use std::ptr::null_mut;
use std::sync::{Arc, Mutex};

use agistack_desktop_surface_protocol::LifecycleSnapshot;
use tokio::sync::Notify;

use crate::i18n::UiStrings;
use crate::platform::macos::appkit::{
    class, class_addMethod, dispatch_main, has_gui_session, make_rgba_bitmap, msg,
    objc_allocateClassPair, objc_disposeClassPair, objc_registerClassPair, register_teardown_hook,
    sel_registerName, CGSize, Id, NO,
};
use crate::tray::{build_tray_menu, menu_ids, TrayBackend, TrayMenuItem};

const NS_VARIABLE_STATUS_ITEM_LENGTH: f64 = -1.0;

fn fixed_macos_tag(menu_id: &str) -> Option<isize> {
    match menu_id {
        menu_ids::SHOW_HIDE_PILL => Some(10),
        menu_ids::VOICE_START => Some(20),
        menu_ids::VOICE_STOP => Some(21),
        menu_ids::EMERGENCY_STOP => Some(30),
        menu_ids::TOGGLE_ENABLE => Some(40),
        menu_ids::TOGGLE_DISABLE => Some(41),
        menu_ids::OPEN_MAIN => Some(50),
        menu_ids::OPEN_WORKBENCH => Some(51),
        menu_ids::OPEN_SETTINGS => Some(52),
        menu_ids::QUIT_STANDBY => Some(60),
        menu_ids::QUIT_APP => Some(61),
        _ => None,
    }
}

fn menu_id_from_tag(tag: isize) -> Option<&'static str> {
    match tag {
        10 => Some(menu_ids::SHOW_HIDE_PILL),
        20 => Some(menu_ids::VOICE_START),
        21 => Some(menu_ids::VOICE_STOP),
        30 => Some(menu_ids::EMERGENCY_STOP),
        40 => Some(menu_ids::TOGGLE_ENABLE),
        41 => Some(menu_ids::TOGGLE_DISABLE),
        50 => Some(menu_ids::OPEN_MAIN),
        51 => Some(menu_ids::OPEN_WORKBENCH),
        52 => Some(menu_ids::OPEN_SETTINGS),
        60 => Some(menu_ids::QUIT_STANDBY),
        61 => Some(menu_ids::QUIT_APP),
        _ => None,
    }
}

struct SharedMacTray {
    actions: Mutex<VecDeque<String>>,
    waker: Mutex<Option<Arc<Notify>>>,
}

impl SharedMacTray {
    fn push(&self, menu_id: &str) {
        self.actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(menu_id.to_owned());
        if let Some(w) = self
            .waker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            w.notify_one();
        }
    }
}

struct MainThreadStatusItem {
    status: Id,
    target: Id,
    shared: Arc<SharedMacTray>,
}

impl Drop for MainThreadStatusItem {
    fn drop(&mut self) {
        unsafe {
            if !self.status.is_null() {
                let bar = msg!(class(c"NSStatusBar"), c"systemStatusBar", Id);
                msg!(bar, c"removeStatusItem:", (), Id => self.status);
                msg!(self.status, c"release", ());
                self.status = null_mut();
            }
            if !self.target.is_null() {
                msg!(self.target, c"release", ());
                self.target = null_mut();
            }
        }
    }
}

thread_local! {
    static STATUS_ITEM: RefCell<Option<MainThreadStatusItem>> = const { RefCell::new(None) };
}

extern "C" fn on_tray_action(_target: Id, _cmd: Id, sender: Id) {
    let tag = unsafe { msg!(sender, c"tag", isize) };
    if let Some(menu_id) = menu_id_from_tag(tag) {
        STATUS_ITEM.with(|slot| {
            if let Some(item) = slot.borrow().as_ref() {
                item.shared.push(menu_id);
            }
        });
    }
}

fn tray_target_class() -> Id {
    let name = c"OpenSkyTrayTarget";
    let existing = class(name);
    if !existing.is_null() {
        return existing;
    }
    unsafe {
        let cls = objc_allocateClassPair(class(c"NSObject"), name.as_ptr(), 0);
        if cls.is_null() {
            return null_mut();
        }
        if class_addMethod(
            cls,
            sel_registerName(c"performOpenSkyAction:".as_ptr()),
            on_tray_action as *const c_void,
            c"v@:@".as_ptr(),
        ) == NO
        {
            objc_disposeClassPair(cls);
            return null_mut();
        }
        objc_registerClassPair(cls);
        cls
    }
}

/// Native macOS `NSStatusBar` [`TrayBackend`].
pub struct MacosTrayBackend {
    shared: Arc<SharedMacTray>,
}

impl MacosTrayBackend {
    pub fn start() -> Self {
        let shared = Arc::new(SharedMacTray {
            actions: Mutex::new(VecDeque::new()),
            waker: Mutex::new(None),
        });
        if has_gui_session() {
            let s = Arc::clone(&shared);
            let _ = dispatch_main(move || unsafe {
                let bar = msg!(class(c"NSStatusBar"), c"systemStatusBar", Id);
                let status = msg!(
                    bar,
                    c"statusItemWithLength:",
                    Id,
                    f64 => NS_VARIABLE_STATUS_ITEM_LENGTH
                );
                let target_cls = tray_target_class();
                let target = if target_cls.is_null() {
                    null_mut()
                } else {
                    msg!(target_cls, c"new", Id)
                };
                if status.is_null() || target.is_null() {
                    return;
                }
                let retained = msg!(status, c"retain", Id);
                STATUS_ITEM.with(|slot| {
                    *slot.borrow_mut() = Some(MainThreadStatusItem {
                        status: retained,
                        target,
                        shared: s,
                    });
                });
                register_teardown_hook(|| {
                    STATUS_ITEM.with(|slot| {
                        slot.borrow_mut().take();
                    });
                });
            });
        }
        Self { shared }
    }
}

impl Drop for MacosTrayBackend {
    fn drop(&mut self) {
        let _ = dispatch_main(|| {
            STATUS_ITEM.with(|slot| {
                slot.borrow_mut().take();
            });
        });
    }
}

impl TrayBackend for MacosTrayBackend {
    fn set_event_waker(&mut self, waker: Arc<Notify>) {
        *self.shared.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(waker);
    }

    fn sync_menu(&mut self, snapshot: &LifecycleSnapshot, strings: &UiStrings) {
        let items: Vec<TrayMenuItem> = build_tray_menu(snapshot, strings);
        let tooltip = strings.tray_header(snapshot.mode, snapshot.enabled);
        let _ = dispatch_main(move || {
            STATUS_ITEM.with(|slot| {
                let guard = slot.borrow();
                let Some(holder) = guard.as_ref() else {
                    return;
                };
                unsafe {
                    let menu = msg!(class(c"NSMenu"), c"new", Id);
                    if menu.is_null() {
                        return;
                    }
                    msg!(menu, c"autorelease", Id);
                    msg!(menu, c"setAutoenablesItems:", (), crate::platform::macos::appkit::ObjcBool => NO);
                    let empty = msg!(class(c"NSString"), c"string", Id);
                    let sel = sel_registerName(c"performOpenSkyAction:".as_ptr());

                    for item in &items {
                        if item.is_separator {
                            let sep = msg!(class(c"NSMenuItem"), c"separatorItem", Id);
                            if !sep.is_null() {
                                msg!(menu, c"addItem:", (), Id => sep);
                            }
                            continue;
                        }
                        let Ok(c_label) = CString::new(item.label.as_str()) else {
                            continue;
                        };
                        let ns_label = msg!(
                            class(c"NSString"),
                            c"stringWithUTF8String:",
                            Id,
                            *const c_char => c_label.as_ptr()
                        );
                        if ns_label.is_null() {
                            continue;
                        }
                        let entry = msg!(
                            menu,
                            c"addItemWithTitle:action:keyEquivalent:",
                            Id,
                            Id => ns_label,
                            Id => if item.id.is_some() { sel } else { null_mut() },
                            Id => empty
                        );
                        if entry.is_null() {
                            continue;
                        }
                        let enabled_flag = if item.enabled && item.id.is_some() {
                            crate::platform::macos::appkit::YES
                        } else {
                            NO
                        };
                        msg!(entry, c"setEnabled:", (), crate::platform::macos::appkit::ObjcBool => enabled_flag);
                        if let Some(menu_id) = item.id {
                            if let Some(tag) = fixed_macos_tag(menu_id) {
                                msg!(entry, c"setTarget:", (), Id => holder.target);
                                msg!(entry, c"setTag:", (), isize => tag);
                            }
                        }
                    }

                    msg!(holder.status, c"setMenu:", (), Id => menu);
                    if let Ok(c_tip) = CString::new(tooltip) {
                        let btn = msg!(holder.status, c"button", Id);
                        if !btn.is_null() {
                            let ns_tip = msg!(
                                class(c"NSString"),
                                c"stringWithUTF8String:",
                                Id,
                                *const c_char => c_tip.as_ptr()
                            );
                            msg!(btn, c"setToolTip:", (), Id => ns_tip);
                        }
                    }
                }
            });
        });
    }

    fn set_icon_rgba(&mut self, width: u32, height: u32, rgba: &[u8]) {
        // Premultiply straight RGBA for AppKit NSBitmapImageRep.
        let mut premul = Vec::with_capacity(rgba.len());
        for &[r, g, b, alpha] in rgba.as_chunks::<4>().0 {
            let a = u16::from(alpha);
            let pm = |v: u8| ((u16::from(v) * a + 127) / 255) as u8;
            premul.extend_from_slice(&[pm(r), pm(g), pm(b), alpha]);
        }
        let _ = dispatch_main(move || {
            STATUS_ITEM.with(|slot| {
                let guard = slot.borrow();
                let Some(holder) = guard.as_ref() else {
                    return;
                };
                unsafe {
                    let rep = make_rgba_bitmap(width, height, &premul);
                    if rep.is_null() {
                        return;
                    }
                    let size = CGSize {
                        width: 18.0,
                        height: 18.0,
                    };
                    msg!(rep, c"setSize:", (), CGSize => size);
                    let image = msg!(
                        msg!(class(c"NSImage"), c"alloc", Id),
                        c"initWithSize:",
                        Id,
                        CGSize => size
                    );
                    if image.is_null() {
                        return;
                    }
                    msg!(image, c"autorelease", Id);
                    msg!(image, c"addRepresentation:", (), Id => rep);
                    let btn = msg!(holder.status, c"button", Id);
                    if !btn.is_null() {
                        msg!(btn, c"setImage:", (), Id => image);
                    }
                }
            });
        });
    }

    fn poll_action(&mut self) -> Option<String> {
        self.shared
            .actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }
}
