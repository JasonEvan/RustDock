use serde::{Deserialize, Serialize};
use std::{collections::{BTreeMap, BTreeSet}, error::Error, fmt, fs, path::Path};

#[derive(Debug)]
struct ConfigError(String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl Error for ConfigError {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    version: u64,
    app: App,
    resources: Option<Resources>,
    deploy: Option<Deploy>,
    #[serde(default, deserialize_with = "deserialize_route")]
    route: Option<Route>,
    watch: Option<Watch>,
    vault: Option<Vault>,
    stress: Option<Stress>,
    logs: Option<Logs>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct App {
    name: String,
    image: String,
    port: u16,
    #[serde(default, deserialize_with = "deserialize_environment")]
    environment: BTreeMap<String, EnvironmentValue>,
    #[serde(default)]
    volumes: Vec<VolumeSpec>,
    #[serde(default, deserialize_with = "deserialize_healthcheck")]
    healthcheck: Option<HealthCheckConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HealthCheckConfig {
    #[serde(default = "default_health_path", deserialize_with = "deserialize_string")]
    path: String,
    #[serde(default = "default_health_interval", deserialize_with = "deserialize_string")]
    interval: String,
    #[serde(default = "default_health_timeout", deserialize_with = "deserialize_string")]
    timeout: String,
    #[serde(default = "default_health_retries")]
    retries: u32,
}

fn default_health_path() -> String { "/health".into() }
fn default_health_interval() -> String { "2s".into() }
fn default_health_timeout() -> String { "1s".into() }
fn default_health_retries() -> u32 { 15 }

fn deserialize_healthcheck<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<HealthCheckConfig>, D::Error> {
    let value = serde_yaml::Value::deserialize(deserializer)?;
    if !value.is_mapping() {
        return Err(serde::de::Error::custom("healthcheck must be a mapping"));
    }
    serde_yaml::from_value(value).map(Some).map_err(serde::de::Error::custom)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Resources { memory: Option<String>, cpu: Option<f64> }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Deploy {
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    strategy: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    rollback: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Route { domain: Option<String>, tls: Option<String> }
fn deserialize_route<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Route>, D::Error> {
    Route::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Watch { interval: Option<String>, alerts: Option<Alerts> }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Alerts { cpu: Option<String>, memory: Option<String> }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Vault { schedule: Option<String>, retention: Option<u64> }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stress { max_latency: Option<String>, max_error_rate: Option<String> }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Logs { retention: Option<String> }

// Docker env files preserve spaces and empty values, but cannot represent NUL
// or line breaks. Keys and host references use portable environment names.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum EnvironmentValue {
    Literal(#[serde(deserialize_with = "deserialize_string")] String),
    FromEnv { #[serde(deserialize_with = "deserialize_string")] from_env: String },
}

impl fmt::Debug for EnvironmentValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Literal(_) => f.write_str("Literal([REDACTED])"),
            Self::FromEnv { from_env } => f.debug_struct("FromEnv").field("from_env", from_env).finish(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeSpec {
    pub name: String,
    pub mount: String,
}

fn deserialize_string<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    struct StringVisitor;
    impl<'de> serde::de::Visitor<'de> for StringVisitor {
        type Value = String;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("a string") }
        fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<String, E> { Ok(value.to_owned()) }
        fn visit_string<E: serde::de::Error>(self, value: String) -> Result<String, E> { Ok(value) }
    }
    deserializer.deserialize_any(StringVisitor)
}

fn deserialize_optional_string<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    deserialize_string(deserializer).map(Some)
}

fn deserialize_environment<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<BTreeMap<String, EnvironmentValue>, D::Error> {
    struct EnvironmentVisitor;
    impl<'de> serde::de::Visitor<'de> for EnvironmentVisitor {
        type Value = BTreeMap<String, EnvironmentValue>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("an environment mapping") }
        fn visit_map<M: serde::de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut values = BTreeMap::new();
            while let Some((key, value)) = map.next_entry::<String, EnvironmentValue>()? {
                if values.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate environment key"));
                }
            }
            Ok(values)
        }
    }
    deserializer.deserialize_map(EnvironmentVisitor)
}

fn environment_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn env_file_value(value: &str) -> bool {
    !value.bytes().any(|b| matches!(b, 0 | b'\r' | b'\n'))
}

/// Parse dotenv assignments as data, without interpolation or escape processing.
pub fn parse_dotenv(text: &str) -> Result<BTreeMap<String, String>, Box<dyn Error>> {
    let mut values = BTreeMap::new();
    for (index, line) in text.split_inclusive('\n').enumerate() {
        let line = if let Some(line) = line.strip_suffix('\n') {
            line.strip_suffix('\r').unwrap_or(line)
        } else {
            line
        };
        let error = || ConfigError(format!("invalid dotenv at line {}", index + 1));
        if line.contains(['\0', '\r']) { return Err(Box::new(error())); }
        if line.trim().is_empty() || line.trim_start().starts_with('#') { continue; }
        let (name, value) = line.split_once('=').ok_or_else(error)?;
        if !environment_name(name) { return Err(Box::new(error())); }
        let value = if value.starts_with(['\'', '"']) {
            let quote = value.as_bytes()[0];
            if value.len() < 2 || value.as_bytes().last() != Some(&quote)
                || value.as_bytes()[1..value.len() - 1].contains(&quote) {
                return Err(Box::new(error()));
            }
            &value[1..value.len() - 1]
        } else {
            value
        };
        if values.insert(name.to_owned(), value.to_owned()).is_some() {
            return Err(Box::new(error()));
        }
    }
    Ok(values)
}

/// Resolve references from the supplied dotenv values, then the host environment.
pub fn resolve_environment(spec: &Deployment, dotenv: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>, Box<dyn Error>> {
    resolve_environment_with(spec, dotenv, |name| std::env::var(name).ok())
}

fn resolve_environment_with(spec: &Deployment, dotenv: &BTreeMap<String, String>, get: impl Fn(&str) -> Option<String>) -> Result<BTreeMap<String, String>, Box<dyn Error>> {
    let references: BTreeSet<&str> = spec.environment.values().filter_map(|value| match value {
        EnvironmentValue::FromEnv { from_env } => Some(from_env.as_str()),
        EnvironmentValue::Literal(_) => None,
    }).collect();
    for (name, value) in dotenv {
        if !references.contains(name.as_str()) {
            return Err(Box::new(ConfigError("dotenv contains an unreferenced variable".into())));
        }
        if !environment_name(name) || !env_file_value(value) {
            return Err(Box::new(ConfigError("dotenv contains an invalid variable or value".into())));
        }
    }
    let mut resolved = BTreeMap::new();
    for (name, value) in &spec.environment {
        let value = match value {
            EnvironmentValue::Literal(value) => value.clone(),
            EnvironmentValue::FromEnv { from_env } => dotenv.get(from_env).cloned().or_else(|| get(from_env))
                .ok_or_else(|| invalid(&format!("environment variable {from_env}"), "is not set or is not valid Unicode"))?,
        };
        if !env_file_value(&value) {
            return Err(Box::new(invalid(&format!("environment variable {name}"), "contains a character unsupported by Docker env files")));
        }
        resolved.insert(name.clone(), value);
    }
    Ok(resolved)
}

/// HTTP health-check settings, with durations expressed in milliseconds.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthCheck {
    pub path: String,
    pub interval_ms: u64,
    pub timeout_ms: u64,
    pub retries: u32,
}

/// The supported deployment settings, with memory expressed as decimal bytes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Deployment {
    pub name: String,
    pub image: String,
    pub port: u16,
    pub memory: Option<String>,
    pub cpu: Option<f64>,
    pub route: Option<String>,
    #[serde(default)]
    pub environment: BTreeMap<String, EnvironmentValue>,
    #[serde(default)]
    pub volumes: Vec<VolumeSpec>,
    #[serde(default)]
    pub healthcheck: Option<HealthCheck>,
    #[serde(default)]
    pub watch_interval_ms: Option<u64>,
    #[serde(default)]
    pub automatic_rollback: bool,
    #[serde(default)]
    pub blue_green: bool,
}

// Convert a decimal quantity exactly, rejecting fractional bytes and overflow.
fn memory_bytes(value: &str) -> Result<String, ConfigError> {
    let error = || invalid("resources.memory", "must be a positive whole number of bytes within Docker's signed 64-bit limit");
    let split = value.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(value.len());
    let (number, unit) = value.split_at(split);
    let multiplier: u64 = match unit {
        "b" => 1, "kb" => 1_000, "mb" => 1_000_000, "gb" => 1_000_000_000, "tb" => 1_000_000_000_000,
        "kib" => 1 << 10, "mib" => 1 << 20, "gib" => 1 << 30, "tib" => 1 << 40,
        _ => return Err(error()),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if (whole.is_empty() && fraction.is_empty()) || !whole.bytes().all(|b| b.is_ascii_digit()) || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(error());
    }
    let mut bytes = 0u64;
    for digit in whole.bytes() {
        bytes = bytes.checked_mul(10).and_then(|n| n.checked_add(u64::from(digit - b'0'))).ok_or_else(error)?;
    }
    bytes = bytes.checked_mul(multiplier).ok_or_else(error)?;
    // Long multiplication of the fractional digits. The carry is the whole-byte
    // contribution; any nonzero output digit represents a fractional byte.
    let mut carry = 0u64;
    for digit in fraction.bytes().rev() {
        let product = u64::from(digit - b'0') * multiplier + carry;
        if product % 10 != 0 { return Err(error()); }
        carry = product / 10;
    }
    bytes = bytes.checked_add(carry).ok_or_else(error)?;
    if bytes == 0 || bytes > i64::MAX as u64 { return Err(error()); }
    Ok(bytes.to_string())
}

/// Validate an application name using Docker's container-name syntax.
pub fn validate_app_name(name: &str) -> Result<(), Box<dyn Error>> {
    if !name.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')) {
        return Err(Box::new(invalid("app.name", "must match Docker's [a-zA-Z0-9][a-zA-Z0-9_.-]* name format")));
    }
    Ok(())
}

