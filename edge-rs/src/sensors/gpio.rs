//! Sensors read straight from the Pi's GPIO header, with no bus in between:
//!
//! - **flow**: YF-S201 Hall-effect flow meters. The pulse rate is the flow
//!   (about 7.5 Hz per L/min), counted from kernel edge events.
//! - **ultrasonic**: JSN-SR04T-style level sensors over a tank. A 20 us
//!   trigger pulse, then the echo's high time is the round trip to the liquid.
//!   With the tank's empty and full distances set it reads as % full.
//! - **level_probe**: a bare conductive rod on an input with the Pi's pull-up,
//!   the tank's common rod to ground. Liquid joins the two and pulls the pin
//!   low, so low reads 1 (wet) and high reads 0 (dry).
//! - **float**: a float switch, one wire on an input with the Pi's pull-up,
//!   the other to GND. Reads 1 when liquid has reached the float. A float
//!   whose contact closes as the liquid lifts it (`closes_when: "lifted"`)
//!   reads 0 if its wire breaks, which is safe for a low-level switch. A
//!   high-level switch is safer mounted the other way round (`"dropped"`: the
//!   contact opens as the liquid lifts it), so a broken wire reads 1, "full",
//!   and stops the fill instead of hiding an overflow.
//!
//! Pins are BCM GPIO numbers, not header pin numbers.

use super::Poller;
use crate::model::{Fault, ReadResult};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Line {
    Flow {
        bcm: u8,
        /// Pulses per second for 1 L/min. 7.5 for the YF-S201.
        #[serde(default = "yf_s201")]
        hz_per_lpm: f64,
    },
    Ultrasonic {
        trig: u8,
        echo: u8,
        /// Distance from the sensor face to the liquid when the tank is empty
        /// and when it is full, in cm. Until both are set the sensor reads
        /// NOT SET and the log shows the distance it measured.
        #[serde(default)]
        empty_cm: Option<f64>,
        #[serde(default)]
        full_cm: Option<f64>,
        /// Speed of sound in air: 343 m/s at 20 C, about 0.6 m/s more per C.
        #[serde(default = "sound")]
        speed_m_s: f64,
    },
    LevelProbe {
        bcm: u8,
    },
    Float {
        bcm: u8,
        closes_when: FloatContact,
    },
}

/// Which way a float switch's contact closes.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FloatContact {
    /// Closed (pin low) when the liquid lifts the float.
    Lifted,
    /// Closed (pin low) when the float hangs down, open when lifted.
    Dropped,
}

/// 1 when liquid has reached the float, 0 when not.
pub fn float_wet(pin_is_low: bool, contact: FloatContact) -> f64 {
    match contact {
        FloatContact::Lifted => wet(pin_is_low),
        FloatContact::Dropped => wet(!pin_is_low),
    }
}

fn yf_s201() -> f64 {
    7.5
}
fn sound() -> f64 {
    343.0
}

impl Line {
    pub fn pins(&self) -> Vec<u8> {
        match self {
            Line::Flow { bcm, .. } | Line::LevelProbe { bcm } | Line::Float { bcm, .. } => {
                vec![*bcm]
            }
            Line::Ultrasonic { trig, echo, .. } => vec![*trig, *echo],
        }
    }
}

/// GPIO numbers this map may not use: 0 and 1 are the HAT ID EEPROM, 14 and
/// 15 the touchscreen's serial port.
const RESERVED: [u8; 4] = [0, 1, 14, 15];

/// Why a map entry cannot be used, before any hardware is touched.
pub fn validate(line: &Line) -> Result<(), Fault> {
    for pin in line.pins() {
        if pin > 27 {
            return Err(Fault::new(
                "BAD MAP",
                format!("GPIO{pin} is not on the 40-pin header (0 to 27)"),
            ));
        }
        if RESERVED.contains(&pin) {
            return Err(Fault::new(
                "BAD MAP",
                format!("GPIO{pin} is reserved (ID EEPROM or touchscreen)"),
            ));
        }
    }
    match *line {
        Line::Flow { hz_per_lpm, .. } if hz_per_lpm.is_nan() || hz_per_lpm <= 0.0 => {
            Err(Fault::new(
                "BAD MAP",
                format!("hz_per_lpm {hz_per_lpm} must be above 0"),
            ))
        }
        Line::Ultrasonic { trig, echo, .. } if trig == echo => Err(Fault::new(
            "BAD MAP",
            "trig and echo must be different pins",
        )),
        Line::Ultrasonic { speed_m_s, .. } if !(300.0..=400.0).contains(&speed_m_s) => {
            Err(Fault::new(
                "BAD MAP",
                format!("speed_m_s {speed_m_s} is not a speed of sound"),
            ))
        }
        _ => Ok(()),
    }
}

