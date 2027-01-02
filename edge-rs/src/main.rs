use airthra_edge::config::{self, Config};
use airthra_edge::hmi::{self, layout::Layout, protocol::Parser, ui::Ui};
use airthra_edge::interlock::{self, Action, Engine, Outputs, Plan};
use airthra_edge::model::{
    classify, lock, median, rfc3339, Latest, Quality, Reading, SensorSpec, Shared, State,
};
use airthra_edge::sensors::{self, Poller};
use airthra_edge::store::Store;
use airthra_edge::{notify, tools, uplink, wifi};
use anyhow::{bail, Context, Result};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};
use time::OffsetDateTime;

const USAGE: &str = "usage: airthra-edge <command>
  run [--mock]       poll sensors, drive the screen, publish to the cloud
  check [--mock]     read every sensor once and print why any of them fail
  discover [--write] [--modbus] [--skip PORT]...
                     list 1-Wire probe ids, serial adapters, the PMS7003 and
                     (with --modbus) every Modbus address that answers;
                     --write fills placeholder probe ids in onewire_map.json
  relay NAME on|off [--bus PORT] [--yes-i-know-this-is-the-damper]
                     switch one relay on the Modbus relay module (slave 2)
  analog-mode [CHANNEL MODE] [--bus PORT] [--slave N]
                     show the Waveshare analog module's channel modes, or set
                     one (MODE is 0-5v, 1-5v, 0-20ma, 4-20ma or raw)
  ph-cal MV_AT_PH7 MV_AT_PH4
                     print the pH scale and offset for modbus_map.json
  export [--from T] [--to T] [--sensor ID]
                     print recorded readings as JSON lines (T is UTC, e.g. 2026-11-29)
  interlocks [--mock] print the motor interlock plan in interlocks.json, then
                     read every sensor once and show what each motor would do
  trip-reset MOTOR|all
                     clear latched interlock trips on a running daemon
  hmi-probe          test the screen link: send a value, print what comes back
  hmi-layout [DIR]   write the screen editor project, build sheet and preview";

