//! Windows native system tray backed by `Shell_NotifyIconW` on a hidden
//! top-level `WS_EX_TOOLWINDOW` window with `TaskbarCreated` Explorer-restart
//! recovery and `CreatePopupMenu` / `TrackPopupMenu`.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ptr::{null, null_mut};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};

use agistack_desktop_surface_protocol::{HudMode, LifecycleSnapshot};
use tokio::sync::Notify;
use windows_sys::core::w;
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIN_SELECT,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, EndMenu, GetCursorPos, GetMessageW, PostMessageW,
    PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenu,
    TranslateMessage, HICON, ICONINFO, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, TPM_NONOTIFY,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DISPLAYCHANGE,
    WM_DPICHANGED, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_SETTINGCHANGE, WNDCLASSW,
    WS_EX_TOOLWINDOW, WS_POPUP,
};

use crate::i18n::UiStrings;
use crate::tray::{build_tray_menu, menu_ids, render_tray_icon_rgba, TrayBackend, TrayMenuItem};

const TRAY_CALLBACK: u32 = WM_APP + 2;
const TRAY_PING: u32 = WM_APP + 3;

struct SharedTrayState {
    menu: Mutex<Vec<TrayMenuItem>>,
    tooltip: Mutex<String>,
    icon_rgba: Mutex<(u32, u32, Vec<u8>)>,
    actions: Mutex<VecDeque<String>>,
    waker: Mutex<Option<Arc<Notify>>>,
}

impl SharedTrayState {
    fn push_action(&self, menu_id: &str) {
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

struct ThreadTray {
    restart_msg: u32,
    data: NOTIFYICONDATAW,
    hicon: HICON,
    shared: Arc<SharedTrayState>,
}

impl ThreadTray {
    fn rebuild_icon(&mut self) {
        let (w, h, rgba) = self
            .shared
            .icon_rgba
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let next = create_hicon_from_rgba(w, h, &rgba);
        if !next.is_null() {
            if !self.hicon.is_null() {
                unsafe {
                    DestroyIcon(self.hicon);
                }
            }
            self.hicon = next;
        }
    }

    fn publish(&mut self, command: u32) -> bool {
        self.rebuild_icon();
        let mut data = self.data;
        data.hIcon = self.hicon;
        let tip_str = self
            .shared
            .tooltip
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut utf16 = Vec::with_capacity(data.szTip.len());
        for ch in tip_str.chars() {
            if utf16.len() + ch.len_utf16() >= data.szTip.len() {
                break;
            }
            let mut enc = [0_u16; 2];
            utf16.extend_from_slice(ch.encode_utf16(&mut enc));
        }
        data.szTip.fill(0);
        data.szTip[..utf16.len()].copy_from_slice(&utf16);
        unsafe { !data.hIcon.is_null() && Shell_NotifyIconW(command, &data) != 0 }
    }

    fn register(&mut self) {
        let _ = self.publish(NIM_ADD);
    }

    fn refresh(&mut self) {
        if !self.publish(NIM_MODIFY) {
            self.register();
        }
    }
}

thread_local! {
    static TRAY_SLOT: RefCell<Option<ThreadTray>> = const { RefCell::new(None) };
}

fn dispatch_tray_callback(hwnd: HWND, shared: &SharedTrayState, event: u32) {
    match event {
        WM_LBUTTONUP | NIN_SELECT => shared.push_action(menu_ids::SHOW_HIDE_PILL),
        WM_RBUTTONUP | WM_CONTEXTMENU => {
            let items = shared
                .menu
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(menu_id) = show_popup_menu(hwnd, &items) {
                shared.push_action(menu_id);
            }
        }
        _ => {}
    }
}

unsafe extern "system" fn tray_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_CLOSE {
        EndMenu();
        PostQuitMessage(0);
        return 0;
    }

    if msg == TRAY_CALLBACK {
        // Clone Arc<SharedTrayState> and drop the RefCell borrow BEFORE
        // TrackPopupMenu enters its nested modal message loop.
        let callback_target = TRAY_SLOT.with(|slot| {
            slot.try_borrow()
                .ok()
                .and_then(|guard| guard.as_ref().map(|t| (t.data.hWnd, Arc::clone(&t.shared))))
        });
        if let Some((tray_hwnd, shared)) = callback_target {
            dispatch_tray_callback(tray_hwnd, &shared, u32::from(lp as u16));
            return 0;
        }
        return DefWindowProcW(hwnd, msg, wp, lp);
    }

    let handled = TRAY_SLOT.with(|slot| {
        let Ok(mut guard) = slot.try_borrow_mut() else {
            return false;
        };
        let Some(tray) = guard.as_mut() else {
            return false;
        };
        if msg == tray.restart_msg {
            tray.register();
            return true;
        }
        if matches!(
            msg,
            TRAY_PING | WM_DPICHANGED | WM_SETTINGCHANGE | WM_DISPLAYCHANGE
        ) {
            tray.refresh();
            return true;
        }
        false
    });
    if handled {
        0
    } else {
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

fn show_popup_menu(hwnd: HWND, items: &[TrayMenuItem]) -> Option<&'static str> {
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt) == 0 {
            return None;
        }
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return None;
        }
        let mut id_table: Vec<&'static str> = Vec::new();
        for item in items {
            if item.is_separator {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, null());
            } else {
                let wide: Vec<u16> = item.label.encode_utf16().chain([0]).collect();
                if let Some(menu_id) = item.id {
                    id_table.push(menu_id);
                    let cmd_id = id_table.len();
                    let flags = if item.enabled {
                        MF_STRING
                    } else {
                        MF_STRING | MF_GRAYED
                    };
                    let _ = AppendMenuW(menu, flags, cmd_id, wide.as_ptr());
                } else {
                    let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, wide.as_ptr());
                }
            }
        }
        SetForegroundWindow(hwnd);
        let choice = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            hwnd,
            null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        if choice > 0 {
            id_table.get((choice - 1) as usize).copied()
        } else {
            None
        }
    }
}

