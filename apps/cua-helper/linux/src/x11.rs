//! A verified X client is the only event and capture destination. No screen fallback.
use crate::{atspi::Bounds, Failure, Result, UNSUPPORTED};
use image::{Rgb, RgbImage};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::res::{ClientIdMask, ClientIdSpec, ConnectionExt as _};
use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

const INVALID: Failure = Failure(
    "invalid_window",
    "need one mapped local X11 window matching AT-SPI owner, title and bounds",
);
const NATIVE: Failure = Failure("native_failure", "X11 request unconfirmed");
const CAPTURE: Failure = Failure("capture_failed", "could not capture this client's pixmap");

macro_rules! transport_error {
    ($($e:ty),*) => {
        $(impl From<$e> for Failure {
            fn from(_: $e) -> Self { NATIVE }
        })*
    };
}
transport_error!(
    x11rb::errors::ConnectionError,
    x11rb::errors::ReplyError,
    x11rb::errors::ReplyOrIdError
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    pub xid: u32,
    pub pid: u32,
    pub bounds: Bounds,
}
pub type Point = (i16, i16);
pub struct Display {
    conn: RustConnection,
    root: u32,
    overlay: Option<(u32, Instant)>,
    clock: Instant,
    clients: Atom,
    pid: Atom,
    title: Atom,
}

impl Display {
    pub fn connect() -> Result<Self> {
        let display = std::env::var("DISPLAY").map_err(|_| UNSUPPORTED)?;
        if !(display.starts_with(':')
            || display.starts_with("unix:")
            || display.starts_with("unix/:"))
        {
            return Err(UNSUPPORTED);
        }
        let (conn, index) = x11rb::connect(None).map_err(|_| UNSUPPORTED)?;
        let root = conn.setup().roots[index].root;
        let res = conn.res_query_version(1, 2)?.reply()?;
        let comp = conn.composite_query_version(0, 4)?.reply()?;
        let shape = conn.shape_query_version()?.reply()?;
        if (res.server_major, res.server_minor) < (1, 2)
            || (comp.major_version, comp.minor_version) < (0, 2)
            || (shape.major_version, shape.minor_version) < (1, 1)
        {
            return Err(UNSUPPORTED);
        }
        let atom = |s: &[u8]| -> Result<Atom> { Ok(conn.intern_atom(false, s)?.reply()?.atom) };
        let clients = atom(b"_NET_CLIENT_LIST")?;
        let pid = atom(b"_NET_WM_PID")?;
        let title = atom(b"_NET_WM_NAME")?;
        Ok(Self {
            conn,
            root,
            overlay: None,
            clock: Instant::now(),
            clients,
            pid,
            title,
        })
    }

    pub fn connected(&self) -> bool {
        self.conn
            .res_query_version(1, 2)
            .is_ok_and(|cookie| cookie.reply().is_ok())
    }

    fn property(&self, xid: u32, name: Atom) -> Result<GetPropertyReply> {
        let prop = self
            .conn
            .get_property(false, xid, name, AtomEnum::ANY, 0, 1024)?
            .reply()?;
        if prop.bytes_after != 0 {
            return Err(INVALID);
        }
        Ok(prop)
    }

    fn children(&self, xid: u32) -> Result<Vec<u32>> {
        let children = self.conn.query_tree(xid)?.reply()?.children;
        if children.len() > 1024 {
            return Err(INVALID);
        }
        Ok(children)
    }

    fn owns(&self, xid: u32, pid: u32) -> Result<()> {
        let mask = ClientIdMask::LOCAL_CLIENT_PID;
        let ids = self
            .conn
            .res_query_client_ids(&[ClientIdSpec { client: xid, mask }])?
            .reply()?
            .ids;
        if ids.len() != 1 || ids[0].spec.mask != mask || ids[0].value != [pid] {
            return Err(INVALID);
        }
        Ok(())
    }

