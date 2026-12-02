//! Dashboard for a 320x240 landscape ILI9341, drawn with embedded-graphics.
//!
//! Generic over any RGB565 `DrawTarget`, so it does not care which driver
//! or SPI setup is underneath. Text is drawn with a solid background and
//! fixed-width formatting, so each update overwrites the previous value in
//! place. No full-screen clear on updates, so no flicker.

use std::net::Ipv4Addr;

use embedded_graphics::{
    mono_font::{
        ascii::{FONT_10X20, FONT_6X10},
        MonoFont, MonoTextStyleBuilder,
    },
    pixelcolor::Rgb565,
    prelude::*,
    primitives::{PrimitiveStyle, PrimitiveStyleBuilder, Rectangle},
    text::{Baseline, Text},
};
use fan_control::{AirReading, IaqLevel};

const BG: Rgb565 = Rgb565::BLACK;
const FG: Rgb565 = Rgb565::WHITE;
const HEADER_BG: Rgb565 = Rgb565::new(0, 12, 14); // dark teal
const LABEL: Rgb565 = Rgb565::new(16, 32, 16); // mid grey
const ORANGE: Rgb565 = Rgb565::new(31, 40, 0);
const LIME: Rgb565 = Rgb565::new(14, 58, 0);
const PURPLE: Rgb565 = Rgb565::new(20, 0, 24);

/// Calibration run-in target shown on the progress bar.
pub const BURN_IN_SECONDS: u64 = 48 * 3600;

const BAR_X: i32 = 9; // inside the 1 px outline drawn at x = 8
const BAR_W: u32 = 300;

/// Everything the screen shows. NaN means "no value yet".
#[derive(Clone)]
pub struct Snapshot {
    pub siaq: f32,
    pub siaq_acc: u8,
    pub iaq: f32,
    pub bvoc_ppm: f32,
    pub co2_ppm: f32,
    pub temp_c: f32,
    pub rh_pct: f32,
    pub pressure_hpa: f32,
    /// The sensor's raw gas resistance. Higher means cleaner air. Unlike the
    /// IAQ, it does not depend on BSEC's calibration.
    pub gas_kohm: f32,
    /// Total calibration time, carried across reboots via flash.
    pub calib_s: u64,
    pub sensor_errors: u32,
    /// What the ESP32 asks the plug for, not what the plug reports.
    pub fan_requested: bool,
    /// False when Wi-Fi is down or the plug did not answer the last request.
    pub plug_link_up: bool,
    /// The ESP32's address while Wi-Fi is connected. The web page is there.
    pub ip_address: Option<Ipv4Addr>,
}

impl Snapshot {
    pub fn empty() -> Self {
        Self {
            siaq: f32::NAN,
            siaq_acc: 0,
            iaq: f32::NAN,
            bvoc_ppm: f32::NAN,
            co2_ppm: f32::NAN,
            temp_c: f32::NAN,
            rh_pct: f32::NAN,
            pressure_hpa: f32::NAN,
            gas_kohm: f32::NAN,
            calib_s: 0,
            sensor_errors: 0,
            fan_requested: false,
            plug_link_up: false,
            ip_address: None,
        }
    }
}

fn category(reading: AirReading) -> (&'static str, Rgb565) {
    match reading {
        AirReading::Stabilizing => ("Stabilizing...", Rgb565::CYAN),
        AirReading::Calibrated(iaq) => (iaq.level().label(), level_color(iaq.level())),
    }
}

fn level_color(level: IaqLevel) -> Rgb565 {
    match level {
        IaqLevel::Excellent => Rgb565::GREEN,
        IaqLevel::Good => LIME,
        IaqLevel::LightlyPolluted => Rgb565::YELLOW,
        IaqLevel::ModeratelyPolluted => ORANGE,
        IaqLevel::HeavilyPolluted => Rgb565::RED,
        IaqLevel::SeverelyPolluted => Rgb565::MAGENTA,
        IaqLevel::ExtremelyPolluted => PURPLE,
    }
}

/// The header's status slot, 15 characters wide. A sensor error wins,
/// because without readings the fan state means nothing.
fn header_status(s: &Snapshot) -> (String, Rgb565) {
    if s.sensor_errors > 0 {
        return (format!("SENSOR ERR {:<4}", s.sensor_errors.min(9999)), Rgb565::RED);
    }
    let fan = if s.fan_requested { "ON" } else { "OFF" };
    let link = if s.plug_link_up { "" } else { "OFFLINE" };
    let color = match (s.plug_link_up, s.fan_requested) {
        (false, _) => Rgb565::RED,
        (true, true) => Rgb565::YELLOW,
        (true, false) => LABEL,
    };
    (format!("FAN {fan:<3} {link:>7}"), color)
}

fn num(v: f32, decimals: usize) -> String {
    if v.is_finite() {
        format!("{v:.decimals$}")
    } else {
        "--".to_string()
    }
}

fn text<D>(
    d: &mut D,
    s: &str,
    x: i32,
    y: i32,
    font: &MonoFont<'static>,
    fg: Rgb565,
    bg: Rgb565,
) -> Result<(), D::Error>
where
    D: DrawTarget<Color = Rgb565>,
{
    let style = MonoTextStyleBuilder::new()
        .font(font)
        .text_color(fg)
        .background_color(bg)
        .build();
    Text::with_baseline(s, Point::new(x, y), style, Baseline::Top).draw(d)?;
    Ok(())
}

