"""Session-local X11 screenshot maps and synthetic, window-addressed input."""

import base64
from dataclasses import dataclass
from io import BytesIO
import re
import time

from atspi_backend import Failure, GLib

X_METHODS = ["screenshot", "mouseMove", "drag", "toggleMouse", "typeText", "pressKey", "sendKeyEvent"]
BUTTONS = {"left": 1, "middle": 2, "right": 3}
MODS = {"Shift": 1, "Control": 4, "Alt": 8, "Meta": 64}
KEYS = {
    "Shift": "Shift_L", "Control": "Control_L", "Alt": "Alt_L", "Meta": "Super_L",
    "Enter": "Return", "Tab": "Tab", "Space": "space", "Backspace": "BackSpace",
    "Escape": "Escape", "Delete": "Delete", "Home": "Home", "End": "End",
    "PageUp": "Page_Up", "PageDown": "Page_Down", "Insert": "Insert",
    **{"Arrow" + direction: direction for direction in ("Left", "Right", "Up", "Down")},
}


def input_capabilities(available, protected=False):
    keys = available and not protected
    limitations = (["X11 applications may ignore synthetic events. Verify the resulting application state.",
                    "Use a full screenshot within 30 seconds for each coordinate gesture."]
                   if available else ["AT-SPI control actions only. No matching local X11 client."])
    if protected:
        limitations.append("Keyboard and coordinate input disabled for windows containing password controls.")
    return dict(
        pointer=dict(move=keys, click=keys, drag=keys, scroll=keys, toggle=keys,
                     buttons=list(BUTTONS) if keys else [], doubleClick=keys),
        keyboard=dict(text=keys, press=keys, hold=keys,
                      modifiers=[k.lower() for k in MODS] if keys else []),
        screenshot=available, overlay=keys, coordinateSpace="screenshot" if available else "none",
        limitations=limitations,
    )


@dataclass
class Capture:
    frame: object
    size: tuple
    created: float
    cursor: tuple = None

    def point(self, p, x="x", y="y"):
        if x not in p and y not in p and self.cursor:
            return self.cursor
        values = p.get(x), p.get(y)
        if not all(type(v) in (float, int) for v in values):
            raise Failure("invalid_point", "supply a screenshot point or move the virtual cursor first")
        if p.get("relative"):
            if not all(0 <= v <= 999 and int(v) == v for v in values):
                raise Failure("out_of_bounds", "relative coordinates must be integers in 0..999")
            values = tuple(round(v * (n - 1) / 999) for v, n in zip(values, self.size))
        if not all(0 <= v < n for v, n in zip(values, self.size)):
            raise Failure("out_of_bounds", "point outside the full screenshot")
        return tuple(map(int, values))

    def native(self, point):
        return tuple(int((p + .5) * n / size) for p, n, size in
                     zip(point, (self.frame.width, self.frame.height), self.size))


def encode(image, region):
    if region is not None:
        if not isinstance(region, dict) or set(region) != {"x", "y", "width", "height"}:
            raise Failure("invalid_point", "expected a screenshot region")
        x, y, w, h = (region[key] for key in ("x", "y", "width", "height"))
        if not (all(type(v) is int for v in (x, y, w, h)) and x >= 0 and y >= 0
                and w > 0 and h > 0 and x + w <= image.width and y + h <= image.height):
            raise Failure("out_of_bounds", "region outside screenshot")
        image = image.crop((x, y, x + w, y + h))
    for quality in (82, 56, 32, 16):
        buffer = BytesIO()
        image.save(buffer, "JPEG", quality=quality)
        if buffer.tell() <= 45 * 1024:
            return dict(width=image.width, height=image.height, mimeType="image/jpeg",
                        dataUrl="data:image/jpeg;base64," + base64.b64encode(buffer.getvalue()).decode())
    raise Failure("screenshot_too_large", "image exceeds the inline output limit")


