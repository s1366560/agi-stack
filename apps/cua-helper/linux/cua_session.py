"""AgiStack Computer Use helper. Handles and snapshot references are private to one session."""

import hashlib
import hmac
import json
import re
import select
import signal
import struct
import sys
import time
import uuid

from atspi_backend import Atspi, Failure, GLib
from window_input import WindowInput, X_METHODS
from x11 import X11

VERSION = "AgiStackComputerUseIPC-4"
FRAME_LIMIT = 8 * 1024 * 1024
BASE_METHODS = ["getCapabilities", "getHeldInputs", "releaseHeldInputs"]
DESKTOP_METHODS = [
    "listApps", "findApps", "getApp", "listWindows", "getState", "listActions",
    "performAction", "invoke", "click", "setValue", "scroll", "getInputCapabilities",
]


def token():
    return uuid.uuid4().hex


def capabilities(available, x11=False):
    result = dict(
        protocol_version=VERSION, platform="linux", accessibility=available,
        methods=BASE_METHODS + (DESKTOP_METHODS if available else []) + (X_METHODS if x11 else []),
        keyboard=["window"] if x11 else [], systemInput=False, screenRecording=x11, captureAvailable=x11,
        captureRegion=x11, coordinateSpace="screenshot" if x11 else "none",
        appLevelAccessibility=False, rootElementId=available,
    )
    if not available:
        result["recoveryGuidance"] = "Start the helper in your graphical session with AT-SPI2 enabled."
    return result


class Target:
    def __init__(self, app, directory):
        self.app = app
        self.directory = directory
        self.snapshot = None

    def resolve(self, api, p, element_id):
        if self.snapshot:
            saved_id, wid, records = self.snapshot
            record = records.get(element_id)
            if saved_id == p.get("snapshotId") and wid == p["windowId"] and record:
                chain, signature = record
                for parent, child in zip(chain, chain[1:]):
                    if api.get(child, "Parent") != parent:
                        raise Failure("stale_element", "element moved, refresh the snapshot")
                description = api.describe(chain[-1], False)
                if description and description[1] == signature:
                    return chain, description[0], signature
        raise Failure("stale_element", "refresh the snapshot for this window")

    def observe(self, api, window, p):
        try:
            chain = (window,)
            if "rootElementId" in p:
                chain, _, _ = self.resolve(api, p, p["rootElementId"])
        finally:
            self.snapshot = None
        maximum = min(500, max(1, p.get("maxElements", 150)))
        max_depth = min(30, max(1, p.get("maxDepth", 12)))
        seen, records, rows, lines = set(), {}, [], []
        truncated = False
        snapshot = token()

        def visit(path, parent=None, depth=0):
            nonlocal truncated
            node = path[-1]
            if node in seen or len(seen) >= maximum:
                truncated = True
                return
            seen.add(node)
            description = api.describe(node, True)
            if not description:
                lines.append("  " * depth + "(redacted)")
                return
            row, signature = description
            element_id = f"el-{snapshot}-{len(seen)}"
            row["elementId"] = element_id
            if parent:
                row["parentId"] = parent
            rows.append(row)
            records[element_id] = path, signature
            labels = [row[key] for key in ("title", "value") if key in row]
            text = " ".join(json.dumps(label, ensure_ascii=False) for label in labels)
            lines.append("  " * depth + f"[{element_id}] {row['role']} {text}")
            capacity = 0 if depth >= max_depth else maximum - len(seen)
            children, clipped = api.children(node, capacity)
            truncated |= clipped
            for child in children:
                if len(seen) >= maximum:
                    truncated = True
                    break
                if api.get(child, "Parent") != node:
                    raise Failure("stale_element", "tree changed, refresh the snapshot")
                visit(path + (child,), element_id, depth + 1)

        visit(chain)
        self.snapshot = snapshot, p["windowId"], records
        result = dict(
            appHandle=p["appHandle"], windowId=p["windowId"], snapshotId=snapshot,
            tree="\n".join(lines), truncated=truncated,
        )
        if p.get("details"):
            result["elements"] = rows
        return result

    def dispatch(self, api, method, p, inputs):
        windows = api.windows(self.app)
        if method == "listWindows":
            existing = {record: wid for wid, record in self.directory.items()}
            self.directory.clear()
            for record in windows.items():
                self.directory[existing.get(record) or token()] = record
            return [dict(windowId=k, title=title) for k, (_, title) in self.directory.items()]
        wid = p.get("windowId")
        record = self.directory.get(wid)
        if not record or windows.get(record[0]) != record[1]:
            self.snapshot = None
            inputs.maps.pop(wid, None)
            raise Failure("invalid_window", "refresh windows and select one exact window")
        if method == "getState":
            return self.observe(api, record[0], p)
        if (method in X_METHODS or method == "getInputCapabilities"
                or method in ("click", "scroll") and "elementId" not in p):
            element = None
            if "elementId" in p:
                if method != "mouseMove" or "x" in p or "y" in p or "relative" in p:
                    raise Failure("unsupported", "expected only an element or a coordinate pair")
                chain, _, _ = self.resolve(api, p, p["elementId"])
                element = chain[-1]
            if method not in ("getInputCapabilities", "screenshot"):
                self.snapshot = None
            return inputs.dispatch(api, self.app, record, method, p, element)
        if method == "click" and (
            "elementId" not in p or "x" in p or "y" in p or p.get("modifiers")
            or p.get("holdMs") or p.get("clickCount", 1) != 1 or p.get("mouseButton", "left") != "left"
        ):
            raise Failure("unsupported", "only unmodified element clicks are supported")
        chain, row, signature = self.resolve(api, p, p.get("elementId"))
        if method == "listActions":
            return row["actions"]
        self.snapshot = None
        inputs.maps.pop(wid, None)
        return api.dispatch(chain[-1], row, signature, method, p)


