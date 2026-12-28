//! Fleetglass settings dialog (GTK4 helper binary).
//!
//! Reads/writes ~/.config/fleetglass/config.json directly; the overlay
//! process watches the file and applies changes live. Run standalone or
//! via `fleetglass --settings`.

use gtk4::prelude::*;
use serde_json::{json, Map, Value};
use std::cell::{Cell, RefCell};
use std::env;
use std::path::PathBuf;
use std::rc::Rc;

fn config_path() -> PathBuf {
    PathBuf::from(env::var("HOME").unwrap_or_else(|_| "/".into()))
        .join(".config/fleetglass/config.json")
}

fn load_config() -> Value {
    std::fs::read_to_string(config_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}))
}

fn save_config(v: &Value) {
    if let Ok(s) = serde_json::to_string_pretty(v) {
        let _ = std::fs::write(config_path(), s);
    }
}

fn get_bool(cfg: &Value, key: &str, default: bool) -> bool {
    cfg.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}
fn get_i64(cfg: &Value, key: &str, default: i64) -> i64 {
    cfg.get(key).and_then(|v| v.as_i64()).unwrap_or(default)
}
fn get_str(cfg: &Value, key: &str, default: &str) -> String {
    cfg.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or(default)
        .to_string()
}

fn row(label: &str, widget: &impl IsA<gtk4::Widget>) -> gtk4::Box {
    let b = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    b.set_margin_top(6);
    b.set_margin_bottom(6);
    b.set_margin_start(12);
    b.set_margin_end(12);
    let l = gtk4::Label::new(Some(label));
    l.set_halign(gtk4::Align::Start);
    l.set_hexpand(true);
    b.append(&l);
    b.append(widget);
    b
}

fn check(label: &str, active: bool) -> gtk4::CheckButton {
    let c = gtk4::CheckButton::with_label(label);
    c.set_active(active);
    c
}

/// Titled group box used to section the dialog.
fn frame(title: &str) -> gtk4::Frame {
    let f = gtk4::Frame::new(Some(title));
    f.set_margin_top(6);
    f.set_margin_bottom(6);
    f.set_margin_start(8);
    f.set_margin_end(8);
    f
}

/// Checkbox inside a consistent-margin row.
fn check_row(c: &gtk4::CheckButton) -> gtk4::Box {
    let b = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    b.set_margin_start(10);
    b.set_margin_end(10);
    b.set_margin_top(4);
    b.set_margin_bottom(4);
    b.append(c);
    b
}

