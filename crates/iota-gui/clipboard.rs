//! System clipboard (GU-10, GC-3): arboard behind the client's P4-23 handler
//! hooks. The GUI answers `ClipboardRead` for real — the capability the TUI
//! had to decline (OSC 52 read is widely disabled by terminals) — so vim's
//! `"+p` is fully functional here.
//!
//! The handlers run synchronously on the event-loop thread inside
//! `Client::apply_message`, which is also winit's main thread — exactly where
//! macOS requires clipboard calls. Both directions are user-initiated (a
//! yank, a paste), so a milliseconds-scale read blocking the loop is
//! acceptable.

use std::cell::RefCell;
use std::rc::Rc;

use iota_client::Client;

/// Whether `register` names the X11/Wayland PRIMARY selection (vim's `"*`).
/// Everything else — `"+`, no register, unknown names — is the system
/// clipboard, which also matches vim's own `"*` ≡ `"+` equivalence on
/// platforms without a primary selection.
fn is_primary(register: Option<&str>) -> bool {
    register == Some("*")
}

/// Register both clipboard handlers over one arboard context. `Err` when the
/// platform clipboard is unavailable (headless session, missing portal); the
/// caller logs it and the P4-23 decline defaults stand, exactly as if no
/// handler existed.
///
/// The context lives for the app's lifetime inside the handlers. Recorded
/// quirk: on Linux without a clipboard manager, written contents die with
/// the process — arboard serves them only while the context lives.
pub(crate) fn install(client: &mut Client) -> Result<(), arboard::Error> {
    let clipboard = Rc::new(RefCell::new(arboard::Clipboard::new()?));
    let reader = Rc::clone(&clipboard);
    client.on_clipboard_read(move |register| {
        match get_text(&mut reader.borrow_mut(), is_primary(register)) {
            Ok(text) => Some(text),
            // An empty/unreadable clipboard answers "unavailable", the same
            // `None` the server gets from a client with no clipboard at all.
            Err(err) => {
                log::debug!("clipboard read failed: {err}");
                None
            }
        }
    });
    client.on_clipboard_write(move |register, text| {
        if let Err(err) = set_text(&mut clipboard.borrow_mut(), is_primary(register), text) {
            // The wire Acks regardless (P4-22 made the ack vestigial), so a
            // failed write can only be logged.
            log::warn!("clipboard write failed: {err}");
        }
    });
    Ok(())
}

#[cfg(target_os = "linux")]
fn kind(primary: bool) -> arboard::LinuxClipboardKind {
    if primary {
        arboard::LinuxClipboardKind::Primary
    } else {
        arboard::LinuxClipboardKind::Clipboard
    }
}

#[cfg(target_os = "linux")]
fn get_text(clipboard: &mut arboard::Clipboard, primary: bool) -> Result<String, arboard::Error> {
    use arboard::GetExtLinux;
    clipboard.get().clipboard(kind(primary)).text()
}

#[cfg(not(target_os = "linux"))]
fn get_text(clipboard: &mut arboard::Clipboard, _primary: bool) -> Result<String, arboard::Error> {
    clipboard.get_text()
}

#[cfg(target_os = "linux")]
fn set_text(
    clipboard: &mut arboard::Clipboard,
    primary: bool,
    text: &str,
) -> Result<(), arboard::Error> {
    use arboard::SetExtLinux;
    clipboard
        .set()
        .clipboard(kind(primary))
        .text(text.to_owned())
}

#[cfg(not(target_os = "linux"))]
fn set_text(
    clipboard: &mut arboard::Clipboard,
    _primary: bool,
    text: &str,
) -> Result<(), arboard::Error> {
    clipboard.set_text(text.to_owned())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn only_star_names_the_primary_selection() {
        assert!(is_primary(Some("*")));
        assert!(!is_primary(Some("+")));
        assert!(!is_primary(None));
        assert!(!is_primary(Some("c")));
    }
}
