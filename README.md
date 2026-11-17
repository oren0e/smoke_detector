# smoke-detector

BME688 + Bosch BSEC2 air-quality index on an ESP32 DevKitC (WROVER-E), shown
on a 2.8" ILI9341 SPI display. Rust, esp-idf-svc.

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

3. Build and flash, with the board plugged in over USB:

   ```bash
   cargo run --release
   ```

The first build downloads ESP-IDF into `.embuild/` and takes a while.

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
