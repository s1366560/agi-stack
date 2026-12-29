"""AT-SPI2 over the accessibility bus. Node IDs and paths never come from model input."""

import hashlib
import math
import os
from dataclasses import dataclass

from gi.repository import Gio, GLib


class Failure(Exception):
    """Only fixed, local diagnostics may be returned across IPC."""


ROOT = "/org/a11y/atspi/accessible/root"
REGISTRY = ("org.a11y.atspi.Registry", ROOT)
DBUS = ("org.freedesktop.DBus", "/org/freedesktop/DBus")
PROPERTIES = "org.freedesktop.DBus.Properties"
ACCESSIBLE = "org.a11y.atspi.Accessible"
ACTION = "org.a11y.atspi.Action"
VALUE = "org.a11y.atspi.Value"
TEXT = "org.a11y.atspi.Text"
EDITABLE = "org.a11y.atspi.EditableText"
COMPONENT = "org.a11y.atspi.Component"

# org.a11y.atspi.Accessible.GetState returns a vector of 32-bit words.
DEFUNCT, EDITABLE_STATE, ENABLED, HORIZONTAL = 6, 7, 8, 14
SELECTED, STALE, VERTICAL, READ_ONLY = 23, 27, 29, 43
WINDOW_ROLES = {"window", "frame", "dialog", "alert", "file chooser"}
TEXT_ROLES = {"entry", "text", "paragraph", "label", "static"}
ACTIONS = {"click", "activate", "press", "toggle", "expand", "collapse", "select"}


def call(bus, target, interface, name, fmt=None, *args):
    arguments = GLib.Variant(fmt, args) if fmt else None
    reply = bus.call_sync(
        *target, interface, name, arguments, None, Gio.DBusCallFlags.NONE, 1000, None
    ).unpack()
    return reply[0] if reply else None


@dataclass(frozen=True)
class Application:
    owner: str
    root: str
    id: str
    name: str
    pid: int

    def row(self):
        return dict(id=self.id, name=self.name, pid=self.pid, isRunning=True)


def state_has(state, bit):
    return len(state) > bit // 32 and bool(state[bit // 32] & (1 << (bit % 32)))


def clip(row, key, text):
    row[key] = text[:256]
    if len(text) > 256:
        row[key + "Truncated"] = True


