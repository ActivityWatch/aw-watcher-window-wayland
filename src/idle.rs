use super::wl_client as wl_client;
use std::sync::Mutex;
use serde_json::{Map, Value};

use chrono::prelude::*;
use chrono::{DateTime, Duration};

use aw_client_rust::Event as AwEvent;

use wayland_client::protocol::wl_seat::WlSeat;

/// Between the end of one state and the start of the next, as in aw-watcher-afk. With two
/// events at the same time, a server can't tell which one is the last: aw-server-rust of
/// v0.13.2 overwrites the finished one with the next heartbeat.
const STATE_GAP_MS: i64 = 1;

struct AfkState {
    is_afk: bool,
    state_start: DateTime<Utc>,
    timeout: Duration,
    /// When the watcher last ran, to notice that the computer slept.
    last_seen: DateTime<Utc>,
    /// Events that complete a change of state and still have to be sent, oldest first.
    pending: Vec<AwEvent>,
}

lazy_static! {
    static ref AFK_STATE_LOCKED: Mutex<AfkState> =
        Mutex::new(AfkState::new(Utc::now(), 0 /* gets set in init_afk_state */));
}

impl AfkState {
    fn new(now: DateTime<Utc>, timeout_ms: u32) -> Self {
        AfkState {
            is_afk: false,
            state_start: now,
            timeout: Duration::milliseconds(timeout_ms as i64),
            last_seen: now,
            pending: Vec::new(),
        }
    }

    /// Has to come first whenever the watcher runs. After a sleep, the last input can't be
    /// dated back to before the computer woke up: the compositor's timer may stand still
    /// during sleep, and what happened then is not known.
    fn notice_sleep(&mut self, now: DateTime<Utc>) {
        if now - self.last_seen > self.timeout {
            self.state_start = now;
        }
        self.last_seen = now;
    }

    /// The latest time at which the user is known to have been active. The compositor
    /// only tells us about the lack of input once the whole timeout has passed.
    fn last_guaranteed_activity(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        std::cmp::max(now - self.timeout, self.state_start)
    }

    /// Ends the current state and starts the other one where it ended, so that no time
    /// is left between the two.
    fn set_afk(&mut self, afk: bool, now: DateTime<Utc>) {
        self.notice_sleep(now);
        if afk == self.is_afk {
            return;
        }
        if afk {
            let last_activity = self.last_guaranteed_activity(now);
            self.pending.push(afk_event(false, last_activity, last_activity));
            self.state_start = last_activity + Duration::milliseconds(STATE_GAP_MS);
            self.pending.push(afk_event(true, self.state_start, std::cmp::max(now, self.state_start)));
        } else {
            self.pending.push(afk_event(true, now, now));
            self.state_start = now + Duration::milliseconds(STATE_GAP_MS);
        }
        self.is_afk = afk;
    }

    /// The events to send now: what completes earlier changes of state, then a
    /// heartbeat for the current state.
    fn take_events(&mut self, now: DateTime<Utc>) -> Vec<AwEvent> {
        self.notice_sleep(now);
        let mut events = std::mem::take(&mut self.pending);
        // A heartbeat covers only the moment it is about, not everything since
        // state_start: while the computer sleeps, nobody knows.
        let timestamp = if self.is_afk { std::cmp::max(now, self.state_start) } else { self.last_guaranteed_activity(now) };
        events.push(afk_event(self.is_afk, timestamp, timestamp));
        events
    }
}

fn afk_event(is_afk: bool, start: DateTime<Utc>, end: DateTime<Utc>) -> AwEvent {
    let status = if is_afk { "afk" } else { "not-afk" };
    let mut data = Map::new();
    data.insert("status".to_string(), Value::String(status.to_string()));
    AwEvent {
        id: None,
        timestamp: start,
        duration: end - start,
        data,
    }
}

fn init_afk_state(timeout_ms: u32) {
    *AFK_STATE_LOCKED.lock().expect("Unable to lock") = AfkState::new(Utc::now(), timeout_ms);
}

fn set_afk_state(afk: bool) {
    AFK_STATE_LOCKED.lock().expect("Unable to lock").set_afk(afk, Utc::now());
}

