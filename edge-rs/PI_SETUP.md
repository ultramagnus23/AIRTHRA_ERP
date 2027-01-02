# Pi setup: flash, wire, run

Target: Raspberry Pi 4. Not yet tried on real hardware, including the Linux
build of this code. Do the stages in order; each one works without the next.

**Power off the Pi and the 24 V supply before changing any wiring.**

## 1. Flash the SD card (on the PC)

1. Raspberry Pi Imager → Raspberry Pi 4 → **Raspberry Pi OS Lite (64-bit)**,
   Bookworm or newer.
2. In the OS settings set a hostname (`airthra-pi`), your own username and
   password, Wi-Fi name, password and country, and enable SSH.
3. Write, insert in the Pi, power on, wait two minutes.

## 2. Copy the code (PowerShell, in the repo folder)

Until the changes are committed and pushed, `git clone` will not include them.
Copy them directly; replace `USER` with the username from step 1.

```powershell
tar -czf $env:TEMP\airthra-pi.tgz --exclude=target --exclude=data --exclude=cache --exclude=__pycache__ edge edge-rs
```

```powershell
scp $env:TEMP\airthra-pi.tgz USER@airthra-pi.local:
```

```powershell
ssh USER@airthra-pi.local
```

## 3. Prepare the Pi

```bash
mkdir -p airthra && tar -xzf airthra-pi.tgz -C airthra && cd airthra
sudo raspi-config nonint do_serial_cons 1    # no login shell on the UART
sudo raspi-config nonint do_serial_hw 0      # UART on (screen)
sudo raspi-config nonint do_spi 0            # SPI on (PT100 boards)
echo "dtoverlay=w1-gpio,gpiopin=2" | sudo tee -a /boot/firmware/config.txt
sudo reboot
```

## 4. Build and install (on the Pi, after reconnecting)

```bash
cd airthra
sudo apt update && sudo apt install -y build-essential curl
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
. "$HOME/.cargo/env"
cargo build --release --locked --manifest-path edge-rs/Cargo.toml
```

```bash
sudo useradd --system --no-create-home -G dialout,spi,gpio airthra
sudo install -d /opt/airthra-edge/maps
sudo install edge-rs/target/release/airthra-edge /opt/airthra-edge/
sudo install -m 644 edge-rs/sensors.json /opt/airthra-edge/
sudo install -m 644 edge/*_map.json edge/interlocks.json /opt/airthra-edge/maps/
sudo install -m 600 edge-rs/deploy/airthra-edge.env.example /etc/airthra-edge.env
sudo install -m 644 edge-rs/deploy/50-airthra-network.rules /etc/polkit-1/rules.d/
sudo install -m 644 edge-rs/deploy/airthra-edge.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now airthra-edge
journalctl -u airthra-edge -f
```

With nothing wired, every sensor reports why it fails. That is expected.
If the old Python container is on this Pi, stop it first:
`docker compose -f docker-compose.pi.yml down`.

The check command, used after wiring each group (stop the service first so the
two do not share the serial ports):

```bash
sudo systemctl stop airthra-edge
sudo -u airthra env MAPS_DIR=/opt/airthra-edge/maps SENSORS_FILE=/opt/airthra-edge/sensors.json /opt/airthra-edge/airthra-edge check
sudo systemctl start airthra-edge
```

Edit wiring maps in `/opt/airthra-edge/maps/`, then restart the service.

## 5. Wiring

### Touchscreen (SmartElex 4.0")

| Screen | Pi pin |
|---|---|
| VCC | 2 (5V) |
| GND | 6 |
| TX | 10 (GPIO15, RXD) |
| RX | 8 (GPIO14, TXD) |

Measure the screen's TX voltage before connecting it. Near 5 V needs a level
shifter. Load the layout as in
[hmi/SCREEN_QUICKSTART.md](hmi/SCREEN_QUICKSTART.md).

### DS18B20 temperature probes (15)

| Probe wire | Pi pin |
|---|---|
| Data | 3 (GPIO2) |
| VDD | 17 (**3.3V**, not 5V) |
| GND | 14 |

All share the three wires (as wired on site, 27 Dec 2026). GPIO2 has a 1.8 kΩ
pull-up on the board, and a 4.7 kΩ resistor from pin 3 to 3.3 V is fitted too.
`/boot/firmware/config.txt` must have exactly one line
`dtoverlay=w1-gpio,gpiopin=2` (not `gpiopin=4`), and I2C must stay off. Check the
wire colours on your probes' datasheet. Connect **one new probe at a time**:

