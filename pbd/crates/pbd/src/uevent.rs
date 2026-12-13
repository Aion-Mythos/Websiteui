//! Kernel uevents for the `power_supply` subsystem, read straight from a
//! `NETLINK_KOBJECT_UEVENT` socket (no libudev needed).

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;

fn open_socket() -> std::io::Result<OwnedFd> {
    // SAFETY: plain libc calls on a socket we own; errors are checked.
    unsafe {
        let fd = libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            libc::NETLINK_KOBJECT_UEVENT,
        );
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd = OwnedFd::from_raw_fd(fd);
        let mut addr: libc::sockaddr_nl = std::mem::zeroed();
        addr.nl_family = libc::AF_NETLINK as u16;
        addr.nl_groups = 1; // kernel uevent multicast group
        let r = libc::bind(
            fd.as_raw_fd(),
            &addr as *const libc::sockaddr_nl as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_nl>() as u32,
        );
        if r < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(fd)
    }
}

/// True for a uevent payload (`action@devpath\0KEY=VAL\0...`) about a power supply.
pub fn is_power_supply_event(buf: &[u8]) -> bool {
    buf.split(|b| *b == 0).any(|f| f == b"SUBSYSTEM=power_supply")
}

/// Start listening. Each matching event sends `()`; bursts collapse because
/// the channel holds one item. Returns an error if the socket can't be opened.
pub fn spawn() -> std::io::Result<mpsc::Receiver<()>> {
    // SAFETY: the OwnedFd is moved into the AsyncFd and lives exactly as long as it.
    let fd = unsafe { AsyncFd::register_with_interest(open_socket()?, tokio::io::Interest::READABLE)? };
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        let mut buf = vec![0u8; 8192];
        loop {
            let Ok(mut guard) = fd.readable().await else { break };
            loop {
                // SAFETY: buf is valid for buf.len() bytes.
                let n = unsafe {
                    libc::recv(fd.get_ref().as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0)
                };
                if n < 0 {
                    let e = std::io::Error::last_os_error();
                    if e.kind() == std::io::ErrorKind::WouldBlock {
                        guard.clear_ready();
                        break;
                    }
                    tracing::warn!("uevent socket: {e}");
                    return;
                }
                if is_power_supply_event(&buf[..n as usize]) {
                    let _ = tx.try_send(());
                }
            }
        }
    });
    Ok(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_subsystem() {
        let ev = b"change@/devices/LNXSYSTM:00/BAT0\0ACTION=change\0SUBSYSTEM=power_supply\0POWER_SUPPLY_NAME=BAT0\0";
        assert!(is_power_supply_event(ev));
        let other = b"add@/devices/usb1\0ACTION=add\0SUBSYSTEM=usb\0";
        assert!(!is_power_supply_event(other));
        // libudev-format messages also carry the key
        assert!(!is_power_supply_event(b"libudev\0SUBSYSTEM=power_supply_x\0"));
    }
}