pub fn is_currently_afk() -> bool {
    AFK_STATE_LOCKED.lock().expect("Unable to take lock").is_afk
}

/// The AFK events to send now, oldest first.
pub fn take_afk_events() -> Vec<AwEvent> {
    AFK_STATE_LOCKED.lock().expect("Unable to lock").take_events(Utc::now())
}

pub fn assign_kde_idle_timeout(globals: &wayland_client::GlobalManager,
                           timeout_ms: u32) -> Result<(), String> {
    use wl_client::kde_idle::org_kde_kwin_idle::OrgKdeKwinIdle as KdeIdle;
    use wl_client::kde_idle::org_kde_kwin_idle_timeout::Event as KdeTimeoutEvent;

    init_afk_state(timeout_ms);
    let seat = globals.instantiate_exact::<WlSeat>(1)
        .map_err(|_|
            String::from("Wayland session does not expose a WlSeat object, \
                         this window manager is most likely not supported")
        )?;
    let idle = globals.instantiate_exact::<KdeIdle>(1)
        .map_err(|_|
            String::from("Wayland session does not expose a KdeIdle object, this \
                         window manager is most likely not supported")
        )?;
    let idle_timeout = idle.get_idle_timeout(&seat, timeout_ms);
    idle_timeout.assign_mono(|_idle_timeout, event| {
        match event {
            KdeTimeoutEvent::Idle => {
                println!("idle");
                set_afk_state(true);
            },
            KdeTimeoutEvent::Resumed => {
                println!("resumed");
                set_afk_state(false);
            },
            _ => panic!("Got unexpected timeout event"),
        }
    });
    Ok(())
}

