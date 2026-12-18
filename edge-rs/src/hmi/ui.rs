//! Screen behaviour with no I/O: touches go in, text field contents and
//! Wi-Fi requests come out.

use super::layout::{KEY_SLOTS, LIVE_ROWS, LOG_COLS, LOG_ROWS, WIFI_ROWS};
use crate::model::{Quality, SensorSpec, State};
use crate::wifi::{Network, Request, Response, Secret};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// A reading older than this is shown as old rather than current.
const STALE_AFTER: Duration = Duration::from_secs(30);
const MAX_PASSWORD: usize = 63;
const PASSWORD_VISIBLE: usize = 24;
/// Wi-Fi changes stay unlocked this long after the last touch.
const UNLOCK_IDLE: Duration = Duration::from_secs(300);
/// Wrong PINs allowed before the keypad locks out.
const FREE_ATTEMPTS: u32 = 3;
/// First lockout; doubles with every further wrong PIN, up to an hour.
const LOCKOUT: Duration = Duration::from_secs(60);
const MAX_LOCKOUT: Duration = Duration::from_secs(3600);

/// Compares without an early exit, so timing does not reveal the PIN.
fn same(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for (i, x) in a.iter().enumerate() {
        diff |= usize::from(x ^ b.get(i % b.len().max(1)).copied().unwrap_or(0));
    }
    diff == 0
}

/// Who may change the network from the screen.
enum Guard {
    /// No PIN configured: Wi-Fi cannot be changed from the screen.
    Disabled,
    Pin {
        pin: Secret,
        unlocked_until: Option<Instant>,
        failures: u32,
        locked_until: Option<Instant>,
    },
}

/// Every printable ASCII character, in layers of `KEY_SLOTS`.
const LAYERS: [&str; 5] = [
    "abcdefghijklmnopqrst",
    "uvwxyz0123456789.-_@",
    "ABCDEFGHIJKLMNOPQRST",
    "UVWXYZ !\"#$%&'()*+,/",
    ":;<=>?[\\]^`{|}~",
];

pub struct Ui {
    sensors: Vec<SensorSpec>,
    live_page: usize,
    networks: Vec<Network>,
    wifi_page: usize,
    selected: Option<Network>,
    password: String,
    show_password: bool,
    layer: usize,
    message: String,
    busy: bool,
    ssid: String,
    ip: String,
    guard: Guard,
}

impl Ui {
    pub fn new(sensors: Vec<SensorSpec>) -> Self {
        Ui {
            sensors,
            live_page: 0,
            networks: Vec::new(),
            wifi_page: 0,
            selected: None,
            password: String::new(),
            show_password: false,
            layer: 0,
            message: "TAP SCAN".into(),
            busy: false,
            ssid: String::new(),
            ip: String::new(),
            guard: Guard::Disabled,
        }
    }

    /// Requires this PIN (typed on the keypad, then JOIN) before any Wi-Fi
    /// scan or join. Without one, the network cannot be changed from the screen.
    pub fn with_admin_pin(mut self, pin: Option<Secret>) -> Self {
        self.guard = match pin {
            Some(pin) if !pin.0.is_empty() => Guard::Pin {
                pin,
                unlocked_until: None,
                failures: 0,
                locked_until: None,
            },
            _ => Guard::Disabled,
        };
        self
    }

    /// True while Wi-Fi changes are allowed; every touch extends the window.
    fn unlocked(&mut self) -> bool {
        let now = Instant::now();
        match &mut self.guard {
            Guard::Disabled => false,
            Guard::Pin { unlocked_until, .. } => match unlocked_until {
                Some(until) if *until > now => {
                    *until = now + UNLOCK_IDLE;
                    true
                }
                _ => {
                    *unlocked_until = None;
                    false
                }
            },
        }
    }

