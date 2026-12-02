use serde::Deserialize;
use std::{error::Error, fmt, fs, path::Path};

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
    route: Option<Route>,
    watch: Option<Watch>,
    vault: Option<Vault>,
    stress: Option<Stress>,
    logs: Option<Logs>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct App { name: String, image: String, port: u16 }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Resources { memory: Option<String>, cpu: Option<f64> }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Deploy { strategy: Option<String>, rollback: Option<String> }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Route { domain: Option<String>, tls: Option<String> }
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

fn invalid(field: &str, expected: &str) -> ConfigError {
    ConfigError(format!("{field}: {expected}"))
}

fn nonempty(value: &str, field: &str) -> Result<(), ConfigError> {
    if value.trim().is_empty() { Err(invalid(field, "must not be empty")) } else { Ok(()) }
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
        if let Some(r) = &self.resources {
            if let Some(v) = &r.memory { quantity(v, "resources.memory", &["b", "kb", "mb", "gb", "tb", "kib", "mib", "gib", "tib"], "must be a positive size with lowercase unit b, kb, mb, gb, tb, kib, mib, gib, or tib (e.g. 512mb)")?; }
            if let Some(v) = r.cpu { if !v.is_finite() || v <= 0.0 { return Err(invalid("resources.cpu", "must be a positive number")); } }
        }
        if let Some(d) = &self.deploy {
            if d.strategy.as_deref().is_some_and(|v| v != "blue-green") { return Err(invalid("deploy.strategy", "must be blue-green")); }
            if d.rollback.as_deref().is_some_and(|v| v != "automatic") { return Err(invalid("deploy.rollback", "must be automatic")); }
        }
        if let Some(r) = &self.route {
            if let Some(v) = &r.domain { nonempty(v, "route.domain")?; }
            if r.tls.as_deref().is_some_and(|v| v != "automatic") { return Err(invalid("route.tls", "must be automatic")); }
        }
        if let Some(w) = &self.watch {
            if let Some(v) = &w.interval { duration(v, "watch.interval")?; }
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
    let config: Config = serde_yaml::from_str(&text).map_err(|e| ConfigError(format!("invalid configuration in {}: {e}", path.display())))?;
    config.validate().map_err(|e| Box::new(ConfigError(format!("invalid configuration in {}: {e}", path.display()))) as Box<dyn Error>)
}

#[cfg(test)]
mod tests {
    use super::*;
    const MINIMAL: &str = "version: 1\napp:\n  name: app\n  image: example/app:latest\n  port: 3000\n";
    fn validate(s: &str) -> Result<(), String> {
        let config: Config = serde_yaml::from_str(s).map_err(|e| e.to_string())?;
        config.validate().map_err(|e| e.to_string())
    }
    #[test]
    fn accepts_minimal_and_complete_example() {
        assert!(validate(MINIMAL).is_ok());
        let full = format!("{MINIMAL}resources:\n  memory: 512mb\n  cpu: 0.5\ndeploy:\n  strategy: blue-green\n  rollback: automatic\nroute:\n  domain: api.example.com\n  tls: automatic\nwatch:\n  interval: 5s\n  alerts:\n    cpu: 90%\n    memory: 85%\nvault:\n  schedule: '0 2 * * *'\n  retention: 7\nstress:\n  max_latency: 200ms\n  max_error_rate: 1%\nlogs:\n  retention: 7d\n");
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
