//! PT100 probes on MAX31865 SPI amplifiers.

use super::Poller;
use crate::model::{Fault, ReadResult};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    /// Chip select: 0 = CE0 (pin 24), 1 = CE1 (pin 26).
    pub cs: u8,
    /// Reference resistor on the breakout, in ohms. Read it off the board
    /// (usually "431" or "4300"); every 1 ohm of error is ~0.6 C at 100 C.
    #[serde(default = "r_ref")]
    pub r_ref: f64,
    #[serde(default = "r0")]
    pub r0: f64,
    /// 2, 3 or 4 wire probe. The board's solder jumpers must match.
    #[serde(default = "three")]
    pub wires: u8,
    /// Mains frequency to reject: 50 (India, Europe) or 60.
    #[serde(default = "fifty")]
    pub filter_hz: u16,
}

fn r_ref() -> f64 {
    430.0
}
fn r0() -> f64 {
    100.0
}
fn three() -> u8 {
    3
}
fn fifty() -> u16 {
    50
}

const VBIAS: u8 = 0x80;
const AUTO: u8 = 0x40;
const THREE_WIRE: u8 = 0x10;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const FAULT_CLEAR: u8 = 0x02;
const FILTER_50HZ: u8 = 0x01;

/// Vbias on, automatic conversion, wiring and mains filter. Without the
/// automatic-conversion bit the chip never updates its result registers.
pub fn config(probe: &Probe) -> Result<u8, Fault> {
    let wiring = match probe.wires {
        2 | 4 => 0,
        3 => THREE_WIRE,
        n => return Err(Fault::new("BAD MAP", format!("wires {n}: use 2, 3 or 4"))),
    };
    let filter = match probe.filter_hz {
        50 => FILTER_50HZ,
        60 => 0,
        n => {
            return Err(Fault::new(
                "BAD MAP",
                format!("filter_hz {n}: use 50 or 60"),
            ))
        }
    };
    Ok(VBIAS | AUTO | wiring | filter)
}

const A: f64 = 3.9083e-3;
const B: f64 = -5.775e-7;
const C: f64 = -4.183e-12;

/// Resistance of an IEC 60751 platinum RTD at `t` C.
pub fn ohms_at(t: f64, r0: f64) -> f64 {
    let below = if t < 0.0 {
        C * (t - 100.0) * t.powi(3)
    } else {
        0.0
    };
    r0 * (1.0 + A * t + B * t * t + below)
}

/// Callendar-Van Dusen (IEC 60751) inverted: exact quadratic at and above
/// 0 C, Newton's method on the full quartic below it.
pub fn celsius(ohms: f64, r0: f64) -> Option<f64> {
    let discriminant = A * A - 4.0 * B * (1.0 - ohms / r0);
    if discriminant < 0.0 {
        return None;
    }
    let mut t = (-A + discriminant.sqrt()) / (2.0 * B);
    if t >= 0.0 {
        return Some(t);
    }
    for _ in 0..20 {
        let f = ohms_at(t, r0) - ohms;
        let slope = r0 * (A + 2.0 * B * t + C * (4.0 * t.powi(3) - 300.0 * t * t));
        let step = f / slope;
        t -= step;
        if step.abs() < 1e-9 {
            break;
        }
    }
    t.is_finite().then_some(t)
}

/// `raw` is the 16-bit RTD register, whose lowest bit flags a fault.
pub fn convert(raw: u16, fault_status: u8, probe: &Probe) -> ReadResult {
    if raw & 1 != 0 || fault_status != 0 {
        return Err(Fault::new("FAULT", fault_text(fault_status)));
    }
    if raw == 0 {
        return Err(Fault::new("NO REPLY", "amplifier returned all zeros"));
    }
    let ohms = f64::from(raw >> 1) * probe.r_ref / 32768.0;
    celsius(ohms, probe.r0)
        .filter(|t| (-200.0..=850.0).contains(t))
        .ok_or_else(|| Fault::new("BAD DATA", format!("{ohms:.1} ohm is not a PT100 value")))
}

/// The MAX31865 fault status bits, as words for the log.
fn fault_text(status: u8) -> String {
    let reasons = [
        (0x80, "RTD high threshold (open probe?)"),
        (0x40, "RTD low threshold (shorted probe?)"),
        (0x20, "REFIN- > 0.85 x Vbias"),
        (0x10, "REFIN- < 0.85 x Vbias (force open)"),
        (0x08, "RTDIN- < 0.85 x Vbias (force open)"),
        (0x04, "over/under voltage"),
    ];
    let words: Vec<&str> = reasons
        .iter()
        .filter(|(bit, _)| status & bit != 0)
        .map(|(_, text)| *text)
        .collect();
    if words.is_empty() {
        format!("MAX31865 fault status 0x{status:02X}")
    } else {
        format!("MAX31865 fault 0x{status:02X}: {}", words.join(", "))
    }
}

