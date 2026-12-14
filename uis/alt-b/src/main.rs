//! TheKVM desktop UI variant B — "command deck" (screens-only prototype).
//!
//! All screen state is mock state held in Slint properties (see
//! `ui/app.slint`); the scan -> pick -> connect -> code-compare -> allow
//! flow is simulated inside Slint so every screen and dialog can be
//! reviewed without a daemon. The only real wiring is at this seam:
//! the link/discovery port and the role vocabulary come from
//! `kvm-protocol` / `kvm-core`, which is where a backend integration
//! would attach its callbacks.

slint::include_modules!();

/// `kvm_core::Mode` -> the exact label the role dropdown uses in the
/// shipping UI, so the mock vocabulary cannot drift from the core enum.
fn role_label(mode: kvm_core::Mode) -> &'static str {
    match mode {
        kvm_core::Mode::Bidirectional => "Both ways",
        kvm_core::Mode::ServerClient => "Server",
        kvm_core::Mode::ClientOnly => "Client",
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    eprintln!(
        "kvm-ui-alt-b (screens-only mock): link port {}, default role '{}'",
        kvm_protocol::DEFAULT_PORT,
        role_label(kvm_core::Mode::Bidirectional)
    );
    let ui = AppWindow::new()?;
    // Demo/review aids (screens-only build): start on a chosen screen
    // or with a pairing dialog already open, e.g.
    //   THEKVM_ALT_B_VIEW=connect THEKVM_ALT_B_DIALOG=incoming-pairing
    if let Ok(view) = std::env::var("THEKVM_ALT_B_VIEW") {
        ui.set_view(view.into());
    }
    if let Ok(section) = std::env::var("THEKVM_ALT_B_SECTION") {
        ui.set_settings_section(section.into());
    }
    if let Ok(page) = std::env::var("THEKVM_ALT_B_GUIDE") {
        if let Ok(page) = page.parse::<i32>() {
            ui.set_guide_page(page);
        }
    }
    match std::env::var("THEKVM_ALT_B_DIALOG").as_deref() {
        Ok("outgoing") => {
            ui.set_pending_peer_name("Studio-PC".into());
            ui.set_pending_peer_address("192.168.1.34".into());
            ui.set_pending_verification_code("482916".into());
        }
        Ok("incoming-pairing") => {
            ui.set_incoming_pairing("Studio-PC".into());
            ui.set_incoming_code("731045".into());
            ui.set_incoming_fingerprint("C41D | 90A2 | 77BE | 1F0A | 83D4 | 2C9E".into());
            ui.set_incoming_peer_address("192.168.1.34".into());
        }
        Ok("incoming-link") => {
            ui.set_incoming_link("Studio-PC".into());
            ui.set_incoming_peer_address("192.168.1.34".into());
        }
        _ => {}
    }
    ui.run()?;
    Ok(())
}
