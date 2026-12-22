//! Debug probe: list every ext-foreign-toplevel Umbriel advertises with
//! its identifier/title. Run with `cargo run --bin tlprobe`.

#[path = "../protocols.rs"]
mod protocols;

use protocols::ext_foreign_toplevel_handle_v1::{
    Event as HandleEvent, ExtForeignToplevelHandleV1,
};
use protocols::ext_foreign_toplevel_list_v1::{
    Event as TlEvent, ExtForeignToplevelListV1,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use wayland_client::event_created_child;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};

#[derive(Default)]
struct State {
    toplevels: HashMap<u32, (Option<String>, Option<String>)>,
}

struct App {
    state: Rc<RefCell<State>>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for App {
    fn event(
        _state: &mut Self,
        _reg: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for App {
    fn event(
        state: &mut Self,
        _tl: &ExtForeignToplevelListV1,
        event: TlEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let TlEvent::Toplevel { toplevel } = event {
            state
                .state
                .borrow_mut()
                .toplevels
                .insert(toplevel.id().protocol_id(), (None, None));
        }
    }

    event_created_child!(
        App,
        ExtForeignToplevelListV1,
        [protocols::ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE
            => (ExtForeignToplevelHandleV1, ())]
    );
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for App {
    fn event(
        state: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: HandleEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut st = state.state.borrow_mut();
        let e = st.toplevels.entry(handle.id().protocol_id()).or_default();
        match event {
            HandleEvent::Identifier { identifier } => e.0 = Some(identifier),
            HandleEvent::Title { title } => e.1 = Some(title),
            _ => {}
        }
    }
}

fn main() {
    let conn = Connection::connect_to_env().expect("wayland connect");
    let (globals, mut queue) = registry_queue_init(&conn).expect("registry");
    let qh = queue.handle();
    let state = Rc::new(RefCell::new(State::default()));
    let mut app = App { state: state.clone() };

    let mut tl = None;
    for g in globals.contents().clone_list() {
        if g.interface == "ext_foreign_toplevel_list_v1" {
            tl = Some(globals.registry().bind::<ExtForeignToplevelListV1, _, _>(
                g.name, g.version.min(1), &qh, (),
            ));
        }
    }
    let Some(_tl) = tl else {
        eprintln!("ext_foreign_toplevel_list_v1 not advertised");
        return;
    };
    // Roundtrips: first delivers the toplevel objects, later ones their
    // identifier/title events.
    for _ in 0..3 {
        queue.roundtrip(&mut app).expect("roundtrip");
    }
    let st = state.borrow();
    let mut rows: Vec<_> = st.toplevels.iter().collect();
    rows.sort_by_key(|(id, _)| **id);
    for (id, (ident, title)) in rows {
        println!(
            "handle={id} ident={:?} title={:?}",
            ident.as_deref().unwrap_or("-"),
            title.as_deref().unwrap_or("-")
        );
    }
    eprintln!("{} toplevels", st.toplevels.len());
}
