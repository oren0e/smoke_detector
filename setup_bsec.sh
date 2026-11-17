#!/usr/bin/env bash
# Fetches Bosch's BSEC2 files into components/bsec/ (inc/, lib/, config/).
# By running this you accept Bosch's BSEC license (copied next to the files
# as BOSCH_BSEC_LICENSE.md).
#
# Usage: ./setup_bsec.sh [config-name]
#   Default: bme688_sel_33v_3s_28d  (BME688, 3.3 V, 3 s low-power sampling,
#   28-day calibration history). For a BME680 use bme680_iaq_33v_3s_28d.
set -euo pipefail

CONFIG="${1:-bme688_sel_33v_3s_28d}"
DEST="$(cd "$(dirname "$0")" && pwd)/components/bsec"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

git clone --depth 1 https://github.com/boschsensortec/Bosch-BSEC2-Library.git "$TMP/bsec"
SRC="$TMP/bsec/src"

CFG_DIR=""
for d in "$SRC"/config/*/"$CONFIG"; do
  [ -d "$d" ] && CFG_DIR="$d"
done
if [ -z "$CFG_DIR" ]; then
  echo "Config '$CONFIG' not found. Available:" >&2
  for d in "$SRC"/config/*/*/; do basename "$d"; done | sort >&2
  exit 1
fi
TXT=""
for f in "$CFG_DIR"/*.txt; do TXT="$f"; done

mkdir -p "$DEST/inc" "$DEST/lib" "$DEST/config"
cp "$SRC/inc/bsec_datatypes.h" "$SRC/inc/bsec_interface.h" "$DEST/inc/"
cp "$SRC/esp32/libalgobsec.a" "$DEST/lib/"   # plain ESP32, not S2/S3/C3
cp "$TXT" "$DEST/config/bsec_config.txt"
cp "$TMP/bsec/LICENSE.md" "$DEST/BOSCH_BSEC_LICENSE.md"

echo "Done. BSEC config: $CONFIG"