/// The value after `--name`, if given.
fn option<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mock = args.iter().any(|a| a == "--mock");
    match args.first().map(String::as_str) {
        Some("run") => run(Config::load(mock)?),
        Some("check") => check(&Config::load(mock)?),
        Some("discover") => {
            let config = Config::load(true)?;
            let skip: Vec<String> = args
                .windows(2)
                .filter(|w| w[0] == "--skip")
                .map(|w| w[1].clone())
                .chain(config.hmi.as_ref().map(|h| h.port.clone()))
                .collect();
            tools::discover(
                &config.maps_dir,
                args.iter().any(|a| a == "--write"),
                args.iter().any(|a| a == "--modbus"),
                &skip,
            )
        }
        Some("relay") => {
            let (Some(name), Some(state)) = (args.get(1), args.get(2)) else {
                bail!("usage: airthra-edge relay NAME on|off [--bus PORT]");
            };
            let bus = option(&args, "--bus")
                .map(str::to_string)
                .or_else(|| std::env::var("RELAY_BUS").ok())
                .unwrap_or_else(|| "/dev/ttyUSB0".into());
            tools::relay(
                name,
                state,
                &bus,
                args.iter().any(|a| a == "--yes-i-know-this-is-the-damper"),
            )
        }
        Some("analog-mode") => {
            let bus = option(&args, "--bus")
                .map(str::to_string)
                .or_else(|| std::env::var("ANALOG_BUS").ok())
                .or_else(|| std::env::var("RELAY_BUS").ok())
                .unwrap_or_else(|| "/dev/ttyUSB0".into());
            let slave = match option(&args, "--slave") {
                Some(n) => n.parse().context("--slave takes a number")?,
                None => tools::ANALOG_SLAVE,
            };
            let set = match (args.get(1), args.get(2)) {
                (Some(channel), Some(mode)) if !channel.starts_with("--") => Some((
                    channel.parse().context("CHANNEL is a number from 1 to 8")?,
                    mode.as_str(),
                )),
                _ => None,
            };
            tools::analog_mode(&bus, slave, set)
        }
        Some("ph-cal") => {
            let (Some(at7), Some(at4)) = (args.get(1), args.get(2)) else {
                bail!("usage: airthra-edge ph-cal MV_AT_PH7 MV_AT_PH4");
            };
            let (scale, offset) = tools::ph_calibration(
                at7.parse().context("MV_AT_PH7 is a number")?,
                at4.parse().context("MV_AT_PH4 is a number")?,
            )?;
            println!(
                "In modbus_map.json, entry pH: \"scale\": {scale:.7}, \"offset\": {offset:.4}"
            );
            Ok(())
        }
        Some("export") => {
            let config = Config::load(true)?;
            let from = option(&args, "--from")
                .map(tools::timestamp_bound)
                .transpose()?;
            let to = option(&args, "--to")
                .map(tools::timestamp_bound)
                .transpose()?;
            let database = config.data_dir.join(format!("{}.db", config.plant_id));
            anyhow::ensure!(database.exists(), "no local log at {}", database.display());
            let store = Store::open(&database)?;
            let stdout = std::io::stdout();
            let mut out = std::io::BufWriter::new(stdout.lock());
            let n = store.export(
                from.as_deref(),
                to.as_deref(),
                option(&args, "--sensor"),
                &mut out,
            )?;
            out.flush()?;
            eprintln!("{n} readings");
            Ok(())
        }
        Some("interlocks") => interlocks(&Config::load(mock)?),
        Some("trip-reset") => {
            let Some(motor) = args.get(1) else {
                bail!("usage: airthra-edge trip-reset MOTOR|all");
            };
            let config = Config::load(true)?;
            let plan = Plan::load(&config.maps_dir.join("interlocks.json"))?
                .context("no interlocks.json in MAPS_DIR")?;
            anyhow::ensure!(
                motor == "all" || plan.motors.contains_key(motor),
                "unknown motor {motor}; the plan has {}",
                plan.motors.keys().cloned().collect::<Vec<_>>().join(", ")
            );
            std::fs::write(config.data_dir.join(RESET_FILE), motor)
                .context("writing the reset request (run as the daemon's user)")?;
            println!("asked the daemon to reset {motor}; it clears latches whose cause has gone");
            Ok(())
        }
        Some("hmi-probe") => probe(),
        Some("hmi-layout") => {
            let dir = args.get(1).map_or("edge-rs/hmi", String::as_str);
            write_layout(Path::new(dir), &Config::load(true)?)
        }
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2)
        }
    }
}

fn load_sensors(path: &Path) -> Result<Vec<SensorSpec>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading the sensor list {}", path.display()))?;
    let sensors: Vec<SensorSpec> =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    if sensors.is_empty() {
        bail!("{} lists no sensors", path.display());
    }
    Ok(sensors)
}

fn pollers(config: &Config, sensors: &[SensorSpec]) -> Result<Vec<Box<dyn Poller>>> {
    pollers_with_outputs(config, sensors, None)
}

fn pollers_with_outputs(
    config: &Config,
    sensors: &[SensorSpec],
    relays: Option<(String, interlock::SharedOutputs)>,
) -> Result<Vec<Box<dyn Poller>>> {
    if config.mock {
        Ok(vec![Box::new(sensors::Mock::new(sensors.to_vec()))])
    } else {
        sensors::build_with_outputs(sensors, &config.maps_dir, relays)
    }
}

/// File in DATA_DIR through which `trip-reset` asks the daemon to clear latches.
const RESET_FILE: &str = "trip-reset";

/// The interlocks inside the daemon: evaluates twice a second, shows changes
/// on the screen and in the log, and (armed) hands coil states to the relay bus.
struct Interlocks {
    engine: Engine,
    outputs: Option<interlock::SharedOutputs>,
    shown: std::collections::BTreeMap<String, (Action, String)>,
    last_eval: Option<Instant>,
    relay_fault_shown: bool,
    started: Instant,
    reset_file: std::path::PathBuf,
}

