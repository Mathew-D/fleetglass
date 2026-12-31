//! PodSight Rust rewrite — phase 2: layer-shell thumbnail overlays.
//!
//! One process, one wayland connection. Umbriel IPC supplies window state;
//! ext-image-copy-capture supplies pixels; wlr-layer-shell surfaces display
//! composited thumbnails above fullscreen clients; wl_pointer supplies
//! drag/click/hover input.

mod capture;
mod gbm;
mod protocols;
mod thumb;
mod tray;

use fleetglass::ipc as ipc_mod;

use capture::Capture;
use protocols::ext_foreign_toplevel_handle_v1::{
    ExtForeignToplevelHandleV1, Event as HandleEvent,
};
use protocols::ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1;
use protocols::ext_foreign_toplevel_list_v1::{ExtForeignToplevelListV1, Event as TlEvent};
use protocols::ext_image_capture_source_v1::ExtImageCaptureSourceV1;
use protocols::ext_image_copy_capture_frame_v1::{
    Event as FrameEvent, ExtImageCopyCaptureFrameV1, FailureReason,
};
use protocols::ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1;
use protocols::ext_image_copy_capture_session_v1::{
    Event as SessionEvent, ExtImageCopyCaptureSessionV1,
};
use protocols::umbriel_global_shortcuts_manager_v1::UmbrielGlobalShortcutsManagerV1;
use protocols::umbriel_global_shortcuts_session_v1::{
    Event as ScEvent, UmbrielGlobalShortcutsSessionV1,
};
use protocols::umbriel_capture_scale_manager_v1::UmbrielCaptureScaleManagerV1;
use protocols::umbriel_capture_scale_v1::{Event as CaptureScaleEvent, UmbrielCaptureScaleV1};
use protocols::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;
use protocols::wp_viewporter::WpViewporter;
use protocols::zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1};
use protocols::zwlr_layer_surface_v1::{
    Anchor, Event as LayerEvent, KeyboardInteractivity, ZwlrLayerSurfaceV1,
};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{mpsc, OnceLock};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};
use thumb::{Drag, Thumb, THUMB_H, THUMB_W, ZOOM};
use wayland_client::backend::ObjectId;
use wayland_client::event_created_child;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};

// ---------------------------------------------------------------------------
// Settings (read PodSight's existing config.json for parity)
// ---------------------------------------------------------------------------

/// Per-tick diagnostics; only emitted when PS_DEBUG is set.
fn debug_log(args: std::fmt::Arguments) {
    static ON: OnceLock<bool> = OnceLock::new();
    if *ON.get_or_init(|| std::env::var("PS_DEBUG").is_ok()) {
        eprintln!("{args}");
    }
}

#[derive(Clone)]
struct Settings {
    thumb_w: i32,
    thumb_h: i32,
    refresh_ms: u64,
    edge_snap: bool,
    snap_to_grid: bool,
    grid_size: i32,
    zoom_on_hover: bool,
    zoom_factor: f64,
    border_color: [u8; 4], // BGRA
    /// Saved layout spots claimed by index: each thumbnail owns the slot
    /// it spawned into until removed, so spots persist regardless of
    /// which client occupies them.
    slot_positions: Vec<(f64, f64)>,
    /// Connector name ("DP-2") to pin all thumbnails to, or "auto".
    output_name: String,
    /// Hide the thumbnail of the focused EVE client.
    hide_active: bool,
    /// Draw the character-name label on thumbnails.
    show_overlay: bool,
    /// Global client-switching hotkeys via Umbriel shortcuts.
    hotkeys_enabled: bool,
    /// Draw the hotkey badge on each thumbnail.
    show_hotkey_overlay: bool,
    /// Modifier set for global hotkeys, Umbriel trigger grammar
    /// (e.g. "CTRL+ALT", "CTRL", "CTRL+SHIFT").
    hotkey_mods: String,
    /// Persistent title -> hotkey digit (1-9) assignments. Digits stick
    /// to the character across window open/close and reordering; entries
    /// for absent titles are kept so a returning client keeps its digit.
    hotkey_keys: HashMap<String, u8>,
    /// Titles whose thumbnails are frozen: the last frame stays on
    /// screen and no capture frames are requested until unpaused.
    paused_clients: HashSet<String>,
    /// Optional account grouping: title -> account name. Clients in the
    /// same account share one hotkey digit (they can never be online
    /// together anyway, so the digit is unambiguous).
    hotkey_groups: HashMap<String, String>,
    /// Right-click on a thumbnail toggles its paused state.
    pause_on_rightclick: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            thumb_w: THUMB_W,
            thumb_h: THUMB_H,
            refresh_ms: 200,
            edge_snap: true,
            snap_to_grid: false,
            grid_size: 32,
            zoom_on_hover: false,
            zoom_factor: ZOOM,
            border_color: [0x00, 0xff, 0x00, 0xff], // #00FF00 BGRA
            slot_positions: Vec::new(),
            output_name: "auto".to_string(),
            hide_active: false,
            show_overlay: true,
            hotkeys_enabled: true,
            show_hotkey_overlay: true,
            hotkey_mods: "CTRL+ALT".to_string(),
            hotkey_keys: HashMap::new(),
            paused_clients: HashSet::new(),
            hotkey_groups: HashMap::new(),
            pause_on_rightclick: true,
        }
    }
}

/// Write each thumbnail's live position back to the slot it claimed and
/// mirror the whole spot list to layout-state.json for the settings
/// dialog's Save Layout button. Thumb x/y is the source of truth:
/// positions also move on the focus-change swap, not just on drags.
/// Unclaimed slots (absent clients, spots not yet spawned into) are
/// preserved untouched, so the saved layout never collapses mid-boot.
/// config.json's thumbnail_positions is only rewritten on an explicit
/// Save Layout (tray menu or settings button).
fn sync_positions(inner: &mut Inner) {
    let need = inner
        .thumbs
        .iter()
        .map(|t| t.pos_slot)
        .filter(|s| *s != usize::MAX)
        .max()
        .map(|m| m + 1)
        .unwrap_or(0);
    if inner.settings.slot_positions.len() < need {
        inner.settings.slot_positions.resize(need, (0.0, 0.0));
    }
    for t in &inner.thumbs {
        if t.pos_slot != usize::MAX {
            inner.settings.slot_positions[t.pos_slot] = (t.x, t.y);
        }
    }
    write_layout_state(inner);
}

/// Live positions of visible thumbnails in slot order. Hidden thumbs
/// (pos_slot usize::MAX) and spots whose client is absent are excluded,
/// so this is exactly "the spots currently on screen" — what an explicit
/// Save Layout persists, overriding whatever was saved before.
fn visible_slot_coords(inner: &Inner) -> Vec<(f64, f64)> {
    let mut v: Vec<(usize, f64, f64)> = inner
        .thumbs
        .iter()
        .filter(|t| !t.hidden)
        .map(|t| (t.pos_slot, t.x, t.y))
        .collect();
    v.sort_by_key(|(s, _, _)| *s);
    v.into_iter().map(|(_, x, y)| (x, y)).collect()
}

/// Explicit layout save: persist the live thumbnail positions into
/// config.json's thumbnail_positions.
fn save_layout(inner: &mut Inner) {
    sync_positions(inner);
    let spots = visible_slot_coords(inner);
    if let Some(s) = save_positions(&spots) {
        inner.cfg_text = s;
    }
}

/// Mirror live thumbnail positions to layout-state.json in the config
/// dir so the settings dialog (a separate process) can offer Save
/// Layout without an IPC channel. Same shape as thumbnail_positions:
/// an ordered array of [x, y] spots, visible thumbnails only.
fn write_layout_state(inner: &Inner) {
    let arr: Vec<Value> = visible_slot_coords(inner)
        .iter()
        .map(|(x, y)| serde_json::json!([x.round() as i64, y.round() as i64]))
        .collect();
    let v = serde_json::json!({ "positions": arr });
    let path = fleetglass::config_dir().join("layout-state.json");
    if let Ok(s) = serde_json::to_string(&v) {
        let _ = std::fs::write(path, s);
    }
}

/// Persist thumbnail positions back into PodSight's config.json, preserving
/// Read-modify-write one top-level key in config.json, preserving every
/// other key. Returns the new file text, or None when the existing file
/// fails to parse (never clobber it) or the write fails.
fn write_config_value(path: &std::path::Path, key: &str, val: Value) -> Option<String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut v: Value = if text.is_empty() {
        serde_json::json!({})
    } else {
        serde_json::from_str(&text).ok()?
    };
    v[key] = val;
    let s = serde_json::to_string_pretty(&v).ok()?;
    std::fs::write(path, &s).ok()?;
    Some(s)
}

/// every other key (we only replace the thumbnail_positions value).
fn save_positions(slots: &[(f64, f64)]) -> Option<String> {
    let path = fleetglass::config_dir().join("config.json");
    let arr: Vec<Value> = slots
        .iter()
        .map(|(x, y)| serde_json::json!([x.round() as i64, y.round() as i64]))
        .collect();
    write_config_value(&path, "thumbnail_positions", Value::Array(arr))
}

/// Persist title->hotkey-digit assignments into config.json, preserving
/// every other key (same rewrite pattern as save_positions).
fn save_hotkey_keys(keys: &HashMap<String, u8>) -> Option<String> {
    let path = fleetglass::config_dir().join("config.json");
    let mut entries: Vec<(&String, &u8)> = keys.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let mut obj = serde_json::Map::new();
    for (k, d) in entries {
        obj.insert(k.clone(), serde_json::json!(*d));
    }
    write_config_value(&path, "hotkey_keys", Value::Object(obj))
}

/// Persist the paused-client title set into config.json (sorted array).
fn save_paused_clients(paused: &HashSet<String>) -> Option<String> {
    let path = fleetglass::config_dir().join("config.json");
    let mut list: Vec<&String> = paused.iter().collect();
    list.sort();
    write_config_value(&path, "paused_clients", serde_json::json!(list))
}

fn load_settings() -> Settings {
    let path = fleetglass::config_dir().join("config.json").to_string_lossy().to_string();
    match std::fs::read_to_string(&path) {
        Ok(text) => settings_from_str(&text),
        Err(_) => Settings::default(),
    }
}

fn settings_from_str(text: &str) -> Settings {
    let mut s = Settings::default();
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return s;
    };
    let get = |k: &str| v.get(k);
    if let Some(x) = get("thumbnail_width").and_then(|v| v.as_i64()) {
        s.thumb_w = x as i32;
    }
    if let Some(x) = get("thumbnail_height").and_then(|v| v.as_i64()) {
        s.thumb_h = x as i32;
    }
    if let Some(x) = get("refresh_fps").and_then(|v| v.as_i64()) {
        if x > 0 {
            s.refresh_ms = (1000 / x).max(16) as u64;
        }
    }
    if let Some(b) = get("edge_snap").and_then(|v| v.as_bool()) {
        s.edge_snap = b;
    }
    if let Some(b) = get("snap_to_grid").and_then(|v| v.as_bool()) {
        s.snap_to_grid = b;
    }
    if let Some(x) = get("grid_size").and_then(|v| v.as_i64()) {
        s.grid_size = x as i32;
    }
    if let Some(b) = get("zoom_on_hover").and_then(|v| v.as_bool()) {
        s.zoom_on_hover = b;
    }
    if let Some(x) = get("zoom_factor").and_then(|v| v.as_f64()) {
        s.zoom_factor = x;
    }
    if let Some(c) = get("active_border_color").and_then(|v| v.as_str()) {
        if let Some(bgra) = hex_to_bgra(c) {
            s.border_color = bgra;
        }
    }
    if let Some(o) = get("thumbnail_output").and_then(|v| v.as_str()) {
        s.output_name = o.to_string();
    }
    if let Some(b) = get("hide_active_client").and_then(|v| v.as_bool()) {
        s.hide_active = b;
    }
    if let Some(b) = get("show_overlay").and_then(|v| v.as_bool()) {
        s.show_overlay = b;
    }
    if let Some(b) = get("hotkeys_enabled").and_then(|v| v.as_bool()) {
        s.hotkeys_enabled = b;
    }
    if let Some(b) = get("show_hotkey_overlay").and_then(|v| v.as_bool()) {
        s.show_hotkey_overlay = b;
    }
    if let Some(m) = get("hotkey_mods").and_then(|v| v.as_str()) {
        if !m.is_empty() {
            s.hotkey_mods = m.to_uppercase();
        }
    }
    if let Some(keys) = get("hotkey_keys") {
        if let Value::Object(map) = keys {
            for (k, val) in map {
                let d = val
                    .as_u64()
                    .or_else(|| val.as_str().and_then(|s| s.trim().parse::<u64>().ok()));
                if let Some(d) = d {
                    if (1..=9).contains(&d) {
                        s.hotkey_keys.insert(k.clone(), d as u8);
                    }
                }
            }
        }
    }
    if let Some(arr) = get("paused_clients").and_then(|v| v.as_array()) {
        s.paused_clients = arr
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
    }
    if let Some(b) = get("pause_on_rightclick").and_then(|v| v.as_bool()) {
        s.pause_on_rightclick = b;
    }
    if let Some(groups) = get("hotkey_groups") {
        if let Value::Object(map) = groups {
            for (k, val) in map {
                let g = val
                    .as_str()
                    .map(String::from)
                    .or_else(|| val.as_u64().map(|n| n.to_string()));
                if let Some(g) = g {
                    if !g.is_empty() {
                        s.hotkey_groups.insert(k.clone(), g);
                    }
                }
            }
        }
    }
    if let Some(pos) = get("thumbnail_positions") {
        if let Value::Array(arr) = pos {
            for val in arr {
                if let Some(pair) = val.as_array() {
                    if pair.len() == 2 {
                        if let (Some(x), Some(y)) = (pair[0].as_f64(), pair[1].as_f64()) {
                            s.slot_positions.push((x, y));
                        }
                    }
                }
            }
        }
    }
    s
}

fn hex_to_bgra(hex: &str) -> Option<[u8; 4]> {
    let h = hex.trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&h[0..2], 16).ok()?;
    let g = u8::from_str_radix(&h[2..4], 16).ok()?;
    let b = u8::from_str_radix(&h[4..6], 16).ok()?;
    Some([b, g, r, 255])
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct ClientState {
    inner: Rc<RefCell<Inner>>,
}

struct HandleInfo {
    identifier: Option<String>,
    title: Option<String>,
    proxy: ExtForeignToplevelHandleV1,
    scale_control: Option<UmbrielCaptureScaleV1>,
    capture_requested: bool,
}

#[derive(Clone, Default)]
struct OutputInfo {
    name: String,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: i32,
}

#[derive(Clone)]
struct IpcOutput {
    name: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    scale: f64,
    enabled: bool,
}

fn parse_ipc_outputs(entries: &[Value]) -> Vec<IpcOutput> {
    entries
        .iter()
        .filter_map(|o| {
            let name = o.get("name").and_then(|v| v.as_str())?.to_string();
            let pos = o.get("position")?;
            let size = o.get("logical_size")?;
            Some(IpcOutput {
                name,
                x: pos.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0),
                y: pos.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0),
                w: size.get("width").and_then(|v| v.as_f64()).unwrap_or(0.0),
                h: size.get("height").and_then(|v| v.as_f64()).unwrap_or(0.0),
                scale: o.get("scale").and_then(|v| v.as_f64()).unwrap_or(1.0),
                enabled: o.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false),
            })
        })
        .collect()
}

