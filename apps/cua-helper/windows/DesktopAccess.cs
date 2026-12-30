using System;
using System.Diagnostics;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text;

namespace AgiStack.Cua
{
    internal sealed class Failure : Exception
    {
        public readonly string Kind;
        public Failure(string kind, string detail) : base(detail) { Kind = kind; }

        public Failure AfterDispatch()
        {
            // A desktop, window or geometry check can also fail partway through
            // a gesture. Never report that as safe to repeat from the start.
            if (Kind == "cancelled" || Kind == "native_failure" || Kind == "dispatch_failed") return this;
            return new Failure("native_failure", "Desktop operation interrupted. Verify the target before continuing.");
        }
    }

    // Read-only probes. Never switch desktops or request elevation.
    internal sealed class DesktopAccess
    {
        private const int WtsSessionInfoEx = 25, WtsActive = 0;
        private const int DesktopReadObjects = 1, UserObjectName = 2;
        private const int QueryLimitedInformation = 0x1000, TokenQuery = 8;
        private const int TokenUser = 1, TokenElevation = 20, TokenIntegrityLevel = 25;

        [DllImport("wtsapi32.dll", CharSet = CharSet.Unicode)]
        private static extern bool WTSQuerySessionInformation(IntPtr server, int sessionId, int info,
            out IntPtr buffer, out int bytes);
        [DllImport("wtsapi32.dll")] private static extern void WTSFreeMemory(IntPtr buffer);
        [DllImport("kernel32.dll")] private static extern uint GetCurrentThreadId();
        [DllImport("user32.dll")] private static extern IntPtr GetThreadDesktop(uint threadId);
        [DllImport("user32.dll")] private static extern IntPtr OpenInputDesktop(uint flags, bool inherit, int access);
        [DllImport("user32.dll")] private static extern bool CloseDesktop(IntPtr desktop);
        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern bool GetUserObjectInformation(IntPtr handle, int index, StringBuilder data,
            int size, out int required);
        [DllImport("kernel32.dll")] private static extern IntPtr OpenProcess(int access, bool inherit, int pid);
        [DllImport("kernel32.dll")] private static extern bool CloseHandle(IntPtr handle);
        [DllImport("advapi32.dll")] private static extern bool OpenProcessToken(IntPtr process, int access, out IntPtr token);
        [DllImport("advapi32.dll")] private static extern bool GetTokenInformation(IntPtr token, int info, IntPtr data,
            int size, out int length);
        [DllImport("advapi32.dll", EntryPoint = "GetTokenInformation")]
        private static extern bool GetTokenElevation(IntPtr token, int info, out uint flag, int size, out int length);
        [DllImport("advapi32.dll")] private static extern bool IsValidSid(IntPtr sid);
        [DllImport("advapi32.dll")] private static extern int GetLengthSid(IntPtr sid);
        [DllImport("advapi32.dll")] private static extern IntPtr GetSidSubAuthorityCount(IntPtr sid);
        [DllImport("advapi32.dll")] private static extern IntPtr GetSidSubAuthority(IntPtr sid, int index);

        public readonly bool? Locked;
        public readonly string Kind;
        public readonly string Guidance;
        public bool Available { get { return Kind == null; } }

        private DesktopAccess(bool? locked, string kind, string guidance)
        {
            Locked = locked;
            Kind = kind;
            Guidance = guidance;
        }

        internal static DesktopAccess Evaluate(bool interactive, bool active, bool? locked, bool inputDesktop)
        {
            if (!interactive || !active)
                return new DesktopAccess(locked, "desktop_unavailable",
                    "Sign in or reconnect to the same interactive Windows session, then recheck.");
            if (locked == true)
                return new DesktopAccess(true, "desktop_locked", "Unlock Windows, then recheck desktop access.");
            if (!locked.HasValue || !inputDesktop)
                return new DesktopAccess(locked, "desktop_unavailable",
                    "Finish any secure desktop prompt yourself, then return to your Windows desktop and recheck.");
            return new DesktopAccess(false, null, null);
        }

        private static string DesktopName(IntPtr handle)
        {
            var name = new StringBuilder(256);
            int length;
            return handle != IntPtr.Zero && GetUserObjectInformation(handle, UserObjectName, name,
                name.Capacity * 2, out length) ? name.ToString() : null;
        }

        private static bool OnInputDesktop()
        {
            var input = OpenInputDesktop(0, false, DesktopReadObjects);
            if (input == IntPtr.Zero) return false;
            try
            {
                var thread = GetThreadDesktop(GetCurrentThreadId());
                return String.Equals(DesktopName(input), "Default", StringComparison.OrdinalIgnoreCase) &&
                       String.Equals(DesktopName(thread), "Default", StringComparison.OrdinalIgnoreCase);
            }
            finally { CloseDesktop(input); }
        }

