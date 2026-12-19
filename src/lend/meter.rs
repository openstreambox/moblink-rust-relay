use std::collections::VecDeque;
use std::net::SocketAddrV4;
use std::time::Duration;

use tokio::time::Instant;

use super::status::{Link, LinkState};
use crate::relay::Traffic;

const WINDOW: Duration = Duration::from_secs(10);
/// Retries come every 5 to 15 s, so a refusal is repeated well within this.
const REFUSAL: Duration = Duration::from_secs(60);
/// Keepalives on an unused path stay far below, video far above.
const CARRYING_FROM: u64 = 250;
const CARRYING_UNTIL: u64 = 200;

/// Unix times of instants. When the system clock is set, the times of earlier
/// events move with it, so the time since then stays right.
pub struct Clock {
    at: Instant,
    unix: Duration,
}

impl Clock {
    pub fn new(now: Instant, unix: Duration) -> Self {
        Self { at: now, unix }
    }

    /// Small differences are left alone, or the times would flicker by a
    /// second.
    pub fn follow(&mut self, now: Instant, unix: Duration) {
        let expected = self.unix + now.duration_since(self.at);
        if expected.abs_diff(unix) > Duration::from_secs(1) {
            *self = Self::new(now, unix);
        }
    }

    fn unix(&self, at: Instant) -> u64 {
        let unix = match self.at.checked_duration_since(at) {
            Some(before) => self.unix.saturating_sub(before),
            None => self.unix + at.duration_since(self.at),
        };
        unix.as_secs()
    }
}

/// Login to the stream, as the relay reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Login {
    pub connected: bool,
    pub refused: Option<Instant>,
}

/// Judges one modem and stream by what really went through. Outlives the relay
/// between them, so the counts go on when that is replaced.
#[derive(Default)]
pub struct Meter {
    finished: Traffic,
    current: Traffic,
    samples: VecDeque<(Instant, Traffic)>,
    last_sent: Option<Instant>,
    last_reply: Option<Instant>,
    unanswered_since: Option<Instant>,
    connected_since: Option<Instant>,
    carrying_since: Option<Instant>,
    state: Option<LinkState>,
}

impl Meter {
    /// The relay is gone, the next one counts from zero.
    pub fn relay_replaced(&mut self) {
        self.finished = add(self.finished, self.current);
        self.current = Traffic::default();
        self.logged_out();
    }

    /// What went through before says nothing about the next login.
    fn logged_out(&mut self) {
        self.samples.clear();
        self.unanswered_since = None;
        self.connected_since = None;
        self.carrying_since = None;
    }

    pub fn update(&mut self, now: Instant, traffic: Traffic, login: Login) {
        let sent = traffic.up_packets > self.current.up_packets;
        let replied = traffic.down_packets > self.current.down_packets;
        self.current = traffic;
        if login.connected {
            self.connected_since.get_or_insert(now);
        } else {
            self.logged_out();
        }
        if replied {
            self.last_reply = Some(now);
            self.unanswered_since = None;
        }
        if sent {
            let paused = self
                .last_sent
                .is_none_or(|at| now.duration_since(at) >= WINDOW);
            if !replied && (paused || self.unanswered_since.is_none()) {
                self.unanswered_since = Some(now);
            }
            self.last_sent = Some(now);
        }
        self.samples.push_back((now, self.total()));
        while self
            .samples
            .get(1)
            .is_some_and(|(at, _)| now.duration_since(*at) >= WINDOW)
        {
            self.samples.pop_front();
        }
        let state = self.judge(now, login);
        self.state = Some(state);
        if state == LinkState::Carrying {
            self.carrying_since.get_or_insert(now);
        } else {
            self.carrying_since = None;
        }
    }

    fn judge(&self, now: Instant, login: Login) -> LinkState {
        let Some(login_at) = self.connected_since else {
            return match login.refused {
                Some(at) if now.duration_since(at) < REFUSAL => LinkState::WrongPassword,
                _ => LinkState::Connecting,
            };
        };
        let recent = |at: Option<Instant>| {
            at.is_some_and(|at| at >= login_at && now.duration_since(at) < WINDOW)
        };
        if !recent(self.last_sent) {
            return LinkState::Connected;
        }
        if recent(self.last_reply) {
            let threshold = if self.carrying_since.is_some() {
                CARRYING_UNTIL
            } else {
                CARRYING_FROM
            };
            return if self.rates().0 >= threshold {
                LinkState::Carrying
            } else {
                LinkState::Standby
            };
        }
        match self.unanswered_since {
            Some(since) if now.duration_since(since) >= WINDOW => LinkState::NoReply,
            _ => LinkState::Connected,
        }
    }

