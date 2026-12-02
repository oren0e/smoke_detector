//! Everything that needs Wi-Fi, in one background thread: the connection
//! itself, the clock (SNTP), the web server and the Shelly plug.
//!
//! The BSEC loop must call BSEC at the exact times it asks for, and a Wi-Fi
//! connect or an HTTP request to an unreachable plug can take seconds. So
//! the slow network work runs here, and the BSEC loop only hands over the
//! state the plug should be in, through [`NetworkLink::request_plug_state`],
//! which never blocks.
//!
//! The BSEC loop sends the desired state on every step, not only when it
//! changes. When the queue is full, the message is dropped, and the next
//! step 3 s later repairs that. An edge-triggered design (send only changes)
//! would lose a dropped change for good.
//!
//! Every "on" carries the plug's flip-back timer. If the ESP32 dies with the
//! fan on, or the BSEC loop hangs, the reasserts stop and the plug switches
//! the fan off by itself within `shelly::FLIP_BACK_SECS`.

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::modem::Modem;
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use esp_idf_svc::sntp::EspSntp;
use esp_idf_svc::wifi::{
    AuthMethod, BlockingWifi, ClientConfiguration, Configuration as WifiConfiguration, EspWifi,
};
use fan_control::{PlugState, PlugSync, PlugTimings};

use crate::shelly::{self, FLIP_BACK_SECS};
use crate::web::{self, WebState};

// Read at build time, so a missing variable fails the build, not the device.
const WIFI_SSID: &str = env!("WIFI_SSID");
const WIFI_PASS: &str = env!("WIFI_PASS");

const _: () = assert!(WIFI_SSID.len() <= 32, "WIFI_SSID is longer than 32 bytes");
const _: () = assert!(WIFI_PASS.len() <= 64, "WIFI_PASS is longer than 64 bytes");

const PLUG_TIMINGS: PlugTimings = PlugTimings {
    // Restarts the plug's flip-back timer well before it runs out.
    reassert_interval: Duration::from_secs(60),
    retry_interval: Duration::from_secs(10),
    // The BSEC loop repeats its request every 3 s, so 30 s without one
    // means that it hangs.
    desired_on_expiry: Duration::from_secs(30),
};

const _: () = assert!(
    FLIP_BACK_SECS > 2 * PLUG_TIMINGS.reassert_interval.as_secs(),
    "one failed reassert must not let the flip-back timer stop the fan"
);

/// While nothing needs sending, ask the plug for its status this often, so
/// the screen shows OFFLINE soon after the plug disappears.
const PROBE_INTERVAL: Duration = Duration::from_secs(60);

/// After a failed Wi-Fi connect, wait this long before the next try.
const WIFI_RETRY_INTERVAL: Duration = Duration::from_secs(10);

/// The thread checks its timers at least this often. The BSEC loop
/// normally wakes it every 3 s anyway.
const WAKE_INTERVAL: Duration = Duration::from_secs(5);

const THREAD_STACK_BYTES: usize = 12 * 1024;

/// One slot is enough, because the BSEC loop resends the state every step.
const REQUEST_QUEUE_LEN: usize = 1;

/// `ip_address` stores this while there is no address.
const NO_IP: u32 = 0;

/// The BSEC loop's handle to the network thread.
pub struct NetworkLink {
    requests: SyncSender<PlugState>,
    plug_link_up: Arc<AtomicBool>,
    ip_address: Arc<AtomicU32>,
}

impl NetworkLink {
    /// Start the network thread. It owns the Wi-Fi radio from now on, and
    /// serves `web_state` on port 80.
    pub fn spawn(
        modem: Modem<'static>,
        sysloop: EspSystemEventLoop,
        nvs: EspDefaultNvsPartition,
        web_state: WebState,
    ) -> Result<Self> {
        let (requests, receiver) = mpsc::sync_channel(REQUEST_QUEUE_LEN);
        let link = Self {
            requests,
            plug_link_up: Arc::new(AtomicBool::new(false)),
            ip_address: Arc::new(AtomicU32::new(NO_IP)),
        };
        let shared = SharedFlags {
            plug_link_up: Arc::clone(&link.plug_link_up),
            ip_address: Arc::clone(&link.ip_address),
        };
        std::thread::Builder::new()
            .name("network".into())
            .stack_size(THREAD_STACK_BYTES)
            .spawn(move || {
                if let Err(e) = run_network_thread(modem, sysloop, nvs, web_state, &receiver, &shared) {
                    log::error!("network thread stopped, the fan is no longer controlled: {e:#}");
                }
                shared.plug_link_up.store(false, Ordering::Relaxed);
                shared.ip_address.store(NO_IP, Ordering::Relaxed);
            })
            .context("spawn the network thread")?;
        Ok(link)
    }