fn fill<D>(d: &mut D, x: i32, y: i32, w: u32, h: u32, color: Rgb565) -> Result<(), D::Error>
where
    D: DrawTarget<Color = Rgb565>,
{
    if w == 0 {
        return Ok(());
    }
    Rectangle::new(Point::new(x, y), Size::new(w, h))
        .into_styled(PrimitiveStyle::with_fill(color))
        .draw(d)
}

fn outline<D>(d: &mut D, x: i32, y: i32, w: u32, h: u32) -> Result<(), D::Error>
where
    D: DrawTarget<Color = Rgb565>,
{
    Rectangle::new(Point::new(x, y), Size::new(w, h))
        .into_styled(
            PrimitiveStyleBuilder::new()
                .stroke_color(LABEL)
                .stroke_width(1)
                .build(),
        )
        .draw(d)
}

/// Draw everything that never changes. Call once after init.
pub fn draw_frame<D>(d: &mut D) -> Result<(), D::Error>
where
    D: DrawTarget<Color = Rgb565>,
{
    d.clear(BG)?;

    fill(d, 0, 0, 320, 24, HEADER_BG)?;
    text(d, "AIR QUALITY", 8, 2, &FONT_10X20, FG, HEADER_BG)?;

    text(d, "Static IAQ (sIAQ)", 8, 30, &FONT_6X10, LABEL, BG)?;
    outline(d, 8, 68, BAR_W + 2, 12)?; // sIAQ gauge

    text(d, "Breath VOC", 8, 90, &FONT_6X10, LABEL, BG)?;
    text(d, "CO2 equivalent", 168, 90, &FONT_6X10, LABEL, BG)?;
    text(d, "Temperature", 8, 130, &FONT_6X10, LABEL, BG)?;
    text(d, "Humidity", 168, 130, &FONT_6X10, LABEL, BG)?;
    text(d, "Pressure", 8, 170, &FONT_6X10, LABEL, BG)?;
    text(d, "IAQ (adaptive)", 168, 170, &FONT_6X10, LABEL, BG)?;

    outline(d, 8, 223, BAR_W + 2, 12)?; // calibration progress
    Ok(())
}

/// Redraw only the values. Call after every BSEC step.
pub fn draw_values<D>(d: &mut D, s: &Snapshot) -> Result<(), D::Error>
where
    D: DrawTarget<Color = Rgb565>,
{
    let (status, status_color) = header_status(s);
    text(d, &status, 160, 2, &FONT_10X20, status_color, HEADER_BG)?;

    // The web page's address, right-aligned on the sIAQ label line.
    let address = match s.ip_address {
        Some(ip) => format!("http://{ip}"),
        None => "no Wi-Fi".to_string(),
    };
    text(d, &format!("{address:>24}"), 168, 30, &FONT_6X10, LABEL, BG)?;

    // sIAQ value + category
    let (cat, color) = category(AirReading::from_bsec(s.siaq, s.siaq_acc));
    text(d, &format!("{:<6}", num(s.siaq, 1)), 8, 42, &FONT_10X20, color, BG)?;
    text(d, &format!("{cat:<19}"), 80, 42, &FONT_10X20, color, BG)?;

    // sIAQ gauge (0..500 mapped onto the bar)
    let filled = if s.siaq.is_finite() {
        ((s.siaq.clamp(0.0, 500.0) / 500.0) * BAR_W as f32) as u32
    } else {
        0
    };
    fill(d, BAR_X, 69, filled, 10, color)?;
    fill(d, BAR_X + filled as i32, 69, BAR_W - filled, 10, BG)?;

    // Value grid: left column 13 chars, right column 15 chars wide
    let cell = |v: String, w: usize| format!("{v:<w$}");
    text(d, &cell(format!("{} ppm", num(s.bvoc_ppm, 2)), 13), 8, 102, &FONT_10X20, FG, BG)?;
    text(d, &cell(format!("{} ppm", num(s.co2_ppm, 0)), 15), 168, 102, &FONT_10X20, FG, BG)?;
    text(d, &cell(format!("{} C", num(s.temp_c, 1)), 13), 8, 142, &FONT_10X20, FG, BG)?;
    text(d, &cell(format!("{} %", num(s.rh_pct, 1)), 15), 168, 142, &FONT_10X20, FG, BG)?;
    text(d, &cell(format!("{} hPa", num(s.pressure_hpa, 1)), 13), 8, 182, &FONT_10X20, FG, BG)?;
    text(d, &cell(num(s.iaq, 1), 15), 168, 182, &FONT_10X20, FG, BG)?;

    // Calibration line + progress bar
    let line = format!(
        "Accuracy {}/3   Calibrating {:>2}h{:02}m of 48h",
        s.siaq_acc,
        s.calib_s / 3600,
        (s.calib_s % 3600) / 60
    );
    text(d, &format!("{line:<52}"), 8, 208, &FONT_6X10, LABEL, BG)?;

    let progress = (s.calib_s.min(BURN_IN_SECONDS) as f32 / BURN_IN_SECONDS as f32
        * BAR_W as f32) as u32;
    let bar_color = if s.siaq_acc >= 3 && s.calib_s >= BURN_IN_SECONDS {
        Rgb565::GREEN
    } else {
        Rgb565::CYAN
    };
    fill(d, BAR_X, 224, progress, 10, bar_color)?;
    fill(d, BAR_X + progress as i32, 224, BAR_W - progress, 10, BG)?;
    Ok(())
}
