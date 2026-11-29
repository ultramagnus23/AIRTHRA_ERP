//! Commissioning commands: find the real wiring values, switch a relay,
//! export the local log. None of these run inside the daemon.

use crate::sensors::{load_map, modbus, onewire, pms7003};
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const W1_DEVICES: &str = "/sys/bus/w1/devices";

/// Serial adapters, with their stable `/dev/serial/by-id` names when the
/// kernel provides them. `ttyUSB0` and `ttyUSB1` can swap on reboot; the
/// by-id names never do, so they belong in the wiring maps.
pub fn serial_ports() -> Vec<(String, Option<String>)> {
    let mut by_id: BTreeMap<PathBuf, String> = BTreeMap::new();
    if let Ok(dir) = std::fs::read_dir("/dev/serial/by-id") {
        for entry in dir.flatten() {
            if let Ok(target) = std::fs::canonicalize(entry.path()) {
                by_id.insert(target, entry.path().display().to_string());
            }
        }
    }
    let mut ports: Vec<(String, Option<String>)> = std::fs::read_dir("/dev")
        .map(|dir| {
            dir.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
                    name.is_some_and(|n| n.starts_with("ttyUSB") || n.starts_with("ttyACM"))
                })
                .map(|p| {
                    let stable = by_id.get(&p).cloned();
                    (p.display().to_string(), stable)
                })
                .collect()
        })
        .unwrap_or_default();
    ports.sort();
    ports
}

/// Fills placeholder ROM ids in `onewire_map.json` with probes not yet
/// assigned, in the order the placeholders appear. Returns what was assigned.
/// The file is edited as text so its comments and order survive.
pub fn assign_probes(map_text: &str, found: &[String]) -> (String, Vec<String>) {
    let used: BTreeSet<&str> = found
        .iter()
        .map(String::as_str)
        .filter(|id| map_text.contains(&format!("\"{id}\"")))
        .collect();
    let mut free = found.iter().filter(|id| !used.contains(id.as_str()));
    let placeholder = format!("\"{}\"", onewire::PLACEHOLDER);
    let mut out = String::with_capacity(map_text.len());
    let mut assigned = Vec::new();
    let mut rest = map_text;
    while let Some(at) = rest.find(&placeholder) {
        out.push_str(&rest[..at]);
        match free.next() {
            Some(id) => {
                out.push_str(&format!("\"{id}\""));
                assigned.push(id.clone());
            }
            None => out.push_str(&placeholder),
        }
        rest = &rest[at + placeholder.len()..];
    }
    out.push_str(rest);
    (out, assigned)
}

/// Writes a file by replacing it atomically, keeping a `.bak` of the old one.
fn replace_file(path: &Path, text: &str) -> Result<()> {
    let backup = path.with_extension("json.bak");
    std::fs::copy(path, &backup).with_context(|| format!("backing up {}", path.display()))?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, text)?;
    std::fs::rename(&temporary, path)?;
    println!(
        "  wrote {} (previous copy in {})",
        path.display(),
        backup.display()
    );
    Ok(())
}

/// True if any Modbus device answers at `slave`, even with an exception.
fn modbus_present(port: &mut dyn serialport::SerialPort, baud: u32, slave: u8) -> bool {
    match modbus::transact(port, baud, slave, 0x03, 0, 1) {
        Ok(_) => true,
        Err(f) => f.short == "BAD REG",
    }
}

pub fn discover(maps: &Path, write: bool, scan_modbus: bool, skip: &[String]) -> Result<()> {
    println!("== 1-Wire probes ({W1_DEVICES})");
    let found = onewire::discover(Path::new(W1_DEVICES));
    if found.is_empty() {
        println!("  none found. Is `dtoverlay=w1-gpio,gpiopin=2` in config.txt?");
    }
    let onewire_path = maps.join("onewire_map.json");
    let text = std::fs::read_to_string(&onewire_path).unwrap_or_default();
    for id in &found {
        let mapped = text.contains(&format!("\"{id}\""));
        let celsius = std::fs::read_to_string(Path::new(W1_DEVICES).join(id).join("w1_slave"))
            .ok()
            .and_then(|t| onewire::parse(&t).ok())
            .map_or_else(|| "no reading".to_string(), |t| format!("{t:.3} C"));
        println!(
            "  {id}  {celsius:>10}  {}",
            if mapped { "mapped" } else { "NOT MAPPED" }
        );
    }
    let (updated, assigned) = assign_probes(&text, &found);
    if !assigned.is_empty() {
        println!(
            "  {} unmapped probe(s) can fill placeholders: {}",
            assigned.len(),
            assigned.join(", ")
        );
        println!("  Warm one probe in your hand and rerun to see which reading rises: that tells you its label.");
        if write {
            replace_file(&onewire_path, &updated)?;
        } else {
            println!(
                "  rerun with --write to put them in {}",
                onewire_path.display()
            );
        }
    }

    println!("\n== Serial adapters");
    let ports = serial_ports();
    if ports.is_empty() {
        println!("  none found");
    }
    let modbus_buses: BTreeSet<String> =
        load_map::<modbus::Register>(&maps.join("modbus_map.json"))
            .unwrap_or_default()
            .into_values()
            .map(|r| r.bus)
            .collect();
    for (path, stable) in &ports {
        println!(
            "  {path}  {}",
            stable.as_deref().unwrap_or("(no by-id name)")
        );
    }

    println!("\n== PMS7003 (looking for its 0x42 0x4D frames at 9600 baud)");
    for (path, stable) in &ports {
        if skip.contains(path) || modbus_buses.contains(path) {
            continue;
        }
        let Ok(mut port) = serialport::new(path, 9600)
            .timeout(Duration::from_millis(2500))
            .open()
        else {
            println!("  {path}: busy or unreadable (stop the service first)");
            continue;
        };
        match pms7003::read_once(&mut port) {
            Some([pm1, pm25, pm10]) => println!(
                "  {path}: PMS7003 found, PM1.0 {pm1} PM2.5 {pm25} PM10 {pm10} ug/m3. Use \"device\": \"{}\"",
                stable.as_deref().unwrap_or(path)
            ),
            None => println!("  {path}: no PMS7003 frames"),
        }
    }

    if scan_modbus {
        let mut buses: BTreeSet<String> = modbus_buses.clone();
        buses.extend(ports.iter().map(|(p, _)| p.clone()));
        for bus in buses {
            if skip.contains(&bus) {
                continue;
            }
            println!("\n== Modbus devices on {bus} at 9600 baud (slaves 1-247, ~1 minute)");
            let Ok(mut port) = serialport::new(&bus, 9600)
                .timeout(Duration::from_millis(120))
                .open()
            else {
                println!("  cannot open {bus} (stop the service first)");
                continue;
            };
            let found: Vec<u8> = (1..=247)
                .filter(|&slave| modbus_present(port.as_mut(), 9600, slave))
                .collect();
            if found.is_empty() {
                println!("  nothing answered. Check A/B polarity, 120 ohm termination and baud.");
            } else {
                println!("  answered: {found:?}");
            }
        }
    } else {
        println!("\nAdd --modbus to scan the RS-485 buses for device addresses.");
    }
    Ok(())
}