        internal static DesktopAccess Observe()
        {
            if (!Environment.UserInteractive) return Evaluate(false, false, null, false);
            int session;
            using (var process = Process.GetCurrentProcess()) session = process.SessionId;
            IntPtr data;
            int size;
            if (session == 0 || !WTSQuerySessionInformation(IntPtr.Zero, session, WtsSessionInfoEx, out data, out size))
                return Evaluate(true, false, null, false);
            try { return SessionInfo(session, data, size, OnInputDesktop); }
            finally { WTSFreeMemory(data); }
        }

        internal static DesktopAccess SessionInfo(int session, IntPtr data, int size, Func<bool> input)
        {
            // WTSINFOEXW has a DWORD level followed by an 8-byte-aligned union.
            // Read only the ID, connection state and lock flag of level 1.
            if (data == IntPtr.Zero || size < 20 || Marshal.ReadInt32(data) != 1 ||
                Marshal.ReadInt32(data, 8) != session) return Evaluate(true, false, null, false);
            bool active = Marshal.ReadInt32(data, 12) == WtsActive;
            int flags = Marshal.ReadInt32(data, 16);
            bool? locked = flags == 0 ? true : flags == 1 ? false : (bool?)null;
            return Evaluate(true, active, locked, active && locked == false && input());
        }

        internal static void RequireDesktop()
        {
            var status = Observe();
            if (!status.Available) throw new Failure(status.Kind, status.Guidance);
        }

        private sealed class Identity
        {
            internal byte[] User;
            internal int Integrity;
        }

        private static Identity ReadIdentity(int pid)
        {
            IntPtr process = OpenProcess(QueryLimitedInformation, false, pid);
            if (process == IntPtr.Zero) return null;
            IntPtr token = IntPtr.Zero, data = IntPtr.Zero;
            try
            {
                if (!OpenProcessToken(process, TokenQuery, out token)) return null;
                // TOKEN_USER and TOKEN_MANDATORY_LABEL each contain one SID_AND_ATTRIBUTES
                // plus a SID bounded by SECURITY_MAX_SID_SIZE (68 bytes).
                const int Size = 256;
                data = Marshal.AllocHGlobal(Size);
                int length;
                if (!GetTokenInformation(token, TokenUser, data, Size, out length)) return null;
                var sid = Marshal.ReadIntPtr(data);
                if (sid == IntPtr.Zero || !IsValidSid(sid)) return null;
                var user = new byte[GetLengthSid(sid)];
                Marshal.Copy(sid, user, 0, user.Length);
                if (!GetTokenInformation(token, TokenIntegrityLevel, data, Size, out length)) return null;
                var label = Marshal.ReadIntPtr(data);
                if (label == IntPtr.Zero || !IsValidSid(label)) return null;
                int count = Marshal.ReadByte(GetSidSubAuthorityCount(label));
                if (count < 1) return null;
                int integrity = Marshal.ReadInt32(GetSidSubAuthority(label, count - 1));
                return new Identity { User = user, Integrity = integrity };
            }
            finally
            {
                if (data != IntPtr.Zero) Marshal.FreeHGlobal(data);
                if (token != IntPtr.Zero) CloseHandle(token);
                CloseHandle(process);
            }
        }

        private static Identity Current()
        {
            using (var process = Process.GetCurrentProcess()) return ReadIdentity(process.Id);
        }

        internal static bool? Elevated()
        {
            // TOKEN_ELEVATION is one DWORD. Query the helper's own token
            // independently from the variable-length SID and integrity data.
            IntPtr token;
            using (var process = Process.GetCurrentProcess())
            {
                if (!OpenProcessToken(process.Handle, TokenQuery, out token)) return null;
            }
            try
            {
                uint flag;
                int length;
                if (!GetTokenElevation(token, TokenElevation, out flag, sizeof(uint), out length)
                    || length != sizeof(uint)) return null;
                return flag != 0;
            }
            finally { CloseHandle(token); }
        }

        internal static bool AllowsTarget(int? own, int? target, bool sameAccount)
        {
            return sameAccount && own.HasValue && target.HasValue && target.Value <= own.Value;
        }

        internal static Failure Denied()
        {
            return new Failure("target_access_denied",
                "Cannot verify access to this target. Choose a normal window running as the same Windows user, without elevation.");
        }

        internal static void RequireTarget(int pid)
        {
            var own = Current();
            var target = ReadIdentity(pid);
            if (own == null || target == null || !AllowsTarget(own.Integrity, target.Integrity,
                own.User.SequenceEqual(target.User))) throw Denied();
        }
    }
}
