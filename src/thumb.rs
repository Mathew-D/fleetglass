//! Thumbnail overlay window: layer-shell surface, composited frame buffer,
//! drag/snapping and hover-zoom state. Wayland object creation lives in
//! main.rs; this module owns pixel compositing and input math.

use crate::capture::{accumulate_damage, union_damage, Capture, DamageRect, ShmBuf};
use crate::protocols::wp_viewport::WpViewport;
use crate::protocols::zwlr_layer_surface_v1::ZwlrLayerSurfaceV1;
use std::sync::OnceLock;
use std::time::Instant;
use wayland_client::protocol::{wl_compositor, wl_region, wl_shm, wl_surface};

pub const THUMB_W: i32 = 200;
pub const THUMB_H: i32 = 120;
pub const ZOOM: f64 = 1.25;
pub const SNAP_DIST: f64 = 12.0;

// ---------------------------------------------------------------------------
// Font (for the name label strip)
// ---------------------------------------------------------------------------

fn font() -> Option<&'static fontdue::Font> {
    static FONT: OnceLock<Option<fontdue::Font>> = OnceLock::new();
    FONT.get_or_init(|| {
        // Fontconfig first: on NixOS fonts live in /nix/store and are only
        // reachable through fc-match/fc-list, not fixed paths.
        for spec in ["DejaVu Sans:style=Bold", "DejaVu Sans"] {
            if let Ok(out) = std::process::Command::new("fc-match")
                .args(["-f", "%{file}", spec])
                .output()
            {
                let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !path.is_empty() {
                    if let Ok(data) = std::fs::read(&path) {
                        if let Ok(f) = fontdue::Font::from_bytes(data, fontdue::FontSettings::default()) {
                            return Some(f);
                        }
                    }
                }
            }
        }
        let mut paths: Vec<std::path::PathBuf> = [
            "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ]
        .iter()
        .map(std::path::PathBuf::from)
        .collect();
        for root in [
            "/run/current-system/sw/share/fonts",
            "/usr/local/share/fonts",
            "/usr/share/fonts",
        ] {
            for name in ["DejaVuSans-Bold.ttf", "DejaVuSans.ttf"] {
                let dir = std::path::Path::new(root);
                paths.push(dir.join("truetype").join(name));
                paths.push(dir.join(name));
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            for root in [".nix-profile/share/fonts", ".local/share/fonts"] {
                for name in ["DejaVuSans-Bold.ttf", "DejaVuSans.ttf"] {
                    let dir = std::path::Path::new(&home).join(root);
                    paths.push(dir.join("truetype").join(name));
                    paths.push(dir.join(name));
                }
            }
        }
        for path in paths {
            if let Ok(data) = std::fs::read(&path) {
                if let Ok(f) = fontdue::Font::from_bytes(data, fontdue::FontSettings::default()) {
                    return Some(f);
                }
            }
        }
        None
    })
    .as_ref()
}

// ---------------------------------------------------------------------------
// Pixel helpers — all buffers are BGRA (B,G,R,A bytes, little-endian ARGB8888)
// ---------------------------------------------------------------------------

fn px(buf: &mut [u8], stride: usize, x: i32, y: i32) -> Option<&mut [u8; 4]> {
    if x < 0 || y < 0 {
        return None;
    }
    let i = y as usize * stride + x as usize * 4;
    buf.get_mut(i..i + 4)?.try_into().ok()
}

fn fill_rect(buf: &mut [u8], stride: usize, w: i32, h: i32, x: i32, y: i32, rw: i32, rh: i32, color: [u8; 4]) {
    for yy in y.max(0)..(y + rh).min(h) {
        for xx in x.max(0)..(x + rw).min(w) {
            if let Some(p) = px(buf, stride, xx, yy) {
                *p = color;
            }
        }
    }
}

fn stroke_rect(buf: &mut [u8], stride: usize, w: i32, h: i32, t: i32, color: [u8; 4]) {
    fill_rect(buf, stride, w, h, 0, 0, w, t, color);
    fill_rect(buf, stride, w, h, 0, h - t, w, t, color);
    fill_rect(buf, stride, w, h, 0, 0, t, h, color);
    fill_rect(buf, stride, w, h, w - t, 0, t, h, color);
}

fn clear_chrome(buf: &mut [u8], hidden: bool, paused: bool) {
    buf.fill(0);
    if paused && !hidden {
        for p in buf.chunks_exact_mut(4) {
            p[3] = 120;
        }
    }
}

/// Pre-rendered name label: a translucent dark pill with the character name,
/// matching the Python overlay's CSS label. Rendered once per title/scale and
/// alpha-blended onto each frame instead of re-rasterizing glyphs at 10fps.
pub struct Label {
    pub pixels: Vec<u8>, // BGRA, tightly packed w*h*4
    pub w: i32,
    pub h: i32,
}

fn render_label(title: &str, scale: i32) -> Option<Label> {
    let f = font()?;
    let text = shorten_title(title);
    if text.is_empty() {
        return None;
    }
    let size = 11.0 * scale as f32;
    // Rasterize each glyph once; keep metrics+bitmaps for the draw pass.
    let mut glyphs = Vec::with_capacity(text.len());
    let mut text_w = 0.0f32;
    for ch in text.chars() {
        let (m, b) = f.rasterize(ch, size);
        text_w += m.advance_width;
        glyphs.push((m, b));
    }
    if text_w <= 0.0 {
        return None;
    }
    let pad_x = 8.0 * scale as f32;
    let pill_h = (18.0 * scale as f32).round() as i32;
    let pill_w = (text_w + pad_x * 2.0).round() as i32 + 2;
    let mut buf = vec![0u8; (pill_w * pill_h * 4) as usize];
    // Pill background rgba(0,0,0,0.7).
    for p in buf.chunks_exact_mut(4) {
        p[3] = 178;
    }
    // Baseline chosen so the glyph block is vertically centered in the pill.
    let baseline = (pill_h as f32 + size) * 0.5;
    let stride = pill_w as usize;
    let mut cx = pad_x;
    for (m, bitmap) in &glyphs {
        if m.width == 0 || bitmap.is_empty() {
            cx += m.advance_width;
            continue;
        }
        // fontdue Metrics::ymin is the offset of the bitmap's BOTTOM edge from
        // the baseline (negative below it), so top = baseline - ymin - height.
        let ox = cx + m.xmin as f32;
        let oy = baseline - m.ymin as f32 - m.height as f32;
        for (by, row) in bitmap.chunks(m.width).enumerate() {
            for (bx, &cov) in row.iter().enumerate() {
                if cov == 0 {
                    continue;
                }
                let tx = ox as i32 + bx as i32;
                let ty = oy as i32 + by as i32;
                if tx < 0 || ty < 0 || tx >= pill_w || ty >= pill_h {
                    continue;
                }
                let i = (ty as usize * stride + tx as usize) * 4;
                let a = cov as u32; // coverage is already 0-255
                let inv = 255 - a;
                // White text over the pill background.
                for c in 0..3 {
                    buf[i + c] = ((255 * a + buf[i + c] as u32 * inv) / 255) as u8;
                }
                buf[i + 3] = 255;
            }
        }
        cx += m.advance_width;
    }
    Some(Label { pixels: buf, w: pill_w, h: pill_h })
}

/// Alpha-blend a rendered Label onto the display buffer (source-over).
fn blend_label(dst: &mut [u8], stride: usize, w: i32, h: i32, x: i32, y: i32, label: &Label) {
    let lw = label.w as usize;
    for ly in 0..label.h {
        let dy = y + ly;
        if dy < 0 || dy >= h {
            continue;
        }
        for lx in 0..label.w {
            let dx = x + lx;
            if dx < 0 || dx >= w {
                continue;
            }
            let si = (ly as usize * lw + lx as usize) * 4;
            let a = label.pixels[si + 3] as u32;
            if a == 0 {
                continue;
            }
            let di = dy as usize * stride + dx as usize * 4;
            let inv = 255 - a;
            for c in 0..3 {
                dst[di + c] = ((label.pixels[si + c] as u32 * a + dst[di + c] as u32 * inv) / 255) as u8;
            }
            dst[di + 3] = 255;
        }
    }
}

/// Render the bottom hotkey strip: full-width translucent dark bar with
/// centered bold-ish #7dd3fc text (matches the Python layer-shell helper's
/// HOTKEY bar). Returns a Label sized disp_w x bar_h.
fn render_hotkey_bar(text: &str, disp_w: i32, scale: i32) -> Option<Label> {
    let f = font()?;
    let size = 11.0 * scale as f32;
    let bar_h = (17.0 * scale as f32).round() as i32;
    let mut glyphs = Vec::with_capacity(text.len());
    let mut text_w = 0.0f32;
    for ch in text.chars() {
        let (m, b) = f.rasterize(ch, size);
        text_w += m.advance_width;
        glyphs.push((m, b));
    }
    if text_w <= 0.0 || disp_w <= 0 {
        return None;
    }
    let w = disp_w as usize;
    let mut buf = vec![0u8; w * bar_h as usize * 4];
    // Bar background rgba(0,0,0,0.78).
    for p in buf.chunks_exact_mut(4) {
        p[3] = 199;
    }
    let baseline = (bar_h as f32 + size) * 0.5;
    let mut cx = (disp_w as f32 - text_w) * 0.5;
    for (m, bitmap) in &glyphs {
        if m.width == 0 || bitmap.is_empty() {
            cx += m.advance_width;
            continue;
        }
        let ox = cx + m.xmin as f32;
        let oy = baseline - m.ymin as f32 - m.height as f32;
        for (by, row) in bitmap.chunks(m.width).enumerate() {
            for (bx, &cov) in row.iter().enumerate() {
                if cov == 0 {
                    continue;
                }
                let tx = ox as i32 + bx as i32;
                let ty = oy as i32 + by as i32;
                if tx < 0 || ty < 0 || tx >= disp_w || ty >= bar_h {
                    continue;
                }
                let i = (ty as usize * w + tx as usize) * 4;
                let a = cov as u32;
                let inv = 255 - a;
                // #7dd3fc text (BGRA) over the bar background.
                for (c, fg) in [0xfcu8, 0xd3, 0x7d].iter().enumerate() {
                    buf[i + c] = ((*fg as u32 * a + buf[i + c] as u32 * inv) / 255) as u8;
                }
                buf[i + 3] = 255;
            }
        }
        cx += m.advance_width;
    }
    Some(Label { pixels: buf, w: disp_w, h: bar_h })
}

// ---------------------------------------------------------------------------
// Thumb state
// ---------------------------------------------------------------------------

pub struct Drag {
    pub active: bool,
    pub dist: f64,
    /// Raw (unsnapped) drag position in layout coords. Snapping is applied
    /// only to the displayed position; quantizing the accumulator itself
    /// freezes the drag (see CLAUDE.md hard-won lessons).
    pub rx: f64,
    pub ry: f64,
}

pub struct Thumb {
    pub window_id: String,
    pub title: String,
    /// Index into Settings::slot_positions this thumb claimed at spawn.
    /// The thumb owns the slot until it is removed; sync_positions writes
    /// live coords back to it, so saved spots persist regardless of which
    /// client occupies them.
    pub pos_slot: usize,
    pub x: f64,
    pub y: f64,
    pub w: i32,
    pub h: i32,
    pub base_w: i32,
    pub base_h: i32,
    pub pinned: bool,
    pub minimized: bool,
    pub active: bool,
    pub hover: bool,
    /// Chrome surface: border + label + all pointer input. Commits only
    /// when its (rarely changing) pixels change.
    pub surface: wl_surface::WlSurface,
    pub surface_id: wayland_client::backend::ObjectId,
    pub layer: ZwlrLayerSurfaceV1,
    pub layer_id: wayland_client::backend::ObjectId,
    pub mapped: bool,
    /// Content surface: displays the capture shm buffer directly through a
    /// wp_viewport (zero-copy; the compositor scales on GPU). Sits on the
    /// Top layer under the Overlay chrome, has an empty input region.
    pub content_surface: wl_surface::WlSurface,
    pub content_layer: ZwlrLayerSurfaceV1,
    pub content_layer_id: wayland_client::backend::ObjectId,
    pub content_mapped: bool,
    pub content_viewport: Option<WpViewport>,
    /// Image rect inside the thumb box, in logical coords (letterboxed to
    /// the capture buffer's aspect by wp_viewport).
    pub img_x: i32,
    pub img_y: i32,
    pub img_w: i32,
    pub img_h: i32,
    /// Visual key of the last committed chrome frame; update_chrome()
    /// rebuilds+commits only when this changes.
    pub chrome_key: Option<(bool, bool, bool, bool, i32, i32, i32)>,
    /// Set when capture buffer dims first arrive; the tick loop then
    /// letterboxes the content viewport to the real aspect.
    pub img_dirty: bool,
    pub buf_scale: i32,
    pub display: Option<ShmBuf>,
    pub disp_w: i32,
    pub disp_h: i32,
    pub out_origin: (i32, i32),
    pub out_size: (i32, i32),
    pub capture: Option<Capture>,
    pub drag: Option<Drag>,
    pub pointer_in: bool,
    pub present_logged: bool,
    pub border_color: [u8; 4],
    /// Whether to draw the character-name label (show_overlay setting).
    pub show_label: bool,
    /// Hotkey badge text ("Ctrl+Alt+3") or empty; drawn as a bottom strip.
    pub hotkey: String,
    pub hotkey_label: Option<Label>,
    pub hotkey_key: String,
    pub label: Option<Label>,
    pub label_key: String,
    /// "Hidden" = transparent buffers + empty input region attached; the
    /// surfaces stay mapped so no configure/ack cycle is needed to restore.
    pub hidden: bool,
    /// "Paused" = frozen thumbnail (no capture requests); chrome dims the
    /// content and draws a PAUSED pill so the state is visible.
    pub paused: bool,
    /// All-zero shm buffer attached to the content surface while hidden.
    /// attach(NULL) would unmap the surface, and wlroots' layer_surface_reset
    /// wipes the configure list -> in-flight acks die with "wrong configure
    /// serial". A real (tiny, transparent) buffer keeps it mapped.
    pub hide_buf: Option<ShmBuf>,
    /// Empty wl_region making the hidden surface click-through.
    pub input_region: Option<wl_region::WlRegion>,
    /// Screen-sized wl_region armed during drag so the surface keeps
    /// pointer focus (and therefore motion/button events) everywhere.
    pub drag_region: Option<wl_region::WlRegion>,
    /// Adaptive capture rate (ported from the Python helper): consecutive
    /// identical frames grow this streak, which stretches the request
    /// stride toward ~2fps; any changed frame resets it.
    pub unchanged_streak: u32,
    /// Next eligible capture-request time; per-thumb deadlines stagger
    /// captures across the interval instead of batching them.
    pub next_req: Instant,
    /// Per-thumb PRNG state for request jitter (xorshift64).
    pub jitter_state: u64,
    /// Pixels of the last presented frame, for change detection.
    pub last_frame: Option<Vec<u8>>,
    /// Index of the last capture buffer attached to the content surface.
    pub last_presented_buf: Option<usize>,
    /// The content surface needs a full redraw after hiding or reallocation.
    pub content_needs_refresh: bool,
    /// Restore the previous buffer after showing, even if capture is paused.
    pub content_restore_pending: bool,

}

impl Thumb {
    /// Letterbox the capture buffer's aspect inside the thumb box and push
    /// the result to the content surface's viewport + layer margins.
    pub fn layout_img(&mut self) {
        let (bw, bh) = self
            .capture
            .as_ref()
            .map(|c| (c.buf_w as f64, c.buf_h as f64))
            .unwrap_or((0.0, 0.0));
        if bw > 0.0 && bh > 0.0 && self.w > 0 && self.h > 0 {
            let s = (self.w as f64 / bw).min(self.h as f64 / bh);
            self.img_w = (bw * s).round().max(1.0) as i32;
            self.img_h = (bh * s).round().max(1.0) as i32;
            self.img_x = ((self.w - self.img_w) / 2).max(0);
            self.img_y = ((self.h - self.img_h) / 2).max(0);
        } else {
            self.img_w = self.w;
            self.img_h = self.h;
            self.img_x = 0;
            self.img_y = 0;
        }
    }

    /// Attach the newest completed capture buffer to the content surface.
    /// Zero-copy: the compositor renders captures straight into the buffer
    /// the screen displays; wp_viewport does the scaling on GPU.
    pub fn present_content(&mut self) {
        let ready = match &self.capture {
            Some(c) if c.ready && c.ready_buf != usize::MAX => c.ready_buf,
            _ => return,
        };
        let cap = self.capture.as_mut().unwrap();
        let damage = std::mem::take(&mut cap.frame_damage);

        // Fold this frame's damage into the other buffers' accumulators:
        // they are now staler by these rects, while the just-captured
        // buffer is current again. request_frame() replays each buffer's
        // accum as its damage_buffer hint on the next reuse.
        if cap.damage_tracked {
            for (j, b) in cap.bufs.iter_mut().enumerate() {
                if j == ready {
                    b.accum.clear();
                    b.used = true;
                } else {
                    accumulate_damage(&mut b.accum, &damage, b.used);
                }
            }
        }
        let buf = &cap.bufs[ready];

        // Change detection. shm buffers are compared by pixels (XRGB
        // alpha is undefined, so only color channels count). dma-buf
        // buffers have no CPU access, so the compositor's damage events
        // are the only signal — but only once we've seen the compositor
        // actually send them (damage_tracked); otherwise every frame
        // counts as changed, as before.
        let px = buf.storage.pixels();
        let changed = frame_changed(
            px,
            self.last_frame.as_deref(),
            &damage,
            cap.damage_tracked,
        );
        if changed {
            self.unchanged_streak = 0;
        } else {
            self.unchanged_streak += 1;
        }
        if changed {
            if let Some(px) = px {
                // Snapshot only on change: an unchanged frame's pixels
                // already equal last_frame, so the copy would be wasted.
                let n = cap.buf_w as usize * cap.buf_h as usize * 4;
                if let Some(slice) = px.get(..n) {
                    let dst = self.last_frame.get_or_insert_with(Vec::new);
                    dst.clear();
                    dst.extend_from_slice(slice);
                }
            }
        }

        if !self.present_logged {
            self.present_logged = true;
            eprintln!("[present] {} {}x{} buf={}x{}", self.window_id, self.disp_w, self.disp_h, cap.buf_w, cap.buf_h);
            if let Ok(dir) = std::env::var("PS_DUMP") {
                if let crate::capture::BufStorage::Shm(shm) = &buf.storage {
                    let path = format!("{}/thumb-{}.png", dir, self.window_id);
                    let _ = crate::capture::save_png(shm, cap.buf_w, cap.buf_h, std::path::Path::new(&path));
                }
            }
        }
        if should_present_content(self.hidden, self.content_needs_refresh, changed)
            && std::env::var("PS_NO_PRESENT").is_err()
        {
            self.content_surface
                .attach(Some(buf.storage.buffer()), 0, 0);
            // Damage only the region the compositor says changed; fall
            // back to full-buffer damage when it doesn't track damage
            // or pixel diffing found changes it didn't report.
            let (bw, bh) = (cap.buf_w as i32, cap.buf_h as i32);
            match if self.content_needs_refresh { None } else { present_damage(&damage, bw, bh) } {
                Some((x, y, w, h)) => self.content_surface.damage_buffer(x, y, w, h),
                None => self.content_surface.damage_buffer(0, 0, bw, bh),
            }
            self.content_surface.commit();
            cap.bufs[ready].state = crate::capture::BufState::Attached;
            self.last_presented_buf = Some(ready);
            self.content_needs_refresh = false;
            self.content_restore_pending = false;
        } else {
            // Unchanged (or debug-suppressed): the buffer goes straight
            // back to the capture pool without touching the screen.
            cap.bufs[ready].state = crate::capture::BufState::Free;
        }
        cap.pending = false;
        cap.ready = false;
        cap.ready_buf = usize::MAX;
        cap.active_buf = usize::MAX;
    }

    /// Rebuild + commit the chrome buffer (border + label) when its visual
    /// state changes. Runs every tick; the key compare makes steady-state
    /// cost a few integer compares per thumbnail.
    pub fn update_chrome(&mut self, shm: &wl_shm::WlShm, qh: &wayland_client::QueueHandle<crate::ClientState>) {
        let key = (self.active, self.hidden, self.paused, self.show_label, self.disp_w, self.disp_h, self.buf_scale);
        if self.chrome_key == Some(key) {
            return;
        }
        let (pw, ph) = (self.disp_w as usize, self.disp_h as usize);
        if pw == 0 || ph == 0 {
            return;
        }
        // (Re)allocate the chrome buffer at the current pixel size.
        let want_len = pw * ph * 4;
        let have = self.display.as_ref().map(|d| d.len()).unwrap_or(0);
        if have != want_len {
            match make_display_buf(shm, self.disp_w as u32, self.disp_h as u32, self.buf_scale, qh) {
                Some(d) => self.display = Some(d),
                None => return,
            }
        }
        let Some(display) = &mut self.display else { return };
        clear_chrome(display.pixels_mut(), self.hidden, self.paused);
        if !self.hidden {
            let stride = pw * 4;
            // Every thumbnail gets a subtle frame (matches the Python
            // helper's rgba(60,60,60,0.5) border) so edges are visible
            // for snap alignment; the active thumb gets the bright one.
            let t = (2 * self.buf_scale) as i32;
            stroke_rect(display.pixels_mut(), stride, self.disp_w, self.disp_h, t, [60, 60, 60, 128]);
            if self.active {
                let t = (4 * self.buf_scale) as i32;
                stroke_rect(display.pixels_mut(), stride, self.disp_w, self.disp_h, t, self.border_color);
            }
            let lkey = format!("{}@{}", self.title, self.buf_scale);
            if self.label_key != lkey {
                self.label = render_label(&self.title, self.buf_scale);
                self.label_key = lkey;
            }
            if self.show_label {
            if let Some(label) = &self.label {
                let stride = pw * 4;
                let lx = (self.disp_w - label.w) / 2;
                let ly = 3 * self.buf_scale;
                blend_label(display.pixels_mut(), stride, self.disp_w, self.disp_h, lx, ly, label);
            }
            }
            if !self.hotkey.is_empty() {
                let hkey = format!("{}@{}x{}@{}", self.hotkey, self.disp_w, self.disp_h, self.buf_scale);
                if self.hotkey_key != hkey {
                    self.hotkey_label = render_hotkey_bar(&self.hotkey, self.disp_w, self.buf_scale);
                    self.hotkey_key = hkey;
                }
                if let Some(bar) = &self.hotkey_label {
                    let stride = pw * 4;
                    blend_label(display.pixels_mut(), stride, self.disp_w, self.disp_h, 0, self.disp_h - bar.h, bar);
                }
            }
            if self.paused {
                // Centered PAUSED pill over the dimmed frame.
                if let Some(pill) = render_label("PAUSED", self.buf_scale) {
                    let stride = pw * 4;
                    let px = (self.disp_w - pill.w) / 2;
                    let py = (self.disp_h - pill.h) / 2;
                    blend_label(display.pixels_mut(), stride, self.disp_w, self.disp_h, px, py, &pill);
                }
            }
        }
        // Attach once the surface has been configured+acked; only then is
        // the visual state considered committed (unmapped surfaces retry
        // on the next tick).
        if self.mapped {
            if let Some(d) = &self.display {
                self.surface.attach(Some(&d.buffer), 0, 0);
                self.surface.damage_buffer(0, 0, self.disp_w, self.disp_h);
                self.surface.commit();
                self.chrome_key = Some(key);
            }
        }
    }

    /// Reconfigure layer surface size (zoom). Reallocates the chrome
    /// buffer and re-letterboxes the content viewport.
    pub fn set_size(&mut self, w: i32, h: i32, qh: &wayland_client::QueueHandle<crate::ClientState>, shm: &wl_shm::WlShm) {
        self.w = w;
        self.h = h;
        self.disp_w = w * self.buf_scale;
        self.disp_h = h * self.buf_scale;
        self.display = make_display_buf(shm, self.disp_w as u32, self.disp_h as u32, self.buf_scale, qh);
        self.layout_img();
        if let Some(vp) = &self.content_viewport {
            vp.set_destination(self.img_w, self.img_h);
        }
        self.content_layer.set_size(self.img_w as u32, self.img_h as u32);
        self.chrome_key = None; // force chrome rebuild at new size
        self.img_dirty = false;
        self.layer.set_size(w as u32, h as u32);
        self.commit_pos();
    }

    /// Update position: set margins relative to bound output and commit.
    /// Clamped to the output rect so thumbnails can't be dragged or nudged
    /// off-screen where they become unreachable (port of the Python
    /// helper's set_pos clamp).
    pub fn set_pos(&mut self, x: f64, y: f64) {
        let max_x = self.out_origin.0 as f64 + (self.out_size.0 - self.w).max(0) as f64;
        let max_y = self.out_origin.1 as f64 + (self.out_size.1 - self.h).max(0) as f64;
        self.x = x.clamp(self.out_origin.0 as f64, max_x);
        self.y = y.clamp(self.out_origin.1 as f64, max_y);
        self.commit_pos();
    }

    /// Give this surface a screen-sized input region so it keeps pointer
    /// focus for the whole drag, even when the cursor leaves its pixels.
    /// Must be paired with disarm_drag_input on release.
    pub fn arm_drag_input(
        &mut self,
        compositor: &wl_compositor::WlCompositor,
        qh: &wayland_client::QueueHandle<crate::ClientState>,
    ) {
        if self.drag_region.is_none() {
            let r = compositor.create_region(qh, ());
            // Surface-local coords; huge enough to cover any cursor position.
            r.add(-100000, -100000, 200000, 200000);
            self.drag_region = Some(r);
        }
        if let Some(r) = &self.drag_region {
            self.surface.set_input_region(Some(r));
            self.surface.commit();
        }
    }

    /// Restore the default (surface-bounds) input region after a drag.
    pub fn disarm_drag_input(&mut self) {
        if self.drag_region.is_some() || self.hidden {
            // hidden surfaces keep their empty region; otherwise reset to
            // the default infinite/bounds region.
            if !self.hidden {
                self.surface.set_input_region(None);
                self.surface.commit();
            }
        }
    }

    /// Hide (transparent buffer + empty input region) or re-show the surface.
    /// The surface stays mapped the whole time, so wlroots never resets its
    /// configured state — attach(NULL) would, and re-attaching a buffer
    /// before the next configure is a protocol error.
    pub fn set_hidden(
        &mut self,
        hidden: bool,
        shm: &wl_shm::WlShm,
        compositor: &wl_compositor::WlCompositor,
        qh: &wayland_client::QueueHandle<crate::ClientState>,
    ) {
        if self.hidden == hidden {
            return;
        }
        self.hidden = hidden;
        if hidden {
            self.content_needs_refresh = true;
            self.content_restore_pending = true;
            if self.input_region.is_none() {
                self.input_region = Some(compositor.create_region(qh, ()));
            }
            if let Some(r) = &self.input_region {
                self.surface.set_input_region(Some(r));
            }
            self.surface.commit();
            // Content surface: swap to a tiny transparent buffer so no
            // stale frame shows through the transparent chrome. Must be a
            // real buffer: attach(NULL) unmaps the surface and wlroots
            // resets (wipes) its configure list, killing in-flight acks.
            if self.content_mapped {
                if self.hide_buf.is_none() {
                    self.hide_buf = make_display_buf(shm, 16, 16, 1, qh);
                }
                if let Some(hb) = &self.hide_buf {
                    self.content_surface.attach(Some(&hb.buffer), 0, 0);
                    // Without damage the compositor keeps the old frame's
                    // pixels on screen after the swap.
                    self.content_surface.damage_buffer(0, 0, 16, 16);
                    // Collapse the surface too: the geometry change forces
                    // the compositor to repaint the area it covered.
                    if let Some(vp) = &self.content_viewport {
                        vp.set_destination(1, 1);
                    }
                    self.content_layer.set_size(1, 1);
                    self.content_surface.commit();
                }
            }
        } else {
            if self.content_mapped {
                if let Some(vp) = &self.content_viewport {
                    vp.set_destination(self.img_w, self.img_h);
                }
                self.content_layer.set_size(self.img_w as u32, self.img_h as u32);
                self.content_surface.commit();
            }
            self.surface.set_input_region(None);
            self.surface.commit();
        }
    }

    pub fn restore_content(&mut self) {
        if self.hidden || !self.content_restore_pending || std::env::var("PS_NO_PRESENT").is_ok() {
            return;
        }
        let (Some(cap), Some(idx)) = (&mut self.capture, self.last_presented_buf) else {
            return;
        };
        if cap.ready {
            return;
        }
        let Some(buf) = cap.bufs.get_mut(idx) else { return };
        if buf.state != crate::capture::BufState::Free {
            return;
        }
        self.content_surface.attach(Some(buf.storage.buffer()), 0, 0);
        self.content_surface.damage_buffer(0, 0, cap.buf_w as i32, cap.buf_h as i32);
        self.content_surface.commit();
        buf.state = crate::capture::BufState::Attached;
        self.content_restore_pending = false;
        crate::debug_log(format_args!("[content] restored previous buffer"));
    }

    pub fn commit_pos(&self) {
        let lx = (self.x as i32 - self.out_origin.0)
            .clamp(0, (self.out_size.0 - self.w).max(0));
        let ly = (self.y as i32 - self.out_origin.1)
            .clamp(0, (self.out_size.1 - self.h).max(0));
        // anchor top|left: margin.top=ly, margin.left=lx
        self.layer.set_margin(ly, 0, 0, lx);
        self.surface.commit();
        // Content surface tracks the same position plus the letterbox
        // offset, at the image rect's size.
        self.content_layer.set_margin(ly + self.img_y, 0, 0, lx + self.img_x);
        self.content_surface.commit();
    }

    /// Magnet snap candidate evaluation (port of the GTK helper logic).
    /// Returns snapped (x, y) given sibling rects and own size.
    pub fn snap_pos(w: i32, h: i32, nx: f64, ny: f64, rects: &[(f64, f64, f64, f64)], grid: i32, edge: bool) -> (f64, f64) {
        let mut nx = nx;
        let mut ny = ny;
        if grid > 0 {
            nx = (nx / grid as f64).round() * grid as f64;
            ny = (ny / grid as f64).round() * grid as f64;
        }
        if edge {
            let mw = w as f64;
            let mh = h as f64;
            let d = SNAP_DIST;
            let mut bx: Option<(f64, f64)> = None;
            let mut by: Option<(f64, f64)> = None;
            for &(ox, oy, ow, oh) in rects {
                let v_overlap = !(ny + mh < oy || ny > oy + oh);
                let h_overlap = !(nx + mw < ox || nx > ox + ow);
                for cand in [ox, ox + ow - mw] {
                    let dd = (nx - cand).abs();
                    if dd <= d && bx.map_or(true, |b| dd < b.0) {
                        bx = Some((dd, cand));
                    }
                }
                if v_overlap {
                    for cand in [ox + ow, ox - mw] {
                        let dd = (nx - cand).abs();
                        if dd <= d && bx.map_or(true, |b| dd < b.0) {
                            bx = Some((dd, cand));
                        }
                    }
                }
                for cand in [oy, oy + oh - mh] {
                    let dd = (ny - cand).abs();
                    if dd <= d && by.map_or(true, |b| dd < b.0) {
                        by = Some((dd, cand));
                    }
                }
                if h_overlap {
                    for cand in [oy + oh, oy - mh] {
                        let dd = (ny - cand).abs();
                        if dd <= d && by.map_or(true, |b| dd < b.0) {
                            by = Some((dd, cand));
                        }
                    }
                }
            }
            if let Some((_, c)) = bx {
                nx = c;
            }
            if let Some((_, c)) = by {
                ny = c;
            }
        }
        (nx.max(0.0), ny.max(0.0))
    }
}

fn should_present_content(hidden: bool, needs_refresh: bool, changed: bool) -> bool {
    !hidden && (needs_refresh || changed)
}

/// Color-channel pixel equality (XRGB alpha is undefined). Lengths must
/// match; callers guarantee that.
fn pixels_equal(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && a.chunks_exact(4)
            .zip(b.chunks_exact(4))
            .all(|(x, y)| x[..3] == y[..3])
}

/// Decide whether a completed capture frame differs from what the
/// content surface already shows.
///
/// shm buffers are CPU-readable, so pixels are authoritative. dma-buf
/// buffers are not: the compositor's damage events are the only signal,
/// and only once `tracked` (some damage event has arrived this session)
/// — a compositor that never sends damage leaves every frame "changed".
fn frame_changed(
    px: Option<&[u8]>,
    prev: Option<&[u8]>,
    damage: &[DamageRect],
    tracked: bool,
) -> bool {
    match px {
        Some(px) => match prev {
            Some(prev) => !pixels_equal(prev, px),
            None => true,
        },
        None => !tracked || !damage.is_empty(),
    }
}

/// Intersect the union of frame damage rects with the buffer bounds.
/// Some((x, y, w, h)) means "damage just this"; None means damage the
/// whole buffer (no damage info, or rects outside the buffer).
fn present_damage(damage: &[DamageRect], bw: i32, bh: i32) -> Option<(i32, i32, i32, i32)> {
    let u = union_damage(damage)?;
    let x0 = u.x.max(0);
    let y0 = u.y.max(0);
    let x1 = (u.x + u.w).min(bw);
    let y1 = (u.y + u.h).min(bh);
    if x1 > x0 && y1 > y0 {
        Some((x0, y0, x1 - x0, y1 - y0))
    } else {
        None
    }
}

fn shorten_title(title: &str) -> String {
    // "EVE - Sir Nicorn [HQ]" -> "Sir Nicorn"
    let t = title.splitn(2, " - ").nth(1).unwrap_or(title);
    t.split('[').next().unwrap_or(t).trim().to_string()
}

pub fn make_display_buf(
    shm: &wl_shm::WlShm,
    w: u32,
    h: u32,
    scale: i32,
    qh: &wayland_client::QueueHandle<crate::ClientState>,
) -> Option<ShmBuf> {
    let _ = scale;
    crate::capture::make_shm_buf(shm, w, h, wl_shm::Format::Argb8888, qh)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_paused_chrome_is_transparent() {
        let mut pixels = [255; 8];
        clear_chrome(&mut pixels, false, true);
        assert_eq!(pixels, [0, 0, 0, 120, 0, 0, 0, 120]);
        clear_chrome(&mut pixels, true, true);
        assert_eq!(pixels, [0; 8]);
        clear_chrome(&mut pixels, false, false);
        assert_eq!(pixels, [0; 8]);
    }

    #[test]
    fn hidden_content_stays_hidden_and_show_forces_redraw() {
        assert!(!should_present_content(true, true, true));
        assert!(!should_present_content(true, true, false));
        assert!(should_present_content(false, true, false));
        assert!(!should_present_content(false, false, false));
        assert!(should_present_content(false, false, true));
    }

    #[test]
    fn snap_grid_rounds_position() {
        let (x, y) = Thumb::snap_pos(100, 80, 103.0, 97.0, &[], 32, false);
        assert_eq!(x, 96.0);
        assert_eq!(y, 96.0);
    }

    #[test]
    fn snap_grid_disabled_without_grid() {
        let (x, y) = Thumb::snap_pos(100, 80, 103.0, 97.0, &[], 0, false);
        assert_eq!((x, y), (103.0, 97.0));
    }

    #[test]
    fn snap_edge_aligns_left_edges() {
        // Sibling at x=200; moving thumb's left edge near it should snap.
        let rects = [(200.0, 0.0, 224.0, 140.0)];
        let (x, _) = Thumb::snap_pos(224, 140, 195.0, 50.0, &rects, 0, true);
        assert_eq!(x, 200.0);
    }

    #[test]
    fn snap_edge_right_aligns() {
        // Right edges align: sibling right edge at 424, thumb width 224.
        let rects = [(200.0, 0.0, 224.0, 140.0)];
        let (x, _) = Thumb::snap_pos(224, 140, 208.0, 50.0, &rects, 0, true);
        assert_eq!(x, 200.0);
    }

    #[test]
    fn snap_ignores_distant_siblings() {
        let rects = [(2000.0, 2000.0, 224.0, 140.0)];
        let (x, y) = Thumb::snap_pos(224, 140, 100.0, 100.0, &rects, 0, true);
        assert_eq!((x, y), (100.0, 100.0));
    }

    #[test]
    fn snap_never_goes_negative() {
        let (x, y) = Thumb::snap_pos(224, 140, -50.0, -50.0, &[], 0, true);
        assert_eq!((x, y), (0.0, 0.0));
    }

    #[test]
    fn shorten_title_strips_prefix_and_tag() {
        assert_eq!(shorten_title("EVE - Sir Nicorn [HQ]"), "Sir Nicorn");
        assert_eq!(shorten_title("EVE - Aylet"), "Aylet");
        assert_eq!(shorten_title("Random Window"), "Random Window");
    }

    // -- frame_changed / present_damage (capture damage events) ----------

    fn px4(px: [u8; 4]) -> Vec<u8> {
        px.repeat(4) // 4 pixels, one buffer's worth for tests
    }

    #[test]
    fn pixels_equal_ignores_alpha() {
        // XRGB alpha is undefined; only B,G,R channels count.
        assert!(pixels_equal(&px4([10, 20, 30, 0]), &px4([10, 20, 30, 255])));
        assert!(!pixels_equal(&px4([10, 20, 30, 0]), &px4([11, 20, 30, 0])));
        assert!(!pixels_equal(&[0; 4], &[0; 8])); // length mismatch
    }

    #[test]
    fn shm_frame_changed_by_pixels() {
        let a = px4([1, 2, 3, 255]);
        let b = px4([9, 9, 9, 255]);
        // Identical pixels -> unchanged even with no damage info.
        assert!(!frame_changed(Some(&a), Some(&a), &[], false));
        assert!(frame_changed(Some(&b), Some(&a), &[], false));
        // First frame (no previous snapshot) is always changed.
        assert!(frame_changed(Some(&a), None, &[], false));
    }

    #[test]
    fn dmabuf_frame_changed_by_damage() {
        let dmg = [DamageRect { x: 0, y: 0, w: 4, h: 4 }];
        // CPU-inaccessible buffer: damage events are the only signal.
        assert!(frame_changed(None, None, &dmg, true));
        // Tracked compositor + empty damage -> identical frame.
        assert!(!frame_changed(None, None, &[], true));
        // Compositor never sent damage -> can't prove unchanged, stay safe.
        assert!(frame_changed(None, None, &[], false));
        assert!(frame_changed(None, None, &dmg, false));
    }

    #[test]
    fn present_damage_unions_and_clamps() {
        let r = |x, y, w, h| DamageRect { x, y, w, h };
        // Empty -> full-buffer damage.
        assert_eq!(present_damage(&[], 100, 100), None);
        // Single rect passes through.
        assert_eq!(
            present_damage(&[r(10, 20, 30, 40)], 100, 100),
            Some((10, 20, 30, 40))
        );
        // Disjoint rects -> bounding box.
        assert_eq!(
            present_damage(&[r(0, 0, 10, 10), r(50, 60, 10, 10)], 100, 100),
            Some((0, 0, 60, 70))
        );
        // Rects hanging off the buffer edge are clipped.
        assert_eq!(
            present_damage(&[r(90, 90, 50, 50)], 100, 100),
            Some((90, 90, 10, 10))
        );
        // Fully outside -> full-buffer damage (safer than skipping).
        assert_eq!(present_damage(&[r(200, 200, 10, 10)], 100, 100), None);
        // Zero-area rects are ignored.
        assert_eq!(present_damage(&[r(0, 0, 0, 10)], 100, 100), None);
    }
}