/// The 12 V Modbus relay module (slave 2), from schematic sheet 6.
pub const RELAY_SLAVE: u8 = 2;
pub const RELAYS: [(&str, u16, bool); 6] = [
    ("relay1_solenoid1", 0, false),
    ("relay2_solenoid2", 1, false),
    ("relay3_cems_pump", 2, false),
    // NC fail-safe: ON holds the damper closed, OFF (or power loss) opens it.
    ("relay4_damper_magnet", 3, true),
    ("relay5_koh_solenoid", 4, false),
    ("relay6_contactor", 5, false),
];

/// Switches one relay. The serial port is opened exclusively, so this fails
/// cleanly while the daemon is polling the same bus.
pub fn relay(name: &str, state: &str, bus: &str, damper_confirmed: bool) -> Result<()> {
    let Some(&(_, coil, critical)) = RELAYS.iter().find(|(n, _, _)| *n == name) else {
        let names: Vec<&str> = RELAYS.iter().map(|r| r.0).collect();
        bail!("unknown relay {name}; choose one of {}", names.join(", "));
    };
    let on = match state {
        "on" => true,
        "off" => false,
        other => bail!("state {other}: use on or off"),
    };
    if critical && !damper_confirmed {
        bail!(
            "REFUSING: {name} is the damper's fail-safe (NC). ON holds the damper CLOSED, \
             OFF lets it OPEN. Re-run with --yes-i-know-this-is-the-damper if you mean it."
        );
    }
    let mut port =
        modbus::open(bus, 9600).map_err(|f| anyhow::anyhow!("{}: {}", f.short, f.detail))?;
    modbus::write_coil(port.as_mut(), 9600, RELAY_SLAVE, coil, on)
        .map_err(|f| anyhow::anyhow!("{}: {}", f.short, f.detail))?;
    println!("{name} (coil {coil}) is now {state}; the relay module confirmed the write");
    Ok(())
}

/// Accepts a date or timestamp prefix such as `2026-11-29` or `2026-11-29T10:00`.
pub fn timestamp_bound(text: &str) -> Result<String> {
    let ok = text.len() >= 4
        && text.len() <= 32
        && text
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '-' | ':' | 'T' | '.' | '+'));
    if !ok {
        bail!("{text}: give a UTC date or time like 2026-11-29 or 2026-11-29T10:00");
    }
    Ok(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_placeholders_in_order_without_reusing_mapped_probes() {
        let text = r#"{"_c": "x", "a": {"device_id": "28-000000000000"}, "b": {"device_id": "28-00000000000b"}, "c": {"device_id": "28-000000000000"}}"#;
        let found = vec!["28-00000000000a".to_string(), "28-00000000000b".to_string()];
        let (out, assigned) = assign_probes(text, &found);
        assert_eq!(assigned, ["28-00000000000a"]);
        assert!(out.contains(r#""a": {"device_id": "28-00000000000a"}"#));
        assert!(out.contains(r#""c": {"device_id": "28-000000000000"}"#));
        assert!(out.starts_with(r#"{"_c": "x""#));
    }

    #[test]
    fn relay_guards() {
        assert!(relay("relay4_damper_magnet", "on", "/nowhere", false)
            .unwrap_err()
            .to_string()
            .contains("REFUSING"));
        assert!(relay("nope", "on", "/nowhere", false).is_err());
        assert!(relay("relay1_solenoid1", "maybe", "/nowhere", false).is_err());
        assert!(timestamp_bound("2026-11-29T10:00").is_ok());
        assert!(timestamp_bound("x' OR 1=1").is_err());
    }
}
