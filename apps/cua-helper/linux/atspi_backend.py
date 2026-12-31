"""Independent read-only AT-SPI probe for the private test fixtures."""
from dataclasses import dataclass
from gi.repository import Gio, GLib


ROOT = "/org/a11y/atspi/accessible/root"
REGISTRY = ("org.a11y.atspi.Registry", ROOT)
DBUS = ("org.freedesktop.DBus", "/org/freedesktop/DBus")
PROPERTIES = "org.freedesktop.DBus.Properties"
ACCESSIBLE = "org.a11y.atspi.Accessible"
ACTION = "org.a11y.atspi.Action"
VALUE = "org.a11y.atspi.Value"
TEXT = "org.a11y.atspi.Text"
EDITABLE = "org.a11y.atspi.EditableText"

# org.a11y.atspi.Accessible.GetState returns a vector of 32-bit words.
EDITABLE_STATE, ENABLED, VERTICAL = 7, 8, 29
WINDOW_ROLES = {"window", "frame", "dialog", "alert", "file chooser"}


def call(bus, target, interface, name, fmt=None, *args, timeout_ms=1000):
    arguments = GLib.Variant(fmt, args) if fmt else None
    reply = bus.call_sync(
        *target, interface, name, arguments, None, Gio.DBusCallFlags.NONE, timeout_ms, None
    ).unpack()
    return reply[0] if reply else None


@dataclass(frozen=True)
class Application:
    owner: str
    root: str
    pid: int


class Atspi:
    def __init__(self):
        session_bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        # The first request starts the accessibility bus. Its first property
        # read starts the registry. Keep ordinary app probes at one second.
        address = call(
            session_bus, ("org.a11y.Bus", "/org/a11y/bus"), "org.a11y.Bus", "GetAddress",
            timeout_ms=10000,
        )
        self.bus = Gio.DBusConnection.new_for_address_sync(
            address,
            Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
            | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION,
            None,
            None,
        )
        self.bus.set_exit_on_close(False)
        self.bus_id = call(self.bus, DBUS, DBUS[0], "GetId")
        call(self.bus, REGISTRY, PROPERTIES, "Get", "(ss)", ACCESSIBLE, "ChildCount",
             timeout_ms=10000)

    def get(self, node, name, interface=ACCESSIBLE):
        return call(self.bus, node, PROPERTIES, "Get", "(ss)", interface, name)

    def applications(self):
        rows = []
        for owner, root in call(self.bus, REGISTRY, ACCESSIBLE, "GetChildren"):
            if owner.startswith(":"):
                pid = call(self.bus, DBUS, DBUS[0], "GetConnectionUnixProcessID", "(s)", owner)
                rows.append(Application(owner, root, pid))
        return rows

    def children(self, node, limit):
        count = self.get(node, "ChildCount")
        if count < 0:
            raise RuntimeError("invalid child count")
        children = []
        for index in range(min(count, limit)):
            owner, path = call(self.bus, node, ACCESSIBLE, "GetChildAtIndex", "(i)", index)
            if owner == node[0] and path != "/org/a11y/atspi/null":
                children.append((owner, path))
        return children, count != len(children)

    def windows(self, app):
        root = (app.owner, app.root)
        nodes, _ = self.children(root, 128)
        return {
            node: self.get(node, "Name")
            for node in nodes
            if self.get(node, "Parent") == root
            and call(self.bus, node, ACCESSIBLE, "GetRoleName") in WINDOW_ROLES
        }