```bash
ls /sys/bus/w1/devices
```

Each new `28-...` entry is that probe. Put it in `onewire_map.json` and label
the probe.

### PT100 probes on MAX31865 (TE_08, TE_09)

| Board | Pi pin |
|---|---|
| VIN | 17 (3.3V) |
| GND | 20 |
| CLK | 23 |
| SDO | 21 |
| SDI | 19 |
| CS, TE_08 board | 24 (CE0) |
| CS, TE_09 board | 26 (CE1) |

The software is set for **3-wire** PT100: set the board's solder jumpers to
match. The parts list mentions 4-wire cable, so confirm which you have; 4-wire
needs a one-bit change in `src/sensors/max31865.rs`. Read the reference
resistor on each board (`431` = 430 Ω) and set `r_ref` in `max31865_map.json`.

### RS-485 devices (two USB adapters)

Connect A to A, B to B, and signal ground. If a bus is silent, swap A and B.
All devices must use **9600 baud, 8N1**, and each address on a bus must be
unique.

| Adapter | Device | Address | Sensors |
|---|---|---|---|
| 1 | Waveshare 8-ch analog | 1 | IN1 `PT_01`, IN2 `PT_05`, IN3 `PT_08`, IN4 `LE_01`, IN7 `o2_pct` |
| 1 | SO2 inlet | 3 (confirm register) | `SO2_in` |
| 1 | SO2 outlet | 4 (confirm register) | `SO2_out` |
| 1 | Waveshare 8-ch analog | 1 | IN8 `pH` (0-5 V mode, see below) |
| 2 | not yet known | **set in the map** | `temp_C`, `flow` |

Take each address, register, data type and scale from that device's datasheet.
The relay module (address 2) is not driven by the daemon, only by the `relay`
command: relays 1 and 2 are the 12 V valves, relay 4 the damper magnet and
relay 5 the 5 V magnet.

For the 4-20 mA transmitters, follow the Waveshare module's manual for loop
power and set the channels to 4-20 mA mode. The map expects raw microamps
(4000 to 20000).

USB port numbers can swap after a reboot. Use stable names in the maps:

```bash
ls -l /dev/serial/by-id/
```

Put the full `/dev/serial/by-id/...` path in `bus`. Identical adapters without
serial numbers need `/dev/serial/by-path/` instead.

### pH board on Waveshare IN8

The pH board (pH-4502C type) gives 0 to 5 V, about 2.5 V at pH 7. V+ to 5 V,
G to GND, Po to the Waveshare's AI8+, AI8- to GND. Channel 8 must read
voltage:

1. Power off, open the Waveshare case and **remove channel 8's jumper** (on =
   current, off = voltage).
2. With the service stopped, set the channel's mode and check all eight:
   ```bash
   sudo -u airthra /opt/airthra-edge/airthra-edge analog-mode 8 0-5v --bus /dev/serial/by-id/BUS-1-NAME
   ```
3. Calibrate: put the probe in pH 7 buffer and note the millivolts, then pH 4.
   `airthra-edge ph-cal MV7 MV4` prints the `scale` and `offset` for the `pH`
   entry in `modbus_map.json`. To see millivolts, set the `pH` entry's scale to
   1 and offset to 0 for the readings, then put the printed values back.

### Sensors on the GPIO header (`gpio_map.json`)

Pins in the map are BCM GPIO numbers. 3.3 V only: the Pi's pins are not 5 V
tolerant.

| Sensor | Wiring (header pin) | Map entry |
|---|---|---|
| Flow 1 (YF-S201) | red 1 (3.3 V), black 9, yellow 11 (GPIO17) | `flow_1`, L/min |
| Flow 2 (YF-S201) | red 1, black 9, yellow 13 (GPIO27) | `flow_2`, L/min |
| KOH tank ultrasonic | VCC 1, GND 20, Trig 22 (GPIO25), Echo 18 (GPIO24) | `level_KOH_tank`, % |
| K2SO3 tote ultrasonic | VCC 1, GND 20, Trig 36 (GPIO16), Echo 38 (GPIO20) | `level_K2SO3_tank`, % |
| Float switches 1 to 4 | one wire each to 29, 31, 37, 35 (GPIO5, 6, 26, 19), other wires to 39 (GND) | `float_1..4`, 1 = liquid at the float |

