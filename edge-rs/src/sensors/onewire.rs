//! DS18B20 probes through the kernel's w1 sysfs interface.
//!
//! Each probe needs a 750 ms conversion at 12-bit resolution, so reading 15
//! probes one after another takes over 11 s. When the kernel offers
//! `therm_bulk_read`, one write starts every conversion on the bus at once and
//! the reads that follow return immediately.

use super::Poller;
use crate::model::{Fault, ReadResult};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug, Deserialize)]
pub struct Probe {
    pub device_id: String,
}

pub const PLACEHOLDER: &str = "28-000000000000";
/// DS18B20 datasheet range; anything outside it is a corrupted read.
const MIN_C: f64 = -55.0;
const MAX_C: f64 = 125.0;
/// 12-bit conversion time plus margin.
const CONVERSION: Duration = Duration::from_millis(800);
/// 1-Wire family codes of temperature sensors (DS18S20, DS1822, DS18B20, MAX31850).
const FAMILIES: [&str; 4] = ["10-", "22-", "28-", "3b-"];

/// `w1_slave` is two lines: a CRC verdict, then `t=<millidegrees>`.
pub fn parse(text: &str) -> ReadResult {
    let mut lines = text.trim().lines();
    let crc = lines.next().unwrap_or_default();
    if !crc.trim_end().ends_with("YES") {
        return Err(Fault::new("BAD CRC", "probe reply failed its checksum"));
    }
    let value = lines
        .next()
        .and_then(|l| l.split_once("t="))
        .and_then(|(_, t)| t.trim().parse::<i32>().ok())
        .ok_or_else(|| Fault::new("BAD DATA", "no temperature in w1_slave"))?;
    // 85.000 is the DS18B20 power-on value: no conversion has completed.
    if value == 85_000 {
        return Err(Fault::new(
            "BAD DATA",
            "probe returned its 85 C power-on value",
        ));
    }
    let celsius = f64::from(value) / 1000.0;
    if !(MIN_C..=MAX_C).contains(&celsius) {
        return Err(Fault::new(
            "BAD DATA",
            format!("{celsius} C is outside the DS18B20's range"),
        ));
    }
    Ok(celsius)
}

