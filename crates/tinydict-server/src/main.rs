//! TinyDict Wyoming STT server (production entry point).
//!
//!   tinydict-server [--config FILE] [--bind HOST] [--port 10300]
//!       [--models DIR] [--app-data DIR] [--default-lang ru]
//!       [--threads N] [--max-utterance-secs 60]
//!       [--zeroconf] [--name INSTANCE]
//!       [--http] [--http-bind HOST] [--http-port 8080]
//!       [--http-token TOKEN] [--http-rate-limit 60] [--http-max-body-mb 25]
//!
//! Passive: no microphone, no dictation engine. With `--zeroconf` the
//! server announces itself as `_wyoming._tcp.local.` so Home Assistant
//! discovers it without manual host/port entry. With `--http` an
//! OpenAI-compatible HTTP API (`POST /v1/audio/transcriptions`) is
//! served on the HTTP bind/port for non-HA clients. Wyoming has no
//! authentication by design — run it on a trusted LAN only; set an
//! HTTP token for the HTTP API.

use std::net::{IpAddr, SocketAddr, UdpSocket};

use tinydict_core::wyoming::{self, LaunchConfig};

fn main() {
    env_logger::init();
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let launch = wyoming::parse_args(&args)?;
    let server_config = launch.to_server_config()?;
    let transcriber = wyoming::load_transcriber(&launch)?;

    // Share the same loaded models between Wyoming and HTTP: decode is
    // serialized inside the transcriber, so both queue on one engine.
    let http_transcriber = if launch.http {
        Some(std::sync::Arc::clone(&transcriber))
    } else {
        None
    };
    let serve_config = server_config.clone();
    let handle = std::thread::spawn(move || wyoming::serve(transcriber, serve_config));
    let http_handle = match http_transcriber {
        Some(http_transcriber) => {
            let http_config = launch.to_http_config()?;
            Some(std::thread::spawn(move || {
                tinydict_core::http::serve_http(http_transcriber, http_config)
            }))
        }
        None => None,
    };
    // Keep the daemon alive for the whole process lifetime; SIGTERM from
    // systemd/Docker terminates the process (no goodbye packet — acceptable).
    let _mdns = if launch.zeroconf {
        Some(register_mdns(&launch, &server_config)?)
    } else {
        None
    };
    let result = handle
        .join()
        .map_err(|_| "wyoming server thread panicked".to_string())?;
    if let Some(http_handle) = http_handle {
        let http_result = http_handle
            .join()
            .map_err(|_| "http server thread panicked".to_string())?;
        if let Err(e) = http_result {
            return Err(format!("http server: {e}"));
        }
    }
    result
}

/// Announces `_wyoming._tcp.local.` via mDNS. Returns the daemon, which
/// must outlive the announcement.
fn register_mdns(
    launch: &LaunchConfig,
    server_config: &wyoming::ServerConfig,
) -> Result<mdns_sd::ServiceDaemon, String> {
    let ip = if server_config.bind.ip().is_unspecified() {
        local_ip()?
    } else {
        server_config.bind.ip()
    };
    let host = format!("{ip}.local.");
    let instance = launch
        .zeroconf_name
        .clone()
        .unwrap_or_else(|| "tinydict".to_string());
    let props: Vec<(&str, &str)> = vec![("model", "tinyasr")];
    let info = mdns_sd::ServiceInfo::new(
        "_wyoming._tcp.local.",
        &instance,
        &host,
        ip.to_string(),
        server_config.bind.port(),
        &props[..],
    )
    .map_err(|e| format!("build mDNS service info: {e}"))?;
    let daemon = mdns_sd::ServiceDaemon::new().map_err(|e| format!("mDNS daemon: {e}"))?;
    daemon
        .register(info)
        .map_err(|e| format!("mDNS register: {e}"))?;
    log::info!(
        "tinydict-wyoming: announcing {instance}._wyoming._tcp.local. at {ip}:{}",
        server_config.bind.port()
    );
    Ok(daemon)
}

/// The IP a UDP packet to the mDNS multicast group would leave from
/// (same trick as `wyoming`'s Python zeroconf helper).
fn local_ip() -> Result<IpAddr, String> {
    let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("udp bind: {e}"))?;
    sock.connect("224.0.0.251:1")
        .map_err(|e| format!("udp connect: {e}"))?;
    let addr: SocketAddr = sock
        .local_addr()
        .map_err(|e| format!("udp local_addr: {e}"))?;
    Ok(addr.ip())
}
