use std::ffi::CString;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use log::info;
use serde_json::json;
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::{Instant, MissedTickBehavior};

use super::modems::{Device, Kind, Problem, Sysfs, meant, problem};
use super::notify::notify;
use super::settings::{self, Modems, Settings, SettingsError, Streams};
use super::status::{Report, State, replace_file, unix_now};
use super::supervisor::Supervisor;

const UNIT: &str = "moblink-lend.service";
/// EX_CONFIG. The unit isn't started again after it.
const WRONG_SETTINGS: u8 = 78;
/// The report is written at every other tick.
const REPORT_EVERY: Duration = Duration::from_millis(1500);

/// What setup starts from after a file it can't use: no answer is a choice.
const NOTHING_KEPT: Settings = Settings {
    lend: false,
    password: String::new(),
    streams: Streams::List(vec![]),
    modems: Modems::List(0, vec![]),
};

pub struct Files {
    pub settings: PathBuf,
    pub status: PathBuf,
}

impl Files {
    fn load(&self, path: &Path) -> Result<Settings, SettingsError> {
        let contents = fs::read(path)
            .map_err(|error| SettingsError::new(format!("{}: {error}", path.display())))?;
        validate(&Sysfs::default(), &contents)
    }

    /// The service itself. systemd hands it a copy of the settings, because
    /// its own user can't read the file.
    pub async fn run(&self) -> ExitCode {
        let path = std::env::var_os("CREDENTIALS_DIRECTORY")
            .map(|directory| Path::new(&directory).join("settings"))
            .unwrap_or_else(|| self.settings.clone());
        let supervisor = match self.load(&path) {
            Ok(settings) if !settings.lend => {
                notify("READY=1");
                info!("lending is off");
                self.report(Report::new(State::Off, Some("switched off".into())));
                return ExitCode::SUCCESS;
            }
            Ok(settings) => {
                info!("lending {}", describe(&settings));
                Supervisor::new(settings)
            }
            Err(error) => {
                log::error!("{error}");
                self.report(Report::new(State::Error, Some(error.to_string())));
                return ExitCode::from(WRONG_SETTINGS);
            }
        };
        let (mut supervisor, mut terminate, mut interrupt) = match (
            supervisor,
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) {
            (Ok(supervisor), Ok(terminate), Ok(interrupt)) => (supervisor, terminate, interrupt),
            (Err(error), ..) | (_, Err(error), _) | (.., Err(error)) => {
                log::error!("can't start: {error}");
                return ExitCode::FAILURE;
            }
        };
        let mut ticks = tokio::time::interval(Duration::from_secs(1));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut written = None;
        loop {
            tokio::select! {
                _ = ticks.tick() => {}
                _ = terminate.recv() => break,
                _ = interrupt.recv() => break,
            }
            let report = supervisor.tick();
            if written.is_none() {
                notify("READY=1");
            }
            let now = Instant::now();
            let news = (report.state, report.carries());
            if is_due(written, now, news) {
                written = Some((now, news));
                self.report(report);
            }
            notify("WATCHDOG=1");
        }
        notify("STOPPING=1");
        supervisor.shut_down().await;
        self.report(Report::new(
            State::Off,
            Some("the service was stopped".into()),
        ));
        ExitCode::SUCCESS
    }

    fn report(&self, report: Report) {
        if let Err(error) = report.write(&self.status) {
            log::warn!("can't write {}: {error}", self.status.display());
        }
    }

