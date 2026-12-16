use std::fs;
use std::path::{Path, PathBuf};

/// Drivers of USB network devices that can be a modem, a stick or a phone.
/// The first group is never used by plain Ethernet adapters.
const MODEM_DRIVERS: [&str; 3] = ["qmi_wwan", "cdc_mbim", "huawei_cdc_ncm"];
const SHARED_DRIVERS: [&str; 4] = ["cdc_ether", "cdc_ncm", "rndis_host", "ipheth"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A mobile modem, lent by `MODEMS=all`
    Modem,
    /// Could be a tethered phone or a stick behind its own router, but also an
    /// Ethernet adapter. Lent only if its name says which device is meant.
    MaybeModem,
    /// Ethernet, Wi-Fi, virtual. Never lent.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub interface: String,
    /// What the kernel knows the interface by. Not known if the name moved to
    /// another device while this one was looked at.
    pub index: Option<u32>,
    /// Name of the USB device, such as `3-1.1.3`
    pub port: Option<String>,
    /// Vendor and product of the USB device, such as `04e8:6863`
    pub model: Option<String>,
    pub label: String,
    pub kind: Kind,
}

impl Device {
    /// How to name it in the settings. A port is enough for a real modem.
    /// Anything else needs the model too, because the next device in that port
    /// could be an Ethernet adapter. Interface names move between USB devices,
    /// so they are only for modems that aren't on USB.
    pub fn name(&self) -> String {
        match (&self.port, &self.model) {
            (Some(port), Some(model)) if self.kind == Kind::MaybeModem => {
                format!("{port}@{model}")
            }
            (Some(port), _) => port.clone(),
            (None, _) => self.interface.clone(),
        }
    }

    fn is_named(&self, name: &str, other_port: Option<&str>) -> bool {
        let (place, model) = split(name);
        let place_fits = match &self.port {
            Some(port) => port == place || other_port == Some(port),
            None => self.interface == place,
        };
        let model_fits = match model {
            Some(model) => self
                .model
                .as_ref()
                .is_some_and(|own| own.eq_ignore_ascii_case(model)),
            None => self.kind == Kind::Modem,
        };
        place_fits && model_fits && self.kind != Kind::Other
    }
}

/// `3-1.3@04e8:6863` is a port and a model.
fn split(name: &str) -> (&str, Option<&str>) {
    match name.split_once('@') {
        Some((place, model)) => (place, Some(model)),
        None => (name, None),
    }
}

/// Why a name finds nothing although something is there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// It can never be right
    Name(String),
    /// The port holds something else now, which may change again
    Port(String),
}

impl Problem {
    pub fn text(&self) -> &str {
        match self {
            Self::Name(text) | Self::Port(text) => text,
        }
    }
}

#[derive(Clone)]
pub struct Sysfs(PathBuf);

impl Default for Sysfs {
    fn default() -> Self {
        Self("/sys".into())
    }
}

impl Sysfs {
    pub fn devices(&self) -> Vec<Device> {
        let mut devices: Vec<_> = list(&self.0.join("class/net"))
            .iter()
            .map(|interface| self.device(interface))
            .collect();
        devices.sort_by_key(|device| (device.name(), device.interface.clone()));
        devices
    }

    pub fn device(&self, interface: &str) -> Device {
        let index = self.index(interface);
        let mut device = self.describe(interface);
        device.index = index.filter(|_| self.index(interface) == index);
        device
    }

    fn index(&self, interface: &str) -> Option<u32> {
        read(&self.0.join("class/net").join(interface).join("ifindex"))
            .trim()
            .parse()
            .ok()
    }

