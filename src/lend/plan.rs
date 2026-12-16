use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddrV4};

use super::modems::{Device, Kind, Sysfs, select};
use super::route::{INTERNET, Route, Routes, Way, best};
use super::settings::{Modems, Streams};
use super::status::{Found, LinkState};

const MAX_DISCOVERED: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    pub index: u32,
    pub addresses: Vec<(Ipv4Addr, Ipv4Addr)>,
}

pub trait Routing {
    fn plain(&mut self, destination: Ipv4Addr) -> Option<Route>;
    fn through(
        &mut self,
        interface: u32,
        destination: Ipv4Addr,
        source: Option<Ipv4Addr>,
    ) -> Option<Route>;
}

impl Routing for Routes {
    fn plain(&mut self, destination: Ipv4Addr) -> Option<Route> {
        Routes::plain(self, destination)
    }

    fn through(
        &mut self,
        interface: u32,
        destination: Ipv4Addr,
        source: Option<Ipv4Addr>,
    ) -> Option<Route> {
        Routes::through(self, interface, destination, source)
    }
}

/// One end of a relay: the interface and the box's address on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct End {
    pub interface: String,
    pub index: u32,
    pub address: Ipv4Addr,
}

/// A modem to lend, with the reason if that isn't possible now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    pub id: String,
    pub port: Option<String>,
    pub interface: Option<String>,
    pub label: String,
    pub path: Result<End, LinkState>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamPath {
    pub stream: SocketAddrV4,
    pub found: Found,
    pub way: Option<StreamWay>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamWay {
    pub end: End,
    /// The routing table would take a modem, so the interface has to be forced.
    pub bound: bool,
}

pub struct Plan {
    pub slots: Vec<Slot>,
    pub streams: Vec<StreamPath>,
}

pub struct Network<'a, R> {
    pub sysfs: &'a Sysfs,
    pub devices: Vec<Device>,
    pub interfaces: Vec<Interface>,
    pub routing: &'a mut R,
}

impl<R: Routing> Network<'_, R> {
    pub fn plan(
        &mut self,
        modems: &Modems,
        streams: &Streams,
        discovered: &[SocketAddrV4],
    ) -> Plan {
        let slots = self.slots(modems);
        let streams = match streams {
            Streams::List(streams) => self.streams(streams, Found::Set, &slots),
            Streams::Auto => self.streams(discovered, Found::Auto, &slots),
        };
        Plan { slots, streams }
    }

    fn slots(&mut self, modems: &Modems) -> Vec<Slot> {
        let selected = match modems {
            Modems::All => self
                .devices
                .iter()
                .filter(|device| device.kind == Kind::Modem)
                .cloned()
                .map(Ok)
                .collect(),
            Modems::List(_, names) => select(self.sysfs, &self.devices, names),
        };
        let mut slots: Vec<Slot> = vec![];
        for device in selected {
            let mut slot = match device {
                Ok(device) => Slot {
                    id: device.name().to_string(),
                    path: self.modem_path(&device),
                    port: device.port,
                    interface: Some(device.interface),
                    label: device.label,
                },
                Err(name) => {
                    let is_port = name.starts_with(|c: char| c.is_ascii_digit());
                    Slot {
                        id: name.clone(),
                        port: is_port.then(|| name.clone()),
                        interface: (!is_port).then_some(name),
                        label: "modem".to_string(),
                        path: Err(LinkState::Absent),
                    }
                }
            };
            // One USB device with two network interfaces
            if slots.iter().any(|other| other.id == slot.id) {
                slot.id = format!("{}/{}", slot.id, slot.interface.as_deref().unwrap_or(""));
            }
            slots.push(slot);
        }
        slots
    }

    fn modem_path(&mut self, device: &Device) -> Result<End, LinkState> {
        let end = self.end(&device.interface).ok_or(LinkState::NoAddress)?;
        match self.routing.through(end.index, INTERNET, Some(end.address)) {
            Some(route) if !route.local => Ok(end),
            _ => Err(LinkState::NoRoute),
        }
    }

    fn end(&self, interface: &str) -> Option<End> {
        let interface = self.interfaces.iter().find(|i| i.name == interface)?;
        let (address, _) = interface.addresses.iter().find(|(ip, _)| usable(*ip))?;
        Some(End {
            interface: interface.name.clone(),
            index: interface.index,
            address: *address,
        })
    }

    fn streams(
        &mut self,
        streams: &[SocketAddrV4],
        found: Found,
        slots: &[Slot],
    ) -> Vec<StreamPath> {
        streams
            .iter()
            .map(|stream| StreamPath {
                stream: *stream,
                found,
                way: self.way(*stream.ip(), slots),
            })
            .collect()
    }

    /// A stream behind a modem would mean the relay lends the modem to itself:
    /// it says connected and carries nothing. So never through one.
    fn way(&mut self, stream: Ipv4Addr, slots: &[Slot]) -> Option<StreamWay> {
        if let Some(route) = self.routing.plain(stream) {
            if route.local {
                return None;
            }
            let interface = self
                .interfaces
                .iter()
                .find(|interface| Some(interface.index) == route.interface)?;
            if !self.is_modem(&interface.name, slots) {
                return Some(StreamWay {
                    end: self.end(&interface.name.clone())?,
                    bound: false,
                });
            }
        }
        let mut ways = vec![];
        for interface in &self.interfaces {
            if is_loopback(interface) || self.is_modem(&interface.name, slots) {
                continue;
            }
            if let Some(route) = self.routing.through(interface.index, stream, None)
                && !route.local
            {
                ways.push(Way {
                    interface: interface.name.clone(),
                    wireless: self.sysfs.is_wireless(&interface.name),
                    virtual_device: self.sysfs.is_virtual(&interface.name),
                    route,
                });
            }
        }
        Some(StreamWay {
            end: self.end(&best(ways)?.interface)?,
            bound: true,
        })
    }

    fn is_modem(&self, interface: &str, slots: &[Slot]) -> bool {
        slots
            .iter()
            .any(|slot| slot.interface.as_deref() == Some(interface))
            || self
                .devices
                .iter()
                .any(|device| device.interface == interface && device.kind == Kind::Modem)
    }
}

