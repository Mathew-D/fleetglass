//! ext-image-copy-capture session state and wl_shm buffer helpers.
//!
//! Mirrors podsight_pkg/umbriel.py's _CaptureSession: constraint events
//! accumulate until `done`, then a memfd-backed wl_shm buffer is created;
//! frames are requested one at a time via create_frame/attach/damage/capture.

use crate::protocols::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1;
use crate::protocols::ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1;
use crate::protocols::ext_image_capture_source_v1::ExtImageCaptureSourceV1;
use crate::protocols::ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1;
use crate::protocols::ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1;
use crate::protocols::ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1;
use crate::protocols::umbriel_capture_scale_v1::UmbrielCaptureScaleV1;
use std::time::Instant;
use std::os::fd::BorrowedFd;
use wayland_client::protocol::{wl_buffer, wl_shm, wl_shm_pool};
use wayland_client::{Dispatch, QueueHandle};

/// A memfd + mmap + wl_shm pool/buffer set, used for both capture buffers
/// (compositor writes frames) and display buffers (we write pixels).
pub struct ShmBuf {
    fd: i32,
    ptr: *mut libc::c_void,
    len: usize,
    _pool: wl_shm_pool::WlShmPool,
    pub buffer: wl_buffer::WlBuffer,
}

impl ShmBuf {
    pub fn pixels(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.len) }
    }
    pub fn pixels_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr as *mut u8, self.len) }
    }
    pub fn len(&self) -> usize {
        self.len
    }
}

impl ShmBuf {
    /// Send wl_buffer/wl_shm_pool destroy requests before the Rust drop
    /// (which only unmaps). Needed when respawning capture sessions.
    pub fn destroy_protocol(&mut self) {
        self.buffer.clone().destroy();
        self._pool.clone().destroy();
    }
}

impl Drop for ShmBuf {
    fn drop(&mut self) {
        // Release the protocol objects too; munmap alone leaks them
        // server-side until the client disconnects.
        self.destroy_protocol();
        unsafe {
            libc::munmap(self.ptr, self.len);
            libc::close(self.fd);
        }
    }
}

/// Allocate a w*h*4 shm buffer. `fmt` is a wl_shm format (0=ARGB8888,
/// 1=XRGB8888); memory order is always B,G,R,(A/X) little-endian.
pub fn make_shm_buf(
    shm: &wl_shm::WlShm,
    w: u32,
    h: u32,
    fmt: wl_shm::Format,
    qh: &QueueHandle<crate::ClientState>,
) -> Option<ShmBuf> {
    let stride = w as usize * 4;
    let len = stride * h as usize;
    let fd = unsafe { libc::memfd_create(b"fleetglass\0".as_ptr() as *const libc::c_char, 0) };
    if fd < 0 || unsafe { libc::ftruncate(fd, len as libc::off_t) } != 0 {
        return None;
    }
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        unsafe { libc::close(fd) };
        return None;
    }
    let pool = shm.create_pool(unsafe { BorrowedFd::borrow_raw(fd) }, len as i32, qh, ());
    let buffer = pool.create_buffer(
        0,
        w as i32,
        h as i32,
        stride as i32,
        fmt,
        qh,
        (),
    );
    Some(ShmBuf {
        fd,
        ptr,
        len,
        _pool: pool,
        buffer,
    })
}

/// Everything needed to tear down and recreate a capture session when the
/// thumbnail size (and therefore capture-scale) changes. buffer_size is
/// fixed at session creation, so a resize requires a fresh session.
#[derive(Clone)]
pub struct CaptureDeps {
    pub src_mgr: ExtForeignToplevelImageCaptureSourceManagerV1,
    pub cap_mgr: ExtImageCopyCaptureManagerV1,
    pub handle: ExtForeignToplevelHandleV1,
    pub scale_control: Option<UmbrielCaptureScaleV1>,
    pub window_w: f64,
}

pub fn capture_scale_factor(target_w: f64, window_w: f64) -> f64 {
    if window_w > 0.0 {
        (target_w / window_w).clamp(0.05, 0.5)
    } else {
        0.0
    }
}

/// Backing store for a capture buffer: CPU shm (readable pixels, GPU
/// readback on copy) or GPU dma-buf (no CPU access, zero-copy end to end).
pub enum BufStorage {
    Shm(ShmBuf),
    Dma(crate::gbm::DmaBuf),
}

