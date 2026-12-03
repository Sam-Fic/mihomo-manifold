//! Desktop proxy settings, for the proxy-only mode where nothing captures
//! traffic on its own and applications have to be pointed at the port.
//!
//! Everything here is best-effort: the schema belongs to gsettings-desktop-schemas
//! and a session may not have it, in which case the whole feature quietly does
//! nothing rather than taking the app down with it — looking a schema up that is
//! not installed aborts the process.

use gtk::gio;
use gtk::prelude::*;
use std::sync::atomic::{AtomicU16, Ordering};

/// Port published by this process. It lets shutdown undo only our own change
/// instead of blindly disabling a proxy the user configured independently.
static PUBLISHED_PORT: AtomicU16 = AtomicU16::new(0);

const SCHEMA: &str = "org.gnome.system.proxy";
const HTTP: &str = "org.gnome.system.proxy.http";
const HTTPS: &str = "org.gnome.system.proxy.https";
const SOCKS: &str = "org.gnome.system.proxy.socks";

/// `None` when the schema is not installed in this session.
fn settings(schema: &str) -> Option<gio::Settings> {
    let source = gio::SettingsSchemaSource::default()?;
    source.lookup(schema, true)?;
    Some(gio::Settings::new(schema))
}

pub fn is_available() -> bool {
    settings(SCHEMA).is_some()
}

/// Point the desktop at the core's mixed port. Returns false when the desktop
/// has no proxy settings to write.
pub fn set(host: &str, port: u16) -> bool {
    let Some(root) = settings(SCHEMA) else {
        return false;
    };

    for schema in [HTTP, HTTPS, SOCKS] {
        let Some(child) = settings(schema) else {
            continue;
        };
        let _ = child.set_string("host", host);
        let _ = child.set_int("port", port as i32);
    }
    // The mixed port speaks HTTP and SOCKS, so one address covers all three.
    let _ = root.set_string("mode", "manual");
    gio::Settings::sync();
    PUBLISHED_PORT.store(port, Ordering::Relaxed);
    true
}

/// Hand the desktop back to its default resolution.
pub fn clear() -> bool {
    let Some(root) = settings(SCHEMA) else {
        return false;
    };
    let _ = root.set_string("mode", "none");
    gio::Settings::sync();
    PUBLISHED_PORT.store(0, Ordering::Relaxed);
    true
}

/// Drop the ownership record after the proxy no longer points at this port.
/// Compare-and-swap avoids forgetting a newer publication.
pub fn forget_ours(port: u16) {
    let _ = PUBLISHED_PORT.compare_exchange(port, 0, Ordering::Relaxed, Ordering::Relaxed);
}

/// Clear the proxy only if it still points at the port we published. If the
/// user has since changed the system proxy, leave their setting alone.
pub fn clear_ours() {
    let port = PUBLISHED_PORT.swap(0, Ordering::Relaxed);
    if port != 0 && points_at("127.0.0.1", port) {
        clear();
    }
}

/// Whether the desktop currently points at this host and port.
pub fn points_at(host: &str, port: u16) -> bool {
    let Some(root) = settings(SCHEMA) else {
        return false;
    };
    if root.string("mode") != "manual" {
        return false;
    }
    settings(HTTP)
        .map(|http| http.string("host") == host && http.int("port") == port as i32)
        .unwrap_or(false)
}
