use std::env;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};

/// Tells systemd something, does nothing without it.
pub fn notify(message: &str) {
    let Some(path) = env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    let path = path.as_encoded_bytes();
    let address = match path.strip_prefix(b"@") {
        Some(name) => SocketAddr::from_abstract_name(name),
        None => SocketAddr::from_pathname(env::var_os("NOTIFY_SOCKET").unwrap_or_default()),
    };
    if let (Ok(socket), Ok(address)) = (UnixDatagram::unbound(), address) {
        socket.send_to_addr(message.as_bytes(), &address).ok();
    }
}