impl BufStorage {
    pub fn buffer(&self) -> &wl_buffer::WlBuffer {
        match self {
            BufStorage::Shm(s) => &s.buffer,
            BufStorage::Dma(d) => &d.buffer,
        }
    }
    /// CPU pixel access for dedup/debug; None for dma-buf buffers.
    pub fn pixels(&self) -> Option<&[u8]> {
        match self {
            BufStorage::Shm(s) => Some(s.pixels()),
            BufStorage::Dma(_) => None,
        }
    }
    pub fn destroy_protocol(&mut self) {
        match self {
            BufStorage::Shm(s) => s.destroy_protocol(),
            BufStorage::Dma(d) => d.destroy_protocol(),
        }
    }
}

/// Rotation state for one capture buffer. The compositor writes frames
/// into Free/InFlight buffers; a Ready buffer holds a completed frame
/// awaiting present(); Attached means the surface is displaying it and
/// it must not be reused until wl_buffer.release arrives.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BufState {
    Free,
    InFlight,
    Ready,
    Attached,
}

pub struct CapBuf {
    pub storage: BufStorage,
    pub state: BufState,
    /// Regions where this buffer's content differs from the newest
    /// captured frame, accumulated from frame damage events since its
    /// last capture. Sent as the damage_buffer hint on reuse so the
    /// compositor can skip re-copying unchanged regions.
    pub accum: Vec<DamageRect>,
    /// This wl_buffer has completed at least one capture; until then the
    /// protocol requires declaring full-buffer damage.
    pub used: bool,
}

/// A damaged rectangle in buffer coordinates, accumulated from
/// ext_image_copy_capture_frame_v1.damage events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DamageRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Bounding box of a damage list; None when nothing (positive-area)
/// was damaged.
pub fn union_damage(rects: &[DamageRect]) -> Option<DamageRect> {
    let mut it = rects.iter().filter(|r| r.w > 0 && r.h > 0);
    let first = *it.next()?;
    let (mut x0, mut y0) = (first.x as i64, first.y as i64);
    let (mut x1, mut y1) = (first.x as i64 + first.w as i64, first.y as i64 + first.h as i64);
    for r in it {
        x0 = x0.min(r.x as i64);
        y0 = y0.min(r.y as i64);
        x1 = x1.max(r.x as i64 + r.w as i64);
        y1 = y1.max(r.y as i64 + r.h as i64);
    }
    Some(DamageRect {
        x: x0 as i32,
        y: y0 as i32,
        w: (x1 - x0) as i32,
        h: (y1 - y0) as i32,
    })
}

/// Keep accumulated damage bounded while conservatively covering all changes.
pub fn accumulate_damage(accum: &mut Vec<DamageRect>, damage: &[DamageRect], buffer_used: bool) {
    if !buffer_used {
        return;
    }
    if accum.len().saturating_add(damage.len()) > 16 {
        let union = match (union_damage(accum), union_damage(damage)) {
            (Some(a), Some(b)) => union_damage(&[a, b]),
            (a, b) => a.or(b),
        };
        accum.clear();
        if let Some(rect) = union {
            accum.push(rect);
        }
    } else {
        accum.extend_from_slice(damage);
    }
}

/// Drop rects that would trip invalid_buffer_damage (negative origin,
/// non-positive size) and clip them to the buffer bounds.
pub fn clamp_damage(rects: &[DamageRect], w: i32, h: i32) -> Vec<DamageRect> {
    rects
        .iter()
        .filter_map(|r| {
            let x0 = r.x.max(0);
            let y0 = r.y.max(0);
            let x1 = (r.x + r.w).min(w);
            let y1 = (r.y + r.h).min(h);
            (x1 > x0 && y1 > y0).then(|| DamageRect {
                x: x0,
                y: y0,
                w: x1 - x0,
                h: y1 - y0,
            })
        })
        .collect()
}