/// Flow in L/min from the pulses counted over `elapsed`.
pub fn flow_lpm(pulses: u64, elapsed: Duration, hz_per_lpm: f64) -> ReadResult {
    let seconds = elapsed.as_secs_f64();
    if seconds <= 0.0 {
        return Err(Fault::new("WAIT", "no time has passed since the last read"));
    }
    Ok(pulses as f64 / seconds / hz_per_lpm)
}

/// The JSN-SR04T cannot see closer than this, and gives up beyond the far limit.
pub const NEAREST_CM: f64 = 20.0;
pub const FARTHEST_CM: f64 = 600.0;

/// One-way distance from the echo's high time.
pub fn echo_cm(width: Duration, speed_m_s: f64) -> f64 {
    width.as_secs_f64() * speed_m_s * 100.0 / 2.0
}

/// Tank level in % from the measured distance.
pub fn tank_percent(distance_cm: f64, empty_cm: Option<f64>, full_cm: Option<f64>) -> ReadResult {
    if distance_cm < NEAREST_CM {
        return Err(Fault::new(
            "TOO NEAR",
            format!("{distance_cm:.1} cm: closer than the sensor can see; mount it higher"),
        ));
    }
    if distance_cm > FARTHEST_CM {
        return Err(Fault::new(
            "NO ECHO",
            format!("{distance_cm:.1} cm: no surface found; check the aim and wiring"),
        ));
    }
    let (Some(empty), Some(full)) = (empty_cm, full_cm) else {
        return Err(Fault::new(
            "NOT SET",
            format!("measured {distance_cm:.1} cm; set empty_cm and full_cm in gpio_map.json"),
        ));
    };
    if empty <= full {
        return Err(Fault::new(
            "BAD MAP",
            format!("empty_cm {empty} must be more than full_cm {full}"),
        ));
    }
    Ok((empty - distance_cm) / (empty - full) * 100.0)
}

/// 1 when the probe is in liquid (pin pulled low), 0 when dry.
pub fn wet(pin_is_low: bool) -> f64 {
    if pin_is_low {
        1.0
    } else {
        0.0
    }
}

/// Middle value of the pings that came back.
fn middle(mut values: Vec<f64>) -> Option<f64> {
    values.retain(|v| v.is_finite());
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied()
}

pub struct GpioSensors {
    lines: BTreeMap<String, Line>,
    /// Entries refused before touching the hardware, with the reason.
    refused: BTreeMap<String, Fault>,
    hw: hw::Header,
}

impl GpioSensors {
    pub fn new(lines: BTreeMap<String, Line>) -> Self {
        let mut refused = BTreeMap::new();
        let mut owner: BTreeMap<u8, String> = BTreeMap::new();
        for (id, line) in &lines {
            if let Err(f) = validate(line) {
                refused.insert(id.clone(), f);
                continue;
            }
            for pin in line.pins() {
                if let Some(other) = owner.get(&pin) {
                    let fault = Fault::new("BAD MAP", format!("GPIO{pin} is also used by {other}"));
                    refused.insert(id.clone(), fault.clone());
                    refused.insert(other.clone(), fault);
                } else {
                    owner.insert(pin, id.clone());
                }
            }
        }
        GpioSensors {
            lines,
            refused,
            hw: hw::Header::default(),
        }
    }

    /// Pins of the entries that can be used.
    pub fn pins_in_use(&self) -> BTreeSet<u8> {
        self.lines
            .iter()
            .filter(|(id, _)| !self.refused.contains_key(*id))
            .flat_map(|(_, line)| line.pins())
            .collect()
    }
}

