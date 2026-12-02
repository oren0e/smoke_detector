#!/usr/bin/env python3
"""Copy the smoke detector's "I smell smoke" reports into a CSV file on this computer.

The ESP32 keeps only its last 64 reports. Run this regularly, for example
with the systemd timer in tools/systemd/, and the file here keeps all of
them. Running it again is safe: a report already in the file is not added
twice.
"""

import argparse
import csv
import datetime
import http.client
import io
import os
import pathlib
import sys
import urllib.request

from collect_incidents import read_output_rows, write_output_rows

# The firmware's `SMELL_REPORTS_CSV_HEADER` (crates/fan-control/src/smell.rs).
DEVICE_COLUMNS = ["unix"]

OUTPUT_COLUMNS = ["unix", "time_local"]


def fetch_report_times(host: str, timeout_s: float) -> list[int]:
    url = f"http://{host}/smells.csv"
    with urllib.request.urlopen(url, timeout=timeout_s) as response:
        text = response.read().decode("utf-8")
    reader = csv.DictReader(io.StringIO(text))
    if reader.fieldnames != DEVICE_COLUMNS:
        raise ValueError(f"{url} has columns {reader.fieldnames}, expected {DEVICE_COLUMNS}")
    return [int(row["unix"]) for row in reader]


def to_output_row(unix: int) -> dict[str, str]:
    reported = datetime.datetime.fromtimestamp(unix).astimezone()
    return {"unix": str(unix), "time_local": reported.isoformat(sep=" ", timespec="seconds")}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--host",
        default=os.environ.get("SMOKE_DETECTOR_HOST"),
        help="the ESP32's IP address, as shown on its screen "
        "(default: $SMOKE_DETECTOR_HOST)",
    )
    parser.add_argument(
        "--output",
        type=pathlib.Path,
        default=pathlib.Path.home() / "smoke-detector-smells.csv",
        help="the CSV file that collects all reports (default: %(default)s)",
    )
    parser.add_argument("--timeout", type=float, default=10.0, help="seconds (default: %(default)s)")
    args = parser.parse_args()
    if not args.host:
        parser.error("give --host or set SMOKE_DETECTOR_HOST")

    try:
        report_times = fetch_report_times(args.host, args.timeout)
    # OSError covers URLError and, on Python 3.9, socket.timeout.
    except (OSError, http.client.HTTPException, ValueError) as error:
        print(f"could not read smell reports from {args.host}: {error}", file=sys.stderr)
        return 1

    rows = read_output_rows(args.output)
    known = {int(row["unix"]) for row in rows}
    new_rows = [to_output_row(unix) for unix in report_times if unix not in known]
    rows.extend(new_rows)
    rows.sort(key=lambda row: int(row["unix"]))
    write_output_rows(args.output, rows, OUTPUT_COLUMNS)
    print(f"added {len(new_rows)} new smell reports, {len(rows)} in total, to {args.output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
