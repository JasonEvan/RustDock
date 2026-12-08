use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        loop {
            let path = std::env::temp_dir().join(format!(
                "rustdock-cli-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("failed to create test directory: {err}"),
            }
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rustdock"))
            .current_dir(&self.0)
            .args(args)
            .output()
            .unwrap()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_success(output: &Output) {
    assert!(output.status.success(), "stderr: {}", String::from_utf8_lossy(&output.stderr));
}

fn assert_error(output: &Output) {
    assert!(!output.status.success());
    assert!(!output.stderr.is_empty());
}

#[test]
fn help_and_version() {
    let dir = TestDir::new();
    let help = dir.run(&["--help"]);
    assert_success(&help);
    let text = String::from_utf8(help.stdout).unwrap();
    assert!(text.contains("init") && text.contains("config validate") && text.contains("daemon start") && text.contains("daemon stop") && text.contains("daemon status") && text.contains("--foreground") && text.contains("deploy") && text.contains("ps") && text.contains("--runtime-dir") && text.contains("--env-file") && text.contains("route status <app>"));
    assert!(text.contains("HEALTH"));
    assert!(text.contains("rollback <app>") && text.contains("environment deployment sebelumnya") && text.contains("isi volume tidak dikembalikan"));
    let version = dir.run(&["--version"]);
    assert_success(&version);
    assert!(String::from_utf8(version.stdout).unwrap().contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn dashboard_is_not_started_when_output_is_redirected() {
    let dir = TestDir::new();
    let bare = dir.run(&[]);
    assert_success(&bare);
    assert_eq!(bare.stdout, dir.run(&["--help"]).stdout);
    assert!(!bare.stdout.contains(&0x1b));

    let explicit = dir.run(&["ui"]);
    assert_error(&explicit);
    assert!(String::from_utf8_lossy(&explicit.stderr).contains("terminal interaktif"));
    assert!(explicit.stdout.is_empty());

    let missing_path = dir.run(&["ui", "--runtime-dir"]);
    assert_error(&missing_path);
    assert!(String::from_utf8_lossy(&missing_path.stderr).contains("--runtime-dir memerlukan PATH"));
}

#[test]
fn init_creates_valid_file_without_overwriting() {
    let dir = TestDir::new();
    assert_success(&dir.run(&["init"]));
    let path = dir.0.join("rustdock.yaml");
    let template = fs::read_to_string(&path).unwrap();
    for section in ["resources", "deploy", "route", "watch", "vault", "stress", "logs"] {
        assert!(template.contains(&format!("# {section}:")));
    }
    assert_success(&dir.run(&["config", "validate"]));
    assert!(rustdock_config::deployment_from_str(&template).unwrap().healthcheck.is_none());
    let with_healthcheck = template.replace(
        "  # healthcheck:\n  #   path: /health\n  #   interval: 2s\n  #   timeout: 1s\n  #   retries: 15",
        "  healthcheck:\n    path: /health\n    interval: 2s\n    timeout: 1s\n    retries: 15",
    );
    assert_ne!(with_healthcheck, template);
    fs::write(&path, &with_healthcheck).unwrap();
    assert_success(&dir.run(&["config", "validate"]));
    let healthcheck = rustdock_config::deployment_from_str(&with_healthcheck).unwrap().healthcheck.unwrap();
    assert_eq!(healthcheck.path, "/health");
    assert_eq!(healthcheck.interval_ms, 2_000);
    assert_eq!(healthcheck.timeout_ms, 1_000);
    assert_eq!(healthcheck.retries, 15);
    let with_watch = with_healthcheck.replace("# watch:\n#   interval: 5s", "watch:\n  interval: 5s");
    assert_ne!(with_watch, with_healthcheck);
    assert_eq!(rustdock_config::deployment_from_str(&with_watch).unwrap().watch_interval_ms, Some(5000));
    assert!(template.contains("#   domain: api.example.com\n#   tls: automatic"));
    let with_route = template.replace("# route:\n#   domain: api.example.com\n#   tls: automatic", "route:\n  domain: api.example.com\n  tls: automatic");
    fs::write(&path, &with_route).unwrap();
    assert_success(&dir.run(&["config", "validate"]));
    rustdock_config::deployment_from_str(&with_route).unwrap();
    let with_blue_green = with_healthcheck
        .replace("# route:\n#   domain: api.example.com\n#   tls: automatic", "route:\n  domain: api.example.com\n  tls: automatic")
        .replace("# deploy:\n#   strategy: blue-green", "deploy:\n  strategy: blue-green");
    fs::write(&path, &with_blue_green).unwrap();
    assert_success(&dir.run(&["config", "validate"]));
    assert!(rustdock_config::deployment_from_str(&with_blue_green).unwrap().blue_green);
    let with_app_options = template
        .replace(
            "  # environment:\n  #   APP_MODE: \"production\"\n  #   API_TOKEN: {from_env: API_TOKEN}",
            "  environment:\n    APP_MODE: \"production\"\n    API_TOKEN: {from_env: API_TOKEN}",
        )
        .replace(
            "  # volumes:\n  #   - name: data\n  #     mount: /var/lib/my-app",
            "  volumes:\n    - name: data\n      mount: /var/lib/my-app",
        );
    assert_ne!(with_app_options, template);
    fs::write(&path, &with_app_options).unwrap();
    assert_success(&dir.run(&["config", "validate"]));
    let deployment = rustdock_config::deployment_from_str(&with_app_options).unwrap();
    assert_eq!(deployment.environment.len(), 2);
    assert_eq!(deployment.volumes.len(), 1);
    fs::write(&path, "konten pengguna\n").unwrap();
    assert_error(&dir.run(&["init"]));
    assert_eq!(fs::read_to_string(path).unwrap(), "konten pengguna\n");
    assert!(!rustdock_config::deployment_from_str(&template).unwrap().automatic_rollback);
    let with_rollback = template.replace("# deploy:\n#   rollback: automatic", "deploy:\n  rollback: automatic");
    assert!(rustdock_config::deployment_from_str(&with_rollback).unwrap().automatic_rollback);
}

#[test]
fn validate_custom_file_and_report_errors() {
    let dir = TestDir::new();
    assert_error(&dir.run(&["config", "validate"]));
    fs::write(dir.0.join("custom.yaml"), "version: 1\napp:\n  name: app\n  image: example/app:latest\n  port: 3000\n").unwrap();
    assert_success(&dir.run(&["config", "validate", "--file", "custom.yaml"]));
    fs::write(dir.0.join("custom.yaml"), "version: 1\napp: [\n").unwrap();
    assert_error(&dir.run(&["config", "validate", "--file", "custom.yaml"]));
    assert_error(&dir.run(&["config", "validate", "--file"]));
    assert_error(&dir.run(&["deploy"]));
    assert_error(&dir.run(&["daemon", "start", "--runtime-dir"]));
    assert_error(&dir.run(&["daemon", "status", "--runtime-dir"]));
    assert_error(&dir.run(&["daemon", "unknown"]));
}

#[test]
fn validate_environment_and_volumes_reports_invalid_config() {
    let dir = TestDir::new();
    let path = dir.0.join("custom.yaml");
    for invalid in [
        "  environment:\n    TOKEN: {from_env: [INVALID]}\n",
        "  volumes:\n    - name: data\n",
    ] {
        fs::write(
            &path,
            format!("version: 1\napp:\n  name: app\n  image: example/app:latest\n  port: 3000\n{invalid}"),
        )
        .unwrap();
        assert_error(&dir.run(&["config", "validate", "--file", "custom.yaml"]));
    }
}

#[test]
fn deploy_and_ps_reject_invalid_arguments_and_missing_files() {
    let dir = TestDir::new();
    for args in [
        &["deploy", "--file"][..],
        &["deploy", "--runtime-dir"][..],
        &["deploy", "--env-file"][..],
        &["deploy", "--env-file", "--file", "config.yaml"][..],
        &["deploy", "--env-file", "one", "--env-file", "two"][..],
        &["deploy", "--file", "--runtime-dir", "runtime"][..],
        &["deploy", "--file", "one", "--file", "two"][..],
        &["deploy", "--runtime-dir", "one", "--runtime-dir", "two"][..],
        &["deploy", "--unknown"][..],
        &["ps", "--file", "config.yaml"][..],
        &["ps", "--env-file", "config.env"][..],
        &["ps", "--runtime-dir"][..],
        &["ps", "unexpected"][..],
        &["deploy", "--file", "missing.yaml"][..],
    ] {
        assert_error(&dir.run(args));
    }
}

#[test]
fn deploy_rejects_unreadable_or_invalid_dotenv_without_disclosing_values() {
    let dir = TestDir::new();
    fs::write(dir.0.join("rustdock.yaml"), "version: 1\napp:\n  name: app\n  image: example/app:latest\n  port: 3000\n").unwrap();
    assert_error(&dir.run(&["deploy", "--env-file", "missing"]));
    fs::create_dir(dir.0.join(".env")).unwrap();
    assert_error(&dir.run(&["deploy"]));
    fs::remove_dir(dir.0.join(".env")).unwrap();
    for contents in [
        b"SECRET=hidden-value\nINVALID=one\nINVALID=two\n".to_vec(),
        b"SECRET=hidden-value\n\xff".to_vec(),
        vec![b'x'; 1024 * 1024 + 1],
    ] {
        fs::write(dir.0.join("bad.env"), contents).unwrap();
        let output = dir.run(&["deploy", "--env-file", "bad.env"]);
        assert_error(&output);
        assert!(!String::from_utf8_lossy(&output.stderr).contains("hidden-value"));
    }
}

#[test]
fn daemon_rejects_invalid_options() {
    let dir = TestDir::new();
    for args in [
        &["daemon", "start", "--runtime-dir"][..],
        &["daemon", "start", "--runtime-dir", "--foreground"][..],
        &["daemon", "start", "--foreground", "--foreground"][..],
        &["daemon", "start", "--runtime-dir", "one", "--runtime-dir", "two"][..],
        &["daemon", "stop", "--foreground"][..],
        &["daemon", "status", "--foreground"][..],
        &["daemon", "__run", "--foreground"][..],
        &["daemon", "start", "--unknown"][..],
    ] {
        assert_error(&dir.run(args));
    }
}

#[test]
fn lifecycle_commands_reject_invalid_arguments() {
    let dir = TestDir::new();
    for args in [
        &["logs"][..],
        &["stop"][..],
        &["logs", "bad/name"][..],
        &["logs", "app", "--tail"][..],
        &["logs", "app", "--tail", "-1"][..],
        &["logs", "app", "--tail", "+1"][..],
        &["logs", "app", "--tail", "18446744073709551616"][..],
        &["logs", "app", "--tail", "1", "--tail", "2"][..],
        &["logs", "app", "--follow", "--follow"][..],
        &["logs", "app", "--runtime-dir"][..],
        &["logs", "app", "--runtime-dir", "one", "--runtime-dir", "two"][..],
        &["logs", "app", "extra"][..],
        &["restart", "app", "--follow"][..],
        &["stop", "app", "--tail", "0"][..],
        &["remove", "app", "--unknown"][..],
    ] {
        assert_error(&dir.run(args));
    }
}

#[test]
fn rollback_rejects_invalid_arguments() {
    let dir = TestDir::new();
    for args in [
        &["rollback"][..],
        &["rollback", "bad/name"][..],
        &["rollback", "app", "--runtime-dir"][..],
        &["rollback", "app", "--runtime-dir", "--follow"][..],
        &["rollback", "app", "--runtime-dir", "one", "--runtime-dir", "two"][..],
        &["rollback", "app", "--follow"][..],
        &["rollback", "app", "extra"][..],
    ] {
        assert_error(&dir.run(args));
    }
}

#[test]
fn route_status_rejects_invalid_arguments() {
    let dir = TestDir::new();
    for args in [
        &["route"][..],
        &["route", "status"][..],
        &["route", "unknown", "app"][..],
        &["route", "status", "bad/name"][..],
        &["route", "status", "app", "--runtime-dir"][..],
        &["route", "status", "app", "--runtime-dir", "--follow"][..],
        &["route", "status", "app", "--runtime-dir", "one", "--runtime-dir", "two"][..],
        &["route", "status", "app", "--follow"][..],
        &["route", "status", "app", "extra"][..],
    ] {
        assert_error(&dir.run(args));
    }
}
