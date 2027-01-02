//! Motor interlocks: when a float, pressure, level or other reading goes
//! abnormal, the motor that the reading protects is slowed or stopped.
//!
//! Every motor gets a *run permit* relay on the Modbus relay module. The
//! relay's NO contact sits in series with the stop circuit of the motor's
//! starter (or the VFD's run/enable input), so:
//!
//! - relay ON  = the motor is allowed to run (it still needs its own Start),
//! - relay OFF = the starter drops out (or the VFD stops), and stays stopped.
//!
//! A motor on a VFD can also have a *slow* relay wired to a multi-speed input
//! of the drive: ON = run at the drive's preset slow speed.
//!
//! The plan lives in `interlocks.json` next to the other wiring maps. Nothing
//! here touches hardware: [`Engine::evaluate`] turns the latest readings into
//! a decision per motor and the coil states that carry it out. The daemon
//! only writes those coils when `INTERLOCKS_ARMED=true`; otherwise it shows
//! and logs what it *would* do, so the plan can be checked on the live plant
//! first.
//!
//! Software interlocks are not a substitute for wired ones. Dry run and
//! overpressure on the screw pump should also be wired so they work with the
//! Pi dead; see PI_SETUP.md.

use crate::model::{Latest, Quality};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What a motor may do. Ordered from least to most restrictive, so the most
/// restrictive active trip wins.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Run,
    Slow,
    Stop,
}

impl Action {
    pub fn word(self) -> &'static str {
        match self {
            Action::Run => "RUN",
            Action::Slow => "SLOW",
            Action::Stop => "STOP",
        }
    }
}

fn stop() -> Action {
    Action::Stop
}
fn relay_slave() -> u8 {
    2
}
fn three_s() -> f64 {
    3.0
}
fn ten_s() -> f64 {
    10.0
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Motor {
    /// Relay coil (0-7 = relay 1-8) whose NO contact permits the motor to run.
    pub run_coil: u16,
    /// Relay coil wired to the VFD's preset-speed input, if the motor has one.
    #[serde(default)]
    pub slow_coil: Option<u16>,
    #[serde(default)]
    pub note: Option<String>,
}

/// One reading compared with a limit.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Trip {
    pub id: String,
    pub sensor: String,
    #[serde(default)]
    pub above: Option<f64>,
    #[serde(default)]
    pub below: Option<f64>,
    /// The condition clears only this far back inside the limit, so a value
    /// sitting on the limit does not start and stop the motor over and over.
    #[serde(default)]
    pub clear_band: f64,
    pub motor: String,
    pub action: Action,
    /// Seconds the condition must hold before acting (debounce).
    #[serde(default = "three_s")]
    pub for_s: f64,
    /// Stay tripped until someone runs `airthra-edge trip-reset MOTOR`.
    #[serde(default)]
    pub latch: bool,
    /// Ignore this trip for the first N seconds after the motor is permitted
    /// to run, e.g. a discharge pressure that needs time to build.
    #[serde(default)]
    pub ignore_after_start_s: f64,
    /// What to do when the reading is missing, faulty or stale.
    #[serde(default = "stop")]
    pub on_bad_data: Action,
    #[serde(default)]
    pub note: Option<String>,
}

/// Two float switches in one tank: a low one and a high one.
///
/// | low float | high float | means            |
/// |-----------|------------|------------------|
/// | dry       | dry        | empty            |
/// | wet       | dry        | between the two  |
/// | wet       | wet        | full             |
/// | dry       | wet        | impossible: a switch or wire is faulty |
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FloatPair {
    pub id: String,
    pub low: String,
    pub high: String,
    pub motor: String,
    pub empty: Action,
    pub between: Action,
    pub full: Action,
    #[serde(default = "stop")]
    pub fault: Action,
    /// Between the floats, keep whatever the pair last decided instead of
    /// `between`. With `full: stop` and `empty: run` this is fill control
    /// with a dead band: the pump stops when the high float lifts and starts
    /// again only once the level has fallen below the low float.
    #[serde(default)]
    pub between_keeps_last: bool,
    #[serde(default = "three_s")]
    pub for_s: f64,
    /// Latch the empty state (dry-run protection): once it stops the pump it
    /// stays stopped until reset.
    #[serde(default)]
    pub latch_empty: bool,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// Serial port of the relay module; RELAY_BUS when unset.
    #[serde(default)]
    pub relay_bus: Option<String>,
    #[serde(default = "relay_slave")]
    pub relay_slave: u8,
    /// A reading older than this counts as bad data.
    #[serde(default = "ten_s")]
    pub stale_s: f64,
    /// Every motor is held at STOP for this long after the daemon starts,
    /// until the first readings have come in and settled.
    #[serde(default = "ten_s")]
    pub startup_hold_s: f64,
    pub motors: BTreeMap<String, Motor>,
    #[serde(default)]
    pub trips: Vec<Trip>,
    #[serde(default)]
    pub float_pairs: Vec<FloatPair>,
}