class Session:
    def __init__(self, x):
        self.generation = token()
        self.targets = {}
        self.inputs = WindowInput(x)

    def dispatch(self, api, method, p):
        if method == "getHeldInputs":
            return {"held": self.inputs.held_rows()}
        if method == "releaseHeldInputs":
            return self.inputs.release()
        if method == "applicationIcons":
            return {}
        if method not in DESKTOP_METHODS + X_METHODS or p.get("useSystemInput"):
            raise Failure("unsupported", "only window-addressed operations are available")
        if method in ("listApps", "findApps"):
            query = (p.get("query") or "").casefold()
            return [a.row() for a in api.applications() if query in a.id or query in a.name.casefold()]
        if method == "getApp":
            apps = api.applications()
            matches = [app for app in apps if app.id == p.get("selector")]
            if len(matches) != 1:
                raise Failure("app_unavailable", "use the exact id of one running application")
            app = matches[0]
            retired = [h for h, target in self.targets.items() if target.app not in apps]
            for key in retired:
                del self.targets[key]
            if len(self.targets) >= 128:
                retired.append(next(iter(self.targets)))
                del self.targets[retired[-1]]
            key = token()
            shared = next((t.directory for t in self.targets.values() if t.app == app), {})
            self.targets[key] = Target(app, shared)
            return dict(appHandle=key, appId=app.id, appName=app.name, retiredAppHandles=retired)
        target = self.targets.get(p.get("appHandle"))
        if not target or api.applications(target.app.owner) != [target.app]:
            raise Failure("invalid_app_handle", "select the running application again")
        return target.dispatch(api, method, p, self.inputs)


class Server:
    def __init__(self):
        self.ready = False
        self.sessions = {}
        self.api = None
        self.x = X11.discover()

    def dispatch(self, method, p):
        if not self.ready:
            if method != "initialize" or p.get("client_api_version") != VERSION or not all(
                re.fullmatch("[0-9a-f]{64}", p.get(k, "")) for k in ("secret", "nonce")
            ):
                raise Failure("incompatible_client_version", "incompatible client")
            proof = hmac.new(p["secret"].encode(), p["nonce"].encode(), hashlib.sha256).hexdigest()
            self.ready = True
            return dict(server_api_version=VERSION, nonce=p["nonce"], proof=proof)
        if method == "capabilities":
            return self.status()
        sid = p.get("session_id")
        if not isinstance(sid, str) or not sid or p.get("input_mode") != "background":
            raise Failure("invalid_session", "expected a background session")
        if method == "begin_session" and sid not in self.sessions and len(self.sessions) < 256:
            self.sessions[sid] = session = Session(self.x)
            return dict(input_mode="background", input_generation=session.generation)
        session = self.sessions.get(sid)
        if not session or session.generation != p.get("input_generation"):
            raise Failure("invalid_session", "missing or retired session")
        if method in ("stop_session", "end_session"):
            session.targets.clear()
            session.inputs.release()
            if method == "end_session":
                del self.sessions[sid]
            return {"stopped": True}
        if method == "getCapabilities":
            return self.status()
        if method == "list_apps":
            return {"apps": self.dispatch("listApps", p)}
        if method in DESKTOP_METHODS + X_METHODS and not self.api and not self.status()["accessibility"]:
            raise Failure("ax_unavailable", "AT-SPI2 unavailable")
        return session.dispatch(self.api, method, p)

    def status(self):
        try:
            if not self.api or self.api.bus.is_closed():
                self.api = Atspi()
            return capabilities(True, self.x is not None)
        except GLib.Error:
            self.api = None
            return capabilities(False)


def serve(source, sink):
    server = Server()
    try:
        process(server, source, sink)
    finally:
        for session in server.sessions.values():
            try:
                session.inputs.release()
            except Failure:
                pass


def process(server, source, sink):
    while True:
        if server.x and server.x.overlay:
            # Status polling and unrelated reads must not keep a stale marker alive.
            remaining = server.x.overlay_deadline - time.monotonic()
            if remaining <= 0 or not select.select([source], [], [], remaining)[0]:
                server.x.hide()
        header = source.read(4)
        if len(header) != 4:
            return
        length, = struct.unpack("<I", header)
        if not 0 < length <= FRAME_LIMIT:
            return
        data = source.read(length)
        if len(data) != length:
            return
        try:
            req = json.loads(data)
            if (
                req.get("jsonrpc") != "2.0" or type(req["id"]) is not int
                or not isinstance(req["method"], str) or not isinstance(req["params"], dict)
            ):
                return
        except (AttributeError, KeyError, ValueError, RecursionError):
            return
        reply = dict(jsonrpc="2.0", id=req["id"])
        try:
            reply["result"] = server.dispatch(req["method"], req["params"])
        except Failure as failure:
            kind, message = failure.args
            reply["error"] = dict(code=-32000, message=message, data=dict(kind=kind, server_api_version=VERSION))
        except (GLib.Error, ValueError, KeyError, TypeError, OverflowError, OSError):
            # An IPC failure after dispatch does not establish non-delivery.
            reply["error"] = dict(code=-32000, message="AT-SPI2 request failed", data=dict(kind="native_failure"))
        payload = json.dumps(reply, ensure_ascii=False).encode()
        if len(payload) > FRAME_LIMIT:
            return
        sink.write(struct.pack("<I", len(payload)) + payload)
        sink.flush()


def main():
    if sys.argv[1:] != ["--stdio"]:
        sys.exit(2)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    serve(sys.stdin.buffer, sys.stdout.buffer)
