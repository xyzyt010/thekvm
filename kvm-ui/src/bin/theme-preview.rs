//! Development-only visual harness for the theme and cursor lights.
//! Renders the real AppWindow with seeded state so light/dark layouts can
//! be captured without touching a live session. Run:
//!   cargo run -p kvm-ui --bin theme-preview -- light

slint::include_modules!();

use slint::{Model as _, ModelRc, SharedString, VecModel};

fn main() {
    let ui = AppWindow::new().expect("create AppWindow");
    let dark = std::env::args().nth(1).as_deref() != Some("light");
    Theme::get(&ui).set_dark(dark);
    ui.set_dark_mode(dark);
    if std::env::args().nth(2).as_deref() == Some("settings") {
        ui.set_view(SharedString::from("settings"));
    }
    // A tall window renders the whole page for PrintWindow captures; the
    // window itself may extend past the physical screen, which is fine.
    if std::env::args().nth(3).as_deref() == Some("tall") {
        ui.window().set_size(slint::PhysicalSize::new(1518, 2600));
    }

    ui.set_device_name(SharedString::from("LAPTOP-A1JUOKI0"));
    ui.set_local_address(SharedString::from("192.168.1.8"));
    ui.set_connected(true);
    ui.set_multi_node(true);
    ui.set_grid_open(true);
    ui.set_session_active(true);
    ui.set_session_verified(true);
    ui.set_linked_peer_name(SharedString::from("hs01-Lenovo-YOGA"));
    ui.set_peer_on_right(true);
    ui.set_link_live(true);
    // Cursor on the peer: its dot is green, this computer's is grey.
    ui.set_outbound_driving(true);
    ui.set_driving_fingerprint(SharedString::from("peer-fp"));

    ui.set_connected_peers(ModelRc::new(VecModel::from(vec![ConnectedPeer {
        name: SharedString::from("hs01-Lenovo-YOGA"),
        address: SharedString::from("192.168.1.12:42110"),
        address_markup: slint::StyledText::from_plain_text("192.168.1.12:42110"),
        number: 2,
        fingerprint: SharedString::from("peer-fp"),
        driving: true,
    }])));
    ui.set_trusted_peers(ModelRc::new(VecModel::from(vec![
        TrustedPeer {
            name: SharedString::from("hs01-Lenovo-YOGA"),
            address: SharedString::from("192.168.1.12:42110"),
            address_markup: slint::StyledText::from_plain_text("192.168.1.12:42110"),
            fingerprint: SharedString::from("peer-fp"),
            is_android: false,
            connected: true,
            active: true,
            pointer_speed: 1.4,
            scroll_speed: 0.8,
        },
        TrustedPeer {
            name: SharedString::from("android-controller"),
            address: SharedString::from("192.168.1.31:42110"),
            address_markup: slint::StyledText::from_plain_text("192.168.1.31:42110"),
            fingerprint: SharedString::from("android-fp"),
            is_android: true,
            connected: false,
            active: false,
            pointer_speed: 1.0,
            scroll_speed: 1.0,
        },
    ])));
    ui.set_grid_peers(ModelRc::new(VecModel::from(vec![
        GridPeer {
            name: SharedString::from("LAPTOP-A1JUOKI0"),
            fingerprint: SharedString::from("self-fp"),
            col: 1,
            row: 1,
            is_self: true,
        },
        GridPeer {
            name: SharedString::from("hs01-Lenovo-YOGA"),
            fingerprint: SharedString::from("peer-fp"),
            col: 2,
            row: 1,
            is_self: false,
        },
    ])));

    eprintln!(
        "preview: grid-open={} grid-peers={} grid-drag={:?} multi-node={}",
        ui.get_grid_open(),
        ui.get_grid_peers().iter().count(),
        ui.get_grid_drag(),
        ui.get_multi_node()
    );
    ui.run().expect("run preview");
}