    pub fn geometry(&self, xid: u32, pid: u32) -> Result<Frame> {
        self.owns(xid, pid)?;
        let attr = self.conn.get_window_attributes(xid)?.reply()?;
        let geometry = self.conn.get_geometry(xid)?.reply()?;
        if attr.map_state != MapState::VIEWABLE
            || attr.class != WindowClass::INPUT_OUTPUT
            || geometry.root != self.root
            || geometry.border_width != 0
        {
            return Err(INVALID);
        }
        let pos = self
            .conn
            .translate_coordinates(xid, self.root, 0, 0)?
            .reply()?;
        if !pos.same_screen {
            return Err(INVALID);
        }
        Ok(Frame {
            xid,
            pid,
            bounds: (
                pos.dst_x.into(),
                pos.dst_y.into(),
                geometry.width.into(),
                geometry.height.into(),
            ),
        })
    }

    pub fn resolve(&self, pid: u32, title: &str, bounds: Bounds) -> Result<Frame> {
        let ewmh = self.property(self.root, self.clients)?;
        let clients = if ewmh.value.is_empty() {
            self.children(self.root)?
        } else {
            ewmh.value32().ok_or(INVALID)?.collect()
        };
        let mut found = None;
        for xid in clients {
            let owner = self.property(xid, self.pid)?;
            if !owner
                .value32()
                .is_some_and(|mut v| v.next() == Some(pid) && v.next().is_none())
            {
                continue;
            }
            let mut name = self.property(xid, self.title)?;
            if name.value.is_empty() {
                name = self.property(xid, AtomEnum::WM_NAME.into())?;
            }
            if name.format != 8 || name.value != title.as_bytes() || name.value.is_empty() {
                continue;
            }
            let Ok(frame) = self.geometry(xid, pid) else {
                continue;
            };
            if frame.bounds == bounds && found.replace(frame).is_some() {
                return Err(INVALID);
            }
        }
        found.ok_or(INVALID)
    }

    fn check_tree(&self, frame: Frame) -> Result<()> {
        // Reject embedded clients that might be absent from the accessibility tree.
        let mut stack = vec![frame.xid];
        for _ in 0..1024 {
            let Some(xid) = stack.pop() else {
                return Ok(());
            };
            self.owns(xid, frame.pid)?;
            stack.extend(self.children(xid)?);
            if stack.len() > 1024 {
                return Err(INVALID);
            }
        }
        Err(INVALID)
    }

