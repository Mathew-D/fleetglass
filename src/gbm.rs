//! Minimal libgbm FFI for allocating dma-buf buffers for capture frames.
//!
//! Umbriel advertises zwp_linux_dmabuf_v1 and reports (via the capture
//! session's dmabuf_device/dmabuf_format events) which DRM device and
//! format/modifier pairs it accepts. Rendering into a dma-buf keeps the
//! whole capture path on the GPU: no wl_shm readback stall, no CPU->GPU
//! re-upload when the surface displays the buffer.

use std::ffi::c_void;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::RawFd;
use wayland_client::protocol::wl_buffer;
use wayland_client::QueueHandle;

#[allow(non_camel_case_types)]
type gbm_device = c_void;
#[allow(non_camel_case_types)]
type gbm_bo = c_void;

#[link(name = "gbm")]
extern "C" {
    fn gbm_create_device(fd: RawFd) -> *mut gbm_device;
    fn gbm_device_destroy(dev: *mut gbm_device);
    fn gbm_bo_create_with_modifiers2(
        dev: *mut gbm_device,
        width: u32,
        height: u32,
        format: u32,
        modifiers: *const u64,
        count: u32,
        flags: u32,
    ) -> *mut gbm_bo;
    fn gbm_bo_get_fd(bo: *mut gbm_bo) -> RawFd;
    fn gbm_bo_get_stride(bo: *mut gbm_bo) -> u32;
    fn gbm_bo_get_offset(bo: *mut gbm_bo, plane: u32) -> u32;
    fn gbm_bo_get_modifier(bo: *mut gbm_bo) -> u64;
    fn gbm_bo_destroy(bo: *mut gbm_bo);
}

/// DRM format fourccs we accept for capture buffers. Anything else falls
/// back to the wl_shm path.
pub const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258; // 'XR24'
pub const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241; // 'AR24'

/// Find the /dev/dri node whose st_rdev matches the dev_t Umbriel sent.
/// Render nodes sort first: dumb-buffer allocation is the well-trodden path.
fn drm_node_for_dev(dev: u64) -> Option<String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir("/dev/dri") {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.starts_with("renderD") || n.starts_with("card") {
                candidates.push(format!("/dev/dri/{n}"));
            }
        }
    }
    candidates.sort_by_key(|p| if p.contains("renderD") { 0 } else { 1 });
    for path in candidates {
        if let Ok(md) = fs::metadata(&path) {
            if md.rdev() == dev {
                return Some(path);
            }
        }
    }
    None
}

/// A GBM device opened on the node Umbriel requires.
pub struct Gbm {
    dev: *mut gbm_device,
    /// dev_t this device was opened for, so the owner can detect a
    /// dmabuf_device constraint change and reopen.
    pub dev_t: u64,
}

impl Gbm {
    /// Open the DRM node identified by the dmabuf_device dev_t. Returns
    /// None if the node is missing or gbm refuses it.
    pub fn for_dev_t(dev: u64) -> Option<Gbm> {
        let path = drm_node_for_dev(dev)?;
        let cpath = std::ffi::CString::new(path).ok()?;
        let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let gdev = unsafe { gbm_create_device(fd) };
        unsafe { libc::close(fd) };
        if gdev.is_null() {
            return None;
        }
        Some(Gbm { dev: gdev, dev_t: dev })
    }

    /// Allocate a dma-buf of w*h in `format`, letting GBM pick among
    /// `modifiers`. Returns the parts plus the modifier actually chosen.
    pub fn alloc(
        &self,
        w: u32,
        h: u32,
        format: u32,
        modifiers: &[u64],
    ) -> Option<DmaBufParts> {
        if modifiers.is_empty() {
            return None;
        }
        // Prefer LINEAR (0): universally renderable and readable; tiled
        // modifiers can fail begin_buffer_pass on some driver paths. Fall
        // back to the compositor's full list if linear is unavailable.
        for mods in [&[0u64][..], modifiers] {
            let bo = unsafe {
                gbm_bo_create_with_modifiers2(
                    self.dev,
                    w,
                    h,
                    format,
                    mods.as_ptr(),
                    mods.len() as u32,
                    // GBM_BO_USE_RENDERING: Umbriel renders capture frames
                    // into this buffer; without the usage flag the bo
                    // cannot be a render target and copy_buffer fails.
                    1 << 2,
                )
            };
            if bo.is_null() {
                continue;
            }
            let fd = unsafe { gbm_bo_get_fd(bo) };
            if fd < 0 {
                unsafe { gbm_bo_destroy(bo) };
                continue;
            }
            return Some(DmaBufParts {
                bo,
                fd,
                stride: unsafe { gbm_bo_get_stride(bo) } as usize,
                offset: unsafe { gbm_bo_get_offset(bo, 0) } as usize,
                modifier: unsafe { gbm_bo_get_modifier(bo) },
                format,
            });
        }
        None
    }
}

