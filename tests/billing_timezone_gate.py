#!/usr/bin/env python
"""Billing hour buckets must not depend on the database session timezone.

Asia/Kolkata is UTC+05:30, so a plain date_trunc('hour', ts) returns buckets on
the half hour. The billing loop looks hours up on the UTC hour, found none, and
billed 0 kg without any error.
"""
from __future__ import annotations

import os
import sys
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

from dotenv import load_dotenv  # noqa: E402
from sqlalchemy import create_engine, text  # noqa: E402

load_dotenv(ROOT / ".env")
from workers.billing_worker import hourly_sensor_data  # noqa: E402

# Uses the seeded plant (readings need a registered sensor) at an hour no real data can have.
PLANT = "goa_pilot_01"
HOUR = datetime(2001, 7, 1, 10, tzinfo=timezone.utc)

engine = create_engine(os.environ["DATABASE_URL"], connect_args={"options": "-c timezone=Asia/Kolkata"})


def clean() -> None:
    with engine.begin() as conn:
        conn.execute(
            text("DELETE FROM readings WHERE plant_id = :p AND sensor_id = 'flow' AND ts >= :a AND ts < :b"),
            {"p": PLANT, "a": HOUR.replace(hour=0), "b": HOUR.replace(hour=23)},
        )


clean()
try:
    with engine.begin() as conn:
        conn.execute(
            text("INSERT INTO readings (ts, plant_id, sensor_id, value, quality_flag) "
                 "VALUES (:ts, :p, 'flow', 200, 'good')"),
            {"ts": HOUR.replace(minute=15), "p": PLANT},
        )
    got = hourly_sensor_data(engine, PLANT, "flow", HOUR.replace(hour=0), HOUR.replace(hour=23))
    assert HOUR in got, f"expected a bucket at {HOUR}, got {list(got)}"
    print("billing timezone gate: PASS")
finally:
    clean()