    fn describe(&self, interface: &str) -> Device {
        let net = self.0.join("class/net").join(interface);
        let mut device = Device {
            interface: interface.to_string(),
            index: None,
            port: None,
            model: None,
            label: "modem".to_string(),
            kind: Kind::Other,
        };
        let wwan = read(&net.join("uevent"))
            .lines()
            .any(|line| line == "DEVTYPE=wwan");
        if wwan {
            device.kind = Kind::Modem;
        }
        // .../3-1.1.3/3-1.1.3:1.0, the part of the USB device the driver uses
        let Ok(function) = fs::canonicalize(net.join("device")) else {
            return device;
        };
        if link_name(&function.join("subsystem")).as_deref() != Some("usb") {
            return device;
        }
        let Some(usb) = function.parent() else {
            return device;
        };
        device.port = file_name(usb);
        let (vendor, product) = (read(&usb.join("idVendor")), read(&usb.join("idProduct")));
        let model = format!("{}:{}", vendor.trim(), product.trim());
        device.model = is_model(&model).then_some(model);
        if let Some(label) = clean_label(&read(&usb.join("product"))) {
            device.label = label;
        }
        let driver = link_name(&function.join("driver")).unwrap_or_default();
        if MODEM_DRIVERS.contains(&driver.as_str()) {
            device.kind = Kind::Modem;
        } else if !wwan && SHARED_DRIVERS.contains(&driver.as_str()) {
            device.kind = if has_control_port(usb) {
                Kind::Modem
            } else {
                Kind::MaybeModem
            };
        }
        device
    }

    pub fn is_wireless(&self, interface: &str) -> bool {
        let net = self.0.join("class/net").join(interface);
        net.join("wireless").exists() || net.join("phy80211").exists()
    }

    pub fn is_virtual(&self, interface: &str) -> bool {
        !self
            .0
            .join("class/net")
            .join(interface)
            .join("device")
            .exists()
    }

    /// One USB socket has two names, one for each speed class. A modem that
    /// comes back slower or faster than before changes from one to the other.
    pub fn other_name(&self, port: &str) -> Option<String> {
        let (hub, socket) = match port.rsplit_once('.') {
            Some((hub, socket)) => (hub.to_string(), socket),
            None => {
                let (bus, socket) = port.split_once('-')?;
                (format!("usb{bus}"), socket)
            }
        };
        let function = match hub.strip_prefix("usb") {
            Some(bus) => format!("{bus}-0:1.0"),
            None => format!("{hub}:1.0"),
        };
        let peer = fs::canonicalize(
            self.0
                .join("bus/usb/devices")
                .join(&hub)
                .join(function)
                .join(format!("{hub}-port{socket}"))
                .join("peer"),
        )
        .ok()?;
        let peer = file_name(&peer)?;
        let (hub, socket) = peer.rsplit_once("-port")?;
        Some(match hub.strip_prefix("usb") {
            Some(bus) => format!("{bus}-{socket}"),
            None => format!("{hub}.{socket}"),
        })
    }
}

/// Finds what `names` ask for. A name nothing matches comes back as it is.
pub fn select(sysfs: &Sysfs, devices: &[Device], names: &[String]) -> Vec<Result<Device, String>> {
    let mut selected: Vec<Result<Device, String>> = vec![];
    for name in names {
        let other_port = sysfs.other_name(split(name).0);
        let mut found = false;
        for device in devices
            .iter()
            .filter(|device| device.is_named(name, other_port.as_deref()))
        {
            found = true;
            if !selected.contains(&Ok(device.clone())) {
                selected.push(Ok(device.clone()));
            }
        }
        if !found {
            selected.push(Err(name.clone()));
        }
    }
    selected
}

/// The device a person means with a port or an interface name, if it can be
/// lent.
pub fn meant<'a>(sysfs: &Sysfs, devices: &'a [Device], name: &str) -> Option<&'a Device> {
    let other_port = sysfs.other_name(name);
    devices.iter().find(|device| {
        device.kind != Kind::Other
            && (device.interface == name
                || device.port.is_some()
                    && (device.port.as_deref() == Some(name) || device.port == other_port))
    })
}

pub fn problem(sysfs: &Sysfs, devices: &[Device], name: &str) -> Option<Problem> {
    let found = select(sysfs, devices, &[name.to_string()]);
    if found.iter().any(Result::is_ok) {
        return None;
    }
    let (place, _) = split(name);
    let other_port = sysfs.other_name(place);
    let in_port = devices.iter().find(|device| {
        device.port.is_some()
            && (device.port.as_deref() == Some(place) || device.port == other_port)
    });
    if let Some(device) = in_port {
        return Some(Problem::Port(if device.kind == Kind::Other {
            format!("{name:?} holds no modem now")
        } else {
            format!(
                "{name:?} holds {} now, its name is {:?}",
                device.label,
                device.name()
            )
        }));
    }
    let device = devices.iter().find(|device| device.interface == place)?;
    Some(Problem::Name(if device.kind == Kind::Other {
        format!("{name:?} is not a modem")
    } else {
        format!(
            "{name:?} can become another device's name, write {:?}",
            device.name()
        )
    }))
}

