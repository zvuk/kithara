use std::{
    net::{TcpStream, ToSocketAddrs},
    time::{Duration, Instant},
};

use tracing::{info, warn};

use crate::ci::process::Process;

/// Resolves and connects to every `host:port` in `endpoints`, logging how long
/// each step took. Returns one line per endpoint that could not be reached,
/// naming the step that failed. Recording processes do not probe endpoints.
pub(super) fn unreachable(process: &Process, endpoints: &[&str], timeout: Duration) -> Vec<String> {
    if process.is_recording() {
        return Vec::new();
    }
    endpoints
        .iter()
        .filter_map(|endpoint| {
            let started = Instant::now();
            let address = match endpoint.to_socket_addrs().map(|mut found| found.next()) {
                Ok(Some(address)) => address,
                Ok(None) => return Some(failed(endpoint, "dns", "no address", started)),
                Err(error) => return Some(failed(endpoint, "dns", &error.to_string(), started)),
            };
            let resolved = started.elapsed();
            if let Err(error) = TcpStream::connect_timeout(&address, timeout) {
                return Some(failed(endpoint, "tcp", &error.to_string(), started));
            }
            info!(
                endpoint,
                %address,
                dns_ms = resolved.as_millis(),
                connect_ms = (started.elapsed() - resolved).as_millis(),
                "outside endpoint reachable"
            );
            None
        })
        .collect()
}

fn failed(endpoint: &str, step: &str, error: &str, started: Instant) -> String {
    let after_ms = started.elapsed().as_millis();
    warn!(
        endpoint,
        step, error, after_ms, "outside endpoint unreachable"
    );
    format!("{endpoint} ({step}: {error})")
}
