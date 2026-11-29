# Security of the edge daemon

Source review of `edge-rs/` (daemon, screen, Wi-Fi, MQTT, deploy files) done
on 2026-11-29. It was a static review plus the unit and simulator tests; nothing
has yet been tried on the Pi itself.

## Who can reach the daemon

| Who | Through | What they could do before | Now |
|---|---|---|---|
| Anyone at the panel | Touchscreen | Scan and join any Wi-Fi network, including one they control, cutting off SSH and (with TLS off) seeing the MQTT login | Wi-Fi changes need `HMI_ADMIN_PIN`; 3 wrong tries lock the keypad, doubling up to an hour; no PIN set means no Wi-Fi changes at all. The PIN is never echoed and is compared in constant time |
| Any local user on the Pi | `/proc/<pid>/cmdline` | Read the Wi-Fi password while `nmcli` was joining | Password goes to `nmcli --ask` on stdin |
| Anyone on the network path | MQTT | If `MQTT_USE_TLS` was unset, TLS was off: login and readings in plain text, readings forgeable | TLS is the default. Plaintext to a non-local broker is refused unless `MQTT_ALLOW_PLAINTEXT=true`. Optional client certificates (`MQTT_CLIENT_CERT_PATH`/`KEY_PATH`) |
| Anyone on the LAN | HTTP | The Python daemon served all readings and full exports unauthenticated on port 8080 | No listening socket at all. The daemon only makes outbound connections |
| The broker | MQTT | Nothing: the daemon subscribes to no topic | Unchanged. Relays cannot be driven from MQTT, the screen or any network input |
| A compromised daemon | The OS | Ran with a basic systemd sandbox | No capabilities, syscall filter, device allow-list (serial and SPI only), read-only filesystem except its state directory, private `/tmp`, memory and task limits, `umask 077` |

## Inputs checked

- **Screen serial input** (`hmi/protocol.rs`): the parser keeps at most one
  partial frame, skips garbage, and only acts on widgets in the layout.
  Strings sent to the screen are reduced to printable ASCII.
- **Modbus, PMS7003, 1-Wire, SPI replies**: lengths come from our own request,
  CRCs and checksums are verified, out-of-range values are rejected, and a read
  is time-limited. A failing device cannot block the other buses.
- **Wi-Fi names from scans**: passed to `nmcli` as separate arguments, never
  through a shell; names starting with `-`, containing control characters or
  longer than 32 bytes are refused.
- **Commissioning commands** (`discover`, `relay`, `export`): local only.
  `export` binds its arguments as SQL parameters and accepts only timestamp
  characters. `relay` opens the bus exclusively and requires an explicit flag
  for the damper's fail-safe relay.

## Secrets

- `/etc/airthra-edge.env` is `root:root 600`; systemd reads it.
- `MQTT_EDGE_PASSWORD_FILE` and `HMI_ADMIN_PIN_FILE` let secrets live in a
  separate file instead (`root:airthra 640`).
- The Wi-Fi password type never prints in logs or debug output.

## Left open

- The polkit rule lets the service user modify any NetworkManager connection
  (polkit cannot narrow it to Wi-Fi). If the daemon were compromised it could
  change wired or VPN profiles.
- Physical access to the Pi (SD card, USB, GPIO) is outside what software can
  protect. Put the Pi in a locked enclosure.
- No `cargo audit` was available offline. Run `cargo install cargo-audit &&
  cargo audit` in CI; dependency versions are pinned in `Cargo.lock`.
- `nmcli --ask` reading the password from stdin, and the systemd device
  allow-list, need a check on the real Pi (see README, Install).
