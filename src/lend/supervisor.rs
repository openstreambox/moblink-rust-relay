use std::collections::BTreeMap;
use std::net::SocketAddrV4;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use log::{info, warn};
use mdns_sd::{IfKind, IfPredicate, ServiceDaemon, ServiceEvent};
use network_interface::{Addr, NetworkInterface, NetworkInterfaceConfig};
use sha2::{Digest, Sha256};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use uuid::Uuid;

use super::meter::{Clock, Login, Meter};
use super::modems::{Kind, Sysfs};
use super::plan::{End, Interface, Network, Slot, StreamPath, StreamWay, discovered};
use super::route::Routes;
use super::settings::{Settings, Streams};
use super::status::{LinkState, Modem, Report, State, Stream, StreamProblem, unix_time};
use crate::relay::{Relay, StreamerDevice};
use crate::utils::MDNS_SERVICE_TYPE;

/// There while the box sends its own stream, see moblink-lend-pause.service.
const PAUSE_MARKER: &str = "/run/moblink-lend-pause/own-stream";
/// The sender of the box's own stream, for systems without the marker.
const OWN_STREAM: &str = "srtla_send";
const DEBOUNCE: Duration = Duration::from_secs(15);
const MAX_METERS: usize = 64;

type Key = (String, SocketAddrV4);

/// Everything a relay depends on. A change of any of it needs a new one.
#[derive(Clone, PartialEq, Eq)]
struct RelayPath {
    modem: End,
    way: StreamWay,
}

struct Running {
    path: RelayPath,
    relay: Arc<Relay>,
    refused: Arc<Mutex<Option<Instant>>>,
    start: JoinHandle<()>,
}

pub struct Supervisor {
    settings: Settings,
    sysfs: Sysfs,
    routes: Routes,
    discovery: Option<Discovery>,
    running: BTreeMap<Key, Running>,
    meters: BTreeMap<Key, Meter>,
    clock: Clock,
    stopping: JoinSet<()>,
    journal: Journal,
    machine: Vec<u8>,
}

impl Supervisor {
    pub fn new(settings: Settings) -> std::io::Result<Self> {
        let sysfs = Sysfs::default();
        Ok(Self {
            discovery: (settings.streams == Streams::Auto).then(|| Discovery::start(sysfs.clone())),
            settings,
            sysfs,
            routes: Routes::new()?,
            running: BTreeMap::new(),
            meters: BTreeMap::new(),
            clock: Clock::new(Instant::now(), unix_time()),
            stopping: JoinSet::new(),
            journal: Journal::default(),
            machine: std::fs::read("/etc/machine-id").unwrap_or_default(),
        })
    }