/// Damage to declare via frame.damage_buffer when capturing into a
/// buffer. None means "damage the whole buffer" (first capture of this
/// wl_buffer, or the compositor doesn't send damage events). Some(rects)
/// are sent individually; a lone 1x1 means nothing changed since this
/// buffer was last captured.
pub fn request_damage(
    buffer_used: bool,
    tracked: bool,
    accum: &[DamageRect],
    w: i32,
    h: i32,
) -> Option<Vec<DamageRect>> {
    if !tracked || !buffer_used {
        return None;
    }
    let rects = clamp_damage(accum, w, h);
    if rects.is_empty() {
        return Some(vec![DamageRect {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        }]);
    }
    // Beyond a handful of rects the union is cheaper to send and nearly
    // as precise.
    if rects.len() > 16 {
        return union_damage(&rects).map(|u| vec![u]);
    }
    Some(rects)
}

#[derive(Default)]
pub struct CaptureConstraints {
    pub buf_size: Option<(u32, u32)>,
    pub formats: Vec<wayland_client::WEnum<wl_shm::Format>>,
    pub dmabuf_device: Option<u64>,
    pub dmabuf_formats: Vec<(u32, Vec<u64>)>,
    pub done: bool,
}

impl CaptureConstraints {
    pub fn begin_event(&mut self) {
        if self.done {
            *self = Self::default();
        }
    }
}

/// Per-window capture session: protocol objects plus frame state.
pub struct Capture {
    pub deps: CaptureDeps,
    #[allow(dead_code)] // kept alive for the session's lifetime
    pub source: ExtImageCaptureSourceV1,
    pub session: ExtImageCopyCaptureSessionV1,
    /// Rotating capture buffers (allocated once constraints arrive).
    pub bufs: Vec<CapBuf>,
    pub buf_w: u32,
    pub buf_h: u32,
    pub constraints: CaptureConstraints,
    pub needs_reallocation: bool,
    pub stopped: bool,
    /// Frame state.
    pub pending: bool,
    /// When the in-flight frame was requested (latency measurement).
    pub req_at: Option<Instant>,
    pub pending_wait_logged: bool,
    pub ready: bool,
    pub failed: Option<String>,
    /// In-flight frame proxy (destroyed on respawn; events route by id).
    pub active_frame: Option<ExtImageCopyCaptureFrameV1>,
    /// Buffer index the in-flight frame is writing into.
    pub active_buf: usize,
    /// Buffer index holding the completed frame ready to present.
    pub ready_buf: usize,
    /// Damage rects the compositor reported for the in-flight frame
    /// (consumed by present_content). Only meaningful when
    /// damage_tracked; empty then means the frame is identical.
    pub frame_damage: Vec<DamageRect>,
    /// Set once any frame damage event arrives this session. Distinguishes
    /// "compositor tracks damage and this frame is clean" from "compositor
    /// never sends damage", where dma-buf frames must stay always-changed.
    pub damage_tracked: bool,
    /// GBM device backing the dma-buf capture buffers. Must outlive
    /// `bufs`: gbm_bo_destroy dereferences the device, so this field is
    /// declared last and drops after the buffers.
    pub gbm: Option<crate::gbm::Gbm>,
}

impl Capture {
    pub fn new(
        deps: CaptureDeps,
        source: ExtImageCaptureSourceV1,
        session: ExtImageCopyCaptureSessionV1,
    ) -> Self {
        Self {
            deps,
            source,
            session,
            bufs: Vec::new(),
            buf_w: 0,
            buf_h: 0,
            constraints: CaptureConstraints::default(),
            needs_reallocation: false,
            stopped: false,
            pending: false,
            req_at: None,
            pending_wait_logged: false,
            ready: false,
            failed: None,
            active_frame: None,
            active_buf: usize::MAX,
            ready_buf: usize::MAX,
            frame_damage: Vec::new(),
            damage_tracked: false,
            gbm: None,
        }
    }

