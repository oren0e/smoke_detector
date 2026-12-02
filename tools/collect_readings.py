#!/usr/bin/env python3
"""Append the smoke detector's per-minute readings to a CSV file on this computer.

The ESP32 keeps about a week of readings in RAM and loses them when it
restarts. Run this regularly, for example with the systemd timer in
tools/systemd/, and the file here keeps all of them. Each run asks the
ESP32 only for the minutes after the last row in the file, so running it
again is safe and cheap.
"""

import argparse
import csv
import datetime
import fcntl
import http.client
import io
import os
import pathlib
import sys
import urllib.request
from typing import BinaryIO, Optional

# The firmware's `READINGS_CSV_HEADER` (crates/fan-control/src/readings.rs).
DEVICE_COLUMNS = [
    "unix",
    "static_iaq",
    "iaq_accuracy",
    "iaq",
    "gas_kohm",
    "gas_kohm_min",
    "temp_c",
    "rh_pct",
    "pressure_hpa",
    "bvoc_ppm",
    "co2_ppm",
    "fan_requested",
]

OUTPUT_COLUMNS = ["unix", "time_local"] + DEVICE_COLUMNS[1:]
OUTPUT_HEADER = ",".join(OUTPUT_COLUMNS).encode() + b"\n"

# Far longer than one row, so the last complete row is always in it.
TAIL_BYTES = 4096


def fetch_device_rows(host: str, after_unix: int, timeout_s: float) -> list[dict[str, str]]:
    url = f"http://{host}/readings.csv?after={after_unix}"
    with urllib.request.urlopen(url, timeout=timeout_s) as response:
        text = response.read().decode("utf-8")
    reader = csv.DictReader(io.StringIO(text))
    if reader.fieldnames != DEVICE_COLUMNS:
        raise ValueError(f"{url} has columns {reader.fieldnames}, expected {DEVICE_COLUMNS}")
    return list(reader)


def to_output_row(device_row: dict[str, str]) -> dict[str, str]:
    started = datetime.datetime.fromtimestamp(int(device_row["unix"])).astimezone()
    return {"time_local": started.isoformat(sep=" ", timespec="minutes"), **device_row}


def read_tail(output: BinaryIO) -> tuple[int, bytes]:
    """The file's last `TAIL_BYTES` bytes, and where they start."""
    size = output.seek(0, os.SEEK_END)
    start = max(0, size - TAIL_BYTES)
    output.seek(start)
    return start, output.read()


def drop_partial_last_line(output: BinaryIO) -> None:
    # A run that was killed while appending can leave half a row behind.
    # Cut it off, so the next row starts on its own line.
    start, tail = read_tail(output)
    if not tail or tail.endswith(b"\n"):
        return
    last_newline = tail.rfind(b"\n")
    if last_newline < 0 and start > 0:
        raise ValueError(f"the last {TAIL_BYTES} bytes of the file have no line break")
    output.truncate(start + last_newline + 1)


def last_collected_unix(output: BinaryIO) -> Optional[int]:
    """The time of the newest row, or None if the file has no rows yet."""
    _, tail = read_tail(output)
    lines = tail.splitlines(keepends=True)
    if not lines or lines[-1] == OUTPUT_HEADER:
        return None
    return int(lines[-1].split(b",", 1)[0])


def append_rows(output: BinaryIO, rows: list[dict[str, str]], with_header: bool) -> None:
    text = io.StringIO(newline="")
    writer = csv.DictWriter(text, fieldnames=OUTPUT_COLUMNS, lineterminator="\n")
    if with_header:
        writer.writeheader()
    writer.writerows(rows)
    output.write(text.getvalue().encode("utf-8"))
    output.flush()
    os.fsync(output.fileno())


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
        default=pathlib.Path.home() / "smoke-detector-readings.csv",
        help="the CSV file that collects all readings (default: %(default)s)",
    )
    parser.add_argument("--timeout", type=float, default=30.0, help="seconds (default: %(default)s)")
    args = parser.parse_args()
    if not args.host:
        parser.error("give --host or set SMOKE_DETECTOR_HOST")

    # "a+b" appends every write at the end, and creates the file if needed.
    with args.output.open("a+b") as output:
        # A second run at the same time waits here, so it cannot append the
        # same rows twice.
        fcntl.flock(output, fcntl.LOCK_EX)
        drop_partial_last_line(output)
        is_empty = output.seek(0, os.SEEK_END) == 0
        after_unix = last_collected_unix(output) or 0

        try:
            device_rows = fetch_device_rows(args.host, after_unix, args.timeout)
        # OSError covers URLError and, on Python 3.9, socket.timeout.
        except (OSError, http.client.HTTPException, ValueError) as error:
            print(f"could not read readings from {args.host}: {error}", file=sys.stderr)
            return 1

        append_rows(output, [to_output_row(row) for row in device_rows], with_header=is_empty)
    print(f"added {len(device_rows)} new readings to {args.output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