/// Parse and validate a configuration for the currently supported deployment.
pub fn deployment_from_str(text: &str) -> Result<Deployment, Box<dyn Error>> {
    let value: serde_yaml::Value = serde_yaml::from_str(text).map_err(|_| invalid("configuration", "invalid YAML or duplicate key"))?;
    if let Some(root) = value.as_mapping() {
        for section in ["vault", "stress", "logs"] {
            if root.contains_key(&serde_yaml::Value::String(section.into())) {
                return Err(Box::new(invalid(section, "is not supported for deployment")));
            }
        }
    }
    let config: Config = serde_yaml::from_value(value).map_err(|_| invalid("configuration", "invalid fields or values"))?;
    config.validate()?;
    validate_app_name(&config.app.name)?;
    if config.app.image.trim() != config.app.image || config.app.image.starts_with('-') {
        return Err(Box::new(invalid("app.image", "must not have surrounding whitespace or start with '-'")));
    }
    let (memory, cpu) = match config.resources {
        Some(resources) => (resources.memory.as_deref().map(memory_bytes).transpose()?, resources.cpu),
        None => (None, None),
    };
    if let Some(cpu) = cpu {
        let nano_cpus = cpu * 1_000_000_000.0;
        if nano_cpus < 1.0 || nano_cpus >= 9_223_372_036_854_775_808.0 {
            return Err(Box::new(invalid("resources.cpu", "must be representable as a positive signed 64-bit number of nano CPUs")));
        }
    }
    let healthcheck = config.app.healthcheck.as_ref().map(HealthCheckConfig::validated).transpose()?;
    let watch_interval_ms = config.watch.as_ref().and_then(|w| w.interval.as_deref())
        .map(|value| health_duration(value, "watch.interval", u64::MAX)).transpose()?;
    let blue_green = config.deploy.as_ref().and_then(|d| d.strategy.as_deref()) == Some("blue-green");
    Ok(Deployment { name: config.app.name, image: config.app.image, port: config.app.port, memory, cpu, route: config.route.and_then(|r| r.domain).map(|domain| domain.to_ascii_lowercase()), environment: config.app.environment, volumes: config.app.volumes, healthcheck, watch_interval_ms, automatic_rollback: config.deploy.and_then(|d| d.rollback).is_some(), blue_green })
}