    /// Queue one frame; returns the frame object so the caller can register
    /// it for ready/failed routing. None if a frame is in flight or no
    /// buffer exists yet.
    pub fn request_frame<D>(&mut self, qh: &QueueHandle<D>) -> Option<ExtImageCopyCaptureFrameV1>
    where
        D: Dispatch<ExtImageCopyCaptureFrameV1, ()> + 'static,
    {
        // Pick a buffer the compositor is not displaying. Attached buffers
        // only return to Free on wl_buffer.release, which gives natural
        // backpressure if the display side falls behind.
        let bi = self
            .bufs
            .iter()
            .position(|b| b.state == BufState::Free)?;
        if self.pending {
            return None;
        }
        self.pending = true;
        self.req_at = Some(Instant::now());
        self.pending_wait_logged = false;
        self.ready = false;
        self.failed = None;
        self.ready_buf = usize::MAX;
        self.frame_damage.clear();
        if std::env::var("PS_DEBUG").is_ok() {
            eprintln!("[req-frame] {}x{} buf#{bi}", self.buf_w, self.buf_h);
        }
        self.bufs[bi].state = BufState::InFlight;
        self.active_buf = bi;
        let frame: ExtImageCopyCaptureFrameV1 = self.session.create_frame(qh, ());
        frame.attach_buffer(self.bufs[bi].storage.buffer());
        // Damage hint: accumulated changes since this wl_buffer was last
        // captured let the compositor skip re-copying unchanged regions.
        // First capture of a buffer (or untracked damage) must declare
        // the whole buffer.
        let b = &self.bufs[bi];
        match request_damage(
            b.used,
            self.damage_tracked,
            &b.accum,
            self.buf_w as i32,
            self.buf_h as i32,
        ) {
            None => frame.damage_buffer(0, 0, self.buf_w as i32, self.buf_h as i32),
            Some(rects) => {
                for r in rects {
                    frame.damage_buffer(r.x, r.y, r.w, r.h);
                }
            }
        }
        frame.capture();
        self.active_frame = Some(frame.clone());
        Some(frame)
    }
}