    /// Brings the relays in line with the modems and routes of this moment.
    pub fn tick(&mut self) -> Report {
        while self.stopping.try_join_next().is_some() {}
        if own_stream_runs() {
            self.stop_all();
            self.journal.paused(true);
            return Report::new(
                State::Paused,
                Some("the box sends its own stream, lending goes on after that".into()),
            );
        }
        self.journal.paused(false);

        let devices = self.sysfs.devices();
        let interfaces = interfaces();
        let found = match &self.discovery {
            Some(discovery) => {
                let mut kept: Vec<_> = self
                    .running
                    .iter()
                    .filter(|(_, running)| running.relay.connection_status().connected)
                    .map(|((_, stream), _)| *stream)
                    .collect();
                kept.sort();
                kept.dedup();
                discovered(&discovery.announced(), &kept, &interfaces, &devices)
            }
            None => vec![],
        };
        let plan = Network {
            sysfs: &self.sysfs,
            devices,
            interfaces,
            routing: &mut self.routes,
        }
        .plan(&self.settings.modems, &self.settings.streams, &found);

        let mut wanted = BTreeMap::new();
        for slot in &plan.slots {
            for stream in &plan.streams {
                if let (Ok(modem), Some(way)) = (&slot.path, &stream.way) {
                    wanted.insert(
                        (slot.id.clone(), stream.stream),
                        (
                            RelayPath {
                                modem: modem.clone(),
                                way: way.clone(),
                            },
                            slot,
                        ),
                    );
                }
            }
        }
        let outdated: Vec<Key> = self
            .running
            .iter()
            .filter(|(key, running)| {
                wanted
                    .get(key)
                    .is_none_or(|(path, _)| *path != running.path)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in outdated {
            self.stop(&key);
        }
        for (key, (path, slot)) in wanted {
            if !self.running.contains_key(&key) {
                let running = self.start(key.1, path, slot);
                self.running.insert(key, running);
            }
        }
        self.report(&plan.slots, &plan.streams)
    }

    fn start(&self, stream: SocketAddrV4, path: RelayPath, slot: &Slot) -> Running {
        let relay = Arc::new(Relay::new());
        let refused = Arc::new(Mutex::new(None));
        let start = tokio::spawn({
            let relay = relay.clone();
            let refused = refused.clone();
            let password = self.settings.password.clone();
            let id = relay_id(&self.machine, &slot.id);
            let name = relay_name(&slot.label);
            let path = path.clone();
            async move {
                relay.set_bind_address(path.modem.address.to_string()).await;
                relay
                    .set_bind_devices(
                        Some(path.modem.index),
                        Some(if path.way.shared {
                            StreamerDevice::SendOnly(path.way.end.index)
                        } else {
                            StreamerDevice::Only(path.way.end.index)
                        }),
                    )
                    .await;
                relay
                    .setup(
                        format!("ws://{stream}"),
                        password,
                        id,
                        name,
                        move |status| {
                            // The stream hangs up right after a refusal, so
                            // this is the only moment to see it.
                            if status == "Wrong password" {
                                *refused.lock().unwrap() = Some(Instant::now());
                            }
                        },
                        None,
                    )
                    .await;
                relay.start().await;
            }
        });
        Running {
            path,
            relay,
            refused,
            start,
        }
    }

    fn stop(&mut self, key: &Key) {
        let Some(running) = self.running.remove(key) else {
            return;
        };
        if let Some(meter) = self.meters.get_mut(key) {
            meter.relay_replaced();
        }
        // It may sit in a connection attempt for 10 s.
        running.start.abort();
        self.stopping
            .spawn(async move { running.relay.stop().await });
    }

    fn stop_all(&mut self) {
        let keys: Vec<_> = self.running.keys().cloned().collect();
        for key in keys {
            self.stop(&key);
        }
    }

    /// Says goodbye to the streams, so they don't wait for a dead relay.
    pub async fn shut_down(mut self) {
        self.stop_all();
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.stopping.join_next().await.is_some() {}
        })
        .await
        .ok();
    }

    fn report(&mut self, slots: &[Slot], streams: &[StreamPath]) -> Report {
        let now = Instant::now();
        self.clock.follow(now, unix_time());
        let mut modems = vec![];
        for slot in slots {
            let mut links = vec![];
            for stream in streams {
                let key = (slot.id.clone(), stream.stream);
                let meter = self.meters.entry(key.clone()).or_default();
                let mut login = Login::default();
                let mut traffic = Default::default();
                if let Some(running) = self.running.get(&key) {
                    login.connected = running.relay.connection_status().connected;
                    login.refused = *running.refused.lock().unwrap();
                    traffic = running.relay.traffic();
                }
                meter.update(now, traffic, login);
                if slot.path.is_ok() && stream.way.is_some() {
                    self.journal.link(now, &key, &slot.label, meter.state());
                }
                links.push(meter.link(stream.stream, &self.clock));
            }
            let problem = slot.path.as_ref().err().copied();
            self.journal.modem(now, slot, problem);
            let mut modem = Modem::new(
                slot.name.clone(),
                slot.port.clone(),
                slot.interface.clone(),
                slot.label.clone(),
                problem,
                links,
            );
            modem.note = slot.note.clone();
            modems.push(modem);
        }
        for stream in streams {
            self.journal
                .stream(now, stream.stream, stream.way.is_some());
        }
        if self.meters.len() > MAX_METERS {
            self.meters
                .retain(|(_, address), _| streams.iter().any(|s| s.stream == *address));
        }
        let logged_in = modems
            .iter()
            .any(|modem| modem.state >= LinkState::Connected);
        let state = if logged_in {
            State::Lending
        } else {
            State::Waiting
        };
        let message = if logged_in {
            None
        } else if slots.is_empty() || modems.iter().all(|m| m.state == LinkState::Absent) {
            Some("no modem to lend is plugged in")
        } else if streams.is_empty() {
            Some("no stream found on the network of the box")
        } else if slots.iter().all(|slot| slot.path.is_err()) {
            Some("no modem is online")
        } else if modems.iter().any(|m| m.state == LinkState::WrongPassword) {
            Some("the stream refuses the password")
        } else {
            Some("no connection to a stream yet")
        };
        let mut report = Report::new(state, message.map(str::to_string));
        report.streams = streams
            .iter()
            .map(|stream| Stream {
                address: stream.stream,
                found: stream.found,
                via: stream.way.as_ref().map(|way| way.end.interface.clone()),
                problem: stream.way.is_none().then_some(StreamProblem::NoLocalRoute),
            })
            .collect();
        report.modems = modems;
        report
    }
}

