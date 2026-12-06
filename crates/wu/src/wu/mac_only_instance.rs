use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream},
    thread,
    time::Duration,
};

use anyhow::Context as _;
use release_channel::ReleaseChannel;
use util::ResultExt;

use crate::{OpenListener, RawOpenRequest};

const LOCALHOST: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 1);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(10);
const RECEIVE_TIMEOUT: Duration = Duration::from_millis(35);
const SEND_TIMEOUT: Duration = Duration::from_millis(20);
const FORWARD_TIMEOUT: Duration = Duration::from_millis(250);
// Kept below the per-user ports, which start at 45737 and can reach 65534
// for large user IDs.
const DATA_DIR_PORT_BASE: u16 = 30000;
const DATA_DIR_PORT_RANGE: u16 = 10000;
const DEV_DATA_DIR_PORT_BASE: u16 = 40000;
const DEV_DATA_DIR_PORT_RANGE: u16 = 5000;
const MAX_FORWARDED_REQUEST_BYTES: u64 = 1024 * 1024;

fn address() -> SocketAddr {
    let uid = unsafe { libc::getuid() };
    let hash = paths::macos_data_dir_instance_hash() ^ u64::from(uid);
    let user_port = instance_port(hash, *release_channel::RELEASE_CHANNEL);
    SocketAddr::V4(SocketAddrV4::new(LOCALHOST, user_port))
}

fn instance_port(hash: u64, channel: ReleaseChannel) -> u16 {
    let (base, range) = match channel {
        ReleaseChannel::Dev => (DEV_DATA_DIR_PORT_BASE, DEV_DATA_DIR_PORT_RANGE),
        ReleaseChannel::Stable => (DATA_DIR_PORT_BASE, DATA_DIR_PORT_RANGE),
    };
    base + (hash % u64::from(range)) as u16
}

fn instance_handshake() -> String {
    let handshake = match *release_channel::RELEASE_CHANNEL {
        ReleaseChannel::Dev => "Wu Editor Dev Instance Running",
        ReleaseChannel::Stable => "Wu Editor Stable Instance Running",
    };
    format!("{handshake} {:x}", paths::macos_data_dir_instance_hash())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsOnlyInstance {
    Yes,
    No,
}

/// Checks whether another instance is already running. If so, `request` is
/// handed over to it so the paths still get opened. Otherwise this instance
/// starts answering the handshake and opens requests forwarded by later
/// launches through `open_listener`.
pub fn ensure_only_instance(
    open_listener: OpenListener,
    request: RawOpenRequest,
) -> IsOnlyInstance {
    if check_got_handshake(&request) {
        return IsOnlyInstance::No;
    }

    let listener = match TcpListener::bind(address()) {
        Ok(listener) => listener,

        Err(err) => {
            log::warn!("Error binding to single instance port: {err}");
            if check_got_handshake(&request) {
                return IsOnlyInstance::No;
            }

            // Avoid failing to start when some other application by chance already has
            // a claim on the port. This is sub-par as any other instance that gets launched
            // will be unable to communicate with this instance and will duplicate
            log::warn!("Backup handshake request failed, continuing without handshake");
            return IsOnlyInstance::Yes;
        }
    };

    let handshake = instance_handshake();
    if let Err(error) = thread::Builder::new()
        .name("EnsureSingleton".to_string())
        .spawn(move || {
            for stream in listener.incoming() {
                let stream = match stream {
                    Ok(stream) => stream,
                    Err(_) => return,
                };

                // Each connection gets its own thread. Reading the forwarded
                // request can wait up to FORWARD_TIMEOUT, which is longer than
                // a launcher waits for the handshake; serving connections one
                // at a time would let an idle client make a concurrent launch
                // miss the handshake and start a duplicate instance.
                let handshake = handshake.clone();
                let open_listener = open_listener.clone();
                if let Err(error) = thread::Builder::new()
                    .name("SingletonConnection".to_string())
                    .spawn(move || answer_launch(stream, &handshake, &open_listener))
                {
                    log::error!("failed to start single instance connection thread: {error}");
                }
            }
        })
    {
        log::error!("failed to start single instance listener thread: {error}");
    }

    IsOnlyInstance::Yes
}

fn answer_launch(mut stream: TcpStream, handshake: &str, open_listener: &OpenListener) {
    stream.set_nodelay(true).log_err();
    stream.set_write_timeout(Some(SEND_TIMEOUT)).log_err();
    stream.set_read_timeout(Some(FORWARD_TIMEOUT)).log_err();
    if stream.write_all(handshake.as_bytes()).log_err().is_none() {
        return;
    }

    let mut forwarded = Vec::new();
    if (&mut stream)
        .take(MAX_FORWARDED_REQUEST_BYTES)
        .read_to_end(&mut forwarded)
        .log_err()
        .is_none()
        || forwarded.is_empty()
    {
        return;
    }
    if let Some(request) = serde_json::from_slice::<RawOpenRequest>(&forwarded)
        .log_err()
        .filter(|request| !request.is_empty())
    {
        open_listener.open(request);
    }
}

fn check_got_handshake(request: &RawOpenRequest) -> bool {
    let Ok(mut stream) = TcpStream::connect_timeout(&address(), CONNECT_TIMEOUT) else {
        return false;
    };

    let handshake = instance_handshake();
    let mut buf = vec![0u8; handshake.len()];

    stream.set_read_timeout(Some(RECEIVE_TIMEOUT)).log_err();
    if let Err(err) = stream.read_exact(&mut buf) {
        log::warn!("Connected to single instance port but failed to read: {err}");
        return false;
    }

    if buf != handshake.as_bytes() {
        log::warn!("Got wrong instance handshake value");
        return false;
    }

    log::info!("Got instance handshake");
    if !request.is_empty() {
        forward_request(&mut stream, request)
            .context("forwarding open request to the running instance")
            .log_err();
    }
    true
}

fn forward_request(stream: &mut TcpStream, request: &RawOpenRequest) -> anyhow::Result<()> {
    stream.set_write_timeout(Some(FORWARD_TIMEOUT))?;
    stream.write_all(&serde_json::to_vec(request)?)?;
    stream.shutdown(std::net::Shutdown::Write)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separates_channels_without_changing_stable_instance_ports() {
        for (hash, stable_port) in [(0, 30_000), (9_999, 39_999), (10_001, 30_001)] {
            assert_eq!(instance_port(hash, ReleaseChannel::Stable), stable_port);
            assert!((40_000..45_000).contains(&instance_port(hash, ReleaseChannel::Dev)));
        }
    }
}
