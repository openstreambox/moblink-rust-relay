#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use uuid::Uuid;

const UNIT: &str = include_str!("../packaging/lend/moblink-lend-pause.service");
const MARKER: &str = "/run/ceralive/streaming";

struct Helper {
    directory: PathBuf,
    process: Child,
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.process.kill().ok();
        self.process.wait().ok();
        std::fs::remove_dir_all(&self.directory).ok();
    }
}

impl Helper {
    /// Runs the command of the unit itself against a marker of its own.
    fn start(content: &str) -> Self {
        let directory = std::env::temp_dir().join(format!("lend-pause-{}", Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let marker = directory.join("streaming");
        std::fs::write(&marker, content).unwrap();
        let command = UNIT
            .split_once("ExecStart=/bin/sh -c '")
            .and_then(|(_, rest)| rest.split_once('\''))
            .unwrap()
            .0
            .replace("\\\n", " ")
            .replace(MARKER, marker.to_str().unwrap());
        let process = Command::new("/bin/sh")
            .args(["-c", &command])
            .current_dir(&directory)
            .spawn()
            .unwrap();
        Self { directory, process }
    }

    fn marker(&self) -> PathBuf {
        self.directory.join("streaming")
    }

    fn paused(&self) -> bool {
        self.directory.join("own-stream").exists()
    }
}

fn wait_for(what: &str, mut reached: impl FnMut() -> bool) {
    let start = Instant::now();
    while !reached() {
        assert!(start.elapsed() < Duration::from_secs(10), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn only_the_own_stream_pauses() {
    let mut helper = Helper::start("");
    wait_for("an empty marker is the own stream", || helper.paused());

    // The way the marker changes hands: the line arrives by a rename, and a
    // stream that starts meanwhile empties the file.
    let line = helper.directory.join("streaming.new");
    std::fs::write(&line, "carrying\n").unwrap();
    std::fs::rename(&line, helper.marker()).unwrap();
    wait_for("passing on traffic is no own stream", || !helper.paused());
    std::fs::write(helper.marker(), "").unwrap();
    wait_for("a stream started meanwhile", || helper.paused());

    // Only the whole file as it is written for passed on traffic is an exception.
    for unknown in [
        "carrying on\n",
        "streaming\ncarrying\n",
        "carrying\n\n",
        "carrying",
    ] {
        std::fs::write(helper.marker(), unknown).unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        assert!(helper.paused(), "{unknown:?} counts as the own stream");
    }

    std::fs::remove_file(helper.marker()).unwrap();
    wait_for("the helper ends with the marker", || {
        helper.process.try_wait().unwrap().is_some()
    });
}

#[test]
fn traffic_of_others_never_pauses() {
    let helper = Helper::start("carrying\n");
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(2500) {
        assert!(!helper.paused());
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn service_looks_where_the_helper_writes() {
    let supervisor = include_str!("../src/lend/supervisor.rs");
    let directory = UNIT
        .lines()
        .find_map(|line| line.strip_prefix("WorkingDirectory="))
        .unwrap();
    let flag = Path::new(directory).join("own-stream");
    assert!(supervisor.contains(&format!("\"{}\"", flag.display())));
}