pub fn interfaces() -> Vec<Interface> {
    NetworkInterface::show()
        .unwrap_or_default()
        .into_iter()
        .map(|interface| Interface {
            index: interface.index,
            addresses: interface
                .addr
                .iter()
                .filter_map(|address| match address {
                    Addr::V4(address) => {
                        Some((address.ip, address.netmask.unwrap_or([255; 4].into())))
                    }
                    Addr::V6(_) => None,
                })
                .collect(),
            name: interface.name,
        })
        .collect()
}

/// Every modem is needed for the own stream.
fn own_stream_runs() -> bool {
    Path::new(PAUSE_MARKER).exists()
        || std::fs::read_dir("/proc").is_ok_and(|processes| {
            processes.flatten().any(|process| {
                process
                    .file_name()
                    .as_encoded_bytes()
                    .iter()
                    .all(u8::is_ascii_digit)
                    && std::fs::read_to_string(process.path().join("comm"))
                        .is_ok_and(|name| name.trim_end() == OWN_STREAM)
            })
        })
}

/// The same for a modem after every restart, so the stream sees the old relay
/// come back instead of a new one.
fn relay_id(machine: &[u8], modem: &str) -> Uuid {
    let digest = Sha256::new()
        .chain_update(machine)
        .chain_update([0])
        .chain_update(modem)
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

/// Streams put the name into a network device name, so it has to be short and
/// plain. The word with a digit is usually the model.
fn relay_name(label: &str) -> String {
    let clean = |word: &str| -> String {
        word.chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .take(10)
            .collect::<String>()
            .trim_matches('-')
            .to_string()
    };
    let words: Vec<_> = label
        .split_whitespace()
        .map(clean)
        .filter(|word| !word.is_empty())
        .collect();
    words
        .iter()
        .find(|word| word.contains(|c: char| c.is_ascii_digit()))
        .or(words.first())
        .cloned()
        .unwrap_or_else(|| "modem".to_string())
}

/// Streams that announce themselves, never asked for through a modem.
struct Discovery {
    announced: Arc<Mutex<BTreeMap<String, Vec<SocketAddrV4>>>>,
    task: JoinHandle<()>,
}

impl Discovery {
    fn start(sysfs: Sysfs) -> Self {
        let announced = Arc::new(Mutex::new(BTreeMap::new()));
        let task = tokio::spawn({
            let announced = announced.clone();
            async move {
                loop {
                    if let Err(error) = browse(&sysfs, &announced).await {
                        warn!("looking for streams failed: {error}");
                    }
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
            }
        });
        Self { announced, task }
    }

    fn announced(&self) -> BTreeMap<String, Vec<SocketAddrV4>> {
        self.announced.lock().unwrap().clone()
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn browse(
    sysfs: &Sysfs,
    announced: &Mutex<BTreeMap<String, Vec<SocketAddrV4>>>,
) -> Result<(), mdns_sd::Error> {
    let daemon = ServiceDaemon::new()?;
    let sysfs = sysfs.clone();
    daemon.disable_interface(IfKind::Predicate(IfPredicate::new(move |interface| {
        sysfs.device(&interface.name).kind == Kind::Modem
    })))?;
    let receiver = daemon.browse(MDNS_SERVICE_TYPE)?;
    while let Ok(event) = receiver.recv_async().await {
        let mut announced = announced.lock().unwrap();
        match event {
            ServiceEvent::ServiceResolved(service) => {
                let mut addresses: Vec<_> = service
                    .get_addresses_v4()
                    .into_iter()
                    .map(|address| SocketAddrV4::new(address, service.get_port()))
                    .collect();
                addresses.sort();
                if announced.len() < MAX_METERS {
                    announced.insert(service.get_fullname().to_ascii_lowercase(), addresses);
                }
            }
            ServiceEvent::ServiceRemoved(_, name) => {
                announced.remove(&name.to_ascii_lowercase());
            }
            _ => {}
        }
    }
    announced.lock().unwrap().clear();
    Ok(())
}

/// One line when something really changed, not for every wobble.
#[derive(Default)]
struct Journal {
    entries: BTreeMap<String, Entry>,
    paused: bool,
}

struct Entry {
    logged: Option<String>,
    current: String,
    since: Instant,
}

impl Journal {
    fn link(&mut self, now: Instant, (modem, stream): &Key, label: &str, state: LinkState) {
        // Both mean that the way works.
        let text = match state {
            LinkState::Connected => "connected",
            state => state.text(),
        };
        self.note(now, format!("{label} ({modem}) to {stream}"), text);
    }

    fn modem(&mut self, now: Instant, slot: &Slot, problem: Option<LinkState>) {
        let name = format!("modem {}", slot.id);
        match (problem, &slot.note) {
            (None, _) => self.note(now, name, &format!("online ({})", slot.label)),
            (Some(_), Some(note)) => self.note(now, name, note),
            (Some(problem), None) => self.note(now, name, problem.text()),
        }
    }

    fn stream(&mut self, now: Instant, stream: SocketAddrV4, way: bool) {
        let text = if way {
            "in reach"
        } else {
            "no way there except through a modem"
        };
        self.note(now, format!("stream {stream}"), text);
    }

    fn paused(&mut self, paused: bool) {
        if paused != self.paused {
            self.paused = paused;
            info!(
                "{}",
                if paused {
                    "the box sends its own stream, lending is paused"
                } else {
                    "the own stream has ended, lending goes on"
                }
            );
        }
    }

    fn note(&mut self, now: Instant, subject: String, text: &str) {
        if let Some(line) = self.change(now, subject, text) {
            info!("{line}");
        }
    }

    fn change(&mut self, now: Instant, subject: String, text: &str) -> Option<String> {
        if self.entries.len() > 4 * MAX_METERS {
            self.entries.clear();
        }
        let entry = self.entries.entry(subject.clone()).or_insert(Entry {
            logged: None,
            current: text.to_string(),
            since: now,
        });
        if entry.current != text {
            entry.current = text.to_string();
            entry.since = now;
        }
        if entry.logged.as_deref() == Some(text) || now.duration_since(entry.since) < DEBOUNCE {
            return None;
        }
        entry.logged = Some(text.to_string());
        Some(format!("{subject}: {text}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_fit_into_a_device_name() {
        for (label, name) in [
            ("FM350-GL", "FM350-GL"),
            ("Quectel RM520N-GL", "RM520N-GL"),
            ("LTE Module", "LTE"),
            ("SIMCOM_SIM8262E-M2 5G", "SIMCOMSIM8"),
            ("modem", "modem"),
            ("  (!) ", "modem"),
            ("Verylongname123456-", "Verylongna"),
        ] {
            assert_eq!(relay_name(label), name);
        }
    }

    #[test]
    fn ids_are_stable_and_different() {
        let id = relay_id(b"machine", "3-1.1.3");
        assert_eq!(id, relay_id(b"machine", "3-1.1.3"));
        assert_ne!(id, relay_id(b"machine", "3-1.1.4"));
        assert_ne!(id, relay_id(b"other", "3-1.1.3"));
    }

    #[test]
    fn the_journal_gets_lasting_changes_only() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut journal = Journal::default();
        let mut change = |second, text| journal.change(at(second), "modem".into(), text);
        assert_eq!(change(0, "standby"), None);
        assert_eq!(change(15, "standby").as_deref(), Some("modem: standby"));
        assert_eq!(change(16, "carrying"), None);
        assert_eq!(change(20, "standby"), None);
        assert_eq!(change(60, "standby"), None);
        assert_eq!(change(61, "carrying"), None);
        assert_eq!(change(76, "carrying").as_deref(), Some("modem: carrying"));
        assert_eq!(change(77, "carrying"), None);
    }
}