fn invalid(field: &str, expected: &str) -> ConfigError {
    ConfigError(format!("{field}: {expected}"))
}

fn nonempty(value: &str, field: &str) -> Result<(), ConfigError> {
    if value.trim().is_empty() { Err(invalid(field, "must not be empty")) } else { Ok(()) }
}

fn validate_domain(domain: &str) -> Result<(), ConfigError> {
    let valid = domain.len() <= 253
        && domain.is_ascii()
        && domain.parse::<std::net::IpAddr>().is_err()
        && domain.split('.').count() >= 2
        && domain.split('.').all(|label| {
            !label.is_empty() && label.len() <= 63
                && label.as_bytes()[0].is_ascii_alphanumeric()
                && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                && label.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        });
    if valid { Ok(()) } else { Err(invalid("route.domain", "must be an ASCII fully qualified domain name, not an IP address")) }
}

// Convert decimal durations exactly to whole milliseconds without floating-point rounding.
fn health_duration(value: &str, field: &str, max: u64) -> Result<u64, ConfigError> {
    let error = || invalid(field, "must be a positive whole number of milliseconds within the allowed limit");
    let split = value.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(value.len());
    let (number, unit) = value.split_at(split);
    let multiplier = match unit {
        "ms" => 1u64, "s" => 1_000, "m" => 60_000,
        "h" if field == "watch.interval" => 3_600_000,
        "d" if field == "watch.interval" => 86_400_000,
        _ => return Err(error()),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if (whole.is_empty() && fraction.is_empty())
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(error());
    }
    let mut millis = 0u64;
    for digit in whole.bytes() {
        millis = millis.checked_mul(10).and_then(|n| n.checked_add(u64::from(digit - b'0'))).ok_or_else(error)?;
    }
    millis = millis.checked_mul(multiplier).ok_or_else(error)?;
    let mut carry = 0u64;
    for digit in fraction.bytes().rev() {
        let product = u64::from(digit - b'0') * multiplier + carry;
        if product % 10 != 0 { return Err(error()); }
        carry = product / 10;
    }
    millis = millis.checked_add(carry).ok_or_else(error)?;
    if millis == 0 || millis > max { return Err(error()); }
    Ok(millis)
}

impl HealthCheckConfig {
    fn validated(&self) -> Result<HealthCheck, ConfigError> {
        if !self.path.starts_with('/') || !self.path.bytes().all(|b| b.is_ascii() && !b.is_ascii_control() && !b.is_ascii_whitespace() && b != b'#') {
            return Err(invalid("app.healthcheck.path", "must start with / and contain only ASCII characters without whitespace, controls, or #"));
        }
        let interval_ms = health_duration(&self.interval, "app.healthcheck.interval", 60_000)?;
        let timeout_ms = health_duration(&self.timeout, "app.healthcheck.timeout", 5_000)?;
        if !(1..=60).contains(&self.retries) {
            return Err(invalid("app.healthcheck.retries", "must be between 1 and 60"));
        }
        let retries = u64::from(self.retries);
        if retries * timeout_ms + (retries - 1) * interval_ms > 300_000 {
            return Err(invalid("app.healthcheck", "maximum check time must not exceed 300 seconds"));
        }
        Ok(HealthCheck { path: self.path.clone(), interval_ms, timeout_ms, retries: self.retries })
    }
}

// Quantity syntax is a positive decimal number immediately followed by a unit.
fn quantity(value: &str, field: &str, units: &[&str], description: &str) -> Result<(), ConfigError> {
    let split = value.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(value.len());
    let (number, unit) = value.split_at(split);
    let valid_number = !number.is_empty()
        && number.chars().any(|c| c.is_ascii_digit())
        && number.chars().filter(|&c| c == '.').count() <= 1
        && number.parse::<f64>().is_ok_and(|n| n.is_finite() && n > 0.0);
    if valid_number && units.contains(&unit) { Ok(()) } else { Err(invalid(field, description)) }
}

