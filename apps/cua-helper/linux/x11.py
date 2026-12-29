"""Read-only independent probe of the test Xvfb display."""
import ctypes as c

Int, UInt, Long, XID, Ptr = c.c_int, c.c_uint, c.c_long, c.c_ulong, c.c_void_p
ref = c.byref


class Attributes(c.Structure):
    _fields_ = [
        ("x", Int), ("y", Int), ("width", Int), ("height", Int), ("border", Int),
        ("depth", Int), ("visual", Ptr), ("root", XID), ("class_", Int),
        ("gravity", Int), ("window_gravity", Int), ("backing", Int),
        ("planes", XID), ("pixel", XID), ("save", Int), ("map", XID),
        ("installed", Int), ("state", Int), ("event_mask", Long), ("your_mask", Long),
        ("do_not_propagate", Long), ("override", Int), ("screen", Ptr),
    ]


def bind(lib, name, result, *args):
    fn = getattr(lib, name)
    fn.restype, fn.argtypes = result, args
    return fn


class X11:
    def __init__(self):
        x = self.x = c.CDLL("libX11.so.6")
        self.shape = c.CDLL("libXext.so.6")
        bind(x, "XOpenDisplay", Ptr, c.c_char_p)
        bind(x, "XDefaultRootWindow", XID, Ptr)
        bind(x, "XSync", Int, Ptr, Int)
        bind(x, "XFree", Int, Ptr)
        bind(x, "XQueryTree", Int, Ptr, XID, Ptr, Ptr, Ptr, Ptr)
        bind(x, "XGetWindowAttributes", Int, Ptr, XID, Ptr)
        self.d = x.XOpenDisplay(None)
        if not self.d:
            raise RuntimeError("Cannot open the private Xvfb display")
        self.root = x.XDefaultRootWindow(self.d)

    def sync(self):
        return self.x.XSync(self.d, 0)

    def children(self, xid):
        root, parent, data, count = XID(), XID(), Ptr(), UInt()
        try:
            if (not self.x.XQueryTree(self.d, xid, ref(root), ref(parent), ref(data), ref(count))
                    or count.value > 1024 or count.value and not data):
                raise RuntimeError("cannot enumerate window children")
            return list((XID * count.value).from_address(data.value)) if data else []
        finally:
            if data:
                self.x.XFree(data)
