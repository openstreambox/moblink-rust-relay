use std::fmt;
use std::net::{Ipv4Addr, SocketAddrV4};

use super::modems::is_model;

pub const DEFAULT_PATH: &str = "/data/moblink-lend/settings";
const DEFAULT_PORT: u16 = 7777;
const MAX_STREAMS: usize = 8;
const MAX_MODEMS: usize = 32;
const MAX_PASSWORD: usize = 128;

/// Deliberately without `Debug`: it holds the password.
#[derive(Clone)]
pub struct Settings {
    pub lend: bool,
    pub password: String,
    pub streams: Streams,
    pub modems: Modems,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Streams {
    Auto,
    List(Vec<SocketAddrV4>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Modems {
    All,
    /// Names as `modems.rs` gives them, with the line they are written in
    List(usize, Vec<String>),
}

/// One line for the journal. Never quotes a password.
#[derive(Debug, PartialEq, Eq)]
pub struct SettingsError {
    line: Option<usize>,
    text: String,
}

impl SettingsError {
    pub fn at(line: usize, text: impl Into<String>) -> Self {
        Self {
            line: Some(line),
            text: text.into(),
        }
    }

    pub fn new(text: impl Into<String>) -> Self {
        Self {
            line: None,
            text: text.into(),
        }
    }
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "settings line {line}: {}", self.text),
            None => write!(f, "settings: {}", self.text),
        }
    }
}

/// With LEND=off, STREAMS and MODEMS may be empty: still to be chosen. They
/// can't be switched on like that.
pub fn parse(contents: &[u8]) -> Result<Settings, SettingsError> {
    let contents = std::str::from_utf8(contents)
        .map_err(|_| SettingsError::new("the file is not plain UTF-8 text"))?;
    let mut lend = None;
    let mut password = None;
    let mut streams = None;
    let mut modems = None;
    let mut to_choose = None;
    for (index, text) in contents.lines().enumerate() {
        let line = index + 1;
        let text = text.trim();
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        let error = |text: String| Err(SettingsError::at(line, text));
        let Some((key, value)) = text.split_once('=') else {
            return error("not KEY=value".into());
        };
        let value = value.trim();
        let repeated = match key.trim() {
            "LEND" => lend
                .replace(match value {
                    "on" => true,
                    "off" => false,
                    _ => return error(format!("LEND: {value:?} is neither on nor off")),
                })
                .is_some(),
            "PASSWORD" => {
                if let Err(problem) = check_password(value) {
                    return error(format!("PASSWORD: {problem}"));
                }
                password.replace(value.to_string()).is_some()
            }
            "STREAMS" => {
                let value = match parse_streams(value) {
                    Ok(value) => value,
                    Err(problem) => {
                        let problem = SettingsError::at(line, format!("STREAMS: {problem}"));
                        if !value.is_empty() {
                            return Err(problem);
                        }
                        to_choose.get_or_insert(problem);
                        Streams::List(vec![])
                    }
                };
                streams.replace(value).is_some()
            }
            "MODEMS" => {
                let value = match parse_modems(line, value) {
                    Ok(value) => value,
                    Err(problem) => {
                        let problem = SettingsError::at(line, format!("MODEMS: {problem}"));
                        if !value.is_empty() {
                            return Err(problem);
                        }
                        to_choose.get_or_insert(problem);
                        Modems::List(line, vec![])
                    }
                };
                modems.replace(value).is_some()
            }
            // Not quoted: it could be a password someone put on its own line.
            _ => return error("unknown key, known are LEND, PASSWORD, STREAMS and MODEMS".into()),
        };
        if repeated {
            return error("this key is set twice".into());
        }
    }
    let lend = lend.unwrap_or(false);
    if lend && password.is_none() {
        return Err(SettingsError::new("PASSWORD is missing"));
    }
    if lend && let Some(problem) = to_choose {
        return Err(problem);
    }
    Ok(Settings {
        lend,
        password: password.unwrap_or_default(),
        streams: streams.unwrap_or(Streams::Auto),
        modems: modems.unwrap_or(Modems::All),
    })
}

pub fn check_password(value: &str) -> Result<(), String> {
    if value.is_empty() {
        Err("it is empty".into())
    } else if value.chars().count() > MAX_PASSWORD {
        Err(format!("it has more than {MAX_PASSWORD} characters"))
    } else if value.chars().any(char::is_control) {
        Err("it contains a control character".into())
    } else {
        Ok(())
    }
}

pub fn parse_streams(value: &str) -> Result<Streams, String> {
    if value == "auto" {
        return Ok(Streams::Auto);
    }
    let mut streams = vec![];
    for word in value.split_whitespace() {
        let stream = parse_stream(word)?;
        if !streams.contains(&stream) {
            streams.push(stream);
        }
    }
    match streams.len() {
        0 => Err("give auto or at least one address".into()),
        1..=MAX_STREAMS => Ok(Streams::List(streams)),
        _ => Err(format!("more than {MAX_STREAMS} addresses")),
    }
}

fn parse_stream(word: &str) -> Result<SocketAddrV4, String> {
    let address = word.strip_prefix("ws://").unwrap_or(word);
    let address = address.strip_suffix('/').unwrap_or(address);
    let stream = address
        .parse::<SocketAddrV4>()
        .or_else(|_| {
            address
                .parse::<Ipv4Addr>()
                .map(|ip| SocketAddrV4::new(ip, DEFAULT_PORT))
        })
        .map_err(|_| format!("{word:?} is not an IPv4 address"))?;
    let ip = stream.ip();
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || ip.is_broadcast() {
        return Err(format!("{word:?} is not the address of another machine"));
    }
    if stream.port() == 0 {
        return Err(format!("{word:?} has no valid port"));
    }
    Ok(stream)
}