struct Inner {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    pointer_got: bool,
    cursor_surface: Option<wl_surface::WlSurface>,
    cursor_buf: Option<capture::ShmBuf>,
    layer_shell: Option<ZwlrLayerShellV1>,
    tl: Option<ExtForeignToplevelListV1>,
    src_mgr: Option<ExtForeignToplevelImageCaptureSourceManagerV1>,
    cap_mgr: Option<ExtImageCopyCaptureManagerV1>,
    outputs: HashMap<ObjectId, (wl_output::WlOutput, OutputInfo)>,
    output_order: Vec<ObjectId>,
    /// Authoritative layout from Umbriel IPC `outputs` (wl_output geometry
    /// is all zeros on Umbriel).
    ipc_outputs: Vec<IpcOutput>,
    /// Spawn/de-overlap changed positions; synced once per tick.
    positions_dirty: bool,
    handles: HashMap<ObjectId, HandleInfo>,
    thumbs: Vec<Thumb>,
    thumb_by_surface: HashMap<ObjectId, usize>,
    thumb_by_layer: HashMap<ObjectId, usize>,
    /// Content (image) layer surfaces -> thumb index. Separate map because
    /// each thumb owns two layer surfaces.
    content_layer_to_thumb: HashMap<ObjectId, usize>,
    viewporter: Option<WpViewporter>,
    /// zwp_linux_dmabuf_v1 for GPU capture buffers (fallback: wl_shm).
    dmabuf: Option<ZwpLinuxDmabufV1>,
    /// Umbriel global-shortcuts manager + our session (hotkeys).
    sc_mgr: Option<UmbrielGlobalShortcutsManagerV1>,
    sc_session: Option<UmbrielGlobalShortcutsSessionV1>,
    capture_scale_mgr: Option<UmbrielCaptureScaleManagerV1>,
    /// Monotonic request id for session ops (restore/bind/list).
    sc_req: u32,
    /// Shortcut ids fired since the last tick, processed in order.
    hotkey_actions: Vec<String>,
    last_hotkey_fire: Option<Instant>,
    session_to_thumb: HashMap<ObjectId, usize>,
    frame_to_thumb: HashMap<ObjectId, usize>,
    pointer_surface: Option<ObjectId>,
    pointer_btn: Option<(u32, bool)>, // (button, middle)
    /// Thumb index owning the current drag + whether it was middle-button.
    drag_thumb: Option<(usize, bool)>,
    /// Window id of the currently focused EVE client (for border/hide).
    active_window: Option<String>,
    /// Window id whose thumbnail is currently hidden (for position swap).
    hidden_window: Option<String>,
    /// Last pointer-motion position, in whichever surface's local coords.
    /// Deltas between consecutive events are physical displacements (all
    /// surfaces are unscaled), so this survives surface-focus switches.
    last_ptr: Option<(f64, f64)>,
    ipc_rx: Option<mpsc::Receiver<Vec<Value>>>,
    /// eventfd signalled by the IPC thread on each windows snapshot;
    /// polled alongside the wayland socket. -1 if unavailable.
    ipc_evt_fd: i32,
    /// Last config.json contents we loaded or wrote ourselves; the watcher
    /// only reloads when the file differs (our own position saves included).
    cfg_text: String,
    /// Tray menu commands (Show/Hide toggle).
    tray_rx: Option<mpsc::Receiver<tray::TrayCmd>>,
    /// When true every thumbnail is hidden (tray toggle, session-only).
    thumbs_hidden: bool,
    settings: Settings,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            compositor: None,
            shm: None,
            seat: None,
            pointer: None,
            pointer_got: false,
            cursor_surface: None,
            cursor_buf: None,
            layer_shell: None,
            tl: None,
            src_mgr: None,
            cap_mgr: None,
            outputs: HashMap::new(),
            output_order: Vec::new(),
            ipc_outputs: Vec::new(),
            positions_dirty: false,
            handles: HashMap::new(),
            thumbs: Vec::new(),
            thumb_by_surface: HashMap::new(),
            thumb_by_layer: HashMap::new(),
            content_layer_to_thumb: HashMap::new(),
            viewporter: None,
            dmabuf: None,
            sc_mgr: None,
            sc_session: None,
            capture_scale_mgr: None,
            sc_req: 0,
            hotkey_actions: Vec::new(),
            last_hotkey_fire: None,
            session_to_thumb: HashMap::new(),
            frame_to_thumb: HashMap::new(),
            pointer_surface: None,
            pointer_btn: None,
            drag_thumb: None,
            active_window: None,
            hidden_window: None,
            last_ptr: None,
            ipc_rx: None,
            ipc_evt_fd: -1,
            cfg_text: String::new(),
            tray_rx: None,
            thumbs_hidden: false,
            settings: Settings::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Dispatch impls
// ---------------------------------------------------------------------------

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ClientState {
    fn event(
        _state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<ClientState>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, version, ..
        } = event
        {
            eprintln!("[global] {interface} v{version} name={name}");
            match interface.as_str() {
                "wl_compositor" => {
                    let o = registry.bind::<wl_compositor::WlCompositor, _, _>(
                        name,
                        version.min(6),
                        qh,
                        (),
                    );
                    _state.inner.borrow_mut().compositor = Some(o);
                }
                "wl_shm" => {
                    let o = registry.bind::<wl_shm::WlShm, _, _>(name, version.min(1), qh, ());
                    _state.inner.borrow_mut().shm = Some(o);
                }
                "wl_seat" => {
                    let o = registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(7), qh, ());
                    _state.inner.borrow_mut().seat = Some(o);
                }
                "wl_output" => {
                    let o = registry.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, ());
                    let mut inner = _state.inner.borrow_mut();
                    inner.outputs.insert(o.id(), (o.clone(), OutputInfo::default()));
                    inner.output_order.push(o.id());
                }
                "zwlr_layer_shell_v1" => {
                    let o = registry.bind::<ZwlrLayerShellV1, _, _>(name, version.min(5), qh, ());
                    _state.inner.borrow_mut().layer_shell = Some(o);
                }
                "ext_foreign_toplevel_list_v1" => {
                    let o = registry.bind::<ExtForeignToplevelListV1, _, _>(name, version.min(1), qh, ());
                    _state.inner.borrow_mut().tl = Some(o);
                }
                "ext_foreign_toplevel_image_capture_source_manager_v1" => {
                    let o = registry.bind::<ExtForeignToplevelImageCaptureSourceManagerV1, _, _>(
                        name, version.min(1), qh, (),
                    );
                    _state.inner.borrow_mut().src_mgr = Some(o);
                }
                "ext_image_copy_capture_manager_v1" => {
                    let o = registry.bind::<ExtImageCopyCaptureManagerV1, _, _>(name, version.min(1), qh, ());
                    _state.inner.borrow_mut().cap_mgr = Some(o);
                }
                "wp_viewporter" => {
                    let o = registry.bind::<WpViewporter, _, _>(name, version.min(1), qh, ());
                    _state.inner.borrow_mut().viewporter = Some(o);
                }
                "umbriel_global_shortcuts_manager_v1" => {
                    let o = registry.bind::<UmbrielGlobalShortcutsManagerV1, _, _>(
                        name, version.min(1), qh, (),
                    );
                    _state.inner.borrow_mut().sc_mgr = Some(o);
                }
                "umbriel_capture_scale_manager_v1" => {
                    let o = registry.bind::<UmbrielCaptureScaleManagerV1, _, _>(
                        name, version.min(1), qh, (),
                    );
                    _state.inner.borrow_mut().capture_scale_mgr = Some(o);
                }
                _ => {}
            }
        }
    }
}

macro_rules! noop_dispatch {
    ($iface:ty, $ev:ty) => {
        impl Dispatch<$iface, ()> for ClientState {
            fn event(
                _: &mut Self,
                _: &$iface,
                _: $ev,
                _: &(),
                _: &Connection,
                _: &QueueHandle<ClientState>,
            ) {
            }
        }
    };
}

noop_dispatch!(wl_compositor::WlCompositor, wl_compositor::Event);
noop_dispatch!(wl_shm::WlShm, wl_shm::Event);
noop_dispatch!(wl_shm_pool::WlShmPool, wl_shm_pool::Event);
impl Dispatch<wl_buffer::WlBuffer, ()> for ClientState {
    fn event(
        state: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<ClientState>,
    ) {
        // A surface-attached capture buffer is displayable again: return
        // it to the Free pool so the next frame request can reuse it.
        if !matches!(event, wl_buffer::Event::Release) {
            return;
        }
        let mut inner = state.inner.borrow_mut();
        'outer: for t in inner.thumbs.iter_mut() {
            if let Some(cap) = t.capture.as_mut() {
                for b in cap.bufs.iter_mut() {
                    if b.storage.buffer().id() == buffer.id() {
                        if b.state == capture::BufState::Attached {
                            b.state = capture::BufState::Free;
                        }
                        break 'outer;
                    }
                }
            }
        }
    }
}
noop_dispatch!(wl_surface::WlSurface, wl_surface::Event);
noop_dispatch!(ExtImageCaptureSourceV1, protocols::ext_image_capture_source_v1::Event);
noop_dispatch!(
    ExtForeignToplevelImageCaptureSourceManagerV1,
    protocols::ext_foreign_toplevel_image_capture_source_manager_v1::Event
);
noop_dispatch!(
    ExtImageCopyCaptureManagerV1,
    protocols::ext_image_copy_capture_manager_v1::Event
);
noop_dispatch!(
    ZwlrLayerShellV1,
    protocols::zwlr_layer_shell_v1::Event
);
noop_dispatch!(WpViewporter, protocols::wp_viewporter::Event);
noop_dispatch!(crate::protocols::wp_viewport::WpViewport, protocols::wp_viewport::Event);
noop_dispatch!(
    UmbrielGlobalShortcutsManagerV1,
    protocols::umbriel_global_shortcuts_manager_v1::Event
);
noop_dispatch!(
    UmbrielCaptureScaleManagerV1,
    protocols::umbriel_capture_scale_manager_v1::Event
);
noop_dispatch!(
    ZwpLinuxDmabufV1,
    protocols::zwp_linux_dmabuf_v1::Event
);
noop_dispatch!(
    protocols::zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
    protocols::zwp_linux_buffer_params_v1::Event
);

impl Dispatch<UmbrielGlobalShortcutsSessionV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        session: &UmbrielGlobalShortcutsSessionV1,
        event: ScEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<ClientState>,
    ) {
        let mut inner = state.inner.borrow_mut();
        match event {
            ScEvent::Grant { credential, .. } => {
                // Compositor-issued credential: persist before the op
                // completes (protocol requirement), same file the Python
                // backend used so existing approvals carry over.
                save_shortcut_credential(&credential);
                eprintln!("[hotkeys] grant received, credential saved");
            }
            ScEvent::Restored { status, .. } => {
                eprintln!("[hotkeys] restore status={status}");
                // Whether restore worked or not, stage+bind now: a good
                // grant skips the approval panel, a bad one falls back.
                inner.sc_req += 1;
                let req = inner.sc_req;
                session.bind(req);
            }
            ScEvent::Bound { status, .. } => match status {
                0 => {
                    let mods = inner.settings.hotkey_mods.to_lowercase().replace('+', "+");
                    eprintln!("[hotkeys] bind succeeded: {mods}+arrows cycle, {mods}+1-9 direct, {mods}+h show/hide");
                    inner.sc_req += 1;
                    session.list(inner.sc_req);
                }
                1 => eprintln!("[hotkeys] approval cancelled"),
                _ => eprintln!("[hotkeys] bind failed (status={status})"),
            },
            ScEvent::Shortcut { id, trigger_description, .. } => {
                eprintln!("[hotkeys] active binding: {id} -> {trigger_description}");
            }
            ScEvent::Listed { status, .. } if status != 0 => {
                eprintln!("[hotkeys] binding list failed (status={status})");
            }
            ScEvent::Activated { id, .. } => {
                debug_log(format_args!("[hotkey] activated {id}"));
                inner.hotkey_actions.push(id);
            }
            ScEvent::Closed => {
                eprintln!("[hotkeys] session closed");
                inner.sc_session = None;
            }
            _ => {}
        }
    }
}

