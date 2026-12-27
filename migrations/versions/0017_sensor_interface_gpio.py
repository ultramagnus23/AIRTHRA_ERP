"""Add 'gpio' to sensors.interface's allowed values, for the sensors wired
straight to the Raspberry Pi's GPIO header on site on 27 Dec 2026: two
YF-S201 flow meters, two JSN-SR04T ultrasonic tank levels and three
conductive level probes (see edge/gpio_map.json).
"""
from __future__ import annotations

from alembic import op

revision = "0017_sensor_interface_gpio"
down_revision = "0016_sensor_interface_spi"
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.execute("ALTER TABLE sensors DROP CONSTRAINT IF EXISTS sensors_interface_check;")
    op.execute(
        """
        ALTER TABLE sensors ADD CONSTRAINT sensors_interface_check
        CHECK (interface IN ('modbus', 'onewire', 'pms7003', 'spi', 'gpio', 'unconfirmed'));
        """
    )


def downgrade() -> None:
    op.execute("UPDATE sensors SET interface = 'unconfirmed' WHERE interface = 'gpio';")
    op.execute("ALTER TABLE sensors DROP CONSTRAINT IF EXISTS sensors_interface_check;")
    op.execute(
        """
        ALTER TABLE sensors ADD CONSTRAINT sensors_interface_check
        CHECK (interface IN ('modbus', 'onewire', 'pms7003', 'spi', 'unconfirmed'));
        """
    )