/// Coils that must never be driven by the interlocks: the damper's fail-safe.
pub const FORBIDDEN_COILS: [u16; 1] = [3];

impl Plan {
    pub fn load(path: &Path) -> Result<Option<Plan>> {
        if !path.exists() {
            return Ok(None);
        }
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut value: serde_json::Value =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        if let Some(map) = value.as_object_mut() {
            map.retain(|k, _| !k.starts_with('_'));
        }
        let plan: Plan =
            serde_json::from_value(value).with_context(|| format!("reading {}", path.display()))?;
        plan.validate()
            .with_context(|| format!("{} refused", path.display()))?;
        Ok(Some(plan))
    }

    /// Refuses a plan that could drive the wrong relay or never act.
    pub fn validate(&self) -> Result<()> {
        let mut coils = BTreeMap::new();
        for (name, motor) in &self.motors {
            for coil in std::iter::once(motor.run_coil).chain(motor.slow_coil) {
                if coil > 7 {
                    bail!("{name}: coil {coil} does not exist (0-7 = relay 1-8)");
                }
                if FORBIDDEN_COILS.contains(&coil) {
                    bail!(
                        "{name}: coil {coil} is the damper's fail-safe and is never an interlock"
                    );
                }
                if let Some(other) = coils.insert(coil, name) {
                    bail!("coil {coil} is used by both {other} and {name}");
                }
            }
        }
        let mut ids = BTreeSet::new();
        for t in &self.trips {
            if !ids.insert(t.id.clone()) {
                bail!("trip id {} is used twice", t.id);
            }
            if !self.motors.contains_key(&t.motor) {
                bail!("trip {}: unknown motor {}", t.id, t.motor);
            }
            if t.above.is_none() && t.below.is_none() {
                bail!("trip {}: set above or below", t.id);
            }
            if t.action == Action::Run {
                bail!("trip {}: action must be slow or stop", t.id);
            }
            if t.action == Action::Slow && self.motors[&t.motor].slow_coil.is_none() {
                bail!(
                    "trip {}: {} has no slow_coil, so it cannot slow",
                    t.id,
                    t.motor
                );
            }
            if !(t.for_s >= 0.0 && t.clear_band >= 0.0 && t.ignore_after_start_s >= 0.0) {
                bail!("trip {}: times and clear_band must be 0 or more", t.id);
            }
        }
        for p in &self.float_pairs {
            if !ids.insert(p.id.clone()) {
                bail!("id {} is used twice", p.id);
            }
            if !self.motors.contains_key(&p.motor) {
                bail!("float pair {}: unknown motor {}", p.id, p.motor);
            }
            let slow = [p.empty, p.between, p.full, p.fault].contains(&Action::Slow);
            if p.between_keeps_last && p.fault == Action::Run {
                bail!("float pair {}: fault must slow or stop", p.id);
            }
            if slow && self.motors[&p.motor].slow_coil.is_none() {
                bail!("float pair {}: {} has no slow_coil", p.id, p.motor);
            }
        }
        Ok(())
    }
}

/// The decision for one motor and why.
#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    pub action: Action,
    pub reasons: Vec<String>,
}

/// Which trips are acting, with their debounce and latch state.
pub struct Engine {
    plan: Plan,
    /// When each condition (trip or pair state) first became true.
    since: BTreeMap<String, Instant>,
    /// Trips that have acted and are held until reset.
    latched: BTreeMap<String, (String, Action)>,
    /// When each motor last went from STOP to permitted.
    permitted_at: BTreeMap<String, Instant>,
    last: BTreeMap<String, Action>,
    /// Each float pair's last settled action (STOP until one has settled).
    pair_last: BTreeMap<String, Action>,
    started: Option<Instant>,
}

