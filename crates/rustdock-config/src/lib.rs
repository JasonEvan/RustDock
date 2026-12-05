use serde::{Deserialize, Serialize};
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
    #[serde(default, deserialize_with = "deserialize_route")]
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

/// The supported deployment settings, with memory expressed as decimal bytes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Deployment {
    pub name: String,
    pub image: String,
    pub port: u16,
    pub memory: Option<String>,
    pub cpu: Option<f64>,
    pub route: Option<String>,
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
    let value: serde_yaml::Value = serde_yaml::from_str(text)?;
    if let Some(root) = value.as_mapping() {
        for section in ["watch", "vault", "stress", "logs"] {
            if root.contains_key(&serde_yaml::Value::String(section.into())) {
                return Err(Box::new(invalid(section, "is not supported for deployment")));
            }
        }
        if let Some(deploy) = root.get(&serde_yaml::Value::String("deploy".into())).and_then(serde_yaml::Value::as_mapping) {
            for field in ["strategy", "rollback"] {
                if deploy.contains_key(&serde_yaml::Value::String(field.into())) {
                    return Err(Box::new(invalid(&format!("deploy.{field}"), "is not supported for deployment")));
                }
            }
        }
    }
    let config: Config = serde_yaml::from_value(value)?;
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
    Ok(Deployment { name: config.app.name, image: config.app.image, port: config.app.port, memory, cpu, route: config.route.and_then(|r| r.domain).map(|domain| domain.to_ascii_lowercase()) })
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
            let domain = r.domain.as_deref().ok_or_else(|| invalid("route.domain", "is required"))?;
            validate_domain(domain)?;
            if r.tls.as_deref() != Some("automatic") { return Err(invalid("route.tls", "must be automatic")); }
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
    #[test]
    fn deployment_rejects_unsupported_sections_even_when_empty_or_null() {
        for section in ["watch", "vault", "stress", "logs"] {
            for value in ["{}", "null"] {
                assert!(deployment_from_str(&format!("{MINIMAL}{section}: {value}\n")).is_err(), "{section}: {value}");
            }
        }
        for field in ["strategy", "rollback"] {
            for value in ["null", "automatic"] {
                assert!(deployment_from_str(&format!("{MINIMAL}deploy: {{{field}: {value}}}\n")).is_err(), "{field}: {value}");
            }
        }
        assert!(deployment_from_str(&format!("{MINIMAL}deploy: {{}}\n")).is_ok());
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