impl Interlocks {
    fn tick(&mut self, shared: &Shared) {
        if self
            .last_eval
            .is_some_and(|t| t.elapsed() < Duration::from_millis(500))
        {
            return;
        }
        self.last_eval = Some(Instant::now());
        if let Ok(motor) = std::fs::read_to_string(&self.reset_file) {
            let _ = std::fs::remove_file(&self.reset_file);
            let motor = motor.trim().to_string();
            let n = self.engine.reset(&motor);
            lock(shared).note(format!("trip reset {motor}: {n} cleared"));
            eprintln!("interlock: trip-reset {motor}, {n} latch(es) cleared");
        }
        let latest = lock(shared).latest.clone();
        let decisions = self.engine.evaluate(&latest, Instant::now());
        let armed = self.outputs.is_some();
        for (motor, d) in &decisions {
            let why = d.reasons.join("; ");
            let changed = self.shown.get(motor).is_none_or(|(a, _)| *a != d.action);
            if changed {
                let verb = if armed { "" } else { "would " };
                let line = format!("{motor} {verb}{}", d.action.word());
                eprintln!(
                    "interlock: {line}{}{why}",
                    if why.is_empty() { "" } else { ": " }
                );
                lock(shared).note(line);
            }
            self.shown.insert(motor.clone(), (d.action, why));
        }
        if let Some(outputs) = &self.outputs {
            let coils = self.engine.coils(&decisions);
            let mut o = outputs.lock().unwrap_or_else(|e| e.into_inner());
            o.desired = coils;
            let silent =
                o.last_ok.map_or(self.started.elapsed(), |t| t.elapsed()) > Duration::from_secs(10);
            if silent && !self.relay_fault_shown {
                let why = o.last_error.clone().unwrap_or_else(|| "no reply".into());
                eprintln!("interlock: relay module not answering: {why}");
                lock(shared).note("RELAYS NOT ANSWERING");
            }
            self.relay_fault_shown = silent;
        }
    }
}

fn interlocks(config: &Config) -> Result<()> {
    let path = config.maps_dir.join("interlocks.json");
    let plan = Plan::load(&path)?.with_context(|| format!("no {}", path.display()))?;
    println!("Motors (relay N = coil N-1):");
    for (name, m) in &plan.motors {
        let slow = m
            .slow_coil
            .map(|c| format!(", slow = relay {}", c + 1))
            .unwrap_or_default();
        println!("  {name:<8} run permit = relay {}{slow}", m.run_coil + 1);
    }
    println!("Trips:");
    for t in &plan.trips {
        let limit = match (t.above, t.below) {
            (Some(a), Some(b)) => format!("above {a} or below {b}"),
            (Some(a), None) => format!("above {a}"),
            (None, Some(b)) => format!("below {b}"),
            (None, None) => String::new(),
        };
        println!(
            "  {:<22} {} {limit} for {}s -> {} {}{} (bad data: {})",
            t.id,
            t.sensor,
            t.for_s,
            t.motor,
            t.action.word(),
            if t.latch { ", latched" } else { "" },
            t.on_bad_data.word()
        );
    }
    for p in &plan.float_pairs {
        println!(
            "  {:<22} {} (low) + {} (high) -> {}: empty {}, between {}, full {}, fault {}",
            p.id,
            p.low,
            p.high,
            p.motor,
            p.empty.word(),
            p.between.word(),
            p.full.word(),
            p.fault.word()
        );
    }

    let sensors = load_sensors(&config.sensors_file)?;
    let specs: HashMap<_, _> = sensors.iter().map(|s| (s.sensor_id.as_str(), s)).collect();
    let mut latest = std::collections::BTreeMap::new();
    for mut poller in pollers(config, &sensors)? {
        poller.refresh();
        for id in poller.sensor_ids() {
            if let Some(spec) = specs.get(id.as_str()) {
                latest.insert(
                    id.clone(),
                    classify(spec, poller.read(&id).map(|v| spec.calibrate(v))),
                );
            }
        }
    }
    // One reading each, so debounce and start-up hold are skipped here.
    let mut plan = plan;
    plan.startup_hold_s = 0.0;
    for t in &mut plan.trips {
        t.for_s = 0.0;
        t.ignore_after_start_s = 0.0;
    }
    for p in &mut plan.float_pairs {
        p.for_s = 0.0;
    }
    let mut engine = Engine::new(plan);
    let decisions = engine.evaluate(&latest, Instant::now());
    println!("Now (one reading each, no relay is switched):");
    for (motor, d) in &decisions {
        println!(
            "  {motor:<8} {:<5} {}",
            d.action.word(),
            d.reasons.join("; ")
        );
    }
    Ok(())
}