class WindowInput:
    def __init__(self, x):
        self.x = x
        self.maps = {}
        self.held = {}
        self.point = (0, 0)

    def held_rows(self):
        return [dict(kind=kind, code=code, appHandle=app, windowId=wid)
                for (kind, code), (_, _, app, wid) in self.held.items()]

    def state(self):
        return sum(MODS.get(code, 0) if kind == "key" else 128 << BUTTONS[code]
                   for kind, code in self.held)

    def release(self):
        count = 0
        for key, (frame, code, _, _) in reversed(list(self.held.items())):
            # Never redirect cleanup through focus or a window with a reused XID.
            live = self.x.geometry(frame.xid, frame.pid)
            if live and self.x.sync():
                self.x.send(live, self.point, 3 if key[0] == "key" else 5, code, self.state())
                del self.held[key]
                count += 1
        self.maps.clear()
        if self.x:
            self.x.hide()
        if self.held:
            raise Failure("native_failure", "could not confirm release at the original window")
        return {"released": count}

    def dispatch(self, api, app, record, method, p, element=None):
        node, title = record
        wid = p["windowId"]

        def resolve():
            if not self.x:
                raise Failure("unsupported", "window input requires a local X11 client")
            return self.x.resolve(app.pid, title, api.bounds(node))

        if method == "getInputCapabilities":
            try:
                return input_capabilities(True, bool(api.protected(node, resolve())))
            except (GLib.Error, Failure):
                return input_capabilities(False)

        coordinate = method in ("mouseMove", "click", "drag", "scroll", "toggleMouse")
        if coordinate or method == "screenshot":
            mapping = self.maps.pop(wid, None)
        frame = resolve()
        masks = api.protected(node, frame)
        if method == "screenshot":
            image = self.x.capture(frame)
            masks += api.protected(node, frame)
            if resolve() != frame:
                raise Failure("stale_window", "window moved during capture")
            for rect in masks:
                image.paste((0, 0, 0), rect)
            image.thumbnail((1024, 1024))
            result = encode(image, p.get("region"))
            if "region" not in p:
                now = time.monotonic()
                self.maps = {k: v for k, v in self.maps.items() if now - v.created < 30}
                if len(self.maps) >= 128:
                    del self.maps[next(iter(self.maps))]
                self.maps[wid] = Capture(frame, image.size, now)
            return result
        if masks:
            raise Failure("unsupported", "window contains a protected control")
        if any(other != frame or owner != wid for other, _, _, owner in self.held.values()):
            raise Failure("invalid_window", "release held inputs before changing windows")
        if resolve() != frame:
            raise Failure("stale_window", "window moved before input")
        result = dict(dispatched=True, systemPointerMoved=False, effect="unverified")
        if method in ("sendKeyEvent", "pressKey", "typeText"):
            if method == "typeText":
                text = p.get("text")
                if self.held or not isinstance(text, str) or not 0 < len(text) <= 4096 or "\0" in text:
                    raise Failure("invalid_value", "release all inputs and supply bounded plain text")
                effect = api.insert(node, frame, text)
                if effect:
                    result["effect"] = effect
                else:
                    if len(text) > 256:
                        raise Failure("unsupported", "use setValue for long text")
                    codes = [self.x.printable(ch) for ch in text]
                    for code, state in codes:
                        self.x.send(frame, (0, 0), 2, code, state)
                        self.x.send(frame, (0, 0), 3, code, state)
            else:
                self.key(frame, method, p)
            if method == "typeText" or method == "pressKey" or p["key"] not in MODS:
                self.maps.pop(wid, None)
            return result
        if not mapping or mapping.frame != frame or time.monotonic() - mapping.created > 30:
            raise Failure("screenshot_required", "capture this exact window before using coordinates")
        if element:
            left, top, width, height = api.bounds(element)
            if width <= 0 or height <= 0:
                raise Failure("invalid_point", "no visible element bounds")
            p = dict(p, x=(left + width / 2 - frame.x) * mapping.size[0] / frame.width,
                     y=(top + height / 2 - frame.y) * mapping.size[1] / frame.height)
        self.pointer(mapping, method, p)
        if method == "mouseMove" or method == "toggleMouse" and p["direction"] == "down":
            self.maps[wid] = mapping
        else:
            self.x.send(frame, self.point, 8, 0, self.state())  # LeaveNotify
        x, y = mapping.cursor
        result.update(virtualCursor=dict(x=x, y=y, width=mapping.size[0], height=mapping.size[1]),
                      overlayVisible=self.x.show(frame, self.point))
        return result

    def modifiers(self, p):
        names = p.get("modifiers", [])
        if any(m not in ("shift", "control", "alt", "meta") for m in names) or len(set(names)) != len(names):
            raise Failure("invalid_value", "invalid modifiers")
        return [(self.x.keycode(KEYS[m.title()]), MODS[m.title()]) for m in names
                if ("key", m.title()) not in self.held]

    def toggle(self, frame, kind, name, code, p):
        key = kind, name
        event = 2 if kind == "key" else 4
        down = p.get("direction") == "down"
        if p.get("direction") not in ("up", "down") or down == (key in self.held):
            raise Failure("invalid_value", "expected a balanced input for this window")
        state = self.state()
        if down:
            self.held[key] = frame, code, p["appHandle"], p["windowId"]
        self.x.send(frame, self.point, event if down else event + 1, code, state)
        if not down:
            del self.held[key]

    def key(self, frame, method, p):
        key = p.get("key")
        if not isinstance(key, str) or (key not in KEYS and not re.fullmatch(r"[a-z0-9]|F(?:[1-9]|1[0-2])", key)):
            raise Failure("unsupported", "unknown key")
        code = self.x.keycode(KEYS.get(key, key))
        if method == "sendKeyEvent":
            self.toggle(frame, "key", key, code, p)
            return
        if ("key", key) in self.held or key in MODS and key.lower() in p.get("modifiers", []):
            raise Failure("invalid_value", "key already pressed")
        state = self.state()
        pressed = []
        try:
            for modifier, mask in self.modifiers(p):
                self.x.send(frame, (0, 0), 2, modifier, state)
                pressed.append((modifier, mask))
                state |= mask
            self.x.send(frame, (0, 0), 2, code, state)
            self.x.send(frame, (0, 0), 3, code, state | MODS.get(key, 0))
        finally:
            for modifier, mask in reversed(pressed):
                self.x.send(frame, (0, 0), 3, modifier, state)
                state &= ~mask

    def pointer(self, mapping, method, p):
        frame = mapping.frame
        button = p.get("mouseButton", "left")
        if button not in BUTTONS:
            raise Failure("invalid_value", "unknown mouse button")
        code = BUTTONS[button]
        if method == "toggleMouse" and ("x" in p or "y" in p or not mapping.cursor):
            raise Failure("invalid_point", "move the virtual cursor first")
        start = mapping.point(p, "fromX", "fromY") if method == "drag" else mapping.point(p)
        end = mapping.point(p, "toX", "toY") if method == "drag" else start
        state = self.state() | sum(mask for _, mask in self.modifiers(p))
        steps = []
        hold = p.get("holdMs", 0)
        if method == "scroll":
            for axis, positive, negative in (("X", 7, 6), ("Y", 5, 4)):
                delta = p.get("deltaLines" + axis, 0)
                if type(delta) not in (int, float) or abs(delta) > 40 or int(delta) != delta:
                    raise Failure("invalid_value", "use integral scroll deltas up to 40")
                steps.extend([positive if delta > 0 else negative] * int(abs(delta)))
            if not steps:
                raise Failure("invalid_value", "nonzero scroll delta required")
        if method in ("click", "drag"):
            count = p.get("clickCount", 1)
            if (count not in (1, 2) or count == 2 and button != "left" or not 0 <= hold <= 5000
                    or any(k == "mouse" for k, _ in self.held)):
                raise Failure("invalid_value", "invalid or overlapping gesture")
            steps = [code] * count
        if method == "toggleMouse":
            self.point = mapping.native(mapping.cursor)
            self.toggle(frame, "mouse", button, code, p)
        else:
            self.point = mapping.native(start)
            if not mapping.cursor:
                self.x.send(frame, self.point, 7, 0, state)  # EnterNotify for toolkit routing
            self.x.send(frame, self.point, 6, 0, state)
            for number in steps:
                self.x.send(frame, self.point, 4, number, state)
                pressed = state | (128 << number if number <= 5 else 0)
                try:
                    if method == "drag":
                        target = mapping.native(end)
                        origin = self.point
                        for i in range(1, 13):
                            self.point = tuple(round(a + (b - a) * i / 12) for a, b in zip(origin, target))
                            self.x.send(frame, self.point, 6, 0, pressed)
                            time.sleep(.008)
                    if hold:
                        time.sleep(hold / 1000)
                finally:
                    self.x.send(frame, self.point, 5, number, pressed)
        mapping.cursor = end