    pub fn state(&self) -> LinkState {
        self.state.unwrap_or(LinkState::Connecting)
    }

    pub fn link(&self, stream: SocketAddrV4, clock: &Clock) -> Link {
        let unix = |at: Option<Instant>| at.map(|at| clock.unix(at));
        let total = self.total();
        let (up_kbps, down_kbps) = self.rates();
        Link {
            stream,
            state: self.state(),
            connected_since: unix(self.connected_since),
            carrying_since: unix(self.carrying_since),
            last_sent: unix(self.last_sent),
            last_reply: unix(self.last_reply),
            up_kbps,
            down_kbps,
            up_bytes: total.up_bytes,
            down_bytes: total.down_bytes,
        }
    }

    fn total(&self) -> Traffic {
        add(self.finished, self.current)
    }

    /// Averages over the window. A shorter history counts as silence before.
    fn rates(&self) -> (u64, u64) {
        let (Some((start, first)), Some((end, last))) = (self.samples.front(), self.samples.back())
        else {
            return (0, 0);
        };
        let time = end.duration_since(*start).max(WINDOW).as_millis() as u64;
        (
            (last.up_bytes - first.up_bytes) * 8 / time,
            (last.down_bytes - first.down_bytes) * 8 / time,
        )
    }
}

fn add(a: Traffic, b: Traffic) -> Traffic {
    Traffic {
        up_packets: a.up_packets + b.up_packets,
        up_bytes: a.up_bytes + b.up_bytes,
        down_packets: a.down_packets + b.down_packets,
        down_bytes: a.down_bytes + b.down_bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Run {
        start: Instant,
        clock: Clock,
        second: u64,
        traffic: Traffic,
        meter: Meter,
        login: Login,
    }

    impl Run {
        fn new() -> Self {
            let start = Instant::now();
            Self {
                start,
                clock: Clock::new(start, Duration::from_secs(1000)),
                second: 0,
                traffic: Traffic::default(),
                meter: Meter::default(),
                login: Login {
                    connected: true,
                    refused: None,
                },
            }
        }

        /// Seconds with the given rates, returns the state at the end.
        fn run(&mut self, seconds: u64, up_kbps: u64, down_kbps: u64) -> LinkState {
            for _ in 0..seconds {
                self.second += 1;
                self.traffic.up_bytes += up_kbps * 125;
                self.traffic.up_packets += u64::from(up_kbps > 0);
                self.traffic.down_bytes += down_kbps * 125;
                self.traffic.down_packets += u64::from(down_kbps > 0);
                self.meter.update(
                    self.start + Duration::from_secs(self.second),
                    self.traffic,
                    self.login,
                );
            }
            self.meter.state()
        }

        fn link(&self) -> Link {
            self.meter
                .link("192.0.2.10:7777".parse().unwrap(), &self.clock)
        }
    }

    #[test]
    fn connected_is_not_proof_of_traffic() {
        let mut run = Run::new();
        assert_eq!(run.run(5, 0, 0), LinkState::Connected);
        assert_eq!(run.link().last_reply, None);
        // 5 Mbit/s into nowhere is no-reply, never carrying
        assert_eq!(run.run(10, 5000, 0), LinkState::Connected);
        assert_eq!(run.run(1, 5000, 0), LinkState::NoReply);
        assert_eq!(run.link().last_reply, None);
        assert_eq!(run.link().carrying_since, None);
        assert_eq!(run.run(1, 5000, 20), LinkState::Carrying);
        assert_eq!(run.link().last_reply, Some(1017));
        assert_eq!(run.link().carrying_since, Some(1017));
    }

    #[test]
    fn standby_then_carrying_then_the_replies_stop() {
        let mut run = Run::new();
        assert_eq!(run.run(20, 12, 12), LinkState::Standby);
        assert_eq!(run.run(1, 2000, 40), LinkState::Standby);
        assert_eq!(run.run(1, 2000, 40), LinkState::Carrying);
        // Between the two thresholds it stays what it was
        assert_eq!(run.run(30, 220, 40), LinkState::Carrying);
        assert_eq!(run.run(12, 150, 40), LinkState::Standby);
        assert_eq!(run.run(12, 220, 40), LinkState::Standby);
        assert_eq!(run.run(20, 2000, 40), LinkState::Carrying);
        assert_eq!(run.link().up_kbps, 2000);
        assert_eq!(run.run(9, 2000, 0), LinkState::Carrying);
        assert_eq!(run.run(2, 2000, 0), LinkState::NoReply);
        assert_eq!(run.link().carrying_since, None);
        // The stream ends
        assert_eq!(run.run(20, 0, 0), LinkState::Connected);
        assert_eq!(run.link().up_kbps, 0);
    }

    #[test]
    fn every_login_and_every_start_gets_its_ten_seconds() {
        let mut run = Run::new();
        assert_eq!(run.run(11, 2000, 0), LinkState::NoReply);
        run.login.connected = false;
        assert_eq!(run.run(1, 0, 0), LinkState::Connecting);
        run.login.connected = true;
        assert_eq!(run.run(10, 2000, 0), LinkState::Connected);
        assert_eq!(run.run(1, 2000, 0), LinkState::NoReply);
        run.meter.relay_replaced();
        run.traffic = Traffic::default();
        assert_eq!(run.run(10, 2000, 0), LinkState::Connected);
        assert_eq!(run.run(1, 2000, 0), LinkState::NoReply);
        // The stream ends and starts again later.
        assert_eq!(run.run(10, 0, 0), LinkState::Connected);
        assert_eq!(run.run(10, 2000, 0), LinkState::Connected);
        assert_eq!(run.run(1, 2000, 0), LinkState::NoReply);
    }

    #[test]
    fn counts_go_on_with_the_next_relay() {
        let mut run = Run::new();
        run.run(10, 800, 80);
        run.meter.relay_replaced();
        run.traffic = Traffic::default();
        run.login.connected = false;
        assert_eq!(run.run(1, 0, 0), LinkState::Connecting);
        assert_eq!(run.link().connected_since, None);
        run.login.connected = true;
        run.run(10, 800, 80);
        assert_eq!(run.link().up_bytes, 20 * 100_000);
        assert_eq!(run.link().down_bytes, 20 * 10_000);
    }

    #[test]
    fn a_refusal_is_remembered_between_retries() {
        let mut run = Run::new();
        run.login = Login {
            connected: false,
            refused: Some(run.start),
        };
        assert_eq!(run.run(59, 0, 0), LinkState::WrongPassword);
        assert_eq!(run.run(1, 0, 0), LinkState::Connecting);
        run.login.connected = true;
        run.login.refused = Some(run.start + Duration::from_secs(60));
        assert_eq!(run.run(1, 0, 0), LinkState::Connected);
    }

    #[test]
    fn the_next_login_is_judged_by_its_own_traffic() {
        let mut run = Run::new();
        assert_eq!(run.run(20, 2000, 40), LinkState::Carrying);
        // The next relay is logged in before anything went through it.
        run.meter.relay_replaced();
        run.traffic = Traffic::default();
        assert_eq!(run.run(1, 0, 0), LinkState::Connected);
        assert_eq!(run.link().carrying_since, None);
        assert_eq!(run.link().connected_since, Some(1021));
        assert_eq!(run.link().up_kbps, 0);
        assert_eq!(run.run(1, 12, 12), LinkState::Standby);
        assert_eq!(run.run(20, 2000, 40), LinkState::Carrying);
        // The same for a relay that logs in again
        run.login.connected = false;
        assert_eq!(run.run(1, 0, 0), LinkState::Connecting);
        assert_eq!(run.link().last_reply, Some(1042));
        run.login.connected = true;
        assert_eq!(run.run(1, 0, 0), LinkState::Connected);
        assert_eq!(run.link().up_kbps, 0);
    }

    #[test]
    fn times_move_with_a_clock_that_is_set() {
        let mut run = Run::new();
        run.run(20, 2000, 40);
        let now = run.start + Duration::from_secs(20);
        assert_eq!(run.link().last_reply, Some(1020));
        // Set back by 900 s: 0 s ago is still 0 s ago.
        run.clock.follow(now, Duration::from_millis(120_300));
        assert_eq!(run.link().last_reply, Some(120));
        assert_eq!(run.link().connected_since, Some(101));
        // A little off is no reason to change anything.
        run.clock.follow(now, Duration::from_millis(119_500));
        assert_eq!(run.link().last_reply, Some(120));
        run.clock.follow(now, Duration::from_secs(5000));
        assert_eq!(run.link().last_reply, Some(5000));
        assert_eq!(run.clock.unix(now + Duration::from_secs(7)), 5007);
    }
}
