use std::io;
use std::net::Ipv4Addr;
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, Type};

const HEADER: usize = 16;
const MESSAGE: usize = 12;
/// From linux/rtnetlink.h, the libc crate has it for glibc only.
const RTM_F_FIB_MATCH: u32 = 0x2000;

/// Any address on the internet. Nothing is ever sent to it.
pub const INTERNET: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    pub interface: Option<u32>,
    /// Destination is this machine
    pub local: bool,
    pub prefix: u8,
    pub metric: u32,
}

/// Asks the kernel which way a packet would go. That includes routing rules and
/// tables, which reading the routing table would miss.
pub struct Routes {
    socket: Socket,
    sequence: u32,
}

impl Routes {
    pub fn new() -> io::Result<Self> {
        let socket = Socket::new(
            Domain::from(libc::AF_NETLINK),
            Type::RAW,
            Some(Protocol::from(libc::NETLINK_ROUTE)),
        )?;
        socket.set_read_timeout(Some(Duration::from_secs(1)))?;
        Ok(Self {
            socket,
            sequence: 0,
        })
    }

    /// Where a packet goes if nobody picks the interface.
    pub fn plain(&mut self, destination: Ipv4Addr) -> Option<Route> {
        self.ask(destination, None, None, false)
    }

    /// The table entry used through one interface. Without one, the kernel
    /// would take every address for a neighbour on that interface.
    pub fn through(
        &mut self,
        interface: u32,
        destination: Ipv4Addr,
        source: Option<Ipv4Addr>,
    ) -> Option<Route> {
        self.ask(destination, source, Some(interface), true)
    }

    fn ask(
        &mut self,
        destination: Ipv4Addr,
        source: Option<Ipv4Addr>,
        interface: Option<u32>,
        entry: bool,
    ) -> Option<Route> {
        self.sequence = self.sequence.wrapping_add(1);
        let request = request(self.sequence, destination, source, interface, entry);
        self.socket.send(&request).ok()?;
        let mut buffer = [0; 4096];
        for _ in 0..8 {
            let size = io::Read::read(&mut self.socket, &mut buffer).ok()?;
            if let Some(answer) = parse(&buffer[..size], self.sequence) {
                return answer;
            }
        }
        None
    }
}

fn request(
    sequence: u32,
    destination: Ipv4Addr,
    source: Option<Ipv4Addr>,
    interface: Option<u32>,
    entry: bool,
) -> Vec<u8> {
    let mut message = vec![0; HEADER + MESSAGE];
    message[4..6].copy_from_slice(&libc::RTM_GETROUTE.to_ne_bytes());
    message[6..8].copy_from_slice(&(libc::NLM_F_REQUEST as u16).to_ne_bytes());
    message[8..12].copy_from_slice(&sequence.to_ne_bytes());
    message[HEADER] = libc::AF_INET as u8;
    message[HEADER + 1] = 32;
    if entry {
        let flags = RTM_F_FIB_MATCH;
        message[HEADER + 8..HEADER + 12].copy_from_slice(&flags.to_ne_bytes());
    }
    let mut attribute = |kind: u16, value: [u8; 4]| {
        message.extend_from_slice(&8u16.to_ne_bytes());
        message.extend_from_slice(&kind.to_ne_bytes());
        message.extend_from_slice(&value);
    };
    attribute(libc::RTA_DST, destination.octets());
    if let Some(source) = source {
        attribute(libc::RTA_SRC, source.octets());
    }
    if let Some(interface) = interface {
        attribute(libc::RTA_OIF, interface.to_ne_bytes());
    }
    if source.is_some() {
        message[HEADER + 2] = 32;
    }
    let length = message.len() as u32;
    message[0..4].copy_from_slice(&length.to_ne_bytes());
    message
}