fn usable(latest: Option<&Latest>, now: Instant, stale: Duration) -> Option<f64> {
    let l = latest?;
    let v = l.value?;
    let fresh = now.saturating_duration_since(l.at) <= stale;
    (l.quality == Quality::Good && v.is_finite() && fresh).then_some(v)
}

impl Engine {
    pub fn new(plan: Plan) -> Self {
        Engine {
            plan,
            since: BTreeMap::new(),
            latched: BTreeMap::new(),
            permitted_at: BTreeMap::new(),
            last: BTreeMap::new(),
            pair_last: BTreeMap::new(),
            started: None,
        }
    }

    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// Clears latched trips on one motor (or every motor with "all"). A trip
    /// whose condition still holds latches again on the next evaluation.
    pub fn reset(&mut self, motor: &str) -> usize {
        let before = self.latched.len();
        self.latched
            .retain(|_, (m, _)| !(motor == "all" || m == motor));
        before - self.latched.len()
    }

    /// True once `key` has held for `for_s` seconds.
    fn held(&mut self, key: &str, active: bool, for_s: f64, now: Instant) -> bool {
        if !active {
            self.since.remove(key);
            return false;
        }
        let start = *self.since.entry(key.to_string()).or_insert(now);
        now.saturating_duration_since(start) >= Duration::from_secs_f64(for_s)
    }

    pub fn evaluate(
        &mut self,
        latest: &BTreeMap<String, Latest>,
        now: Instant,
    ) -> BTreeMap<String, Decision> {
        let stale = Duration::from_secs_f64(self.plan.stale_s);
        let mut out: BTreeMap<String, Decision> = self
            .plan
            .motors
            .keys()
            .map(|m| {
                (
                    m.clone(),
                    Decision {
                        action: Action::Run,
                        reasons: Vec::new(),
                    },
                )
            })
            .collect();
        let apply = |out: &mut BTreeMap<String, Decision>, motor: &str, a: Action, why: String| {
            if let Some(d) = out.get_mut(motor) {
                d.action = d.action.max(a);
                if a != Action::Run {
                    d.reasons.push(why);
                }
            }
        };

        for trip in self.plan.trips.clone() {
            let value = usable(latest.get(&trip.sensor), now, stale);
            let was_active = self.since.contains_key(&trip.id);
            let (active, what) = match value {
                None => (
                    trip.on_bad_data != Action::Run,
                    format!("{} bad data", trip.sensor),
                ),
                Some(v) => {
                    // Inside the clear band a condition that is already active stays active.
                    let band = if was_active { trip.clear_band } else { 0.0 };
                    let high = trip.above.is_some_and(|a| v > a - band);
                    let low = trip.below.is_some_and(|b| v < b + band);
                    (high || low, format!("{} = {v:.2}", trip.sensor))
                }
            };
            let action = if value.is_none() {
                trip.on_bad_data
            } else {
                trip.action
            };
            let starting = self.permitted_at.get(&trip.motor).is_some_and(|t| {
                now.saturating_duration_since(*t)
                    < Duration::from_secs_f64(trip.ignore_after_start_s)
            });
            let acts = self.held(&trip.id, active && !starting, trip.for_s, now);
            if acts {
                if trip.latch && action == Action::Stop {
                    self.latched
                        .insert(trip.id.clone(), (trip.motor.clone(), action));
                }
                apply(
                    &mut out,
                    &trip.motor,
                    action,
                    format!("{}: {what}", trip.id),
                );
            }
        }

        for pair in self.plan.float_pairs.clone() {
            let low = usable(latest.get(&pair.low), now, stale).map(|v| v >= 0.5);
            let high = usable(latest.get(&pair.high), now, stale).map(|v| v >= 0.5);
            let between = if pair.between_keeps_last {
                self.pair_last
                    .get(&pair.id)
                    .copied()
                    .unwrap_or(pair.between)
            } else {
                pair.between
            };
            let (state, action) = match (low, high) {
                (Some(false), Some(false)) => ("empty", pair.empty),
                (Some(true), Some(false)) => ("between", between),
                (Some(true), Some(true)) => ("full", pair.full),
                (Some(false), Some(true)) => ("fault: high wet, low dry", pair.fault),
                _ => ("fault: no reading", pair.fault),
            };
            // Each state debounces on its own, so a slosh between two states
            // keeps the previous decision until one state has held.
            let key = format!("{}#{state}", pair.id);
            for other in [
                "empty",
                "between",
                "full",
                "fault: high wet, low dry",
                "fault: no reading",
            ] {
                if other != state {
                    self.since.remove(&format!("{}#{other}", pair.id));
                }
            }
            if self.held(&key, true, pair.for_s, now) {
                if pair.latch_empty && state == "empty" && action == Action::Stop {
                    self.latched
                        .insert(pair.id.clone(), (pair.motor.clone(), Action::Stop));
                }
                self.pair_last.insert(pair.id.clone(), action);
                apply(
                    &mut out,
                    &pair.motor,
                    action,
                    format!("{}: {state}", pair.id),
                );
            } else {
                // Not settled yet: keep this pair's last settled action.
                let prev = self
                    .pair_last
                    .get(&pair.id)
                    .copied()
                    .unwrap_or(Action::Stop);
                apply(
                    &mut out,
                    &pair.motor,
                    prev,
                    format!("{}: settling ({state})", pair.id),
                );
            }
        }

        for (id, (motor, action)) in &self.latched {
            apply(
                &mut out,
                motor,
                *action,
                format!("{id}: latched, needs trip-reset"),
            );
        }

        let started = *self.started.get_or_insert(now);
        if now.saturating_duration_since(started)
            < Duration::from_secs_f64(self.plan.startup_hold_s)
        {
            for d in out.values_mut() {
                d.action = Action::Stop;
                d.reasons.push("starting up: waiting for readings".into());
            }
        }

        for (motor, d) in &out {
            let prev = self.last.get(motor).copied().unwrap_or(Action::Stop);
            if prev == Action::Stop && d.action != Action::Stop {
                self.permitted_at.insert(motor.clone(), now);
            }
            self.last.insert(motor.clone(), d.action);
        }
        out
    }