/// Logical height (px) of an enabled output by connector name, or the max
/// across enabled outputs for "auto". 0.0 when unknown.
fn output_height(outs: &[Value], name: &str) -> f64 {
    let mut best = 0.0f64;
    for o in outs {
        if !o.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        if name != "auto" && o.get("name").and_then(|v| v.as_str()) != Some(name) {
            continue;
        }
        let h = o
            .get("logical_size")
            .and_then(|s| s.get("height"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        best = best.max(h);
    }
    best
}

/// (width, height) thumbnail presets for a screen of logical height `out_h`:
/// thumb height = out_h / N at the default 8:5 aspect. Falls back to fixed
/// presets when the output resolution is unknown.
fn size_presets(out_h: f64) -> Vec<(i64, i64)> {
    if out_h > 0.0 {
        let mut v: Vec<(i64, i64)> = (2..=16)
            .rev()
            .map(|d| {
                let h = (out_h / d as f64).round() as i64;
                ((h * 8 + 2) / 5, h)
            })
            .collect();
        v.dedup();
        v
    } else {
        vec![
            (144, 90),
            (160, 100),
            (224, 140),
            (288, 180),
            (320, 200),
            (448, 280),
            (576, 360),
            (768, 480),
        ]
    }
}

/// Rebuild `combo`'s preset rows for `out_h`, keeping the selection closest
/// to the previously chosen height (or `default_h` on first fill).
fn fill_size_combo(combo: &gtk4::ComboBoxText, out_h: f64, default_h: i64) {
    let prev_h = combo
        .active_id()
        .and_then(|id| id.split_once('x').and_then(|(_, h)| h.parse::<i64>().ok()))
        .unwrap_or(default_h);
    combo.remove_all();
    let presets = size_presets(out_h);
    let mut best: Option<usize> = None;
    let mut best_d = i64::MAX;
    for (i, &(w, h)) in presets.iter().enumerate() {
        let id = format!("{w}x{h}");
        let label = if out_h > 0.0 {
            format!("{w}x{h}  (~1/{})", (out_h / h as f64).round() as i64)
        } else {
            id.clone()
        };
        combo.append(Some(&id), &label);
        let d = (h - prev_h).abs();
        if d < best_d {
            best_d = d;
            best = Some(i);
        }
    }
    if let Some(i) = best {
        combo.set_active(Some(i as u32));
    }
}

fn main() {
    gtk4::init().expect("gtk4 init");

    let cfg = load_config();
    let app = gtk4::Application::new(Some("dev.fleetglass.settings"), Default::default());
    app.connect_activate(move |app| {
        let win = gtk4::ApplicationWindow::builder()
            .application(app)
            .title(&format!("Fleetglass Settings v{}", env!("CARGO_PKG_VERSION")))
            .default_width(840)
            .default_height(600)
            .modal(false)
            .build();

        let outer = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        outer.set_margin_top(10);
        outer.set_margin_bottom(10);

        // Two columns: settings frames on the left, the per-client list
        // gets a full-height column on the right.
        let cols = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        cols.set_margin_start(8);
        cols.set_margin_end(8);
        let left = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        left.set_hexpand(true);
        let right = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        right.set_size_request(340, -1);
        cols.append(&left);
        cols.append(&right);
        outer.append(&cols);

        // ---- Display ----
        let disp = frame("Display");
        let disp_v = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        disp_v.append(&gtk4::Box::new(gtk4::Orientation::Horizontal, 8)); // spacer row keeps grid tight
        // Capture backend reported by the running overlay via
        // capture-status.json (written when buffer sets are allocated).
        // The overlay may not have written it yet when the dialog opens,
        // so re-read once after a short delay.
        let backend_lbl = gtk4::Label::new(None);
        backend_lbl.set_halign(gtk4::Align::Start);
        backend_lbl.set_hexpand(true);
        fn set_backend_text(lbl: &gtk4::Label) {
            let status = std::fs::read_to_string(
                fleetglass::config_dir().join("capture-status.json"),
            )
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| {
                v.get("backend")
                    .and_then(|b| b.as_str())
                    .map(str::to_string)
            });
            let text = match status.as_deref() {
                Some("dmabuf") => "dma-buf (GPU, zero-copy)",
                Some("shm") => "wl_shm (CPU readback)",
                Some(other) => other,
                None => "unknown (overlay not running?)",
            };
            lbl.set_text(&format!("Capture backend: {text}"));
        }
        set_backend_text(&backend_lbl);
        {
            let lbl = backend_lbl.clone();
            gtk4::glib::timeout_add_local(
                std::time::Duration::from_millis(1500),
                move || {
                    set_backend_text(&lbl);
                    gtk4::glib::ControlFlow::Break
                },
            );
        }
        disp_v.append(&row("Capture:", &backend_lbl));
        let outs = fleetglass::ipc::outputs();
        // Live EVE titles, shared by the paused-clients and hotkey lists.
        let mut live_titles: Vec<String> = fleetglass::ipc::windows()
            .iter()
            .filter_map(|w| {
                let t = w.get("title")?.as_str()?;
                (t.starts_with("EVE - ") && w.get("id").is_some()).then(|| t.to_string())
            })
            .collect();
        live_titles.sort();
        live_titles.dedup();
        let cur_out_cfg = get_str(&cfg, "thumbnail_output", "auto");
        // Output picker: "auto" + enabled connector names from Umbriel IPC.
        let out_combo = gtk4::ComboBoxText::new();
        out_combo.append(Some("auto"), "auto");
        for o in &outs {
            if let Some(name) = o.get("name").and_then(|v| v.as_str()) {
                if o.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false) {
                    out_combo.append(Some(name), name);
                }
            }
        }
        out_combo.set_active_id(Some(&cur_out_cfg));
        // Size presets derive from the selected output's logical height and
        // rebuild when the output choice changes.
        let size_combo = gtk4::ComboBoxText::new();
        let cur_h = get_i64(&cfg, "thumbnail_height", 140);
        {
            let size_c = size_combo.clone();
            let outs_c = outs.clone();
            let cfg_c = cfg.clone();
            out_combo.connect_active_id_notify(move |c| {
                let name = c.active_id().unwrap_or_else(|| "auto".into());
                fill_size_combo(
                    &size_c,
                    output_height(&outs_c, &name),
                    get_i64(&cfg_c, "thumbnail_height", 140),
                );
            });
        }
        fill_size_combo(&size_combo, output_height(&outs, &cur_out_cfg), cur_h);
        disp_v.append(&row("Thumbnail size:", &size_combo));
        let fps = gtk4::ComboBoxText::new();
        for f in [1, 2, 3, 4, 5, 10, 15, 25, 30] {
            fps.append(Some(&f.to_string()), &f.to_string());
        }
        fps.set_active_id(Some(&get_i64(&cfg, "refresh_fps", 5).to_string()));
        disp_v.append(&row("Refresh rate (fps):", &fps));
        disp_v.append(&row("Thumbnail output:", &out_combo));
        disp.set_child(Some(&disp_v));
        left.append(&disp);

        // ---- Behavior ----
        let beh = frame("Behavior");
        let beh_v = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        let hide_active = check("Hide active client thumbnail", get_bool(&cfg, "hide_active_client", true));
        let show_overlay = check("Show character name overlay", get_bool(&cfg, "show_overlay", true));
        let always_on_top = check("Keep thumbnails always on top", get_bool(&cfg, "always_on_top", true));
        for c in [&hide_active, &show_overlay, &always_on_top] {
            beh_v.append(&check_row(c));
        }

        let drag = frame("Dragging");
        let drag_v = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        let snap_grid = check("Snap to grid", get_bool(&cfg, "snap_to_grid", false));
        let edge_snap = check("Snap to other thumbnails", get_bool(&cfg, "edge_snap", true));
        drag_v.append(&check_row(&snap_grid));
        drag_v.append(&check_row(&edge_snap));
        let grid_spin = gtk4::SpinButton::with_range(4.0, 200.0, 1.0);
        grid_spin.set_value(get_i64(&cfg, "grid_size", 32) as f64);
        grid_spin.set_width_request(80);
        drag_v.append(&row("Grid size:", &grid_spin));
        drag.set_child(Some(&drag_v));
        beh_v.append(&drag);

        let zoom_hover = check("Zoom thumbnail on mouse hover", get_bool(&cfg, "zoom_on_hover", false));
        beh_v.append(&check_row(&zoom_hover));
        let zoom_scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, 1.1, 2.0, 0.05);
        let cur_zoom = cfg.get("zoom_factor").and_then(|v| v.as_f64()).unwrap_or(1.25);
        zoom_scale.set_value(cur_zoom);
        zoom_scale.set_draw_value(true);
        zoom_scale.set_size_request(220, -1);
        beh_v.append(&row("Zoom factor:", &zoom_scale));

        let pause_gesture = check(
            "Right-click thumbnail to pause/unpause",
            get_bool(&cfg, "pause_on_rightclick", true),
        );
        beh_v.append(&check_row(&pause_gesture));
        beh.set_child(Some(&beh_v));
        left.append(&beh);

        // ---- Clients ----
        // One row per known EVE title (live windows first, then titles
        // already present in hotkey_keys/paused_clients): the Pause
        // checkbox freezes the thumbnail, the key dropdown assigns the
        // hotkey digit ("Auto" lets the overlay pick the lowest free
        // one; picking a taken digit steals it back to Auto).
        let hotkey_keys = cfg
            .get("hotkey_keys")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let hotkey_groups = cfg
            .get("hotkey_groups")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let paused_set: std::collections::HashSet<String> = cfg
            .get("paused_clients")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        // "group:<acct>" hotkey_keys entries are digits, not titles —
        // listing them would spawn phantom rows that write junk back
        // into hotkey_groups on every Apply.
        let mut stale: Vec<String> = hotkey_keys
            .keys()
            .map(String::as_str)
            .chain(paused_set.iter().map(String::as_str))
            .chain(hotkey_groups.keys().map(String::as_str))
            .filter(|t| !live_titles.iter().any(|l| l == t))
            .filter(|t| !t.starts_with("group:"))
            .map(String::from)
            .collect();
        stale.sort();
        stale.dedup();
        let all_clients: Vec<String> = live_titles.iter().cloned().chain(stale).collect();

        let client_rows = Rc::new(RefCell::new(
            Vec::<(String, gtk4::CheckButton, gtk4::ComboBoxText, gtk4::ComboBoxText)>::new(),
        ));
        if !all_clients.is_empty() {
            let cli = frame("Clients");
            let cli_v = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
            let hint = gtk4::Label::new(Some(
                "Pause freezes the thumbnail; acct groups share one hotkey digit (edit any row in the group).",
            ));
            hint.set_halign(gtk4::Align::Start);
            hint.set_margin_start(10);
            hint.set_margin_top(4);
            hint.set_opacity(0.65);
            cli_v.append(&hint);
            let scroll = gtk4::ScrolledWindow::new();
            scroll.set_vexpand(true);
            scroll.set_size_request(-1, 160);
            scroll.set_hscrollbar_policy(gtk4::PolicyType::Never);
            let list = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
            for title in &all_clients {
                let r = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
                r.set_margin_start(10);
                r.set_margin_end(10);
                let lbl = gtk4::Label::new(Some(title));
                lbl.set_halign(gtk4::Align::Start);
                lbl.set_hexpand(true);
                lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
                lbl.set_width_chars(12);
                let cb = gtk4::CheckButton::with_label("Pause");
                cb.set_active(paused_set.contains(title));
                // Account slot: clients in the same slot share one
                // hotkey digit (same-account characters can never be
                // online together, so the shared digit is unambiguous).
                let acct = gtk4::ComboBoxText::new();
                acct.append(Some("-"), "-");
                for a in 1..=9u8 {
                    acct.append(Some(&a.to_string()), &a.to_string());
                }
                let cur_acct = hotkey_groups
                    .get(title)
                    .and_then(|v| v.as_str())
                    .unwrap_or("-");
                acct.set_active_id(Some(cur_acct));
                // Duplicate digits are allowed on purpose for manual
                // sharing. The digit combo edits the effective hotkey
                // key: the title itself when ungrouped, "group:<acct>"
                // when grouped (all account members share that digit).
                let combo = gtk4::ComboBoxText::new();
                combo.append(Some("auto"), "Auto");
                for d in 1..=9u8 {
                    combo.append(Some(&d.to_string()), &d.to_string());
                }
                let eff_key = |acct_id: &str| {
                    if acct_id == "-" {
                        title.clone()
                    } else {
                        format!("group:{acct_id}")
                    }
                };
                let digit = hotkey_keys
                    .get(eff_key(cur_acct).as_str())
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if (1..=9).contains(&digit) {
                    combo.set_active_id(Some(&digit.to_string()));
                } else {
                    combo.set_active_id(Some("auto"));
                }
                // Grouped clients share the group's digit: the combo edits
                // the effective key (the title when ungrouped, the shared
                // "group:<acct>" digit when grouped) and sibling rows stay
                // in sync via the mirror handler below.
                {
                    // Switching the account slot retargets the digit
                    // combo at the new effective key's stored digit.
                    let key_c = combo.clone();
                    let title_c = title.clone();
                    let hk_c = hotkey_keys.clone();
                    acct.connect_active_id_notify(move |c| {
                        let id = c.active_id().unwrap_or_else(|| "-".into());
                        let key = if id == "-" {
                            title_c.clone()
                        } else {
                            format!("group:{id}")
                        };
                        let d = hk_c
                            .get(key.as_str())
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let id_str = if (1..=9).contains(&d) {
                            d.to_string()
                        } else {
                            "auto".to_string()
                        };
                        key_c.set_active_id(Some(id_str.as_str()));
                    });
                }
                client_rows.borrow_mut().push((
                    title.clone(),
                    cb.clone(),
                    combo.clone(),
                    acct.clone(),
                ));
                r.append(&lbl);
                r.append(&cb);
                r.append(&acct);
                r.append(&combo);
                list.append(&r);
            }
            // Rows sharing an account slot edit the same "group:<acct>"
            // digit: mirror digit changes across siblings so they can't
            // disagree. set_active_id emits notify synchronously, so a
            // shared guard keeps the mirror updates from recursing back
            // into each other; the outermost handler's loop already
            // covers every sibling, making nested notifies redundant.
            let propagating = Rc::new(Cell::new(false));
            let row_widgets: Vec<(gtk4::ComboBoxText, gtk4::ComboBoxText)> = client_rows
                .borrow()
                .iter()
                .map(|(_, _, c, a)| (a.clone(), c.clone()))
                .collect();
            for (acct_w, combo_w) in &row_widgets {
                let siblings = row_widgets.clone();
                let acct_c = acct_w.clone();
                let combo_c = combo_w.clone();
                let busy = propagating.clone();
                combo_c.connect_active_id_notify(move |c| {
                    if busy.replace(true) {
                        return;
                    }
                    if let Some(acct) = acct_c.active_id() {
                        if acct.as_str() != "-" {
                            if let Some(id) = c.active_id() {
                                for (sa, sc) in &siblings {
                                    if sa.active_id().as_deref() == Some(acct.as_str())
                                        && sc.active_id().as_deref() != Some(id.as_str())
                                    {
                                        sc.set_active_id(Some(id.as_str()));
                                    }
                                }
                            }
                        }
                    }
                    busy.set(false);
                });
            }
            scroll.set_child(Some(&list));
            cli_v.append(&scroll);
            cli.set_child(Some(&cli_v));
            cli.set_vexpand(true);
            right.append(&cli);
        } else {
            let cli = frame("Clients");
            let none = gtk4::Label::new(Some("No EVE clients detected."));
            none.set_halign(gtk4::Align::Start);
            none.set_margin_start(10);
            none.set_margin_top(8);
            none.set_opacity(0.65);
            cli.set_child(Some(&none));
            right.append(&cli);
        }

        // ---- Hotkeys ----
        let hk = frame("Global hotkeys");
        let hk_v = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        let hotkeys = check("Enable global hotkeys", get_bool(&cfg, "hotkeys_enabled", true));
        let hk_overlay = check("Show hotkey badges on thumbnails", get_bool(&cfg, "show_hotkey_overlay", true));
        hk_v.append(&check_row(&hotkeys));
        hk_v.append(&check_row(&hk_overlay));
        let mods_combo = gtk4::ComboBoxText::new();
        for m in ["CTRL+ALT", "CTRL", "CTRL+SHIFT", "ALT"] {
            mods_combo.append(Some(m), m);
        }
        let cur_mods = get_str(&cfg, "hotkey_mods", "CTRL+ALT");
        mods_combo.set_active_id(Some(&cur_mods));
        hk_v.append(&row("Modifiers:", &mods_combo));
        hk.set_child(Some(&hk_v));
        left.append(&hk);

        // ---- Appearance ----
        let app = frame("Appearance");
        let app_v = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        let color_entry = gtk4::Entry::new();
        color_entry.set_placeholder_text(Some("#00FF00"));
        color_entry.set_width_request(110);
        color_entry.set_text(&get_str(&cfg, "active_border_color", "#00FF00"));
        app_v.append(&row("Active border color:", &color_entry));
        app.set_child(Some(&app_v));
        left.append(&app);

        // ---- Buttons ----
        let btns = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        btns.set_halign(gtk4::Align::End);
        btns.set_margin_top(10);
        btns.set_margin_bottom(6);
        btns.set_margin_end(10);
        let save_layout = gtk4::Button::with_label("Save Layout");
        let cancel = gtk4::Button::with_label("Cancel");
        let apply = gtk4::Button::with_label("Apply");
        apply.add_css_class("suggested-action");
        btns.append(&save_layout);
        btns.append(&cancel);
        btns.append(&apply);
        outer.append(&btns);

        win.set_child(Some(&outer));

        // Save Layout: the overlay mirrors live thumbnail positions to
        // layout-state.json; copy them into config.json's
        // thumbnail_positions so they survive restarts.
        save_layout.connect_clicked(|_| {
            let Ok(text) = std::fs::read_to_string(
                fleetglass::config_dir().join("layout-state.json"),
            ) else {
                return;
            };
            let Ok(v) = serde_json::from_str::<Value>(&text) else {
                return;
            };
            let Some(pos) = v.get("positions").cloned() else {
                return;
            };
            let mut cfg = load_config();
            if !cfg.is_object() {
                cfg = json!({});
            }
            cfg.as_object_mut()
                .unwrap()
                .insert("thumbnail_positions".to_string(), pos);
            save_config(&cfg);
        });

        // Apply: merge our keys into the existing config, preserving the rest.
        let apply_click = {
            let (size_c, fps_c, out_c, grid, zoom, col, mods_c) = (
                size_combo.clone(), fps.clone(), out_combo.clone(),
                grid_spin.clone(), zoom_scale.clone(), color_entry.clone(),
                mods_combo.clone(),
            );
            let client_rows_c = client_rows.clone();
            let hk_existing_c = hotkey_keys.clone();
            let (ha, zh, sg, es, so, aot, hk, hko, pg) = (
                hide_active.clone(), zoom_hover.clone(), snap_grid.clone(),
                edge_snap.clone(), show_overlay.clone(), always_on_top.clone(),
                hotkeys.clone(), hk_overlay.clone(), pause_gesture.clone(),
            );
            move || {
                let mut v = load_config();
                if !v.is_object() {
                    v = json!({});
                }
                let m = v.as_object_mut().unwrap();
                let set = |m: &mut Map<String, Value>, k: &str, val: Value| {
                    m.insert(k.to_string(), val);
                };
                if let Some(id) = size_c.active_id() {
                    if let Some((w, h)) = id.split_once('x') {
                        if let (Ok(w), Ok(h)) = (w.parse::<i64>(), h.parse::<i64>()) {
                            set(m, "thumbnail_width", json!(w));
                            set(m, "thumbnail_height", json!(h));
                        }
                    }
                }
                if let Some(id) = fps_c.active_id() {
                    if let Ok(f) = id.parse::<i64>() {
                        set(m, "refresh_fps", json!(f));
                    }
                }
                if let Some(id) = out_c.active_id() {
                    set(m, "thumbnail_output", json!(id.to_string()));
                }
                set(m, "hide_active_client", json!(ha.is_active()));
                set(m, "zoom_on_hover", json!(zh.is_active()));
                set(m, "snap_to_grid", json!(sg.is_active()));
                set(m, "edge_snap", json!(es.is_active()));
                set(m, "show_overlay", json!(so.is_active()));
                set(m, "always_on_top", json!(aot.is_active()));
                set(m, "hotkeys_enabled", json!(hk.is_active()));
                set(m, "show_hotkey_overlay", json!(hko.is_active()));
                set(m, "pause_on_rightclick", json!(pg.is_active()));
                if let Some(id) = mods_c.active_id() {
                    set(m, "hotkey_mods", json!(id.to_string()));
                }
                // Only rewrite the per-client maps when the dialog actually
                // listed clients; an empty roster must not wipe them.
                if !client_rows_c.borrow().is_empty() {
                    // Keep hotkey_keys entries the dialog does not manage:
                    // "group:<acct>" digits for accounts with no listed
                    // rows and digits for titles absent from the roster
                    // (the overlay treats absent keys as reserved).
                    // Entries for listed titles are rebuilt below.
                    let row_titles: std::collections::HashSet<String> = client_rows_c
                        .borrow()
                        .iter()
                        .map(|(t, ..)| t.clone())
                        .collect();
                    let mut hk_map = serde_json::Map::new();
                    for (k, val) in hk_existing_c.iter() {
                        if k.starts_with("group:") || !row_titles.contains(k) {
                            hk_map.insert(k.clone(), val.clone());
                        }
                    }
                    let mut hk_groups = serde_json::Map::new();
                    let mut paused: Vec<String> = Vec::new();
                    // First row per account decides the group's digit;
                    // sibling combos are kept in sync so they agree.
                    let mut group_digits: std::collections::HashMap<String, Option<u64>> =
                        std::collections::HashMap::new();
                    for (title, cb, combo, acct) in client_rows_c.borrow().iter() {
                        if cb.is_active() {
                            paused.push(title.clone());
                        }
                        let acct_id = acct.active_id().unwrap_or_else(|| "-".into());
                        if acct_id != "-" {
                            hk_groups.insert(title.clone(), json!(acct_id.to_string()));
                            group_digits.entry(acct_id.to_string()).or_insert_with(|| {
                                combo
                                    .active_id()
                                    .and_then(|id| id.parse::<u64>().ok())
                                    .filter(|d| (1..=9).contains(d))
                            });
                            continue; // grouped clients use the group's digit
                        }
                        if let Some(id) = combo.active_id() {
                            if id != "auto" {
                                if let Ok(d) = id.parse::<u64>() {
                                    hk_map.insert(title.clone(), json!(d));
                                }
                            }
                        }
                    }
                    for (acct, d) in group_digits {
                        let key = format!("group:{acct}");
                        match d {
                            Some(d) => {
                                hk_map.insert(key, json!(d));
                            }
                            None => {
                                hk_map.remove(&key);
                            }
                        }
                    }
                    paused.sort();
                    set(m, "hotkey_keys", Value::Object(hk_map));
                    set(m, "hotkey_groups", Value::Object(hk_groups));
                    set(m, "paused_clients", json!(paused));
                }
                set(m, "grid_size", json!(grid.value() as i64));
                set(m, "zoom_factor", json!(zoom.value()));
                let c = col.text().trim().to_string();
                if c.starts_with('#') && c.len() == 7 {
                    set(m, "active_border_color", json!(c.to_uppercase()));
                }
                save_config(&v);
            }
        };
        apply.connect_clicked(move |_| {
            apply_click();
        });
        let win_c = win.clone();
        cancel.connect_clicked(move |_| {
            win_c.close();
        });

        win.present();
    });
    app.run();
}