    pub fn capture(&mut self, frame: Frame) -> Result<RgbImage> {
        let (_, _, w, h) = frame.bounds;
        if !(1..=8192).contains(&w) || !(1..=8192).contains(&h) || w * h > 16_000_000 {
            return Err(UNSUPPORTED);
        }
        self.hide();
        self.check_tree(frame)?;
        let x = &self.conn;
        let pixmap = x.generate_id()?;
        x.composite_redirect_window(frame.xid, Redirect::AUTOMATIC)?
            .check()?;
        let read = || -> Result<GetImageReply> {
            std::thread::sleep(Duration::from_millis(35));
            x.composite_name_window_pixmap(frame.xid, pixmap)?.check()?;
            let result = x
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    pixmap,
                    0,
                    0,
                    w as u16,
                    h as u16,
                    u32::MAX,
                )
                .map_err(Failure::from)
                .and_then(|request| request.reply().map_err(Failure::from));
            x.free_pixmap(pixmap)?.check()?;
            result
        };
        let reply = read();
        x.composite_unredirect_window(frame.xid, Redirect::AUTOMATIC)?
            .check()?;
        let reply = reply.map_err(|_| CAPTURE)?;
        if !matches!(reply.depth, 24 | 32)
            || x.setup().image_byte_order != ImageOrder::LSB_FIRST
            || reply.data.len() != (w * h * 4) as usize
        {
            return Err(CAPTURE);
        }
        self.check_tree(frame)?;
        Ok(RgbImage::from_fn(w as u32, h as u32, |px, py| {
            let offset = ((py * w as u32 + px) * 4) as usize;
            Rgb([
                reply.data[offset + 2],
                reply.data[offset + 1],
                reply.data[offset],
            ])
        }))
    }

    pub fn keymap(&self) -> Result<Keymap> {
        let min = self.conn.setup().min_keycode;
        let count = self.conn.setup().max_keycode - min + 1;
        let mapping = self.conn.get_keyboard_mapping(min, count)?.reply()?;
        if mapping.keysyms_per_keycode == 0 {
            return Err(UNSUPPORTED);
        }
        Ok(Keymap { min, mapping })
    }

    pub fn send(&self, frame: Frame, point: Point, event: u8, code: u8, state: u16) -> Result<()> {
        if self.geometry(frame.xid, frame.pid)? != frame {
            return Err(INVALID);
        }
        let key = KeyPressEvent {
            response_type: event,
            detail: code,
            sequence: 0,
            time: self.clock.elapsed().as_millis() as u32,
            root: self.root,
            event: frame.xid,
            child: 0,
            event_x: point.0,
            event_y: point.1,
            root_x: (frame.bounds.0 + point.0 as i32) as i16,
            root_y: (frame.bounds.1 + point.1 as i32) as i16,
            state: state.into(),
            same_screen: true,
        };
        // The X11 key, button and motion layouts coincide. Crossing uses a different tail.
        let mut raw: [u8; 32] = key.into();
        if matches!(event, ENTER_NOTIFY_EVENT | LEAVE_NOTIFY_EVENT) {
            raw[1] = 3;
            raw[30] = 0;
            raw[31] = 2;
        }
        self.conn
            .send_event(false, frame.xid, EventMask::NO_EVENT, raw)?
            .check()?;
        Ok(())
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.overlay.map(|(_, at)| at)
    }
    pub fn hide(&mut self) {
        if let Some((window, _)) = self.overlay.take() {
            if let Ok(cookie) = self.conn.destroy_window(window) {
                let _ = cookie.check();
            }
        }
    }

    pub fn show(&mut self, frame: Frame, point: Point) -> bool {
        self.hide();
        if self.overlay(frame, point).is_err() {
            self.hide();
            return false;
        }
        true
    }

    fn overlay(&mut self, frame: Frame, (px, py): Point) -> Result<()> {
        if self.geometry(frame.xid, frame.pid)? != frame {
            return Err(INVALID);
        }
        let x = &self.conn;
        let marker = x.generate_id()?;
        let color = 0xff2441ba;
        x.create_window(
            0,
            marker,
            frame.xid,
            px,
            py,
            49,
            28,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().background_pixel(color),
        )?
        .check()?;
        self.overlay = Some((marker, Instant::now() + Duration::from_millis(1500)));
        let arrow = [(0, 0, 3, 13), (0, 0, 13, 3), (3, 3, 7, 7), (9, 9, 40, 19)].map(
            |(x, y, width, height)| Rectangle {
                x,
                y,
                width,
                height,
            },
        );
        x.shape_rectangles(
            SO::SET,
            SK::BOUNDING,
            ClipOrdering::UNSORTED,
            marker,
            0,
            0,
            &arrow,
        )?
        .check()?;
        x.shape_rectangles(
            SO::SET,
            SK::INPUT,
            ClipOrdering::UNSORTED,
            marker,
            0,
            0,
            &[],
        )?
        .check()?;
        x.map_window(marker)?.check()?;
        let gc = x.generate_id()?;
        x.create_gc(
            gc,
            marker,
            &CreateGCAux::new().foreground(u32::MAX).background(color),
        )?
        .check()?;
        let painted = x.image_text8(marker, gc, 14, 23, b"Agent")?.check();
        x.free_gc(gc)?.check()?;
        painted?;
        Ok(())
    }
}

pub struct Keymap {
    min: u8,
    mapping: GetKeyboardMappingReply,
}
impl Keymap {
    pub fn code(&self, symbol: u32) -> Result<(u8, u16)> {
        for (index, row) in self
            .mapping
            .keysyms
            .chunks(self.mapping.keysyms_per_keycode as usize)
            .enumerate()
        {
            for (level, &key) in row.iter().take(2).enumerate() {
                if key == symbol {
                    return Ok((self.min + index as u8, level as u16));
                }
            }
        }
        Err(Failure(
            "unsupported",
            "key unavailable on this keyboard, use setValue for text",
        ))
    }
}