    /// Coil states that carry out the decisions: run permit ON unless STOP,
    /// slow ON only for SLOW.
    pub fn coils(&self, decisions: &BTreeMap<String, Decision>) -> BTreeMap<u16, bool> {
        let mut coils = BTreeMap::new();
        for (name, motor) in &self.plan.motors {
            let action = decisions.get(name).map_or(Action::Stop, |d| d.action);
            coils.insert(motor.run_coil, action != Action::Stop);
            if let Some(slow) = motor.slow_coil {
                coils.insert(slow, action == Action::Slow);
            }
        }
        coils
    }
}

/// Coil states for the Modbus poller that owns the relay module's port to
/// write each cycle, and how the last write went.
#[derive(Debug, Default)]
pub struct Outputs {
    pub slave: u8,
    pub desired: BTreeMap<u16, bool>,
    pub last_ok: Option<Instant>,
    pub last_error: Option<String>,
}

pub type SharedOutputs = Arc<Mutex<Outputs>>;

#[cfg(test)]
mod tests {
    use super::*;

    fn latest(v: Option<f64>, at: Instant) -> Latest {
        Latest {
            value: v,
            quality: if v.is_some() {
                Quality::Good
            } else {
                Quality::CommError
            },
            fault: None,
            at,
        }
    }

