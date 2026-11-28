// SPDX-License-Identifier: AGPL-3.0-only
//! Discovery against a fake PS5 on loopback, exercising the FFI path end to end.

use std::net::{Ipv4Addr, UdpSocket};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use chiaki::discovery::{DiscoveryOptions, DiscoveryService, HostState};

/// A PS5 in rest mode answers SRCH like this.
const STANDBY_REPLY: &str = "HTTP/1.1 620 Server Standby\n\
    host-id:AABBCCDDEEFF\n\
    host-type:PS5\n\
    host-name:FakePS5\n\
    host-request-port:997\n\
    device-discovery-protocol-version:00030010\n\
    system-version:09400000\n";

#[test]
fn finds_fake_ps5_on_loopback() {
    let Ok(fake) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 9302)) else {
        eprintln!("skipping: 127.0.0.1:9302 is in use");
        return;
    };
    fake.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let responder = thread::spawn(move || {
        let mut buf = [0u8; 512];
        let (n, from) = fake.recv_from(&mut buf).expect("no SRCH received");
        fake.send_to(STANDBY_REPLY.as_bytes(), from).unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    });

    let (tx, rx) = mpsc::channel();
    let options = DiscoveryOptions {
        target: Some(Ipv4Addr::LOCALHOST),
        ..Default::default()
    };
    let _service = DiscoveryService::start(&options, Arc::new(chiaki::Log::new()), move |hosts| {
        let _ = tx.send(hosts.to_vec());
    })
    .unwrap();

    let request = responder.join().unwrap();
    // chiaki sends the C string's terminating NUL as well.
    assert_eq!(
        request,
        "SRCH * HTTP/1.1\ndevice-discovery-protocol-version:00030010\n\0"
    );

    let hosts = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("no discovery callback");
    assert_eq!(hosts.len(), 1, "{hosts:?}");
    let host = &hosts[0];
    assert_eq!(host.state, HostState::Standby);
    assert!(host.ps5);
    assert_eq!(host.request_port, 997);
    assert_eq!(host.addr.as_deref(), Some("127.0.0.1"));
    assert_eq!(host.name.as_deref(), Some("FakePS5"));
    assert_eq!(host.host_type.as_deref(), Some("PS5"));
    assert_eq!(host.id.as_deref(), Some("AABBCCDDEEFF"));
    assert_eq!(host.system_version.as_deref(), Some("09400000"));
    assert_eq!(host.running_app_name, None);
}
