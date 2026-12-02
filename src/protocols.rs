//! Generated Wayland protocol bindings for the vendored XMLs in protocols/.
//!
//! All three ext protocols plus wlr-layer-shell share one module so
//! cross-protocol object references (create_source takes an
//! ext_foreign_toplevel_handle_v1, get_layer_surface takes a wl_surface)
//! resolve as siblings.

use wayland_client;
use wayland_client::protocol::*;

// generate_interfaces! emits shared helpers, so each XML gets its own
// submodule; the glob re-exports put every *_INTERFACE static in scope.
pub mod __interfaces_ext_image_capture_source {
    use wayland_client::protocol::__interfaces::*;
    use super::{
        EXT_FOREIGN_TOPLEVEL_HANDLE_V1_INTERFACE, ext_foreign_toplevel_handle_v1_interface,
    };
    wayland_scanner::generate_interfaces!("protocols/ext-image-capture-source-v1.xml");
}
pub mod __interfaces_ext_image_copy_capture {
    use wayland_client::protocol::__interfaces::*;
    use super::{EXT_IMAGE_CAPTURE_SOURCE_V1_INTERFACE, ext_image_capture_source_v1_interface};
    wayland_scanner::generate_interfaces!("protocols/ext-image-copy-capture-v1.xml");
}
pub mod __interfaces_ext_foreign_toplevel {
    wayland_scanner::generate_interfaces!("protocols/ext-foreign-toplevel-list-v1.xml");
}
pub mod __interfaces_wlr_layer_shell {
    use wayland_client::protocol::__interfaces::*;
    use super::{XDG_POPUP_INTERFACE, xdg_popup_interface};
    wayland_scanner::generate_interfaces!("protocols/wlr-layer-shell-unstable-v1.xml");
}
pub mod __interfaces_xdg_shell {
    use wayland_client::protocol::__interfaces::*;
    wayland_scanner::generate_interfaces!("protocols/xdg-shell.xml");
}
pub mod __interfaces_viewporter {
    use wayland_client::protocol::__interfaces::*;
    wayland_scanner::generate_interfaces!("protocols/viewporter.xml");
}
pub mod __interfaces_umbriel_global_shortcuts {
    wayland_scanner::generate_interfaces!("protocols/umbriel-global-shortcuts-v1.xml");
}
pub mod __interfaces_umbriel_capture_scale {
    use super::{
        EXT_FOREIGN_TOPLEVEL_HANDLE_V1_INTERFACE, ext_foreign_toplevel_handle_v1_interface,
    };
    wayland_scanner::generate_interfaces!("protocols/umbriel-capture-scale-v1.xml");
}
pub mod __interfaces_linux_dmabuf {
    use wayland_client::protocol::__interfaces::*;
    wayland_scanner::generate_interfaces!("protocols/linux-dmabuf-unstable-v1.xml");
}
pub use __interfaces_ext_image_capture_source::*;
pub use __interfaces_ext_image_copy_capture::*;
pub use __interfaces_ext_foreign_toplevel::*;
pub use __interfaces_wlr_layer_shell::*;
pub use __interfaces_xdg_shell::*;
pub use __interfaces_viewporter::*;
pub use __interfaces_umbriel_global_shortcuts::*;
pub use __interfaces_umbriel_capture_scale::*;
pub use __interfaces_linux_dmabuf::*;

wayland_scanner::generate_client_code!("protocols/ext-image-capture-source-v1.xml");
wayland_scanner::generate_client_code!("protocols/ext-image-copy-capture-v1.xml");
wayland_scanner::generate_client_code!("protocols/ext-foreign-toplevel-list-v1.xml");
wayland_scanner::generate_client_code!("protocols/wlr-layer-shell-unstable-v1.xml");
wayland_scanner::generate_client_code!("protocols/xdg-shell.xml");
wayland_scanner::generate_client_code!("protocols/viewporter.xml");
wayland_scanner::generate_client_code!("protocols/umbriel-global-shortcuts-v1.xml");
wayland_scanner::generate_client_code!("protocols/umbriel-capture-scale-v1.xml");
wayland_scanner::generate_client_code!("protocols/linux-dmabuf-unstable-v1.xml");
