"""Targeted X11 transport. No focus, pointer, active-window or screen APIs."""

import ctypes as c
from dataclasses import dataclass
import os
import time

from atspi_backend import Failure

Int, UInt, Long, XID, Ptr = c.c_int, c.c_uint, c.c_long, c.c_ulong, c.c_void_p
ref = c.byref


class Spec(c.Structure):
    _fields_ = [("client", XID), ("mask", UInt)]


class Identity(c.Structure):
    _fields_ = [("spec", Spec), ("length", Long), ("value", Ptr)]


class Attributes(c.Structure):
    _fields_ = [
        ("x", Int), ("y", Int), ("width", Int), ("height", Int), ("border", Int),
        ("depth", Int), ("visual", Ptr), ("root", XID), ("class_", Int),
        ("gravity", Int), ("window_gravity", Int), ("backing", Int),
        ("planes", XID), ("pixel", XID), ("save", Int), ("map", XID),
        ("installed", Int), ("state", Int), ("event_mask", Long), ("your_mask", Long),
        ("do_not_propagate", Long), ("override", Int), ("screen", Ptr),
    ]


class Input(c.Structure):
    # XKeyEvent, XButtonEvent and XMotionEvent have the same layout through
    # state. The motion hint byte is zero. Pad to at least sizeof(XEvent).
    _fields_ = [
        ("type", Int), ("serial", XID), ("synthetic", Int), ("display", Ptr),
        ("window", XID), ("root", XID), ("child", XID), ("time", XID),
        ("x", Int), ("y", Int), ("root_x", Int), ("root_y", Int),
        ("state", UInt), ("code", UInt), ("same_screen", Int), ("focus", Int),
        ("crossing_state", UInt), ("padding", Long * 24),
    ]


class ImageHeader(c.Structure):
    _fields_ = [
        ("width", Int), ("height", Int), ("offset", Int), ("format", Int), ("data", Ptr),
        ("order", Int), ("unit", Int), ("bit_order", Int), ("pad", Int), ("depth", Int),
        ("stride", Int), ("bits", Int), ("red", XID), ("green", XID), ("blue", XID),
    ]


@dataclass(frozen=True)
class Window:
    xid: int
    pid: int
    x: int
    y: int
    width: int
    height: int


def bind(lib, name, result, *args):
    fn = getattr(lib, name)
    fn.restype, fn.argtypes = result, args
    return fn


