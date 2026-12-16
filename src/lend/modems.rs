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
    /// Ethernet adapter. Lent only if it is named.
    MaybeModem,
    /// Ethernet, Wi-Fi, virtual. Never lent.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub interface: String,
    /// Name of the USB device, such as `3-1.1.3`
    pub port: Option<String>,
    pub label: String,
    pub kind: Kind,
}

impl Device {
    /// Stable name: survives a changed interface name if there is a USB port.
    pub fn name(&self) -> &str {
        self.port.as_deref().unwrap_or(&self.interface)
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
        devices.sort_by(|a, b| (a.name(), &a.interface).cmp(&(b.name(), &b.interface)));
        devices
    }

    pub fn device(&self, interface: &str) -> Device {
        let net = self.0.join("class/net").join(interface);
        let mut device = Device {
            interface: interface.to_string(),
            port: None,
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
        let other_name = sysfs.other_name(name);
        let mut found = false;
        for device in devices.iter().filter(|device| {
            device.interface == *name
                || device
                    .port
                    .as_ref()
                    .is_some_and(|port| port == name || other_name.as_ref() == Some(port))
        }) {
            if device.kind == Kind::Other {
                continue;
            }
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

/// The first name that belongs to something that must not be lent.
pub fn refused<'a>(sysfs: &Sysfs, devices: &[Device], names: &'a [String]) -> Option<&'a str> {
    names
        .iter()
        .find(|name| {
            let name = std::slice::from_ref(*name);
            let present = devices.iter().any(|device| {
                device.interface == name[0] || device.port.as_deref() == Some(name[0].as_str())
            });
            present && select(sysfs, devices, name).iter().all(Result::is_err)
        })
        .map(String::as_str)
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
            fs::write(
                self.0.join(format!("devices/{port}/product")),
                format!("{product}\n"),
            )
            .unwrap();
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
            if let Some(device) = device {
                symlink(device, net.join("device")).unwrap();
            }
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
            .map(|device| (device.name().to_string(), device.label, device.kind))
            .collect();
        let row = |name: &str, label: &str, kind| (name.to_string(), label.to_string(), kind);
        assert_eq!(
            kinds,
            [
                row("3-1.1.3", "FM350-GL", Kind::Modem),
                row("3-1.2", "modem", Kind::Modem),
                row("3-1.3", "Galaxy", Kind::MaybeModem),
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
            &["3-1.1.3".into(), "fm350".into()],
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].as_ref().unwrap().interface, "fm350");
    }

    #[test]
    fn named_devices() {
        let tree = Tree::new();
        tree.usb("phone", "3-1.3", "Galaxy", "rndis_host", &[]);
        tree.usb("wlan1", "3-1.4", "802.11ac", "rtw88_8822bu", &[]);
        tree.net("eth0", "", None);
        let sysfs = tree.sysfs();
        let devices = sysfs.devices();
        let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(
            refused(&sysfs, &devices, &names(&["3-1.3", "phone", "9-9"])),
            None
        );
        assert_eq!(
            refused(&sysfs, &devices, &names(&["phone", "eth0"])),
            Some("eth0")
        );
        assert_eq!(refused(&sysfs, &devices, &names(&["3-1.4"])), Some("3-1.4"));
        // Something else in a named port later on is the same as nothing.
        assert_eq!(
            select(&sysfs, &devices, &names(&["3-1.4"])),
            [Err("3-1.4".to_string())]
        );
    }
}