pub fn assign_ext_idle_notify(globals: &wayland_client::GlobalManager,
                           timeout_ms: u32) -> Result<(), String> {
    use wl_client::ext_idle::ext_idle_notifier_v1::ExtIdleNotifierV1 as IdleNotifier;
    use wl_client::ext_idle::ext_idle_notification_v1::Event as Event;

    init_afk_state(timeout_ms);
    let seat = globals.instantiate_exact::<WlSeat>(1)
        .map_err(|_|
            String::from("Wayland session does not expose a WlSeat object, \
                         this window manager is most likely not supported")
        )?;
    let idle = globals.instantiate_exact::<IdleNotifier>(1)
        .map_err(|_|
            String::from("Wayland session does not expose a ExtIdleNotifier object, this \
                         window manager is most likely not supported")
        )?;
    let idle_timeout = idle.get_idle_notification(timeout_ms, &seat);
    idle_timeout.assign_mono(|_idle_timeout, event| {
        match event {
            Event::Idled => {
                println!("idle");
                set_afk_state(true);
            },
            Event::Resumed => {
                println!("resumed");
                set_afk_state(false);
            },
            _ => panic!("Got unexpected timeout event"),
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMEOUT_S: i64 = 120;
    const PULSETIME_S: i64 = 6;

    fn start() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap()
    }

    fn at(s: i64) -> DateTime<Utc> {
        start() + Duration::seconds(s)
    }

    /// Joins events as the server does with heartbeats: (status, start, end) in ms.
    fn record(bucket: &mut Vec<(String, i64, i64)>, events: Vec<AwEvent>) {
        for e in events {
            let status = e.data["status"].as_str().unwrap().to_string();
            let from = (e.timestamp - start()).num_milliseconds();
            let to = from + e.duration.num_milliseconds();
            match bucket.last_mut() {
                Some(l) if l.0 == status && from >= l.1 && from <= l.2 + PULSETIME_S * 1000 => {
                    l.2 = std::cmp::max(l.2, to)
                }
                _ => bucket.push((status, from, to)),
            }
        }
    }

    /// Runs the watcher from `from` to `to` with a heartbeat every 5 seconds.
    fn run(s: &mut AfkState, bucket: &mut Vec<(String, i64, i64)>, from: i64, to: i64) {
        for t in (from..to).step_by(5) {
            record(bucket, s.take_events(at(t)));
        }
    }

    fn row(status: &str, from: i64, to: i64) -> (String, i64, i64) {
        (status.to_string(), from, to)
    }

    #[test]
    fn afk_starts_at_the_last_input_and_ends_at_the_next() {
        let mut s = AfkState::new(start(), TIMEOUT_S as u32 * 1000);
        let mut bucket = Vec::new();
        // Last input at 303 s, back at 1002 s, between two heartbeats both times.
        run(&mut s, &mut bucket, 0, 423);
        s.set_afk(true, at(423));
        run(&mut s, &mut bucket, 423, 1002);
        s.set_afk(false, at(1002));
        run(&mut s, &mut bucket, 1002, 1300);
        assert_eq!(bucket[0], row("not-afk", 0, 303_000));
        assert_eq!(bucket[1], row("afk", 303_001, 1_002_000));
        assert_eq!((bucket[2].0.as_str(), bucket[2].1), ("not-afk", 1_002_001));
        assert_eq!(bucket.len(), 3);
    }

    #[test]
    fn a_single_key_press_between_two_absences() {
        let mut s = AfkState::new(start(), TIMEOUT_S as u32 * 1000);
        let mut bucket = Vec::new();
        run(&mut s, &mut bucket, 0, 120);
        s.set_afk(true, at(120));
        run(&mut s, &mut bucket, 120, 600);
        s.set_afk(false, at(600));
        run(&mut s, &mut bucket, 600, 720);
        s.set_afk(true, at(720));
        run(&mut s, &mut bucket, 720, 901);
        assert_eq!(
            bucket,
            vec![
                row("not-afk", 0, 0),
                row("afk", 1, 600_000),
                row("not-afk", 600_001, 600_001),
                row("afk", 600_002, 900_000),
            ]
        );
    }

    #[test]
    fn both_changes_before_the_next_heartbeat_are_kept() {
        let mut s = AfkState::new(start(), TIMEOUT_S as u32 * 1000);
        let mut bucket = Vec::new();
        run(&mut s, &mut bucket, 0, 200);
        s.set_afk(true, at(200));
        s.set_afk(false, at(201));
        record(&mut bucket, s.take_events(at(202)));
        assert_eq!(
            bucket,
            vec![
                row("not-afk", 0, 80_000),
                row("afk", 80_001, 201_000),
                row("not-afk", 201_001, 201_001),
            ]
        );
    }

    #[test]
    fn sleep_is_not_recorded_as_either() {
        let mut s = AfkState::new(start(), TIMEOUT_S as u32 * 1000);
        let mut bucket = Vec::new();
        run(&mut s, &mut bucket, 0, 301);
        // The computer sleeps from 300 s to 5000 s, then a key is pressed.
        run(&mut s, &mut bucket, 5000, 5301);
        assert_eq!(bucket, vec![row("not-afk", 0, 180_000), row("not-afk", 5_000_000, 5_180_000)]);
    }

    #[test]
    fn afk_does_not_start_during_sleep() {
        let mut s = AfkState::new(start(), TIMEOUT_S as u32 * 1000);
        let mut bucket = Vec::new();
        // Last input at 280 s, asleep from 300 s to 5000 s, and nobody is there after that.
        // The compositor's timer stood still, so it reports idleness only at 5100 s.
        run(&mut s, &mut bucket, 0, 301);
        run(&mut s, &mut bucket, 5000, 5100);
        s.set_afk(true, at(5100));
        run(&mut s, &mut bucket, 5100, 5301);
        assert_eq!(
            bucket,
            vec![
                row("not-afk", 0, 180_000),
                row("not-afk", 5_000_000, 5_000_000),
                row("afk", 5_000_001, 5_300_000),
            ]
        );
    }

    #[test]
    fn the_first_thing_after_sleep_can_be_the_report_of_idleness() {
        let mut s = AfkState::new(start(), TIMEOUT_S as u32 * 1000);
        let mut bucket = Vec::new();
        run(&mut s, &mut bucket, 0, 301);
        s.set_afk(true, at(5000));
        run(&mut s, &mut bucket, 5000, 5101);
        assert_eq!(bucket[0], row("not-afk", 0, 180_000));
        assert_eq!(bucket.last().unwrap(), &row("afk", 5_000_001, 5_100_000));
        assert_eq!(bucket.len(), 3);
    }
}