class X11:
    @classmethod
    def discover(cls):
        if os.getenv("DISPLAY"):
            try:
                return cls()
            except (AttributeError, Failure, OSError, ImportError):
                pass
        return None

    def __init__(self):
        from PIL import Image
        self.image = Image
        x = self.x = c.CDLL("libX11.so.6")
        res = self.res = c.CDLL("libXRes.so.1")
        comp = self.comp = c.CDLL("libXcomposite.so.1")
        shape = self.shape = c.CDLL("libXext.so.6")
        bind(x, "XOpenDisplay", Ptr, c.c_char_p)
        bind(x, "XDefaultRootWindow", XID, Ptr)
        bind(x, "XSync", Int, Ptr, Int)
        bind(x, "XFree", Int, Ptr)
        bind(x, "XSetErrorHandler", Ptr, Ptr)
        bind(x, "XInternAtom", XID, Ptr, c.c_char_p, Int)
        bind(x, "XGetWindowProperty", Int, Ptr, XID, XID, Long, Long, Int, XID, Ptr, Ptr, Ptr, Ptr, Ptr)
        bind(x, "XQueryTree", Int, Ptr, XID, Ptr, Ptr, Ptr, Ptr)
        bind(x, "XGetWindowAttributes", Int, Ptr, XID, Ptr)
        bind(x, "XTranslateCoordinates", Int, Ptr, XID, XID, Int, Int, Ptr, Ptr, Ptr)
        bind(x, "XStringToKeysym", XID, c.c_char_p)
        bind(x, "XKeysymToKeycode", c.c_ubyte, Ptr, XID)
        bind(x, "XkbKeycodeToKeysym", XID, Ptr, c.c_ubyte, Int, Int)
        bind(x, "XSendEvent", Int, Ptr, XID, Int, Long, Ptr)
        bind(x, "XGetImage", c.POINTER(ImageHeader), Ptr, XID, Int, Int, UInt, UInt, XID, Int)
        bind(x, "XDestroyImage", Int, Ptr)
        bind(x, "XFreePixmap", Int, Ptr, XID)
        bind(x, "XCreateSimpleWindow", XID, Ptr, XID, Int, Int, UInt, UInt, UInt, XID, XID)
        bind(x, "XDestroyWindow", Int, Ptr, XID)
        bind(x, "XMapRaised", Int, Ptr, XID)
        bind(x, "XCreateGC", Ptr, Ptr, XID, XID, Ptr)
        bind(x, "XFreeGC", Int, Ptr, Ptr)
        bind(x, "XSetForeground", Int, Ptr, Ptr, XID)
        bind(x, "XDrawString", Int, Ptr, XID, Ptr, Int, Int, c.c_char_p, Int)
        bind(res, "XResQueryVersion", Int, Ptr, Ptr, Ptr)
        bind(res, "XResQueryClientIds", Int, Ptr, Long, Ptr, Ptr, Ptr)
        bind(res, "XResGetClientPid", Int, Ptr)
        bind(res, "XResClientIdsDestroy", None, Long, Ptr)
        bind(comp, "XCompositeQueryVersion", Int, Ptr, Ptr, Ptr)
        bind(comp, "XCompositeRedirectWindow", None, Ptr, XID, Int)
        bind(comp, "XCompositeUnredirectWindow", None, Ptr, XID, Int)
        bind(comp, "XCompositeNameWindowPixmap", XID, Ptr, XID)
        bind(shape, "XShapeQueryVersion", Int, Ptr, Ptr, Ptr)
        bind(shape, "XShapeCombineRectangles", None, Ptr, XID, Int, Int, Int, Ptr, Int, Int, Int)
        self.d = x.XOpenDisplay(None)
        if not self.d:
            raise Failure("unsupported", "no X display")
        self.root = x.XDefaultRootWindow(self.d)
        self.failed = False
        self.overlay = None
        self.overlay_deadline = 0.0
        self.error_handler = c.CFUNCTYPE(Int, Ptr, Ptr)(self.on_error)
        x.XSetErrorHandler(self.error_handler)
        for query, minimum in [(res.XResQueryVersion, (1, 2)), (comp.XCompositeQueryVersion, (0, 2)),
                               (shape.XShapeQueryVersion, (1, 1))]:
            major, minor = Int(), Int()
            if not query(self.d, ref(major), ref(minor)) or (major.value, minor.value) < minimum:
                raise Failure("unsupported", "missing X11 extensions")

    def on_error(self, *_args):
        self.failed = True
        return 0

    def sync(self):
        self.x.XSync(self.d, 0)
        failure, self.failed = self.failed, False
        return not failure

    def property(self, window, name, bits):
        data, kind, fmt, count, rest = Ptr(), XID(), Int(), XID(), XID()
        atom = self.x.XInternAtom(self.d, name, 1)
        if not atom:
            return None
        try:
            status = self.x.XGetWindowProperty(self.d, window, atom, 0, 1024, False, 0, ref(kind),
                                               ref(fmt), ref(count), ref(rest), ref(data))
            if status or not data or fmt.value != bits or rest.value or count.value == 0:
                return None
            if bits == 8:
                return c.string_at(data, count.value)
            return list((XID * count.value).from_address(data.value))
        finally:
            if data:
                self.x.XFree(data)

    def children(self, xid):
        root, parent, data, count = XID(), XID(), Ptr(), UInt()
        try:
            if (not self.x.XQueryTree(self.d, xid, ref(root), ref(parent), ref(data), ref(count))
                    or count.value > 1024 or count.value and not data):
                raise Failure("invalid_window", "cannot enumerate window children")
            return list((XID * count.value).from_address(data.value)) if data else []
        finally:
            if data:
                self.x.XFree(data)

    def clients(self):
        # Bare X servers such as Xvfb have no EWMH window manager.
        return self.property(self.root, b"_NET_CLIENT_LIST", 32) or self.children(self.root)

    def owns(self, xid, pid):
        # _NET_WM_PID is self-reported. Require X-Resource's local client PID.
        count, values = Long(), c.POINTER(Identity)()
        self.res.XResQueryClientIds(self.d, 1, ref(Spec(xid, 2)), ref(count), ref(values))
        if not values:
            return False
        try:
            return count.value == 1 and self.res.XResGetClientPid(values) == pid
        finally:
            self.res.XResClientIdsDestroy(count, values)

    def geometry(self, xid, pid):
        attr, x, y, child = Attributes(), Int(), Int(), XID()
        if (self.owns(xid, pid) and self.x.XGetWindowAttributes(self.d, xid, ref(attr))
                and attr.state == 2 and attr.class_ == 1 and attr.root == self.root
                and self.x.XTranslateCoordinates(self.d, xid, self.root, 0, 0, ref(x), ref(y), ref(child))):
            return Window(xid, pid, x.value, y.value, attr.width, attr.height)
        return None

    def resolve(self, pid, title, bounds):
        matches = []
        for xid in self.clients():
            if self.property(xid, b"_NET_WM_PID", 32) != [pid]:
                continue
            if (self.property(xid, b"_NET_WM_NAME", 8) or self.property(xid, b"WM_NAME", 8)) != title.encode():
                continue
            frame = self.geometry(xid, pid)
            if frame and (frame.x, frame.y, frame.width, frame.height) == bounds:
                matches.append(frame)
        if not self.sync() or len(matches) != 1:
            raise Failure("invalid_window", "need one mapped local X11 window matching AT-SPI owner, title and bounds")
        return matches[0]

    def check_tree(self, frame):
        # A named pixmap can include XEmbed clients absent from AT-SPI.
        pending = [frame.xid]
        for _ in range(1024):
            if not pending:
                return
            xid = pending.pop()
            if not self.owns(xid, frame.pid):
                raise Failure("invalid_window", "embedded foreign X11 client")
            pending.extend(self.children(xid))
        raise Failure("invalid_window", "window hierarchy too large to inspect")

    def capture(self, frame):
        w, h = frame.width, frame.height
        if not (0 < w <= 8192 and 0 < h <= 8192 and w * h <= 16_000_000):
            raise Failure("unsupported", "window size unsupported")
        self.hide()
        self.check_tree(frame)
        # A named XComposite pixmap belongs to this one window, even when
        # obscured. Never fall back to reading screen pixels at its position.
        xid = frame.xid
        self.comp.XCompositeRedirectWindow(self.d, xid, 0)
        if not self.sync():
            raise Failure("capture_failed", "window redirection unavailable")
        pixmap = image = None
        try:
            time.sleep(.035)  # Let newly redirected clients repaint exposed areas.
            pixmap = self.comp.XCompositeNameWindowPixmap(self.d, xid)
            if not self.sync() or not pixmap:
                raise Failure("capture_failed", "could not name window pixmap")
            image = self.x.XGetImage(self.d, pixmap, 0, 0, w, h, -1, 2)
            if not self.sync() or not image:
                raise Failure("capture_failed", "could not read window pixmap")
            info = image.contents
            if (info.width, info.height, info.bits, info.order, info.stride) != (w, h, 32, 0, w * 4):
                raise Failure("capture_failed", "unsupported pixel layout")
            self.check_tree(frame)
            return self.image.frombytes("RGB", (w, h), c.string_at(info.data, w * h * 4), "raw", "BGRX")
        finally:
            if image:
                self.x.XDestroyImage(image)
            if pixmap:
                self.x.XFreePixmap(self.d, pixmap)
            self.comp.XCompositeUnredirectWindow(self.d, xid, 0)
            self.sync()

    def keycode(self, name):
        code = self.x.XKeysymToKeycode(self.d, self.x.XStringToKeysym(name.encode("ascii")))
        if not code:
            raise Failure("unsupported", "key is not mapped by this X server")
        return code

    def printable(self, char):
        symbol = ord(char)
        if 32 <= symbol < 127:
            code = self.x.XKeysymToKeycode(self.d, symbol)
            for level in (0, 1):
                if code and self.x.XkbKeycodeToKeysym(self.d, code, 0, level) == symbol:
                    return code, level
        raise Failure("unsupported", "use setValue for characters unavailable on this keyboard")

    def send(self, frame, point, event, code, state):
        if not self.owns(frame.xid, frame.pid):
            raise Failure("native_failure", "window owner changed during input")
        x, y = point
        data = Input(type=event, synthetic=True, display=self.d, window=frame.xid, root=self.root,
                     time=int(time.monotonic() * 1000) & 0xffffffff, x=x, y=y, root_x=frame.x + x,
                     root_y=frame.y + y, state=state, code=code, same_screen=True)
        # NoEventMask routes exclusively to the client that created this
        # window, without event propagation or a focus-dependent destination.
        if event in (7, 8):  # XCrossingEvent mode, detail, same_screen, focus, state
            data.state, data.code, data.crossing_state = 0, 3, state
        sent = self.x.XSendEvent(self.d, frame.xid, False, 0, ref(data))
        if not self.sync() or not sent:
            raise Failure("native_failure", "X11 event delivery unconfirmed")

    def hide(self):
        if self.overlay:
            self.x.XDestroyWindow(self.d, self.overlay)
            self.overlay = None
            self.sync()

    def show(self, frame, point):
        self.hide()
        if self.geometry(frame.xid, frame.pid) != frame:
            return False
        # Child windows are clipped by, and move with, their exact parent.
        x, y = point
        tag = self.x.XCreateSimpleWindow(self.d, frame.xid, x, y, 49, 28, 0, 0, 0xff2441ba)
        rect = c.c_short * 4
        arrow = (rect * 4)(rect(0, 0, 3, 13), rect(0, 0, 13, 3),
                           rect(3, 3, 7, 7), rect(9, 9, 40, 19))
        self.shape.XShapeCombineRectangles(self.d, tag, 0, 0, 0, arrow, 4, 0, 0)
        self.shape.XShapeCombineRectangles(self.d, tag, 2, 0, 0, None, 0, 0, 0)
        self.overlay = tag
        if not self.sync():
            self.hide()
            return False
        self.x.XMapRaised(self.d, tag)
        gc = self.x.XCreateGC(self.d, tag, 0, None)
        if gc:
            self.x.XSetForeground(self.d, gc, 0xffffffff)
            self.x.XDrawString(self.d, tag, gc, 14, 23, b"Agent", 5)
            self.x.XFreeGC(self.d, gc)
        if not self.sync():
            self.hide()
            return False
        self.overlay_deadline = time.monotonic() + 1.5
        return True