/// Vendor and product as four hexadecimal digits each
pub fn is_model(text: &str) -> bool {
    text.split_once(':').is_some_and(|(vendor, product)| {
        [vendor, product]
            .iter()
            .all(|id| id.len() == 4 && id.chars().all(|c| c.is_ascii_hexdigit()))
    })
}

/// A modem also has a serial or control port next to its network interface. An
/// Ethernet adapter with the same network driver has none.
fn has_control_port(usb: &Path) -> bool {
    list(usb)
        .iter()
        .filter(|name| name.contains(':'))
        .any(|name| {
            let function = usb.join(name);
            function.join("usbmisc").exists()
                || function.join("tty").exists()
                || function.join("wwan").exists()
                || list(&function)
                    .iter()
                    .any(|name| name.starts_with("ttyUSB"))
        })
}

fn clean_label(product: &str) -> Option<String> {
    let label: String = product
        .trim()
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(32)
        .collect();
    let label = label.trim();
    (!label.is_empty()).then(|| label.to_string())
}

fn list(directory: &Path) -> Vec<String> {
    fs::read_dir(directory)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn read(file: &Path) -> String {
    fs::read(file)
        .map(|contents| String::from_utf8_lossy(&contents).into_owned())
        .unwrap_or_default()
}

fn link_name(link: &Path) -> Option<String> {
    file_name(&fs::read_link(link).ok()?)
}

fn file_name(path: &Path) -> Option<String> {
    Some(path.file_name()?.to_str()?.to_string())
}

#[cfg(test)]
pub mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    /// A fake /sys with the parts this module reads.
    pub struct Tree(pub PathBuf);

    impl Drop for Tree {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    impl Tree {
        pub fn new() -> Self {
            let root = std::env::temp_dir().join(format!("lend-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(root.join("class/net")).unwrap();
            fs::create_dir_all(root.join("bus/usb/devices")).unwrap();
            Self(root)
        }

        pub fn sysfs(&self) -> Sysfs {
            Sysfs(self.0.clone())
        }

        pub fn usb(&self, interface: &str, port: &str, product: &str, driver: &str, more: &[&str]) {
            let function = self.0.join(format!("devices/{port}/{port}:1.0"));
            fs::create_dir_all(&function).unwrap();
            for path in more {
                fs::create_dir_all(self.0.join(format!("devices/{port}/{path}"))).unwrap();
            }
            for (file, contents) in [
                ("product", product),
                ("idVendor", "04e8"),
                ("idProduct", "6863"),
            ] {
                let file = self.0.join(format!("devices/{port}/{file}"));
                fs::write(file, format!("{contents}\n")).unwrap();
            }
            symlink("../../../bus/usb", function.join("subsystem")).unwrap();
            symlink(
                format!("../../../drivers/{driver}"),
                function.join("driver"),
            )
            .unwrap();
            self.net(interface, "", Some(&function));
        }

        pub fn net(&self, interface: &str, uevent: &str, device: Option<&Path>) {
            let net = self.0.join("class/net").join(interface);
            fs::create_dir_all(&net).unwrap();
            fs::write(net.join("uevent"), uevent).unwrap();
            let count = list(&self.0.join("class/net")).len() as u32;
            self.index(interface, 100 + count);
            if let Some(device) = device {
                symlink(device, net.join("device")).unwrap();
            }
        }

        pub fn index(&self, interface: &str, index: u32) {
            let file = self.0.join(format!("class/net/{interface}/ifindex"));
            fs::write(file, format!("{index}\n")).unwrap();
        }

        /// Another device in the same port
        pub fn swap(&self, port: &str, vendor: &str, product: &str) {
            let usb = self.0.join(format!("devices/{port}"));
            fs::write(usb.join("idVendor"), format!("{vendor}\n")).unwrap();
            fs::write(usb.join("idProduct"), format!("{product}\n")).unwrap();
        }

        fn socket(&self, hub: &str, function: &str, socket: u32) -> PathBuf {
            let path = self.0.join(format!(
                "bus/usb/devices/{hub}/{function}/{hub}-port{socket}"
            ));
            fs::create_dir_all(&path).unwrap();
            path
        }
    }

    #[test]
    fn only_modems_are_lent_by_default() {
        let tree = Tree::new();
        let pci = tree.0.join("devices/pci");
        fs::create_dir_all(&pci).unwrap();
        symlink("../../bus/pci", pci.join("subsystem")).unwrap();
        tree.usb(
            "fm350",
            "3-1.1.3",
            "FM350-GL",
            "rndis_host",
            &["3-1.1.3:1.2/ttyUSB0"],
        );
        tree.usb("mbim", "3-1.2", " ", "cdc_mbim", &[]);
        tree.usb(
            "acm",
            "3-1.5",
            "Stick",
            "cdc_ether",
            &["3-1.5:1.2/tty/ttyACM0"],
        );
        tree.usb("phone", "3-1.3", "Galaxy", "rndis_host", &[]);
        tree.usb("adapter", "4-1", "USB 10/100/1G LAN", "r8152", &[]);
        tree.usb("wlan1", "3-1.4", "802.11ac", "rtw88_8822bu", &[]);
        tree.net("eth0", "INTERFACE=eth0\n", Some(&pci));
        tree.net("wwan0", "DEVTYPE=wwan\nINTERFACE=wwan0\n", Some(&pci));
        tree.net("docker0", "DEVTYPE=bridge\n", None);
        let kinds: Vec<_> = tree
            .sysfs()
            .devices()
            .into_iter()
            .map(|device| (device.name(), device.label, device.kind))
            .collect();
        let row = |name: &str, label: &str, kind| (name.to_string(), label.to_string(), kind);
        assert_eq!(
            kinds,
            [
                row("3-1.1.3", "FM350-GL", Kind::Modem),
                row("3-1.2", "modem", Kind::Modem),
                row("3-1.3@04e8:6863", "Galaxy", Kind::MaybeModem),
                row("3-1.4", "802.11ac", Kind::Other),
                row("3-1.5", "Stick", Kind::Modem),
                row("4-1", "USB 10/100/1G LAN", Kind::Other),
                row("docker0", "modem", Kind::Other),
                row("eth0", "modem", Kind::Other),
                row("wwan0", "modem", Kind::Modem),
            ]
        );
    }

    #[test]
    fn a_port_name_matches_at_either_speed() {
        let tree = Tree::new();
        let fast = tree.socket("4-1.1", "4-1.1:1.0", 3);
        let slow = tree.socket("3-1.1", "3-1.1:1.0", 3);
        symlink(&fast, slow.join("peer")).unwrap();
        let fast = tree.socket("usb4", "4-0:1.0", 2);
        let slow = tree.socket("usb3", "3-0:1.0", 1);
        symlink(&fast, slow.join("peer")).unwrap();
        let sysfs = tree.sysfs();
        assert_eq!(sysfs.other_name("3-1.1.3").as_deref(), Some("4-1.1.3"));
        assert_eq!(sysfs.other_name("3-1").as_deref(), Some("4-2"));
        assert_eq!(sysfs.other_name("3-1.1.4"), None);
        assert_eq!(sysfs.other_name("wwan0"), None);
        tree.usb("fm350", "4-1.1.3", "FM350-GL", "cdc_mbim", &[]);
        let found = select(
            &sysfs,
            &sysfs.devices(),
            &["3-1.1.3".into(), "3-1.1.3@04e8:6863".into()],
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].as_ref().unwrap().interface, "fm350");
        let meant = meant(&sysfs, &sysfs.devices(), "3-1.1.3").unwrap().name();
        assert_eq!(meant, "4-1.1.3");
    }

    fn found(tree: &Tree, name: &str) -> Option<String> {
        let sysfs = tree.sysfs();
        let devices = sysfs.devices();
        let mut found = select(&sysfs, &devices, &[name.to_string()]);
        assert_eq!(found.len(), 1);
        found.remove(0).ok().map(|device| device.interface)
    }

    fn problem_with(tree: &Tree, name: &str) -> Option<Problem> {
        let sysfs = tree.sysfs();
        problem(&sysfs, &sysfs.devices(), name)
    }

    #[test]
    fn the_next_device_in_a_port_is_not_lent() {
        let tree = Tree::new();
        tree.usb("usb0", "3-1.3", "Galaxy", "rndis_host", &[]);
        assert_eq!(found(&tree, "3-1.3@04e8:6863").as_deref(), Some("usb0"));
        assert_eq!(found(&tree, "3-1.3@04E8:6863").as_deref(), Some("usb0"));
        // The port alone doesn't tell the phone from an Ethernet adapter.
        assert_eq!(found(&tree, "3-1.3"), None);
        tree.swap("3-1.3", "0bda", "8156");
        assert_eq!(found(&tree, "3-1.3@04e8:6863"), None);
        // With a real modem it does, also when that one is replaced.
        tree.usb("wwan0", "3-1.2", "FM350-GL", "cdc_mbim", &[]);
        assert_eq!(found(&tree, "3-1.2").as_deref(), Some("wwan0"));
        tree.swap("3-1.2", "2c7c", "0801");
        assert_eq!(found(&tree, "3-1.2").as_deref(), Some("wwan0"));
    }

    #[test]
    fn interface_names_are_not_for_usb() {
        let tree = Tree::new();
        let pci = tree.0.join("devices/pci");
        fs::create_dir_all(&pci).unwrap();
        symlink("../../bus/pci", pci.join("subsystem")).unwrap();
        tree.usb("wwan0", "3-1.2", "FM350-GL", "cdc_mbim", &[]);
        tree.net("wwan1", "DEVTYPE=wwan\n", Some(&pci));
        assert_eq!(found(&tree, "wwan0"), None);
        assert_eq!(found(&tree, "wwan1").as_deref(), Some("wwan1"));
        let text = "\"wwan0\" can become another device's name, write \"3-1.2\"";
        assert_eq!(
            problem_with(&tree, "wwan0"),
            Some(Problem::Name(text.into()))
        );
        // Typed by a person, both mean the device that is there now.
        let sysfs = tree.sysfs();
        let devices = sysfs.devices();
        let name = |typed| meant(&sysfs, &devices, typed).map(Device::name);
        assert_eq!(name("wwan0").as_deref(), Some("3-1.2"));
        assert_eq!(name("wwan1").as_deref(), Some("wwan1"));
        assert_eq!(name("wwan2"), None);
    }

    #[test]
    fn a_name_that_finds_nothing_is_explained() {
        let tree = Tree::new();
        tree.usb("usb0", "3-1.3", "Galaxy", "rndis_host", &[]);
        tree.usb("wlan1", "3-1.4", "802.11ac", "rtw88_8822bu", &[]);
        tree.net("eth0", "", None);
        assert_eq!(problem_with(&tree, "3-1.3@04e8:6863"), None);
        assert_eq!(problem_with(&tree, "9-9"), None);
        let name = |text: &str| Some(Problem::Name(text.into()));
        let port = |text: &str| Some(Problem::Port(text.into()));
        assert_eq!(problem_with(&tree, "eth0"), name("\"eth0\" is not a modem"));
        assert_eq!(
            problem_with(&tree, "wlan1"),
            name("\"wlan1\" is not a modem")
        );
        assert_eq!(
            problem_with(&tree, "3-1.4"),
            port("\"3-1.4\" holds no modem now")
        );
        for typed in ["3-1.3", "3-1.3@12d1:14dc"] {
            assert_eq!(
                problem_with(&tree, typed),
                port(&format!(
                    "{typed:?} holds Galaxy now, its name is \"3-1.3@04e8:6863\""
                ))
            );
        }
        let sysfs = tree.sysfs();
        assert_eq!(meant(&sysfs, &sysfs.devices(), "wlan1"), None);
        assert_eq!(meant(&sysfs, &sysfs.devices(), "3-1.4"), None);
    }

    #[test]
    fn an_interface_without_an_index_is_unknown() {
        let tree = Tree::new();
        tree.usb("wwan0", "3-1.2", "FM350-GL", "cdc_mbim", &[]);
        tree.index("wwan0", 9);
        assert_eq!(tree.sysfs().device("wwan0").index, Some(9));
        fs::remove_file(tree.0.join("class/net/wwan0/ifindex")).unwrap();
        assert_eq!(tree.sysfs().device("wwan0").index, None);
    }
}
