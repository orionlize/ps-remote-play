// SPDX-License-Identifier: AGPL-3.0-only
//! Console discovery over UDP (`ChiakiDiscoveryService`).
//!
//! chiaki pings PS4s on port 987 and PS5s on port 9302 and parses their
//! `HTTP/1.1 200 Ok` style replies. Only IPv4 is wrapped for now.

use std::ffi::{CStr, CString, c_char, c_void};
use std::mem::{self, MaybeUninit};
use std::net::Ipv4Addr;
use std::panic::{self, AssertUnwindSafe};
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::time::Duration;

use crate::{Error, Log, Result, sys};

/// Power state from a discovery reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostState {
    Unknown,
    Ready,
    Standby,
}

/// A console that answered discovery. String fields are `None` when the
/// reply didn't include them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub state: HostState,
    /// Whether this is a PS5 (discovery protocol 00030010), as chiaki decides it.
    pub ps5: bool,
    /// `host-request-port`: the console's HTTP port for registration and session setup.
    pub request_port: u16,
    pub addr: Option<String>,
    pub name: Option<String>,
    pub host_type: Option<String>,
    pub id: Option<String>,
    pub system_version: Option<String>,
    pub discovery_protocol_version: Option<String>,
    pub running_app_title_id: Option<String>,
    pub running_app_name: Option<String>,
}

impl Host {
    /// # Safety
    /// `raw`'s string pointers must be null or valid NUL-terminated strings.
    unsafe fn from_raw(raw: &sys::ChiakiDiscoveryHost) -> Self {
        let state = match raw.state {
            sys::CHIAKI_DISCOVERY_HOST_STATE_READY => HostState::Ready,
            sys::CHIAKI_DISCOVERY_HOST_STATE_STANDBY => HostState::Standby,
            _ => HostState::Unknown,
        };
        // SAFETY: per this function's contract; chiaki_discovery_host_is_ps5
        // only reads the host.
        unsafe {
            Host {
                state,
                ps5: sys::chiaki_discovery_host_is_ps5(ptr::from_ref(raw).cast_mut()),
                request_port: raw.host_request_port,
                addr: opt_string(raw.host_addr),
                name: opt_string(raw.host_name),
                host_type: opt_string(raw.host_type),
                id: opt_string(raw.host_id),
                system_version: opt_string(raw.system_version),
                discovery_protocol_version: opt_string(raw.device_discovery_protocol_version),
                running_app_title_id: opt_string(raw.running_app_titleid),
                running_app_name: opt_string(raw.running_app_name),
            }
        }
    }
}

unsafe fn opt_string(s: *const c_char) -> Option<String> {
    // SAFETY: caller guarantees s is null or a valid C string.
    (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned())
}

/// Where and how often to ping.
#[derive(Debug, Clone)]
pub struct DiscoveryOptions {
    /// Ping this address only. `None` broadcasts to 255.255.255.255 plus
    /// every address in `broadcast_addrs`.
    pub target: Option<Ipv4Addr>,
    /// Directed broadcast addresses (one per LAN interface) pinged alongside
    /// 255.255.255.255. Limited broadcast leaves through the default route
    /// only, which with a TUN-mode proxy is the tunnel, not the LAN.
    pub broadcast_addrs: Vec<Ipv4Addr>,
    pub ping_interval: Duration,
    /// Forget a host after this many pings without a reply.
    pub drop_after_pings: u64,
    pub max_hosts: usize,
}

impl Default for DiscoveryOptions {
    /// Same values as chiaki-ng's GUI.
    fn default() -> Self {
        DiscoveryOptions {
            target: None,
            broadcast_addrs: Vec::new(),
            ping_interval: Duration::from_millis(500),
            drop_after_pings: 3,
            max_hosts: 16,
        }
    }
}

type HostsCallback = Box<dyn FnMut(&[Host]) + Send + 'static>;

/// Pings in a background thread and reports the current host list whenever it
/// changes. Stops when dropped.
pub struct DiscoveryService {
    raw: NonNull<sys::ChiakiDiscoveryService>,
    // Raw rather than Box: chiaki's thread holds a pointer to it.
    callback: NonNull<HostsCallback>,
    _log: Arc<Log>,
}

// SAFETY: the service is driven by its own thread; the handle only finalizes it.
unsafe impl Send for DiscoveryService {}