pub fn parse_modems(line: usize, value: &str) -> Result<Modems, String> {
    if value == "all" {
        return Ok(Modems::All);
    }
    let mut names: Vec<String> = vec![];
    for word in value.split_whitespace() {
        let (place, model) = word.split_once('@').unwrap_or((word, "0000:0000"));
        let valid = word.len() <= 64
            && !place.is_empty()
            && place
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-._:".contains(c))
            && is_model(model);
        if word == "all" || !valid {
            return Err(format!("{word:?} can't be the name of a modem"));
        }
        if !names.iter().any(|name| name == word) {
            names.push(word.to_string());
        }
    }
    match names.len() {
        0 => Err("give all or at least one modem".into()),
        1..=MAX_MODEMS => Ok(Modems::List(line, names)),
        _ => Err(format!("more than {MAX_MODEMS} modems")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(contents: &str) -> String {
        parse(contents.as_bytes()).err().unwrap().to_string()
    }

    #[test]
    fn full_file() {
        let settings = parse(
            b"# comment\r\n\nLEND=on\r\n PASSWORD = a = \"b\" # c \n\
              STREAMS=192.0.2.10  ws://192.0.2.11:7778/ 192.0.2.10:7777\nMODEMS=3-1.1.3 3-1.3@04e8:6863 wwan0\n",
        )
        .ok()
        .unwrap();
        assert!(settings.lend);
        assert_eq!(settings.password, "a = \"b\" # c");
        assert_eq!(
            settings.streams,
            Streams::List(vec![
                "192.0.2.10:7777".parse().unwrap(),
                "192.0.2.11:7778".parse().unwrap()
            ])
        );
        assert_eq!(
            settings.modems,
            Modems::List(
                6,
                vec!["3-1.1.3".into(), "3-1.3@04e8:6863".into(), "wwan0".into()]
            )
        );
    }

    #[test]
    fn defaults_do_not_lend() {
        let settings = parse(b"").ok().unwrap();
        assert!(!settings.lend);
        assert_eq!(settings.streams, Streams::Auto);
        assert_eq!(settings.modems, Modems::All);
    }

    #[test]
    fn wrong_values_name_their_line() {
        for (contents, expected) in [
            (
                "LEND=yes",
                "settings line 1: LEND: \"yes\" is neither on nor off",
            ),
            ("LEND=on", "settings: PASSWORD is missing"),
            (
                "\nSTREAMS=studio.local",
                "settings line 2: STREAMS: \"studio.local\" is not an IPv4 address",
            ),
            (
                "STREAMS=127.0.0.1",
                "settings line 1: STREAMS: \"127.0.0.1\" is not the address of another machine",
            ),
            (
                "STREAMS=192.0.2.1:0",
                "settings line 1: STREAMS: \"192.0.2.1:0\" has no valid port",
            ),
            (
                "STREAMS=\nMODEMS=\nLEND=on\nPASSWORD=x",
                "settings line 1: STREAMS: give auto or at least one address",
            ),
            (
                "STREAMS=::1",
                "settings line 1: STREAMS: \"::1\" is not an IPv4 address",
            ),
            (
                "MODEMS=all wwan0",
                "settings line 1: MODEMS: \"all\" can't be the name of a modem",
            ),
            (
                "MODEMS=../x",
                "settings line 1: MODEMS: \"../x\" can't be the name of a modem",
            ),
            (
                "MODEMS=3-1.3@phone",
                "settings line 1: MODEMS: \"3-1.3@phone\" can't be the name of a modem",
            ),
            (
                "MODEMS=@04e8:6863",
                "settings line 1: MODEMS: \"@04e8:6863\" can't be the name of a modem",
            ),
            (
                "LEND=on\nPASSWORD=x\nMODEMS= ",
                "settings line 3: MODEMS: give all or at least one modem",
            ),
            (
                "MODEMS=\nMODEMS=all",
                "settings line 2: this key is set twice",
            ),
            (
                "LEND=off\nLEND=on",
                "settings line 2: this key is set twice",
            ),
        ] {
            assert_eq!(error(contents), expected);
        }
        let many = (1..=9).map(|n| format!("192.0.2.{n} ")).collect::<String>();
        assert!(error(&format!("STREAMS={many}")).contains("more than 8"));
        let many = |count| {
            (1..=count)
                .map(|n| format!("3-{n} 3-{n} "))
                .collect::<String>()
        };
        assert!(parse(format!("MODEMS={}", many(32)).as_bytes()).is_ok());
        assert!(error(&format!("MODEMS={}", many(33))).contains("more than 32"));
    }

    #[test]
    fn what_is_still_to_be_chosen_stays_open_while_off() {
        let settings = parse(b"LEND=off\nSTREAMS=\nMODEMS=\n").ok().unwrap();
        assert_eq!(settings.streams, Streams::List(vec![]));
        assert_eq!(settings.modems, Modems::List(3, vec![]));
    }

    #[test]
    fn a_password_is_counted_in_characters() {
        let password = |length| format!("PASSWORD={}", "\u{1f511}".repeat(length));
        assert!(parse(password(128).as_bytes()).is_ok());
        assert!(error(&password(129)).contains("more than 128 characters"));
    }

    #[test]
    fn errors_never_quote_the_password() {
        let long = "hunter2".repeat(20);
        for contents in [
            "hunter2".to_string(),
            "hunter2=x".to_string(),
            format!("PASSWORD={long}"),
            "PASSWORD=hunter2\u{7}x".to_string(),
            "PASSWORD=hunter2\nPASSWORD=hunter2".to_string(),
            "PASSWORD=".to_string(),
        ] {
            assert!(!error(&contents).contains("hunter2"), "{contents:?}");
        }
        assert!(parse(b"PASSWORD=\xff").is_err());
    }
}
