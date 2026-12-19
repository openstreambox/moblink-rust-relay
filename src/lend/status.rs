use std::fmt::Write as _;
use std::io::{self, Write};
use std::net::SocketAddrV4;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const DEFAULT_PATH: &str = "/run/moblink-lend/status.json";
const VERSION: u32 = 1;
/// Written every 2 s. Older than this means nobody writes it any more.
const STALE: u64 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    Off,
    Error,
    Paused,
    Waiting,
    Lending,
}

/// From worst to best: a modem shows the best state of its links.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LinkState {
    Absent,
    NoAddress,
    NoRoute,
    Connecting,
    WrongPassword,
    Connected,
    NoReply,
    Standby,
    Carrying,
}

impl LinkState {
    pub fn text(self) -> &'static str {
        match self {
            Self::Absent => "not plugged in",
            Self::NoAddress => "has no address yet",
            Self::NoRoute => "has no route to the internet",
            Self::Connecting => "not connected to the stream",
            Self::WrongPassword => "the stream refuses the password",
            Self::Connected => "connected, no data yet",
            Self::NoReply => "data goes out, NOTHING COMES BACK",
            Self::Standby => "works, on standby",
            Self::Carrying => "carrying the stream",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Found {
    Set,
    Auto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StreamProblem {
    NoLocalRoute,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stream {
    pub address: SocketAddrV4,
    pub found: Found,
    pub via: Option<String>,
    pub problem: Option<StreamProblem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    pub stream: SocketAddrV4,
    pub state: LinkState,
    pub connected_since: Option<u64>,
    pub carrying_since: Option<u64>,
    pub last_sent: Option<u64>,
    pub last_reply: Option<u64>,
    pub up_kbps: u64,
    pub down_kbps: u64,
    pub up_bytes: u64,
    pub down_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Modem {
    /// As in the settings
    pub name: String,
    pub port: Option<String>,
    pub interface: Option<String>,
    pub label: String,
    /// Why a named modem isn't found although something is there
    pub note: Option<String>,
    pub state: LinkState,
    pub carrying_since: Option<u64>,
    pub last_reply: Option<u64>,
    pub up_kbps: u64,
    pub down_kbps: u64,
    pub up_bytes: u64,
    pub down_bytes: u64,
    pub links: Vec<Link>,
}

impl Modem {
    /// A modem that can't be used has a `problem`. Its links are left out, the
    /// counts up to then are kept.
    pub fn new(
        name: String,
        port: Option<String>,
        interface: Option<String>,
        label: String,
        problem: Option<LinkState>,
        links: Vec<Link>,
    ) -> Self {
        let mut modem = Self {
            name,
            port,
            interface,
            label,
            note: None,
            state: links
                .iter()
                .map(|link| link.state)
                .max()
                .unwrap_or(LinkState::Connecting),
            carrying_since: links.iter().filter_map(|link| link.carrying_since).min(),
            last_reply: links.iter().filter_map(|link| link.last_reply).max(),
            up_kbps: links.iter().map(|link| link.up_kbps).sum(),
            down_kbps: links.iter().map(|link| link.down_kbps).sum(),
            up_bytes: links.iter().map(|link| link.up_bytes).sum(),
            down_bytes: links.iter().map(|link| link.down_bytes).sum(),
            links,
        };
        if let Some(problem) = problem {
            modem.state = problem;
            modem.carrying_since = None;
            modem.up_kbps = 0;
            modem.down_kbps = 0;
            modem.links.clear();
        }
        modem
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub version: u32,
    pub updated: u64,
    pub state: State,
    pub message: Option<String>,
    pub streams: Vec<Stream>,
    pub modems: Vec<Modem>,
}

impl Report {
    pub fn new(state: State, message: Option<String>) -> Self {
        Self {
            version: VERSION,
            updated: unix_now(),
            state,
            message,
            streams: vec![],
            modems: vec![],
        }
    }

    pub fn carries(&self) -> bool {
        self.modems
            .iter()
            .any(|modem| modem.state == LinkState::Carrying)
    }

    /// Replaces the file in one step. Everyone may read it.
    pub fn write(&self, path: &Path) -> io::Result<()> {
        let mut contents = serde_json::to_vec_pretty(self)?;
        contents.push(b'\n');
        replace_file(path, &contents, 0o644, false)
    }

    /// What the service said last, or that it isn't there to say anything.
    pub fn read(path: &Path) -> io::Result<Self> {
        let contents = match std::fs::read(path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self::new(
                    State::Off,
                    Some("not set up, run: moblink-lend setup".into()),
                ));
            }
            Err(error) => return Err(error),
        };
        let mut report: Self = serde_json::from_slice(&contents)?;
        report.check_age(unix_now());
        Ok(report)
    }

    /// A clock that was set back makes it look as if it came from the future.
    fn check_age(&mut self, now: u64) {
        let running = matches!(self.state, State::Paused | State::Waiting | State::Lending);
        if running && now.abs_diff(self.updated) > STALE {
            *self = Self {
                updated: self.updated,
                ..Self::new(State::Error, Some("the service isn't running".into()))
            };
        }
    }

    pub fn text(&self, now: u64) -> String {
        let mut text = String::new();
        let state = match self.state {
            State::Off => "off",
            State::Error => "ERROR",
            State::Paused => "paused",
            State::Waiting => "on, waiting",
            State::Lending => "lending",
        };
        match &self.message {
            Some(message) => writeln!(text, "{state}: {message}"),
            None => writeln!(text, "{state}"),
        }
        .ok();
        for stream in &self.streams {
            let way = match &stream.via {
                Some(via) => format!("over {via}"),
                None => "no way there except through a modem".into(),
            };
            writeln!(text, "stream {} {way}", stream.address).ok();
        }
        for modem in &self.modems {
            let place = [&modem.port, &modem.interface]
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(text, "\n{} ({place}): {}", modem.label, modem.state.text()).ok();
            if let Some(note) = &modem.note {
                writeln!(text, "  {note}").ok();
            }
            for link in &modem.links {
                writeln!(
                    text,
                    "  {}  {}{}\n    now {} up, {} down · since start {} up, {} down · last reply \
                     {}",
                    link.stream,
                    link.state.text(),
                    link.carrying_since
                        .map(|since| format!(" for {}", duration(now.saturating_sub(since))))
                        .unwrap_or_default(),
                    rate(link.up_kbps),
                    rate(link.down_kbps),
                    size(link.up_bytes),
                    size(link.down_bytes),
                    match link.last_reply {
                        Some(at) => format!("{} ago", duration(now.saturating_sub(at))),
                        None => "never".into(),
                    }
                )
                .ok();
            }
        }
        text
    }
}

pub fn unix_now() -> u64 {
    unix_time().as_secs()
}

pub fn unix_time() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

/// New file next to the old one, then a rename: nobody sees half a file, and
/// the mode is right from the first byte. Every writer has its own new file, so
/// two at once can't mix: the last one wins.
pub fn replace_file(path: &Path, contents: &[u8], mode: u32, sync: bool) -> io::Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.new", uuid::Uuid::new_v4().simple()));
    let temporary = PathBuf::from(temporary);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let written = file.write_all(contents).and_then(|()| {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        if sync {
            file.sync_all()?;
        }
        std::fs::rename(&temporary, path)
    });
    if written.is_err() {
        std::fs::remove_file(&temporary).ok();
    } else if sync && let Some(directory) = path.parent() {
        std::fs::File::open(directory)?.sync_all()?;
    }
    written
}

fn rate(kbps: u64) -> String {
    if kbps < 1000 {
        format!("{kbps} kbit/s")
    } else {
        format!("{:.1} Mbit/s", kbps as f64 / 1000.0)
    }
}

fn size(bytes: u64) -> String {
    if bytes < 1_000_000 {
        format!("{} kB", bytes / 1000)
    } else if bytes < 1_000_000_000 {
        format!("{:.1} MB", bytes as f64 / 1e6)
    } else {
        format!("{:.2} GB", bytes as f64 / 1e9)
    }
}

fn duration(seconds: u64) -> String {
    match seconds {
        0..120 => format!("{seconds} s"),
        120..7200 => format!("{} min", seconds / 60),
        _ => format!("{} h", seconds / 3600),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn link(state: LinkState) -> Link {
        Link {
            stream: "192.0.2.10:7777".parse().unwrap(),
            state,
            connected_since: Some(90),
            carrying_since: (state == LinkState::Carrying).then_some(100),
            last_sent: Some(199),
            last_reply: Some(199),
            up_kbps: 3100,
            down_kbps: 60,
            up_bytes: 48_200_000,
            down_bytes: 910_000,
        }
    }

    fn report() -> Report {
        let mut report = Report::new(State::Lending, None);
        report.updated = 200;
        report.streams.push(Stream {
            address: "192.0.2.10:7777".parse().unwrap(),
            found: Found::Set,
            via: Some("eth0".into()),
            problem: None,
        });
        report.modems.push(Modem::new(
            "3-1.1.3".into(),
            Some("3-1.1.3".into()),
            Some("wwan0".into()),
            "FM350-GL".into(),
            None,
            vec![link(LinkState::Standby), link(LinkState::Carrying)],
        ));
        report
    }

    #[test]
    fn json_has_the_documented_names() {
        let json = serde_json::to_value(report()).unwrap();
        assert_eq!(json["state"], "lending");
        assert_eq!(json["message"], serde_json::Value::Null);
        assert_eq!(json["streams"][0]["address"], "192.0.2.10:7777");
        assert_eq!(json["streams"][0]["found"], "set");
        assert_eq!(json["streams"][0]["problem"], serde_json::Value::Null);
        let modem = &json["modems"][0];
        assert_eq!(modem["state"], "carrying");
        assert_eq!(modem["carrying_since"], 100);
        assert_eq!(modem["up_kbps"], 6200);
        assert_eq!(modem["links"][0]["stream"], "192.0.2.10:7777");
        assert_eq!(modem["name"], "3-1.1.3");
        assert_eq!(modem["note"], serde_json::Value::Null);
        let gone = Modem::new(
            "3-1@04e8:6863".into(),
            Some("3-1".into()),
            None,
            "modem".into(),
            Some(LinkState::Absent),
            vec![link(LinkState::Carrying)],
        );
        let json = serde_json::to_value(gone).unwrap();
        assert_eq!(json["state"], "absent");
        assert_eq!(json["interface"], serde_json::Value::Null);
        assert_eq!(json["carrying_since"], serde_json::Value::Null);
        assert_eq!(json["up_kbps"], 0);
        assert_eq!(json["up_bytes"], 48_200_000);
        assert_eq!(json["links"].as_array().unwrap().len(), 0);
        for (state, name) in [
            (LinkState::WrongPassword, "wrong-password"),
            (LinkState::NoReply, "no-reply"),
            (LinkState::NoAddress, "no-address"),
            (LinkState::NoRoute, "no-route"),
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), name);
        }
        assert_eq!(
            serde_json::to_value(StreamProblem::NoLocalRoute).unwrap(),
            "no-local-route"
        );
    }

    #[test]
    fn a_report_nobody_updates_is_an_error() {
        let mut fresh = report();
        fresh.check_age(210);
        assert_eq!(fresh, report());
        let mut old = report();
        old.check_age(211);
        assert_eq!(old.state, State::Error);
        assert!(old.modems.is_empty());
        // The clock was set back by an hour after the last report.
        let mut early = report();
        early.updated = 3800;
        early.check_age(200);
        assert_eq!(early.state, State::Error);
        let mut off = Report::new(State::Off, None);
        off.check_age(off.updated + 10_000);
        assert_eq!(off.state, State::Off);
    }

    #[test]
    fn text_says_whether_data_flowed() {
        let text = report().text(200);
        assert!(text.contains("carrying the stream for 100 s"), "{text}");
        assert!(text.contains("last reply 1 s ago"), "{text}");
        assert!(text.contains("3.1 Mbit/s up"), "{text}");
        let mut silent = report();
        silent.modems[0].links[0].last_reply = None;
        assert!(silent.text(200).contains("last reply never"));
        silent.modems[0].note = Some("holds something else".into());
        assert!(silent.text(200).contains("\n  holds something else\n"));
    }

    #[test]
    fn files_are_replaced_with_the_right_mode() {
        let directory = std::env::temp_dir().join(format!("lend-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("status.json");
        assert_eq!(Report::read(&path).unwrap().state, State::Off);
        let written = Report::new(State::Waiting, Some("x".into()));
        written.write(&path).unwrap();
        assert_eq!(Report::read(&path).unwrap(), written);
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o644);
        replace_file(&path, b"secret", 0o600, true).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn two_writers_do_not_mix() {
        let directory = std::env::temp_dir().join(format!("lend-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("settings");
        std::thread::scope(|scope| {
            for writer in b'a'..b'i' {
                let path = &path;
                scope.spawn(move || {
                    for _ in 0..50 {
                        replace_file(path, &[writer; 4096], 0o600, false).unwrap();
                    }
                });
            }
        });
        let contents = std::fs::read(&path).unwrap();
        assert_eq!(contents, [contents[0]; 4096]);
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