impl Drop for Gbm {
    fn drop(&mut self) {
        unsafe { gbm_device_destroy(self.dev) };
    }
}

/// Raw allocation result; consumed by `into_buffer`.
pub struct DmaBufParts {
    bo: *mut gbm_bo,
    fd: RawFd,
    stride: usize,
    offset: usize,
    modifier: u64,
    format: u32,
}

impl DmaBufParts {
    /// Wrap GBM parts in a wl_buffer via linux-dmabuf buffer params.
    /// Single-plane formats only (XRGB8888/ARGB8888 always are).
    #[allow(clippy::too_many_arguments)]
    pub fn into_buffer<D>(
        self,
        w: u32,
        h: u32,
        dmabuf: &crate::protocols::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        qh: &QueueHandle<D>,
    ) -> DmaBuf
    where
        D: wayland_client::Dispatch<
                crate::protocols::zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
                (),
            > + wayland_client::Dispatch<wl_buffer::WlBuffer, ()>
            + 'static,
    {
        let params = dmabuf.create_params(qh, ());
        params.add(
            unsafe { std::os::fd::BorrowedFd::borrow_raw(self.fd) },
            0,
            self.offset as u32,
            self.stride as u32,
            (self.modifier >> 32) as u32,
            self.modifier as u32,
        );
        let buffer = params.create_immed(
            w as i32,
            h as i32,
            self.format,
            crate::protocols::zwp_linux_buffer_params_v1::Flags::empty(),
            qh,
            (),
        );
        params.destroy();
        DmaBuf {
            buffer,
            bo: self.bo,
            fd: self.fd,
        }
    }
}

/// GPU buffer + its wl_buffer protocol object.
pub struct DmaBuf {
    pub buffer: wl_buffer::WlBuffer,
    bo: *mut gbm_bo,
    fd: RawFd,
}

impl DmaBuf {
    /// Send wl_buffer.destroy; the bo/fd are released on Drop.
    pub fn destroy_protocol(&mut self) {
        self.buffer.clone().destroy();
    }
}

impl Drop for DmaBuf {
    fn drop(&mut self) {
        unsafe {
            gbm_bo_destroy(self.bo);
            libc::close(self.fd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    /// dev_t of the first render node, if this machine has a GPU.
    /// Tests skip (not fail) on headless CI.
    fn gpu_dev_t() -> Option<u64> {
        let mut names: Vec<String> = fs::read_dir("/dev/dri")
            .ok()?
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("renderD"))
            .collect();
        names.sort();
        for n in names {
            if let Ok(md) = fs::metadata(format!("/dev/dri/{n}")) {
                return Some(md.rdev());
            }
        }
        None
    }

    #[test]
    fn drm_node_roundtrip() {
        let Some(dev) = gpu_dev_t() else { return };
        assert!(drm_node_for_dev(dev).is_some());
        assert!(drm_node_for_dev(u64::MAX).is_none());
    }

    /// The ordering Capture relies on: BOs are destroyed while their
    /// GBM device is still alive, and the device is destroyed last.
    /// Regressing this (device dropped first) segfaults in
    /// gbm_bo_destroy — the window-close crash this guards.
    #[test]
    fn bo_destroys_with_live_device() {
        let Some(dev) = gpu_dev_t() else { return };
        let Some(g) = Gbm::for_dev_t(dev) else { return };
        let Some(parts) = g.alloc(64, 64, DRM_FORMAT_XRGB8888, &[0]) else {
            return; // linear modifier unavailable on this driver
        };
        assert!(parts.fd >= 0);
        assert!(parts.stride >= 64 * 4);
        // DmaBufParts has no Drop; free the BO exactly like DmaBuf::drop
        // does, while `g` is still in scope.
        unsafe {
            gbm_bo_destroy(parts.bo);
            libc::close(parts.fd);
        }
        // `g` drops here, after the BO — the order that must hold.
    }
}
