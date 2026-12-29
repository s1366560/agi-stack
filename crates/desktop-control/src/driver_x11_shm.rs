//! Sealed `memfd_create` `MIT-SHM` 1.2 segment management and cross-platform
//! RGBA frame dimensioning / PNG-JPEG encoding for the Linux X11 capture engine.

use std::io::Cursor;

use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ColorType, ImageEncoder as _, ImageFormat as ImgFormat, RgbaImage};

/// Computes aspect-preserving target dimensions bounded by `max_width`.
pub fn compute_scaled_dimensions(src_w: u32, src_h: u32, max_width: Option<u32>) -> (u32, u32) {
    let Some(limit) = max_width.filter(|&w| w > 0 && w < src_w) else {
        return (src_w, src_h);
    };
    let scaled_h = ((u64::from(src_h) * u64::from(limit)) / u64::from(src_w.max(1)))
        .max(1)
        .min(u64::from(src_h)) as u32;
    (limit, scaled_h)
}

/// Encodes an [`RgbaImage`] to PNG or JPEG bytes and returns `(mime_type, bytes)`.
pub fn encode_rgba_frame(
    img: &RgbaImage,
    format: Option<&str>,
) -> Result<(String, Vec<u8>), String> {
    let use_jpeg = matches!(
        format.map(str::to_ascii_lowercase).as_deref(),
        Some("jpeg" | "jpg")
    );
    let mut out = Cursor::new(Vec::new());
    if use_jpeg {
        let rgb = image::DynamicImage::ImageRgba8(img.clone()).to_rgb8();
        rgb.write_to(&mut out, ImgFormat::Jpeg)
            .map_err(|e| format!("failed to encode X11 JPEG frame: {e}"))?;
        Ok(("image/jpeg".into(), out.into_inner()))
    } else {
        let encoder =
            PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::NoFilter);
        encoder
            .write_image(
                img.as_raw(),
                img.width(),
                img.height(),
                ColorType::Rgba8.into(),
            )
            .map_err(|e| format!("failed to encode X11 PNG frame: {e}"))?;
        Ok(("image/png".into(), out.into_inner()))
    }
}

#[cfg(target_os = "linux")]
pub use linux_shm::create_sealed_shm_memfd;
#[cfg(target_os = "linux")]
pub(super) use linux_shm::{ShmReadError, ShmSegment};

#[cfg(target_os = "linux")]
mod linux_shm {
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::ptr::NonNull;
    use std::sync::Arc;

    use x11rb::connection::Connection as _;
    use x11rb::errors::ReplyError;
    use x11rb::protocol::shm::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::{self, Drawable, ImageFormat};
    use x11rb::protocol::ErrorKind;
    use x11rb::rust_connection::RustConnection;

    use crate::driver_x11::composite::IntRect;

    /// Creates a `MFD_CLOEXEC` anonymous shared-memory file sealed against
    /// shrink/grow (leaving writes open for the X server's `ShmGetImage`).
    pub fn create_sealed_shm_memfd(bytes: u32) -> io::Result<File> {
        let fd = unsafe {
            libc::memfd_create(
                c"agistack-x11-shm".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { File::from_raw_fd(fd) };
        file.set_len(u64::from(bytes))?;
        if unsafe {
            libc::fcntl(
                fd,
                libc::F_ADD_SEALS,
                libc::F_SEAL_SHRINK | libc::F_SEAL_GROW,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(file)
    }

    pub(crate) enum ShmReadError {
        Mismatch,
        Transport,
    }

    pub(crate) struct ShmSegment {
        attachment: shm::SegWrapper<Arc<RustConnection>>,
        address: NonNull<u8>,
        pub(crate) bytes: usize,
    }

    // SAFETY: The read-only mapping is owned exclusively by `ShmSegment` and
    // synchronized behind the capture engine mutex across readback operations.
    unsafe impl Send for ShmSegment {}

    impl Drop for ShmSegment {
        fn drop(&mut self) {
            unsafe {
                libc::munmap(self.address.as_ptr().cast(), self.bytes);
            }
        }
    }

    impl ShmSegment {
        pub(crate) fn create(conn: &Arc<RustConnection>, bytes: u32) -> Result<Self, String> {
            let file =
                create_sealed_shm_memfd(bytes).map_err(|e| format!("memfd_create failed: {e}"))?;
            let id = conn
                .generate_id()
                .map_err(|e| format!("generate_id failed: {e}"))?;
            let cloned = file
                .try_clone()
                .map_err(|e| format!("memfd clone failed: {e}"))?;
            conn.shm_attach_fd(id, OwnedFd::from(cloned), false)
                .map_err(|e| format!("shm_attach_fd send failed: {e}"))?
                .check()
                .map_err(|e| format!("shm_attach_fd rejected: {e}"))?;
            let attachment = shm::SegWrapper::for_seg(Arc::clone(conn), id);
            let len = usize::try_from(bytes).map_err(|_| "SHM byte length overflow")?;
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(format!("mmap failed: {}", io::Error::last_os_error()));
            }
            let Some(address) = NonNull::new(ptr.cast()) else {
                unsafe {
                    libc::munmap(ptr, len);
                }
                return Err("null SHM mmap pointer".into());
            };
            Ok(Self {
                attachment,
                address,
                bytes: len,
            })
        }

        pub(crate) fn read(
            &mut self,
            conn: &RustConnection,
            drawable: Drawable,
            bounds: IntRect,
            format: xproto::Format,
        ) -> Result<&[u8], ShmReadError> {
            let x = i16::try_from(bounds.x).map_err(|_| ShmReadError::Mismatch)?;
            let y = i16::try_from(bounds.y).map_err(|_| ShmReadError::Mismatch)?;
            let w = u16::try_from(bounds.width).map_err(|_| ShmReadError::Mismatch)?;
            let h = u16::try_from(bounds.height).map_err(|_| ShmReadError::Mismatch)?;
            let reply = conn
                .shm_get_image(
                    drawable,
                    x,
                    y,
                    w,
                    h,
                    !0,
                    ImageFormat::Z_PIXMAP.into(),
                    self.attachment.seg(),
                    0,
                )
                .map_err(|_| ShmReadError::Transport)?
                .reply()
                .map_err(|e| match e {
                    ReplyError::X11Error(ref xerr)
                        if matches!(
                            xerr.error_kind,
                            ErrorKind::Match | ErrorKind::Drawable | ErrorKind::Window
                        ) =>
                    {
                        ShmReadError::Mismatch
                    }
                    _ => ShmReadError::Transport,
                })?;
            let pad = u64::from(format.scanline_pad);
            let stride = (u64::from(bounds.width) * u64::from(format.bits_per_pixel)).div_ceil(pad)
                * (pad / 8);
            if reply.depth != format.depth
                || reply.size as usize > self.bytes
                || u64::from(reply.size) != stride * u64::from(bounds.height)
            {
                return Err(ShmReadError::Mismatch);
            }
            Ok(unsafe { std::slice::from_raw_parts(self.address.as_ptr(), reply.size as usize) })
        }
    }
}