Floats 1 (low) and 2 (high) go in the separator, both clamped to one
stilling pipe so their heights stay fixed. Floats 3 and 4 are not placed yet,
so `interlocks.json` doesn't use them.

Each float needs both of its wires: one on its GPIO pin, one on GND. Set
`closes_when` per float: `lifted` if its contact closes as the liquid lifts it,
`dropped` if it opens. Use `dropped` for the high float of each tank, so a
broken wire reads "full". Check each float with `airthra-edge check` while
lifting it by hand.

The ultrasonic levels read `NOT SET` until `empty_cm` and `full_cm` are set:
the distance from the sensor face to the liquid with the tank empty and full.
`check` prints the distance it measures, so read it with the tank at a known
level. The sensor cannot see closer than about 25 cm.

### Motor interlocks (`interlocks.json`)

`interlocks.json` says which reading slows or stops which motor. Every relay
contact it uses switches a **control circuit only**, never motor power:

- **Starter (direct-on-line) motor**: the relay's COM and NO go in series with
  the starter's Stop button, in the contactor coil circuit. Relay ON lets the
  motor run once someone presses Start; relay OFF drops the contactor, and the
  motor stays stopped until Start is pressed again.
- **Motor on a VFD**: the run-permit relay's COM and NO go in series with the
  drive's stop/enable input (3-wire control, or an "external stop" input set
  to coast to stop). A second relay across a multi-speed input selects the
  drive's preset slow speed.

The mains side of every starter and drive is for a licensed electrician to
wire and check. Check each relay's contact rating against the coil voltage it
switches; a 415 V coil needs an interposing relay.

The relay module keeps its last state if the Pi dies, so these software
interlocks cannot stop a motor when the Pi is dead. Wire dry-run and
overpressure protection for the screw pump directly as well (a low-level float
or pressure switch in series with the same stop circuit).

    # print the plan and what each motor would do now (stop the service first:
    # it reads every sensor once)
    sudo -u airthra env MAPS_DIR=/opt/airthra-edge/maps SENSORS_FILE=/opt/airthra-edge/sensors.json /opt/airthra-edge/airthra-edge interlocks
    # clear latched trips on the running daemon once the cause is fixed
    sudo -u airthra env MAPS_DIR=/opt/airthra-edge/maps DATA_DIR=/var/lib/airthra-edge /opt/airthra-edge/airthra-edge trip-reset P-101

With `INTERLOCKS_ARMED` unset the daemon only shows and logs what it would do
(`P-101 would STOP`). Watch it on the running plant first, then set
`INTERLOCKS_ARMED=true` in the env file. Every motor is held stopped for
`startup_hold_s` after the daemon starts, and a reading that is missing,
faulty or older than `stale_s` counts as bad data.

### PMS7003 (its own USB-to-TTL adapter, 3.3 V logic)

Sensor VCC → 5V, GND → GND, sensor TXD → adapter RXD. Put the adapter's path in
all three entries of `pms7003_map.json`.

## 6. Post to the cloud

The Render broker is private, so the Pi cannot reach it. For a first test, run
the stack on a PC on the same network. Needs Docker Desktop running.

On the PC (replace `PC_IP`). Regenerating certificates replaces the old ones:

```powershell
$env:MQTT_CN="PC_IP"; $env:MSYS_NO_PATHCONV="1"; & "C:\Program Files\Git\bin\bash.exe" docker/mosquitto/gen_certs.sh
```

```powershell
docker compose up -d
```

```powershell
python -m venv .venv; .venv\Scripts\pip install -r requirements.txt
```

```powershell
.venv\Scripts\python -m alembic upgrade head
```

```powershell
.venv\Scripts\python seed/seed.py
```

```powershell
.venv\Scripts\python ingest/service.py
```

Allow inbound TCP 8883 on private networks in Windows Firewall. Change the
development MQTT passwords before using any network you do not control:

```powershell
docker compose exec mosquitto mosquitto_passwd /mosquitto/config/passwd goa_pilot_01_edge
```

```powershell
docker compose restart mosquitto
```

Copy the certificate (public file only, never `ca.key`):

```powershell
scp docker/mosquitto/certs/ca.crt USER@airthra-pi.local:
```

On the Pi:

```bash
sudo install -m 644 ~/ca.crt /etc/airthra-edge-ca.crt
sudo nano /etc/airthra-edge.env   # MQTT_HOST=PC_IP, username, password
sudo systemctl restart airthra-edge
```

The screen's status page should show `CLOUD OK` and `SENT` rising.
