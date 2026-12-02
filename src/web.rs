//! A small web server on the ESP32, so the device needs no serial terminal:
//!
//! * `/` is a status page with the incident log. It reloads itself.
//! * `/incidents.csv` lists the finished incidents for the laptop collector
//!   (`tools/collect_incidents.py`). An incident that is still open is left
//!   out, so the collector never stores a half-finished record.
//! * `/readings.csv?after=UNIX` lists the per-minute readings that start
//!   after `UNIX` (all of them without `after`), for
//!   `tools/collect_readings.py`. The collector asks only for rows it does
//!   not have yet, so a normal request is small.
//! * `POST /smell` records that a person smells smoke now (the button on
//!   the status page), and `/smells.csv` lists those reports for
//!   `tools/collect_smells.py`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result};
use esp_idf_svc::http::server::{Configuration, EspHttpServer};
use esp_idf_svc::http::Method;
use esp_idf_svc::io::Write as _;
use fan_control::{incidents_csv, AirReading, Incident, ReadingLog, READINGS_CSV_HEADER};

use crate::display::Snapshot;
use crate::smell_store::SmellStore;

/// The page builds its HTML with `format!`, so give the server task more
/// than the default 6 KB of stack.
const SERVER_STACK_BYTES: usize = 10 * 1024;

const PAGE_RELOAD_SECS: u32 = 15;

/// `/readings.csv` copies this many rows at a time out of the log, so the
/// BSEC loop never waits for the lock while the server sends over Wi-Fi.
const READINGS_BATCH_ROWS: usize = 100;

/// The status page lists this many of the newest smell reports, so a person
/// can see that their press was saved.
const SMELL_REPORTS_SHOWN: usize = 5;

/// What the web pages show. The BSEC loop writes it, the server reads it.
#[derive(Clone)]
pub struct WebView {
    pub snapshot: Snapshot,
    pub open_incident: Option<Incident>,
    /// Finished incidents, oldest first, at most `incident_store::SLOTS`.
    pub incidents: VecDeque<Incident>,
}

pub type SharedWebView = Arc<Mutex<WebView>>;

pub type SharedReadingLog = Arc<Mutex<ReadingLog>>;

/// Everything the web server shows. The BSEC loop writes `view` and
/// `readings`. Only the server touches `smells`.
pub struct WebState {
    pub view: SharedWebView,
    pub readings: SharedReadingLog,
    pub smells: SmellStore,
}

pub fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared
        .lock()
        .expect("panics abort the firmware, so the lock is never poisoned")
}

/// Copy the view out, so the lock is held only for the copy and the BSEC
/// loop never waits for a slow page render.
fn copy_view(view: &SharedWebView) -> WebView {
    lock(view).clone()
}

/// What the status page tells about the readings log.
struct ReadingLogSummary {
    rows: usize,
    capacity: usize,
    oldest_minute_unix: Option<u64>,
}

fn summarize(readings: &SharedReadingLog) -> ReadingLogSummary {
    let log = lock(readings);
    ReadingLogSummary {
        rows: log.len(),
        capacity: log.capacity(),
        oldest_minute_unix: log.oldest_minute_unix(),
    }
}