fn valid_id(id: &str) -> bool {
    id.len() <= 20 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// ROM ids of every temperature probe the kernel currently sees, sorted.
pub fn discover(base: &Path) -> Vec<String> {
    let mut ids: Vec<String> = std::fs::read_dir(base)
        .map(|dir| {
            dir.filter_map(|e| e.ok()?.file_name().into_string().ok())
                .filter(|name| FAMILIES.iter().any(|f| name.starts_with(f)) && valid_id(name))
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids
}

pub struct OneWire {
    probes: BTreeMap<String, Probe>,
    /// Sensors whose ROM id is shared with another entry, with the other's name.
    duplicates: HashMap<String, String>,
    base: PathBuf,
    /// False once the kernel has refused a bulk conversion.
    bulk: bool,
}

impl OneWire {
    pub fn new(probes: BTreeMap<String, Probe>, base: PathBuf) -> Self {
        let mut first: HashMap<&str, &str> = HashMap::new();
        let mut duplicates = HashMap::new();
        for (name, probe) in &probes {
            if probe.device_id == PLACEHOLDER {
                continue;
            }
            if let Some(other) = first.insert(&probe.device_id, name) {
                duplicates.insert(name.clone(), other.to_string());
                duplicates.insert(other.to_string(), name.clone());
            }
        }
        OneWire {
            probes,
            duplicates,
            base,
            bulk: true,
        }
    }

    /// Starts a conversion on every probe of every bus master at once.
    fn trigger_bulk(&mut self) -> bool {
        let masters: Vec<PathBuf> = std::fs::read_dir(&self.base)
            .map(|dir| {
                dir.filter_map(|e| e.ok())
                    .filter(|e| e.file_name().to_string_lossy().starts_with("w1_bus_master"))
                    .map(|e| e.path().join("therm_bulk_read"))
                    .collect()
            })
            .unwrap_or_default();
        if masters.is_empty() {
            return false;
        }
        let mut any = false;
        for path in masters {
            match std::fs::write(&path, "trigger") {
                Ok(()) => any = true,
                Err(e) => {
                    eprintln!(
                        "1-wire: bulk conversion unavailable ({}: {e}); reading probes one by one",
                        path.display()
                    );
                    self.bulk = false;
                    return false;
                }
            }
        }
        any
    }
}

impl Poller for OneWire {
    fn name(&self) -> String {
        "1-wire".into()
    }

    fn sensor_ids(&self) -> Vec<String> {
        self.probes.keys().cloned().collect()
    }

    fn refresh(&mut self) {
        if self.bulk && self.trigger_bulk() {
            std::thread::sleep(CONVERSION);
        }
    }

    fn read(&mut self, sensor_id: &str) -> ReadResult {
        let id = &self
            .probes
            .get(sensor_id)
            .ok_or_else(|| Fault::new("NOT SET", "unknown sensor"))?
            .device_id;
        if id == PLACEHOLDER || !valid_id(id) {
            return Err(Fault::new(
                "NOT SET",
                format!("run `airthra-edge discover` and put this probe's ROM id in onewire_map.json (now '{id}')"),
            ));
        }
        if let Some(other) = self.duplicates.get(sensor_id) {
            return Err(Fault::new(
                "NOT SET",
                format!("ROM id {id} is also given to {other}; each probe needs its own"),
            ));
        }
        let text = std::fs::read_to_string(self.base.join(id).join("w1_slave"))
            .map_err(|e| Fault::new("NO PROBE", format!("{id}: {e}")))?;
        parse(&text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_good_bad_and_power_on_replies() {
        let good = "72 01 4b 46 7f ff 0e 10 57 : crc=57 YES\n72 01 4b 46 7f ff 0e 10 57 t=23125\n";
        assert_eq!(parse(good).unwrap(), 23.125);
        assert_eq!(
            parse("x : crc=00 NO\nx t=1\n").unwrap_err().short,
            "BAD CRC"
        );
        assert_eq!(
            parse("x : crc=1c YES\nx t=85000\n").unwrap_err().short,
            "BAD DATA"
        );
        assert_eq!(
            parse("x : crc=1c YES\nx t=127937\n").unwrap_err().short,
            "BAD DATA"
        );
    }

    #[test]
    fn placeholder_and_duplicate_ids_are_reported_as_not_set() {
        let probe = |id: &str| Probe {
            device_id: id.into(),
        };
        let probes = BTreeMap::from([
            ("t".to_string(), probe(PLACEHOLDER)),
            ("a".to_string(), probe("28-0123456789ab")),
            ("b".to_string(), probe("28-0123456789ab")),
        ]);
        let mut bus = OneWire::new(probes, "/nowhere".into());
        assert_eq!(bus.read("t").unwrap_err().short, "NOT SET");
        assert_eq!(bus.read("a").unwrap_err().short, "NOT SET");
        assert_eq!(bus.read("b").unwrap_err().short, "NOT SET");
    }

    #[test]
    fn discovers_probes_and_bulk_reads_from_sysfs() {
        let base = std::env::temp_dir().join(format!("airthra-w1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for id in [
            "28-0000000000b2",
            "28-0000000000a1",
            "w1_bus_master1",
            "00-junk",
        ] {
            std::fs::create_dir_all(base.join(id)).unwrap();
        }
        std::fs::write(
            base.join("28-0000000000a1/w1_slave"),
            "aa : crc=aa YES\naa t=21500\n",
        )
        .unwrap();
        assert_eq!(discover(&base), ["28-0000000000a1", "28-0000000000b2"]);
        let probes = BTreeMap::from([(
            "t".to_string(),
            Probe {
                device_id: "28-0000000000a1".into(),
            },
        )]);
        let mut bus = OneWire::new(probes, base.clone());
        bus.refresh();
        assert_eq!(
            std::fs::read_to_string(base.join("w1_bus_master1/therm_bulk_read")).unwrap(),
            "trigger"
        );
        assert_eq!(bus.read("t").unwrap(), 21.5);
        let _ = std::fs::remove_dir_all(base);
    }
}
