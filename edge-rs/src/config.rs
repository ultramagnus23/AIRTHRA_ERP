//! Settings from environment variables, using the same names as `.env.pi`.

use crate::hmi;
use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone)]
pub struct Mqtt {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    /// Set when TLS is on.
    pub ca_cert: Option<PathBuf>,
    /// Client certificate and key (PEM) for brokers that require mutual TLS.
    pub client_auth: Option<(PathBuf, PathBuf)>,
}

pub struct Config {
    pub plant_id: String,
    pub mock: bool,
    pub maps_dir: PathBuf,
    pub sensors_file: PathBuf,
    pub data_dir: PathBuf,
    pub retention_days: i64,
    pub poll_interval: Duration,
    pub hmi: Option<hmi::Settings>,
    /// PIN typed on the screen before Wi-Fi can be changed. None: never.
    pub hmi_admin_pin: Option<crate::wifi::Secret>,
    /// None when MQTT_HOST is unset: the screen and local log still work.
    /// Record only once the clock has a real time source (NTP sync, or a
    /// fitted RTC). On by default on hardware; CLOCK_REQUIRE_SYNC=false turns it off.
    pub require_time_sync: bool,
    /// RTC_FITTED=true when a battery-backed DS3231 is wired and its overlay enabled.
    pub rtc_fitted: bool,
    pub mqtt: Option<Mqtt>,
    /// INTERLOCKS_ARMED=true lets the interlocks switch the motor relays.
    /// Off by default: the daemon then only shows and logs what it would do.
    pub interlocks_armed: bool,
    /// Serial port of the Modbus relay module (RELAY_BUS).
    pub relay_bus: String,
}

fn var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn flag(name: &str) -> bool {
    var(name)
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn number<T: std::str::FromStr>(name: &str, default: T) -> Result<T>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    match var(name) {
        Some(v) => v
            .parse()
            .with_context(|| format!("{name}={v} is not a number")),
        None => Ok(default),
    }
}

/// A secret from `NAME`, or from the file named by `NAME_FILE` (for systemd
/// credentials or a root-only file), so it need not sit in the environment.
fn secret(name: &str) -> Result<Option<String>> {
    if let Some(path) = var(&format!("{name}_FILE")) {
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("{name}_FILE: reading {path}"))?;
        let value = text.trim_end_matches(['\r', '\n']).to_string();
        return Ok(Some(value).filter(|v| !v.is_empty()));
    }
    Ok(var(name))
}

fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

pub fn hmi_settings() -> Result<hmi::Settings> {
    let terminator = match var("HMI_TERMINATOR").as_deref() {
        None | Some("none") => Vec::new(),
        Some("lf") => b"\n".to_vec(),
        Some("crlf") => b"\r\n".to_vec(),
        Some(other) => bail!("HMI_TERMINATOR={other}: use none, lf or crlf"),
    };
    Ok(hmi::Settings {
        port: var("HMI_PORT").unwrap_or_else(|| "/dev/serial0".into()),
        baud: number("HMI_BAUD", 115_200)?,
        frame_gap: Duration::from_millis(number("HMI_FRAME_GAP_MS", 15)?),
        terminator,
    })
}

impl Config {
    pub fn load(mock_flag: bool) -> Result<Self> {
        let mode = var("HARDWARE_MODE").unwrap_or_else(|| "real".into());
        let mock = match mode.as_str() {
            "real" => mock_flag,
            "mock" => true,
            other => bail!("HARDWARE_MODE={other}: use real or mock"),
        };
        let plant_id = var("PLANT_ID").unwrap_or_else(|| "goa_pilot_01".into());
        if !plant_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            bail!("PLANT_ID may contain only letters, digits, '_' and '-'");
        }
        let mqtt = match var("MQTT_HOST") {
            None => None,
            Some(host) => {
                // TLS unless explicitly turned off.
                let tls = var("MQTT_USE_TLS").is_none() || flag("MQTT_USE_TLS");
                let username = secret("MQTT_EDGE_USERNAME")?.unwrap_or_default();
                let password = secret("MQTT_EDGE_PASSWORD")?.unwrap_or_default();
                if !tls && !is_loopback(&host) && !flag("MQTT_ALLOW_PLAINTEXT") {
                    bail!(
                        "MQTT_USE_TLS is off for remote broker {host}: the login and every \
                         reading would cross the network unencrypted. Turn TLS on, or set \
                         MQTT_ALLOW_PLAINTEXT=true for a lab broker"
                    );
                }
                let ca_cert = var("MQTT_CA_CERT_PATH").map(PathBuf::from);
                if tls && ca_cert.is_none() {
                    bail!("MQTT TLS is on but MQTT_CA_CERT_PATH is not set");
                }
                let client_auth = match (var("MQTT_CLIENT_CERT_PATH"), var("MQTT_CLIENT_KEY_PATH"))
                {
                    (Some(c), Some(k)) if tls => Some((PathBuf::from(c), PathBuf::from(k))),
                    (None, None) => None,
                    _ => bail!(
                        "set both MQTT_CLIENT_CERT_PATH and MQTT_CLIENT_KEY_PATH, with TLS on"
                    ),
                };
                let port = if tls {
                    number("MQTT_TLS_PORT", 8883)?
                } else {
                    number("MQTT_DEV_PORT", 1883)?
                };
                Some(Mqtt {
                    host,
                    port,
                    username,
                    password,
                    ca_cert: if tls { ca_cert } else { None },
                    client_auth,
                })
            }
        };
        let hmi_admin_pin = secret("HMI_ADMIN_PIN")?;
        if let Some(pin) = &hmi_admin_pin {
            if pin.chars().count() < 6 || !pin.chars().all(|c| (' '..='~').contains(&c)) {
                bail!("HMI_ADMIN_PIN must be at least 6 printable ASCII characters");
            }
        }
        Ok(Config {
            plant_id,
            mock,
            maps_dir: var("MAPS_DIR").map_or_else(|| "edge".into(), PathBuf::from),
            sensors_file: var("SENSORS_FILE")
                .map_or_else(|| "edge-rs/sensors.json".into(), PathBuf::from),
            data_dir: var("DATA_DIR").map_or_else(|| "edge-rs/data".into(), PathBuf::from),
            retention_days: number("LOCAL_RETENTION_DAYS", 7)?,
            poll_interval: Duration::from_millis(number("POLL_INTERVAL_MS", 1000)?),
            hmi: if flag("HMI_ENABLED") {
                Some(hmi_settings()?)
            } else {
                None
            },
            hmi_admin_pin: hmi_admin_pin.map(crate::wifi::Secret),
            require_time_sync: !mock
                && var("CLOCK_REQUIRE_SYNC").is_none_or(|v| {
                    !matches!(
                        v.to_ascii_lowercase().as_str(),
                        "0" | "false" | "no" | "off"
                    )
                }),
            rtc_fitted: flag("RTC_FITTED"),
            mqtt,
            interlocks_armed: !mock && flag("INTERLOCKS_ARMED"),
            relay_bus: var("RELAY_BUS").unwrap_or_else(|| "/dev/ttyUSB0".into()),
        })
    }
}
