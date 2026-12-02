# smoke-detector

BME688 + Bosch BSEC2 air-quality index on an ESP32 DevKitC (WROVER-E), shown
on a 2.8" ILI9341 SPI display. When smoke arrives, the ESP32 turns on a fan
through a Shelly Plug S Gen3 over Wi-Fi, and records the incident. It also
logs the sensor values once a minute. A web page on the ESP32 shows the
status and the incident log, and scripts on your laptop can collect the
incidents and the readings. Rust, esp-idf-svc.

After the one-time setup below, the device needs no computer or serial
terminal.

## One-time setup

1. Make sure you have the ESP Rust toolchain (`espup install`), `ldproxy`
   and `espflash` (`cargo install ldproxy espflash`). You already have these
   from the standalone sensor project.
2. Fetch Bosch's BSEC2 files (this means accepting Bosch's BSEC license):

   ```bash
   ./setup_bsec.sh
   ```

   The default config is `bme688_sel_33v_3s_28d`, which is for a BME688 on
   3.3 V. For a BME680, run `./setup_bsec.sh bme680_iaq_33v_3s_28d`.
   On Windows, run it from Git Bash or WSL.

3. Set up the Shelly plug (see "Fan control" below) and write your Wi-Fi
   name, password and the plug's IP address into `.envrc`:

   ```bash
   cp .envrc.example .envrc
   $EDITOR .envrc
   source .envrc
   ```

   The firmware reads these at build time. A missing variable fails the
   build. Run `source .envrc` in every new shell before you build, or the
   build fails with "environment variable `WIFI_SSID` not defined".

4. Build and flash, with the board plugged in over USB:

   ```bash
   cargo run --release
   ```

The first build downloads ESP-IDF into `.embuild/` and takes a while.

## Fan control

The fan plugs into a Shelly Plug S Gen3. The ESP32 switches the plug with
HTTP requests on your home network.

| Static IAQ          | Fan                                                    |
|---------------------|--------------------------------------------------------|
| above 200 (Heavily polluted or worse) | turns on                              |
| 100 or below (Good or better)         | turns off, but only after it has run for 10 minutes |
| between 100 and 200 | keeps its current state                                |
| accuracy 0 (stabilizing) | never switches                                    |

While the fan runs, the ESP32 sends "on" again every 60 s, and each "on"
tells the plug to switch itself off after 180 s. If the ESP32 dies or its
measurement loop hangs with the fan on, the "on" requests stop and the plug
switches the fan off within 3 minutes. This assumes that each new "on"
restarts the plug's 180 s timer. Test it once with the curl commands in
step 4 below. After a reboot, the ESP32 turns
the plug off once. After that, it leaves an "off" plug alone, so you can
still switch the fan on by hand.

The header of the screen shows `FAN ON` or `FAN OFF`. This is the state the
ESP32 asks for, not what the plug reports, so a fan switched on by hand
still shows `FAN OFF`. `OFFLINE` (in red) means that Wi-Fi is down or that
the plug did not answer. The ESP32 checks the plug at least once a minute.

Plug setup:

1. Add the plug to your Wi-Fi with the Shelly app.
2. In your router, give the plug a fixed IP address (a DHCP reservation).
3. Leave the plug's password (authentication) off. The firmware does not
   support it.
4. Test it from your PC:

   ```bash
   curl -X POST -d '{"id":1,"method":"Switch.Set","params":{"id":0,"on":true,"toggle_after":30}}' \
        http://$SHELLY_HOST/rpc
   ```

   The fan must turn on, then turn off by itself after 30 s. Then run the
   command again, and run it a second time about 20 s later. If the fan
   turns off about 30 s after the *second* command, a resend restarts the
   timer, which is what the firmware expects.

## Status page and incident log

The screen shows the ESP32's address at the top right, for example
`http://192.168.1.60`. Open it in a browser on any device on your Wi-Fi. The
page shows the air quality, the fan, the plug, and every incident: when the
fan turned on, how long it ran, and the highest static IAQ. It reloads every
15 s. Give the ESP32 a fixed IP address in your router (a DHCP reservation),
so the address does not change.

The ESP32 keeps the last 50 incidents in flash, so they survive reboots.
The clock comes from the internet (SNTP). Without internet access, the
start times show as unknown. An incident that is still running when the
power fails is lost.

The ESP32 also keeps one row of sensor values per minute: static IAQ,
accuracy, IAQ, gas resistance (the value at the end of the minute and the
lowest during it), temperature, humidity, pressure, bVOC, CO2eq, and
whether the fan rule asked for the fan. It holds about a week of rows in
the WROVER module's PSRAM. The rows are in RAM only, so a restart or a
power cut loses the ones the laptop has not collected yet. The readings
start once the clock is set. They are at `/readings.csv`.

The status page has an **I smell smoke now** button. Press it each time you
smell smoke, on your phone or any other device on your Wi-Fi. The ESP32
saves the time in flash (the last 64 presses) and lists the newest ones on
the page. These times are what a better fan rule is tuned against, so press
it every time, also when the fan is already on. A second press in the same
minute is ignored. Before SNTP sets the clock, the button does not save
anything, and the page says so. The reports are at `/smells.csv`.

To keep the full history on your laptop, install the collector. Every 15
minutes while the laptop is on, it copies new incidents into
`~/smoke-detector-incidents.csv`, new smell reports into
`~/smoke-detector-smells.csv`, and appends new readings to
`~/smoke-detector-readings.csv`. It never adds a row twice:

```bash
mkdir -p ~/.config/systemd/user
cp tools/systemd/smoke-detector-collect.* ~/.config/systemd/user/
$EDITOR ~/.config/systemd/user/smoke-detector-collect.service   # set SMOKE_DETECTOR_HOST, and the repo path if it is not ~/github_projects/smoke_detector
systemctl --user daemon-reload
systemctl --user enable --now smoke-detector-collect.timer
```

To stop collecting: `systemctl --user disable --now smoke-detector-collect.timer`.
To collect once by hand:
`tools/collect_incidents.py --host 192.168.1.60`,
`tools/collect_smells.py --host 192.168.1.60` and
`tools/collect_readings.py --host 192.168.1.60`.

## Tests

The fan decisions live in `crates/fan-control`, which has no ESP-IDF code.
Its tests run on your PC:

```bash
cd crates/fan-control
cargo +stable test --target x86_64-unknown-linux-gnu
```

## Wiring

| Part   | Signal         | ESP32 pin |
|--------|----------------|-----------|
| BME688 | SDA            | GPIO22    |
| BME688 | SCL            | GPIO33    |
| BME688 | VCC / GND      | 3V3 / GND |
| LCD    | SCK            | GPIO18    |
| LCD    | SDI (MOSI)     | GPIO23    |
| LCD    | CS             | GPIO5     |
| LCD    | DC             | GPIO21    |
| LCD    | RESET          | GPIO19    |
| LCD    | LED            | 3V3       |
| LCD    | VCC            | 5V (3V3 if jumper J1 on the back is bridged) |
| LCD    | GND            | GND       |

Leave the LCD's SDO (MISO) and all `T_*` touch pins unconnected.

## Running unattended

After flashing, unplug from the computer and power the board from any 5 V
USB charger. Calibration state is saved to flash every hour and restored at
boot, so power cuts don't restart the 48-hour calibration.

To start calibration from scratch: `espflash erase-flash`, then flash again.
