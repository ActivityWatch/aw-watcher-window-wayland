// The generated code will import stuff from wayland_sys
extern crate wayland_sys;
extern crate wayland_client;
extern crate aw_client_rust;
extern crate chrono;
extern crate gethostname;
extern crate getopts;

#[macro_use] extern crate lazy_static;

#[macro_use] extern crate smallvec;

mod wl_client;
mod current_window;
mod idle;
mod singleinstance;

use std::env;
use std::time::Duration;
use std::os::unix::io::AsRawFd;

use mio::{Poll, Token, PollOpt, Ready, Events};
use mio::unix::EventedFd;
use timerfd::{TimerFd, TimerState, SetTimeFlags};

use serde_json::{Map, Value};
use chrono::prelude::*;

fn get_wl_display() -> wayland_client::Display {
    match wayland_client::Display::connect_to_env() {
        Ok(display) => return display,
        Err(e) => println!("Couldn't connect to wayland display by env: {}", e)
    };
    match wayland_client::Display::connect_to_name("wayland-0") {
        Ok(display) => return display,
        Err(e) => println!("Couldn't connect to wayland display by name 'wayland-0': {}", e)
    }
    panic!("Failed to connect to wayland display");
}

fn window_to_event(window: &current_window::Window) -> aw_client_rust::Event {
    let mut data = Map::new();
    data.insert("app".to_string(), Value::String(window.appid.clone()));
    data.insert("title".to_string(), Value::String(window.title.clone()));
    aw_client_rust::Event {
        id: None,
        timestamp: Utc::now(),
        duration: chrono::Duration::milliseconds(0),
        data: data,
    }
}

// Setup some tokens to allow us to identify which event is for which socket.
const STATE_CHANGE: Token = Token(0);
const TIMER: Token = Token(1);

// Startup: how long to wait for aw-server before giving up (aw-qt may start us first).
const SERVER_WAIT_MAX: Duration = Duration::from_secs(60);
const SERVER_WAIT_STEP: Duration = Duration::from_secs(2);
// Upper bound on heartbeats buffered while the server is unreachable.
const QUEUE_MAX: usize = 1000;

/// Retry `f` until it succeeds or `SERVER_WAIT_MAX` has passed, logging each wait.
fn wait_for_server<T, E: std::fmt::Display>(what: &str, mut f: impl FnMut() -> Result<T, E>) -> T {
    let start = std::time::Instant::now();
    loop {
        match f() {
            Ok(v) => return v,
            Err(e) => {
                if start.elapsed() >= SERVER_WAIT_MAX {
                    panic!("Failed to {} after {}s: {}", what, SERVER_WAIT_MAX.as_secs(), e);
                }
                println!("Could not {} ({}), retrying in {}s", what, e, SERVER_WAIT_STEP.as_secs());
                std::thread::sleep(SERVER_WAIT_STEP);
            }
        }
    }
}

/// Sends heartbeats, buffering them in a bounded queue while the server is
/// unreachable and flushing them (oldest first) once it is back.
struct HeartbeatSender {
    client: aw_client_rust::blocking::AwClient,
    queue: std::collections::VecDeque<(String, aw_client_rust::Event)>,
}

impl HeartbeatSender {
    fn new(client: aw_client_rust::blocking::AwClient) -> Self {
        HeartbeatSender { client, queue: std::collections::VecDeque::new() }
    }

    fn send(&mut self, bucket: &str, event: &aw_client_rust::Event) {
        self.queue.push_back((bucket.to_string(), event.clone()));
        while self.queue.len() > QUEUE_MAX {
            self.queue.pop_front();
        }
        // Try each queued event at most once per flush. A failed bucket must keep
        // its own FIFO order without preventing the other bucket from draining.
        let mut blocked = std::collections::HashSet::new();
        for _ in 0..self.queue.len() {
            let (bucket, event) = self.queue.pop_front().unwrap();
            if blocked.contains(&bucket) {
                self.queue.push_back((bucket, event));
                continue;
            }
            match self.client.heartbeat(&bucket, &event, HEARTBEAT_INTERVAL_MARGIN_S) {
                Ok(()) => {}
                Err(err) => {
                    // Keep 404s: a deleted bucket can be restored while we run.
                    // Malformed/unauthorized requests are logged and dropped; retry
                    // timeouts, rate limits, server errors and transport failures.
                    let permanent = err
                        .status()
                        .map(|s| s.is_client_error() && ![404, 408, 429].contains(&s.as_u16()))
                        .unwrap_or(false);
                    if permanent {
                        println!("Dropping rejected heartbeat for {bucket}: {err}");
                        continue;
                    }
                    println!("Failed to send heartbeat for {bucket}: {err}");
                    blocked.insert(bucket.clone());
                    self.queue.push_back((bucket, event));
                }
            }
        }
    }
}

