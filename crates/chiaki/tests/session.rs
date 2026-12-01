// SPDX-License-Identifier: AGPL-3.0-only
//! Lifecycle checks against loopback, where no console answers: these
//! exercise start / stop / join / fini and the callbacks, not the protocol.

use std::net::{TcpListener, UdpSocket};
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

use chiaki::regist::{self, RegistError, RegistRequest, RegisteredHost};
use chiaki::session::{Codec, Event, Handler, Session, SessionConfig, VideoProfile};
use chiaki::{Log, sys};

fn fake_registration() -> RegisteredHost {
    let mut regist_key = [0u8; 16];
    regist_key[..8].copy_from_slice(b"01234567");
    RegisteredHost {
        target: sys::CHIAKI_TARGET_PS5_1,
        server_mac: [0x02, 0, 0, 0, 0, 1],
        server_nickname: "fake".into(),
        regist_key,
        rp_key_type: 0,
        rp_key: [7; 16],
        console_pin: 0,
    }
}

fn config() -> SessionConfig {
    let video = VideoProfile::preset(720, 30, Codec::H264).unwrap();
    SessionConfig::new("127.0.0.1", fake_registration(), video)
}

struct Events(Sender<Event>);

impl Handler for Events {
    fn event(&mut self, event: Event) {
        let _ = self.0.send(event);
    }
}

#[test]
fn session_without_console_quits_with_error() {
    let log = Arc::new(Log::new());
    let (tx, rx) = mpsc::channel();
    let mut session = Session::new(&config(), log, Box::new(Events(tx))).unwrap();
    session.start().unwrap();
    let quit = loop {
        match rx
            .recv_timeout(Duration::from_secs(15))
            .expect("no Quit event")
        {
            Event::Quit { reason, .. } => break reason,
            _ => continue,
        }
    };
    assert!(quit.is_error(), "unexpected quit reason: {quit}");
    drop(session);
}

#[test]
fn session_stopped_right_after_start() {
    let log = Arc::new(Log::new());
    let (tx, rx) = mpsc::channel();
    let mut session = Session::new(&config(), log, Box::new(Events(tx))).unwrap();
    session.start().unwrap();
    session.stop();
    drop(session); // joins
    let events: Vec<_> = rx.try_iter().collect();
    assert!(
        matches!(events.last(), Some(Event::Quit { .. })),
        "{events:?}"
    );
}

#[test]
fn session_dropped_unstarted() {
    let (tx, _rx) = mpsc::channel();
    drop(Session::new(&config(), Arc::new(Log::new()), Box::new(Events(tx))).unwrap());
}

#[test]
fn bad_host_is_rejected() {
    let mut config = config();
    config.host = "no-such-host.invalid".into();
    let (tx, _rx) = mpsc::channel();
    assert!(Session::new(&config, Arc::new(Log::new()), Box::new(Events(tx))).is_err());
}

#[test]
fn regist_without_console_fails() {
    let request = RegistRequest {
        host: "127.0.0.1".into(),
        ps5: true,
        psn_account_id: [1, 2, 3, 4, 5, 6, 7, 8],
        pin: 12345678,
    };
    let log = Arc::new(Log::new());
    for timeout in [Duration::from_millis(200), Duration::from_secs(10)] {
        let t0 = Instant::now();
        let err = regist::register(&request, log.clone(), timeout).unwrap_err();
        assert!(
            matches!(err, RegistError::Failed | RegistError::TimedOut),
            "{err}"
        );
        assert!(t0.elapsed() < timeout + Duration::from_secs(5));
    }
}

/// Port the session request (TCP) and the regist search (UDP) go to.
const RP_PORT: u16 = 9295;

#[test]
fn session_stop_interrupts_pending_request() {
    // Accepts the TCP connection and never answers, so the session thread
    // sits waiting for the HTTP response until stopped.
    let Ok(listener) = TcpListener::bind(("127.0.0.1", RP_PORT)) else {
        eprintln!("skipped: port {RP_PORT}/tcp in use");
        return;
    };
    let (tx, rx) = mpsc::channel();
    let mut session = Session::new(&config(), Arc::new(Log::new()), Box::new(Events(tx))).unwrap();
    session.start().unwrap();
    let (_conn, _) = listener.accept().unwrap();
    thread::sleep(Duration::from_millis(200));
    assert!(rx.try_recv().is_err(), "session ended before stop");
    let t0 = Instant::now();
    drop(session); // stop + join
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "stop took {:?}",
        t0.elapsed()
    );
    assert!(rx.try_iter().any(|e| matches!(e, Event::Quit { .. })));
}

#[test]
fn regist_timeout_stops_search() {
    // Swallows the search packets, so only our timeout ends the search.
    let Ok(_sink) = UdpSocket::bind(("127.0.0.1", RP_PORT)) else {
        eprintln!("skipped: port {RP_PORT}/udp in use");
        return;
    };
    let request = RegistRequest {
        host: "127.0.0.1".into(),
        ps5: true,
        psn_account_id: [1, 2, 3, 4, 5, 6, 7, 8],
        pin: 12345678,
    };
    let t0 = Instant::now();
    let err =
        regist::register(&request, Arc::new(Log::new()), Duration::from_millis(300)).unwrap_err();
    assert!(matches!(err, RegistError::TimedOut), "{err}");
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "stop took {:?}",
        t0.elapsed()
    );
}