/// Calibration then the median filter, before range classification.
fn condition(
    spec: &SensorSpec,
    result: airthra_edge::model::ReadResult,
    window: &mut VecDeque<f64>,
) -> airthra_edge::model::ReadResult {
    let value = spec.calibrate(result?);
    let size = spec.median_window();
    if size <= 1 || !value.is_finite() {
        return Ok(value);
    }
    window.push_back(value);
    while window.len() > size {
        window.pop_front();
    }
    Ok(median(window.make_contiguous()).unwrap_or(value))
}

/// Reads one poller forever. A DS18B20-style probe that repeats the exact same
/// value five times running is flagged as stuck.
fn poll_loop(
    mut poller: Box<dyn Poller>,
    specs: HashMap<String, SensorSpec>,
    interval: Duration,
    results: Sender<(String, Latest)>,
    shared: Shared,
) {
    let ids = poller.sensor_ids();
    let mut history: HashMap<String, VecDeque<u64>> = HashMap::new();
    let mut windows: HashMap<String, VecDeque<f64>> = HashMap::new();
    let mut faults: HashMap<String, &'static str> = HashMap::new();
    loop {
        let started = Instant::now();
        poller.refresh();
        for id in &ids {
            let Some(spec) = specs.get(id) else { continue };
            let raw = poller.read(id);
            let window = windows.entry(id.clone()).or_default();
            if raw.is_err() {
                window.clear(); // never mix values from before and after a fault
            }
            let mut latest = classify(spec, condition(spec, raw, window));
            if let (Some(value), Some("onewire")) = (latest.value, spec.interface.as_deref()) {
                let seen = history.entry(id.clone()).or_default();
                seen.push_back(value.to_bits());
                if seen.len() > 5 {
                    seen.pop_front();
                }
                let stuck = seen.len() == 5 && seen.iter().all(|&v| v == value.to_bits());
                if stuck && latest.quality == Quality::Good {
                    latest.quality = Quality::Frozen;
                }
            }
            // Log a fault when it appears or changes, not on every cycle.
            match &latest.fault {
                Some(f) if faults.insert(id.clone(), f.short) != Some(f.short) => {
                    eprintln!("{}: {id}: {} ({})", poller.name(), f.short, f.detail);
                    lock(&shared).note(format!("{id} {}", f.short));
                }
                None if faults.remove(id).is_some() => {
                    eprintln!("{}: {id}: recovered", poller.name());
                    lock(&shared).note(format!("{id} recovered"));
                }
                _ => {}
            }
            if results.send((id.clone(), latest)).is_err() {
                return;
            }
        }
        std::thread::sleep(interval.saturating_sub(started.elapsed()));
    }
}

/// Earliest time the clock can legitimately show (2026-08-01 UTC). A Pi with
/// no clock battery can boot far in the past.
const BUILD_EPOCH: i64 = 1_785_542_400;

/// True if `now` is plausible given the newest time already recorded.
fn clock_trusted(now: i64, watermark: i64, synced: bool) -> bool {
    synced && now >= BUILD_EPOCH && now >= watermark - 120
}