/// `None` if this isn't the answer to `sequence`, `Some(None)` for no route.
fn parse(message: &[u8], sequence: u32) -> Option<Option<Route>> {
    let u16_at = |at: usize| {
        Some(u16::from_ne_bytes(
            message.get(at..at + 2)?.try_into().ok()?,
        ))
    };
    let u32_at = |at: usize| {
        Some(u32::from_ne_bytes(
            message.get(at..at + 4)?.try_into().ok()?,
        ))
    };
    if u32_at(8)? != sequence {
        return None;
    }
    if u16_at(4)? != libc::RTM_NEWROUTE {
        return Some(None);
    }
    let end = (u32_at(0)? as usize).min(message.len());
    let mut route = Route {
        interface: None,
        prefix: *message.get(HEADER + 1)?,
        local: *message.get(HEADER + 7)? == libc::RTN_LOCAL,
        metric: 0,
    };
    let mut at = HEADER + MESSAGE;
    while at + 4 <= end {
        let length = u16_at(at)? as usize;
        if length < 4 {
            break;
        }
        match u16_at(at + 2)? {
            libc::RTA_OIF => route.interface = u32_at(at + 4),
            libc::RTA_PRIORITY => route.metric = u32_at(at + 4)?,
            _ => {}
        }
        at += length.next_multiple_of(4);
    }
    Some(Some(route))
}

/// A way to a stream that isn't a modem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Way {
    pub interface: u32,
    pub wireless: bool,
    pub virtual_device: bool,
    pub route: Route,
}

/// Longest prefix as in the kernel, then a cable before Wi-Fi before anything
/// virtual, then the metric.
pub fn best(ways: Vec<Way>) -> Option<Way> {
    ways.into_iter().min_by_key(|way| {
        (
            u8::MAX - way.route.prefix,
            way.virtual_device,
            way.wireless,
            way.route.metric,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_the_running_kernel() {
        let mut routes = Routes::new().unwrap();
        let route = routes.plain(Ipv4Addr::LOCALHOST).unwrap();
        assert!(route.local);
        assert_eq!(route.interface, Some(1));
        assert_eq!(routes.through(0x7fff_0000, INTERNET, None), None);
    }

    #[test]
    fn answers() {
        let mut message = vec![0; HEADER + MESSAGE];
        message[4..6].copy_from_slice(&libc::RTM_NEWROUTE.to_ne_bytes());
        message[8..12].copy_from_slice(&7u32.to_ne_bytes());
        message[HEADER + 1] = 24;
        message[HEADER + 7] = libc::RTN_UNICAST;
        for (kind, value) in [(libc::RTA_OIF, 3u32), (libc::RTA_PRIORITY, 700)] {
            message.extend_from_slice(&8u16.to_ne_bytes());
            message.extend_from_slice(&kind.to_ne_bytes());
            message.extend_from_slice(&value.to_ne_bytes());
        }
        let length = message.len() as u32;
        message[0..4].copy_from_slice(&length.to_ne_bytes());
        assert_eq!(
            parse(&message, 7),
            Some(Some(Route {
                interface: Some(3),
                local: false,
                prefix: 24,
                metric: 700
            }))
        );
        assert_eq!(parse(&message, 8), None);
        message[4..6].copy_from_slice(&(libc::NLMSG_ERROR as u16).to_ne_bytes());
        assert_eq!(parse(&message, 7), Some(None));
        for size in 0..message.len() {
            parse(&message[..size], 7);
        }
    }

    #[test]
    fn best_way_prefers_prefix_then_cable_then_metric() {
        const ETH0: u32 = 1;
        const ETH1: u32 = 2;
        const WLAN0: u32 = 3;
        const WG0: u32 = 4;
        let way = |interface, wireless, virtual_device, prefix, metric| Way {
            interface,
            wireless,
            virtual_device,
            route: Route {
                interface: Some(interface),
                local: false,
                prefix,
                metric,
            },
        };
        let interface = |ways| best(ways).unwrap().interface;
        let eth0 = way(ETH0, false, false, 0, 600);
        let wlan0 = way(WLAN0, true, false, 0, 100);
        let tunnel = way(WG0, false, true, 0, 0);
        assert_eq!(interface(vec![wlan0.clone(), tunnel, eth0.clone()]), ETH0);
        let near = way(WLAN0, true, false, 24, 600);
        assert_eq!(interface(vec![eth0.clone(), near]), WLAN0);
        let eth1 = way(ETH1, false, false, 0, 100);
        assert_eq!(interface(vec![eth0, eth1]), ETH1);
        assert_eq!(best(vec![]), None);
    }
}
