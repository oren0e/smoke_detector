#!/usr/bin/env python3
"""Copy the smoke detector's fan incidents into a CSV file on this computer.

The ESP32 keeps only its last 50 incidents. Run this regularly, for example
with the systemd timer in tools/systemd/, and the file here keeps all of them.
Running it again is safe: an incident already in the file is not added twice.
"""

import argparse
import csv
import datetime
import http.client
import io
import os
import pathlib
import sys
import tempfile
import urllib.request

# The firmware's `INCIDENTS_CSV_HEADER` (crates/fan-control/src/incident.rs).
DEVICE_COLUMNS = ["id", "started_unix", "fan_on_secs", "peak_static_iaq", "peak_level"]

OUTPUT_COLUMNS = [
    "id",
    "started_local",
    "started_unix",
    "fan_on_minutes",
    "peak_static_iaq",
    "peak_level",
]


def fetch_device_rows(host: str, timeout_s: float) -> list[dict[str, str]]:
    url = f"http://{host}/incidents.csv"
    with urllib.request.urlopen(url, timeout=timeout_s) as response:
        text = response.read().decode("utf-8")
    reader = csv.DictReader(io.StringIO(text))
    if reader.fieldnames != DEVICE_COLUMNS:
        raise ValueError(f"{url} has columns {reader.fieldnames}, expected {DEVICE_COLUMNS}")
    return list(reader)


def to_output_row(device_row: dict[str, str]) -> dict[str, str]:
    started_unix = device_row["started_unix"]
    started_local = ""
    if started_unix:
        started = datetime.datetime.fromtimestamp(int(started_unix)).astimezone()
        started_local = started.isoformat(sep=" ", timespec="seconds")
    return {
        "id": device_row["id"],
        "started_local": started_local,
        "started_unix": started_unix,
        "fan_on_minutes": f"{int(device_row['fan_on_secs']) / 60:.1f}",
        "peak_static_iaq": device_row["peak_static_iaq"],
        "peak_level": device_row["peak_level"],
    }


def incident_key(row: dict[str, str]) -> tuple[str, str]:
    # The start time is part of the key because the ids restart at 1 when
    # the ESP32's flash is erased.
    return (row["id"], row["started_unix"])


def chronological_order(row: dict[str, str]) -> tuple[int, int]:
    # Incidents with an unknown start time (no internet for the clock) sort first.
    return (int(row["started_unix"] or 0), int(row["id"]))


def read_output_rows(path: pathlib.Path) -> list[dict[str, str]]:
    if not path.exists():
        return []
    with path.open(newline="", encoding="utf-8") as existing:
        return list(csv.DictReader(existing))


def write_output_rows(path: pathlib.Path, rows: list[dict[str, str]], columns: list[str]) -> None:
    # Write to a uniquely named temporary file first, so neither a crash nor
    # a second run at the same time leaves a half-written history behind.
    with tempfile.NamedTemporaryFile(
        "w", newline="", encoding="utf-8", dir=path.parent, prefix=path.name, delete=False
    ) as output:
        writer = csv.DictWriter(output, fieldnames=columns)
        writer.writeheader()
        writer.writerows(rows)
    os.replace(output.name, path)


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
        default=pathlib.Path.home() / "smoke-detector-incidents.csv",
        help="the CSV file that collects all incidents (default: %(default)s)",
    )
    parser.add_argument("--timeout", type=float, default=10.0, help="seconds (default: %(default)s)")
    args = parser.parse_args()
    if not args.host:
        parser.error("give --host or set SMOKE_DETECTOR_HOST")

    try:
        device_rows = fetch_device_rows(args.host, args.timeout)
    # OSError covers URLError and, on Python 3.9, socket.timeout.
    except (OSError, http.client.HTTPException, ValueError) as error:
        print(f"could not read incidents from {args.host}: {error}", file=sys.stderr)
        return 1

    rows = read_output_rows(args.output)
    known = {incident_key(row) for row in rows}
    new_rows = [
        output_row
        for output_row in map(to_output_row, device_rows)
        if incident_key(output_row) not in known
    ]
    rows.extend(new_rows)
    rows.sort(key=chronological_order)
    write_output_rows(args.output, rows, OUTPUT_COLUMNS)
    print(f"added {len(new_rows)} new incidents, {len(rows)} in total, to {args.output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
