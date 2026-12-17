use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddrV4};

use super::modems::{Device, Kind, Sysfs, problem, select};
use super::route::{INTERNET, Route, Routes, Way, best};
use super::settings::{Modems, Streams};
use super::status::{Found, LinkState};
use crate::relay::StreamerDevice;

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
    /// As in the settings
    pub name: String,
    pub port: Option<String>,
    pub interface: Option<String>,
    pub label: String,
    /// Why a name finds nothing, if there is something to say
    pub note: Option<String>,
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
    /// Nothing of the stream ever goes out through another interface, which
    /// could be a modem. What this leaves open is where replies come in.
    pub tie: StreamerDevice,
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
        let selected = self.selected(modems);
        let lent: Vec<u32> = selected
            .iter()
            .flatten()
            .filter_map(|device| device.index)
            .collect();
        let streams = match streams {
            Streams::List(streams) => self.streams(streams, Found::Set, &lent),
            Streams::Auto => self.streams(discovered, Found::Auto, &lent),
        };
        Plan {
            slots: self.slots(selected),
            streams,
        }
    }

    fn selected(&self, modems: &Modems) -> Vec<Result<Device, String>> {
        match modems {
            Modems::All => self
                .devices
                .iter()
                .filter(|device| device.kind == Kind::Modem)
                .cloned()
                .map(Ok)
                .collect(),
            Modems::List(_, names) => select(self.sysfs, &self.devices, names),
        }
    }

    fn slots(&mut self, selected: Vec<Result<Device, String>>) -> Vec<Slot> {
        let mut slots: Vec<Slot> = vec![];
        for device in selected {
            let mut slot = match device {
                Ok(device) => Slot {
                    id: device.name(),
                    name: device.name(),
                    path: self.modem_path(&device),
                    port: device.port,
                    interface: Some(device.interface),
                    label: device.label,
                    note: None,
                },
                Err(name) => {
                    let note = problem(self.sysfs, &self.devices, &name)
                        .map(|problem| problem.text().to_string());
                    let is_port = name.starts_with(|c: char| c.is_ascii_digit());
                    let place = name.split('@').next().unwrap_or(&name).to_string();
                    Slot {
                        id: name.clone(),
                        name,
                        port: is_port.then(|| place.clone()),
                        interface: (!is_port).then_some(place),
                        label: "modem".to_string(),
                        note,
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
        let end = self.end(device).ok_or(LinkState::NoAddress)?;
        match self.routing.through(end.index, INTERNET, Some(end.address)) {
            Some(route) if !route.local => Ok(end),
            _ => Err(LinkState::NoRoute),
        }
    }

    /// Device and address were read one after the other. They belong together
    /// only if the index is the same: names can have moved in between.
    fn end(&self, device: &Device) -> Option<End> {
        let interface = self
            .interfaces
            .iter()
            .find(|interface| interface.belongs_to(device) && !is_loopback(interface))?;
        let (address, _) = interface.addresses.iter().find(|(ip, _)| usable(*ip))?;
        Some(End {
            interface: interface.name.clone(),
            index: interface.index,
            address: *address,
        })
    }

    fn streams(&mut self, streams: &[SocketAddrV4], found: Found, lent: &[u32]) -> Vec<StreamPath> {
        streams
            .iter()
            .map(|stream| StreamPath {
                stream: *stream,
                found,
                way: self.way(*stream.ip(), lent),
            })
            .collect()
    }

    /// A stream behind a modem would mean the relay lends the modem to itself:
    /// it says connected and carries nothing. So never through one.
    fn way(&mut self, stream: Ipv4Addr, lent: &[u32]) -> Option<StreamWay> {
        let plain = self.routing.plain(stream);
        if plain.is_some_and(|route| route.local) {
            return None;
        }
        let plain = plain.and_then(|route| route.interface);
        let mut ways = vec![];
        for device in self.devices.iter().filter(|d| is_local(d, lent)) {
            let Some(end) = self.end(device) else {
                continue;
            };
            let Some(route) = self.routing.through(end.index, stream, None) else {
                continue;
            };
            // It can be an Ethernet adapter, and then leads to its network. A
            // phone nobody wants to lend leads further, through its internet.
            let leads_there = device.kind != Kind::MaybeModem || self.is_next_to(&end, stream);
            if !route.local && leads_there {
                ways.push(Way {
                    interface: end.index,
                    wireless: self.sysfs.is_wireless(&device.interface),
                    virtual_device: self.sysfs.is_virtual(&device.interface),
                    route,
                });
            }
        }
        let index = ways
            .iter()
            .map(|way| way.interface)
            .find(|index| Some(*index) == plain)
            .or_else(|| best(ways).map(|way| way.interface))?;
        let device = self.devices.iter().find(|d| d.index == Some(index))?;
        let end = self.end(device)?;
        let tie = if self.is_twice_on_its_network(&end, lent) {
            StreamerDevice::SendOnly {
                device: index,
                // Without the tie the login would go out through the modem. With
                // it, a login that is answered at the other interface only
                // doesn't come through, and the link stays at connecting.
                tied_websocket: Some(index) != plain,
            }
        } else {
            StreamerDevice::Only(index)
        };
        Some(StreamWay { end, tie })
    }

    /// On the interface's own network, without a gateway.
    fn is_next_to(&self, end: &End, stream: Ipv4Addr) -> bool {
        self.interfaces
            .iter()
            .any(|interface| interface.index == end.index && interface.has_neighbour(stream))
    }

    /// Cable and Wi-Fi on the same network. The kernel answers for either
    /// address on both, so replies can come in at the other interface, where a
    /// tied socket would never get them.
    fn is_twice_on_its_network(&self, end: &End, lent: &[u32]) -> bool {
        self.interfaces.iter().any(|other| {
            other.index != end.index
                && !is_loopback(other)
                && self
                    .devices
                    .iter()
                    .any(|device| other.belongs_to(device) && is_local(device, lent))
                && other.has_neighbour(end.address)
        })
    }
}

/// Neither a modem nor anything else that is lent.
fn is_local(device: &Device, lent: &[u32]) -> bool {
    device.kind != Kind::Modem && device.index.is_some_and(|index| !lent.contains(&index))
}

impl Interface {
    pub fn belongs_to(&self, device: &Device) -> bool {
        device.index == Some(self.index) && device.interface == self.name
    }

    fn has_neighbour(&self, address: Ipv4Addr) -> bool {
        self.addresses.iter().any(|(own, mask)| {
            // A single address has no neighbours
            *mask != Ipv4Addr::BROADCAST && own & mask == address & mask
        })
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
                && devices
                    .iter()
                    .any(|device| interface.belongs_to(device) && device.kind != Kind::Modem)
        })
        .collect();
    let near = |stream: &&SocketAddrV4| {
        networks
            .iter()
            .any(|interface| interface.has_neighbour(*stream.ip()))
            && !interfaces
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
    const PHONE: u32 = 8;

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
        tree.index("eth0", ETH0);
        tree.index("wlan0", WLAN0);
        tree.index("modem0", MODEM);
        std::fs::create_dir_all(tree.0.join("class/net/wlan0/wireless")).unwrap();
        tree
    }

    fn interfaces() -> Vec<Interface> {
        vec![
            interface("lo", 1, "127.0.0.1", "255.0.0.0"),
            interface("eth0", ETH0, "192.0.2.5", "255.255.255.0"),
            interface("wlan0", WLAN0, "198.18.0.6", "255.255.255.0"),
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

    fn way(plan: Plan) -> Option<(String, StreamerDevice)> {
        let way = plan.streams[0].way.clone()?;
        Some((way.end.interface, way.tie))
    }

    fn tied(interface: &str) -> Option<(String, StreamerDevice)> {
        let index = match interface {
            "eth0" => ETH0,
            "wlan0" => WLAN0,
            _ => PHONE,
        };
        Some((interface.to_string(), StreamerDevice::Only(index)))
    }

    /// Replies may come in at the other interface.
    fn shared(tied_websocket: bool) -> Option<(String, StreamerDevice)> {
        let device = ETH0;
        Some((
            "eth0".to_string(),
            StreamerDevice::SendOnly {
                device,
                tied_websocket,
            },
        ))
    }

    #[test]
    fn the_normal_way_is_taken_and_kept() {
        let mut fake = Fake {
            plain: Some(route(WLAN0, 0, 100)),
            through: vec![(WLAN0, 0, 100), (ETH0, 0, 600), (MODEM, 0, 700)],
        };
        let plan = plan(&tree(), interfaces(), &mut fake, Modems::All);
        assert_eq!(plan.slots.len(), 1);
        assert_eq!(plan.slots[0].id, "3-1.1.3");
        assert_eq!(
            plan.slots[0].path.as_ref().unwrap().address,
            Ipv4Addr::new(198, 51, 100, 9)
        );
        // Tied to it, or it would go on through the modem without Wi-Fi.
        assert_eq!(way(plan), tied("wlan0"));
    }

    #[test]
    fn cable_and_wifi_on_one_network() {
        let tree = tree();
        let mut interfaces = interfaces();
        interfaces[2].addresses = vec![([192, 0, 2, 6].into(), [255, 255, 255, 0].into())];
        let mut fake = Fake {
            plain: Some(route(ETH0, 24, 100)),
            through: vec![(ETH0, 24, 100), (WLAN0, 24, 600), (MODEM, 0, 50)],
        };
        let with = |interfaces: &[Interface], fake: &mut Fake| {
            way(plan(&tree, interfaces.to_vec(), fake, Modems::All))
        };
        assert_eq!(with(&interfaces, &mut fake), shared(false));
        // The normal way leads into the modem, so the login needs the tie.
        fake.plain = Some(route(MODEM, 0, 50));
        assert_eq!(with(&interfaces, &mut fake), shared(true));
        // A modem with the addresses of the own network isn't on it.
        fake.plain = Some(route(ETH0, 24, 100));
        interfaces[2] = interface("wlan0", WLAN0, "198.18.0.6", "255.255.255.0");
        interfaces[3] = interface("modem0", MODEM, "192.0.2.9", "255.255.255.0");
        assert_eq!(with(&interfaces, &mut fake), tied("eth0"));
        // Nor is loopback with an address of it
        tree.net("lo", "", None);
        tree.index("lo", 1);
        interfaces[0]
            .addresses
            .push(([192, 0, 2, 7].into(), [255, 255, 255, 0].into()));
        assert_eq!(with(&interfaces, &mut fake), tied("eth0"));
    }

    #[test]
    fn never_to_the_stream_through_a_modem() {
        let mut fake = Fake {
            plain: Some(route(MODEM, 0, 50)),
            through: vec![(WLAN0, 0, 100), (ETH0, 0, 600), (MODEM, 0, 50)],
        };
        let tree = tree();
        let mut with = |modems| way(plan(&tree, interfaces(), &mut fake, modems));
        assert_eq!(with(Modems::All), tied("eth0"));
        // Also if that modem isn't one of the lent ones
        let other = Modems::List(1, vec!["9-9".into()]);
        assert_eq!(with(other), tied("eth0"));
        // Only the modem leads there
        fake.through.retain(|(index, ..)| *index == MODEM);
        let plan = plan(&tree, interfaces(), &mut fake, Modems::All);
        assert_eq!(plan.streams[0].way, None);
    }

    #[test]
    fn a_phone_is_no_gateway_to_the_stream() {
        let tree = tree();
        tree.usb("usb0", "3-1.3", "Galaxy", "rndis_host", &[]);
        tree.index("usb0", PHONE);
        let mut interfaces = interfaces();
        interfaces.push(interface("usb0", PHONE, "198.18.1.5", "255.255.255.0"));
        let mut fake = Fake {
            plain: Some(route(PHONE, 0, 10)),
            through: vec![(PHONE, 0, 10), (MODEM, 0, 50)],
        };
        let with = |fake: &mut Fake, modems| way(plan(&tree, interfaces.clone(), fake, modems));
        assert_eq!(with(&mut fake, Modems::All), None);
        fake.through.push((ETH0, 0, 600));
        assert_eq!(with(&mut fake, Modems::All), tied("eth0"));
        // A route for just this stream is no better
        fake.through[0].1 = 32;
        assert_eq!(with(&mut fake, Modems::All), tied("eth0"));
        // not even if the box is on the network of the stream with another one.
        let mut near = interfaces.clone();
        near[1] = interface("eth0", ETH0, "203.0.113.6", "255.255.255.0");
        let near = plan(&tree, near, &mut fake, Modems::All);
        assert_eq!(way(near), tied("eth0"));
        // As an Ethernet adapter on that network it is fine,
        let near = interface("usb0", PHONE, "203.0.113.5", "255.255.255.0");
        let last = interfaces.len() - 1;
        interfaces[last] = near;
        let with = |fake: &mut Fake, modems| way(plan(&tree, interfaces.clone(), fake, modems));
        fake.through[0].1 = 24;
        assert_eq!(with(&mut fake, Modems::All), tied("usb0"));
        // unless it is lent.
        let phone = Modems::List(1, vec!["3-1.3@04e8:6863".into()]);
        assert_eq!(with(&mut fake, phone), tied("eth0"));
    }

    #[test]
    fn names_that_moved_are_not_mixed_up() {
        let tree = tree();
        let mut fake = Fake {
            plain: Some(route(ETH0, 0, 100)),
            through: vec![(ETH0, 0, 100), (MODEM, 0, 700), (9, 0, 50)],
        };
        // modem0 was another modem when its port was read.
        let mut moved = interfaces();
        moved[3].index = 9;
        let modem = plan(&tree, moved, &mut fake, Modems::All);
        assert_eq!(modem.slots[0].path, Err(LinkState::NoAddress));
        // What was read as eth0 has another name now.
        let mut moved = interfaces();
        moved[1].name = "modem1".into();
        assert_eq!(way(plan(&tree, moved, &mut fake, Modems::All)), None);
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
        tree.usb("usb0", "3-1.3", "Galaxy", "rndis_host", &[]);
        let names = vec!["3-1.4@04e8:6863".into(), "3-1.3@12d1:14dc".into()];
        let plan = plan(&tree, interfaces(), &mut fake, Modems::List(1, names));
        assert_eq!(plan.slots[1].path, Err(LinkState::Absent));
        assert!(plan.slots[1].note.as_ref().unwrap().contains("Galaxy"));
        assert_eq!(plan.slots[0].note, None);
        assert_eq!(plan.slots[0].name, "3-1.4@04e8:6863");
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
            ("itself".to_string(), vec![address("198.18.0.6:7777")]),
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