static HEARTBEAT_INTERVAL_MS : u32 = 5000;
static HEARTBEAT_INTERVAL_MARGIN_S : f64 = (HEARTBEAT_INTERVAL_MS + 1000) as f64 / 1000.0;

fn main() {
    let args: Vec<String> = env::args().collect();
    let program = args[0].clone();
    let mut opts = getopts::Options::new();
    opts.optflag("", "testing", "run in testing mode");
    opts.optflag("h", "help", "print this help menu");
    let matches = match opts.parse(&args[1..]) {
        Ok(m) => m,
        Err(f) => panic!("{}", f.to_string()),
    };
    if matches.opt_present("h") {
        let brief = format!("Usage: {} [options]", program);
        print!("{}", opts.usage(&brief));
        return;
    }
    // Always testing mode with "cargo run", enable testing on release build with --testing
    let mut testing = cfg!(debug_assertions);
    if matches.opt_present("testing") {
        testing = true;
    }

    println!("### Setting up display");
    let display = get_wl_display();
    let mut event_queue = display.create_event_queue();
    let attached_display = (*display).clone().attach(event_queue.get_token());

    println!("### Fetching wayland globals");
    let globals = wayland_client::GlobalManager::new(&attached_display);
    event_queue.sync_roundtrip(|_, _| unreachable!())
        .expect("Failed to sync_roundtrip when fetching globals");

    println!("### Setting up toplevel manager");
    current_window::assign_toplevel_manager(&globals);

    println!("### Setting up idle timeout");
    let mut is_idle_active = match idle::assign_ext_idle_notify(&globals, 120000) {
        Ok(_) => true,
        Err(err_str) => {
            eprintln!("{}", err_str);
            false
        }
    };
    if !is_idle_active {
        is_idle_active = match idle::assign_kde_idle_timeout(&globals, 120000) {
            Ok(_) => true,
            Err(err_str) => {
                eprintln!("{}", err_str);
                false
            }
        };
    }
    if !is_idle_active {
        eprintln!("Wayland session does not expose any protocols to handle idle status, this \
                   window manager is most likely not supported")
    }

    println!("### Syncing roundtrip");
    event_queue
        .sync_roundtrip(|_, _| { /* we ignore unfiltered messages */ })
        .expect("event_queue sync_roundtrip failure");

    println!("### Preparing poll fds");
    let poll = Poll::new()
        .expect("Failed to create poll fds");
    let fd = event_queue.get_connection_fd();

    let mut timer = TimerFd::new()
        .expect("Failed to create timer fd");
    let timer_state = TimerState::Periodic {
        current: Duration::from_secs(1),
        interval: Duration::from_millis(HEARTBEAT_INTERVAL_MS as u64)
    };
    let timer_flags = SetTimeFlags::Default;
    timer.set_state(timer_state, timer_flags);

    poll.register(&EventedFd(&fd), STATE_CHANGE, Ready::readable(), PollOpt::empty())
        .expect("Failed to register state_change fd");
    poll.register(&EventedFd(&timer.as_raw_fd()), TIMER, Ready::readable(), PollOpt::empty())
        .expect("Failed to register timer fd");

    println!("### Taking client locks");
    let host = "localhost";
    let port = match testing {
        true => 5666,
        false => 5600
    };
    let _window_lock = singleinstance::get_client_lock(&format!("aw-watcher-window-at-{}-on-{}", host, port)).unwrap();
    let _afk_lock = singleinstance::get_client_lock(&format!("aw-watcher-afk-at-{}-on-{}", host, port)).unwrap();

    println!("### Creating aw-client");
    let client = aw_client_rust::blocking::AwClient::new(host, port, "aw-watcher-wayland")
        .expect("Failed to create a client");
    let hostname = gethostname::gethostname().into_string().unwrap();
    let window_bucket = format!("aw-watcher-window_{}", hostname);
    let afk_bucket = format!("aw-watcher-afk_{}", hostname);
    wait_for_server("create window bucket", || client.create_bucket_simple(&window_bucket, "currentwindow"));
    wait_for_server("create afk bucket", || client.create_bucket_simple(&afk_bucket, "afkstatus"));
    let mut sender = HeartbeatSender::new(client);

    println!("### Watcher is now running");
    let mut events = Events::with_capacity(1);
    let mut prev_window : Option<current_window::Window> = None;
    loop {
        poll.poll(&mut events, None).expect("Failed to poll fds");
        for event in &events {
            match event.token() {
                STATE_CHANGE => {
                    //println!("state change!");
                    event_queue
                        .dispatch(|_, _| { /* we ignore unfiltered messages */ } )
                        .expect("event_queue dispatch failure");

                    if let Some(ref prev_window) = prev_window {
                        let window_event = window_to_event(&prev_window);
                        sender.send(&window_bucket, &window_event);
                    }

                    match current_window::get_focused_window() {
                        Some(current_window) => {
                            let window_event = window_to_event(&current_window);
                            sender.send(&window_bucket, &window_event);
                            prev_window = Some(current_window);
                        },
                        None => {
                            prev_window = None;
                        },
                    }

                    if is_idle_active {
                        let afk_event = idle::get_current_afk_event();
                        sender.send(&afk_bucket, &afk_event);
                    }
                },
                TIMER => {
                    //println!("timer!");
                    timer.read();

                    if let Some(ref prev_window) = prev_window {
                        let window_event = window_to_event(&prev_window);
                        sender.send(&window_bucket, &window_event);
                    }

                    if is_idle_active {
                        let afk_event = idle::get_current_afk_event();
                        sender.send(&afk_bucket, &afk_event);
                    }
                },
                _ => panic!("Invalid token!")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    // Consume complete requests before responding: closing with unread request bytes
    // can turn the intended HTTP status into a connection reset on the client.
    fn fake_server(responses: Vec<(&'static str, u16)>)
        -> (aw_client_rust::blocking::AwClient, std::thread::JoinHandle<Vec<Value>>)
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let mut events = Vec::new();
            for (bucket, status) in responses {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(std::time::Instant::now() < deadline, "missing heartbeat for {}", bucket);
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(e) => panic!("accept: {}", e),
                    }
                };
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                // Older clients used a double leading slash; accept either so
                // replaying this test with the old lock isolates status handling.
                let request: Vec<_> = line.split_whitespace().collect();
                assert_eq!(request[0], "POST");
                assert_eq!(request[1].trim_start_matches('/'), format!("api/0/buckets/{}/heartbeat?pulsetime=6", bucket));
                let mut length = None;
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" { break; }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
                let mut body = vec![0; length.expect("request content-length")];
                reader.read_exact(&mut body).unwrap();
                events.push(serde_json::from_slice(&body).unwrap());
                write!(stream, "HTTP/1.1 {} Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", status).unwrap();
            }
            events
        });
        let client = aw_client_rust::blocking::AwClient::new("127.0.0.1", port, "test").unwrap();
        (client, server)
    }

    fn test_event() -> aw_client_rust::Event {
        window_to_event(&current_window::Window { appid: "firefox".into(), title: "t".into() })
    }

    #[test]
    fn client_reports_rejected_heartbeat_status() {
        let (client, server) = fake_server(vec![("window", 404)]);
        let err = client.heartbeat("window", &test_event(), HEARTBEAT_INTERVAL_MARGIN_S).unwrap_err();
        assert_eq!(err.status().unwrap().as_u16(), 404);
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn retryable_errors_preserve_events_without_blocking_other_buckets() {
        for status in [404, 408, 429, 500] {
            let (client, server) = fake_server(vec![
                ("window", status),
                ("window", status),
                ("window", status), ("afk", 200),
                ("window", 200), ("window", 200), ("afk", 200),
            ]);
            let mut sender = HeartbeatSender::new(client);
            let first = test_event();
            sender.send("window", &first);
            assert_eq!(sender.queue.len(), 1, "status {} lost the event", status);
            let mut next = first.clone();
            next.data.insert("title".into(), Value::String("next".into()));
            sender.send("window", &next);
            assert_eq!(sender.queue.len(), 2, "later events must wait behind their failed bucket");
            sender.send("afk", &first);
            assert_eq!(sender.queue.len(), 2, "the healthy bucket must drain independently");
            assert_eq!(sender.queue.front().unwrap().0, "window");
            sender.send("afk", &next);
            assert!(sender.queue.is_empty());
            let requests = server.join().unwrap();
            assert_eq!(requests[4]["data"], serde_json::to_value(&first.data).unwrap());
            assert_eq!(requests[5]["data"], serde_json::to_value(&next.data).unwrap());
        }
    }

    #[test]
    fn malformed_heartbeat_does_not_block_later_events() {
        let (client, server) = fake_server(vec![("window", 400), ("window", 200)]);
        let mut sender = HeartbeatSender::new(client);
        sender.send("window", &test_event());
        assert!(sender.queue.is_empty());
        sender.send("window", &test_event());
        assert!(sender.queue.is_empty());
        assert_eq!(server.join().unwrap().len(), 2);
    }
}