/// Write the captured BGRA buffer to a PNG (debug/verification path).
pub fn save_png(buf: &ShmBuf, w: u32, h: u32, path: &std::path::Path) -> std::io::Result<()> {
    use std::fs::File;
    let px = buf.pixels();
    let stride = w as usize * 4;
    let file = File::create(path)?;
    let mut enc = png::Encoder::new(file, w, h);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header()?;
    let mut rgb = vec![0u8; w as usize * h as usize * 3];
    for y in 0..h as usize {
        let src = &px[y * stride..y * stride + stride];
        let row = &mut rgb[y * w as usize * 3..(y + 1) * w as usize * 3];
        for x in 0..w as usize {
            row[x * 3] = src[x * 4 + 2];
            row[x * 3 + 1] = src[x * 4 + 1];
            row[x * 3 + 2] = src[x * 4];
        }
    }
    writer.write_image_data(&rgb)?;
    Ok(writer.finish()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, w: i32, h: i32) -> DamageRect {
        DamageRect { x, y, w, h }
    }

    #[test]
    fn capture_scale_factor_stays_within_protocol_range() {
        assert_eq!(capture_scale_factor(320.0, 1280.0), 0.25);
        assert_eq!(capture_scale_factor(640.0, 1280.0), 0.5);
        assert_eq!(capture_scale_factor(16.0, 1280.0), 0.05);
    }

    #[test]
    fn capture_scale_factor_uses_output_scale_for_unknown_window_width() {
        assert_eq!(capture_scale_factor(320.0, 0.0), 0.0);
    }

    #[test]
    fn new_constraint_batch_discards_old_formats_and_device() {
        let mut constraints = CaptureConstraints {
            buf_size: Some((100, 50)),
            formats: vec![wayland_client::WEnum::Value(wl_shm::Format::Xrgb8888)],
            dmabuf_device: Some(1),
            dmabuf_formats: vec![(1, vec![0])],
            done: true,
        };
        constraints.begin_event();
        constraints.buf_size = Some((200, 100));
        constraints.begin_event();
        constraints.formats.push(wayland_client::WEnum::Value(wl_shm::Format::Argb8888));
        assert_eq!(constraints.buf_size, Some((200, 100)));
        assert_eq!(constraints.formats, vec![wayland_client::WEnum::Value(wl_shm::Format::Argb8888)]);
        assert_eq!(constraints.dmabuf_device, None);
        assert!(constraints.dmabuf_formats.is_empty());
        assert!(!constraints.done);
    }

    #[test]
    fn union_damage_empty_is_none() {
        assert_eq!(union_damage(&[]), None);
        // Zero/negative-area rects don't count as damage.
        assert_eq!(union_damage(&[r(0, 0, 0, 5), r(1, 1, 5, -2)]), None);
    }

    #[test]
    fn union_damage_single_rect() {
        assert_eq!(union_damage(&[r(3, 4, 10, 20)]), Some(r(3, 4, 10, 20)));
    }

    #[test]
    fn union_damage_overlapping_rects() {
        assert_eq!(
            union_damage(&[r(0, 0, 10, 10), r(5, 5, 10, 10)]),
            Some(r(0, 0, 15, 15))
        );
    }

    #[test]
    fn union_damage_disjoint_rects_bounding_box() {
        assert_eq!(
            union_damage(&[r(0, 0, 5, 5), r(20, 30, 5, 5)]),
            Some(r(0, 0, 25, 35))
        );
    }

    #[test]
    fn accumulated_damage_is_bounded_and_covers_all_changes() {
        let mut accum = Vec::new();
        for x in 0..1000 {
            accumulate_damage(&mut accum, &[r(x, 0, 1, 1)], true);
            assert!(accum.len() <= 16);
        }
        assert_eq!(union_damage(&accum), Some(r(0, 0, 1000, 1)));
        assert_eq!(
            request_damage(true, true, &accum, 1000, 1).map(|d| union_damage(&d)),
            Some(Some(r(0, 0, 1000, 1)))
        );
    }

    #[test]
    fn accumulated_damage_coalesces_large_batches() {
        let mut accum = vec![r(20, 10, 5, 5)];
        let damage: Vec<_> = (0..100).map(|x| r(x, 0, 1, 1)).collect();
        accumulate_damage(&mut accum, &damage, true);
        assert_eq!(accum, vec![r(0, 0, 100, 15)]);
        assert!(accum.capacity() < damage.len());
    }

    #[test]
    fn unused_buffer_skips_accumulation_until_first_capture() {
        let mut accum = Vec::new();
        for _ in 0..1000 {
            accumulate_damage(&mut accum, &[r(1, 2, 3, 4)], false);
        }
        assert!(accum.is_empty());
        assert_eq!(request_damage(false, true, &accum, 100, 100), None);

        accumulate_damage(&mut accum, &[r(1, 2, 3, 4)], true);
        assert_eq!(
            request_damage(true, true, &accum, 100, 100),
            Some(vec![r(1, 2, 3, 4)])
        );
    }

    #[test]
    fn clamp_damage_drops_invalid_and_clips() {
        // Negative origin and non-positive sizes would be a protocol
        // error; out-of-bounds rects are clipped instead.
        assert_eq!(
            clamp_damage(&[r(-5, 0, 10, 10), r(0, 0, 0, 5), r(90, 90, 50, 50)], 100, 100),
            vec![r(0, 0, 5, 10), r(90, 90, 10, 10)]
        );
        assert!(clamp_damage(&[r(200, 200, 10, 10)], 100, 100).is_empty());
    }

    #[test]
    fn request_damage_full_when_untracked_or_unused() {
        let accum = [r(0, 0, 10, 10)];
        // First capture of a wl_buffer must declare full damage.
        assert_eq!(request_damage(false, true, &accum, 100, 100), None);
        // Compositor that never sends damage -> client can't track either.
        assert_eq!(request_damage(true, false, &accum, 100, 100), None);
        assert_eq!(request_damage(false, false, &[], 100, 100), None);
    }

    #[test]
    fn request_damage_minimal_when_nothing_changed() {
        // Used buffer + tracked compositor + empty accum -> 1x1 hint.
        assert_eq!(
            request_damage(true, true, &[], 100, 100),
            Some(vec![r(0, 0, 1, 1)])
        );
        // Accum that clamps to nothing is the same case.
        assert_eq!(
            request_damage(true, true, &[r(500, 500, 10, 10)], 100, 100),
            Some(vec![r(0, 0, 1, 1)])
        );
    }

    #[test]
    fn request_damage_passes_rects_and_unions_large_sets() {
        let few = [r(0, 0, 10, 10), r(50, 50, 10, 10)];
        assert_eq!(
            request_damage(true, true, &few, 100, 100),
            Some(vec![r(0, 0, 10, 10), r(50, 50, 10, 10)])
        );
        // >16 rects collapse to their bounding box.
        let many: Vec<DamageRect> = (0..20).map(|i| r(i * 2, 0, 1, 1)).collect();
        assert_eq!(
            request_damage(true, true, &many, 100, 100),
            Some(vec![r(0, 0, 39, 1)])
        );
    }
}