fn duration(value: &str, field: &str) -> Result<(), ConfigError> {
    quantity(value, field, &["ms", "s", "m", "h", "d"], "must be a positive duration with unit ms, s, m, h, or d (e.g. 5s)")
}

fn percent(value: &str, field: &str) -> Result<(), ConfigError> {
    let number = value.strip_suffix('%').unwrap_or("");
    let valid = !number.is_empty()
        && number.chars().any(|c| c.is_ascii_digit())
        && number.chars().all(|c| c.is_ascii_digit() || c == '.')
        && number.chars().filter(|&c| c == '.').count() <= 1
        && number.parse::<f64>().is_ok_and(|n| n.is_finite() && (0.0..=100.0).contains(&n));
    if valid { Ok(()) } else { Err(invalid(field, "must be a percentage from 0% to 100% (e.g. 90%)")) }
}

// Standard numeric five-field cron: wildcards, lists, ranges, and steps.
fn cron(value: &str) -> bool {
    let fields: Vec<_> = value.split_whitespace().collect();
    if fields.len() != 5 { return false; }
    fields.iter().zip([(0, 59), (0, 23), (1, 31), (1, 12), (0, 7)]).all(|(field, (min, max))| {
        field.split(',').all(|part| {
            let mut step_parts = part.split('/');
            let base = step_parts.next().unwrap_or("");
            let step = step_parts.next();
            if step_parts.next().is_some() || step.is_some_and(|s| !s.chars().all(|c| c.is_ascii_digit()) || s.parse::<u64>().map_or(true, |n| n == 0)) { return false; }
            let number = |s: &str| -> Option<u32> {
                if s.is_empty() || !s.chars().all(|c| c.is_ascii_digit()) { return None; }
                s.parse::<u32>().ok().filter(|n| (min..=max).contains(n))
            };
            if base == "*" { return true; }
            if let Some((start, end)) = base.split_once('-') {
                return number(start).zip(number(end)).is_some_and(|(a, b)| a <= b);
            }
            // Steps on a single number have ambiguous/non-portable meanings.
            step.is_none() && number(base).is_some()
        })
    })
}

impl Config {
    fn validate(&self) -> Result<(), ConfigError> {
        if self.version != 1 { return Err(invalid("version", "unsupported version; only version 1 is supported")); }
        nonempty(&self.app.name, "app.name")?;
        nonempty(&self.app.image, "app.image")?;
        if self.app.port == 0 { return Err(invalid("app.port", "must be between 1 and 65535")); }
        if let Some(healthcheck) = &self.app.healthcheck { healthcheck.validated()?; }
        for (name, value) in &self.app.environment {
            if !environment_name(name) { return Err(invalid("app.environment", "keys must match [A-Za-z_][A-Za-z0-9_]*")); }
            match value {
                EnvironmentValue::Literal(value) if !env_file_value(value) => return Err(invalid(&format!("app.environment.{name}"), "contains a character unsupported by Docker env files")),
                EnvironmentValue::FromEnv { from_env } if !environment_name(from_env) => return Err(invalid(&format!("app.environment.{name}.from_env"), "must match [A-Za-z_][A-Za-z0-9_]*")),
                _ => {}
            }
        }
        let mut names = BTreeSet::new();
        let mut mounts = BTreeSet::new();
        for volume in &self.app.volumes {
            if !volume.name.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
                || !volume.name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
                || "rustdock-".len() + self.app.name.len() + 1 + volume.name.len() > 255 {
                return Err(invalid("app.volumes.name", "must be a Docker-safe name whose namespaced length is at most 255 bytes"));
            }
            if !names.insert(&volume.name) { return Err(invalid("app.volumes.name", "must be unique")); }
            let mount = &volume.mount;
            if !mount.starts_with('/') || mount == "/" || mount.contains([',', '=', '\0', '\r', '\n'])
                || mount[1..].split('/').any(|part| part.is_empty() || part == "." || part == "..") {
                return Err(invalid("app.volumes.mount", "must be an absolute, normalized non-root path without Docker mount delimiters"));
            }
            if !mounts.insert(mount) { return Err(invalid("app.volumes.mount", "must be unique")); }
        }
        if let Some(r) = &self.resources {
            if let Some(v) = &r.memory { quantity(v, "resources.memory", &["b", "kb", "mb", "gb", "tb", "kib", "mib", "gib", "tib"], "must be a positive size with lowercase unit b, kb, mb, gb, tb, kib, mib, gib, or tib (e.g. 512mb)")?; }
            if let Some(v) = r.cpu { if !v.is_finite() || v <= 0.0 { return Err(invalid("resources.cpu", "must be a positive number")); } }
        }
        if let Some(d) = &self.deploy {
            if d.strategy.as_deref().is_some_and(|v| !matches!(v, "replace" | "blue-green")) { return Err(invalid("deploy.strategy", "must be replace or blue-green")); }
            if d.strategy.as_deref() == Some("blue-green") {
                if self.app.healthcheck.is_none() { return Err(invalid("app.healthcheck", "is required for blue-green deployments")); }
                if self.route.is_none() { return Err(invalid("route", "is required for blue-green deployments")); }
                if !self.app.volumes.is_empty() { return Err(invalid("app.volumes", "are not supported for blue-green deployments")); }
            }
            if d.rollback.as_deref().is_some_and(|v| v != "automatic") { return Err(invalid("deploy.rollback", "must be automatic")); }
        }
        if let Some(r) = &self.route {
            let domain = r.domain.as_deref().ok_or_else(|| invalid("route.domain", "is required"))?;
            validate_domain(domain)?;
            if r.tls.as_deref() != Some("automatic") { return Err(invalid("route.tls", "must be automatic")); }
        }
        if let Some(w) = &self.watch {
            if let Some(v) = &w.interval {
                if health_duration(v, "watch.interval", u64::MAX)? < 1_000 {
                    return Err(invalid("watch.interval", "must be at least 1 second"));
                }
                if self.app.healthcheck.is_none() {
                    return Err(invalid("app.healthcheck", "is required when watch.interval is set"));
                }
            }
            if let Some(a) = &w.alerts {
                if let Some(v) = &a.cpu { percent(v, "watch.alerts.cpu")?; }
                if let Some(v) = &a.memory { percent(v, "watch.alerts.memory")?; }
            }
        }
        if let Some(v) = &self.vault {
            if let Some(s) = &v.schedule { if !cron(s) { return Err(invalid("vault.schedule", "must be a valid numeric five-field cron expression (e.g. 0 2 * * *)")); } }
            if v.retention == Some(0) { return Err(invalid("vault.retention", "must be a positive integer")); }
        }
        if let Some(s) = &self.stress {
            if let Some(v) = &s.max_latency { duration(v, "stress.max_latency")?; }
            if let Some(v) = &s.max_error_rate { percent(v, "stress.max_error_rate")?; }
        }
        if let Some(l) = &self.logs { if let Some(v) = &l.retention { duration(v, "logs.retention")?; } }
        Ok(())
    }
}