    pub fn status(&self, as_json: bool) -> ExitCode {
        match Report::read(&self.status) {
            Ok(report) => {
                if as_json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).unwrap_or_default()
                    );
                } else {
                    print!("{}", report.text(unix_now()));
                }
                ExitCode::from(u8::from(report.state == State::Error))
            }
            Err(error) => failed(format!("{}: {error}", self.status.display())),
        }
    }

    pub fn check(&self) -> ExitCode {
        match self.load(&self.settings) {
            Ok(settings) if settings.lend => {
                warn_about_ports(&settings);
                println!("settings are fine, lending {}", describe(&settings))
            }
            Ok(_) => println!("settings are fine, lending is off"),
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::from(WRONG_SETTINGS);
            }
        }
        ExitCode::SUCCESS
    }

    /// Changes LEND and nothing else.
    pub fn switch(&self, on: bool) -> ExitCode {
        self.switch_with(&Sysfs::default(), on, systemctl)
    }

    /// Switching off always ends the lending, also if the file can't be read
    /// or written. It would be back after a restart of the box if the file
    /// stayed in its place then.
    fn switch_with(&self, sysfs: &Sysfs, on: bool, service: impl Fn(&str) -> bool) -> ExitCode {
        match self.switch_file(sysfs, on) {
            Ok(action) => saved(action, service(action)),
            Err(code) => {
                if !on {
                    eprintln!(
                        "the service {}",
                        if service("stop") {
                            "is stopped"
                        } else {
                            "could not be stopped"
                        }
                    );
                    self.set_aside();
                }
                code
            }
        }
    }

    /// Without its settings the service doesn't start. What was moved away
    /// before stays: it can be the only copy of a password.
    fn set_aside(&self) {
        let (aside, moved) = (1..)
            .map(|number| match number {
                1 => "settings.unusable".to_string(),
                _ => format!("settings.unusable.{number}"),
            })
            .map(|name| self.settings.with_file_name(name))
            .map(|aside| {
                let moved = rename_to_free(&self.settings, &aside);
                (aside, moved)
            })
            .find(|(_, moved)| {
                !matches!(moved, Err(error) if error.kind() == io::ErrorKind::AlreadyExists)
            })
            .expect("the numbers don't end");
        match moved {
            Ok(()) => {
                eprintln!("its settings are in {} now", aside.display());
                let directory = self.settings.parent().unwrap_or(Path::new("."));
                match fs::File::open(directory).and_then(|directory| directory.sync_all()) {
                    Ok(()) => eprintln!("it stays off"),
                    Err(error) => eprintln!(
                        "it can lend again after a power cut: {}",
                        explain(directory, error)
                    ),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => eprintln!(
                "it can lend again when the box restarts: {}",
                explain(&self.settings, error)
            ),
        }
    }

    /// Returns what the service has to do after it.
    fn switch_file(&self, sysfs: &Sysfs, on: bool) -> Result<&'static str, ExitCode> {
        let contents = match fs::read(&self.settings) {
            Ok(contents) => switched(&contents, on),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(failed("not set up, run: moblink-lend setup".into()));
            }
            Err(error) => return Err(failed(explain(&self.settings, error))),
        };
        let action = match validate(sysfs, &contents) {
            Ok(settings) => {
                if on {
                    warn_about_ports(&settings);
                }
                "restart"
            }
            Err(error) => {
                eprintln!("{error}");
                if on {
                    return Err(ExitCode::from(WRONG_SETTINGS));
                }
                // It wouldn't start with them.
                "stop"
            }
        };
        self.save(&contents)?;
        Ok(action)
    }

    /// Asks for what is missing. Empty answers keep what is set.
    pub fn setup(&self, streams: Option<String>, modems: Option<String>) -> ExitCode {
        match self.ask(streams, modems) {
            Ok(contents) => match self.save(contents.as_bytes()) {
                Ok(()) => {
                    if let Ok(settings) = settings::parse(contents.as_bytes()) {
                        warn_about_ports(&settings);
                    }
                    saved("restart", systemctl("restart"))
                }
                Err(code) => code,
            },
            Err(problem) => failed(problem),
        }
    }

    fn ask(&self, streams: Option<String>, modems: Option<String>) -> Result<String, String> {
        let old = match fs::read(&self.settings) {
            Ok(contents) => settings::parse(&contents).unwrap_or_else(|error| {
                eprintln!("{error}\nnothing of it is kept, so give all of it again");
                NOTHING_KEPT
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Settings {
                streams: Streams::Auto,
                modems: Modems::All,
                ..NOTHING_KEPT
            },
            Err(error) => return Err(explain(&self.settings, error)),
        };
        let keep = old.password;
        let question = if keep.is_empty() {
            "Moblink password of the streams:"
        } else {
            "Moblink password of the streams (empty: keep the old one):"
        };
        let password = until_usable(
            || {
                let answer = ask_password(question)?;
                Ok(if answer.is_empty() {
                    keep.clone()
                } else {
                    answer
                })
            },
            |password| {
                settings::check_password(password).map_err(|problem| format!("password: {problem}"))
            },
        )?;

        let old_streams = match &old.streams {
            Streams::List(streams) => join(streams),
            Streams::Auto => "auto".to_string(),
        };
        let streams = match streams {
            Some(streams) => check_streams(&streams).map(|()| streams)?,
            None => until_usable(
                || {
                    answer(
                        "Addresses of the streams, or auto for those on the box's own network",
                        &old_streams,
                    )
                },
                check_streams,
            )?,
        };

        let old_modems = match &old.modems {
            Modems::List(_, names) => join(names),
            Modems::All => "all".to_string(),
        };
        let sysfs = Sysfs::default();
        let name_modems = |answer: &str| name_modems(&sysfs, answer, &old_modems);
        let modems = match modems {
            Some(modems) => modems,
            None => {
                if io::stdin().is_terminal() {
                    print!("{}", list_modems());
                }
                until_usable(
                    || answer("Modems to lend, or all", &old_modems),
                    |answer| name_modems(answer).map(drop),
                )?
            }
        };
        let modems = name_modems(&modems)?;
        Ok(format!(
            "# Moblink lending, written by: moblink-lend \
             setup\nLEND=on\nPASSWORD={password}\nSTREAMS={}\nMODEMS={modems}\n",
            streams.trim(),
        ))
    }

    fn save(&self, contents: &[u8]) -> Result<(), ExitCode> {
        save(&self.settings, contents).map_err(|error| failed(explain(&self.settings, error)))
    }
}

fn systemctl(action: &str) -> bool {
    Command::new("systemctl")
        .args([action, UNIT])
        .status()
        .is_ok_and(|status| status.success())
}

/// Fails if the new name is taken, whoever took it and whenever.
fn rename_to_free(from: &Path, to: &Path) -> io::Result<()> {
    let name = |path: &Path| CString::new(path.as_os_str().as_bytes());
    let (from, to) = (name(from)?, name(to)?);
    // musl has no renameat2() wrapper, so the static builds call the kernel
    // directly. SAFETY: both names end in a zero and outlive the call.
    let done = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if done == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn saved(action: &str, done: bool) -> ExitCode {
    if !done {
        return failed(format!("saved, but systemctl {action} {UNIT} failed"));
    }
    println!("Saved. Look at it with: moblink-lend status");
    ExitCode::SUCCESS
}

/// The state, and whether a stream runs through a modem: others hold a restart
/// of the box back for that, so it doesn't wait for the next report.
type News = (State, bool);

/// By a clock that nobody can set back
fn is_due(written: Option<(Instant, News)>, now: Instant, news: News) -> bool {
    written.is_none_or(|(at, last)| last != news || now.duration_since(at) >= REPORT_EVERY)
}

pub fn modems(as_json: bool) -> ExitCode {
    if as_json {
        let interfaces = super::supervisor::interfaces();
        let modems: Vec<_> = candidates()
            .into_iter()
            .map(|device| {
                json!({
                    "name": device.name(),
                    "port": device.port,
                    "interface": device.interface,
                    "label": device.label,
                    "has_address": interfaces.iter().any(|interface| {
                        interface.belongs_to(&device) && !interface.addresses.is_empty()
                    }),
                    "in_all": device.kind == Kind::Modem,
                })
            })
            .collect();
        println!("{}", serde_json::Value::from(modems));
    } else {
        print!("{}", list_modems());
    }
    ExitCode::SUCCESS
}

fn candidates() -> Vec<Device> {
    let mut devices = Sysfs::default().devices();
    devices.retain(|device| device.kind != Kind::Other);
    devices
}

fn list_modems() -> String {
    let mut text = String::new();
    for device in candidates() {
        text += &format!(
            "  {:<18} {:<16} {}{}\n",
            device.name(),
            device.interface,
            device.label,
            if device.kind == Kind::Modem {
                ""
            } else {
                " (phone or stick, lent only if you name it)"
            }
        );
    }
    if text.is_empty() {
        text += "  no modem is plugged in\n";
    }
    text
}

/// With LEND=off the modems don't matter. A port that holds something else now
/// is no mistake in the settings: the others are lent, and the status says why
/// this one isn't.
fn validate(sysfs: &Sysfs, contents: &[u8]) -> Result<Settings, SettingsError> {
    let settings = settings::parse(contents)?;
    if settings.lend
        && let Modems::List(line, names) = &settings.modems
    {
        let devices = sysfs.devices();
        for name in names {
            if let Some(Problem::Name(text)) = problem(sysfs, &devices, name) {
                return Err(SettingsError::at(*line, format!("MODEMS: {text}")));
            }
        }
    }
    Ok(settings)
}

fn warn_about_ports(settings: &Settings) {
    if let Modems::List(_, names) = &settings.modems {
        let sysfs = Sysfs::default();
        let devices = sysfs.devices();
        for problem in names
            .iter()
            .filter_map(|name| problem(&sysfs, &devices, name))
        {
            eprintln!("not lent now: {}", problem.text());
        }
    }
}

fn check_streams(streams: &str) -> Result<(), String> {
    settings::parse_streams(streams.trim())
        .map(drop)
        .map_err(|problem| format!("streams: {problem}"))
}

/// Turns what a person typed into names that stay right, for example an
/// interface name into the port. Those in `kept` stay as they are: the modem
/// can be unplugged now, with something else in its port.
fn name_modems(sysfs: &Sysfs, modems: &str, kept: &str) -> Result<String, String> {
    let names = match settings::parse_modems(0, modems.trim()) {
        Ok(Modems::List(_, names)) => names,
        Ok(Modems::All) => return Ok("all".into()),
        Err(problem) => return Err(format!("modems: {problem}")),
    };
    let devices = sysfs.devices();
    let mut named: Vec<String> = vec![];
    for typed in names {
        let is_kept = kept.split(' ').any(|name| name == typed);
        let name = match meant(sysfs, &devices, &typed).filter(|_| !is_kept) {
            Some(device) => device.name(),
            None => match problem(sysfs, &devices, &typed) {
                Some(Problem::Port(_)) if is_kept => typed,
                Some(problem) => return Err(format!("modems: {}", problem.text())),
                None => typed,
            },
        };
        if !named.contains(&name) {
            named.push(name);
        }
    }
    Ok(join(&named))
}

fn describe(settings: &Settings) -> String {
    let modems = match &settings.modems {
        Modems::All => "all modems".to_string(),
        Modems::List(_, names) => join(names),
    };
    match &settings.streams {
        Streams::Auto => format!("{modems} to streams found on the box's own network"),
        Streams::List(streams) => format!("{modems} to {}", join(streams)),
    }
}

/// Works on bytes: the rest of the file may be anything.
fn switched(contents: &[u8], on: bool) -> Vec<u8> {
    let line: &[u8] = if on { b"LEND=on\n" } else { b"LEND=off\n" };
    let mut found = false;
    let mut switched = vec![];
    for old in contents.split_inclusive(|byte| *byte == b'\n') {
        let key = old.split(|byte| *byte == b'=').next().unwrap_or(old);
        if key.len() < old.len() && key.trim_ascii() == b"LEND" {
            found = true;
            switched.extend(line);
        } else {
            switched.extend(old);
        }
    }
    if !found {
        if !switched.is_empty() && !switched.ends_with(b"\n") {
            switched.push(b'\n');
        }
        switched.extend(line);
    }
    switched
}

/// Only root may read it, from the first moment on.
fn save(path: &Path, contents: &[u8]) -> io::Result<()> {
    if let Some(directory) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    }
    replace_file(path, contents, 0o600, true)
}

/// On a terminal a wrong answer is asked for again.
fn until_usable(
    mut ask: impl FnMut() -> Result<String, String>,
    check: impl Fn(&str) -> Result<(), String>,
) -> Result<String, String> {
    loop {
        let answer = ask()?;
        match check(&answer) {
            Ok(()) => return Ok(answer),
            Err(problem) if io::stdin().is_terminal() => eprintln!("{problem}"),
            Err(problem) => return Err(problem),
        }
    }
}

fn ask_password(question: &str) -> Result<String, String> {
    if !io::stdin().is_terminal() {
        return read_line();
    }
    let output = Command::new("systemd-ask-password")
        .args(["--timeout=0", question])
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| format!("systemd-ask-password: {error}"))?;
    if !output.status.success() {
        return Err("no password given".into());
    }
    String::from_utf8(output.stdout)
        .map(|answer| answer.trim().to_string())
        .map_err(|_| "the password is not plain UTF-8 text".into())
}

