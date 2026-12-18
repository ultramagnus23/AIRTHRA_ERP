//! systemd readiness and watchdog notifications (`Type=notify`,
//! `WatchdogSec=`). Does nothing when not started by systemd.

/// Sends one `sd_notify` message, e.g. `READY=1` or `WATCHDOG=1`.
#[cfg(target_os = "linux")]
pub fn send(message: &str) {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    let path = path.to_string_lossy().into_owned();
    let address = match path.strip_prefix('@') {
        Some(name) => SocketAddr::from_abstract_name(name.as_bytes()),
        None => SocketAddr::from_pathname(&path),
    };
    let sent = address
        .and_then(|address| UnixDatagram::unbound()?.send_to_addr(message.as_bytes(), &address));
    if let Err(e) = sent {
        eprintln!("systemd notify failed: {e}");
    }
}

#[cfg(not(target_os = "linux"))]
pub fn send(_message: &str) {}