    fn plan() -> Plan {
        serde_json::from_str(
            r#"{
              "startup_hold_s": 0,
              "motors": {
                "P-101": {"run_coil": 6, "slow_coil": 7},
                "P-103": {"run_coil": 5}
              },
              "trips": [
                {"id": "pt05_high", "sensor": "PT_05", "above": 4.0, "clear_band": 0.3,
                 "motor": "P-101", "action": "slow", "for_s": 2, "on_bad_data": "run"},
                {"id": "pt05_high_high", "sensor": "PT_05", "above": 5.0,
                 "motor": "P-101", "action": "stop", "for_s": 1, "latch": true},
                {"id": "pt05_low", "sensor": "PT_05", "below": 0.3, "motor": "P-101",
                 "action": "stop", "for_s": 5, "ignore_after_start_s": 20, "on_bad_data": "run"}
              ],
              "float_pairs": [
                {"id": "koh_tank", "low": "float_3", "high": "float_4", "motor": "P-103",
                 "empty": "stop", "between": "run", "full": "run", "latch_empty": true}
              ]
            }"#,
        )
        .unwrap()
    }

    fn readings(t: Instant, pt05: Option<f64>, f3: f64, f4: f64) -> BTreeMap<String, Latest> {
        BTreeMap::from([
            ("PT_05".to_string(), latest(pt05, t)),
            ("float_3".to_string(), latest(Some(f3), t)),
            ("float_4".to_string(), latest(Some(f4), t)),
        ])
    }

    #[test]
    fn validation_refuses_the_damper_and_shared_coils() {
        assert!(plan().validate().is_ok());
        let mut p = plan();
        p.motors.get_mut("P-103").unwrap().run_coil = 3;
        assert!(p.validate().unwrap_err().to_string().contains("damper"));
        let mut p = plan();
        p.motors.get_mut("P-103").unwrap().run_coil = 6;
        assert!(p.validate().is_err());
        let mut p = plan();
        p.motors.get_mut("P-101").unwrap().slow_coil = None;
        assert!(p.validate().unwrap_err().to_string().contains("slow"));
    }

    #[test]
    fn debounce_then_slow_then_stop_and_latch() {
        let mut e = Engine::new(plan());
        let t0 = Instant::now();
        let d = e.evaluate(&readings(t0, Some(2.0), 1.0, 0.0), t0);
        assert_eq!(d["P-101"].action, Action::Run);
        // Above 4 bar, but not yet for 2 s.
        let t1 = t0 + Duration::from_secs(30);
        assert_eq!(
            e.evaluate(&readings(t1, Some(4.5), 1.0, 0.0), t1)["P-101"].action,
            Action::Run
        );
        let t2 = t1 + Duration::from_secs(3);
        let d = e.evaluate(&readings(t2, Some(4.5), 1.0, 0.0), t2);
        assert_eq!(d["P-101"].action, Action::Slow);
        assert_eq!(
            e.coils(&d),
            BTreeMap::from([(5, true), (6, true), (7, true)])
        );
        // Inside the clear band it stays slow.
        let t3 = t2 + Duration::from_secs(1);
        assert_eq!(
            e.evaluate(&readings(t3, Some(3.8), 1.0, 0.0), t3)["P-101"].action,
            Action::Slow
        );
        // Over 5 bar: stop, and it stays stopped after the pressure falls.
        let t4 = t3 + Duration::from_secs(1);
        e.evaluate(&readings(t4, Some(5.5), 1.0, 0.0), t4);
        let t5 = t4 + Duration::from_secs(2);
        let d = e.evaluate(&readings(t5, Some(5.5), 1.0, 0.0), t5);
        assert_eq!(d["P-101"].action, Action::Stop);
        assert!(!e.coils(&d)[&6]);
        let t6 = t5 + Duration::from_secs(5);
        let d = e.evaluate(&readings(t6, Some(2.0), 1.0, 0.0), t6);
        assert_eq!(d["P-101"].action, Action::Stop);
        assert!(d["P-101"].reasons.iter().any(|r| r.contains("latched")));
        assert_eq!(e.reset("P-101"), 1);
        let t7 = t6 + Duration::from_secs(1);
        assert_eq!(
            e.evaluate(&readings(t7, Some(2.0), 1.0, 0.0), t7)["P-101"].action,
            Action::Run
        );
    }

    #[test]
    fn low_pressure_is_ignored_while_the_pump_starts() {
        let mut e = Engine::new(plan());
        let t0 = Instant::now();
        // Permitted at t0; 0 bar is normal for the first 20 s.
        e.evaluate(&readings(t0, Some(0.0), 1.0, 0.0), t0);
        let t1 = t0 + Duration::from_secs(15);
        assert_eq!(
            e.evaluate(&readings(t1, Some(0.0), 1.0, 0.0), t1)["P-101"].action,
            Action::Run
        );
        let t2 = t0 + Duration::from_secs(21);
        e.evaluate(&readings(t2, Some(0.0), 1.0, 0.0), t2);
        let t3 = t2 + Duration::from_secs(6);
        assert_eq!(
            e.evaluate(&readings(t3, Some(0.0), 1.0, 0.0), t3)["P-101"].action,
            Action::Stop
        );
    }

    #[test]
    fn bad_data_follows_the_trip_setting() {
        let mut e = Engine::new(plan());
        let t0 = Instant::now();
        // pt05_high_high defaults to STOP on bad data.
        e.evaluate(&readings(t0, None, 1.0, 0.0), t0);
        let t1 = t0 + Duration::from_secs(2);
        let d = e.evaluate(&readings(t1, None, 1.0, 0.0), t1);
        assert_eq!(d["P-101"].action, Action::Stop);
        // A stale reading is bad data too.
        let mut e = Engine::new(plan());
        let old = t0;
        let later = t0 + Duration::from_secs(60);
        let r = readings(old, Some(2.0), 1.0, 0.0);
        e.evaluate(&r, later);
        let d = e.evaluate(&r, later + Duration::from_secs(2));
        assert_eq!(d["P-101"].action, Action::Stop);
        assert_eq!(d["P-103"].action, Action::Stop);
    }

    #[test]
    fn float_pair_states() {
        let mut e = Engine::new(plan());
        let t0 = Instant::now();
        let step = |e: &mut Engine, t: Instant, f3: f64, f4: f64| {
            e.evaluate(&readings(t, Some(2.0), f3, f4), t);
            let t2 = t + Duration::from_secs(4);
            e.evaluate(&readings(t2, Some(2.0), f3, f4), t2)["P-103"].clone()
        };
        assert_eq!(step(&mut e, t0, 1.0, 1.0).action, Action::Run); // full
        assert_eq!(
            step(&mut e, t0 + Duration::from_secs(10), 1.0, 0.0).action,
            Action::Run
        ); // between
        let d = step(&mut e, t0 + Duration::from_secs(20), 0.0, 1.0); // impossible
        assert_eq!(d.action, Action::Stop);
        assert!(d.reasons[0].contains("fault"));
        let d = step(&mut e, t0 + Duration::from_secs(30), 0.0, 0.0); // empty, latched
        assert_eq!(d.action, Action::Stop);
        // Refilled, but the dry-run latch holds until reset.
        let d = step(&mut e, t0 + Duration::from_secs(40), 1.0, 1.0);
        assert_eq!(d.action, Action::Stop);
        e.reset("all");
        assert_eq!(
            step(&mut e, t0 + Duration::from_secs(50), 1.0, 1.0).action,
            Action::Run
        );
    }

    #[test]
    fn a_brief_slosh_does_not_restart_a_stopped_pump() {
        let mut p = plan();
        p.float_pairs[0].latch_empty = false;
        let mut e = Engine::new(p);
        let t0 = Instant::now();
        e.evaluate(&readings(t0, Some(2.0), 0.0, 0.0), t0);
        let t1 = t0 + Duration::from_secs(4);
        assert_eq!(
            e.evaluate(&readings(t1, Some(2.0), 0.0, 0.0), t1)["P-103"].action,
            Action::Stop
        );
        // One second of "between" is not enough to permit it again.
        let t2 = t1 + Duration::from_secs(1);
        assert_eq!(
            e.evaluate(&readings(t2, Some(2.0), 1.0, 0.0), t2)["P-103"].action,
            Action::Stop
        );
        let t3 = t2 + Duration::from_secs(4);
        assert_eq!(
            e.evaluate(&readings(t3, Some(2.0), 1.0, 0.0), t3)["P-103"].action,
            Action::Run
        );
    }

    #[test]
    fn fill_control_stops_at_high_and_restarts_below_low() {
        let mut p = plan();
        let pair = &mut p.float_pairs[0];
        pair.empty = Action::Run;
        pair.between = Action::Run;
        pair.full = Action::Stop;
        pair.latch_empty = false;
        pair.between_keeps_last = true;
        let mut e = Engine::new(p);
        let t0 = Instant::now();
        let at = |e: &mut Engine, secs: u64, f3: f64, f4: f64| {
            let t = t0 + Duration::from_secs(secs);
            e.evaluate(&readings(t, Some(2.0), f3, f4), t);
            let t2 = t + Duration::from_secs(4);
            e.evaluate(&readings(t2, Some(2.0), f3, f4), t2)["P-103"].action
        };
        assert_eq!(at(&mut e, 0, 1.0, 0.0), Action::Run); // between at start: run
        assert_eq!(at(&mut e, 10, 1.0, 1.0), Action::Stop); // high float lifts
        assert_eq!(at(&mut e, 20, 1.0, 0.0), Action::Stop); // falling, still above low
        assert_eq!(at(&mut e, 30, 0.0, 0.0), Action::Run); // below low: fill again
        assert_eq!(at(&mut e, 40, 1.0, 0.0), Action::Run); // rising through the band
        assert_eq!(at(&mut e, 50, 0.0, 1.0), Action::Stop); // impossible: stop
    }

    #[test]
    fn the_example_plan_in_the_repo_is_valid() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../edge/interlocks.json");
        let plan = Plan::load(&path)
            .unwrap()
            .expect("edge/interlocks.json exists");
        assert!(!plan.motors.is_empty());
    }
}
