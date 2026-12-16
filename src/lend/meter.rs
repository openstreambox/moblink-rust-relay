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
    last_sent: Option<(Instant, u64)>,
    last_reply: Option<(Instant, u64)>,
    unanswered_since: Option<Instant>,
    connected_since: Option<u64>,
    carrying_since: Option<u64>,
    state: Option<LinkState>,
}

impl Meter {
    /// The relay is gone, the next one counts from zero.
    pub fn relay_replaced(&mut self) {
        self.finished = add(self.finished, self.current);
        self.current = Traffic::default();
    }

    pub fn update(&mut self, now: Instant, unix: u64, traffic: Traffic, login: Login) {
        let sent = traffic.up_packets > self.current.up_packets;
        let replied = traffic.down_packets > self.current.down_packets;
        self.current = traffic;
        if replied {
            self.last_reply = Some((now, unix));
            self.unanswered_since = None;
        }
        if sent {
            self.last_sent = Some((now, unix));
            if !replied {
                self.unanswered_since.get_or_insert(now);
            }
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
        if state >= LinkState::Connected {
            self.connected_since.get_or_insert(unix);
        } else {
            self.connected_since = None;
        }
        if state == LinkState::Carrying {
            self.carrying_since.get_or_insert(unix);
        } else {
            self.carrying_since = None;
        }
    }

    fn judge(&self, now: Instant, login: Login) -> LinkState {
        let recent =
            |at: Option<(Instant, u64)>| at.is_some_and(|(at, _)| now.duration_since(at) < WINDOW);
        if !login.connected {
            return match login.refused {
                Some(at) if now.duration_since(at) < REFUSAL => LinkState::WrongPassword,
                _ => LinkState::Connecting,
            };
        }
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

    pub fn link(&self, stream: SocketAddrV4) -> Link {
        let total = self.total();
        let (up_kbps, down_kbps) = self.rates();
        Link {
            stream,
            state: self.state(),
            connected_since: self.connected_since,
            carrying_since: self.carrying_since,
            last_sent: self.last_sent.map(|(_, unix)| unix),
            last_reply: self.last_reply.map(|(_, unix)| unix),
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

    struct Clock {
        start: Instant,
        second: u64,
        traffic: Traffic,
        meter: Meter,
        login: Login,
    }

    impl Clock {
        fn new() -> Self {
            Self {
                start: Instant::now(),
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
                    1000 + self.second,
                    self.traffic,
                    self.login,
                );
            }
            self.meter.state()
        }

        fn link(&self) -> Link {
            self.meter.link("192.0.2.10:7777".parse().unwrap())
        }
    }

    #[test]
    fn connected_is_not_proof_of_traffic() {
        let mut clock = Clock::new();
        assert_eq!(clock.run(5, 0, 0), LinkState::Connected);
        assert_eq!(clock.link().last_reply, None);
        // 5 Mbit/s into nowhere is no-reply, never carrying
        assert_eq!(clock.run(10, 5000, 0), LinkState::Connected);
        assert_eq!(clock.run(1, 5000, 0), LinkState::NoReply);
        assert_eq!(clock.link().last_reply, None);
        assert_eq!(clock.link().carrying_since, None);
        assert_eq!(clock.run(1, 5000, 20), LinkState::Carrying);
        assert_eq!(clock.link().last_reply, Some(1017));
        assert_eq!(clock.link().carrying_since, Some(1017));
    }

    #[test]
    fn standby_then_carrying_then_the_replies_stop() {
        let mut clock = Clock::new();
        assert_eq!(clock.run(20, 12, 12), LinkState::Standby);
        assert_eq!(clock.run(1, 2000, 40), LinkState::Standby);
        assert_eq!(clock.run(1, 2000, 40), LinkState::Carrying);
        // Between the two thresholds it stays what it was
        assert_eq!(clock.run(30, 220, 40), LinkState::Carrying);
        assert_eq!(clock.run(12, 150, 40), LinkState::Standby);
        assert_eq!(clock.run(12, 220, 40), LinkState::Standby);
        assert_eq!(clock.run(20, 2000, 40), LinkState::Carrying);
        assert_eq!(clock.link().up_kbps, 2000);
        assert_eq!(clock.run(9, 2000, 0), LinkState::Carrying);
        assert_eq!(clock.run(2, 2000, 0), LinkState::NoReply);
        assert_eq!(clock.link().carrying_since, None);
        // The stream ends
        assert_eq!(clock.run(20, 0, 0), LinkState::Connected);
        assert_eq!(clock.link().up_kbps, 0);
    }

    #[test]
    fn counts_go_on_with_the_next_relay() {
        let mut clock = Clock::new();
        clock.run(10, 800, 80);
        clock.meter.relay_replaced();
        clock.traffic = Traffic::default();
        clock.login.connected = false;
        assert_eq!(clock.run(1, 0, 0), LinkState::Connecting);
        assert_eq!(clock.link().connected_since, None);
        clock.login.connected = true;
        clock.run(10, 800, 80);
        assert_eq!(clock.link().up_bytes, 20 * 100_000);
        assert_eq!(clock.link().down_bytes, 20 * 10_000);
    }

    #[test]
    fn a_refusal_is_remembered_between_retries() {
        let mut clock = Clock::new();
        clock.login = Login {
            connected: false,
            refused: Some(clock.start),
        };
        assert_eq!(clock.run(59, 0, 0), LinkState::WrongPassword);
        assert_eq!(clock.run(1, 0, 0), LinkState::Connecting);
        clock.login.connected = true;
        clock.login.refused = Some(clock.start + Duration::from_secs(60));
        assert_eq!(clock.run(1, 0, 0), LinkState::Connected);
    }
}
