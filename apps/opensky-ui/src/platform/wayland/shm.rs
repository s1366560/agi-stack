//! Double-buffered `wl_shm` memfd pool for premultiplied ARGB8888 Wayland
//! layer surfaces.

use std::fs::File;
use std::os::fd::{AsFd, FromRawFd};
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tiny_skia::Pixmap;
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_shm::{Format, WlShm};
use wayland_client::QueueHandle;

use super::WaylandState;

struct ShmSlot {
    buffer: WlBuffer,
    released: Arc<AtomicBool>,
    offset: u64,
}

/// Double-buffered `wl_shm` pixel pool backed by a private `MFD_CLOEXEC` memfd.
pub struct ShmDoubleBuffer {
    file: File,
    slots: [ShmSlot; 2],
    pub width: u32,
    pub height: u32,
    staging: Vec<u8>,
}

impl ShmDoubleBuffer {
    pub fn create(
        shm: &WlShm,
        qh: &QueueHandle<WaylandState>,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        let w = width.max(1);
        let h = height.max(1);
        let frame_bytes = w
            .checked_mul(h)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| "wl_shm dimensions overflow".to_owned())?;
        let total_bytes = frame_bytes
            .checked_mul(2)
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| "wl_shm pool exceeds i32::MAX".to_owned())?;

        // SAFETY: passing a static NUL-terminated ASCII name to `memfd_create`
        // returns a fresh owned fd or -1 on error.
        let fd = unsafe { libc::memfd_create(c"opensky-ui-shm".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(format!(
                "memfd_create failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `fd` is newly created and owned exclusively by `file`.
        let file = unsafe { File::from_raw_fd(fd) };
        file.set_len(total_bytes as u64)
            .map_err(|e| format!("wl_shm ftruncate failed: {e}"))?;

        let pool = shm.create_pool(file.as_fd(), total_bytes, qh, ());
        let stride = (w * 4) as i32;
        let slots = [0_i32, frame_bytes as i32].map(|offset| {
            let released = Arc::new(AtomicBool::new(true));
            let buffer = pool.create_buffer(
                offset,
                w as i32,
                h as i32,
                stride,
                Format::Argb8888,
                qh,
                Arc::clone(&released),
            );
            ShmSlot {
                buffer,
                released,
                offset: offset as u64,
            }
        });
        pool.destroy();

        Ok(Self {
            file,
            slots,
            width: w,
            height: h,
            staging: vec![0_u8; frame_bytes as usize],
        })
    }

    /// Writes premultiplied `tiny-skia` RGBA pixels as native-endian ARGB8888
    /// into the next free compositor slot and returns its [`WlBuffer`].
    pub fn upload(&mut self, pixmap: &Pixmap) -> Result<Option<&WlBuffer>, String> {
        if pixmap.width() != self.width || pixmap.height() != self.height {
            return Err("wl_shm upload dimensions mismatch".into());
        }
        let Some(slot) = self
            .slots
            .iter_mut()
            .find(|s| s.released.load(Ordering::Acquire))
        else {
            return Ok(None);
        };

        for (&[r, g, b, a], dst) in pixmap
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .zip(self.staging.as_chunks_mut::<4>().0.iter_mut())
        {
            // Wayland Format::Argb8888 is native-endian 0xAARRGGBB premultiplied.
            let word = u32::from_be_bytes([a, r, g, b]);
            *dst = word.to_ne_bytes();
        }

        self.file
            .write_all_at(&self.staging, slot.offset)
            .map_err(|e| format!("wl_shm write_all_at failed: {e}"))?;
        slot.released.store(false, Ordering::Release);
        Ok(Some(&slot.buffer))
    }
}

impl Drop for ShmDoubleBuffer {
    fn drop(&mut self) {
        for slot in &self.slots {
            slot.buffer.destroy();
        }
    }
}
