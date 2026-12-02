# CLAUDE.md

## Overview

Fleetglass shows live thumbnail previews of running EVE Online clients
on Linux, for multiboxing: click to focus, drag to reposition, zoom on
hover, global switching hotkeys, snapping, saved layouts, settings
dialog, tray icon. Rust rewrite of PodSight targeting Umbriel/Wayland natively:
Umbriel IPC discovery, ext-image-copy-capture zero-copy frames on
wlr-layer-shell surfaces, umbriel_global_shortcuts_manager_v1 hotkeys,
GTK4 settings helper. Config: `~/.config/fleetglass/config.json`.

## Build, install, test

```bash
./install.sh                 # build + install to ~/.local (binaries,
                             # icon, .desktop launcher; --autostart,
                             # --uninstall, --no-build flags)
cd rust
cargo build --release
./target/release/fleetglass              # overlay
./target/release/fleetglass --settings   # settings dialog
cargo test --release                      # unit tests (main.rs + thumb.rs)
```

Debug output goes to stderr; `PS_DEBUG=1` enables per-tick capture
diagnostics. Kill with `pkill -x fleetglass` (never `pkill -f`; it
matches the invoking shell).

## Module layout (src/)

- `main.rs` (bin `fleetglass`): event loop (deadline-driven sleep:
  polls the wayland fd plus an IPC eventfd, wakes for frame requests,
  hover timers, config/resnap checks, 200ms cap for tray latency), IPC window snapshots, thumb spawn/
  remove, focus state, drag input, settings load/reload watcher,
  hotkey dispatch, tray command drain, unit tests.
- `capture.rs`: capture sessions, 3 rotating buffers per thumb (dmabuf
  preferred, wl_shm fallback via `BufStorage`), Umbriel capture-scale
  protocol and buffer state machine.
- `gbm.rs`: libgbm FFI; allocates dmabuf BOs on the DRM node Umbriel
  reports and wraps them as `wl_buffer` via buffer-params.
- `thumb.rs`: two layer surfaces per thumb (content image + chrome
  border/label/hotkey bar), zero-copy attach, `wp_viewporter`
  letterbox, drag/snap math, unit tests.
- `ipc.rs`: Umbriel IPC client (lib module, shared with the settings
  binary).
- `tray.rs`: ksni StatusNotifier service on a thread; commands reach the
  main loop via channel.
- `bin/fleetglass-settings.rs` (bin `fleetglass-settings`): GTK4 dialog; edits config.json directly,
  the overlay applies changes live.
- `protocols.rs` + `protocols/`: vendored XMLs and generated bindings.

## Rules

- No em-dashes in docs or user-facing text.
- Do not commit or push unless asked. The user reviews the diff first.
- Wayland layer surfaces cannot rebind outputs or change buffer size
  after creation; thumbnail size changes respawn capture sessions
  (`resize_thumbs`) and output changes tear down + respawn all thumbs
  (`respawn_thumbs_for_output`), both live via the config watcher.
- Destroy order is a hard protocol rule: role objects (wp_viewport,
  zwlr_layer_surface) and input regions must be destroyed BEFORE their
  wl_surface, or the compositor kills the connection with
  "surface was destroyed before its role object". Applies in both the
  window-removal and output-respawn teardown paths.
- Capture buffers prefer dma-buf (GBM on the dev_t Umbriel reports via
  the session's dmabuf_device/dmabuf_format events; LINEAR modifier
  first because GFX-tiled bos fail wlroots' begin_buffer_pass, and
  GBM_BO_USE_RENDERING is required or copy_buffer fails). The Gbm
  device is stored on `Capture.gbm` (declared last so it drops after
  `bufs`): gbm_bo_destroy dereferences the device, so it must outlive
  every BO — a temporary device segfaults on the first buffer drop
  (window close, respawn, resize). wl_shm is the
  automatic fallback. Change detection is dual-path: shm buffers are
  pixel-compared (alpha ignored), dma-buf buffers rely on the frame
  `damage` events (empty damage = identical frame, but only once
  `damage_tracked` — a compositor that never sends damage keeps
  dma-buf frames always-changed). Present damage_buffer is likewise
  clipped to the union of the frame's damage rects. Each CapBuf also
  accumulates damage since its last capture and replays it as the
  frame's damage_buffer hint on reuse (full damage on a buffer's first
  capture or when untracked), so Umbriel can skip unchanged copy
  regions.
  The chosen backend is reported to the settings dialog via
  `capture-status.json` in the config dir (written on buffer-set
  allocation; the dialog re-reads it once after open to cover the
  startup race).
- Capture cost is real: each requested frame renders the window's scene
  at `capture-scale` resolution. Hidden and minimized thumbs are
  skipped in the request loop; keep `refresh_fps` low (1-5) on busy
  systems. Umbriel's `umbriel_capture_scale_v1` protocol sets the
  per-window render scale before the capture source is requested (we
  send thumb_w/window_w, clamped 0.05-0.5). Keep its controller until
  the toplevel closes, including across thumbnail output respawns.
- Umbriel stores approved hotkey triggers; changing `hotkey_mods`
  rewrites `[global_shortcuts.fleetglass]` overrides in
  `~/.config/umbriel/config.toml` (checked before stored triggers).
