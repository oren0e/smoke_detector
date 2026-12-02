//! HTTP RPC calls to the Shelly Plug S Gen3.
//!
//! TODO: the plug has no password. Shelly's authentication is SHA-256 HTTP
//! digest (RFC 7616), which esp-idf's HTTP client does not do. Keep the plug
//! on the home network only.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use esp_idf_svc::http::client::{Configuration as HttpConfiguration, EspHttpConnection};
use esp_idf_svc::http::Method;
use fan_control::PlugState;

/// The plug's IP address on the LAN, without "http://". Read at build time.
const SHELLY_HOST: &str = env!("SHELLY_HOST");

/// Every "on" tells the plug to switch itself off after this many seconds.
/// It is the dead-man's switch for the case where the ESP32 stops working.
pub const FLIP_BACK_SECS: u64 = 180;

/// Without this, a request to an unplugged plug blocks for much longer.
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

/// Send `Switch.Set` to the plug and fail unless it accepted it.
pub fn set_plug(state: PlugState) -> Result<()> {
    let params = match state {
        PlugState::On => format!(r#""on":true,"toggle_after":{FLIP_BACK_SECS}"#),
        PlugState::Off => r#""on":false"#.to_string(),
    };
    call_plug_rpc(&format!(
        r#"{{"id":1,"method":"Switch.Set","params":{{"id":0,{params}}}}}"#
    ))
}

/// Ask the plug for its switch status, only to learn whether it answers.
pub fn probe_plug() -> Result<()> {
    call_plug_rpc(r#"{"id":1,"method":"Switch.GetStatus","params":{"id":0}}"#)
}

/// POST one JSON-RPC request to the plug and fail unless it succeeded.
fn call_plug_rpc(body: &str) -> Result<()> {
    let url = format!("http://{SHELLY_HOST}/rpc");
    let content_length = body.len().to_string();
    let headers = [
        ("content-type", "application/json"),
        ("content-length", content_length.as_str()),
    ];

    // A new connection per request: after a timeout, a reused connection can
    // be half closed. At one request a minute, the setup cost does not matter.
    let mut connection = EspHttpConnection::new(&HttpConfiguration {
        timeout: Some(HTTP_TIMEOUT),
        ..Default::default()
    })
    .context("create the HTTP client")?;
    connection
        .initiate_request(Method::Post, &url, &headers)
        .with_context(|| format!("connect to {url}"))?;
    connection
        .write_all(body.as_bytes())
        .context("send the RPC request")?;
    connection
        .initiate_response()
        .context("wait for the plug's response")?;

    let status = connection.status();
    let mut response = [0u8; 512];
    let mut response_len = 0;
    while response_len < response.len() {
        let read = connection
            .read(&mut response[response_len..])
            .context("read the plug's response")?;
        if read == 0 {
            break;
        }
        response_len += read;
    }
    let response = String::from_utf8_lossy(&response[..response_len]);

    // The Shelly docs show the RPC answer in more than one JSON shape, so
    // check only the status code and whether an "error" member is present.
    if status != 200 || response.contains(r#""error""#) {
        bail!("plug answered HTTP {status}: {response}");
    }
    Ok(())
}