class Atspi:
    def __init__(self):
        session_bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        address = call(
            session_bus, ("org.a11y.Bus", "/org/a11y/bus"), "org.a11y.Bus", "GetAddress"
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
        self.get(REGISTRY, "ChildCount")

    def get(self, node, name, interface=ACCESSIBLE):
        return call(self.bus, node, PROPERTIES, "Get", "(ss)", interface, name)

    def applications(self, owner_filter=None):
        rows = []
        for node in call(self.bus, REGISTRY, ACCESSIBLE, "GetChildren")[:512]:
            owner, root = node
            if not owner.startswith(":") or (owner_filter and owner != owner_filter):
                continue
            try:
                if call(self.bus, DBUS, DBUS[0], "GetConnectionUnixUser", "(s)", owner) != os.getuid():
                    continue
                pid = call(self.bus, DBUS, DBUS[0], "GetConnectionUnixProcessID", "(s)", owner)
                name = self.get(node, "Name")
                if not name or len(name) > 256:
                    continue
                # A D-Bus unique name cannot be reused on the same bus. A new
                # accessibility bus or process connection requires new consent.
                identity = hashlib.sha256((self.bus_id + owner).encode()).hexdigest()
                rows.append(Application(owner, root, f"linux.{pid}.{identity}", name, pid))
            except GLib.Error:
                continue  # The application may have closed during enumeration.
        return rows

    def children(self, node, limit):
        count = self.get(node, "ChildCount")
        if count < 0:
            raise Failure("ax_unavailable", "invalid child count")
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

    def bounds(self, node):
        return call(self.bus, node, COMPONENT, "GetExtents", "(u)", 0)

    def protected(self, window, frame, editors=None):
        """Collect only password rectangles, never their labels, text or children."""
        seen, masks = set(), []

        def walk(node, depth):
            if node in seen or len(seen) >= 1500 or depth > 30:
                raise Failure("ax_unavailable", "unable to inspect all controls")
            seen.add(node)
            role = call(self.bus, node, ACCESSIBLE, "GetRoleName")
            if not role or role in {"invalid", "unknown"}:
                raise Failure("ax_unavailable", "unknown accessible role")
            if role in {"password text", "password"}:
                x, y, w, h = self.bounds(node)
                x, y = x - frame.x, y - frame.y
                if w <= 0 or h <= 0 or x >= frame.width or y >= frame.height or x + w <= 0 or y + h <= 0:
                    raise Failure("ax_unavailable", "unknown protected field bounds")
                masks.append((max(0, x - 3), max(0, y - 3),
                              min(frame.width, x + w + 3), min(frame.height, y + h + 3)))
                return
            if editors is not None:
                state = call(self.bus, node, ACCESSIBLE, "GetState")
                if state_has(state, EDITABLE_STATE) or state_has(state, 12):
                    editors.append((node, state_has(state, 12)))
            children, clipped = self.children(node, 1500 - len(seen))
            if clipped:
                raise Failure("ax_unavailable", "unable to inspect all controls")
            for child in children:
                if self.get(child, "Parent") != node:
                    raise Failure("stale_window", "control moved")
                walk(child, depth + 1)

        walk(window, 0)
        return masks

    def insert(self, window, frame, text):
        """No focus change. A sole background editor must have an unambiguous caret."""
        def target():
            editors = []
            if self.protected(window, frame, editors):
                raise Failure("unsupported", "protected window")
            if not editors:
                return None
            candidates = [node for node, focused in editors if focused] or [node for node, _ in editors]
            if len(candidates) != 1:
                raise Failure("no_focus", "select one writable control with setValue")
            node = candidates[0]
            state = call(self.bus, node, ACCESSIBLE, "GetState")
            info = self.describe(node, False)
            if not info or not info[0]["canSetValue"] or not state_has(state, 25):
                raise Failure("no_focus", "need a visible editable text control")
            if ("\n" in text or "\r" in text) and not state_has(state, 17):
                raise Failure("invalid_value", "expected a multiline editor")
            caret = self.get(node, "CaretOffset", TEXT)
            count = self.get(node, "CharacterCount", TEXT)
            if not 0 <= caret <= count or call(self.bus, node, TEXT, "GetNSelections") != 0:
                raise Failure("invalid_selection", "need a caret without a selection")
            return node, info[1], caret, count

        selected = target()
        if selected is None:
            return None
        if target() != selected:
            raise Failure("stale_element", "editor or caret changed")
        node, signature, offset, count = selected
        ok = call(self.bus, node, EDITABLE, "InsertText", "(isi)", offset, text, len(text.encode()))
        if ok is not True:
            raise Failure("ax_write_failed", "insertion not confirmed, re-observe before continuing")
        try:
            info = self.describe(node, False)
            if (info and info[1] == signature and info[0]["canSetValue"]
                    and self.get(node, "CharacterCount", TEXT) == count + len(text)
                    and call(self.bus, node, TEXT, "GetText", "(ii)", offset, offset + len(text)) == text):
                return "matched"
        except (GLib.Error, Failure):
            pass
        return "unverified"

    def describe(self, node, include_text):
        role = call(self.bus, node, ACCESSIBLE, "GetRoleName")
        # Avoid reading any name, text, actions or descendants for password controls.
        if role in {"password text", "password"}:
            return None
        if not role or role in {"invalid", "unknown"}:
            raise Failure("ax_unavailable", "unknown accessible role")
        state = call(self.bus, node, ACCESSIBLE, "GetState")
        if state_has(state, DEFUNCT) or state_has(state, STALE):
            raise Failure("stale_element", "refresh the accessibility snapshot")
        interfaces = call(self.bus, node, ACCESSIBLE, "GetInterfaces")
        name = self.get(node, "Name")
        enabled = state_has(state, ENABLED)
        actions, shortcuts = {}, {}
        if enabled and ACTION in interfaces:
            entries = call(self.bus, node, ACTION, "GetActions")
            # GetActions exposes localized labels on GTK. GetName returns the
            # canonical name for the same index used by DoAction.
            names = [call(self.bus, node, ACTION, "GetName", "(i)", i) for i in range(len(entries))]
            actions = {n: i for i, n in enumerate(names) if n in ACTIONS and names.count(n) == 1}
            # AT-SPI describes mnemonic, key sequence and accelerator with semicolons.
            # Invoke only the owning element's unique advertised action. Never type keys.
            for index, (_, _, binding) in enumerate(entries):
                for key in set(binding.split(";")):
                    if 0 < len(key) <= 128:
                        shortcuts[key] = index if key not in shortcuts else None
            shortcuts = {key: i for key, i in shortcuts.items() if i in actions.values()}
        writable = (
            enabled and role in TEXT_ROLES and EDITABLE in interfaces
            and state_has(state, EDITABLE_STATE) and not state_has(state, READ_ONLY)
        )
        axis = None
        if enabled and role == "scroll bar" and VALUE in interfaces:
            if state_has(state, VERTICAL) != state_has(state, HORIZONTAL):
                axis = "Y" if state_has(state, VERTICAL) else "X"
        row = dict(
            role=role, canSetValue=writable, canPress=len(actions) == 1,
            actions=list(actions), selected=state_has(state, SELECTED),
        )
        if axis:
            row["scrollAxis"] = axis
        if shortcuts:
            row["actions"].append("AccessKey")
            row["accessKeys"] = sorted(shortcuts)
        if name:
            clip(row, "title", name)
        if include_text and role in TEXT_ROLES and TEXT in interfaces:
            size = self.get(node, "CharacterCount", TEXT)
            if size >= 0:
                clip(row, "value", call(self.bus, node, TEXT, "GetText", "(ii)", 0, min(size, 257)))
        # Retain no editable values between operations.
        key = (role, hashlib.sha256(name.encode()).digest(), tuple(actions.items()), tuple(shortcuts.items()))
        return row, key

    def confirm_text(self, node, signature, value):
        # Recheck role before any post-dispatch text read, including after the
        # application switched views. A failed read must not permit a retry.
        try:
            description = self.describe(node, False)
            if description and description[1] == signature and description[0]["canSetValue"]:
                if len(value) <= 4096 and self.get(node, "CharacterCount", TEXT) == len(value):
                    if call(self.bus, node, TEXT, "GetText", "(ii)", 0, len(value)) == value:
                        return "matched"
        except (GLib.Error, Failure):
            pass
        return "unverified"

    def dispatch(self, node, row, signature, method, p):
        effect = "unverified"
        if method == "setValue":
            value = p.get("value")
            if not row["canSetValue"] or not isinstance(value, str) or "\0" in value:
                raise Failure("invalid_value", "expected text and a writable element")
            result = call(self.bus, node, EDITABLE, "SetTextContents", "(s)", value)
            if result is True:
                effect = self.confirm_text(node, signature, value)
        elif method == "scroll":
            axis = row.get("scrollAxis")
            if not axis:
                raise Failure("unsupported", "select an accessible scroll bar")
            other = "X" if axis == "Y" else "Y"
            delta = p.get("deltaLines" + axis)
            if (
                type(delta) not in (int, float) or abs(delta) != 1
                or p.get("deltaLines" + other, 0) != 0 or "x" in p or "y" in p or "relative" in p
            ):
                raise Failure("invalid_point", "use one step on the selected scroll bar axis")
            minimum, maximum, step, now = (
                self.get(node, field, VALUE)
                for field in ("MinimumValue", "MaximumValue", "MinimumIncrement", "CurrentValue")
            )
            if not all(map(math.isfinite, (minimum, maximum, step, now))) or step <= 0 or not minimum <= now <= maximum:
                raise Failure("unsupported", "no finite accessible scroll increment")
            target = max(minimum, min(maximum, now + delta * step))
            if target == now:
                raise Failure("invalid_point", "scroll limit reached")
            call(self.bus, node, PROPERTIES, "Set", "(ssv)", VALUE, "CurrentValue", GLib.Variant("d", target))
            result = True
            try:
                description = self.describe(node, False)
                if description and description[1] == signature and description[0].get("scrollAxis") == axis:
                    value = self.get(node, "CurrentValue", VALUE)
                    if value == now:
                        effect = "unchanged"
                    elif math.isfinite(value) and (value - now) * delta > 0:
                        effect = "matched"
            except (GLib.Error, Failure):
                pass
        else:
            actions = dict(signature[2])
            if method == "performAction" and p.get("action") == "AccessKey":
                argument = p.get("argument")
                index = dict(signature[3]).get(argument) if isinstance(argument, str) else None
                if index is None:
                    raise Failure("unsupported", "supply an exact accessKeys string")
            elif method == "performAction":
                name = p.get("action")
                if name not in actions or "argument" in p:
                    raise Failure("unsupported", "select one advertised action without arguments")
                index = actions[name]
            elif len(actions) == 1:
                index = next(iter(actions.values()))
            else:
                raise Failure("not_pressable", "select an action from listActions")
            result = call(self.bus, node, ACTION, "DoAction", "(i)", index)
        if result is not True:
            raise Failure("ax_write_failed", "action not confirmed, re-observe before continuing")
        return {"dispatched": True, "systemPointerMoved": False, "effect": effect}