/// Announced streams that are on a network of this box. A relay to one that is
/// `kept` goes on although the announcement has run out.
pub fn discovered(
    announced: &BTreeMap<String, Vec<SocketAddrV4>>,
    kept: &[SocketAddrV4],
    interfaces: &[Interface],
    devices: &[Device],
) -> Vec<SocketAddrV4> {
    let networks: Vec<_> = interfaces
        .iter()
        .filter(|interface| {
            !is_loopback(interface)
                && !devices
                    .iter()
                    .any(|device| device.interface == interface.name && device.kind == Kind::Modem)
        })
        .flat_map(|interface| &interface.addresses)
        .collect();
    let near = |stream: &&SocketAddrV4| {
        networks.iter().any(|(address, mask)| {
            // A single address has no neighbours
            *mask != Ipv4Addr::BROADCAST && address & mask == stream.ip() & mask
        }) && !interfaces
            .iter()
            .flat_map(|interface| &interface.addresses)
            .any(|(address, _)| address == stream.ip())
    };
    let mut streams: Vec<SocketAddrV4> = kept.to_vec();
    for addresses in announced.values() {
        if addresses.iter().any(|address| streams.contains(address)) {
            continue;
        }
        if let Some(stream) = addresses.iter().find(near) {
            streams.push(*stream);
        }
    }
    streams.sort();
    streams.truncate(MAX_DISCOVERED);
    streams
}

fn is_loopback(interface: &Interface) -> bool {
    interface.addresses.iter().any(|(ip, _)| ip.is_loopback())
}

fn usable(address: Ipv4Addr) -> bool {
    !address.is_loopback() && !address.is_link_local() && !address.is_unspecified()
}

#[cfg(test)]
mod tests {
    use super::super::modems::tests::Tree;
    use super::*;

    const ETH0: u32 = 2;
    const WLAN0: u32 = 3;
    const MODEM: u32 = 7;

    /// The kernel's answers for a destination: the normal one, and those of
    /// each interface.
    #[derive(Default)]
    struct Fake {
        plain: Option<Route>,
        through: Vec<(u32, u8, u32)>,
    }

    fn route(interface: u32, prefix: u8, metric: u32) -> Route {
        Route {
            interface: Some(interface),
            local: false,
            prefix,
            metric,
        }
    }

    impl Routing for Fake {
        fn plain(&mut self, _: Ipv4Addr) -> Option<Route> {
            self.plain
        }

        fn through(&mut self, index: u32, _: Ipv4Addr, _: Option<Ipv4Addr>) -> Option<Route> {
            self.through
                .iter()
                .find(|(interface, ..)| *interface == index)
                .map(|(interface, prefix, metric)| route(*interface, *prefix, *metric))
        }
    }

    fn interface(name: &str, index: u32, address: &str, mask: &str) -> Interface {
        Interface {
            name: name.into(),
            index,
            addresses: vec![(address.parse().unwrap(), mask.parse().unwrap())],
        }
    }

    fn tree() -> Tree {
        let tree = Tree::new();
        let pci = tree.0.join("devices/pci");
        std::fs::create_dir_all(&pci).unwrap();
        tree.usb("modem0", "3-1.1.3", "FM350-GL", "cdc_mbim", &[]);
        tree.net("eth0", "", Some(&pci));
        tree.net("wlan0", "", Some(&pci));
        std::fs::create_dir_all(tree.0.join("class/net/wlan0/wireless")).unwrap();
        tree
    }

