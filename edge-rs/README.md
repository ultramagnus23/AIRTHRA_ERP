# airthra-edge (Rust)

Replaces the Python daemon in `edge/` on the Pi. It polls the sensors, shows
them on the SmartElex touchscreen, changes Wi-Fi from that screen, keeps a
local SQLite log and publishes to the same MQTT topics with the same JSON.
The cloud API, workers and frontend are unchanged and still Python/TypeScript.

**Not yet tried on real hardware.** Everything below is tested against
simulators on a development PC.

## The screen

The SmartElex Basic 4.0" is **not a Nextion**. It uses Robu's HMI Editor and
its own protocol ([manual](https://robu.in/wp-content/uploads/2025/01/Robus-HMI-Display-Editor-Guide.pdf)).
The Python `edge/hmi.py` sends Nextion commands, so it cannot drive this screen.

The layout is stored on the screen. `hmi-layout` writes
[hmi/airthra.hmi](hmi/airthra.hmi); open it in the editor, choose Generate
Output, copy the `.TFT` to the root of the SD card and power the screen with the
card inserted. Step by step: [hmi/SCREEN_QUICKSTART.md](hmi/SCREEN_QUICKSTART.md).
([build sheet](hmi/BUILD_SHEET.md), [preview](hmi/preview.svg))

### Wiring

| Screen | Pi |
|---|---|
| VCC | 5V (pin 2) |
| GND | GND (pin 6) |
| TX | GPIO15 / RXD (pin 10) |
| RX | GPIO14 / TXD (pin 8) |

> **Measure the screen's TX voltage first.** The Pi's pins accept 3.3 V only and
> the manual does not state the screen's logic level. If it idles near 5 V, use
> a level shifter or divider.

### Check the link

The manual leaves some behaviour unstated. With the layout on the screen, stop
the service and run:

```bash
HMI_PORT=/dev/serial0 ./target/release/airthra-edge hmi-probe
```

| Question | What to look for |
|---|---|
| Does text appear? | The field counts `TEST 1`, `TEST 2`... If not, retry with `HMI_TERMINATOR=lf`, then `crlf` |
| What does a button send? | `got P000T004I000V...` followed by the decoded event |
| One event per tap? | A tap should give one event with a non-zero value |
| Does a page button (`page_switch`=1) also send? | Either is fine |

## Install on the Pi

1. `sudo raspi-config` → Interface Options: Serial Port (login shell **No**,
   hardware **Yes**) and SPI **Yes**. For 1-Wire add `dtoverlay=w1-gpio,gpiopin=2`
   to `/boot/firmware/config.txt`. Reboot. On a Pi 5, also check which device is
   on GPIO14/15 (`dtparam=uart0=on` gives `/dev/ttyAMA0`).
2. Stop the Python daemon so it releases the serial ports:
   `docker compose -f docker-compose.pi.yml down`
3. Build (from the repo root):
   ```bash
   sudo apt install -y build-essential
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   . "$HOME/.cargo/env"
   cargo build --release --manifest-path edge-rs/Cargo.toml
   ```
4. Install:
   ```bash
   sudo useradd --system --no-create-home -G dialout,spi,gpio airthra
   sudo install -d /opt/airthra-edge/maps
   sudo install edge-rs/target/release/airthra-edge /opt/airthra-edge/
   sudo install -m 644 edge-rs/sensors.json /opt/airthra-edge/
   sudo install -m 644 edge/*_map.json /opt/airthra-edge/maps/
   sudo install -m 600 -o root -g root edge-rs/deploy/airthra-edge.env.example /etc/airthra-edge.env
   sudo install -m 644 edge-rs/deploy/50-airthra-network.rules /etc/polkit-1/rules.d/
   sudo install -m 644 edge-rs/deploy/airthra-edge.service /etc/systemd/system/
   ```
5. If using TLS, copy the broker's CA certificate to the path in
   `MQTT_CA_CERT_PATH`:
   ```bash
   sudo install -m 644 ca.crt /etc/airthra-edge-ca.crt
   ```
   Then edit `/etc/airthra-edge.env`: set `MQTT_HOST` (or nothing is posted)
   and `HMI_ADMIN_PIN` (or Wi-Fi cannot be changed from the screen). Files the
   daemon itself reads (`MQTT_EDGE_PASSWORD_FILE`, client certificate and key)
   must be `root:airthra` mode `640`. Find the real wiring values, then wiring
   faults:
   ```bash
   sudo -u airthra env MAPS_DIR=/opt/airthra-edge/maps /opt/airthra-edge/airthra-edge discover --modbus
   sudo env MAPS_DIR=/opt/airthra-edge/maps /opt/airthra-edge/airthra-edge discover --write
   ```
   ```bash
   sudo -u airthra env MAPS_DIR=/opt/airthra-edge/maps SENSORS_FILE=/opt/airthra-edge/sensors.json /opt/airthra-edge/airthra-edge check
   ```
6. Start: `sudo systemctl enable --now airthra-edge`, logs with
   `journalctl -u airthra-edge -f`.

## The status page

LIVE → STATUS shows what the daemon is doing: whether the broker is connected,
readings sent, queued and recorded, time since the last send, sensors OK and
bad, clock state, uptime, and the six most recent events (times in UTC).

| Event | Meaning |
|---|---|
| `MQTT_HOST unset: no cloud` | Nothing will be posted until `MQTT_HOST` is set |
| `cloud: unreachable` | No network route to the broker, or nothing listening |
| `cloud: TLS failed` | Wrong `ca.crt`, or the broker name is not in its certificate |
| `cloud: login refused` | Wrong MQTT username or password |
| `cloud: no ack, resending` | Broker did not confirm a message; it is kept and resent |

A screen loaded before this page existed needs the new `.TFT`.

## What the screen says when a sensor fails

| Text | Meaning |
|---|---|
| `NOT SET` | Wiring map still has a placeholder (slave 0, fake probe ID, or no entry) |
| `NO PORT` | Serial or SPI device missing |
| `NO REPLY` | Port opened, nothing answered |
| `NO PROBE` | That 1-Wire ID is not on the bus |
| `BAD REG` | Modbus device rejected the register; try `"register_type": "input"` |
| `BAD CRC` / `BAD DATA` | Garbled reply: check wiring, baud, termination |
| `FAULT` | PT100 amplifier fault |
| `LOOP LOW` / `LOOP HI` | 4-20 mA loop below 3.6 mA (open, dead transmitter) or above 21 mA (short) |
| `NO ECHO` / `TOO NEAR` | Ultrasonic level: no surface found, or the liquid is closer than about 25 cm |
| `RANGE!` / `STUCK!` | Value outside its range, or a temperature probe repeating itself |
| `OLD` | No update for 30 seconds |
| `CLOCK BAD` (top line) | Pi clock is wrong; readings are shown but not recorded |

## Wi-Fi from the screen

Changing the network is locked behind `HMI_ADMIN_PIN`. WI-FI → SCAN shows
`ENTER PIN`; go to PASSWORD, type the PIN (it is never shown, even with SHOW)
and press JOIN. The screen stays unlocked for 5 minutes after the last touch.
Three wrong PINs lock the keypad for a minute, doubling with each further
wrong PIN up to an hour. With no PIN set, the screen cannot change Wi-Fi.

Once unlocked: SCAN → tap a network → PASSWORD → type → JOIN. If joining fails
the previous network is restored. Joining a different network drops remote
(SSH) sessions. The password is handed to `nmcli` on its standard input, so it
never appears in the process list.

## Finding the real wiring values

Map entries the installer has not filled in show `NOT SET` instead of a made-up
value. `airthra-edge discover` (service stopped) finds what is connected:

| What | How |
|---|---|
| DS18B20 probes | Lists every ROM id with its live temperature; `--write` fills placeholder ids in `onewire_map.json` (a `.bak` is kept). Warm one probe in your hand to tell which is which |
| Serial adapters | Lists `ttyUSB`/`ttyACM` ports with their stable `/dev/serial/by-id` names. Use those in the maps: `ttyUSB` numbers can swap on reboot |
| PMS7003 | Finds the adapter streaming its frames |
| Modbus (`--modbus`) | Scans addresses 1-247 on every bus and lists those that answer |

## Accuracy

- Modbus registers of one device are read in a single block per cycle, with one
  retry on noise, and proper 3.5-character frame gaps. `baud` can be set per bus.
- Waveshare 4-20 mA channels (`"signal": "4-20mA"`) are checked against NAMUR
  NE43: below 3.6 mA shows `LOOP LOW` (open loop, dead transmitter), above
  21 mA `LOOP HI`, instead of a plausible-looking wrong number.
- PT100: full Callendar-Van Dusen (IEC 60751) below 0 C as well as above, 2/3/4
  wire and 50/60 Hz filter settings, decoded fault bits, latched faults cleared.
  Set `r_ref` to the value printed on each board.
- DS18B20: every probe converts at once (`therm_bulk_read`), so 15 probes take
  under a second per cycle instead of 11 s. Values outside -55..125 C and
  duplicated ROM ids are rejected.
- `sensors.json` accepts `cal_scale` / `cal_offset` (two-point field
  calibration against a reference instrument) and `median` (odd window; 3
  removes single-sample spikes on the 4-20 mA loops).

## Relays

```bash
sudo systemctl stop airthra-edge   # the bus is opened exclusively
airthra-edge relay relay3_cems_pump on --bus /dev/ttyUSB0
```

The module's echo is checked, so success means the module confirmed the write.
`relay4_damper_magnet` is the NC fail-safe (ON holds the damper closed) and
needs `--yes-i-know-this-is-the-damper`. Relays 1 and 2 are the 12 V valves
and `relay5_magnet` the 5 V magnet. Relays are never driven by the screen,
MQTT or any network input.

## Waveshare channel modes and pH

```bash
sudo systemctl stop airthra-edge
airthra-edge analog-mode --bus /dev/ttyUSB0          # show AI1..AI8
airthra-edge analog-mode 8 0-5v --bus /dev/ttyUSB0   # pH board on AI8
airthra-edge ph-cal 2510 3050                         # mV in pH 7 and pH 4 buffer
```

A voltage channel also needs its jumper inside the case removed.

## Exporting the local log

```bash
airthra-edge export --from 2026-11-29 --to 2026-11-30 --sensor PT_05 > pt05.jsonl
```

## Differences from the Python daemon

- The sensor list comes from `sensors.json`, not Postgres. The Pi no longer
  needs database access. Update the file when sensors change.
- No web dashboard: it served every reading unauthenticated on port 8080. Use
  the screen's status page, `export`, or the cloud.
- MQTT TLS requires a broker certificate with a subjectAltName. Re-run
  `MQTT_CN=<broker host> bash docker/mosquitto/gen_certs.sh`, redeploy the
  broker certificate and copy the new `ca.crt` to the Pi.
- Security notes: [SECURITY.md](SECURITY.md).

## Develop

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo run -- run --mock        # from the repo root
cargo run -- hmi-layout        # regenerate the build sheet and preview
```