/// Read and validate a version 1 RustDock YAML configuration file.
pub fn validate_file(path: &Path) -> Result<(), Box<dyn Error>> {
    let text = fs::read_to_string(path).map_err(|e| ConfigError(format!("cannot read {}: {e}", path.display())))?;
    let value: serde_yaml::Value = serde_yaml::from_str(&text).map_err(|_| ConfigError(format!("invalid configuration in {}: invalid YAML or duplicate key", path.display())))?;
    let config: Config = serde_yaml::from_value(value).map_err(|_| ConfigError(format!("invalid configuration in {}: invalid fields or values", path.display())))?;
    config.validate().map_err(|e| Box::new(ConfigError(format!("invalid configuration in {}: {e}", path.display()))) as Box<dyn Error>)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn healthcheck_defaults_and_exact_durations() {
        let config = |value: &str| format!("version: 1\napp: {{name: app, image: image, port: 1, healthcheck: {value}}}\n");
        assert!(deployment_from_str(MINIMAL).unwrap().healthcheck.is_none());
        let health = deployment_from_str(&config("{}")).unwrap().healthcheck.unwrap();
        assert_eq!((health.path.as_str(), health.interval_ms, health.timeout_ms, health.retries), ("/health", 2000, 1000, 15));
        let health = deployment_from_str(&config("{path: '/ready?x=1', interval: 0.001s, timeout: .05m, retries: 1}")).unwrap().healthcheck.unwrap();
        assert_eq!((health.path.as_str(), health.interval_ms, health.timeout_ms, health.retries), ("/ready?x=1", 1, 3000, 1));
        assert!(deployment_from_str(&config("{interval: 60s, timeout: 5s, retries: 1}")).is_ok());
        assert!(deployment_from_str(&config("{interval: 1ms, timeout: 5000ms, retries: 60}")).is_err());
        assert!(deployment_from_str(&config("{interval: 1ms, timeout: 4999ms, retries: 60}")).is_ok());
        assert!(deployment_from_str(&config("{interval: 60ms, timeout: 4941ms, retries: 60}")).is_ok());
        assert!(deployment_from_str(&config("{interval: 61ms, timeout: 4941ms, retries: 60}")).is_err());
    }

    #[test]
    fn healthcheck_rejects_invalid_values_in_both_entry_points() {
        let config = |value: &str| format!("version: 1\napp: {{name: app, image: image, port: 1, healthcheck: {value}}}\n");
        let path = std::env::temp_dir().join(format!("rustdock-health-config-{}-{:?}.yaml", std::process::id(), std::thread::current().id()));
        for value in [
            "null", "{path: null}", "{interval: null}", "{timeout: null}", "{retries: null}", "{extra: x}",
            "{path: ''}", "{path: relative}", "{path: '/a b'}", "{path: '/a#b'}", "{path: '/é'}",
            "{path: \"/a\\nb\"}", "{path: \"/a\\tb\"}", "{interval: 0ms}", "{interval: 60001ms}",
            "{interval: 0.1ms}", "{interval: 1h}", "{interval: 999999999999999999999m}",
            "{timeout: 5001ms}", "{timeout: 0.0001s}", "{retries: 0}", "{retries: 61}",
            "{interval: 60s, timeout: 5s, retries: 6}",
        ] {
            let text = config(value);
            assert!(deployment_from_str(&text).is_err(), "{value}");
            fs::write(&path, &text).unwrap();
            assert!(validate_file(&path).is_err(), "{value}");
        }
        fs::write(&path, config("{interval: 1ms, timeout: 4999ms, retries: 60}")).unwrap();
        assert!(validate_file(&path).is_ok());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn environment_resolves_without_leaking_values() {
        let text = "version: 1\napp:\n  name: app\n  image: image\n  port: 1\n  environment:\n    EMPTY: ''\n    TEXT: '  secret = value  '\n    REF: {from_env: HOST_REF}\n";
        let spec = deployment_from_str(text).unwrap();
        assert!(!format!("{spec:?}").contains("secret"));
        let dotenv = BTreeMap::new();
        let values = resolve_environment_with(&spec, &dotenv, |name| (name == "HOST_REF").then(|| " host value ".into())).unwrap();
        assert_eq!(values["EMPTY"], "");
        assert_eq!(values["TEXT"], "  secret = value  ");
        assert_eq!(values["REF"], " host value ");
        let error = resolve_environment_with(&spec, &dotenv, |_| None).unwrap_err().to_string();
        assert!(error.contains("HOST_REF"));
        let error = resolve_environment_with(&spec, &dotenv, |_| Some("secret\nvalue".into())).unwrap_err().to_string();
        assert!(!error.contains("secret"));
    }

    #[test]
    fn dotenv_parses_data_without_expansion() {
        let values = parse_dotenv(" # comment\r\n\r\nEMPTY=\r\nSPACE=  a = b # c  \r\nSINGLE='a=$HOME # b'\nDOUBLE=\"a\\nb=${HOME}\"\nUNICODE=é\n").unwrap();
        assert_eq!(values["EMPTY"], "");
        assert_eq!(values["SPACE"], "  a = b # c  ");
        assert_eq!(values["SINGLE"], "a=$HOME # b");
        assert_eq!(values["DOUBLE"], "a\\nb=${HOME}");
        assert_eq!(values["UNICODE"], "é");
    }

    #[test]
    fn dotenv_rejects_malformed_lines_without_leaking_values() {
        for bad in ["MISSING", "1BAD=secret", "BAD-NAME=secret", " BAD=secret", "BAD='secret", "BAD=\"secret'", "BAD='secret'junk", "BAD='sec'ret'", "BAD=secret\0x", "BAD=secret\rmore", "A=secret\nA=other"] {
            let error = parse_dotenv(&format!("# comment\n{bad}")).unwrap_err().to_string();
            assert!(error.contains("line 2") || error.contains("line 3"));
            assert!(!error.contains("secret"));
            assert!(!error.contains("other"));
        }
    }

    #[test]
    fn dotenv_resolution_checks_untrusted_values_and_priorities() {
        let spec = deployment_from_str("version: 1\napp:\n  name: app\n  image: image\n  port: 1\n  environment:\n    FIRST: {from_env: HOST_REF}\n    SECOND: {from_env: HOST_REF}\n    OTHER: {from_env: OTHER_REF}\n").unwrap();
        let mut dotenv = BTreeMap::from([("HOST_REF".to_owned(), String::new())]);
        let values = resolve_environment_with(&spec, &dotenv, |name| (name == "OTHER_REF").then(|| "host".into())).unwrap();
        assert_eq!(values["FIRST"], "");
        assert_eq!(values["SECOND"], "");
        assert_eq!(values["OTHER"], "host");
        assert!(resolve_environment_with(&spec, &dotenv, |_| None).is_err());
        dotenv.insert("HOST_REF".into(), "secret\nvalue".into());
        let error = resolve_environment_with(&spec, &dotenv, |_| None).unwrap_err().to_string();
        assert!(!error.contains("secret"));
        dotenv.clear();
        dotenv.insert("UNREFERENCED".into(), "secret".into());
        let error = resolve_environment_with(&spec, &dotenv, |_| None).unwrap_err().to_string();
        assert!(!error.contains("secret"));
    }

    #[test]
    fn environment_rejects_invalid_yaml_and_values() {
        for environment in [
            "{A: true}", "{A: 123}", "{A: null}", "{A: {from_env: 123}}",
            "{A: {from_env: OK, extra: x}}", "{A: x, A: y}", "{'1BAD': x}",
            "{A: {from_env: BAD-NAME}}", "{A: \"secret\\nvalue\"}",
            "{A: \"secret\\rvalue\"}", "{A: \"secret\\0value\"}",
        ] {
            let text = format!("version: 1\napp: {{name: app, image: image, port: 1, environment: {environment}}}\n");
            let error = deployment_from_str(&text).unwrap_err().to_string();
            assert!(!error.contains("secret"));
        }
    }

    #[test]
    fn volumes_require_safe_unique_names_and_mounts() {
        let config = |volumes: &str| format!("version: 1\napp: {{name: app, image: image, port: 1, volumes: {volumes}}}\n");
        assert!(deployment_from_str(&config("[{name: data, mount: /var/data}]")).is_ok());
        for volumes in [
            "[{name: data, mount: /}]", "[{name: data, mount: relative}]",
            "[{name: data, mount: /a//b}]", "[{name: data, mount: /a/../b}]",
            "[{name: data, mount: /a/./b}]", "[{name: data, mount: /a/}]",
            "[{name: data, mount: '/a,b'}]", "[{name: data, mount: '/a=b'}]",
            "[{name: '-bad', mount: /a}]", "[{name: 'bad/name', mount: /a}]",
            "[{name: a, mount: /a}, {name: a, mount: /b}]",
            "[{name: a, mount: /a}, {name: b, mount: /a}]",
        ] {
            assert!(deployment_from_str(&config(volumes)).is_err(), "{volumes}");
        }
        assert!(deployment_from_str(&config(&format!("[{{name: {}, mount: /a}}]", "a".repeat(243)))).is_err());
    }
    const MINIMAL: &str = "version: 1\napp:\n  name: app\n  image: example/app:latest\n  port: 3000\n";
    #[test]
    fn watch_requires_healthcheck_and_converts_exact_durations() {
        let app = "version: 1\napp: {name: app, image: image, port: 1, healthcheck: {}}\n";
        assert_eq!(deployment_from_str(MINIMAL).unwrap().watch_interval_ms, None);
        assert_eq!(deployment_from_str(&format!("{MINIMAL}watch: {{alerts: {{cpu: 90%}}}}\n")).unwrap().watch_interval_ms, None);
        for (interval, expected) in [("1s", 1000), ("1000ms", 1000), (".5m", 30000), ("1h", 3600000), ("1d", 86400000)] {
            let text = format!("{app}watch: {{interval: {interval}}}\n");
            assert_eq!(deployment_from_str(&text).unwrap().watch_interval_ms, Some(expected));
            assert!(validate(&text).is_ok());
        }
        for interval in ["999ms", "0s", "1.0001s", "18446744073709551616ms", "1x"] {
            let text = format!("{app}watch: {{interval: {interval}}}\n");
            assert!(deployment_from_str(&text).is_err(), "{interval}");
            assert!(validate(&text).is_err(), "{interval}");
        }
        let missing = format!("{MINIMAL}watch: {{interval: 1s}}\n");
        assert!(deployment_from_str(&missing).is_err());
        assert!(validate(&missing).is_err());
        let mut old = serde_yaml::to_value(deployment_from_str(MINIMAL).unwrap()).unwrap();
        old.as_mapping_mut().unwrap().remove(&serde_yaml::Value::String("watch_interval_ms".into()));
        assert_eq!(serde_yaml::from_value::<Deployment>(old).unwrap().watch_interval_ms, None);
    }

    #[test]
    fn deployment_rejects_unsupported_sections_even_when_empty_or_null() {
        for section in ["vault", "stress", "logs"] {
            for value in ["{}", "null"] {
                assert!(deployment_from_str(&format!("{MINIMAL}{section}: {value}\n")).is_err(), "{section}: {value}");
            }
        }
        for value in ["null", "automatic", "rolling", "true", "123", "{}", "[]"] {
            let text = format!("{MINIMAL}deploy: {{strategy: {value}}}\n");
            assert!(deployment_from_str(&text).is_err(), "strategy: {value}");
            assert!(validate(&text).is_err(), "strategy: {value}");
        }
        assert!(!deployment_from_str(MINIMAL).unwrap().automatic_rollback);
        assert!(!deployment_from_str(&format!("{MINIMAL}deploy: {{}}\n")).unwrap().automatic_rollback);
        assert!(deployment_from_str(&format!("{MINIMAL}deploy: {{rollback: automatic}}\n")).unwrap().automatic_rollback);
        for value in ["null", "manual", "true", "123", "{}", "[]"] {
            let text = format!("{MINIMAL}deploy: {{rollback: {value}}}\n");
            assert!(deployment_from_str(&text).is_err(), "rollback: {value}");
            assert!(validate(&text).is_err(), "rollback: {value}");
        }
    }

    #[test]
    fn blue_green_requires_healthcheck_and_route_without_volumes() {
        let app = "version: 1\napp: {name: app, image: image, port: 3000, healthcheck: {}}\n";
        let route = "route: {domain: api.example.com, tls: automatic}\n";
        let strategy = "deploy: {strategy: blue-green, rollback: automatic}\n";
        assert!(!deployment_from_str(MINIMAL).unwrap().blue_green);
        assert!(!deployment_from_str(&format!("{MINIMAL}deploy: {{strategy: replace}}\n")).unwrap().blue_green);
        let spec = deployment_from_str(&format!("{app}{route}{strategy}")).unwrap();
        assert!(spec.blue_green && spec.automatic_rollback);
        for text in [
            format!("{app}{strategy}"),
            format!("{MINIMAL}{route}{strategy}"),
            format!("version: 1\napp: {{name: app, image: image, port: 3000, healthcheck: {{}}, volumes: [{{name: data, mount: /data}}]}}\n{route}{strategy}"),
        ] {
            assert!(deployment_from_str(&text).is_err());
            assert!(validate(&text).is_err());
        }
        assert!(deployment_from_str(&format!("{app}{route}deploy: {{strategy: blue-green, rollback: manual}}\n")).is_err());
    }

    #[test]
    fn deployment_validates_and_normalizes_routes() {
        let route = |domain: &str| format!("{MINIMAL}route:\n  domain: '{domain}'\n  tls: automatic\n");
        assert_eq!(deployment_from_str(&route("API.Example.COM")).unwrap().route.as_deref(), Some("api.example.com"));
        assert!(deployment_from_str(MINIMAL).unwrap().route.is_none());
        for domain in ["", "localhost", "127.0.0.1", "::1", "*.example.com", "https://example.com", "example.com:443", "example.com/path", "é.example.com", ".example.com", "example.com.", "a..com", "-a.example", "a-.example", "a b.example"] {
            assert!(deployment_from_str(&route(domain)).is_err(), "{domain}");
        }
        let label63 = "a".repeat(63);
        let label64 = "a".repeat(64);
        let max_domain = format!("{label63}.{label63}.{label63}.{}", "a".repeat(61));
        assert_eq!(max_domain.len(), 253);
        assert!(deployment_from_str(&route(&max_domain)).is_ok());
        assert!(deployment_from_str(&route(&format!("{max_domain}a"))).is_err());
        assert!(deployment_from_str(&route(&format!("{label64}.example"))).is_err());
        for section in ["null", "{}", "{domain: null, tls: automatic}", "{domain: example.com}", "{domain: example.com, tls: null}", "{domain: example.com, tls: ''}", "{domain: example.com, tls: manual}", "{tls: automatic}", "{domain: example.com, tls: automatic, extra: x}"] {
            assert!(deployment_from_str(&format!("{MINIMAL}route: {section}\n")).is_err(), "{section}");
        }
    }

    #[test]
    fn deployment_validates_docker_names_and_images() {
        for name in ["-name", "_name", ".name", "bad/name", "bad name", "é"] {
            assert!(deployment_from_str(&format!("version: 1\napp: {{name: '{name}', image: image, port: 1}}\n")).is_err(), "{name}");
        }
        for image in ["", " ", "-image", " image"] {
            assert!(deployment_from_str(&format!("version: 1\napp: {{name: good, image: '{image}', port: 1}}\n")).is_err(), "{image}");
        }
        assert!(deployment_from_str("version: 1\napp: {name: 'A_1.test-name', image: 'repo/image:tag', port: 65535}\n").is_ok());
    }

    #[test]
    fn deployment_converts_memory_exactly_and_checks_limits() {
        for (input, expected) in [("1b", "1"), ("1kb", "1000"), ("1kib", "1024"), ("1.5mb", "1500000"), (".5mib", "524288"), ("9223372036854775807b", "9223372036854775807")] {
            let deployment = deployment_from_str(&format!("{MINIMAL}resources: {{memory: {input}}}\n")).unwrap();
            assert_eq!(deployment.memory.as_deref(), Some(expected), "{input}");
        }
        for input in ["0b", ".1b", "0.0001kb", "9223372036854775808b", "999999999999999999999999tb"] {
            assert!(deployment_from_str(&format!("{MINIMAL}resources: {{memory: {input}}}\n")).is_err(), "{input}");
        }
    }

    #[test]
    fn deployment_checks_cpu_nano_cpu_bounds() {
        for input in ["0", "-1", ".nan", ".inf", "0.0000000001", "9223372036.854776"] {
            assert!(deployment_from_str(&format!("{MINIMAL}resources: {{cpu: {input}}}\n")).is_err(), "{input}");
        }
        for input in ["0.000000001", "0.5", "9223372036"] {
            assert!(deployment_from_str(&format!("{MINIMAL}resources: {{cpu: {input}}}\n")).is_ok(), "{input}");
        }
    }
    fn validate(s: &str) -> Result<(), String> {
        let config: Config = serde_yaml::from_str(s).map_err(|e| e.to_string())?;
        config.validate().map_err(|e| e.to_string())
    }
    #[test]
    fn accepts_minimal_and_complete_example() {
        assert!(validate(MINIMAL).is_ok());
        let full = format!("version: 1\napp: {{name: app, image: example/app:latest, port: 3000, healthcheck: {{}}}}\nresources:\n  memory: 512mb\n  cpu: 0.5\ndeploy:\n  strategy: blue-green\n  rollback: automatic\nroute:\n  domain: api.example.com\n  tls: automatic\nwatch:\n  interval: 5s\n  alerts:\n    cpu: 90%\n    memory: 85%\nvault:\n  schedule: '0 2 * * *'\n  retention: 7\nstress:\n  max_latency: 200ms\n  max_error_rate: 1%\nlogs:\n  retention: 7d\n");
        assert!(validate(&full).is_ok());
        assert!(validate(&format!("{MINIMAL}watch:\n  alerts:\n    cpu: 0%\n    memory: 100%\nresources:\n  cpu: 1\n")).is_ok());
    }
    #[test]
    fn rejects_invalid_yaml_unknown_fields_and_versions() {
        for s in ["version: [", "version: 2\napp: {name: a, image: b, port: 1}", "version: 1\napp: {name: a, image: b, port: 1, typo: x}", "version: 1\napp: {name: a, image: b, port: 1}\nwatch: {alerts: {typo: 1}}"] {
            assert!(validate(s).is_err(), "{s}");
        }
    }
    #[test]
    fn rejects_invalid_values() {
        for s in ["version: 1\napp: {name: ' ', image: x, port: 1}", "version: 1\napp: {name: x, image: '', port: 1}", "version: 1\napp: {name: x, image: x, port: 0}", "version: 1\napp: {name: x, image: x, port: 65536}"] { assert!(validate(s).is_err(), "{s}"); }
        for extra in ["resources: {memory: 0mb}", "resources: {memory: 10m}", "resources: {cpu: 0}", "deploy: {strategy: rolling}", "deploy: {rollback: manual}", "route: {domain: ' '}", "route: {tls: manual}", "watch: {interval: 0s}", "watch: {alerts: {cpu: 101%}}", "watch: {alerts: {memory: -1%}}", "vault: {schedule: '* * * *'}", "vault: {schedule: '60 2 * * *'}", "vault: {schedule: '*/0 2 * * *'}", "vault: {retention: 0}", "stress: {max_latency: 1sec}", "stress: {max_error_rate: 100.1%}", "logs: {retention: 0d}"] {
            assert!(validate(&format!("{MINIMAL}{extra}\n")).is_err(), "{extra}");
        }
    }
    #[test]
    fn cron_supports_lists_ranges_and_steps() {
        assert!(cron("*/5 0-23/2 1,15 * 0-7"));
        assert!(!cron("* * 0 * *"));
        assert!(!cron("* * * 13 *"));
        assert!(!cron("* * * * 1-9"));
        assert!(!cron("* * * * * *"));
    }
}
