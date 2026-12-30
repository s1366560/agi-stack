using System;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Drawing.Imaging;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.WindowsRuntime;
using Windows.Foundation;
using Windows.Graphics.Capture;
using Windows.Graphics.DirectX;
using Windows.Graphics.DirectX.Direct3D11;
using Windows.Graphics.Imaging;

namespace AgiStack.Cua
{
    // Windows.Graphics.Capture is bound to one vetted top-level HWND. Never use
    // monitor capture, desktop DCs or PrintWindow as a fallback.
    internal static class WindowCapture
    {
        [ComImport, Guid("3628E81B-3CAC-4C60-B7F4-23CE0E0C3356"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
        private interface IGraphicsCaptureItemInterop
        {
            [PreserveSig] int CreateForWindow(IntPtr window, ref Guid iid, out IntPtr item);
        }

        [ComImport, Guid("905A0FEF-BC53-11DF-8C49-001E4FC686DA"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
        private interface IBufferByteAccess
        {
            [PreserveSig] int Buffer(out IntPtr data);
        }

        [DllImport("d3d11.dll")]
        private static extern int D3D11CreateDevice(IntPtr adapter, int driver, IntPtr software,
            uint flags, IntPtr levels, uint count, uint sdk, out IntPtr device,
            IntPtr selected, IntPtr context);
        [DllImport("d3d11.dll")]
        private static extern int CreateDirect3D11DeviceFromDXGIDevice(IntPtr dxgi, out IntPtr device);

        private static IDirect3DDevice Device()
        {
            IntPtr d3d = IntPtr.Zero, dxgi = IntPtr.Zero, device = IntPtr.Zero;
            try
            {
                const int Hardware = 1, Warp = 5, BgraSupport = 32, SdkVersion = 7;
                int status = D3D11CreateDevice(IntPtr.Zero, Hardware, IntPtr.Zero,
                    BgraSupport, IntPtr.Zero, 0, SdkVersion, out d3d, IntPtr.Zero, IntPtr.Zero);
                // A virtual desktop can lack a hardware D3D driver. WARP supplies
                // the frame pool device only. WGC still captures the exact HWND.
                if (status == unchecked((int)0x887A0004)) // DXGI_ERROR_UNSUPPORTED
                {
                    if (d3d != IntPtr.Zero) Marshal.Release(d3d);
                    d3d = IntPtr.Zero;
                    status = D3D11CreateDevice(IntPtr.Zero, Warp, IntPtr.Zero,
                        BgraSupport, IntPtr.Zero, 0, SdkVersion, out d3d, IntPtr.Zero, IntPtr.Zero);
                }
                Marshal.ThrowExceptionForHR(status);
                var iid = new Guid("54EC77FA-1377-44E6-8C32-88FD5F44C84C"); // IDXGIDevice
                Marshal.ThrowExceptionForHR(Marshal.QueryInterface(d3d, ref iid, out dxgi));
                Marshal.ThrowExceptionForHR(CreateDirect3D11DeviceFromDXGIDevice(dxgi, out device));
                return (IDirect3DDevice)Marshal.GetObjectForIUnknown(device);
            }
            finally
            {
                if (device != IntPtr.Zero) Marshal.Release(device);
                if (dxgi != IntPtr.Zero) Marshal.Release(dxgi);
                if (d3d != IntPtr.Zero) Marshal.Release(d3d);
            }
        }

        private static IGraphicsCaptureItemInterop Factory()
        {
            return (IGraphicsCaptureItemInterop)WindowsRuntimeMarshal.GetActivationFactory(typeof(GraphicsCaptureItem));
        }

        private static GraphicsCaptureItem ForWindow(IntPtr hwnd)
        {
            var iid = new Guid("79C3F95B-31F7-4EC2-A464-632EF5D30760"); // IGraphicsCaptureItem
            IntPtr item;
            Marshal.ThrowExceptionForHR(Factory().CreateForWindow(hwnd, ref iid, out item));
            try { return (GraphicsCaptureItem)Marshal.GetObjectForIUnknown(item); }
            finally { Marshal.Release(item); }
        }

        private static bool SupportsApi()
        {
            try { return WindowFrame.Pixels && GraphicsCaptureSession.IsSupported() &&
                Windows.Foundation.Metadata.ApiInformation.IsPropertyPresent(
                    "Windows.Graphics.Capture.GraphicsCaptureSession", "IsCursorCaptureEnabled") &&
                Factory() != null; }
            catch (Exception) { return false; }
        }

        public static bool Supported
        {
            get
            {
                // Connecting or disconnecting a remote session can change D3D availability.
                if (!SupportsApi()) return false;
                try { using (var device = Device()) return device != null; }
                catch (Exception) { return false; }
            }
        }

        public static object Take(WindowFrame window)
        {
            if (!SupportsApi()) throw new Failure("unsupported", "window capture is unavailable");
            window.Guard();
            try
            {
                var item = ForWindow(window.Root);
                var size = item.Size;
                if (size.Width != window.Bounds.Width || size.Height != window.Bounds.Height)
                    throw WindowFrame.Invalid();
                using (var device = Device())
                using (var pool = Direct3D11CaptureFramePool.CreateFreeThreaded(device,
                    DirectXPixelFormat.B8G8R8A8UIntNormalized, 1, size))
                using (var capture = pool.CreateCaptureSession(item))
                {
                    capture.IsCursorCaptureEnabled = false;
                    window.Verify();
                    DesktopAccess.RequireDesktop();
                    capture.StartCapture();
                    Incoming.RecordDispatch();
                    var clock = Stopwatch.StartNew();
                    while (clock.ElapsedMilliseconds < 2500)
                    {
                        using (var frame = pool.TryGetNextFrame())
                        {
                            if (frame == null) { Incoming.Pause(12); continue; }
                            if (frame.ContentSize.Width != size.Width || frame.ContentSize.Height != size.Height)
                                throw WindowFrame.Invalid();
                            object result = Copy(frame.Surface, window, clock);
                            window.Guard();
                            DesktopAccess.RequireDesktop();
                            return result;
                        }
                    }
                }
                throw new Failure("capture_failed", "no frame received for this window");
            }
            catch (Failure) { throw; }
            catch (Exception) { throw new Failure("capture_failed", "window capture unavailable"); }
        }

        private static object Copy(IDirect3DSurface surface, WindowFrame frame, Stopwatch clock)
        {
            var operation = SoftwareBitmap.CreateCopyFromSurfaceAsync(surface);
            try
            {
                while (operation.Status == AsyncStatus.Started)
                {
                    if (clock.ElapsedMilliseconds >= 3000)
                    {
                        operation.Cancel();
                        throw new Failure("capture_failed", "window capture timed out");
                    }
                    Incoming.Pause(5);
                }
                using (var bitmap = operation.GetResults())
                {
                    if (bitmap.PixelWidth != frame.Bounds.Width || bitmap.PixelHeight != frame.Bounds.Height ||
                        bitmap.BitmapPixelFormat != BitmapPixelFormat.Bgra8) throw WindowFrame.Invalid();
                    int stride = checked(4 * bitmap.PixelWidth);
                    uint length = (uint)checked(stride * bitmap.PixelHeight);
                    var buffer = new Windows.Storage.Streams.Buffer(length) { Length = length };
                    bitmap.CopyToBuffer(buffer);
                    if (buffer.Length != length) throw WindowFrame.Invalid();
                    IntPtr data;
                    Marshal.ThrowExceptionForHR(((IBufferByteAccess)(object)buffer).Buffer(out data));
                    using (var source = new Bitmap(bitmap.PixelWidth, bitmap.PixelHeight, stride,
                        PixelFormat.Format32bppArgb, data))
                    using (var scaled = new Bitmap(frame.Width, frame.Height, PixelFormat.Format24bppRgb))
                    {
                        using (var graphics = Graphics.FromImage(scaled))
                        {
                            graphics.InterpolationMode = InterpolationMode.HighQualityBicubic;
                            graphics.DrawImage(source, new Rectangle(0, 0, frame.Width, frame.Height));
                        }
                        GC.KeepAlive(buffer);
                        return Encode(scaled);
                    }
                }
            }
            finally { operation.Close(); }
        }

        private static object Encode(Bitmap image)
        {
            var jpeg = ImageCodecInfo.GetImageEncoders().Single(c => c.FormatID == ImageFormat.Jpeg.Guid);
            foreach (long quality in new long[] { 82, 56, 32, 16 })
            {
                using (var settings = new EncoderParameters(1))
                using (var stream = new MemoryStream())
                {
                    settings.Param[0] = new EncoderParameter(Encoder.Quality, quality);
                    image.Save(stream, jpeg, settings);
                    if (stream.Length <= 45 * 1024)
                        return new { width = image.Width, height = image.Height, mimeType = "image/jpeg",
                            dataUrl = "data:image/jpeg;base64," + Convert.ToBase64String(stream.ToArray()) };
                }
            }
            throw new Failure("screenshot_too_large", "image exceeds the inline output limit");
        }
    }
}