    fn locked_message(&self) -> &'static str {
        match self.guard {
            Guard::Disabled => "WIFI LOCKED",
            Guard::Pin { .. } => "ENTER PIN",
        }
    }

    /// Same as typing `pin` on the keypad and pressing JOIN while locked.
    pub fn enter_pin(&mut self, pin: &str) {
        self.password = pin.to_string();
        self.try_pin();
    }

    /// Checks the keypad entry as the admin PIN.
    fn try_pin(&mut self) {
        let now = Instant::now();
        let entry = std::mem::take(&mut self.password);
        self.show_password = false;
        let Guard::Pin {
            pin,
            unlocked_until,
            failures,
            locked_until,
        } = &mut self.guard
        else {
            self.message = "WIFI LOCKED".into();
            return;
        };
        if locked_until.is_some_and(|t| t > now) {
            self.message = "WAIT, LOCKED".into();
            return;
        }
        if same(entry.as_bytes(), pin.0.as_bytes()) {
            *failures = 0;
            *locked_until = None;
            *unlocked_until = Some(now + UNLOCK_IDLE);
            self.message = "UNLOCKED".into();
            return;
        }
        *failures += 1;
        eprintln!("hmi: wrong Wi-Fi PIN entered ({} in a row)", failures);
        if *failures >= FREE_ATTEMPTS {
            let doublings = (*failures - FREE_ATTEMPTS).min(6);
            let wait = (LOCKOUT * 2u32.pow(doublings)).min(MAX_LOCKOUT);
            *locked_until = Some(now + wait);
            self.message = "WAIT, LOCKED".into();
        } else {
            self.message = "WRONG PIN".into();
        }
    }

    fn live_pages(&self) -> usize {
        self.sensors.len().div_ceil(LIVE_ROWS).max(1)
    }

    fn wifi_pages(&self) -> usize {
        self.networks.len().div_ceil(WIFI_ROWS).max(1)
    }

    /// Handles a press on the named widget.
    pub fn press(&mut self, name: &str) -> Option<Request> {
        let index = |prefix: &str| {
            name.strip_prefix(prefix)
                .and_then(|n| n.parse::<usize>().ok())
        };
        match name {
            "prev" => self.live_page = (self.live_page + self.live_pages() - 1) % self.live_pages(),
            "next" => self.live_page = (self.live_page + 1) % self.live_pages(),
            "scan" if !self.busy => {
                if !self.unlocked() {
                    self.message = self.locked_message().into();
                    return None;
                }
                self.busy = true;
                self.message = "SCANNING...".into();
                return Some(Request::Scan);
            }
            "more" => self.wifi_page = (self.wifi_page + 1) % self.wifi_pages(),
            "layer" => self.layer = (self.layer + 1) % LAYERS.len(),
            "del" => {
                self.password.pop();
            }
            "clear" => self.password.clear(),
            "show" => self.show_password = !self.show_password,
            "join" => return self.join(),
            _ => {
                if let Some(row) = index("pick") {
                    self.pick(self.wifi_page * WIFI_ROWS + row);
                } else if let Some(slot) = index("tap") {
                    if let Some(c) = LAYERS[self.layer].chars().nth(slot) {
                        if self.password.len() < MAX_PASSWORD {
                            self.password.push(c);
                        }
                    }
                }
            }
        }
        None
    }

    fn pick(&mut self, at: usize) {
        let Some(network) = self.networks.get(at).cloned() else {
            return;
        };
        if self.selected.as_ref().map(|s| &s.ssid) != Some(&network.ssid) {
            self.password.clear();
        }
        self.show_password = false;
        self.layer = 0;
        self.message = if network.secured {
            "TAP PASSWORD"
        } else {
            "OPEN NETWORK"
        }
        .into();
        self.selected = Some(network);
    }

    fn join(&mut self) -> Option<Request> {
        if self.busy {
            return None;
        }
        if !self.unlocked() {
            self.try_pin();
            return None;
        }
        let Some(network) = self.selected.clone() else {
            self.message = "PICK NETWORK".into();
            return None;
        };
        if network.secured && self.password.len() < 8 {
            self.message = "MIN 8 CHARS".into();
            return None;
        }
        let password = network.secured.then(|| Secret(self.password.clone()));
        self.busy = true;
        self.message = "CONNECTING..".into();
        Some(Request::Connect {
            ssid: network.ssid,
            password,
        })
    }

    /// Applies the result of a Wi-Fi request.
    pub fn wifi_result(&mut self, response: Response) {
        match response {
            Response::Scanned(Ok(networks)) => {
                self.busy = false;
                self.message = if networks.is_empty() {
                    "NONE FOUND"
                } else {
                    "TAP NETWORK"
                }
                .into();
                self.networks = networks;
                self.wifi_page = 0;
            }
            Response::Scanned(Err(e)) => {
                self.busy = false;
                eprintln!("wifi: scan failed: {e}");
                self.message = "SCAN FAILED".into();
            }
            Response::Connected(Ok(())) => {
                self.busy = false;
                self.password.clear();
                self.show_password = false;
                self.message = "CONNECTED".into();
            }
            Response::Connected(Err(e)) => {
                self.busy = false;
                eprintln!("wifi: connect failed: {e}");
                self.message = "JOIN FAILED".into();
            }
            Response::Status { ssid, ip } => {
                self.ssid = ssid;
                self.ip = ip;
            }
        }
    }

    /// The text every field should currently show, keyed by widget name.
    pub fn render(&self, state: &State) -> HashMap<String, String> {
        let mut out = HashMap::new();
        let mut set = |name: String, value: String| {
            out.insert(name, value);
        };

        // Live page.
        let cloud = if !state.cloud_enabled {
            "OFF"
        } else if state.cloud_connected {
            "OK"
        } else {
            "DOWN"
        };
        set("cloud".into(), format!("CLOUD {cloud}"));
        set(
            "pageno".into(),
            format!("{}/{}", self.live_page + 1, self.live_pages()),
        );
        set(
            "net".into(),
            if self.ssid.is_empty() {
                "NO WI-FI".into()
            } else {
                self.ssid.clone()
            },
        );
        let good = state
            .latest
            .values()
            .filter(|l| l.quality == Quality::Good && l.at.elapsed() < STALE_AFTER)
            .count();
        let alert = if !state.clock_ok {
            "CLOCK BAD".to_string()
        } else {
            format!("{good}/{} OK", self.sensors.len())
        };
        set("alert".into(), alert);
        for row in 0..LIVE_ROWS {
            let sensor = self.sensors.get(self.live_page * LIVE_ROWS + row);
            let (name, value, status) = match sensor {
                None => Default::default(),
                Some(s) => {
                    let (value, status) = reading_text(s, state);
                    (short_name(&s.sensor_id), value, status)
                }
            };
            set(format!("name{row}"), name);
            set(format!("value{row}"), value);
            set(format!("state{row}"), status);
        }

        // Status page.
        set("s_cloud".into(), cloud.into());
        set("s_sent".into(), state.published.to_string());
        set("s_queued".into(), state.unsent.to_string());
        set(
            "s_last".into(),
            state.last_publish.map_or_else(
                || "NEVER".into(),
                |at| format!("{} AGO", duration_text(at.elapsed())),
            ),
        );
        set("s_recorded".into(), state.recorded.to_string());
        let bad = self.sensors.len().saturating_sub(good);
        set("s_sensors".into(), format!("{good} OK {bad} BAD"));
        set(
            "s_clock".into(),
            if state.clock_ok { "OK" } else { "BAD" }.into(),
        );
        set(
            "s_uptime".into(),
            state
                .started
                .map_or_else(String::new, |at| duration_text(at.elapsed())),
        );
        for row in 0..LOG_ROWS {
            let line = state.events.get(row).map_or("", String::as_str);
            for col in 0..LOG_COLS {
                let part = line.chars().skip(col * 12).take(12).collect();
                set(format!("log{row}_{col}"), part);
            }
        }

        // Network list.
        set("current".into(), self.ssid.clone());
        set("ip_a".into(), self.ip.chars().take(12).collect());
        set("ip_b".into(), self.ip.chars().skip(12).collect());
        set("wmsg".into(), self.message.clone());
        for row in 0..WIFI_ROWS {
            let network = self.networks.get(self.wifi_page * WIFI_ROWS + row);
            let (ssid, signal) = match network {
                None => Default::default(),
                Some(n) => {
                    let chosen = self.selected.as_ref().is_some_and(|s| s.ssid == n.ssid);
                    let ssid = if chosen {
                        format!(">{}", n.ssid)
                    } else {
                        n.ssid.clone()
                    };
                    let lock = if n.secured { "LOCK" } else { "OPEN" };
                    (ssid, format!("{:>3}% {lock}", n.signal))
                }
            };
            set(format!("ssid{row}"), ssid);
            set(format!("sig{row}"), signal);
        }

        // Keypad.
        let unlocked = matches!(
            self.guard,
            Guard::Pin { unlocked_until: Some(t), .. } if t > Instant::now()
        );
        let target = if unlocked {
            self.selected.as_ref().map_or("", |n| n.ssid.as_str())
        } else {
            "ADMIN PIN"
        };
        for i in 0..3 {
            set(
                format!("target{i}"),
                target.chars().skip(i * 12).take(12).collect(),
            );
        }
        let skip = self.password.len().saturating_sub(PASSWORD_VISIBLE);
        let visible: String = if self.show_password && unlocked {
            self.password.chars().skip(skip).collect()
        } else {
            "*".repeat(self.password.len() - skip)
        };
        set("pass0".into(), visible.chars().take(12).collect());
        set("pass1".into(), visible.chars().skip(12).collect());
        set("kmsg".into(), self.message.clone());
        set("count".into(), format!("{} ch", self.password.len()));
        for slot in 0..KEY_SLOTS {
            let label = match LAYERS[self.layer].chars().nth(slot) {
                Some(' ') => "SPC".to_string(),
                Some(c) => format!(" {c}"),
                None => String::new(),
            };
            set(format!("key{slot}"), label);
        }
        out
    }
}