/// Start serving. The server stops when the returned value is dropped.
pub fn start_server(state: WebState) -> Result<EspHttpServer<'static>> {
    let WebState {
        view,
        readings,
        smells,
    } = state;
    let smells = Arc::new(Mutex::new(smells));
    let mut server = EspHttpServer::new(&Configuration {
        stack_size: SERVER_STACK_BYTES,
        ..Default::default()
    })
    .context("start the HTTP server")?;

    let page_view = Arc::clone(&view);
    let page_readings = Arc::clone(&readings);
    let page_smells = Arc::clone(&smells);
    server
        .fn_handler::<anyhow::Error, _>("/", Method::Get, move |request| {
            let recent_smells: Vec<u64> =
                lock(&page_smells).reports().newest_first().take(SMELL_REPORTS_SHOWN).collect();
            let page = render_page(
                &copy_view(&page_view),
                &summarize(&page_readings),
                &recent_smells,
            );
            request
                .into_response(200, Some("OK"), &[("Content-Type", "text/html; charset=utf-8")])?
                .write_all(page.as_bytes())?;
            Ok(())
        })
        .context("register the status page")?;

    server
        .fn_handler::<anyhow::Error, _>("/incidents.csv", Method::Get, move |request| {
            let mut incidents = copy_view(&view).incidents;
            let csv = incidents_csv(incidents.make_contiguous());
            request
                .into_response(200, Some("OK"), &[("Content-Type", "text/csv; charset=utf-8")])?
                .write_all(csv.as_bytes())?;
            Ok(())
        })
        .context("register the incidents CSV")?;

    server
        .fn_handler::<anyhow::Error, _>("/readings.csv", Method::Get, move |request| {
            let Some(mut after_unix) = after_param(request.uri()) else {
                request
                    .into_status_response(400)?
                    .write_all(b"after must be a Unix time in seconds\n")?;
                return Ok(());
            };
            let mut response = request
                .into_response(200, Some("OK"), &[("Content-Type", "text/csv; charset=utf-8")])?;
            response.write_all(format!("{READINGS_CSV_HEADER}\n").as_bytes())?;
            loop {
                let batch = lock(&readings).rows_after(after_unix, READINGS_BATCH_ROWS);
                let mut csv = String::new();
                for row in &batch {
                    row.write_csv_line(&mut csv);
                }
                response.write_all(csv.as_bytes())?;
                match batch.last() {
                    Some(last) if batch.len() == READINGS_BATCH_ROWS => after_unix = last.minute_unix,
                    _ => break,
                }
            }
            Ok(())
        })
        .context("register the readings CSV")?;

    let report_smells = Arc::clone(&smells);
    server
        .fn_handler::<anyhow::Error, _>("/smell", Method::Post, move |request| {
            // A report without a time cannot be lined up with the readings.
            let Some(unix) = crate::wall_clock_now() else {
                request
                    .into_status_response(503)?
                    .write_all(b"The clock is not set yet, so the report was not saved.\n")?;
                return Ok(());
            };
            match lock(&report_smells).record(unix) {
                Ok(true) => log::info!("smell reported at {unix}"),
                Ok(false) => log::info!("smell report at {unix} dropped: same minute as the last one"),
                Err(e) => log::warn!("smell report at {unix} kept in RAM only: {e:#}"),
            }
            // Redirect, so a reload of the page does not send the form again.
            request.into_response(303, Some("See Other"), &[("Location", "/")])?;
            Ok(())
        })
        .context("register the smell report button")?;

    server
        .fn_handler::<anyhow::Error, _>("/smells.csv", Method::Get, move |request| {
            let csv = lock(&smells).reports().csv();
            request
                .into_response(200, Some("OK"), &[("Content-Type", "text/csv; charset=utf-8")])?
                .write_all(csv.as_bytes())?;
            Ok(())
        })
        .context("register the smell reports CSV")?;

    Ok(server)
}

/// The `after` query parameter, 0 when it is missing, `None` when it is not
/// a number.
fn after_param(uri: &str) -> Option<u64> {
    let Some((_, query)) = uri.split_once('?') else {
        return Some(0);
    };
    match query.split('&').find_map(|pair| pair.strip_prefix("after=")) {
        Some(value) => value.parse().ok(),
        None => Some(0),
    }
}

