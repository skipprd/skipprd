"""Compare Iceberg event_ts cells to a POSIX epoch second.

DuckDB `iceberg_scan` prints a timestamp column as UTC `YYYY-MM-DD HH:MM:SS`
(optionally quoted). The same value may still appear as an integer string when
the column stayed numeric. Both are the same instant.
"""

from __future__ import annotations

from datetime import datetime, timezone

_TIMESTAMP_FORMATS = (
    "%Y-%m-%d %H:%M:%S",
    "%Y-%m-%d %H:%M:%S.%f",
    "%Y-%m-%dT%H:%M:%S",
    "%Y-%m-%dT%H:%M:%SZ",
    "%Y-%m-%dT%H:%M:%S.%fZ",
)


def event_ts_equals_epoch(displayed: str, epoch: int) -> bool:
    text = displayed.strip().strip("'\"")
    if text == str(epoch):
        return True
    if text.endswith("+00") or text.endswith("+00:00"):
        text = text.rsplit("+", 1)[0]
    for fmt in _TIMESTAMP_FORMATS:
        try:
            parsed = datetime.strptime(text, fmt)
        except ValueError:
            continue
        instant = parsed.replace(tzinfo=timezone.utc)
        if int(instant.timestamp()) == epoch:
            return True
    return False
