using System;
using System.Collections.Generic;
using System.IO;
using System.Security.Cryptography;
using System.Text;
using System.Text.RegularExpressions;
using System.Web.Script.Serialization;
using Map = System.Collections.Generic.Dictionary<string, object>;

namespace AgiStack.Cua
{
    internal static class Fields
    {
        public static string Text(this Map obj, string name)
        {
            object value;
            return obj.TryGetValue(name, out value) ? value as string : null;
        }

        public static bool Flag(this Map obj, string name)
        {
            object value;
            return obj.TryGetValue(name, out value) && true.Equals(value);
        }

        public static int Number(this Map obj, string name, int fallback)
        {
            object value;
            if (!obj.TryGetValue(name, out value)) return fallback;
            if (!(value is int)) throw new Failure("invalid_value", "expected integer");
            return (int)value;
        }

        public static double Real(this Map obj, string name, double fallback)
        {
            object value;
            if (!obj.TryGetValue(name, out value)) return fallback;
            if (!(value is int || value is long || value is decimal || value is double))
                throw new Failure("invalid_value", "expected numeric input");
            double number = Convert.ToDouble(value);
            if (Double.IsNaN(number) || Double.IsInfinity(number))
                throw new Failure("invalid_value", "expected a finite number");
            return number;
        }

        public static string Id() { return Guid.NewGuid().ToString("N"); }
    }

    internal sealed class Program : IDisposable
    {
        private const string Version = "AgiStackComputerUseIPC-4";
        internal const int Limit = 8 * 1024 * 1024;
        private readonly Dictionary<string, Session> sessions = new Dictionary<string, Session>();
        private bool ready;

        private static object Capabilities()
        {
            var desktop = DesktopAccess.Observe();
            bool available = desktop.Available;
            bool input = available && WindowFrame.Pixels;
            bool capture = input && WindowCapture.Supported;
            bool? elevated = DesktopAccess.Elevated();
            int pid;
            using (var process = System.Diagnostics.Process.GetCurrentProcess()) pid = process.Id;
            string recovery = desktop.Guidance;
            if (available && !input)
                recovery = "Use UI Automation controls. Pixel input requires per-monitor DPI support.";
            else if (available && !capture)
                recovery = "Use UI Automation controls or check Windows Graphics Capture and the graphics driver.";
            else if (available && elevated == true)
                recovery = "For ordinary windows, start Desktop without administrator privileges.";
            var methods = new List<string> { "getCapabilities", "getHeldInputs", "releaseHeldInputs" };
            if (available) methods.AddRange(new[] {
                "listApps", "findApps", "getApp", "listWindows", "show", "getState", "listActions",
                "invoke", "click", "performAction", "setValue", "scroll"
            });
            if (input) methods.AddRange(new[] {
                "getInputCapabilities", "pressKey", "sendKeyEvent", "typeText", "toggleMouse", "mouseMove"
            });
            if (capture) methods.AddRange(new[] { "screenshot", "drag" });
            return new {
                protocol_version = Version, platform = "windows", methods,
                accessibility = available ? (object)true : "unavailable",
                keyboard = input ? new[] { "window" } : new string[0],
                systemInput = false, coordinateSpace = capture ? "screenshot" : "none",
                rootElementId = available, screenRecording = capture ? (object)true : "unsupported",
                captureAvailable = capture, desktopLocked = desktop.Locked, elevated,
                recoveryGuidance = recovery, responsibleProcess = new { name = "agistack-cua-helper.exe", pid },
                appLevelAccessibility = false
            };
        }

        public void Dispose()
        {
            foreach (var session in sessions.Values)
            {
                try { session.Stop(); }
                catch (Failure) { /* On EOF, try the remaining sessions too. */ }
            }
        }

        private object Dispatch(string method, Map p)
        {
            if (!ready)
            {
                string secret = p.Text("secret") ?? "";
                string nonce = p.Text("nonce") ?? "";
                if (method != "initialize" || p.Text("client_api_version") != Version ||
                    !Regex.IsMatch(secret, @"\A[0-9a-f]{64}\z") || !Regex.IsMatch(nonce, @"\A[0-9a-f]{64}\z"))
                    throw new Failure("incompatible_client_version", "incompatible client");
                using (var mac = new HMACSHA256(Encoding.UTF8.GetBytes(secret)))
                {
                    string proof = BitConverter.ToString(mac.ComputeHash(Encoding.UTF8.GetBytes(nonce)))
                        .Replace("-", "").ToLowerInvariant();
                    ready = true;
                    return new { server_api_version = Version, nonce, proof };
                }
            }
            if (method == "capabilities" || method == "requestPermission") return Capabilities();
            if (method == "openSettings") return new { opened = false };
            string sid = p.Text("session_id");
            if (String.IsNullOrEmpty(sid) || p.Text("input_mode") != "background")
                throw new Failure("invalid_session", "expected a background session");
            Session session;
            if (method == "begin_session" && sessions.Count < 256 && !sessions.ContainsKey(sid))
            {
                session = new Session();
                sessions[sid] = session;
                return new { input_mode = "background", input_generation = session.Generation };
            }
            if (!sessions.TryGetValue(sid, out session) || session.Generation != p.Text("input_generation"))
                throw new Failure("invalid_session", "missing or retired session");
            switch (method)
            {
                case "stop_session":
                case "end_session":
                    session.Stop();
                    if (method == "end_session") sessions.Remove(sid);
                    return new { stopped = true };
                case "getCapabilities": return Capabilities();
                case "getHeldInputs": return session.Input.ListHeld();
                case "releaseHeldInputs": return new { released = session.Input.Release() };
                case "applicationIcons": return new Map();
            }
            try
            {
                DesktopAccess.RequireDesktop();
                if (p.Flag("useSystemInput"))
                    throw new Failure("unsupported", "requires background operation in a desktop session");
                if (method == "list_apps") return new { apps = session.Dispatch("listApps", p) };
                return session.Dispatch(method, p);
            }
            catch
            {
                session.Input.Release(true);
                throw;
            }
        }

        private static object Reject(Failure failure)
        {
            if (Incoming.WasDispatched) failure = failure.AfterDispatch();
            return new {
                code = -32000, message = failure.Message,
                data = new { kind = failure.Kind, server_api_version = Version }
            };
        }

        // Console streams are binary, never use stdout for diagnostics.
        [MTAThread]
        public static int Main(string[] args)
        {
            if (args.Length != 1 || args[0] != "--stdio") return 2;
            var json = new JavaScriptSerializer { MaxJsonLength = Limit, RecursionLimit = 64 };
            WindowFrame.EnablePixels();
            var utf8 = new UTF8Encoding(false, true);
            using (var server = new Program())
            using (var writer = new BinaryWriter(Console.OpenStandardOutput()))
            {
                var incoming = new Incoming();
                foreach (Map input in incoming.Requests())
                {
                    var reply = new Map { { "jsonrpc", "2.0" }, { "id", input["id"] } };
                    try { reply["result"] = server.Dispatch(input.Text("method"), (Map)input["params"]); }
                    catch (Failure failure) { reply["error"] = Reject(failure); }
                    // Native exceptions can include private window names or values. Never assert
                    // non-delivery when a provider fails during or after dispatch.
                    catch (Exception) { reply["error"] = Reject(new Failure("native_failure", "UI Automation failed")); }
                    byte[] data = utf8.GetBytes(json.Serialize(reply));
                    if (data.Length > Limit) return 2;
                    writer.Write(data.Length);
                    writer.Write(data);
                    writer.Flush();
                }
                return incoming.Status;
            }
        }
    }
}