/// Value and unit-or-reason columns for one sensor.
fn reading_text(spec: &SensorSpec, state: &State) -> (String, String) {
    let Some(latest) = state.latest.get(&spec.sensor_id) else {
        return ("---".into(), "WAITING".into());
    };
    let value = latest.value.map_or_else(|| "---".into(), format_value);
    let status = if latest.at.elapsed() >= STALE_AFTER {
        "OLD".into()
    } else {
        match latest.quality {
            Quality::Good => spec.unit.clone(),
            Quality::OutOfRange => "RANGE!".into(),
            Quality::Frozen => "STUCK!".into(),
            Quality::CommError => latest
                .fault
                .as_ref()
                .map_or("ERROR", |f| f.short)
                .to_string(),
        }
    };
    (value, status)
}

/// A duration in its largest two units, for example `2h 05m`.
fn duration_text(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else if s < 86_400 {
        format!("{}h {:02}m", s / 3600, s % 3600 / 60)
    } else {
        format!("{}d {:02}h", s / 86_400, s % 86_400 / 3600)
    }
}

fn format_value(v: f64) -> String {
    let magnitude = v.abs();
    if magnitude >= 100_000.0 {
        format!("{v:.2e}")
    } else if magnitude >= 100.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.3}")
    }
}

/// Fits a sensor ID into 12 characters while keeping it distinguishable.
fn short_name(id: &str) -> String {
    let id = id
        .replace("temp_probe_", "TEMP ")
        .replace("level_", "LVL ")
        .replace("_tank", "");
    id.chars().take(12).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{classify, Fault};

    fn sensors(n: usize) -> Vec<SensorSpec> {
        (0..n)
            .map(|i| SensorSpec {
                sensor_id: format!("s{i:02}"),
                unit: "bar".into(),
                min_valid: Some(0.0),
                max_valid: Some(10.0),
                interface: None,
                cal_scale: None,
                cal_offset: None,
                median: None,
            })
            .collect()
    }

    fn network(ssid: &str, secured: bool) -> Network {
        Network {
            ssid: ssid.into(),
            signal: 70,
            secured,
            active: false,
        }
    }

    fn unlocked_ui(n: usize) -> Ui {
        let mut ui = Ui::new(sensors(n)).with_admin_pin(Some(Secret("4711pin".into())));
        type_text(&mut ui, "4711pin");
        assert_eq!(ui.press("join"), None);
        assert_eq!(ui.message, "UNLOCKED");
        ui
    }

    fn type_text(ui: &mut Ui, text: &str) {
        for c in text.chars() {
            let layer = LAYERS.iter().position(|l| l.contains(c)).unwrap();
            while ui.layer != layer {
                ui.press("layer");
            }
            let slot = LAYERS[layer].chars().position(|k| k == c).unwrap();
            ui.press(&format!("tap{slot}"));
        }
    }

    #[test]
    fn keypad_covers_all_printable_ascii_exactly_once() {
        let mut all: Vec<char> = LAYERS.concat().chars().collect();
        all.sort_unstable();
        assert_eq!(all, (' '..='~').collect::<Vec<_>>());
        assert!(LAYERS.iter().all(|l| l.len() <= KEY_SLOTS));
    }

    #[test]
    fn shows_values_faults_and_pages_through_all_sensors() {
        let list = sensors(10);
        let mut state = State {
            clock_ok: true,
            ..State::default()
        };
        state
            .latest
            .insert("s00".into(), classify(&list[0], Ok(4.5)));
        state.latest.insert(
            "s01".into(),
            classify(&list[1], Err(Fault::new("NO REPLY", "x"))),
        );
        let mut ui = Ui::new(list);
        let screen = ui.render(&state);
        assert_eq!(screen["value0"], "4.500");
        assert_eq!(screen["state0"], "bar");
        assert_eq!(screen["state1"], "NO REPLY");
        assert_eq!(screen["state2"], "WAITING");
        assert_eq!(screen["alert"], "1/10 OK");
        ui.press("next");
        let screen = ui.render(&state);
        assert_eq!(screen["name1"], "s09");
        assert_eq!(screen["name2"], "");
        ui.press("next");
        assert_eq!(ui.render(&state)["pageno"], "1/2");
    }

    #[test]
    fn scan_pick_type_and_join() {
        let mut ui = unlocked_ui(1);
        assert_eq!(ui.press("scan"), Some(Request::Scan));
        assert_eq!(ui.press("scan"), None, "no double scan while busy");
        ui.wifi_result(Response::Scanned(Ok(vec![network("Plant WiFi", true)])));
        ui.press("pick0");
        type_text(&mut ui, "Pa5s w!");
        assert_eq!(ui.press("join"), None);
        assert_eq!(ui.message, "MIN 8 CHARS");
        type_text(&mut ui, "~");
        let state = State::default();
        assert_eq!(ui.render(&state)["pass0"], "********");
        ui.press("show");
        assert_eq!(ui.render(&state)["pass0"], "Pa5s w!~");
        assert_eq!(
            ui.press("join"),
            Some(Request::Connect {
                ssid: "Plant WiFi".into(),
                password: Some(Secret("Pa5s w!~".into()))
            })
        );
        ui.wifi_result(Response::Connected(Ok(())));
        assert!(ui.password.is_empty());
    }

    #[test]
    fn open_network_joins_without_password_and_failures_are_shown() {
        let mut ui = unlocked_ui(1);
        ui.wifi_result(Response::Scanned(Ok(vec![network("Guest", false)])));
        ui.press("pick0");
        assert_eq!(
            ui.press("join"),
            Some(Request::Connect {
                ssid: "Guest".into(),
                password: None
            })
        );
        ui.wifi_result(Response::Connected(Err("bad".into())));
        assert_eq!(ui.render(&State::default())["kmsg"], "JOIN FAILED");
    }

    #[test]
    fn wifi_needs_the_pin_and_wrong_pins_lock_out() {
        let mut ui = Ui::new(sensors(1));
        assert_eq!(ui.press("scan"), None, "no PIN configured: never");
        assert_eq!(ui.message, "WIFI LOCKED");
        type_text(&mut ui, "anything");
        assert_eq!(ui.press("join"), None);

        let mut ui = Ui::new(sensors(1)).with_admin_pin(Some(Secret("4711pin".into())));
        assert_eq!(ui.press("scan"), None);
        assert_eq!(ui.message, "ENTER PIN");
        ui.press("show");
        type_text(&mut ui, "4711pi");
        assert_eq!(
            ui.render(&State::default())["pass0"],
            "******",
            "PIN never shown"
        );
        assert_eq!(ui.render(&State::default())["target0"], "ADMIN PIN");
        ui.press("join");
        assert_eq!(ui.message, "WRONG PIN");
        for _ in 0..2 {
            type_text(&mut ui, "0000");
            ui.press("join");
        }
        assert_eq!(ui.message, "WAIT, LOCKED");
        type_text(&mut ui, "4711pin");
        ui.press("join");
        assert_eq!(
            ui.message, "WAIT, LOCKED",
            "right PIN refused during lockout"
        );
        assert_eq!(ui.press("scan"), None);
        assert!(same(b"abc", b"abc") && !same(b"abc", b"abd") && !same(b"ab", b"abc"));
    }

    #[test]
    fn status_page_shows_processing_counters_and_events() {
        let mut state = State {
            clock_ok: true,
            ..State::default()
        };
        let ui = Ui::new(sensors(3));
        let screen = ui.render(&state);
        assert_eq!(screen["cloud"], "CLOUD OFF");
        assert_eq!(screen["s_last"], "NEVER");
        assert_eq!(screen["s_sensors"], "0 OK 3 BAD");

        state.cloud_enabled = true;
        state.published = 42;
        state.unsent = 7;
        state.note("level_K2SO3_tank NO REPLY");
        let screen = ui.render(&state);
        assert_eq!(screen["s_cloud"], "DOWN");
        assert_eq!(screen["s_sent"], "42");
        assert_eq!(screen["s_queued"], "7");
        let line: String = (0..LOG_COLS)
            .map(|c| screen[&format!("log0_{c}")].clone())
            .collect();
        assert!(line.ends_with(" level_K2SO3_tank NO REPLY"), "{line}");
        assert_eq!(screen["log1_0"], "");
        assert_eq!(duration_text(Duration::from_secs(7500)), "2h 05m");
    }

    #[test]
    fn every_rendered_name_is_a_layout_field_and_vice_versa() {
        use super::super::layout::{Kind, Layout};
        let rendered = Ui::new(sensors(3)).render(&State::default());
        let layout = Layout::new();
        let fields: std::collections::HashSet<_> = layout
            .widgets
            .iter()
            .filter(|w| matches!(w.kind, Kind::Field { .. }))
            .map(|w| w.name.clone())
            .collect();
        assert_eq!(fields, rendered.keys().cloned().collect());
    }
}