/// Whether the clock has been set from the network. systemd-timesyncd (the
/// Raspberry Pi OS default) leaves this flag file once synced; otherwise ask
/// timedatectl. None when neither can answer, so a dev machine isn't blocked.
fn ntp_synchronised() -> Option<bool> {
    if Path::new("/run/systemd/timesync/synchronized").exists() {
        return Some(true);
    }
    let out = std::process::Command::new("timedatectl")
        .args(["show", "-p", "NTPSynchronized", "--value"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .eq_ignore_ascii_case("yes"),
    )
}

/// A Pi with no clock battery boots at its last saved time, which passes the
/// other clock checks but is wrong. This waits for NTP or a fitted RTC, and
/// caches the answer so timedatectl isn't asked on every reading.
struct TimeSource {
    required: bool,
    rtc_fitted: bool,
    synced: bool,
    checked: Option<Instant>,
}

impl TimeSource {
    fn new(config: &Config) -> Self {
        Self {
            required: config.require_time_sync,
            rtc_fitted: config.rtc_fitted,
            synced: false,
            checked: None,
        }
    }

    fn synced(&mut self) -> bool {
        if !self.required || self.synced {
            return true; // once set, the kernel keeps time until reboot
        }
        if self
            .checked
            .is_some_and(|t| t.elapsed() < Duration::from_secs(15))
        {
            return false;
        }
        self.checked = Some(Instant::now());
        let rtc = self.rtc_fitted && Path::new("/dev/rtc0").exists();
        self.synced = rtc || ntp_synchronised().unwrap_or(true);
        self.synced
    }
}

fn run(config: Config) -> Result<()> {
    let sensors = load_sensors(&config.sensors_file)?;
    let specs: HashMap<_, _> = sensors
        .iter()
        .map(|s| (s.sensor_id.clone(), s.clone()))
        .collect();
    let shared: Shared = std::sync::Arc::new(std::sync::Mutex::new(State::default()));
    let database = config.data_dir.join(format!("{}.db", config.plant_id));
    let mut store = Store::open(&database)?;
    let watermark_path = config.data_dir.join(format!("{}.clock", config.plant_id));
    let mut watermark: i64 = std::fs::read_to_string(&watermark_path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    let mut time_source = TimeSource::new(&config);
    {
        let mut state = lock(&shared);
        state.clock_ok = clock_trusted(
            OffsetDateTime::now_utc().unix_timestamp(),
            watermark,
            time_source.synced(),
        );
        state.cloud_enabled = config.mqtt.is_some();
        state.started = Some(Instant::now());
        state.note(format!("started, {} sensors", sensors.len()));
        if !state.clock_ok {
            state.note("clock bad: not recording");
        }
        if !state.cloud_enabled {
            state.note("MQTT_HOST unset: no cloud");
        }
    }
    eprintln!(
        "airthra-edge: plant {} with {} sensors, {} data",
        config.plant_id,
        sensors.len(),
        if config.mock { "SIMULATED" } else { "hardware" }
    );

    if let Some(settings) = config.hmi.clone() {
        let backend: Box<dyn wifi::Backend> = if config.mock {
            Box::new(wifi::MockWifi::default())
        } else {
            Box::new(wifi::NetworkManager)
        };
        let (sensors, shared) = (sensors.clone(), shared.clone());
        let pin = config.hmi_admin_pin.clone();
        if pin.is_none() {
            eprintln!("hmi: HMI_ADMIN_PIN unset, so Wi-Fi cannot be changed from the screen");
        }
        std::thread::spawn(move || hmi::run(settings, sensors, shared, backend, pin));
    } else {
        eprintln!("hmi: off (set HMI_ENABLED=true)");
    }

    match config.mqtt.clone() {
        Some(mqtt) => {
            let (plant, database, shared) =
                (config.plant_id.clone(), database.clone(), shared.clone());
            std::thread::spawn(move || {
                // The screen and local log keep working if this fails.
                if let Err(e) = uplink::run(mqtt, plant, database, shared) {
                    eprintln!("mqtt: publishing stopped: {e:#}");
                    std::process::exit(1); // systemd restarts us
                }
            });
        }
        None => eprintln!("mqtt: off (set MQTT_HOST)"),
    }

    let plan = Plan::load(&config.maps_dir.join("interlocks.json"))?;
    let mut interlocks = plan.map(|plan| {
        let armed = config.interlocks_armed;
        let bus = plan
            .relay_bus
            .clone()
            .unwrap_or_else(|| config.relay_bus.clone());
        let outputs = armed.then(|| {
            std::sync::Arc::new(std::sync::Mutex::new(Outputs {
                slave: plan.relay_slave,
                ..Outputs::default()
            }))
        });
        let motors = plan.motors.len();
        eprintln!(
            "interlock: {motors} motors, {}",
            if armed {
                format!("ARMED: switching relays on {bus}")
            } else {
                "not armed: showing what it would do (INTERLOCKS_ARMED=true to switch relays)"
                    .into()
            }
        );
        lock(&shared).note(if armed {
            "interlocks ARMED"
        } else {
            "interlocks: watch only"
        });
        (
            Interlocks {
                engine: Engine::new(plan),
                outputs: outputs.clone(),
                shown: Default::default(),
                last_eval: None,
                relay_fault_shown: false,
                started: Instant::now(),
                reset_file: config.data_dir.join(RESET_FILE),
            },
            outputs.map(|o| (bus, o)),
        )
    });
    let relays = interlocks.as_mut().and_then(|(_, relays)| relays.take());
    let mut interlocks = interlocks.map(|(i, _)| i);

    let (results_tx, results) = channel();
    for poller in pollers_with_outputs(&config, &sensors, relays)? {
        let (specs, tx, interval) = (specs.clone(), results_tx.clone(), config.poll_interval);
        let shared = shared.clone();
        std::thread::spawn(move || poll_loop(poller, specs, interval, tx, shared));
    }
    drop(results_tx);

    let source = if config.mock { "mock" } else { "hardware" };
    notify::send("READY=1");
    // Pinged only while readings arrive, so systemd restarts a wedged daemon.
    let mut last_reading = Instant::now();
    let mut last_ping: Option<Instant> = None;
    let mut batch = Vec::new();
    let mut last_flush = Instant::now();
    let mut last_prune: Option<Instant> = None;
    loop {
        match results.recv_timeout(Duration::from_millis(200)) {
            Ok((sensor_id, latest)) => {
                last_reading = Instant::now();
                let now = OffsetDateTime::now_utc();
                let trusted = clock_trusted(now.unix_timestamp(), watermark, time_source.synced());
                let mut state = lock(&shared);
                if state.clock_ok != trusted {
                    state.note(if trusted {
                        "clock ok: recording"
                    } else {
                        "clock bad: not recording"
                    });
                }
                state.clock_ok = trusted;
                if trusted {
                    watermark = watermark.max(now.unix_timestamp());
                    batch.push(Reading {
                        plant_id: config.plant_id.clone(),
                        sensor_id: sensor_id.clone(),
                        ts: rfc3339(now),
                        value: latest.value,
                        quality_flag: latest.quality as u8,
                        source: source.into(),
                    });
                }
                state.latest.insert(sensor_id, latest);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("all sensor threads stopped"),
        }
        if let Some(interlocks) = interlocks.as_mut() {
            interlocks.tick(&shared);
        }
        if last_reading.elapsed() < Duration::from_secs(60)
            && last_ping.is_none_or(|t| t.elapsed() >= Duration::from_secs(10))
        {
            notify::send("WATCHDOG=1");
            last_ping = Some(Instant::now());
        }
        if last_flush.elapsed() >= Duration::from_secs(1) && !batch.is_empty() {
            store.insert(&batch)?;
            lock(&shared).recorded += batch.len() as u64;
            batch.clear();
            std::fs::write(&watermark_path, watermark.to_string())?;
            if last_prune.is_none_or(|t| t.elapsed() >= Duration::from_secs(3600)) {
                store.prune(OffsetDateTime::now_utc(), config.retention_days)?;
                last_prune = Some(Instant::now());
            }
            last_flush = Instant::now();
        }
    }
}

fn check(config: &Config) -> Result<()> {
    let sensors = load_sensors(&config.sensors_file)?;
    let specs: HashMap<_, _> = sensors.iter().map(|s| (s.sensor_id.as_str(), s)).collect();
    let mut good = 0;
    for mut poller in pollers(config, &sensors)? {
        println!("[{}]", poller.name());
        poller.refresh();
        for id in poller.sensor_ids() {
            let Some(spec) = specs.get(id.as_str()) else {
                continue;
            };
            let latest = classify(spec, poller.read(&id).map(|v| spec.calibrate(v)));
            match (latest.value, latest.fault) {
                (Some(v), _) => {
                    good += 1;
                    println!("  {id:<18} {v:>12.3} {:<6} {:?}", spec.unit, latest.quality);
                }
                (None, fault) => {
                    let f = fault
                        .map(|f| format!("{:<9} {}", f.short, f.detail))
                        .unwrap_or_default();
                    println!("  {id:<18} {f}");
                }
            }
        }
    }
    println!("{good} of {} sensors returned a value", sensors.len());
    Ok(())
}

/// Commissioning tool for the parts of the protocol the manual leaves open.
fn probe() -> Result<()> {
    let settings = config::hmi_settings()?;
    let mut port = serialport::new(&settings.port, settings.baud)
        .timeout(Duration::from_millis(100))
        .open()
        .with_context(|| format!("opening {}", settings.port))?;
    let layout = Layout::new();
    let mut parser = Parser::default();
    println!(
        "Probing {} at {} baud. RealTimeText id 000 on page 0 should count up.\n\
         Touch buttons on the screen; raw bytes and their meaning print below. Ctrl-C stops.",
        settings.port, settings.baud
    );
    // The first field on page 0, so a one-widget test project is enough.
    let field = layout.get("cloud").context("layout has no cloud field")?;
    let mut count = 0u32;
    let mut last_send = Instant::now() - Duration::from_secs(2);
    loop {
        if last_send.elapsed() >= Duration::from_secs(1) {
            count += 1;
            let mut frame =
                hmi::protocol::encode_text(field.page, field.id, &format!("TEST {count}"), 12);
            frame.extend_from_slice(&settings.terminator);
            port.write_all(&frame)?;
            println!("sent  {}", String::from_utf8_lossy(&frame).escape_debug());
            last_send = Instant::now();
        }
        let mut chunk = [0u8; 128];
        let events = match port.read(&mut chunk) {
            Ok(n) => {
                println!(
                    "got   {}",
                    String::from_utf8_lossy(&chunk[..n]).escape_debug()
                );
                parser.push(&chunk[..n])
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => parser.flush(),
            Err(e) => return Err(e.into()),
        };
        for event in events {
            let name = layout
                .touched(event.page, event.kind, event.id)
                .map_or("(not in layout)", |w| w.name.as_str());
            println!("      => {event:?} {name}");
        }
    }
}

fn write_layout(dir: &Path, config: &Config) -> Result<()> {
    let sensors = load_sensors(&config.sensors_file)?;
    // Sample figures for the preview image only.
    let mut state = State {
        clock_ok: true,
        cloud_enabled: true,
        cloud_connected: true,
        recorded: 1240,
        published: 1209,
        unsent: 31,
        last_publish: Some(Instant::now()),
        started: Some(Instant::now()),
        ..State::default()
    };
    state.note(format!("started, {} sensors", sensors.len()));
    state.note("cloud connected");
    state.note("PT_05 NO REPLY");
    let mut mock = sensors::Mock::new(sensors.clone());
    for spec in &sensors {
        let mut latest = classify(spec, mock.read(&spec.sensor_id));
        if spec.sensor_id == "PT_05" {
            latest = classify(
                spec,
                Err(airthra_edge::model::Fault::new("NO REPLY", "sample")),
            );
        }
        state.latest.insert(spec.sensor_id.clone(), latest);
    }
    // The preview shows the Wi-Fi pages as an installer sees them once unlocked.
    let mut ui = Ui::new(sensors).with_admin_pin(Some(wifi::Secret("preview".into())));
    ui.enter_pin("preview");
    let mut sample = wifi::MockWifi {
        current: "Plant-Floor".into(),
    };
    ui.wifi_result(wifi::Response::Status {
        ssid: "Plant-Floor".into(),
        ip: "192.168.100.200".into(),
    });
    ui.wifi_result(wifi::Response::Scanned(wifi::Backend::scan(&mut sample)));
    for touch in ["pick1", "tap0", "tap8", "tap17"] {
        ui.press(touch);
    }
    let layout = Layout::new();
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("BUILD_SHEET.md"), layout.build_sheet())?;
    std::fs::write(
        dir.join("preview.svg"),
        layout.preview_svg(&ui.render(&state)),
    )?;
    std::fs::write(dir.join("airthra.hmi"), hmi::project::file(&layout))?;
    println!(
        "wrote airthra.hmi, {} and preview.svg",
        dir.join("BUILD_SHEET.md").display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_gate_rejects_old_and_backwards_clocks() {
        assert!(!clock_trusted(0, 0, true));
        assert!(clock_trusted(BUILD_EPOCH + 10, 0, true));
        assert!(!clock_trusted(BUILD_EPOCH + 10, BUILD_EPOCH + 1000, true));
        // A plausible time with no NTP sync or RTC is still not trusted.
        assert!(!clock_trusted(BUILD_EPOCH + 10, 0, false));
        assert!(clock_trusted(BUILD_EPOCH + 950, BUILD_EPOCH + 1000, true));
    }
}