fn create_hicon_from_rgba(width: u32, height: u32, rgba: &[u8]) -> HICON {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || rgba.len() < w * h * 4 {
        return null_mut();
    }
    let mut bgra = Vec::with_capacity(w * h * 4);
    let mask_stride = w.div_ceil(16) * 2;
    let mut mask = vec![0xff_u8; mask_stride * h];
    for (idx, &[r, g, b, alpha]) in rgba[..w * h * 4].as_chunks::<4>().0.iter().enumerate() {
        let a = u16::from(alpha);
        let pm = |v: u8| ((u16::from(v) * a + 127) / 255) as u8;
        bgra.extend_from_slice(&[pm(b), pm(g), pm(r), alpha]);
        if alpha > 0 {
            let x = idx % w;
            let y = idx / w;
            mask[y * mask_stride + x / 8] &= !(0x80 >> (x % 8));
        }
    }
    unsafe {
        let color = CreateBitmap(w as i32, h as i32, 1, 32, bgra.as_ptr().cast());
        if color.is_null() {
            return null_mut();
        }
        let mono = CreateBitmap(w as i32, h as i32, 1, 1, mask.as_ptr().cast());
        if mono.is_null() {
            DeleteObject(color);
            return null_mut();
        }
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: 1,
            hbmColor: color,
            hbmMask: mono,
            ..Default::default()
        });
        DeleteObject(color);
        DeleteObject(mono);
        icon
    }
}

/// Native Windows `Shell_NotifyIconW` [`TrayBackend`].
pub struct Win32TrayBackend {
    hwnd: isize,
    shared: Arc<SharedTrayState>,
    worker: Option<JoinHandle<()>>,
}

impl Win32TrayBackend {
    pub fn start() -> Self {
        let shared = Arc::new(SharedTrayState {
            menu: Mutex::new(Vec::new()),
            tooltip: Mutex::new("Opensky".into()),
            icon_rgba: Mutex::new(render_tray_icon_rgba(HudMode::Idle, true)),
            actions: Mutex::new(VecDeque::new()),
            waker: Mutex::new(None),
        });
        let (ready_tx, ready_rx) = mpsc::sync_channel::<isize>(1);
        let s = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("opensky-win32-tray".into())
            .spawn(move || run_tray_thread(ready_tx, s))
            .ok();
        let hwnd = ready_rx.recv().unwrap_or(0);
        Self {
            hwnd,
            shared,
            worker,
        }
    }

    fn ping(&self) {
        if self.hwnd != 0 {
            unsafe {
                let _ = PostMessageW(self.hwnd as HWND, TRAY_PING, 0, 0);
            }
        }
    }
}

impl Drop for Win32TrayBackend {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            unsafe {
                let _ = PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
            }
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl TrayBackend for Win32TrayBackend {
    fn set_event_waker(&mut self, waker: Arc<Notify>) {
        *self.shared.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(waker);
    }

    fn sync_menu(&mut self, snapshot: &LifecycleSnapshot, strings: &UiStrings) {
        *self.shared.menu.lock().unwrap_or_else(|e| e.into_inner()) =
            build_tray_menu(snapshot, strings);
        *self
            .shared
            .tooltip
            .lock()
            .unwrap_or_else(|e| e.into_inner()) =
            strings.tray_header(snapshot.mode, snapshot.enabled);
        self.ping();
    }

    fn set_icon_rgba(&mut self, width: u32, height: u32, rgba: &[u8]) {
        *self
            .shared
            .icon_rgba
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = (width, height, rgba.to_vec());
        self.ping();
    }

    fn poll_action(&mut self) -> Option<String> {
        self.shared
            .actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }
}

fn run_tray_thread(ready_tx: mpsc::SyncSender<isize>, shared: Arc<SharedTrayState>) {
    unsafe {
        let restart_msg = RegisterWindowMessageW(w!("TaskbarCreated"));
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wndproc),
            hInstance: GetModuleHandleW(null()),
            lpszClassName: w!("AgiStack.OpenSky.Tray"),
            ..Default::default()
        };
        if restart_msg == 0
            || (RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS)
        {
            return;
        }
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            wc.lpszClassName,
            null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            wc.hInstance,
            null(),
        );
        if hwnd.is_null() {
            return;
        }
        let data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: TRAY_CALLBACK,
            ..Default::default()
        };
        TRAY_SLOT.with(|slot| {
            let mut tray = ThreadTray {
                restart_msg,
                data,
                hicon: null_mut(),
                shared,
            };
            tray.register();
            *slot.borrow_mut() = Some(tray);
        });

        if ready_tx.send(hwnd as isize).is_ok() {
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        Shell_NotifyIconW(NIM_DELETE, &data);
        DestroyWindow(hwnd);
        TRAY_SLOT.with(|slot| {
            if let Some(tray) = slot.borrow_mut().take() {
                if !tray.hicon.is_null() {
                    DestroyIcon(tray.hicon);
                }
            }
        });
    }
}