impl Dispatch<UmbrielCaptureScaleV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        control: &UmbrielCaptureScaleV1,
        event: CaptureScaleEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<ClientState>,
    ) {
        if matches!(event, CaptureScaleEvent::Closed) {
            eprintln!("[capture] Umbriel capture-scale controller closed");
            let mut inner = state.inner.borrow_mut();
            for h in inner.handles.values_mut() {
                if h.scale_control.as_ref() == Some(control) {
                    h.scale_control = None;
                }
            }
            for thumb in &mut inner.thumbs {
                if let Some(cap) = &mut thumb.capture {
                    if cap.deps.scale_control.as_ref() == Some(control) {
                        cap.deps.scale_control = None;
                    }
                }
            }
            control.destroy();
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for ClientState {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<ClientState>,
    ) {
        let name_event = match &event {
            wl_output::Event::Name { name } => Some(name.clone()),
            _ => None,
        };
        let mut inner = state.inner.borrow_mut();
        if let Some((_, info)) = inner.outputs.get_mut(&output.id()) {
            match event {
                wl_output::Event::Geometry { x, y, .. } => {
                    info.x = x;
                    info.y = y;
                }
                wl_output::Event::Mode { width, height, .. } => {
                    if info.w == 0 && width > 0 {
                        info.w = width;
                        info.h = height;
                    }
                }
                wl_output::Event::Name { name } => {
                    info.name = name;
                }
                wl_output::Event::Scale { factor } => {
                    info.scale = factor.max(1);
                }
                _ => {}
            }
        }
        if let Some(name) = name_event {
            // Umbriel can re-announce an output (plug, mode change,
            // resume from sleep): the fresh wl_output and the stale one
            // then share a connector name. Drop the stale binding so
            // pick_output can't attach a layer surface to a dead
            // output — which the compositor places on the focused
            // screen.
            let stale: Vec<ObjectId> = inner
                .outputs
                .iter()
                .filter(|(id, (_, i))| *id != &output.id() && i.name == name)
                .map(|(id, _)| id.clone())
                .collect();
            for id in stale {
                inner.outputs.remove(&id);
                inner.output_order.retain(|o| *o != id);
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for ClientState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<ClientState>,
    ) {
        if let wl_seat::Event::Capabilities { .. } = event {
            let mut inner = state.inner.borrow_mut();
            if !inner.pointer_got {
                inner.pointer_got = true;
                inner.pointer = Some(seat.get_pointer(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_region::WlRegion, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _region: &wl_region::WlRegion,
        _event: wl_region::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<ClientState>,
    ) {
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for ClientState {
    fn event(
        state: &mut Self,
        pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<ClientState>,
    ) {
        handle_pointer_event(state, pointer, event, qh);
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _tl: &ExtForeignToplevelListV1,
        event: TlEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<ClientState>,
    ) {
        if let TlEvent::Toplevel { toplevel } = event {
            state.inner.borrow_mut().handles.insert(
                toplevel.id(),
                HandleInfo {
                    identifier: None,
                    title: None,
                    proxy: toplevel,
                    scale_control: None,
                    capture_requested: false,
                },
            );
        }
    }

    event_created_child!(
        ClientState,
        ExtForeignToplevelListV1,
        [
            protocols::ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE
                => (ExtForeignToplevelHandleV1, ()),
        ]
    );
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: HandleEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<ClientState>,
    ) {
        let mut inner = state.inner.borrow_mut();
        match event {
            HandleEvent::Identifier { identifier } => {
                if let Some(h) = inner.handles.get_mut(&handle.id()) {
                    h.identifier = Some(identifier);
                }
            }
            HandleEvent::Title { title } => {
                if let Some(h) = inner.handles.get_mut(&handle.id()) {
                    h.title = Some(title);
                }
            }
            HandleEvent::Closed {} => {
                if let Some(h) = inner.handles.remove(&handle.id()) {
                    if let Some(control) = h.scale_control {
                        for thumb in &mut inner.thumbs {
                            if let Some(cap) = &mut thumb.capture {
                                if cap.deps.scale_control.as_ref() == Some(&control) {
                                    cap.deps.scale_control = None;
                                }
                            }
                        }
                        control.destroy();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        session: &ExtImageCopyCaptureSessionV1,
        event: SessionEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<ClientState>,
    ) {
        let mut inner = state.inner.borrow_mut();
        let Some(&idx) = inner.session_to_thumb.get(&session.id()) else {
            return;
        };
        let Some(t) = inner.thumbs.get_mut(idx) else { return };
        let Some(cap) = t.capture.as_mut() else { return };
        if matches!(event, SessionEvent::BufferSize { .. } | SessionEvent::ShmFormat { .. }
            | SessionEvent::DmabufDevice { .. } | SessionEvent::DmabufFormat { .. })
        {
            cap.constraints.begin_event();
        }
        match event {
            SessionEvent::BufferSize { width, height } => {
                cap.constraints.buf_size = Some((width, height));
            }
            SessionEvent::ShmFormat { format } => {
                cap.constraints.formats.push(format);
            }
            SessionEvent::DmabufDevice { device } => {
                // dev_t marshalled as a native-endian u64 byte array.
                if device.len() >= 8 {
                    cap.constraints.dmabuf_device =
                        Some(u64::from_ne_bytes(device[..8].try_into().unwrap()));
                }
            }
            SessionEvent::DmabufFormat { format, modifiers } => {
                // modifiers arrive as a packed native-endian u64 array.
                let mods: Vec<u64> = modifiers
                    .chunks_exact(8)
                    .map(|c| u64::from_ne_bytes(c.try_into().unwrap()))
                    .collect();
                cap.constraints.dmabuf_formats.push((format, mods));
            }
            SessionEvent::Done {} => {
                cap.constraints.done = true;
                cap.needs_reallocation |= !cap.bufs.is_empty();
                eprintln!("[cap] constraints done thumb {idx}: buf_size={:?} formats={}", cap.constraints.buf_size, cap.constraints.formats.len());
            }
            SessionEvent::Stopped {} => {
                cap.stopped = true;
                eprintln!("[cap] session stopped");
            }
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        frame: &ExtImageCopyCaptureFrameV1,
        event: FrameEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<ClientState>,
    ) {
        // transform/damage/presentation_time arrive before the terminal
        // ready/failed; only those two end the frame's lifecycle.
        let terminal = matches!(event, FrameEvent::Ready {} | FrameEvent::Failed { .. });
        if !terminal {
            // Damage rects describe what changed vs the last ready frame.
            // One frame is in flight per capture, so push straight onto
            // the session state; present_content consumes them.
            if let FrameEvent::Damage { x, y, width, height } = event {
                let mut inner = state.inner.borrow_mut();
                if let Some(&idx) = inner.frame_to_thumb.get(&frame.id()) {
                    if let Some(cap) =
                        inner.thumbs.get_mut(idx).and_then(|t| t.capture.as_mut())
                    {
                        cap.damage_tracked = true;
                        cap.frame_damage.push(capture::DamageRect {
                            x,
                            y,
                            w: width,
                            h: height,
                        });
                    }
                }
            }
            return;
        }
        let mut inner = state.inner.borrow_mut();
        let Some(idx) = inner.frame_to_thumb.remove(&frame.id()) else {
            return;
        };
        if let Some(t) = inner.thumbs.get_mut(idx) {
            if let Some(cap) = t.capture.as_mut() {
                cap.pending = false;
                cap.active_frame = None;
                match event {
                    FrameEvent::Ready {} => {
                        cap.ready = true;
                        cap.ready_buf = cap.active_buf;
                        if cap.active_buf != usize::MAX
                            && cap.active_buf < cap.bufs.len()
                        {
                            cap.bufs[cap.active_buf].state = capture::BufState::Ready;
                        }
                        if let Some(at) = cap.req_at.take() {
                            if std::env::var("PS_DEBUG_LAT").is_ok() {
                                eprintln!("[lat] thumb {idx}: {:.1}ms", at.elapsed().as_secs_f64() * 1000.0);
                            }
                        }
                    }
                    FrameEvent::Failed { reason } => {
                        if cap.active_buf != usize::MAX && cap.active_buf < cap.bufs.len() {
                            cap.bufs[cap.active_buf].state = capture::BufState::Free;
                        }
                        cap.frame_damage.clear();
                        if reason == wayland_client::WEnum::Value(FailureReason::BufferConstraints) {
                            cap.needs_reallocation = true;
                        } else if reason == wayland_client::WEnum::Value(FailureReason::Stopped) {
                            cap.stopped = true;
                        }
                        cap.req_at = None;
                        cap.failed = Some(format!("{reason:?}"));
                        eprintln!("[frame] FAILED thumb {idx}: {reason:?}");
                    }
                    _ => {}
                }
            }
        }
        frame.destroy();
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: LayerEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<ClientState>,
    ) {
        let mut inner = state.inner.borrow_mut();
        let is_content = inner.content_layer_to_thumb.contains_key(&layer.id());
        let layer_idx = if is_content {
            inner.content_layer_to_thumb.get(&layer.id())
        } else {
            inner.thumb_by_layer.get(&layer.id())
        };
        let Some(&idx) = layer_idx else {
            return;
        };
        if let Some(t) = inner.thumbs.get_mut(idx) {
            match event {
                LayerEvent::Configure { serial, .. } => {
                    // Ack immediately: deferring to the tick loop races
                    // newer configures and wlroots kills the client with
                    // "wrong configure serial".
                    layer.ack_configure(serial);
                    if is_content {
                        t.content_mapped = true;
                    } else {
                        t.mapped = true;
                    }
                }
                LayerEvent::Closed {} => {
                    if is_content {
                        t.content_mapped = false;
                    } else {
                        t.mapped = false;
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Pointer input
// ---------------------------------------------------------------------------

fn handle_pointer_event(state: &mut ClientState, _pointer: &wl_pointer::WlPointer, event: wl_pointer::Event, qh: &QueueHandle<ClientState>) {
    let mut inner = state.inner.borrow_mut();
    match &event {
        wl_pointer::Event::Enter { serial, surface, surface_x, surface_y } => {
            inner.pointer_surface = Some(surface.id());
            inner.last_ptr = Some((*surface_x, *surface_y));
            let idx = inner.thumb_by_surface.get(&surface.id()).copied();
            debug_log(format_args!(
                "[ptr] enter -> {}",
                idx.map(|i| inner.thumbs[i].title.as_str()).unwrap_or("?")
            ));
            if let Some(i) = idx {
                if let Some(t) = inner.thumbs.get_mut(i) {
                    t.pointer_in = true;
                    t.hover = true;
                }
                set_thumbnail_cursor(&mut inner, _pointer, *serial, qh);
            }
        }
        wl_pointer::Event::Leave { .. } => {
            debug_log(format_args!("[ptr] leave"));
            inner.pointer_surface = None;
            // NOTE: pointer_btn and drag_thumb intentionally survive leave.
            // Umbriel keeps the implicit grab at client level: during a drag
            // the focused surface keeps switching (leave/enter pairs), and
            // the drag must continue on the thumb that was pressed.
            for t in inner.thumbs.iter_mut() {
                if t.pointer_in {
                    t.pointer_in = false;
                    t.hover = false;
                }
            }
        }
        wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
            let cur = (*surface_x, *surface_y);
            let delta = inner.last_ptr.map(|p| (cur.0 - p.0, cur.1 - p.1));
            inner.last_ptr = Some(cur);
            let Some((dx, dy)) = delta else { return };
            // An in-progress drag owns the motion; otherwise it is hover-only.
            let target = if inner.pointer_btn.is_some() {
                inner.drag_thumb.map(|(i, _)| i)
            } else {
                None
            }
            .or_else(|| {
                inner
                    .pointer_surface
                    .as_ref()
                    .and_then(|id| inner.thumb_by_surface.get(id).copied())
            });
            let Some(i) = target else { return };
            let grid = if inner.settings.snap_to_grid {
                inner.settings.grid_size
            } else {
                0
            };
            let edge_snap = inner.settings.edge_snap;
            let rects: Vec<(f64, f64, f64, f64)> = inner
                .thumbs
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, o)| (o.x, o.y, o.w as f64, o.h as f64))
                .collect();
            let btn_down = inner.pointer_btn.is_some();
            let (tw, th) = {
                let t = &inner.thumbs[i];
                (t.w, t.h)
            };
            let mut drag_just_started = false;
            {
                let t = &mut inner.thumbs[i];
                if let Some(d) = t.drag.as_mut() {
                    d.dist += (dx * dx + dy * dy).sqrt();
                    if btn_down && d.dist > 4.0 && !d.active {
                        d.active = true;
                        drag_just_started = true;
                    }
                    if d.active {
                        d.rx += dx;
                        d.ry += dy;
                        let (sx, sy) = Thumb::snap_pos(tw, th, d.rx, d.ry, &rects, grid, edge_snap);
                        t.set_pos(sx, sy);
                    }
                }
            }
            if drag_just_started {
                let title = inner.thumbs[i].title.clone();
                debug_log(format_args!("[ptr] drag start {title}"));
            }
        }
        wl_pointer::Event::Button { button, state: btn_state, .. } => {
            use wayland_client::WEnum;
            let button = *button;
            let pressed = matches!(btn_state, WEnum::Value(wl_pointer::ButtonState::Pressed));
            if pressed {
                let idx = inner
                    .pointer_surface
                    .as_ref()
                    .and_then(|id| inner.thumb_by_surface.get(id).copied());
                if let Some(i) = idx {
                    // Right-click toggles the client's frozen state; no
                    // drag, no focus change. (Modifier state is not
                    // available: wl_keyboard only reports modifiers to the
                    // keyboard-focused client, and our layer surfaces
                    // never take focus.)
                    if button == 0x111 && inner.settings.pause_on_rightclick {
                        toggle_pause(&mut inner, i);
                    } else {
                    let middle = button == 0x112; // BTN_MIDDLE
                    inner.pointer_btn = Some((button, middle));
                    inner.drag_thumb = Some((i, middle));
                    debug_log(format_args!("[ptr] press btn={button:#x} -> {}", inner.thumbs[i].title));
                    if !middle {
                        if let Some(c) = inner.compositor.clone() {
                            inner.thumbs[i].arm_drag_input(&c, qh);
                        }
                    }
                    let t = &mut inner.thumbs[i];
                    t.drag = Some(Drag {
                        active: false,
                        dist: 0.0,
                        rx: t.x,
                        ry: t.y,
                    });
                    }
                }
            } else {
                // Release: finalize whichever thumb owns the drag, regardless
                // of which surface the pointer is over now.
                inner.pointer_btn = None;
                if let Some((di, middle)) = inner.drag_thumb.take() {
                    let mut moved_pos = None;
                    if let Some(t) = inner.thumbs.get_mut(di) {
                        t.disarm_drag_input();
                        let was_drag = t.drag.take().map(|d| d.active).unwrap_or(false);
                        if was_drag {
                            moved_pos = Some((t.title.clone(), t.x, t.y));
                        } else if middle {
                            t.pinned = !t.pinned;
                        } else {
                            ipc_mod::window_focus(&t.window_id);
                        }
                    }
                    if moved_pos.is_some() {
                        sync_positions(&mut inner);
                    }
                }
            }
        }
        _ => {}
    }
}

fn set_thumbnail_cursor(
    inner: &mut Inner,
    pointer: &wl_pointer::WlPointer,
    serial: u32,
    qh: &QueueHandle<ClientState>,
) {
    if inner.cursor_surface.is_none() {
        let (Some(compositor), Some(shm)) = (inner.compositor.as_ref(), inner.shm.as_ref()) else {
            eprintln!("[cursor] cannot create thumbnail cursor without compositor and shm");
            return;
        };
        const WIDTH: u32 = 16;
        const HEIGHT: u32 = 22;
        let Some(mut buf) = capture::make_shm_buf(shm, WIDTH, HEIGHT, wl_shm::Format::Argb8888, qh)
        else {
            eprintln!("[cursor] failed to allocate thumbnail cursor buffer");
            return;
        };

        let rows = [
            "#...............",
            "##..............",
            "#W#.............",
            "#WW#............",
            "#WWW#...........",
            "#WWWW#..........",
            "#WWWWW#.........",
            "#WWWWWW#........",
            "#WWWWWWW#.......",
            "#WWWWWWWW#......",
            "#WWWWWWWWW#.....",
            "#WWWWWWWWWW#....",
            "#WWWWWWWWWWW#...",
            "#WWWWWWWW#......",
            "#WW#WWWWWW#.....",
            "#W#..#WWWW#.....",
            "##...#WWWW#.....",
            "#.....#WWWW#....",
            "......#WWWW#....",
            ".......#WWWW#...",
            ".......#####....",
            "................",
        ];
        for (y, row) in rows.iter().enumerate() {
            for (x, pixel) in row.bytes().enumerate() {
                let color = match pixel {
                    b'#' => [0, 0, 0, 255],
                    b'W' => [255, 255, 255, 255],
                    _ => [0, 0, 0, 0],
                };
                let offset = (y * WIDTH as usize + x) * 4;
                buf.pixels_mut()[offset..offset + 4].copy_from_slice(&color);
            }
        }

        let cursor_surface = compositor.create_surface(qh, ());
        pointer.set_cursor(serial, Some(&cursor_surface), 0, 0);
        cursor_surface.attach(Some(&buf.buffer), 0, 0);
        cursor_surface.damage(0, 0, WIDTH as i32, HEIGHT as i32);
        cursor_surface.commit();
        inner.cursor_buf = Some(buf);
        inner.cursor_surface = Some(cursor_surface);
    } else if let Some(cursor_surface) = inner.cursor_surface.as_ref() {
        pointer.set_cursor(serial, Some(cursor_surface), 0, 0);
    }
}

// ---------------------------------------------------------------------------
// Thumb lifecycle
// ---------------------------------------------------------------------------

fn is_eve_title(title: &str) -> bool {
    title.starts_with("EVE - ")
}

/// Resolve the wl_output proxy + layout geometry for a thumbnail position.
/// Geometry comes from the IPC `outputs` table (matched by connector name);
/// `thumbnail_output` in config forces a specific connector.
/// Pick which enabled IPC output a thumbnail belongs on: the pinned
/// `thumbnail_output` name wins; "auto" uses the output containing
/// (x, y), falling back to the nearest output so off-screen saved
/// positions still land somewhere sane. Returns an index into `enabled`.
fn choose_ipc_output(enabled: &[IpcOutput], wanted: Option<&str>, x: f64, y: f64) -> Option<usize> {
    if let Some(name) = wanted {
        return enabled.iter().position(|o| o.name == name);
    }
    enabled
        .iter()
        .position(|o| x >= o.x && x < o.x + o.w && y >= o.y && y < o.y + o.h)
        .or_else(|| {
            // Position outside every output (stale layout, monitor
            // change): pick the output whose rect is nearest rather
            // than blindly the largest, so thumbnails land where the
            // user last had them.
            fn dist2(o: &IpcOutput, x: f64, y: f64) -> f64 {
                let dx = if x < o.x { o.x - x } else if x > o.x + o.w { x - (o.x + o.w) } else { 0.0 };
                let dy = if y < o.y { o.y - y } else if y > o.y + o.h { y - (o.y + o.h) } else { 0.0 };
                dx * dx + dy * dy
            }
            enabled
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| {
                    dist2(a, x, y).partial_cmp(&dist2(b, x, y)).unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(i, _)| i)
        })
}

/// Lowest saved-layout slot not already claimed, skipping slots whose
/// coordinates duplicate a claimed one (saved layouts can contain
/// duplicates; stacking two thumbnails is never intended). None when
/// every saved spot is taken.
fn claim_saved_spot(claimed: &std::collections::HashSet<usize>, slots: &[(f64, f64)]) -> Option<usize> {
    let occupied: std::collections::HashSet<(i64, i64)> = claimed
        .iter()
        .filter_map(|i| slots.get(*i))
        .map(|p| (p.0.round() as i64, p.1.round() as i64))
        .collect();
    (0..slots.len()).find(|i| {
        !claimed.contains(i) && {
            let p = slots[*i];
            !occupied.contains(&(p.0.round() as i64, p.1.round() as i64))
        }
    })
}

fn pick_output(inner: &Inner, x: f64, y: f64) -> Option<(wl_output::WlOutput, IpcOutput)> {
    let wanted = if inner.settings.output_name == "auto" {
        None
    } else {
        Some(inner.settings.output_name.as_str())
    };
    let enabled: Vec<IpcOutput> = inner.ipc_outputs.iter().filter(|o| o.enabled).cloned().collect();
    let chosen = enabled.get(choose_ipc_output(&enabled, wanted, x, y)?)?.clone();
    // Prefer the most recently bound wl_output with this connector
    // name: Umbriel can re-announce an output, and a stale wl_output
    // left in the map would otherwise be an arbitrary HashMap pick —
    // binding a layer surface to a dead output drops it on whatever
    // screen has focus.
    let proxy = inner
        .output_order
        .iter()
        .rev()
        .filter_map(|id| inner.outputs.get(id))
        .find(|(_, info)| info.name == chosen.name)
        .map(|(p, _)| p.clone())?;
    Some((proxy, chosen))
}

fn spawn_thumb(state: &ClientState, qh: &QueueHandle<ClientState>, entry: &Value) {
    let mut inner = state.inner.borrow_mut();
    let wid = entry
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if wid.is_empty() || inner.thumbs.iter().any(|t| t.window_id == wid) {
        return;
    }
    let title = entry
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !is_eve_title(&title) {
        return;
    }
    let (Some(compositor), Some(shm), Some(layer_shell), Some(src_mgr), Some(cap_mgr)) = (
        inner.compositor.clone(),
        inner.shm.clone(),
        inner.layer_shell.clone(),
        inner.src_mgr.clone(),
        inner.cap_mgr.clone(),
    ) else {
        eprintln!("[spawn] missing globals for {wid}");
        return;
    };
    let Some(handle) = inner
        .handles
        .values()
        .find(|h| h.identifier.as_deref() == Some(wid.as_str()))
        .map(|h| h.proxy.clone())
    else {
        eprintln!("[spawn] no handle for {wid} '{title}'");
        return;
    };

    let idx = inner.thumbs.len();
    // Claim the lowest unclaimed saved spot; a closed client's spot is
    // freed for the next spawn. A spot whose coordinates match an
    // already-claimed slot is skipped too: saved layouts can contain
    // duplicates (older bugs, manual edits) and stacking two thumbnails
    // on one spot is never intended. Thumbnails beyond the saved layout
    // fall back to the pre-spaced grid and append a fresh slot once
    // their final (clamped) position is known.
    let claimed: std::collections::HashSet<usize> = inner
        .thumbs
        .iter()
        .filter(|t| !t.hidden)
        .map(|t| t.pos_slot)
        .filter(|s| *s != usize::MAX)
        .collect();
    let fallback_pos = |inner: &Inner| {
        let n = inner.thumbs.len() as f64;
        (
            100.0 + (n % 4.0) * (inner.settings.thumb_w as f64 + 16.0),
            100.0 + (n / 4.0).floor() * (inner.settings.thumb_h as f64 + 16.0),
        )
    };
    // A thumb that will be hidden on arrival must not claim a saved
    // spot: with hide_active_client there is always one more client
    // than saved spots, so the extra would overflow onto the fallback
    // grid — which clamps into the pinned output's corner. Hidden
    // thumbs hold no slot; update_focus_state assigns one when they
    // become visible.
    let will_hide = inner.thumbs_hidden
        || inner.hidden_window.as_deref() == Some(wid.as_str());
    let (sx, sy, mut pos_slot) = if will_hide {
        let (fx, fy) = fallback_pos(&inner);
        (fx, fy, usize::MAX)
    } else {
        match claim_saved_spot(&claimed, &inner.settings.slot_positions) {
            Some(i) => {
                let p = inner.settings.slot_positions[i];
                (p.0, p.1, i)
            }
            None => {
                let (fx, fy) = fallback_pos(&inner);
                (fx, fy, usize::MAX)
            }
        }
    };
    let Some((output, out_geo)) = pick_output(&inner, sx, sy) else {
        eprintln!("[spawn] no output for {wid}");
        return;
    };
    // Saved positions can be off-output (old layouts, monitor changes);
    // pull them back inside so the thumbnail is never spawned invisible.
    let sx = sx.clamp(
        out_geo.x,
        out_geo.x + (out_geo.w as i32 - inner.settings.thumb_w).max(0) as f64,
    );
    let sy = sy.clamp(
        out_geo.y,
        out_geo.y + (out_geo.h as i32 - inner.settings.thumb_h).max(0) as f64,
    );
    if pos_slot == usize::MAX && !will_hide {
        pos_slot = inner.settings.slot_positions.len();
        inner.settings.slot_positions.push((sx, sy));
    }
    let scale = out_geo.scale.round().max(1.0) as i32;
    let w = inner.settings.thumb_w;
    let h = inner.settings.thumb_h;

    // Content+chrome pairs are created adjacently on the same layer, so
    // same-layer creation order keeps each thumbnail's chrome directly
    // above its own image (and whole thumbs stack by spawn order).
    let content_surface = compositor.create_surface(qh, ());
    let content_layer = layer_shell.get_layer_surface(
        &content_surface,
        Some(&output),
        Layer::Overlay,
        "fleetglass".to_string(),
        qh,
        (),
    );
    content_layer.set_anchor(Anchor::Top | Anchor::Left);
    content_layer.set_exclusive_zone(-1);
    content_layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    let content_viewport = inner.viewporter.as_ref().map(|vp| vp.get_viewport(&content_surface, qh, ()));
    {
        let empty = compositor.create_region(qh, ());
        content_surface.set_input_region(Some(&empty));
        empty.destroy();
    }

    let surface = compositor.create_surface(qh, ());
    if scale > 1 {
        surface.set_buffer_scale(scale);
    }
    let layer = layer_shell.get_layer_surface(
        &surface,
        Some(&output),
        Layer::Overlay,
        "fleetglass".to_string(),
        qh,
        (),
    );

    let disp_w = w * scale;
    let disp_h = h * scale;
    layer.set_size(w as u32, h as u32);
    layer.set_anchor(Anchor::Top | Anchor::Left);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    let lx = ((sx - out_geo.x) as i32).clamp(0, out_geo.w as i32);
    let ly = ((sy - out_geo.y) as i32).clamp(0, out_geo.h as i32);
    layer.set_margin(ly, 0, 0, lx);
    content_layer.set_margin(ly, 0, 0, lx);
    content_layer.set_size(w as u32, h as u32);
    surface.commit();
    content_surface.commit();

    // The controller must survive source/session teardown until the toplevel closes.
    let win_w = entry.get("w").and_then(|v| v.as_i64()).unwrap_or(0) as f64;
    let factor = capture::capture_scale_factor(w as f64, win_w);
    let scale_mgr = inner.capture_scale_mgr.clone();
    let handle_info = inner.handles.get_mut(&handle.id()).expect("handle was just resolved");
    let scale_control = if let Some(control) = &handle_info.scale_control {
        control.set_scale(factor);
        Some(control.clone())
    } else if !handle_info.capture_requested {
        let control = scale_mgr.map(|mgr| mgr.get_toplevel_scale(&handle, factor, qh, ()));
        if control.is_none() {
            eprintln!("[capture] Umbriel capture-scale protocol unavailable; using output resolution");
        }
        handle_info.scale_control = control.clone();
        control
    } else {
        None
    };
    handle_info.capture_requested = true;

    // Capture session for this window.
    let source = src_mgr.create_source(&handle, qh, ());
    let session = cap_mgr.create_session(
        &source,
        protocols::ext_image_copy_capture_manager_v1::Options::empty(),
        qh,
        (),
    );
    let cap = Capture::new(
        capture::CaptureDeps {
            src_mgr: src_mgr.clone(),
            cap_mgr: cap_mgr.clone(),
            handle: handle.clone(),
            scale_control,
            window_w: win_w,
        },
        source.clone(),
        session.clone(),
    );

    inner.session_to_thumb.insert(session.id(), idx);

    let t = Thumb {
        window_id: wid.clone(),
        title,
        pos_slot,
        x: sx,
        y: sy,
        w,
        h,
        base_w: w,
        base_h: h,
        pinned: false,
        minimized: false,
        active: false,
        hover: false,
        content_surface: content_surface.clone(),
        content_layer: content_layer.clone(),
        content_layer_id: content_layer.id(),
        content_mapped: false,
        content_viewport,
        img_x: 0,
        img_y: 0,
        img_w: w,
        img_h: h,
        chrome_key: None,
        img_dirty: false,
        surface: surface.clone(),
        surface_id: surface.id(),
        layer: layer.clone(),
        layer_id: layer.id(),
        mapped: false,
        buf_scale: scale,
        display: capture::make_shm_buf(&shm, disp_w as u32, disp_h as u32, wl_shm::Format::Argb8888, qh),
        disp_w,
        disp_h,
        out_origin: (out_geo.x as i32, out_geo.y as i32),
        out_size: (out_geo.w as i32, out_geo.h as i32),
        capture: Some(cap),
        drag: None,
        pointer_in: false,
        present_logged: false,
        border_color: inner.settings.border_color,
        show_label: inner.settings.show_overlay,
        hotkey: String::new(),
        hotkey_label: None,
        hotkey_key: String::new(),
        label: None,
        label_key: String::new(),
        hidden: false,
        paused: false,
        hide_buf: None,
        input_region: None,
        drag_region: None,
        unchanged_streak: 0,
        next_req: Instant::now() + Duration::from_millis(((idx * 25) % 100) as u64),
        jitter_state: 0x9e3779b97f4a7c15u64.wrapping_add(idx as u64),
        last_frame: None,
        last_presented_buf: None,
        content_needs_refresh: true,
        content_restore_pending: false,
    };
    inner.thumb_by_surface.insert(surface.id(), idx);
    inner.thumb_by_layer.insert(layer.id(), idx);
    inner.content_layer_to_thumb.insert(content_layer.id(), idx);
    inner.thumbs.push(t);
    inner.positions_dirty = true;
    eprintln!("[spawn] {} '{}' at {sx},{sy} {w}x{h}", wid, entry.get("title").and_then(|v| v.as_str()).unwrap_or(""));
}

/// Recreate one thumbnail's capture session at a new target width.
/// capture-scale is per-window and buffer_size is fixed at session
/// creation, so a thumbnail-size change requires a fresh session+buffer.
#[allow(dead_code)] // invoked by the phase-3 settings dialog
/// Record the capture buffer backend for the settings dialog, which is a
/// separate process and cannot see runtime state otherwise.
fn write_capture_status(backend: &str) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = fleetglass::config_dir().join("capture-status.json");
    let _ = std::fs::write(
        path,
        format!("{{\"backend\":\"{backend}\",\"ts\":{secs}}}"),
    );
}

fn clear_capture_buffers(cap: &mut Capture) -> Option<ObjectId> {
    let frame_id = cap.active_frame.take().map(|frame| {
        let id = frame.id();
        frame.destroy();
        id
    });
    for mut b in cap.bufs.drain(..) {
        b.storage.destroy_protocol();
    }
    cap.buf_w = 0;
    cap.buf_h = 0;
    cap.pending = false;
    cap.ready = false;
    cap.failed = None;
    cap.req_at = None;
    cap.pending_wait_logged = false;
    cap.active_buf = usize::MAX;
    cap.ready_buf = usize::MAX;
    cap.frame_damage.clear();
    cap.damage_tracked = false;
    frame_id
}

fn respawn_capture(inner: &mut Inner, idx: usize, target_w: f64, qh: &QueueHandle<ClientState>) {
    let Some(deps) = inner
        .thumbs
        .get(idx)
        .and_then(|t| t.capture.as_ref())
        .map(|c| c.deps.clone())
    else {
        return;
    };
    if let Some(scale_control) = &deps.scale_control {
        scale_control.set_scale(capture::capture_scale_factor(target_w, deps.window_w));
    }
    let Some(t) = inner.thumbs.get_mut(idx) else { return };
    t.img_dirty = true;
    t.chrome_key = None;
    t.last_frame = None;
    t.last_presented_buf = None;
    t.content_needs_refresh = true;
    t.content_restore_pending = false;
    let Some(cap) = t.capture.as_mut() else { return };
    if let Some(fid) = clear_capture_buffers(cap) {
        inner.frame_to_thumb.remove(&fid);
    }
    let old_session = cap.session.id();
    cap.session.destroy();
    cap.source.destroy();
    cap.constraints = capture::CaptureConstraints::default();
    cap.needs_reallocation = false;
    cap.stopped = false;
    let source = deps.src_mgr.create_source(&deps.handle, qh, ());
    let session = deps.cap_mgr.create_session(
        &source,
        protocols::ext_image_copy_capture_manager_v1::Options::empty(),
        qh,
        (),
    );
    cap.source = source;
    cap.session = session.clone();
    inner.session_to_thumb.remove(&old_session);
    inner.session_to_thumb.insert(session.id(), idx);
}

/// Apply a new global thumbnail size: resize layer surfaces and respawn
/// every capture session at the matching capture scale. Called by the
/// phase-3 settings dialog when thumbnail_width/height change.
#[allow(dead_code)]
fn resize_thumbs(inner: &mut Inner, w: i32, h: i32, qh: &QueueHandle<ClientState>) {
    inner.settings.thumb_w = w;
    inner.settings.thumb_h = h;
    let shm = inner.shm.clone();
    let n = inner.thumbs.len();
    for i in 0..n {
        if let (Some(t), Some(shm)) = (inner.thumbs.get_mut(i), shm.clone()) {
            t.base_w = w;
            t.base_h = h;
            t.set_size(w, h, qh, &shm);
        }
        respawn_capture(inner, i, w as f64, qh);
    }
}

/// Layer surfaces are bound to their wl_output at creation, so switching
/// Tear down a capture session: in-flight frame, session, source, and
/// every buffer's protocol objects. The wl_buffer/dmabuf backing is
/// released by Drop; destroy requests must be sent first.
fn teardown_capture(
    frame_to_thumb: &mut HashMap<ObjectId, usize>,
    session_to_thumb: &mut HashMap<ObjectId, usize>,
    cap: &mut Capture,
) {
    if let Some(fid) = clear_capture_buffers(cap) {
        frame_to_thumb.remove(&fid);
    }
    cap.session.destroy();
    cap.source.destroy();
    session_to_thumb.remove(&cap.session.id());
}

/// `thumbnail_output` means destroying every thumbnail and respawning on
/// the new output. Each thumb keeps its position relative to its old
/// output's origin so the layout survives the move.
fn respawn_thumbs_for_output(inner: &mut Inner) {
    let enabled: Vec<IpcOutput> = inner.ipc_outputs.iter().filter(|o| o.enabled).cloned().collect();
    if enabled.is_empty() {
        return;
    }
    let wanted = inner.settings.output_name.clone();
    let target = if wanted == "auto" {
        // "auto" re-derives the output from each thumb's position; nothing
        // to move explicitly, but positions may now sit on a different
        // output — leave them and let pick_output re-place on respawn.
        None
    } else {
        enabled.iter().find(|o| o.name == wanted).cloned()
    };
    // Refresh slot_positions from live thumbs first: slot i mirrors
    // thumbs[i], and the shift below updates both.
    sync_positions(inner);
    // Shift every slot by (new origin - old containing origin) so the
    // layout survives the move. Two passes: compute shifts immutably,
    // then apply to both thumb and its mirrored slot.
    if let Some(dst) = &target {
        let shifts: Vec<(usize, f64, f64)> = inner
            .thumbs
            .iter()
            .enumerate()
            .filter_map(|(i, t)| {
                let old = enabled
                    .iter()
                    .find(|o| t.x >= o.x && t.x < o.x + o.w && t.y >= o.y && t.y < o.y + o.h)
                    .or_else(|| {
                        enabled
                            .iter()
                            .min_by(|a, b| {
                                let da = (t.x - (a.x + a.w / 2.0)).powi(2)
                                    + (t.y - (a.y + a.h / 2.0)).powi(2);
                                let db = (t.x - (b.x + b.w / 2.0)).powi(2)
                                    + (t.y - (b.y + b.h / 2.0)).powi(2);
                                da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                            })
                    })?;
                Some((i, dst.x - old.x, dst.y - old.y))
            })
            .collect();
        for (i, dx, dy) in shifts {
            let t = &mut inner.thumbs[i];
            t.x += dx;
            t.y += dy;
            let slot = t.pos_slot;
            if let Some(s) = inner.settings.slot_positions.get_mut(slot) {
                s.0 += dx;
                s.1 += dy;
            }
        }
    }
    // Tear down every thumb: surfaces, viewports, regions, capture session.
    for mut t in inner.thumbs.drain(..) {
        if let Some(mut cap) = t.capture.take() {
            teardown_capture(
                &mut inner.frame_to_thumb,
                &mut inner.session_to_thumb,
                &mut cap,
            );
        }
        // Role objects must die before their wl_surface: the viewport and
        // both layer surfaces are roles; destroying a surface first is a
        // protocol error that kills the client.
        if let Some(vp) = t.content_viewport.take() {
            vp.destroy();
        }
        t.content_layer.destroy();
        t.layer.destroy();
        if let Some(r) = t.input_region.take() {
            r.destroy();
        }
        if let Some(r) = t.drag_region.take() {
            r.destroy();
        }
        t.content_surface.destroy();
        t.surface.destroy();
        eprintln!("[respawn] {}", t.window_id);
    }
    inner.thumb_by_surface.clear();
    inner.thumb_by_layer.clear();
    inner.content_layer_to_thumb.clear();
    inner.session_to_thumb.clear();
    inner.frame_to_thumb.clear();
    inner.hidden_window = None;
    inner.active_window = None;
    inner.positions_dirty = true;
}

/// Window ids that should have thumbnails: entries with an id and an
/// EVE-style title. Duplicate ids are kept (contains() semantics are
/// all the caller needs).
fn live_window_ids(windows: &[Value]) -> Vec<String> {
    windows
        .iter()
        .filter_map(|w| w.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .filter(|id| {
            windows
                .iter()
                .find(|w| w.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
                .and_then(|w| w.get("title").and_then(|v| v.as_str()))
                .map(is_eve_title)
                .unwrap_or(false)
        })
        .collect()
}

/// Indices of thumbs whose window is no longer live, ascending.
fn gone_indices(thumb_ids: &[String], live: &[String]) -> Vec<usize> {
    thumb_ids
        .iter()
        .enumerate()
        .filter(|(_, id)| !live.contains(*id))
        .map(|(i, _)| i)
        .collect()
}

fn latest_window_snapshot(rx: &mpsc::Receiver<Vec<Value>>) -> Option<Vec<Value>> {
    rx.try_iter().last()
}

fn apply_windows_snapshot(state: &ClientState, qh: &QueueHandle<ClientState>, windows: &[Value]) {
    let live = live_window_ids(windows);
    // Remove thumbs whose windows vanished.
    let mut inner = state.inner.borrow_mut();
    let gone: Vec<usize> = gone_indices(
        &inner.thumbs.iter().map(|t| t.window_id.clone()).collect::<Vec<_>>(),
        &live,
    );
    let removed_any = !gone.is_empty();
    for i in gone.into_iter().rev() {
        let mut t = inner.thumbs.remove(i);
        inner.thumb_by_surface.remove(&t.surface_id);
        inner.thumb_by_layer.remove(&t.layer_id);
        inner.content_layer_to_thumb.remove(&t.content_layer_id);
        // Capture session must be destroyed explicitly: leaking it keeps
        // objects alive on a dead toplevel and can get the wayland
        // connection killed by the compositor.
        if let Some(mut cap) = t.capture.take() {
            let im = &mut *inner;
            teardown_capture(
                &mut im.frame_to_thumb,
                &mut im.session_to_thumb,
                &mut cap,
            );
        }
        // Role objects before surfaces (same ordering rule as respawn).
        if let Some(vp) = t.content_viewport.take() {
            vp.destroy();
        }
        t.content_layer.destroy();
        t.layer.destroy();
        if let Some(r) = t.input_region.take() {
            r.destroy();
        }
        if let Some(r) = t.drag_region.take() {
            r.destroy();
        }
        t.content_surface.destroy();
        t.surface.destroy();
        eprintln!("[remove] {}", t.window_id);
    }
    // Reindex maps after removal.
    let (mut surf_ins, mut lay_ins, mut cont_ins, mut sess_ins) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (i, t) in inner.thumbs.iter().enumerate() {
        surf_ins.push((t.surface_id.clone(), i));
        lay_ins.push((t.layer_id.clone(), i));
        cont_ins.push((t.content_layer_id.clone(), i));
        if let Some(c) = &t.capture {
            sess_ins.push((c.session.id(), i));
        }
    }
    inner.thumb_by_surface = surf_ins.into_iter().collect();
    inner.thumb_by_layer = lay_ins.into_iter().collect();
    inner.content_layer_to_thumb = cont_ins.into_iter().collect();
    inner.session_to_thumb = sess_ins.into_iter().collect();
    // Thumb indices shifted after removal; rebuild frame routing too.
    // At most one frame is in flight per capture, so active_frame is
    // the only entry each thumb can contribute.
    inner.frame_to_thumb = inner
        .thumbs
        .iter()
        .enumerate()
        .filter_map(|(i, t)| {
            t.capture
                .as_ref()?
                .active_frame
                .as_ref()
                .map(|f| (f.id(), i))
        })
        .collect();
    // A drag owned by a removed thumb must not latch onto a shifted
    // index; the per-thumb stale drag is disarmed by the tick loop.
    if removed_any {
        inner.drag_thumb = None;
    }
    // Track the focused EVE client for border + hide_active_client.
    let active_id = windows
        .iter()
        .filter(|w| {
            w.get("title")
                .and_then(|v| v.as_str())
                .map(is_eve_title)
                .unwrap_or(false)
        })
        .find(|w| {
            w.get("active").and_then(|v| v.as_bool()).unwrap_or(false)
                || w.get("focused").and_then(|v| v.as_bool()).unwrap_or(false)
        })
        .and_then(|w| w.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()));
    inner.active_window = active_id.clone();
    for w in windows {
        if let Some(id) = w.get("id").and_then(|v| v.as_str()) {
            if let Some(t) = inner.thumbs.iter_mut().find(|t| t.window_id == id) {
                t.minimized = w.get("minimized").and_then(|v| v.as_bool()).unwrap_or(false);
            }
        }
    }
    update_focus_state(&mut inner, active_id, qh);
    drop(inner);
    // Spawn new ones (spawn_thumb re-borrows).
    for w in windows {
        spawn_thumb(state, qh, w);
    }
    // New thumbs need focus state applied too.
    let active = state.inner.borrow().active_window.clone();
    let mut inner = state.inner.borrow_mut();
    update_focus_state(&mut inner, active, qh);
    reconcile_hotkeys(&mut inner);
}

/// Effective hotkey assignment key for a title: clients grouped into an
/// account share the group's digit (stored under "group:<acct>"), solo
/// clients use their own title.
fn hk_key(settings: &Settings, title: &str) -> String {
    match settings.hotkey_groups.get(title) {
        Some(g) if !g.is_empty() => format!("group:{g}"),
        _ => title.to_string(),
    }
}

/// Give every live hotkey key (solo title or account group) a stable
/// digit. Digits stick across window open/close, reordering, and
/// restarts; entries for absent keys stay reserved, and a digit held by
/// an absent key is evicted only when all 9 are taken so live clients
/// always win.
fn reconcile_hotkeys(inner: &mut Inner) {
    // The settings dialog can rewrite hotkey_keys/hotkey_groups at any
    // time; the config watcher only polls every 500 ms. Fold the on-disk
    // state in before assigning so save_hotkey_keys can't clobber a
    // just-applied edit with a stale in-memory map.
    let cfg_path = fleetglass::config_dir().join("config.json");
    if let Ok(text) = std::fs::read_to_string(&cfg_path) {
        if text != inner.cfg_text && serde_json::from_str::<Value>(&text).is_ok() {
            let fresh = settings_from_str(&text);
            inner.settings.hotkey_keys = fresh.hotkey_keys;
            inner.settings.hotkey_groups = fresh.hotkey_groups;
        }
    }
    let mut keys: Vec<String> = Vec::new();
    for t in &inner.thumbs {
        let k = hk_key(&inner.settings, &t.title);
        if !keys.contains(&k) {
            keys.push(k);
        }
    }
    if assign_hotkey_digits(&keys, &mut inner.settings.hotkey_keys) {
        if let Some(s) = save_hotkey_keys(&inner.settings.hotkey_keys) {
            inner.cfg_text = s;
        }
        eprintln!("[hotkeys] digit assignments: {:?}", inner.settings.hotkey_keys);
    }
}

/// Assign the lowest free digit (1-9) to each key missing one, in
/// order. `keys` are effective assignment keys (titles or "group:<acct>").
/// Existing assignments are never changed and digits reserved by absent
/// keys stay taken, unless every digit is taken: then a digit held by an
/// absent key is evicted (deterministically) so live clients always get
/// one. Returns true if anything was assigned.
fn assign_hotkey_digits(keys_in: &[String], keys: &mut HashMap<String, u8>) -> bool {
    let live: std::collections::HashSet<&str> =
        keys_in.iter().map(String::as_str).collect();
    let mut assigned = false;
    for key_name in keys_in {
        if keys.contains_key(key_name) {
            continue;
        }
        let used: Vec<u8> = keys.values().copied().collect();
        if let Some(d) = (1u8..=9).find(|d| !used.contains(d)) {
            keys.insert(key_name.clone(), d);
            assigned = true;
            continue;
        }
        // All 9 digits taken. Evict the alphabetically-first absent
        // key's digit; a returning client then competes for a free
        // slot like any newcomer.
        let mut absent: Vec<(&String, u8)> = keys
            .iter()
            .filter(|(k, _)| !live.contains(k.as_str()))
            .map(|(k, v)| (k, *v))
            .collect();
        absent.sort();
        if let Some((victim, d)) = absent.into_iter().next() {
            let victim = victim.clone();
            keys.remove(&victim);
            keys.insert(key_name.clone(), d);
            assigned = true;
        }
    }
    assigned
}

/// Apply active-border + hide_active_client state to all thumbnails.
/// When the hidden client changes, the old and new hidden thumbs swap
/// positions first so the gap stays put (matches Python behavior).
fn update_focus_state(inner: &mut Inner, active_id: Option<String>, qh: &QueueHandle<ClientState>) {
    let (shm, compositor) = match (&inner.shm, &inner.compositor) {
        (Some(s), Some(c)) => (s.clone(), c.clone()),
        _ => return,
    };
    let hide_active = inner.settings.hide_active;
    let new_hidden = if hide_active { active_id.clone() } else { None };
    if inner.hidden_window != new_hidden {
        if let (Some(old_id), Some(new_id)) = (inner.hidden_window.clone(), new_hidden.clone()) {
            let oi = inner.thumbs.iter().position(|t| t.window_id == old_id);
            let ni = inner.thumbs.iter().position(|t| t.window_id == new_id);
            if let (Some(oi), Some(ni)) = (oi, ni) {
                let (ox, oy) = (inner.thumbs[oi].x, inner.thumbs[oi].y);
                let (nx, ny) = (inner.thumbs[ni].x, inner.thumbs[ni].y);
                if !inner.thumbs[oi].pinned && !inner.thumbs[ni].pinned {
                    inner.thumbs[oi].set_pos(nx, ny);
                    inner.thumbs[ni].set_pos(ox, oy);
                    // Swap layout slots too: the newly visible thumb
                    // takes over the newly hidden thumb's spot.
                    let (lo, hi) = if oi < ni { (oi, ni) } else { (ni, oi) };
                    let (left, right) = inner.thumbs.split_at_mut(hi);
                    std::mem::swap(&mut left[lo].pos_slot, &mut right[0].pos_slot);
                    sync_positions(inner);
                }
            }
        }
        inner.hidden_window = new_hidden.clone();
    }
    for t in inner.thumbs.iter_mut() {
        t.active = Some(&t.window_id) == active_id.as_ref();
        let want_hidden = inner.thumbs_hidden
            || new_hidden.as_ref() == Some(&t.window_id);
        t.set_hidden(want_hidden, &shm, &compositor, qh);
    }
    // Hidden thumbnails release their layout slot; visible ones without
    // a slot reclaim the lowest free spot (skipping spots already
    // occupied by another visible thumb) so only shown thumbnails hold
    // saved positions.
    let mut slots_changed = false;
    let mut claimed: std::collections::HashSet<usize> = inner
        .thumbs
        .iter()
        .filter(|t| !t.hidden)
        .filter_map(|t| (t.pos_slot != usize::MAX).then_some(t.pos_slot))
        .collect();
    for t in inner.thumbs.iter_mut() {
        if t.hidden && t.pos_slot != usize::MAX {
            t.pos_slot = usize::MAX;
            slots_changed = true;
        }
    }
    for i in 0..inner.thumbs.len() {
        if inner.thumbs[i].hidden || inner.thumbs[i].pos_slot != usize::MAX {
            continue;
        }
        let occupied: std::collections::HashSet<(i64, i64)> = inner
            .thumbs
            .iter()
            .enumerate()
            .filter(|(j, o)| *j != i && !o.hidden)
            .map(|(_, o)| (o.x.round() as i64, o.y.round() as i64))
            .collect();
        let free = (0..inner.settings.slot_positions.len()).find(|s| {
            !claimed.contains(s) && {
                let p = inner.settings.slot_positions[*s];
                !occupied.contains(&(p.0.round() as i64, p.1.round() as i64))
            }
        });
        match free {
            Some(s) => {
                inner.thumbs[i].pos_slot = s;
                claimed.insert(s);
                let p = inner.settings.slot_positions[s];
                inner.thumbs[i].set_pos(p.0, p.1);
                slots_changed = true;
            }
            None => {
                let p = (inner.thumbs[i].x, inner.thumbs[i].y);
                inner.thumbs[i].pos_slot = inner.settings.slot_positions.len();
                inner.settings.slot_positions.push(p);
                slots_changed = true;
            }
        }
    }
    if slots_changed {
        inner.positions_dirty = true;
    }
}

/// Bind every advertised global we care about. The initial `global` events
/// are swallowed by registry_queue_init's roundtrip (recorded in
/// GlobalListContents but not forwarded to Dispatch), so we enumerate the
/// list ourselves; late announcements still arrive via Dispatch<WlRegistry>.
fn bind_initial_globals(
    globals: &wayland_client::globals::GlobalList,
    qh: &QueueHandle<ClientState>,
    inner: &mut Inner,
) {
    let registry = globals.registry();
    for g in globals.contents().clone_list() {
        eprintln!("[global] {} v{} name={}", g.interface, g.version, g.name);
        match g.interface.as_str() {
            "wl_compositor" if inner.compositor.is_none() => {
                inner.compositor = Some(registry.bind::<wl_compositor::WlCompositor, _, _>(
                    g.name, g.version.min(6), qh, (),
                ));
            }
            "wl_shm" if inner.shm.is_none() => {
                inner.shm = Some(registry.bind::<wl_shm::WlShm, _, _>(g.name, g.version.min(1), qh, ()));
            }
            "wl_seat" if inner.seat.is_none() => {
                inner.seat = Some(registry.bind::<wl_seat::WlSeat, _, _>(g.name, g.version.min(7), qh, ()));
            }
            "wl_output" => {
                let o = registry.bind::<wl_output::WlOutput, _, _>(g.name, g.version.min(4), qh, ());
                inner.outputs.insert(o.id(), (o.clone(), OutputInfo::default()));
                inner.output_order.push(o.id());
            }
            "zwlr_layer_shell_v1" if inner.layer_shell.is_none() => {
                inner.layer_shell = Some(registry.bind::<ZwlrLayerShellV1, _, _>(g.name, g.version.min(5), qh, ()));
            }
            "ext_foreign_toplevel_list_v1" if inner.tl.is_none() => {
                inner.tl = Some(registry.bind::<ExtForeignToplevelListV1, _, _>(g.name, g.version.min(1), qh, ()));
            }
            "ext_foreign_toplevel_image_capture_source_manager_v1" if inner.src_mgr.is_none() => {
                inner.src_mgr = Some(registry.bind::<ExtForeignToplevelImageCaptureSourceManagerV1, _, _>(
                    g.name, g.version.min(1), qh, (),
                ));
            }
            "ext_image_copy_capture_manager_v1" if inner.cap_mgr.is_none() => {
                inner.cap_mgr = Some(registry.bind::<ExtImageCopyCaptureManagerV1, _, _>(
                    g.name, g.version.min(1), qh, (),
                ));
            }
            "wp_viewporter" if inner.viewporter.is_none() => {
                inner.viewporter = Some(registry.bind::<WpViewporter, _, _>(
                    g.name, g.version.min(1), qh, (),
                ));
            }
            "zwp_linux_dmabuf_v1" if inner.dmabuf.is_none() => {
                inner.dmabuf = Some(registry.bind::<ZwpLinuxDmabufV1, _, _>(
                    g.name, g.version.min(5), qh, (),
                ));
            }
            "umbriel_global_shortcuts_manager_v1" if inner.sc_mgr.is_none() => {
                inner.sc_mgr = Some(registry.bind::<UmbrielGlobalShortcutsManagerV1, _, _>(
                    g.name, g.version.min(1), qh, (),
                ));
            }
            "umbriel_capture_scale_manager_v1" if inner.capture_scale_mgr.is_none() => {
                inner.capture_scale_mgr = Some(registry.bind::<UmbrielCaptureScaleManagerV1, _, _>(
                    g.name, g.version.min(1), qh, (),
                ));
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Main loop
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Global hotkeys (umbriel_global_shortcuts_manager_v1)
// ---------------------------------------------------------------------------

/// (shortcut id, description, key) — triggers are built from the configured
/// modifier set: arrows cycle, digits focus the client assigned that digit.
const HK_BINDINGS: &[(&str, &str, &str)] = &[
    ("cycle-next", "Cycle to next EVE client", "Right"),
    ("cycle-prev", "Cycle to previous EVE client", "Left"),
    ("toggle-visibility", "Show or hide thumbnails", "h"),
    ("index-0", "Focus client 1", "1"),
    ("index-1", "Focus client 2", "2"),
    ("index-2", "Focus client 3", "3"),
    ("index-3", "Focus client 4", "4"),
    ("index-4", "Focus client 5", "5"),
    ("index-5", "Focus client 6", "6"),
    ("index-6", "Focus client 7", "7"),
    ("index-7", "Focus client 8", "8"),
    ("index-8", "Focus client 9", "9"),
];

/// Umbriel chord syntax uses "Ctrl+Alt+Right"-style names; our trigger
/// grammar uses "CTRL+ALT+Right". Map modifier tokens, keep the key.
fn hk_chord(mods: &str, key: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for m in mods.split('+') {
        parts.push(match m {
            "CTRL" | "CONTROL" => "Ctrl",
            "ALT" => "Alt",
            "SHIFT" => "Shift",
            "LOGO" | "SUPER" | "META" => "Super",
            _ => return None, // NUM etc: no chord equivalent
        });
    }
    if parts.is_empty() {
        return None; // bare key would fire on every press
    }
    parts.push(match key {
        "Right" => "Right",
        "Left" => "Left",
        other => other,
    });
    Some(parts.join("+"))
}

/// Write [global_shortcuts.fleetglass] overrides into Umbriel's config.toml.
/// Approved triggers are sticky in the compositor's grant store, so the
/// only way to change a bound chord post-approval is a config override —
/// which resolve() checks before the stored trigger. Umbriel reloads its
/// config live and rebinds affected sessions.
fn write_umbriel_overrides(mods: &str) {
    // Runtime HOME, not env!("HOME"): the nix build sandbox bakes
    // /homeless-shelter into compile-time env! values.
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    let path = format!("{home}/.config/umbriel/config.toml");
    let original = std::fs::read_to_string(&path).unwrap_or_default();
    let mut text = original.clone();
    // Drop any existing fleetglass section (duplicate TOML tables are a
    // load error, so we must replace rather than append blindly).
    let mut out = String::with_capacity(text.len() + 512);
    let mut skip = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') {
            skip = trimmed.starts_with("[global_shortcuts.fleetglass]")
                || trimmed.starts_with("[global_shortcuts.\"fleetglass\"]");
        }
        if !skip {
            out.push_str(line);
            out.push('\n');
        }
    }
    text = out.trim_end().to_string();
    text.push('\n');
    let mut section = String::from("\n[global_shortcuts.fleetglass]\n");
    let mut any = false;
    for (id, _desc, key) in HK_BINDINGS {
        if let Some(chord) = hk_chord(mods, key) {
            section.push_str(&format!("\"{id}\" = \"{chord}\"\n"));
            any = true;
        }
    }
    if !any {
        eprintln!("[hotkeys] hotkey_mods '{mods}' has no chord mapping — overrides not written");
        return;
    }
    text.push_str(&section);
    // Umbriel cancels a pending approval prompt on any config reload, so
    // never rewrite the file with identical content.
    if text == original {
        return;
    }
    if let Some(parent) = std::path::Path::new(&path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::write(&path, &text) {
        Ok(()) => eprintln!("[hotkeys] wrote umbriel overrides for mods={mods}"),
        Err(e) => eprintln!("[hotkeys] could not write {}: {e}", path),
    }
}

fn shortcut_cred_path() -> String {
    fleetglass::config_dir().join("umbriel-shortcuts.json").to_string_lossy().to_string()
}

fn load_shortcut_credential() -> Option<String> {
    let text = std::fs::read_to_string(shortcut_cred_path()).ok()?;
    serde_json::from_str::<Value>(&text)
        .ok()?
        .get("credential")?
        .as_str()
        .map(|s| s.to_string())
}

fn save_shortcut_credential(token: &str) {
    let path = shortcut_cred_path();
    if let Some(dir) = std::path::Path::new(&path).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(s) = serde_json::to_string(&serde_json::json!({"credential": token})) {
        let _ = std::fs::write(&path, s);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
}

/// qh-taking wrapper: session creation requires the queue handle.
fn init_hotkeys_qh(inner: &mut Inner, qh: &QueueHandle<ClientState>) {
    let Some(mgr) = inner.sc_mgr.clone() else {
        eprintln!("[hotkeys] umbriel_global_shortcuts_manager_v1 unavailable — disabled");
        return;
    };
    if inner.sc_session.is_some() {
        return;
    }
    let session = mgr.create_session("fleetglass".to_string(), qh, ());
    let mods = inner.settings.hotkey_mods.clone();
    for (id, desc, key) in HK_BINDINGS {
        session.add_shortcut(
            id.to_string(),
            desc.to_string(),
            format!("{mods}+{key}"),
        );
    }
    inner.sc_session = Some(session.clone());
    inner.sc_req = 0;
    if let Some(cred) = load_shortcut_credential() {
        inner.sc_req += 1;
        session.restore(inner.sc_req, cred);
        eprintln!("[hotkeys] restoring credential");
    } else {
        inner.sc_req += 1;
        session.bind(inner.sc_req);
        eprintln!("[hotkeys] no credential — requesting approval");
    }
}

fn destroy_hotkeys(inner: &mut Inner) {
    if let Some(s) = inner.sc_session.take() {
        s.destroy();
    }
}

/// Thumbnail indices in on-screen order (x, then y) — the ordering for
/// arrow-key cycling. Digit hotkeys use the persistent title->digit map
/// instead, so they survive reordering.
fn thumb_order(inner: &Inner) -> Vec<usize> {
    let mut order: Vec<usize> = (0..inner.thumbs.len()).collect();
    order.sort_by(|&a, &b| {
        inner.thumbs[a]
            .x
            .partial_cmp(&inner.thumbs[b].x)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(
                inner.thumbs[a]
                    .y
                    .partial_cmp(&inner.thumbs[b].y)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
    });
    order
}

/// Recompute each thumbnail's hotkey badge from its assigned digit.
/// Runs every tick; string compares make steady-state cost trivial.
/// "CTRL+ALT" -> "Ctrl+Alt" for badge text.
fn hk_mods_display(mods: &str) -> String {
    mods.split('+')
        .map(|m| {
            let mut c = m.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str().to_lowercase().as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

fn refresh_hotkey_labels(inner: &mut Inner) {
    let enabled = inner.settings.hotkeys_enabled && inner.settings.show_hotkey_overlay;
    let mods = hk_mods_display(&inner.settings.hotkey_mods);
    for t in inner.thumbs.iter_mut() {
        let paused = inner.settings.paused_clients.contains(&t.title);
        if t.paused != paused {
            t.paused = paused;
            t.chrome_key = None; // force chrome rebuild for dim/PILL
        }
        let label = if enabled {
            let key = hk_key(&inner.settings, &t.title);
            inner
                .settings
                .hotkey_keys
                .get(&key)
                .map(|d| format!("{mods}+{d}"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        if t.hotkey != label {
            t.hotkey = label;
            t.chrome_key = None; // force chrome rebuild to draw/clear the bar
        }
    }
}

/// Focus the client a shortcut id refers to. Digits resolve through the
/// persistent title->digit map (stable across reordering); arrows cycle
/// thumbnails in on-screen order relative to the active client.
fn fire_hotkey(inner: &mut Inner, id: &str, qh: &QueueHandle<ClientState>) {
    // Auto-repeat guard: one switch per 250 ms.
    let now = Instant::now();
    if let Some(last) = inner.last_hotkey_fire {
        if now.duration_since(last) < Duration::from_millis(250) {
            return;
        }
    }
    inner.last_hotkey_fire = Some(now);

    if id == "toggle-visibility" {
        toggle_thumbnails_visibility(inner, qh, "hotkey");
        return;
    }

    let ids: Vec<String> = thumb_order(inner)
        .iter()
        .map(|&i| inner.thumbs[i].window_id.clone())
        .collect();
    if ids.is_empty() {
        return;
    }
    let target = if id == "cycle-next" || id == "cycle-prev" {
        let step: isize = if id == "cycle-next" { 1 } else { -1 };
        match inner
            .active_window
            .as_ref()
            .and_then(|aw| ids.iter().position(|w| w == aw))
        {
            Some(i) => ids[(i as isize + step).rem_euclid(ids.len() as isize) as usize].clone(),
            None => {
                if step > 0 { ids[0].clone() } else { ids[ids.len() - 1].clone() }
            }
        }
    } else if let Some(rest) = id.strip_prefix("index-") {
        // index-N focuses whichever live thumbnail owns digit N+1.
        match rest.parse::<usize>().ok().filter(|i| *i < 9) {
            Some(i) => {
                let digit = (i + 1) as u8;
                match inner
                    .thumbs
                    .iter()
                    .find(|t| {
                        let key = hk_key(&inner.settings, &t.title);
                        inner.settings.hotkey_keys.get(&key) == Some(&digit)
                    })
                {
                    Some(t) => t.window_id.clone(),
                    None => return,
                }
            }
            None => return,
        }
    } else {
        return;
    };
    eprintln!("[hotkey] {id} -> {target}");
    ipc_mod::window_focus(&target);
}

fn toggle_thumbnails_visibility(
    inner: &mut Inner,
    qh: &QueueHandle<ClientState>,
    source: &str,
) {
    inner.thumbs_hidden = !inner.thumbs_hidden;
    let hidden = inner.thumbs_hidden;
    let active = inner.active_window.clone();
    update_focus_state(inner, active, qh);
    eprintln!("[{source}] thumbnails {}", if hidden { "hidden" } else { "shown" });
}

/// Flip thumb i's paused state (persisted per title) and repaint chrome.
fn toggle_pause(inner: &mut Inner, i: usize) {
    let Some(t) = inner.thumbs.get(i) else { return };
    let title = t.title.clone();
    if !inner.settings.paused_clients.remove(&title) {
        inner.settings.paused_clients.insert(title.clone());
    }
    let paused = inner.settings.paused_clients.contains(&title);
    if let Some(t) = inner.thumbs.get_mut(i) {
        t.paused = paused;
        t.chrome_key = None;
    }
    if let Some(s) = save_paused_clients(&inner.settings.paused_clients) {
        inner.cfg_text = s;
    }
    eprintln!("[pause] {} {}", if paused { "froze" } else { "resumed" }, title);
}

/// Drain fired shortcut ids and dispatch them.
fn drain_hotkeys(inner: &mut Inner, qh: &QueueHandle<ClientState>) {
    for id in std::mem::take(&mut inner.hotkey_actions) {
        fire_hotkey(inner, &id, qh);
    }
}

/// Reload config.json after the settings dialog rewrites it and apply
/// whatever changed live. Thumbnail size changes rebuild surfaces and
/// respawn capture sessions; everything else is picked up next tick.
fn apply_config_reload(
    state: &ClientState,
    qh: &QueueHandle<ClientState>,
    text: &str,
    windows: &[Value],
) {
    let new = settings_from_str(text);
    let mut inner = state.inner.borrow_mut();
    inner.cfg_text = text.to_string();
    let size_changed =
        new.thumb_w != inner.settings.thumb_w || new.thumb_h != inner.settings.thumb_h;
    let hk_changed = new.hotkeys_enabled != inner.settings.hotkeys_enabled
        || new.hotkey_mods != inner.settings.hotkey_mods;
    let out_changed = new.output_name != inner.settings.output_name;
    let (w, h) = (new.thumb_w, new.thumb_h);
    let hk_enabled = new.hotkeys_enabled;
    inner.settings = new;
    let (bc, sl) = (inner.settings.border_color, inner.settings.show_overlay);
    for t in inner.thumbs.iter_mut() {
        t.border_color = bc;
        t.show_label = sl;
        t.chrome_key = None; // force border/label redraw
    }
    if size_changed {
        resize_thumbs(&mut inner, w, h, qh);
        eprintln!("[config] thumbnail size -> {w}x{h}");
    }
    if hk_changed {
        destroy_hotkeys(&mut inner);
        if hk_enabled {
            write_umbriel_overrides(&inner.settings.hotkey_mods);
            init_hotkeys_qh(&mut inner, qh);
        }
    }
    if out_changed {
        respawn_thumbs_for_output(&mut inner);
        eprintln!("[config] thumbnail output -> {}", inner.settings.output_name);
        drop(inner);
        apply_windows_snapshot(state, qh, windows);
        return;
    }
    // Group/digit changes from the settings dialog need assignments
    // without waiting for the next window snapshot.
    reconcile_hotkeys(&mut inner);
    eprintln!("[config] reloaded: fps={} snap={} grid={} zoom={} hide_active={} overlay={}",
        1000 / inner.settings.refresh_ms.max(1), inner.settings.edge_snap,
        inner.settings.grid_size, inner.settings.zoom_on_hover,
        inner.settings.hide_active, inner.settings.show_overlay);
}

#[derive(Clone, Copy)]
struct CaptureAvailability {
    pending: bool,
    ready: bool,
    has_free_buffer: bool,
}

fn capture_wake_deadline(
    now: Instant,
    next_req: Instant,
    hidden: bool,
    minimized: bool,
    paused: bool,
    capture: Option<CaptureAvailability>,
) -> Option<Instant> {
    if hidden || minimized || paused {
        return None;
    }
    let c = capture?;
    if c.pending || c.ready || !c.has_free_buffer {
        return None;
    }
    Some(next_req.max(now))
}

fn main() -> Result<(), String> {
    // `fleetglass --version` prints the package version and exits.
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("fleetglass {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    // `fleetglass --settings` opens the GTK settings dialog and exits;
    // it edits config.json which a running overlay picks up live.
    if std::env::args().any(|a| a == "--settings" || a == "-s") {
        let exe = std::env::current_exe().unwrap_or_default();
        let dialog = exe.with_file_name("fleetglass-settings");
        std::process::Command::new(dialog)
            .spawn()
            .map_err(|e| format!("spawn settings dialog: {e}"))?;
        return Ok(());
    }
    eprintln!("[fleetglass] v{} starting", env!("CARGO_PKG_VERSION"));
    let settings = load_settings();
    eprintln!("[fleetglass] settings: {}x{} fps={} edge_snap={} grid={} zoom={}",
        settings.thumb_w, settings.thumb_h, 1000 / settings.refresh_ms.max(1),
        settings.edge_snap, settings.grid_size, settings.zoom_on_hover);

    eprintln!("[main] connecting");
    let conn = Connection::connect_to_env().map_err(|e| format!("connect: {e}"))?;
    eprintln!("[main] connected");
    let (globals, mut queue) = registry_queue_init::<ClientState>(&conn).map_err(|e| format!("init: {e}"))?;
    eprintln!("[main] queue init done");
    let qh = queue.handle();
    let mut state = ClientState::default();
    {
        let mut inner = state.inner.borrow_mut();
        bind_initial_globals(&globals, &qh, &mut inner);
    }
    eprintln!("[main] globals bound");
    state.inner.borrow_mut().settings = settings;
    {
        let (rx, evt_fd) = ipc_mod::subscribe_windows();
        let mut inner = state.inner.borrow_mut();
        inner.ipc_rx = Some(rx);
        inner.ipc_evt_fd = evt_fd;
    }
    state.inner.borrow_mut().tray_rx = tray::spawn();
    {
        let mut inner = state.inner.borrow_mut();
        if inner.settings.hotkeys_enabled {
            write_umbriel_overrides(&inner.settings.hotkey_mods);
            init_hotkeys_qh(&mut inner, &qh);
        }
    }

    let mut last_windows = ipc_mod::windows();
    let mut last_resnap = Instant::now();
    let mut last_cfg_check = Instant::now();
    let cfg_path = fleetglass::config_dir().join("config.json").to_string_lossy().to_string();
    {
        let mut inner = state.inner.borrow_mut();
        inner.cfg_text = std::fs::read_to_string(&cfg_path).unwrap_or_default();
    }
    state.inner.borrow_mut().ipc_outputs = parse_ipc_outputs(&ipc_mod::outputs());
    eprintln!("[main] {} ipc outputs", state.inner.borrow().ipc_outputs.len());

    loop {
        // 1. Drain events: first anything already buffered in the queue
        //    (socket may be empty even though events are pending), then
        //    whatever is readable on the socket right now.
        // Pull socket -> queue buffer (nonblocking), then dispatch.
        if let Some(guard) = conn.prepare_read() {
            match guard.read() {
                Ok(n) => debug_log(format_args!("[read] {n} events read")),
                // WouldBlock is the normal idle path: nothing new on the socket.
                Err(wayland_backend::client::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => eprintln!("[read-err] {e}"),
            }
        }
        loop {
            match queue.dispatch_pending(&mut state) {
                Ok(0) => break,
                Ok(n) => {
                    debug_log(format_args!("[dispatch] {n} events"));
                    continue;
                }
                Err(e) => {
                    eprintln!("[dispatch-err] {e}");
                    break;
                }
            }
        }

        // 2. Drain IPC snapshot -> spawn/remove thumbs.
        let snapshot = {
            let inner = state.inner.borrow();
            inner.ipc_rx.as_ref().and_then(latest_window_snapshot)
        };
        if let Some(snapshot) = snapshot {
            last_windows = snapshot;
            apply_windows_snapshot(&state, &qh, &last_windows);
        } else if last_resnap.elapsed() > Duration::from_secs(2) {
            last_resnap = Instant::now();
            // Refresh output layout + retry spawns for late handles, and
            // resync the window list with a one-shot query: subscribe
            // events missed while the stream was reconnecting would
            // otherwise leave last_windows stale and the thumb unspawned
            // until restart.
            state.inner.borrow_mut().ipc_outputs = parse_ipc_outputs(&ipc_mod::outputs());
            match ipc_mod::windows_result() {
                Ok(fresh) => {
                    last_windows = fresh;
                    apply_windows_snapshot(&state, &qh, &last_windows);
                }
                Err(_) => {
                    if !last_windows.is_empty() {
                        apply_windows_snapshot(&state, &qh, &last_windows);
                    }
                }
            }
        }

        // 2b. Config file watch: the settings dialog rewrites config.json;
        //     apply changes live (size changes rebuild thumbs + captures).
        if last_cfg_check.elapsed() > Duration::from_millis(500) {
            last_cfg_check = Instant::now();
            if let Ok(text) = std::fs::read_to_string(&cfg_path) {
                let ours = state.inner.borrow().cfg_text.clone();
                if !ours.is_empty() && text != ours {
                    apply_config_reload(&state, &qh, &text, &last_windows);
                    state.inner.borrow_mut().cfg_text = text;
                } else if ours.is_empty() {
                    state.inner.borrow_mut().cfg_text = text;
                }
            }
        }

        // 3. Per-tick work: acks, capture buffers, frame requests, presents,
        //    hover-zoom timeouts, drag grid snap.
        let now = Instant::now();
        let mut presents: Vec<usize> = Vec::new();
        let mut need_flush = false;
        {
            let mut inner = state.inner.borrow_mut();
            let shm = inner.shm.clone();
            let dmabuf = inner.dmabuf.clone();
            let mut cancelled_frames = Vec::new();

            for (i, t) in inner.thumbs.iter_mut().enumerate() {
                // Configure acks happen inline in the layer dispatch.
                // Allocate the rotating capture shm set once constraints
                // arrive: 3 buffers let the display side hold one while
                // the compositor writes another.
                if let (Some(cap), Some(shm)) = (&mut t.capture, &shm) {
                    if cap.pending && !cap.pending_wait_logged
                        && cap.req_at.is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_secs(5))
                    {
                        debug_log(format_args!("[cap] thumb {i} waiting for frame; compositor may wait for content changes"));
                        cap.pending_wait_logged = true;
                    }
                    if cap.needs_reallocation && cap.constraints.done && !cap.stopped {
                        eprintln!("[cap] reallocating buffers for thumb {i}");
                        if let Some(fid) = clear_capture_buffers(cap) {
                            cancelled_frames.push(fid);
                        }
                        cap.needs_reallocation = false;
                        t.last_frame = None;
                        t.last_presented_buf = None;
                        t.content_needs_refresh = true;
                        t.content_restore_pending = false;
                    }
                    if cap.bufs.is_empty() && cap.constraints.done && !cap.stopped {
                        if let Some((bw, bh)) = cap.constraints.buf_size {
                            // Prefer dma-buf: the compositor's copy stays
                            // GPU->GPU and the surface displays it directly,
                            // eliminating the wl_shm readback + re-upload.
                            // Falls back to wl_shm when dmabuf globals or
                            // GBM allocation are unavailable.
                            let mut dma_made = false;
                            if let (Some(dev), Some(dm)) = (cap.constraints.dmabuf_device, &dmabuf) {
                                // The GBM device must outlive its BOs:
                                // gbm_bo_destroy dereferences the device,
                                // so it lives on the Capture (dropped
                                // after bufs), not as a temporary here.
                                if cap.gbm.as_ref().map(|g| g.dev_t) != Some(dev) {
                                    cap.gbm = gbm::Gbm::for_dev_t(dev);
                                }
                                if let Some(g) = &cap.gbm {
                                    for want in [
                                        gbm::DRM_FORMAT_XRGB8888,
                                        gbm::DRM_FORMAT_ARGB8888,
                                    ] {
                                        if let Some((fmt, mods)) = cap
                                            .constraints.dmabuf_formats
                                            .iter()
                                            .find(|(f, _)| *f == want)
                                        {
                                            for _ in 0..3 {
                                                if let Some(parts) = g.alloc(
                                                    bw as u32,
                                                    bh as u32,
                                                    *fmt,
                                                    mods,
                                                ) {
                                                    let d = parts.into_buffer(
                                                        bw as u32,
                                                        bh as u32,
                                                        dm,
                                                        &qh,
                                                    );
                                                    cap.bufs.push(capture::CapBuf {
                                                        storage:
                                                            capture::BufStorage::Dma(d),
                                                        state: capture::BufState::Free,
                                                        accum: Vec::new(),
                                                        used: false,
                                                    });
                                                    dma_made = true;
                                                }
                                            }
                                            break;
                                        }
                                    }
                                }
                            }
                            if !dma_made {
                                let cap_fmt = if cap
                                    .constraints.formats
                                    .iter()
                                    .any(|f| matches!(f, wayland_client::WEnum::Value(wl_shm::Format::Xrgb8888)))
                                {
                                    wl_shm::Format::Xrgb8888
                                } else {
                                    wl_shm::Format::Argb8888
                                };
                                for _ in 0..3 {
                                    if let Some(b) = capture::make_shm_buf(
                                        shm,
                                        bw as u32,
                                        bh as u32,
                                        cap_fmt,
                                        &qh,
                                    ) {
                                        cap.bufs.push(capture::CapBuf {
                                            storage: capture::BufStorage::Shm(b),
                                            state: capture::BufState::Free,
                                            accum: Vec::new(),
                                            used: false,
                                        });
                                    }
                                }
                            }
                            if !cap.bufs.is_empty() {
                                cap.buf_w = bw;
                                cap.buf_h = bh;
                                t.img_dirty = true;
                                need_flush = true;
                                let backend = if dma_made { "dmabuf" } else { "shm" };
                                eprintln!("[cap] buffers thumb {i}: {}x{} {backend}", bw, bh);
                                write_capture_status(backend);
                            }
                        }
                    }
                }
                // First frames give us the real buffer aspect; re-letterbox
                // the content viewport once.
                if t.img_dirty {
                    t.img_dirty = false;
                    t.layout_img();
                    if let Some(vp) = &t.content_viewport {
                        vp.set_destination(t.img_w, t.img_h);
                    }
                    t.content_layer.set_size(t.img_w as u32, t.img_h as u32);
                    t.commit_pos();
                    need_flush = true;
                }
                // Chrome commits only when its visual state changes.
                if let Some(shm_ref) = shm.as_ref() {
                    t.update_chrome(shm_ref, &qh);
                }
                t.restore_content();
                if t.capture.as_ref().map(|c| c.ready).unwrap_or(false) {
                    presents.push(i);
                }
            }
            for fid in cancelled_frames {
                inner.frame_to_thumb.remove(&fid);
            }
        }

        // Frame requests: per-thumb deadlines spread captures across the
        // interval (Python's per-widget GLib timers do the same); firing
        // them all in one batch stalls the compositor's render pipeline.
        {
            let refresh = Duration::from_millis(state.inner.borrow().settings.refresh_ms);
            let mut inner = state.inner.borrow_mut();
            let inner = &mut *inner;
            let mut new_frames: Vec<(ObjectId, usize)> = Vec::new();
            for (i, t) in inner.thumbs.iter_mut().enumerate() {
                if t.hidden
                    || t.minimized
                    || inner.settings.paused_clients.contains(&t.title)
                    || now < t.next_req
                {
                    continue;
                }
                let requested = if let Some(cap) = t.capture.as_mut() {
                    if !cap.bufs.is_empty() && !cap.pending && !cap.ready
                        && cap.constraints.done && !cap.needs_reallocation && !cap.stopped
                    {
                        cap.request_frame(&qh).map(|f| f.id())
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(fid) = requested {
                    new_frames.push((fid, i));
                    need_flush = true;
                    let stride = 1 + (t.unchanged_streak / 15).min(4);
                    // Jitter within the interval so captures don't land in
                    // a fixed rhythm (Python's drifting GLib timers do the
                    // same accidentally); metronomic bursts spike the FPS.
                    t.jitter_state ^= t.jitter_state << 13;
                    t.jitter_state ^= t.jitter_state >> 7;
                    t.jitter_state ^= t.jitter_state << 17;
                    // Center the jitter on the interval so the mean rate
                    // stays at refresh_fps/stride.
                    let half = refresh / 2;
                    let jitter_ms = (t.jitter_state % (refresh.as_millis() as u64).max(1)) as u32;
                    t.next_req = now + refresh * stride as u32 - half
                        + Duration::from_millis(jitter_ms as u64);
                }
                // Pending/busy: leave next_req in the past so the next
                // loop pass retries as soon as the frame completes.
            }
            inner.frame_to_thumb.extend(new_frames);
        }

        // Finalize stale drags: if the button was released while pointer
        // focus was lost (leave mid-drag), no release event will arrive.
        {
            let mut inner = state.inner.borrow_mut();
            if inner.pointer_btn.is_none() {
                let mut stale: Vec<(String, f64, f64)> = Vec::new();
                for t in inner.thumbs.iter_mut() {
                    if t.drag.is_some() {
                        t.disarm_drag_input();
                        if let Some(d) = t.drag.take() {
                            if d.active {
                                stale.push((t.title.clone(), t.x, t.y));
                            }
                        }
                    }
                }
                if !stale.is_empty() {
                    sync_positions(&mut inner);
                }
            }
        }

        // Persist spawn/de-overlap position changes once per tick.
        {
            let mut inner = state.inner.borrow_mut();
            if inner.positions_dirty {
                inner.positions_dirty = false;
                sync_positions(&mut inner);
            }
        }

        // Present ready frames.
        {
            let mut inner = state.inner.borrow_mut();
            let shm = inner.shm.clone();
            if shm.is_some() {
                // Spread surface commits across a few loop passes: a big
                // batch committing back-to-back can hitch the compositor,
                // but one-per-tick stacks up to N*4ms of latency.
                for i in presents.into_iter().take(4) {
                    if let Some(t) = inner.thumbs.get_mut(i) {
                        t.present_content();
                    }
                }
            }
        }

        // Zoom on hover (size change -> realloc display buf + set_size).
        {
            let mut inner = state.inner.borrow_mut();
            let shm = inner.shm.clone();
            let (zoh, zf) = (inner.settings.zoom_on_hover, inner.settings.zoom_factor);
            let zoomed_ids: Vec<usize> = inner
                .thumbs
                .iter()
                .enumerate()
                .filter(|(_, t)| {
                    let want_zoom = zoh && t.pointer_in && !t.pinned;
                    let want = if want_zoom {
                        (t.base_w as f64 * zf).round() as i32
                    } else {
                        t.base_w
                    };
                    want != t.w
                })
                .map(|(i, _)| i)
                .collect();
            for i in zoomed_ids {
                if let (Some(t), Some(shm)) = (inner.thumbs.get_mut(i), shm.clone()) {
                    let want_zoom = zoh && t.pointer_in && !t.pinned;
                    let nw = if want_zoom {
                        (t.base_w as f64 * zf).round() as i32
                    } else {
                        t.base_w
                    };
                    let nh = if want_zoom {
                        (t.base_h as f64 * zf).round() as i32
                    } else {
                        t.base_h
                    };
                    t.set_size(nw, nh, &qh, &shm);
                }
            }
        }

        let _ = need_flush;
        conn.flush().map_err(|e| e.to_string())?;

        // 3b. Fire any shortcuts + refresh hotkey badges (order can change
        //     on drags and client add/remove).
        {
            let mut inner = state.inner.borrow_mut();
            drain_hotkeys(&mut inner, &qh);
            refresh_hotkey_labels(&mut inner);
        }

        // 3c. Tray menu commands.
        {
            let mut inner = state.inner.borrow_mut();
            let mut toggled = false;
            let mut save_layout_cmd = false;
            if let Some(rx) = &inner.tray_rx {
                while let Ok(cmd) = rx.try_recv() {
                    match cmd {
                        tray::TrayCmd::ToggleVisibility => toggled = true,
                        tray::TrayCmd::SaveLayout => save_layout_cmd = true,
                    }
                }
            }
            if save_layout_cmd {
                save_layout(&mut inner);
            }
            if toggled {
                toggle_thumbnails_visibility(&mut inner, &qh, "tray");
            }
        }

        // 4. Sleep until the next deadline or wayland/IPC activity.
        //    Deadlines: frame requests (next_req), the 500ms config check,
        //    and the 2s resnap fallback.
        //    Capped at 200ms so tray commands (plain mpsc, not
        //    pollable) stay responsive; busy thumbs keep the old ~4ms
        //    cadence via the due-now -> 4ms floor.
        let now = Instant::now();
        let mut wake = now + Duration::from_millis(200);
        {
            let inner = state.inner.borrow();
            for t in &inner.thumbs {
                // Only thumbs that could actually fire a request
                // contribute a deadline; frames and buffer releases wake
                // the poll via wayland events instead.
                let availability = t.capture.as_ref().map(|c| CaptureAvailability {
                    pending: c.pending || !c.constraints.done || c.needs_reallocation || c.stopped,
                    ready: c.ready,
                    has_free_buffer: c.bufs.iter().any(|b| b.state == capture::BufState::Free),
                });
                if let Some(deadline) = capture_wake_deadline(
                    now,
                    t.next_req,
                    t.hidden,
                    t.minimized,
                    inner.settings.paused_clients.contains(&t.title),
                    availability,
                ) {
                    wake = wake.min(deadline);
                }
            }
        }
        wake = wake.min(last_cfg_check + Duration::from_millis(500));
        wake = wake.min(last_resnap + Duration::from_secs(2));
        // Deadline already past (due work): keep the old ~4ms cadence. Otherwise sleep
        // exactly until the next deadline, capped at 200ms.
        let d = wake.saturating_duration_since(now);
        let timeout = if d.is_zero() {
            4
        } else {
            d.as_millis().clamp(1, 200) as i32
        };
        let backend = conn.backend();
        let fd = backend.poll_fd();
        let ipc_fd = state.inner.borrow().ipc_evt_fd;
        let mut fds = [
            libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: ipc_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds = if ipc_fd >= 0 { 2 } else { 1 };
        unsafe {
            libc::poll(fds.as_mut_ptr(), nfds, timeout);
        }
        // Drain the IPC eventfd so it doesn't stay readable; the mpsc
        // side is drained at the top of the next iteration.
        if nfds == 2 && fds[1].revents & libc::POLLIN != 0 {
            let mut buf = [0u8; 8];
            unsafe {
                libc::read(ipc_fd, buf.as_mut_ptr() as *mut libc::c_void, 8);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_snapshot_preserves_empty_updates() {
        let (tx, rx) = mpsc::channel();
        assert!(latest_window_snapshot(&rx).is_none());
        tx.send(vec![serde_json::json!({"id": "window"})]).unwrap();
        tx.send(vec![]).unwrap();
        assert_eq!(latest_window_snapshot(&rx), Some(vec![]));
        assert_eq!(gone_indices(&["window".to_string()], &live_window_ids(&[])), vec![0]);
    }

    #[test]
    fn capture_wake_skips_hidden_minimized_and_paused_thumbnails() {
        let now = Instant::now();
        let due = now - Duration::from_secs(1);
        let available = Some(CaptureAvailability {
            pending: false,
            ready: false,
            has_free_buffer: true,
        });
        assert_eq!(capture_wake_deadline(now, due, true, false, false, available), None);
        assert_eq!(capture_wake_deadline(now, due, false, true, false, available), None);
        assert_eq!(capture_wake_deadline(now, due, false, false, true, available), None);
        assert_eq!(capture_wake_deadline(now, due, false, false, false, available), Some(now));
    }

    #[test]
    fn capture_wake_waits_for_frames_and_buffer_release() {
        let now = Instant::now();
        let due = now - Duration::from_secs(1);
        let mut available = CaptureAvailability {
            pending: false,
            ready: false,
            has_free_buffer: false,
        };
        assert_eq!(capture_wake_deadline(now, due, false, false, false, None), None);
        assert_eq!(capture_wake_deadline(now, due, false, false, false, Some(available)), None);
        available.has_free_buffer = true;
        available.pending = true;
        assert_eq!(capture_wake_deadline(now, due, false, false, false, Some(available)), None);
        available.pending = false;
        available.ready = true;
        assert_eq!(capture_wake_deadline(now, due, false, false, false, Some(available)), None);
        available.ready = false;
        assert_eq!(capture_wake_deadline(now, due, false, false, false, Some(available)), Some(now));
        let future = now + Duration::from_millis(100);
        assert_eq!(capture_wake_deadline(now, future, false, false, false, Some(available)), Some(future));
    }

    #[test]
    fn settings_defaults_on_garbage() {
        let s = settings_from_str("not json {{{");
        assert_eq!(s.thumb_w, THUMB_W);
        assert_eq!(s.refresh_ms, 200);
        assert!(s.edge_snap);
        assert!(s.hotkeys_enabled);
        assert_eq!(s.hotkey_mods, "CTRL+ALT");
    }

    #[test]
    fn settings_parses_known_keys() {
        let s = settings_from_str(
            r##"{"thumbnail_width": 300, "thumbnail_height": 200,
               "refresh_fps": 10, "edge_snap": false, "snap_to_grid": true,
               "grid_size": 48, "zoom_on_hover": true, "zoom_factor": 1.5,
               "active_border_color": "#FF0000", "thumbnail_output": "DP-2",
               "hide_active_client": true, "show_overlay": false,
               "hotkeys_enabled": false, "show_hotkey_overlay": false,
               "hotkey_mods": "ctrl+shift"}"##,
        );
        assert_eq!(s.thumb_w, 300);
        assert_eq!(s.thumb_h, 200);
        assert_eq!(s.refresh_ms, 100);
        assert!(!s.edge_snap);
        assert!(s.snap_to_grid);
        assert_eq!(s.grid_size, 48);
        assert!(s.zoom_on_hover);
        assert!((s.zoom_factor - 1.5).abs() < f64::EPSILON);
        assert_eq!(s.border_color, [0x00, 0x00, 0xff, 0xff]); // #FF0000 BGRA
        assert_eq!(s.output_name, "DP-2");
        assert!(s.hide_active);
        assert!(!s.show_overlay);
        assert!(!s.hotkeys_enabled);
        assert!(!s.show_hotkey_overlay);
        assert_eq!(s.hotkey_mods, "CTRL+SHIFT"); // uppercased
    }

    #[test]
    fn settings_ignores_bad_refresh_fps() {
        let s = settings_from_str(r#"{"refresh_fps": 0}"#);
        assert_eq!(s.refresh_ms, 200); // non-positive falls back to default
    }

    #[test]
    fn hex_to_bgra_swaps_channels() {
        assert_eq!(hex_to_bgra("#00FF00"), Some([0x00, 0xff, 0x00, 0xff]));
        assert_eq!(hex_to_bgra("#FF0000"), Some([0x00, 0x00, 0xff, 0xff]));
        assert_eq!(hex_to_bgra("00FF00"), Some([0x00, 0xff, 0x00, 0xff]));
        assert_eq!(hex_to_bgra("#FFF"), None);
        assert_eq!(hex_to_bgra("#GGGGGG"), None);
        assert_eq!(hex_to_bgra(""), None);
    }

    #[test]
    fn live_window_ids_filters_eve_titles() {
        use serde_json::json;
        let windows = vec![
            json!({"id": "w1", "title": "EVE - Sir Nicorn"}),
            json!({"id": "w2", "title": "Firefox"}),
            json!({"id": "w3"}), // no title
            json!({"title": "EVE - NoId"}), // no id
            json!({"id": "w4", "title": "EVE - Aylet [HQ]"}),
        ];
        assert_eq!(live_window_ids(&windows), vec!["w1", "w4"]);
    }

    #[test]
    fn gone_indices_finds_missing_windows() {
        let thumbs = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let live = vec!["b".to_string()];
        assert_eq!(gone_indices(&thumbs, &live), vec![0, 2]);
        // Nothing live -> everything goes, in index order.
        assert_eq!(gone_indices(&thumbs, &[]), vec![0, 1, 2]);
        // All live -> nothing removed.
        assert_eq!(gone_indices(&thumbs, &thumbs), Vec::<usize>::new());
    }

    #[test]
    fn eve_title_detection() {
        assert!(is_eve_title("EVE - Sir Nicorn"));
        assert!(is_eve_title("EVE - Sir Nicorn [HQ]"));
        assert!(!is_eve_title("Firefox"));
        assert!(!is_eve_title("eve - lowercase"));
        assert!(!is_eve_title(""));
    }

    #[test]
    fn hk_chord_maps_modifiers() {
        assert_eq!(hk_chord("CTRL+ALT", "Right").as_deref(), Some("Ctrl+Alt+Right"));
        assert_eq!(hk_chord("CTRL", "1").as_deref(), Some("Ctrl+1"));
        assert_eq!(hk_chord("CTRL+SHIFT", "9").as_deref(), Some("Ctrl+Shift+9"));
        assert_eq!(hk_chord("CTRL+ALT", "h").as_deref(), Some("Ctrl+Alt+h"));
        assert_eq!(hk_chord("ALT", "Left").as_deref(), Some("Alt+Left"));
    }

    #[test]
    fn hk_chord_rejects_unmapped() {
        assert_eq!(hk_chord("", "1"), None);       // bare key too dangerous
        assert_eq!(hk_chord("NUM", "1"), None);    // no chord equivalent
        assert_eq!(hk_chord("CTRL+NUM", "1"), None);
    }

    #[test]
    fn hk_mods_display_titlecases() {
        assert_eq!(hk_mods_display("CTRL+ALT"), "Ctrl+Alt");
        assert_eq!(hk_mods_display("CTRL"), "Ctrl");
        assert_eq!(hk_mods_display("ctrl+shift"), "Ctrl+Shift");
    }

    fn titles(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn hotkey_digits_assign_lowest_free() {
        let mut keys = HashMap::new();
        assert!(assign_hotkey_digits(&titles(&["A", "B", "C"]), &mut keys));
        assert_eq!(keys["A"], 1);
        assert_eq!(keys["B"], 2);
        assert_eq!(keys["C"], 3);
        // Second run is a no-op.
        assert!(!assign_hotkey_digits(&titles(&["A", "B", "C"]), &mut keys));
    }

    #[test]
    fn hotkey_digits_stick_to_titles() {
        let mut keys = HashMap::new();
        assign_hotkey_digits(&titles(&["A", "B", "C"]), &mut keys);
        // "A" closes, "D" opens: D gets the lowest free digit (1 is still
        // reserved by absent "A", so D takes 4? no: A's digit stays
        // reserved, lowest free is 4).
        assign_hotkey_digits(&titles(&["B", "C", "D"]), &mut keys);
        assert_eq!(keys["B"], 2);
        assert_eq!(keys["C"], 3);
        assert_eq!(keys["D"], 4);
        assert_eq!(keys["A"], 1);
        // "A" returns: keeps its original digit.
        assign_hotkey_digits(&titles(&["A", "B", "C", "D"]), &mut keys);
        assert_eq!(keys["A"], 1);
    }

    #[test]
    fn hotkey_digits_fill_gaps() {
        let mut keys = HashMap::new();
        keys.insert("X".to_string(), 5);
        assign_hotkey_digits(&titles(&["Y", "Z"]), &mut keys);
        assert_eq!(keys["Y"], 1);
        assert_eq!(keys["Z"], 2);
    }

    #[test]
    fn hotkey_digits_cap_at_nine() {
        let mut keys = HashMap::new();
        let many: Vec<String> = (0..12).map(|i| format!("T{i}")).collect();
        assign_hotkey_digits(&many, &mut keys);
        assert_eq!(keys.len(), 9);
        assert!(keys.values().all(|d| (1..=9).contains(d)));
        // A 10th distinct title gets nothing.
        assert!(!keys.contains_key("T9"));
        assert!(!keys.contains_key("T10"));
        assert!(!keys.contains_key("T11"));
    }

    #[test]
    fn hotkey_digits_evict_absent_when_full() {
        // 9 stale titles hold every digit; a live client must still get
        // one, taken from the alphabetically-first absent title.
        let mut keys = HashMap::new();
        for (i, name) in ["Gone A", "Gone B", "Gone C", "Gone D", "Gone E",
                          "Gone F", "Gone G", "Gone H", "Gone I"]
            .iter()
            .enumerate()
        {
            keys.insert(name.to_string(), (i + 1) as u8);
        }
        assert!(assign_hotkey_digits(&titles(&["Live"]), &mut keys));
        assert_eq!(keys["Live"], 1);
        assert!(!keys.contains_key("Gone A"));
        assert_eq!(keys.len(), 9);
        // When every digit is held by a live title, a 10th live client
        // gets nothing rather than evicting a live assignment.
        let mut keys2 = HashMap::new();
        let live9: Vec<String> = (1..=9).map(|i| format!("Live{i}")).collect();
        for (i, name) in live9.iter().enumerate() {
            keys2.insert(name.clone(), (i + 1) as u8);
        }
        let mut all = live9.clone();
        all.push("New".to_string());
        assert!(!assign_hotkey_digits(&all, &mut keys2));
        assert!(!keys2.contains_key("New"));
    }

    #[test]
    fn hotkey_keys_parse_from_config() {
        let s = settings_from_str(
            r#"{"hotkey_keys": {"EVE - A": 2, "EVE - B": 7, "bad": 12, "worse": "x"}}"#,
        );
        assert_eq!(s.hotkey_keys["EVE - A"], 2);
        assert_eq!(s.hotkey_keys["EVE - B"], 7);
        assert_eq!(s.hotkey_keys.len(), 2); // out-of-range/non-int dropped
    }

    #[test]
    fn hk_key_groups_accounts() {
        let mut s = Settings::default();
        assert_eq!(hk_key(&s, "EVE - A"), "EVE - A");
        s.hotkey_groups.insert("EVE - A".into(), "1".into());
        s.hotkey_groups.insert("EVE - B".into(), "1".into());
        s.hotkey_groups.insert("EVE - C".into(), "2".into());
        assert_eq!(hk_key(&s, "EVE - A"), "group:1");
        assert_eq!(hk_key(&s, "EVE - B"), "group:1"); // same account, same key
        assert_eq!(hk_key(&s, "EVE - C"), "group:2");
        assert_eq!(hk_key(&s, "EVE - D"), "EVE - D"); // ungrouped stays solo
    }

    #[test]
    fn hotkey_groups_parse_from_config() {
        let s = settings_from_str(
            r#"{"hotkey_groups": {"EVE - A": "1", "EVE - B": "", "bad": 3}}"#,
        );
        assert_eq!(s.hotkey_groups["EVE - A"], "1");
        assert_eq!(s.hotkey_groups["bad"], "3"); // numbers accepted too
        assert_eq!(s.hotkey_groups.len(), 2); // empty dropped
    }

    #[test]
    fn paused_clients_parse_from_config() {
        let s = settings_from_str(
            r#"{"paused_clients": ["EVE - A", "EVE - B", 3, null]}"#,
        );
        assert!(s.paused_clients.contains("EVE - A"));
        assert!(s.paused_clients.contains("EVE - B"));
        assert_eq!(s.paused_clients.len(), 2); // non-strings dropped
        assert!(settings_from_str("{}").paused_clients.is_empty());
    }

    fn ipc_out(name: &str, x: f64, y: f64, w: f64, h: f64, enabled: bool) -> IpcOutput {
        IpcOutput {
            name: name.into(),
            x,
            y,
            w,
            h,
            scale: 1.0,
            enabled,
        }
    }

    #[test]
    fn choose_ipc_output_pinned_name_wins() {
        let outs = vec![
            ipc_out("DP-1", 0.0, 0.0, 1920.0, 1080.0, true),
            ipc_out("DP-2", 1920.0, 0.0, 1920.0, 1080.0, true),
        ];
        // Point inside DP-1 but pinned to DP-2 -> DP-2.
        assert_eq!(choose_ipc_output(&outs, Some("DP-2"), 100.0, 100.0), Some(1));
        // Unknown pinned name -> no output rather than a wrong one.
        assert_eq!(choose_ipc_output(&outs, Some("DP-9"), 100.0, 100.0), None);
    }

    #[test]
    fn choose_ipc_output_auto_uses_position() {
        let outs = vec![
            ipc_out("DP-1", 0.0, 0.0, 1920.0, 1080.0, true),
            ipc_out("DP-2", 1920.0, 0.0, 1920.0, 1080.0, true),
            ipc_out("HDMI", 3840.0, 0.0, 1920.0, 1080.0, false),
        ];
        // pick_output filters to enabled outputs before choosing.
        let enabled: Vec<IpcOutput> = outs.iter().filter(|o| o.enabled).cloned().collect();
        let outs = &enabled[..];
        assert_eq!(choose_ipc_output(outs, None, 2000.0, 500.0), Some(1));
        // Outside every output -> nearest enabled output wins.
        assert_eq!(choose_ipc_output(outs, None, 5000.0, 500.0), Some(1));
        assert_eq!(choose_ipc_output(outs, None, -500.0, -500.0), Some(0));
        // Disabled outputs are not in `enabled` (pick_output filters);
        // an empty list yields None.
        assert_eq!(choose_ipc_output(&[], None, 0.0, 0.0), None);
        assert_eq!(choose_ipc_output(&[], Some("DP-2"), 0.0, 0.0), None);
    }

    #[test]
    fn parse_ipc_outputs_reads_geometry() {
        let entries = serde_json::json!([
            {
                "name": "DP-2",
                "position": {"x": 2560, "y": 1147},
                "logical_size": {"width": 2560, "height": 1440},
                "scale": 1.0,
                "enabled": true
            },
            {"name": "DP-9"}, // missing position/size -> skipped
            "garbage"
        ]);
        let outs = parse_ipc_outputs(entries.as_array().unwrap());
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0].name, "DP-2");
        assert_eq!(outs[0].x, 2560.0);
        assert_eq!(outs[0].y, 1147.0);
        assert_eq!(outs[0].w, 2560.0);
        assert_eq!(outs[0].h, 1440.0);
        assert!(outs[0].enabled);
    }

    #[test]
    fn claim_saved_spot_picks_lowest_free() {
        let slots = vec![(0.0, 0.0), (100.0, 0.0), (200.0, 0.0)];
        assert_eq!(claim_saved_spot(&Default::default(), &slots), Some(0));
        assert_eq!(claim_saved_spot(&[0].into_iter().collect(), &slots), Some(1));
        assert_eq!(claim_saved_spot(&[0, 2].into_iter().collect(), &slots), Some(1));
        // Every saved spot taken -> None (caller falls back to grid).
        assert_eq!(claim_saved_spot(&[0, 1, 2].into_iter().collect(), &slots), None);
        assert_eq!(claim_saved_spot(&Default::default(), &[]), None);
    }

    #[test]
    fn claim_saved_spot_skips_duplicate_coords() {
        // Slot 1 duplicates slot 0's position; claiming 0 must push the
        // next spawn to slot 2 rather than stack on the same spot.
        let slots = vec![(10.0, 10.0), (10.4, 10.2), (50.0, 50.0)];
        assert_eq!(claim_saved_spot(&[0].into_iter().collect(), &slots), Some(2));
        // Rounding matters: coords within 0.5px count as the same spot.
        assert_eq!(claim_saved_spot(&[1].into_iter().collect(), &slots), Some(2));
        // A claimed index pointing past the end is ignored, not fatal.
        assert_eq!(claim_saved_spot(&[9].into_iter().collect(), &slots), Some(0));
    }

    #[test]
    fn write_config_value_preserves_other_keys() {
        let dir = std::env::temp_dir().join(format!("fleetglass-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{"a": 1, "hotkey_keys": {"x": 2}}"#).unwrap();
        let out = write_config_value(&path, "paused_clients", serde_json::json!(["t"])).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["a"], serde_json::json!(1));
        assert_eq!(v["hotkey_keys"], serde_json::json!({"x": 2}));
        assert_eq!(v["paused_clients"], serde_json::json!(["t"]));
        // An unparseable file is left untouched rather than clobbered.
        std::fs::write(&path, "not json").unwrap();
        assert!(write_config_value(&path, "k", serde_json::json!(1)).is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not json");
        // Missing file starts from an empty object.
        let missing = dir.join("missing.json");
        let out = write_config_value(&missing, "k", serde_json::json!(1)).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["k"], serde_json::json!(1));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