/// `recent_smells` are the newest smell reports, newest first.
fn render_page(view: &WebView, readings: &ReadingLogSummary, recent_smells: &[u64]) -> String {
    let snap = &view.snapshot;
    let air = match AirReading::from_bsec(snap.siaq, snap.siaq_acc) {
        AirReading::Stabilizing => "Stabilizing...".to_string(),
        AirReading::Calibrated(iaq) => {
            format!("<b>{:.1}</b> ({})", iaq.static_iaq(), iaq.level().label())
        }
    };
    let fan = if snap.fan_requested { "<b>ON</b>" } else { "off" };
    let plug = if snap.plug_link_up {
        "answers"
    } else {
        "<b class=bad>does not answer</b>"
    };

    let mut page = format!(
        "<!doctype html><html><head><meta charset=utf-8>\
         <meta name=viewport content='width=device-width,initial-scale=1'>\
         <meta http-equiv=refresh content={PAGE_RELOAD_SECS}>\
         <title>Smoke detector</title><style>\
         body{{font-family:sans-serif;margin:16px;max-width:720px}}\
         table{{border-collapse:collapse;width:100%}}\
         th,td{{border-bottom:1px solid #ccc;padding:4px 6px;text-align:left}}\
         .bad{{color:#c00}}\
         .smell{{font-size:1.4em;padding:12px 20px;margin:8px 0}}</style></head><body>\
         <h1>Smoke detector</h1>\
         <form method=post action=/smell>\
         <button class=smell>I smell smoke now</button></form>\
         <p>Static IAQ {air}, accuracy {acc}/3</p>\
         <p>Fan requested: {fan}. Shelly plug: {plug}.</p>\
         <p>Calibration time: {calib_h} h.</p>\
         <p>Raw readings: gas resistance {gas:.1} k&Omega; (higher is cleaner), \
         temperature {temp:.1} &deg;C, humidity {rh:.1} %. \
         IAQ {iaq:.1}, bVOC {bvoc:.2} ppm, CO2eq {co2:.0} ppm.</p>",
        acc = snap.siaq_acc,
        calib_h = snap.calib_s / 3600,
        gas = snap.gas_kohm,
        temp = snap.temp_c,
        rh = snap.rh_pct,
        iaq = snap.iaq,
        bvoc = snap.bvoc_ppm,
        co2 = snap.co2_ppm,
    );
    if snap.sensor_errors > 0 {
        page += &format!("<p class=bad>Sensor errors in a row: {}</p>", snap.sensor_errors);
    }

    page.push_str("<h2>Smoke smell reports</h2>");
    if recent_smells.is_empty() {
        page.push_str("<p>None yet.</p>");
    } else {
        let times: Vec<String> = recent_smells.iter().map(|&unix| time_cell(Some(unix))).collect();
        page += &format!("<p>Newest: {}.</p>", times.join(", "));
    }
    page += &format!(
        "<p>The ESP32 keeps the last {}. <a href=/smells.csv>Download as CSV</a></p>",
        crate::smell_store::CAPACITY
    );

    page.push_str("<h2>Incidents</h2>");
    if let Some(open) = &view.open_incident {
        page += &format!(
            "<p><b>Fan on now</b>, since {}, for {}. Peak so far: {:.1} ({}).</p>",
            time_cell(open.started_at),
            duration_text(open.fan_on_secs),
            open.peak_static_iaq,
            open.peak_level.label()
        );
    }
    if view.incidents.is_empty() {
        page.push_str("<p>No finished incidents yet.</p>");
    } else {
        page.push_str(
            "<table><tr><th>#</th><th>Fan turned on</th><th>Fan ran</th>\
             <th>Peak static IAQ</th></tr>",
        );
        for incident in view.incidents.iter().rev() {
            page += &format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{:.1} ({})</td></tr>",
                incident.id,
                time_cell(incident.started_at),
                duration_text(incident.fan_on_secs),
                incident.peak_static_iaq,
                incident.peak_level.label()
            );
        }
        page.push_str("</table>");
    }
    let readings_since = match readings.oldest_minute_unix {
        Some(unix) => format!(", since {}", time_cell(Some(unix))),
        None => String::new(),
    };
    page += &format!(
        "<h2>Readings</h2><p>One row per minute: {} of at most {} ({}){readings_since}. \
         They are lost when the ESP32 restarts. \
         <a href=/readings.csv>Download as CSV</a></p>",
        readings.rows,
        readings.capacity,
        span_text(readings.capacity),
    );
    page += &format!(
        "<p>The ESP32 keeps the last {} incidents. \
         <a href=/incidents.csv>Download as CSV</a></p>\
         <script>for(const e of document.querySelectorAll('[data-unix]'))\
         e.textContent=new Date(e.dataset.unix*1000).toLocaleString()</script>\
         </body></html>",
        crate::incident_store::SLOTS
    );
    page
}

const MINUTES_PER_DAY: usize = 24 * 60;

fn span_text(minutes: usize) -> String {
    if minutes >= MINUTES_PER_DAY {
        format!("{} days", minutes / MINUTES_PER_DAY)
    } else {
        format!("{} hours", minutes / 60)
    }
}

/// The browser turns `data-unix` into local time.
fn time_cell(started_at: Option<u64>) -> String {
    match started_at {
        Some(unix) => format!("<span data-unix={unix}>{unix}</span>"),
        None => "an unknown time (clock not set)".to_string(),
    }
}

fn duration_text(secs: u32) -> String {
    match (secs / 3600, (secs % 3600) / 60, secs % 60) {
        (0, minutes, seconds) => format!("{minutes} min {seconds:02} s"),
        (hours, minutes, _) => format!("{hours} h {minutes:02} min"),
    }
}