pub struct Max31865 {
    probes: BTreeMap<String, Probe>,
    #[cfg(target_os = "linux")]
    devices: BTreeMap<u8, spidev::Spidev>,
}

impl Max31865 {
    pub fn new(probes: BTreeMap<String, Probe>) -> Self {
        Max31865 {
            probes,
            #[cfg(target_os = "linux")]
            devices: BTreeMap::new(),
        }
    }

    /// Returns (RTD register, fault status).
    #[cfg(target_os = "linux")]
    fn transfer(&mut self, probe: &Probe) -> Result<(u16, u8), Fault> {
        use spidev::{SpiModeFlags, Spidev, SpidevOptions, SpidevTransfer};
        let cs = probe.cs;
        let path = format!("/dev/spidev0.{cs}");
        let fail = |e: std::io::Error| Fault::new("NO PORT", format!("{path}: {e}"));
        let setting = config(probe)?;
        let device = match self.devices.entry(cs) {
            std::collections::btree_map::Entry::Occupied(open) => open.into_mut(),
            std::collections::btree_map::Entry::Vacant(slot) => {
                let mut device = Spidev::open(&path).map_err(fail)?;
                let options = SpidevOptions::new()
                    .bits_per_word(8)
                    .max_speed_hz(500_000)
                    .mode(SpiModeFlags::SPI_MODE_1)
                    .build();
                device.configure(&options).map_err(fail)?;
                std::io::Write::write_all(&mut device, &[0x80, setting | FAULT_CLEAR])
                    .map_err(fail)?;
                // Bias settling plus the first conversion (~65 ms at 50 Hz).
                std::thread::sleep(std::time::Duration::from_millis(150));
                slot.insert(device)
            }
        };
        let mut rtd = [0u8; 3];
        device
            .transfer(&mut SpidevTransfer::read_write(&[0x01, 0, 0], &mut rtd))
            .map_err(fail)?;
        let mut status = [0u8; 2];
        device
            .transfer(&mut SpidevTransfer::read_write(&[0x07, 0], &mut status))
            .map_err(fail)?;
        if status[1] != 0 || rtd[2] & 1 != 0 {
            // Clear the latched fault now and re-arm on the next read.
            let _ = std::io::Write::write_all(device, &[0x80, setting | FAULT_CLEAR]);
            self.devices.remove(&cs);
        }
        Ok((u16::from_be_bytes([rtd[1], rtd[2]]), status[1]))
    }

    #[cfg(not(target_os = "linux"))]
    fn transfer(&mut self, probe: &Probe) -> Result<(u16, u8), Fault> {
        config(probe)?;
        Err(Fault::new("NO PORT", "SPI is only available on Linux"))
    }
}

impl Poller for Max31865 {
    fn name(&self) -> String {
        "max31865".into()
    }

    fn sensor_ids(&self) -> Vec<String> {
        self.probes.keys().cloned().collect()
    }

    fn read(&mut self, sensor_id: &str) -> ReadResult {
        let probe = self
            .probes
            .get(sensor_id)
            .cloned()
            .ok_or_else(|| Fault::new("NOT SET", "unknown sensor"))?;
        let (raw, status) = self.transfer(&probe)?;
        convert(raw, status, &probe)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe() -> Probe {
        Probe {
            cs: 0,
            r_ref: 430.0,
            r0: 100.0,
            wires: 3,
            filter_hz: 50,
        }
    }

    #[test]
    fn converts_resistance_both_sides_of_zero() {
        assert!(celsius(100.0, 100.0).unwrap().abs() < 1e-9);
        assert!((celsius(138.5055, 100.0).unwrap() - 100.0).abs() < 0.01);
        // IEC 60751 table: -100 C = 60.256 ohm, -200 C = 18.520 ohm.
        assert!((celsius(60.2558, 100.0).unwrap() + 100.0).abs() < 0.001);
        assert!((celsius(18.5201, 100.0).unwrap() + 200.0).abs() < 0.001);
        for t in [-150.0, -20.0, -0.5, 0.0, 25.0, 250.0] {
            assert!((celsius(ohms_at(t, 100.0), 100.0).unwrap() - t).abs() < 1e-6);
        }
    }

    #[test]
    fn reports_faults_and_builds_the_config_byte() {
        let p = probe();
        assert_eq!(convert(1, 0, &p).unwrap_err().short, "FAULT");
        assert!(convert(2, 0x80, &p)
            .unwrap_err()
            .detail
            .contains("open probe"));
        assert_eq!(convert(0, 0, &p).unwrap_err().short, "NO REPLY");
        let raw = ((100.0 / 430.0 * 32768.0) as u16) << 1;
        assert!(convert(raw, 0, &p).unwrap().abs() < 0.1);
        assert_eq!(config(&p).unwrap(), 0b1101_0001);
        assert_eq!(
            config(&Probe {
                wires: 4,
                filter_hz: 60,
                ..p.clone()
            })
            .unwrap(),
            0xC0
        );
        assert!(config(&Probe { wires: 5, ..p }).is_err());
    }
}
