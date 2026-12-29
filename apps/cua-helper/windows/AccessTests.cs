// Policy cases run without locking a user's desktop or elevating a test process.
using System;
using System.Runtime.InteropServices;

namespace AgiStack.Cua
{
    internal static class AccessTests
    {
        private static void Check(bool value, string name)
        {
            if (!value) throw new InvalidOperationException("Windows preflight: " + name);
        }

        private static void SessionInfo()
        {
            const int Session = 7, Size = 20;
            var packet = Marshal.AllocHGlobal(Size);
            int probes = 0;
            Func<bool> input = delegate { probes++; return true; };
            try
            {
                Marshal.WriteInt32(packet, 0, 1); // WTSINFOEX level
                Marshal.WriteInt32(packet, 8, Session);
                Marshal.WriteInt32(packet, 12, 0); // WTSActive
                Marshal.WriteInt32(packet, 16, 1); // WTS_SESSIONSTATE_UNLOCK
                Check(DesktopAccess.SessionInfo(Session, packet, Size, input).Available, "WTS active");
                Check(!DesktopAccess.SessionInfo(Session, packet, Size - 1, input).Available, "short WTS reply");
                Check(!DesktopAccess.SessionInfo(Session + 1, packet, Size, input).Available, "wrong WTS session");
                Marshal.WriteInt32(packet, 16, 0);
                Check(DesktopAccess.SessionInfo(Session, packet, Size, input).Kind == "desktop_locked", "WTS locked");
                Marshal.WriteInt32(packet, 16, -1);
                Check(!DesktopAccess.SessionInfo(Session, packet, Size, input).Available, "unknown WTS lock flag");
                Marshal.WriteInt32(packet, 16, 1);
                Marshal.WriteInt32(packet, 12, 4);
                Check(!DesktopAccess.SessionInfo(Session, packet, Size, input).Available, "WTS disconnected");
                Check(probes == 1, "no input desktop query for blocked sessions");
            }
            finally { Marshal.FreeHGlobal(packet); }
        }

        public static int Main()
        {
            SessionInfo();
            var usable = DesktopAccess.Evaluate(true, true, false, true);
            Check(usable.Available && usable.Locked == false, "interactive desktop");
            Check(!DesktopAccess.Evaluate(false, true, false, true).Available, "service context");
            Check(!DesktopAccess.Evaluate(true, false, false, true).Available, "disconnected session");
            Check(!DesktopAccess.Evaluate(true, true, null, true).Available, "unknown lock state");
            var secure = DesktopAccess.Evaluate(true, true, false, false);
            Check(!secure.Available && secure.Kind == "desktop_unavailable" && secure.Locked == false,
                  "protected input desktop");
            var locked = DesktopAccess.Evaluate(true, true, true, false);
            Check(locked.Kind == "desktop_locked" && locked.Locked == true, "lock screen");
            Check(DesktopAccess.AllowsTarget(8192, 8192, true), "equal integrity");
            Check(DesktopAccess.AllowsTarget(8192, 4096, true), "lower integrity");
            Check(!DesktopAccess.AllowsTarget(8192, 12288, true), "higher integrity");
            Check(!DesktopAccess.AllowsTarget(8192, null, true), "unknown integrity");
            Check(!DesktopAccess.AllowsTarget(8192, 8192, false), "different account");
            Check(DesktopAccess.Denied().Kind == "target_access_denied", "target access code");
            Check(new Failure("desktop_locked", "").AfterDispatch().Kind == "native_failure", "mid-input lock");
            Check(new Failure("stale_window", "").AfterDispatch().Kind == "native_failure", "mid-input window change");
            Check(new Failure("cancelled", "").AfterDispatch().Kind == "cancelled", "cancelled gesture");
            Console.WriteLine("Windows desktop and target access policy passed.");
            return 0;
        }
    }
}