    /// Tell the network thread which state the plug should be in. Never
    /// blocks. Call it on every BSEC step: a desired "on" that is not
    /// repeated expires after `PLUG_TIMINGS.desired_on_expiry`.
    pub fn request_plug_state(&self, state: PlugState) {
        match self.requests.try_send(state) {
            Ok(()) => {}
            // The thread is busy in a slow request. The next step resends.
            Err(TrySendError::Full(_)) => {}
            // The thread has stopped and has already logged why.
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    /// True while Wi-Fi is up and the plug answered the last request.
    pub fn is_plug_link_up(&self) -> bool {
        self.plug_link_up.load(Ordering::Relaxed)
    }

    /// The ESP32's own address, while Wi-Fi is connected.
    pub fn ip_address(&self) -> Option<Ipv4Addr> {
        match self.ip_address.load(Ordering::Relaxed) {
            NO_IP => None,
            ip => Some(Ipv4Addr::from(ip)),
        }
    }
}

/// The network thread's side of the flags that [`NetworkLink`] reads.
struct SharedFlags {
    plug_link_up: Arc<AtomicBool>,
    ip_address: Arc<AtomicU32>,
}

fn run_network_thread(
    modem: Modem<'static>,
    sysloop: EspSystemEventLoop,
    nvs: EspDefaultNvsPartition,
    web_state: WebState,
    requests: &Receiver<PlugState>,
    shared: &SharedFlags,
) -> Result<()> {
    let driver = EspWifi::new(modem, sysloop.clone(), Some(nvs)).context("create the Wi-Fi driver")?;
    let mut wifi = BlockingWifi::wrap(driver, sysloop).context("wrap the Wi-Fi driver")?;
    wifi.set_configuration(&wifi_configuration())
        .context("configure Wi-Fi")?;
    wifi.start().context("start Wi-Fi")?;

    // Neither of these is needed for fan control, so a failure is logged and
    // the plug loop runs anyway. Both stop when their value is dropped, so
    // they live until the thread ends.
    let _sntp = EspSntp::new_default()
        .inspect_err(|e| log::warn!("clock sync (SNTP) did not start: {e}"))
        .ok();
    let _web_server = web::start_server(web_state)
        .inspect_err(|e| log::warn!("web server did not start: {e:#}"))
        .ok();

    let mut sync = PlugSync::new(PLUG_TIMINGS, Instant::now());
    let mut next_wifi_attempt = Instant::now();
    let mut next_probe = Instant::now();
    let mut plug_answered = false;

    // Connecting and HTTP requests block for seconds, so every deadline below
    // reads the clock again after the call instead of reusing an older value.
    loop {
        let mut wifi_up = wifi.is_connected().unwrap_or(false);
        if !wifi_up {
            shared.ip_address.store(NO_IP, Ordering::Relaxed);
            if Instant::now() >= next_wifi_attempt {
                match connect_wifi(&mut wifi) {
                    Ok(ip) => {
                        shared.ip_address.store(u32::from(ip), Ordering::Relaxed);
                        wifi_up = true;
                    }
                    Err(e) => {
                        log::warn!("Wi-Fi connect failed: {e:#}");
                        next_wifi_attempt = Instant::now() + WIFI_RETRY_INTERVAL;
                    }
                }
            }
        }

        if wifi_up {
            if let Some(state) = sync.state_due(Instant::now()) {
                let result = shelly::set_plug(state);
                let finished = Instant::now();
                match &result {
                    Ok(()) => {
                        log::info!("plug accepted {state:?}");
                        sync.record_success(state, finished);
                    }
                    Err(e) => {
                        log::warn!("plug request {state:?} failed: {e:#}");
                        sync.record_failure(finished);
                    }
                }
                plug_answered = result.is_ok();
                next_probe = finished + PROBE_INTERVAL;
            } else if Instant::now() >= next_probe {
                let result = shelly::probe_plug();
                if let Err(e) = &result {
                    log::warn!("plug status probe failed: {e:#}");
                }
                plug_answered = result.is_ok();
                next_probe = Instant::now() + PROBE_INTERVAL;
            }
        }
        shared
            .plug_link_up
            .store(wifi_up && plug_answered, Ordering::Relaxed);

        match requests.recv_timeout(WAKE_INTERVAL) {
            // Only the newest state matters if more than one is waiting.
            Ok(state) => {
                let newest = requests.try_iter().last().unwrap_or(state);
                sync.set_desired(newest, Instant::now());
            }
            Err(RecvTimeoutError::Timeout) => {}
            // The BSEC loop hit a fatal error, and the chip is about to restart.
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

fn wifi_configuration() -> WifiConfiguration {
    WifiConfiguration::Client(ClientConfiguration {
        ssid: WIFI_SSID.try_into().expect("length checked at compile time"),
        password: WIFI_PASS.try_into().expect("length checked at compile time"),
        auth_method: if WIFI_PASS.is_empty() {
            AuthMethod::None
        } else {
            AuthMethod::WPA2Personal
        },
        ..Default::default()
    })
}

fn connect_wifi(wifi: &mut BlockingWifi<EspWifi<'static>>) -> Result<Ipv4Addr> {
    wifi.connect().with_context(|| format!("connect to Wi-Fi network {WIFI_SSID:?}"))?;
    wifi.wait_netif_up().context("wait for an IP address")?;
    let ip = wifi.wifi().sta_netif().get_ip_info().context("read the IP address")?.ip;
    log::info!("Wi-Fi connected, IP {ip}");
    Ok(ip)
}
