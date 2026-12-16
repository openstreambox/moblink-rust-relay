use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use log::info;
use serde_json::json;
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::MissedTickBehavior;

use super::modems::{Kind, Sysfs, refused};
use super::notify::notify;
use super::settings::{self, Modems, Settings, SettingsError, Streams};
use super::status::{Report, State, replace_file, unix_now};
use super::supervisor::Supervisor;

const UNIT: &str = "moblink-lend.service";
/// EX_CONFIG. The unit isn't started again after it.
const WRONG_SETTINGS: u8 = 78;

pub struct Files {
    pub settings: PathBuf,
    pub status: PathBuf,
}

impl Files {
    fn load(&self, path: &Path) -> Result<Settings, SettingsError> {
        let contents = fs::read(path)
            .map_err(|error| SettingsError::new(format!("{}: {error}", path.display())))?;
        validate(&contents)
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
        let mut last: Option<Report> = None;
        loop {
            tokio::select! {
                _ = ticks.tick() => {}
                _ = terminate.recv() => break,
                _ = interrupt.recv() => break,
            }
            let report = supervisor.tick();
            if last.is_none() {
                notify("READY=1");
            }
            if last
                .as_ref()
                .is_none_or(|last| last.state != report.state || report.updated >= last.updated + 2)
            {
                self.report(report.clone());
                last = Some(report);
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
        let contents = match fs::read_to_string(&self.settings) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return failed("not set up, run: moblink-lend setup".into());
            }
            Err(error) => return failed(explain(&self.settings, error)),
        };
        self.save_and_restart(&switched(&contents, on))
    }

    /// Asks for what is missing. Empty answers keep what is set.
    pub fn setup(&self, streams: Option<String>, modems: Option<String>) -> ExitCode {
        match self.ask(streams, modems) {
            Ok(contents) => self.save_and_restart(&contents),
            Err(problem) => failed(problem),
        }
    }

    fn ask(&self, streams: Option<String>, modems: Option<String>) -> Result<String, String> {
        let old = match fs::read(&self.settings) {
            Ok(contents) => settings::parse(&contents).ok(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(explain(&self.settings, error)),
        };
        let keep = old
            .as_ref()
            .map(|old| old.password.clone())
            .unwrap_or_default();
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

        let old_streams = match old.as_ref().map(|old| &old.streams) {
            Some(Streams::List(streams)) => join(streams),
            _ => "auto".to_string(),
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

        let old_modems = match old.as_ref().map(|old| &old.modems) {
            Some(Modems::List(_, names)) => join(names),
            _ => "all".to_string(),
        };
        let modems = match modems {
            Some(modems) => check_modems(&modems).map(|()| modems)?,
            None => {
                if io::stdin().is_terminal() {
                    print!("{}", list_modems());
                }
                until_usable(
                    || answer("Modems to lend, or all", &old_modems),
                    check_modems,
                )?
            }
        };
        Ok(format!(
            "# Moblink lending, written by: moblink-lend \
             setup\nLEND=on\nPASSWORD={password}\nSTREAMS={}\nMODEMS={}\n",
            streams.trim(),
            modems.trim()
        ))
    }

    fn save_and_restart(&self, contents: &str) -> ExitCode {
        if let Err(error) = validate(contents.as_bytes()) {
            eprintln!("{error}");
            return ExitCode::from(WRONG_SETTINGS);
        }
        if let Err(error) = save(&self.settings, contents.as_bytes()) {
            return failed(explain(&self.settings, error));
        }
        let restarted = Command::new("systemctl").args(["restart", UNIT]).status();
        if !restarted.is_ok_and(|status| status.success()) {
            return failed(format!("saved, but systemctl restart {UNIT} failed"));
        }
        println!("Saved. Look at it with: moblink-lend status");
        ExitCode::SUCCESS
    }
}

pub fn modems(as_json: bool) -> ExitCode {
    if as_json {
        let interfaces = super::supervisor::interfaces();
        let modems: Vec<_> = candidates()
            .into_iter()
            .map(|device| {
                json!({
                    "port": device.port,
                    "interface": device.interface,
                    "label": device.label,
                    "has_address": interfaces.iter().any(|interface| {
                        interface.name == device.interface && !interface.addresses.is_empty()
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

fn candidates() -> Vec<super::modems::Device> {
    let mut devices = Sysfs::default().devices();
    devices.retain(|device| device.kind != Kind::Other);
    devices
}

fn list_modems() -> String {
    let mut text = String::new();
    for device in candidates() {
        text += &format!(
            "  {:<12} {:<16} {}{}\n",
            device.port.as_deref().unwrap_or("-"),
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

fn validate(contents: &[u8]) -> Result<Settings, SettingsError> {
    let settings = settings::parse(contents)?;
    if let Modems::List(line, names) = &settings.modems {
        all_modems(names)
            .map_err(|problem| SettingsError::at(*line, format!("MODEMS: {problem}")))?;
    }
    Ok(settings)
}

fn all_modems(names: &[String]) -> Result<(), String> {
    let sysfs = Sysfs::default();
    match refused(&sysfs, &sysfs.devices(), names) {
        Some(name) => Err(format!("{name:?} is not a modem")),
        None => Ok(()),
    }
}

fn check_streams(streams: &str) -> Result<(), String> {
    settings::parse_streams(streams.trim())
        .map(drop)
        .map_err(|problem| format!("streams: {problem}"))
}

fn check_modems(modems: &str) -> Result<(), String> {
    match settings::parse_modems(0, modems.trim()) {
        Ok(Modems::List(_, names)) => all_modems(&names),
        Ok(Modems::All) => Ok(()),
        Err(problem) => Err(problem),
    }
    .map_err(|problem| format!("modems: {problem}"))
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

fn switched(contents: &str, on: bool) -> String {
    let line = format!("LEND={}", if on { "on" } else { "off" });
    let mut found = false;
    let mut lines: Vec<&str> = contents
        .lines()
        .map(|old| {
            let is_key = old
                .split_once('=')
                .is_some_and(|(key, _)| key.trim() == "LEND");
            found |= is_key;
            if is_key { line.as_str() } else { old }
        })
        .collect();
    if !found {
        lines.push(&line);
    }
    lines.join("\n") + "\n"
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
    use super::*;

    #[test]
    fn switching_touches_one_line() {
        let contents = "# mine\nLEND = on\nPASSWORD=a=LEND=on\n";
        assert_eq!(
            switched(contents, false),
            "# mine\nLEND=off\nPASSWORD=a=LEND=on\n"
        );
        assert_eq!(switched("PASSWORD=x\n", true), "PASSWORD=x\nLEND=on\n");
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
        let error = validate(b"MODEMS=lo\n").err().unwrap();
        assert_eq!(
            error.to_string(),
            "settings line 1: MODEMS: \"lo\" is not a modem"
        );
    }
}