impl DiscoveryService {
    /// Starts pinging right away. `on_hosts` runs on chiaki's discovery thread
    /// with every known host each time the list changes.
    pub fn start(
        options: &DiscoveryOptions,
        log: Arc<Log>,
        on_hosts: impl FnMut(&[Host]) + Send + 'static,
    ) -> Result<Self> {
        crate::init()?;
        let callback = NonNull::from(Box::leak(Box::new(Box::new(on_hosts) as HostsCallback)));

        // chiaki copies both addresses and fills in the port per console type.
        let mut send_addr = sockaddr_v4(options.target.unwrap_or(Ipv4Addr::BROADCAST));
        let mut broadcast: Vec<sys::sockaddr_storage> = options
            .broadcast_addrs
            .iter()
            .copied()
            .map(sockaddr_v4)
            .collect();

        let mut raw_options = sys::ChiakiDiscoveryServiceOptions {
            hosts_max: options.max_hosts,
            host_drop_pings: options.drop_after_pings,
            ping_ms: options
                .ping_interval
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
            ping_initial_ms: 0,
            send_addr: &mut send_addr,
            send_addr_size: mem::size_of::<libc::sockaddr_in>(),
            broadcast_addrs: if broadcast.is_empty() {
                ptr::null_mut()
            } else {
                broadcast.as_mut_ptr()
            },
            broadcast_num: broadcast.len(),
            send_host: ptr::null_mut(),
            cb: Some(hosts_trampoline),
            cb_user: callback.as_ptr().cast(),
        };

        let raw = NonNull::from(Box::leak(Box::<sys::ChiakiDiscoveryService>::new_uninit())).cast();
        // SAFETY: raw is writable and stays put until Drop; the options and log
        // pointers are valid for the call, and log/callback outlive the service.
        let err = unsafe {
            sys::chiaki_discovery_service_init(raw.as_ptr(), &mut raw_options, log.as_ptr())
        };
        if let Err(e) = Error::check(err) {
            // SAFETY: both allocated above; init failed, so nothing refers to them.
            unsafe {
                drop(Box::from_raw(
                    raw.as_ptr()
                        .cast::<MaybeUninit<sys::ChiakiDiscoveryService>>(),
                ));
                drop(Box::from_raw(callback.as_ptr()));
            }
            return Err(e);
        }
        Ok(DiscoveryService {
            raw,
            callback,
            _log: log,
        })
    }
}

impl Drop for DiscoveryService {
    fn drop(&mut self) {
        // SAFETY: initialized in start(); fini joins the thread, so the
        // callback and log are no longer used once it returns.
        unsafe {
            sys::chiaki_discovery_service_fini(self.raw.as_ptr());
            drop(Box::from_raw(self.raw.as_ptr()));
            drop(Box::from_raw(self.callback.as_ptr()));
        }
    }
}

/// Sends one wakeup packet to a console in rest mode. `credential` is
/// [`RegisteredHost::wakeup_credential`](crate::regist::RegisteredHost::wakeup_credential).
/// UDP gives no answer: resend it and watch discovery until the console
/// reports [`HostState::Ready`].
pub fn wakeup(log: &Log, host: &str, credential: u64, ps5: bool) -> Result<()> {
    crate::init()?;
    let host = CString::new(host).map_err(|_| Error::from_code(sys::CHIAKI_ERR_PARSE_ADDR))?;
    // SAFETY: with a null discovery chiaki opens and closes its own socket;
    // the host string is only read during the call.
    Error::check(unsafe {
        sys::chiaki_discovery_wakeup(
            log.as_ptr(),
            ptr::null_mut(),
            host.as_ptr(),
            credential,
            ps5,
        )
    })
}

unsafe extern "C" fn hosts_trampoline(
    hosts: *mut sys::ChiakiDiscoveryHost,
    count: usize,
    user: *mut c_void,
) {
    // SAFETY: user is the HostsCallback registered in start(), which outlives
    // the service thread; chiaki calls this from that one thread only.
    let callback = unsafe { &mut *user.cast::<HostsCallback>() };
    let raw: &[sys::ChiakiDiscoveryHost] = if hosts.is_null() || count == 0 {
        &[]
    } else {
        // SAFETY: chiaki passes its hosts array and length.
        unsafe { std::slice::from_raw_parts(hosts, count) }
    };
    // SAFETY: chiaki's host strings are null or NUL-terminated.
    let hosts: Vec<Host> = raw.iter().map(|h| unsafe { Host::from_raw(h) }).collect();
    if panic::catch_unwind(AssertUnwindSafe(|| callback(&hosts))).is_err() {
        log::error!(target: "chiaki", "discovery callback panicked");
    }
}

fn sockaddr_v4(ip: Ipv4Addr) -> sys::sockaddr_storage {
    const _: () =
        assert!(mem::size_of::<libc::sockaddr_in>() <= mem::size_of::<sys::sockaddr_storage>());
    let sin = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: 0,
        sin_addr: libc::in_addr {
            s_addr: u32::from(ip).to_be(),
        },
        sin_zero: [0; 8],
    };
    // SAFETY: sockaddr_storage is plain data and large enough for a sockaddr_in.
    unsafe {
        let mut storage = MaybeUninit::<sys::sockaddr_storage>::zeroed();
        ptr::copy_nonoverlapping(
            ptr::from_ref(&sin).cast::<u8>(),
            storage.as_mut_ptr().cast::<u8>(),
            mem::size_of::<libc::sockaddr_in>(),
        );
        storage.assume_init()
    }
}