fn answer(question: &str, default: &str) -> Result<String, String> {
    if io::stdin().is_terminal() {
        print!("{question} [{default}]: ");
        io::stdout().flush().ok();
    }
    let answer = read_line()?;
    Ok(if answer.is_empty() {
        default.to_string()
    } else {
        answer
    })
}

fn read_line() -> Result<String, String> {
    let mut line = String::new();
    let length = io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|error| error.to_string())?;
    if length == 0 && io::stdin().is_terminal() {
        return Err("stopped, nothing was changed".into());
    }
    Ok(line.trim().to_string())
}

fn join<T: ToString>(items: &[T]) -> String {
    items.iter().map(T::to_string).collect::<Vec<_>>().join(" ")
}

fn explain(path: &Path, error: io::Error) -> String {
    if error.kind() == io::ErrorKind::PermissionDenied {
        "only root may change the settings, use sudo".into()
    } else {
        format!("{}: {error}", path.display())
    }
}

fn failed(problem: String) -> ExitCode {
    eprintln!("{problem}");
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::super::modems::tests::Tree;
    use super::*;

    #[test]
    fn switching_touches_one_line() {
        let switched = |contents: &[u8], on| switched(contents, on);
        assert_eq!(
            switched(b"# mine\nLEND = on\nPASSWORD=a=LEND=on\n", false),
            b"# mine\nLEND=off\nPASSWORD=a=LEND=on\n"
        );
        assert_eq!(switched(b"PASSWORD=x\n", true), b"PASSWORD=x\nLEND=on\n");
        assert_eq!(
            switched(b"LEND\nA=\xff", false),
            b"LEND\nA=\xff\nLEND=off\n"
        );
        assert_eq!(switched(b"", false), b"LEND=off\n");
    }

    #[test]
    fn settings_are_private() {
        let directory = std::env::temp_dir().join(format!("lend-{}", uuid::Uuid::new_v4()));
        let path = directory.join("settings");
        save(&path, b"PASSWORD=x\n").unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&directory), 0o700);
        assert_eq!(mode(&path), 0o600);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn loopback_is_never_a_modem() {
        let contents = b"LEND=on\nPASSWORD=x\nMODEMS=lo\n";
        let error = validate(&Sysfs::default(), contents).err().unwrap();
        assert_eq!(
            error.to_string(),
            "settings line 3: MODEMS: \"lo\" is not a modem"
        );
    }

    fn tree() -> Tree {
        let tree = Tree::new();
        tree.net("eth0", "", None);
        tree.usb("wwan0", "3-1.2", "FM350-GL", "cdc_mbim", &[]);
        tree.usb("usb0", "3-1.3", "Galaxy", "rndis_host", &[]);
        tree.usb("wlan1", "3-1.4", "802.11ac", "rtw88_8822bu", &[]);
        tree
    }

    #[test]
    fn another_device_in_a_port_does_not_stop_the_others() {
        let tree = tree();
        let sysfs = tree.sysfs();
        let wrong = |modems: &str| {
            let contents = format!("LEND=on\nPASSWORD=x\nMODEMS=3-1.2 {modems}\n");
            validate(&sysfs, contents.as_bytes())
                .err()
                .map(|error| error.to_string())
        };
        for fine in ["3-1.3@04e8:6863", "3-1.3@12d1:14dc", "3-1.4", "9-9"] {
            assert_eq!(wrong(fine), None);
        }
        for (name, problem) in [
            ("eth0", "\"eth0\" is not a modem"),
            (
                "usb0",
                "\"usb0\" can become another device's name, write \"3-1.3@04e8:6863\"",
            ),
        ] {
            let line = format!("settings line 3: MODEMS: {problem}");
            assert_eq!(wrong(name), Some(line));
        }
    }

    #[test]
    fn setup_writes_names_that_stay_right() {
        let tree = tree();
        let sysfs = tree.sysfs();
        let name = |typed: &str| name_modems(&sysfs, typed, "3-1.4");
        assert_eq!(name(" all ").unwrap(), "all");
        assert_eq!(name("wwan0 3-1.2 9-9").unwrap(), "3-1.2 9-9");
        assert_eq!(name("usb0").unwrap(), "3-1.3@04e8:6863");
        assert_eq!(name("3-1.3").unwrap(), "3-1.3@04e8:6863");
        assert_eq!(name("3-1.4").unwrap(), "3-1.4");
        // Something else is in the modem's port, and only the password is new.
        assert_eq!(name_modems(&sysfs, "3-1.3", "3-1.3").unwrap(), "3-1.3");
        assert_eq!(
            name_modems(&sysfs, "usb0", "usb0").unwrap_err(),
            "modems: \"usb0\" can become another device's name, write \"3-1.3@04e8:6863\""
        );
        assert_eq!(
            name("wlan1").unwrap_err(),
            "modems: \"wlan1\" is not a modem"
        );
        assert_eq!(
            name_modems(&sysfs, "eth0", "eth0").unwrap_err(),
            "modems: \"eth0\" is not a modem"
        );
        assert_eq!(
            name_modems(&sysfs, "3-1.4", "all").unwrap_err(),
            "modems: \"3-1.4\" holds no modem now"
        );
    }

    #[test]
    fn switching_off_always_works() {
        let directory = std::env::temp_dir().join(format!("lend-{}", uuid::Uuid::new_v4()));
        let files = Files {
            settings: directory.join("settings"),
            status: directory.join("status.json"),
        };
        let tree = tree();
        let switch = |on| {
            let asked = std::cell::RefCell::new(vec![]);
            let code = files.switch_with(&tree.sysfs(), on, |action| {
                asked.borrow_mut().push(action.to_string());
                true
            });
            (code == ExitCode::SUCCESS, asked.into_inner().join(" "))
        };
        let yes = |action: &str| (true, action.to_string());
        let no = |action: &str| (false, action.to_string());
        for (settings, action) in [
            (&b"PASSWORD=x\nMODEMS=eth0\n"[..], "restart"),
            (b"PASSWORD=x\nMODEMS=wwan0\n", "restart"),
            (b"PASSWORD=x\nSTREAMS=studio.local\n", "stop"),
            (b"PASSWORD=\xff\n", "stop"),
        ] {
            let on = [b"LEND=on\n", settings].concat();
            files.save(&on).unwrap();
            assert_eq!(switch(true), no(""));
            assert_eq!(fs::read(&files.settings).unwrap(), on);
            assert_eq!(switch(false), yes(action));
            let off = [b"LEND=off\n", settings].concat();
            assert_eq!(fs::read(&files.settings).unwrap(), off);
        }
        // No file, and one that can't be read: it would be back after a restart
        // of the box.
        fs::remove_file(&files.settings).unwrap();
        assert_eq!(switch(false), no("stop"));
        assert_eq!(switch(true), no(""));
        fs::create_dir(&files.settings).unwrap();
        fs::write(files.settings.join("kept"), "").unwrap();
        assert_eq!(switch(true), no(""));
        assert!(files.settings.exists());
        assert_eq!(switch(false), no("stop"));
        assert!(!files.settings.exists());
        assert!(directory.join("settings.unusable/kept").exists());
        // The next one doesn't take its place.
        fs::create_dir(&files.settings).unwrap();
        fs::write(files.settings.join("later"), "").unwrap();
        assert_eq!(switch(false), no("stop"));
        assert!(!files.settings.exists());
        assert!(directory.join("settings.unusable/kept").exists());
        assert!(directory.join("settings.unusable.2/later").exists());
        // A file is moved over nothing either, not even over a dangling link.
        let third = directory.join("settings.unusable.3");
        std::os::unix::fs::symlink("nowhere", &third).unwrap();
        files.save(b"PASSWORD=x\n").unwrap();
        files.set_aside();
        assert!(fs::symlink_metadata(&third).unwrap().is_symlink());
        assert_eq!(
            fs::read(directory.join("settings.unusable.4")).unwrap(),
            b"PASSWORD=x\n"
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn nothing_is_lent_that_was_not_chosen() {
        let directory = std::env::temp_dir().join(format!("lend-{}", uuid::Uuid::new_v4()));
        let files = Files {
            settings: directory.join("settings"),
            status: directory.join("status.json"),
        };
        let sysfs = Sysfs::default();
        for open in ["STREAMS=\nMODEMS=all\n", "STREAMS=auto\nMODEMS=\n"] {
            let off = format!("LEND=off\nPASSWORD=x\n{open}");
            files.save(off.as_bytes()).unwrap();
            let switched = files.switch_with(&sysfs, true, |_| panic!("lends"));
            assert_eq!(switched, ExitCode::from(WRONG_SETTINGS));
            assert_eq!(fs::read(&files.settings).unwrap(), off.as_bytes());
            let switched = files.switch_with(&sysfs, false, |action| action == "restart");
            assert_eq!(switched, ExitCode::SUCCESS);
        }
        fs::remove_dir_all(directory).unwrap();
        // Nor does setup take an empty answer for it. After a file it can't use
        // that is also what an empty answer stands for.
        assert!(matches!(NOTHING_KEPT.streams, Streams::List(streams) if streams.is_empty()));
        assert!(matches!(NOTHING_KEPT.modems, Modems::List(_, names) if names.is_empty()));
        assert!(check_streams("").is_err());
        assert!(name_modems(&sysfs, "", "").is_err());
    }

    #[test]
    fn reports_come_every_two_seconds() {
        let start = Instant::now();
        let due = |millis, news| {
            let now = start + Duration::from_millis(millis);
            is_due(Some((start, (State::Lending, false))), now, news)
        };
        assert!(is_due(None, start, (State::Lending, false)));
        assert!(!due(1001, (State::Lending, false)));
        assert!(due(1999, (State::Lending, false)));
        assert!(due(1, (State::Waiting, false)));
        assert!(due(1, (State::Lending, true)));
    }
}