    fn interfaces() -> Vec<Interface> {
        vec![
            interface("lo", 1, "127.0.0.1", "255.0.0.0"),
            interface("eth0", ETH0, "192.0.2.5", "255.255.255.0"),
            interface("wlan0", WLAN0, "192.0.2.6", "255.255.255.0"),
            interface("modem0", MODEM, "198.51.100.9", "255.255.255.255"),
        ]
    }

    fn plan(tree: &Tree, interfaces: Vec<Interface>, fake: &mut Fake, modems: Modems) -> Plan {
        let sysfs = tree.sysfs();
        Network {
            sysfs: &sysfs,
            devices: sysfs.devices(),
            interfaces,
            routing: fake,
        }
        .plan(
            &modems,
            &Streams::List(vec!["203.0.113.10:7777".parse().unwrap()]),
            &[],
        )
    }

    #[test]
    fn normal_routing_is_left_alone() {
        let mut fake = Fake {
            plain: Some(route(ETH0, 0, 100)),
            through: vec![(ETH0, 0, 100), (MODEM, 0, 700)],
        };
        let plan = plan(&tree(), interfaces(), &mut fake, Modems::All);
        let way = plan.streams[0].way.as_ref().unwrap();
        assert_eq!((way.end.interface.as_str(), way.bound), ("eth0", false));
        assert_eq!(plan.slots.len(), 1);
        assert_eq!(plan.slots[0].id, "3-1.1.3");
        assert_eq!(
            plan.slots[0].path.as_ref().unwrap().address,
            Ipv4Addr::new(198, 51, 100, 9)
        );
    }

    #[test]
    fn never_to_the_stream_through_a_modem() {
        let mut fake = Fake {
            plain: Some(route(MODEM, 0, 50)),
            through: vec![(WLAN0, 0, 100), (ETH0, 0, 600), (MODEM, 0, 50)],
        };
        let way = plan(&tree(), interfaces(), &mut fake, Modems::All)
            .streams
            .remove(0)
            .way
            .unwrap();
        assert_eq!((way.end.interface.as_str(), way.bound), ("eth0", true));
        // Also if that modem isn't one of the lent ones
        let other = Modems::List(1, vec!["9-9".into()]);
        let way = plan(&tree(), interfaces(), &mut fake, other)
            .streams
            .remove(0)
            .way
            .unwrap();
        assert_eq!((way.end.interface.as_str(), way.bound), ("eth0", true));
        // Only the modem leads there
        fake.through.retain(|(index, ..)| *index == MODEM);
        let plan = plan(&tree(), interfaces(), &mut fake, Modems::All);
        assert_eq!(plan.streams[0].way, None);
    }

    #[test]
    fn a_modem_needs_an_address_and_a_route() {
        let mut fake = Fake {
            plain: Some(route(ETH0, 0, 100)),
            through: vec![(ETH0, 0, 100)],
        };
        let state = |plan: Plan| plan.slots[0].path.clone().unwrap_err();
        let tree = tree();
        assert_eq!(
            state(plan(&tree, interfaces(), &mut fake, Modems::All)),
            LinkState::NoRoute
        );
        let mut without = interfaces();
        without.pop();
        assert_eq!(
            state(plan(&tree, without, &mut fake, Modems::All)),
            LinkState::NoAddress
        );
        let absent = Modems::List(1, vec!["3-1.4".into()]);
        let plan = plan(&tree, interfaces(), &mut fake, absent);
        assert_eq!(plan.slots[0].port.as_deref(), Some("3-1.4"));
        assert_eq!(plan.slots[0].interface, None);
        assert_eq!(state(plan), LinkState::Absent);
    }

    #[test]
    fn only_streams_on_a_network_of_the_box_are_discovered() {
        let tree = tree();
        let devices = tree.sysfs().devices();
        let address = |text: &str| text.parse::<SocketAddrV4>().unwrap();
        let announced = BTreeMap::from([
            (
                "near".to_string(),
                vec![address("172.17.0.1:7777"), address("192.0.2.10:7777")],
            ),
            ("far".to_string(), vec![address("203.0.113.1:7777")]),
            ("itself".to_string(), vec![address("192.0.2.6:7777")]),
            ("modem".to_string(), vec![address("198.51.100.9:7777")]),
        ]);
        assert_eq!(
            discovered(&announced, &[], &interfaces(), &devices),
            [address("192.0.2.10:7777")]
        );
        let kept = [address("192.0.2.77:7777")];
        assert_eq!(
            discovered(&BTreeMap::new(), &kept, &interfaces(), &devices),
            kept
        );
        let many = (1..=20)
            .map(|n| {
                (
                    n.to_string(),
                    vec![address(&format!("192.0.2.{}:1", 100 + n))],
                )
            })
            .collect();
        assert_eq!(discovered(&many, &[], &interfaces(), &devices).len(), 8);
    }
}