impl Poller for GpioSensors {
    fn name(&self) -> String {
        "gpio".into()
    }

    fn sensor_ids(&self) -> Vec<String> {
        self.lines.keys().cloned().collect()
    }

    fn read(&mut self, sensor_id: &str) -> ReadResult {
        if let Some(fault) = self.refused.get(sensor_id) {
            return Err(fault.clone());
        }
        let line = self
            .lines
            .get(sensor_id)
            .cloned()
            .ok_or_else(|| Fault::new("NOT SET", "unknown sensor"))?;
        match line {
            Line::Flow { bcm, hz_per_lpm } => {
                let (pulses, elapsed) = self.hw.pulses_since_last(sensor_id, bcm)?;
                flow_lpm(pulses, elapsed, hz_per_lpm)
            }
            Line::Ultrasonic {
                trig,
                echo,
                empty_cm,
                full_cm,
                speed_m_s,
            } => {
                let mut distances = Vec::new();
                let mut last = Fault::new("NO ECHO", "no echo from the sensor");
                for attempt in 0..3 {
                    if attempt > 0 {
                        // The JSN-SR04T needs about 60 ms between pings.
                        std::thread::sleep(Duration::from_millis(70));
                    }
                    match self.hw.ping(trig, echo) {
                        Ok(width) => distances.push(echo_cm(width, speed_m_s)),
                        Err(f) if f.short == "NO PORT" => return Err(f),
                        Err(f) => last = f,
                    }
                }
                let distance = middle(distances).ok_or(last)?;
                tank_percent(distance, empty_cm, full_cm)
            }
            Line::LevelProbe { bcm } => self.hw.is_low(bcm).map(wet),
            Line::Float { bcm, closes_when } => {
                self.hw.is_low(bcm).map(|low| float_wet(low, closes_when))
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod hw {
    use crate::model::Fault;
    use rppal::gpio::{Gpio, InputPin, OutputPin, Trigger};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    struct Counter {
        _pin: InputPin,
        pulses: Arc<AtomicU64>,
        last_count: u64,
        last_at: Instant,
    }

    struct Ultrasonic {
        trig: OutputPin,
        echo: InputPin,
    }

    #[derive(Default)]
    pub struct Header {
        gpio: Option<Gpio>,
        counters: BTreeMap<String, Counter>,
        sonars: BTreeMap<u8, Ultrasonic>,
        inputs: BTreeMap<u8, InputPin>,
    }

    fn fault(e: rppal::gpio::Error) -> Fault {
        Fault::new("NO PORT", format!("GPIO: {e}"))
    }

    impl Header {
        fn gpio(&mut self) -> Result<&Gpio, Fault> {
            if self.gpio.is_none() {
                self.gpio = Some(Gpio::new().map_err(fault)?);
            }
            Ok(self.gpio.as_ref().expect("opened above"))
        }

        /// Pulses counted since the previous call for this sensor, and the
        /// time over which they were counted. The first call starts the
        /// counter and counts for one second, so a single `check` reads flow.
        pub fn pulses_since_last(
            &mut self,
            sensor_id: &str,
            bcm: u8,
        ) -> Result<(u64, Duration), Fault> {
            if !self.counters.contains_key(sensor_id) {
                let mut pin = self.gpio()?.get(bcm).map_err(fault)?.into_input_pullup();
                let pulses = Arc::new(AtomicU64::new(0));
                let count = Arc::clone(&pulses);
                // A 0.5 ms debounce rejects contact noise; the YF-S201 tops
                // out near 225 Hz, a 4 ms period.
                pin.set_async_interrupt(
                    Trigger::RisingEdge,
                    Some(Duration::from_micros(500)),
                    move |_| {
                        count.fetch_add(1, Ordering::Relaxed);
                    },
                )
                .map_err(fault)?;
                self.counters.insert(
                    sensor_id.to_string(),
                    Counter {
                        _pin: pin,
                        pulses,
                        last_count: 0,
                        last_at: Instant::now(),
                    },
                );
                std::thread::sleep(Duration::from_secs(1));
            }
            let counter = self
                .counters
                .get_mut(sensor_id)
                .expect("inserted above when missing");
            let now = Instant::now();
            let count = counter.pulses.load(Ordering::Relaxed);
            let pulses = count.wrapping_sub(counter.last_count);
            let elapsed = now - counter.last_at;
            counter.last_count = count;
            counter.last_at = now;
            Ok((pulses, elapsed))
        }

        /// One ping: the echo's high time, from the kernel's edge timestamps.
        pub fn ping(&mut self, trig: u8, echo: u8) -> Result<Duration, Fault> {
            if !self.sonars.contains_key(&echo) {
                let gpio = self.gpio()?;
                let trig_pin = gpio.get(trig).map_err(fault)?.into_output_low();
                let mut echo_pin = gpio.get(echo).map_err(fault)?.into_input();
                echo_pin.set_interrupt(Trigger::Both, None).map_err(fault)?;
                self.sonars.insert(
                    echo,
                    Ultrasonic {
                        trig: trig_pin,
                        echo: echo_pin,
                    },
                );
            }
            let sonar = self.sonars.get_mut(&echo).expect("inserted above");
            // Drop edges left over from an earlier ping.
            for _ in 0..16 {
                match sonar.echo.poll_interrupt(false, Some(Duration::ZERO)) {
                    Ok(Some(_)) => continue,
                    _ => break,
                }
            }
            sonar.trig.set_high();
            std::thread::sleep(Duration::from_micros(20));
            sonar.trig.set_low();
            let edge = |pin: &mut InputPin, want: Trigger, wait_ms: u64| {
                let deadline = Instant::now() + Duration::from_millis(wait_ms);
                loop {
                    let left = deadline.saturating_duration_since(Instant::now());
                    match pin.poll_interrupt(false, Some(left)).map_err(fault)? {
                        Some(event) if event.trigger == want => return Ok(Some(event)),
                        Some(_) if !left.is_zero() => continue,
                        _ => return Ok(None),
                    }
                }
            };
            let Some(rise) = edge(&mut sonar.echo, Trigger::RisingEdge, 30)? else {
                return Err(Fault::new(
                    "NO ECHO",
                    format!("GPIO{echo} never went high; check the echo and trig wires"),
                ));
            };
            let Some(fall) = edge(&mut sonar.echo, Trigger::FallingEdge, 60)? else {
                return Err(Fault::new(
                    "NO ECHO",
                    format!("GPIO{echo} stayed high; no surface in range"),
                ));
            };
            Ok(fall.timestamp.saturating_sub(rise.timestamp))
        }

        pub fn is_low(&mut self, bcm: u8) -> Result<bool, Fault> {
            if !self.inputs.contains_key(&bcm) {
                let pin = self.gpio()?.get(bcm).map_err(fault)?.into_input_pullup();
                self.inputs.insert(bcm, pin);
            }
            Ok(self.inputs[&bcm].is_low())
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod hw {
    use crate::model::Fault;
    use std::time::Duration;

    #[derive(Default)]
    pub struct Header;

    fn missing() -> Fault {
        Fault::new("NO PORT", "GPIO is only available on a Raspberry Pi")
    }

    impl Header {
        pub fn pulses_since_last(&mut self, _: &str, _: u8) -> Result<(u64, Duration), Fault> {
            Err(missing())
        }
        pub fn ping(&mut self, _: u8, _: u8) -> Result<Duration, Fault> {
            Err(missing())
        }
        pub fn is_low(&mut self, _: u8) -> Result<bool, Fault> {
            Err(missing())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Line {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn reads_all_three_kinds_from_the_map() {
        assert_eq!(
            parse(r#"{"kind": "flow", "bcm": 17}"#),
            Line::Flow {
                bcm: 17,
                hz_per_lpm: 7.5
            }
        );
        assert_eq!(
            parse(
                r#"{"kind": "ultrasonic", "trig": 25, "echo": 24, "empty_cm": 150, "full_cm": 30}"#
            ),
            Line::Ultrasonic {
                trig: 25,
                echo: 24,
                empty_cm: Some(150.0),
                full_cm: Some(30.0),
                speed_m_s: 343.0
            }
        );
        assert_eq!(
            parse(r#"{"kind": "level_probe", "bcm": 5}"#),
            Line::LevelProbe { bcm: 5 }
        );
        assert_eq!(
            parse(r#"{"kind": "float", "bcm": 19, "closes_when": "dropped"}"#),
            Line::Float {
                bcm: 19,
                closes_when: FloatContact::Dropped
            }
        );
        assert!(serde_json::from_str::<Line>(r#"{"kind": "float", "bcm": 19}"#).is_err());
        assert!(serde_json::from_str::<Line>(r#"{"kind": "flow", "bcm": 17, "pin": 11}"#).is_err());
        assert!(serde_json::from_str::<Line>(r#"{"kind": "laser", "bcm": 17}"#).is_err());
    }

    #[test]
    fn converts_pulses_echoes_and_probes() {
        // 75 pulses in 2 s at 7.5 Hz per L/min = 5 L/min.
        let lpm = flow_lpm(75, Duration::from_secs(2), 7.5).unwrap();
        assert!((lpm - 5.0).abs() < 1e-9);
        assert_eq!(flow_lpm(0, Duration::from_secs(1), 7.5).unwrap(), 0.0);
        assert_eq!(flow_lpm(5, Duration::ZERO, 7.5).unwrap_err().short, "WAIT");

        // 5.831 ms round trip at 343 m/s = 100 cm.
        let cm = echo_cm(Duration::from_micros(5831), 343.0);
        assert!((cm - 100.0).abs() < 0.01);

        assert_eq!(wet(true), 1.0);
        assert_eq!(wet(false), 0.0);
        assert_eq!(float_wet(true, FloatContact::Lifted), 1.0);
        assert_eq!(float_wet(false, FloatContact::Lifted), 0.0);
        // A broken wire reads high: "full" on a dropped-contact high float.
        assert_eq!(float_wet(false, FloatContact::Dropped), 1.0);
        assert_eq!(float_wet(true, FloatContact::Dropped), 0.0);
    }

    #[test]
    fn turns_distance_into_tank_percent() {
        let pct = tank_percent(90.0, Some(150.0), Some(30.0)).unwrap();
        assert!((pct - 50.0).abs() < 1e-9);
        assert!((tank_percent(150.0, Some(150.0), Some(30.0)).unwrap()).abs() < 1e-9);
        assert_eq!(
            tank_percent(12.0, Some(150.0), Some(30.0))
                .unwrap_err()
                .short,
            "TOO NEAR"
        );
        assert_eq!(
            tank_percent(700.0, Some(150.0), Some(30.0))
                .unwrap_err()
                .short,
            "NO ECHO"
        );
        let unset = tank_percent(87.3, None, Some(30.0)).unwrap_err();
        assert_eq!(unset.short, "NOT SET");
        assert!(unset.detail.contains("87.3 cm"));
        assert_eq!(
            tank_percent(90.0, Some(30.0), Some(150.0))
                .unwrap_err()
                .short,
            "BAD MAP"
        );
    }

    #[test]
    fn refuses_bad_or_shared_pins_without_touching_hardware() {
        let mut lines = BTreeMap::new();
        lines.insert(
            "flow_1".to_string(),
            Line::Flow {
                bcm: 17,
                hz_per_lpm: 7.5,
            },
        );
        lines.insert(
            "flow_2".to_string(),
            Line::Flow {
                bcm: 17,
                hz_per_lpm: 7.5,
            },
        );
        lines.insert("screen".to_string(), Line::LevelProbe { bcm: 14 });
        lines.insert("high".to_string(), Line::LevelProbe { bcm: 40 });
        lines.insert(
            "same".to_string(),
            Line::Ultrasonic {
                trig: 25,
                echo: 25,
                empty_cm: None,
                full_cm: None,
                speed_m_s: 343.0,
            },
        );
        let mut sensors = GpioSensors::new(lines);
        for id in ["flow_1", "flow_2", "screen", "high", "same"] {
            assert_eq!(sensors.read(id).unwrap_err().short, "BAD MAP", "{id}");
        }
        assert!(sensors.pins_in_use().is_empty());
        assert!(validate(&Line::Flow {
            bcm: 17,
            hz_per_lpm: 0.0
        })
        .is_err());
        assert!(middle(vec![3.0, f64::NAN, 1.0, 2.0]) == Some(2.0));
        assert!(middle(Vec::new()).is_none());
    }
}
