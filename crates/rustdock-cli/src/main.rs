use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{IsTerminal, Read, Write};
use std::path::Path;

const HELP: &str = "\
RustDock — platform deployment aplikasi

Penggunaan:
  rustdock                     Buka dashboard di terminal interaktif
  rustdock <PERINTAH> [OPSI]

Perintah:
  init                 Buat rustdock.yaml
  config validate      Validasi konfigurasi [--file PATH]
  deploy               Deploy aplikasi [--file PATH] [--env-file PATH]
  rollback <app>       Kembalikan deployment aplikasi sebelumnya [--runtime-dir PATH]
  ui                   Buka dashboard hanya-baca [--runtime-dir PATH]
  ps                   Tampilkan status aplikasi dan HEALTH
  logs <app>           Tampilkan log aplikasi [--follow] [--tail N]
  restart <app>        Mulai ulang aplikasi
  stop <app>           Hentikan aplikasi
  remove <app>         Hapus container aplikasi yang sudah berhenti
  route status <app>   Tampilkan status route aplikasi
  daemon start         Jalankan daemon [--foreground]
  daemon stop          Minta daemon berhenti
  daemon status        Periksa status daemon

Opsi:
  -h, --help           Tampilkan bantuan
  -V, --version        Tampilkan versi
  --runtime-dir PATH   Pilih direktori runtime daemon

Catatan:
  --runtime-dir berlaku untuk ui, daemon, deploy, rollback, ps, logs,
  restart, stop, remove, dan route status. Gunakan direktori yang sama.
  logs menampilkan 100 baris terakhir secara default.
  deploy membaca .env di direktori konfigurasi jika tersedia; --env-file
  memilih file lain relatif terhadap direktori kerja.
  rollback menggunakan image dan environment deployment sebelumnya;
  isi volume tidak dikembalikan ke keadaan sebelumnya.
  remove menghapus writable layer; image dan volume tidak dihapus.
  Daemon dapat menunggu operasi Docker selesai sebelum berhenti.
";

const TEMPLATE: &str = "\
# Versi format konfigurasi yang didukung.
version: 1

# Wajib: ganti nama dan image contoh dengan aplikasi Anda.
app:
  name: my-app
  image: example.com/my-app:latest
  port: 3000

  # Opsional: deploy menunggu respons HTTP 2xx tanpa redirect sebelum
  # menerapkan route. Jika gagal, container tetap ada untuk diperiksa.
  # Tanpa healthcheck, deploy tidak menunggu kesiapan aplikasi.
  # healthcheck:
  #   path: /health
  #   interval: 2s
  #   timeout: 1s
  #   retries: 15

  # Variabel literal tersimpan dalam konfigurasi; ini bukan vault untuk rahasia.
  # from_env mengambil nilai dari .env, lalu environment proses daemon.
  # environment:
  #   APP_MODE: \"production\"
  #   API_TOKEN: {from_env: API_TOKEN}

  # Named volume mempertahankan data antar deployment dan saat container
  # dihapus dengan remove; volume tidak otomatis dihapus.
  # volumes:
  #   - name: data
  #     mount: /var/lib/my-app

# Batas resource aplikasi: memory menggunakan unit seperti mb,
# dan cpu adalah jumlah core (misalnya 0.5 untuk setengah core).
# resources:
#   memory: 512mb
#   cpu: 0.5

# Domain aplikasi dan TLS otomatis melalui Caddy.
# route:
#   domain: api.example.com
#   tls: automatic

# Strategi default adalah replace. Blue-green memerlukan healthcheck dan route,
# serta tidak mendukung volumes.
# deploy:
#   strategy: blue-green
#
# Pulihkan deployment sebelumnya jika penggantian gagal.
# Tanpa opsi ini, rollback hanya dijalankan secara manual.
# deploy:
#   rollback: automatic

# Pemantauan HTTP berkala memerlukan app.healthcheck; interval minimal 1 detik.
# watch:
#   interval: 5s

# Fitur berikut belum didukung saat deployment.
# Jadwal vault dalam format cron lima field dan jumlah retensi.
# Contoh ini berjalan setiap hari pukul 02.00 dan menyimpan 7 salinan.
# vault:
#   schedule: \"0 2 * * *\"
#   retention: 7

# Batas latensi dan tingkat error untuk pengujian beban.
# stress:
#   max_latency: 200ms
#   max_error_rate: 1%

# Lama penyimpanan log; contoh ini berarti 7 hari.
# logs:
#   retention: 7d
";

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [] if interactive_terminal() => rustdock_tui::run(None)?,
        [] => print!("{HELP}"),
        [command, help] if command == "ui" && (help == "--help" || help == "-h") => print!("{HELP}"),
        [command, options @ ..] if command == "ui" => {
            let (runtime_dir, _) = daemon_options(options, false)?;
            if !interactive_terminal() {
                return Err("rustdock ui memerlukan terminal interaktif. Gunakan rustdock ps untuk output teks.".into());
            }
            rustdock_tui::run(runtime_dir)?;
        }
        [arg] if arg == "--help" || arg == "-h" => print!("{HELP}"),
        [arg] if arg == "--version" || arg == "-V" => {
            println!("rustdock {}", env!("CARGO_PKG_VERSION"));
        }
        [command] if command == "init" => {
            let path = Path::new("rustdock.yaml");
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map_err(|err| format!("Tidak dapat membuat {}: {err}", path.display()))?;
            file.write_all(TEMPLATE.as_bytes())
                .map_err(|err| format!("Tidak dapat menulis {}: {err}", path.display()))?;
            println!("Berhasil membuat {}.", path.display());
        }
        [config, validate] if config == "config" && validate == "validate" => {
            validate_file(Path::new("rustdock.yaml"))?;
        }
        [config, validate, option, path]
            if config == "config" && validate == "validate" && option == "--file" =>
        {
            validate_file(Path::new(path))?;
        }
        [daemon, action, options @ ..]
            if daemon == "daemon" && (action == "start" || action == "stop" || action == "status" || action == "__run") =>
        {
            let (runtime_dir, foreground) = daemon_options(options, action == "start")?;
            daemon_command(action, runtime_dir, foreground)?;
        }
        [command, options @ ..] if command == "deploy" => {
            let (file, env_file, runtime_dir) = deployment_options(options, true)?;
            let path = file.unwrap_or_else(|| Path::new("rustdock.yaml"));
            let yaml = std::fs::read_to_string(path)
                .map_err(|err| format!("Tidak dapat membaca {}: {err}", path.display()))?;
            let spec = rustdock_config::deployment_from_str(&yaml)?;
            let default_env = path.parent().unwrap_or_else(|| Path::new("")).join(".env");
            let mut dotenv = read_dotenv(env_file.unwrap_or(&default_env), env_file.is_some())?;
            dotenv.retain(|name, _| spec.environment.values().any(|value| {
                matches!(value, rustdock_config::EnvironmentValue::FromEnv { from_env } if from_env == name)
            }));
            let mut stdout = std::io::stdout().lock();
            let mut output_error = None;
            let result = rustdock_daemon::deploy(runtime_dir, &yaml, &dotenv, &mut |chunk| {
                if output_error.is_none() {
                    if let Err(err) = stdout.write_all(chunk.as_bytes()).and_then(|()| stdout.flush()) {
                        output_error = Some(err);
                    }
                }
            })?;
            if let Some(err) = output_error {
                return Err(err.into());
            }
            drop(stdout);
            print_result(&result);
        }
        [command, options @ ..] if command == "ps" => {
            let (_, _, runtime_dir) = deployment_options(options, false)?;
            print_result(&rustdock_daemon::list(runtime_dir)?);
        }
        [command, name, options @ ..] if command == "rollback" => {
            let name = name.to_str().ok_or("Nama aplikasi harus berupa UTF-8")?;
            rustdock_config::validate_app_name(name)?;
            let (runtime_dir, _, _) = lifecycle_options(options, false)?;
            let mut stdout = std::io::stdout().lock();
            let mut output_error = None;
            let result = rustdock_daemon::rollback(runtime_dir, name, &mut |chunk| {
                if output_error.is_none() {
                    if let Err(err) = stdout.write_all(chunk.as_bytes()).and_then(|()| stdout.flush()) {
                        output_error = Some(err);
                    }
                }
            })?;
            if let Some(err) = output_error {
                return Err(err.into());
            }
            drop(stdout);
            print_result(&result);
        }
        [route, action, name, options @ ..] if route == "route" && action == "status" => {
            let name = name.to_str().ok_or("Nama aplikasi harus berupa UTF-8")?;
            rustdock_config::validate_app_name(name)?;
            let (runtime_dir, _, _) = lifecycle_options(options, false)?;
            print_result(&rustdock_daemon::route_status(runtime_dir, name)?);
        }
        [command, name, options @ ..] if command == "logs" || command == "restart" || command == "stop" || command == "remove" => {
            let name = name.to_str().ok_or("Nama aplikasi harus berupa UTF-8")?;
            rustdock_config::validate_app_name(name)?;
            let (runtime_dir, tail, follow) = lifecycle_options(options, command == "logs")?;
            if command == "logs" {
                let mut stdout = std::io::stdout().lock();
                let mut output_error = None;
                let result = rustdock_daemon::logs(runtime_dir, name, tail, follow, &mut |chunk| {
                    match stdout.write_all(chunk).and_then(|()| stdout.flush()) {
                        Ok(()) => true,
                        Err(err) => {
                            output_error = Some(err);
                            false
                        }
                    }
                });
                if let Some(err) = output_error {
                    return Err(err.into());
                }
                result?;
            } else {
                print_result(&rustdock_daemon::lifecycle(runtime_dir, command.to_str().unwrap(), name)?);
            }
        }
        _ => return Err("Perintah atau argumen tidak dikenal. Gunakan rustdock --help.".into()),
    }
    Ok(())
}

fn interactive_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
        && std::env::var_os("TERM").is_some_and(|term| !term.is_empty() && term != "dumb")
}

fn deployment_options(
    options: &[OsString],
    allow_file: bool,
) -> Result<(Option<&Path>, Option<&Path>, Option<&Path>), Box<dyn std::error::Error>> {
    let mut file = None;
    let mut env_file = None;
    let mut runtime_dir = None;
    let mut args = options.iter();
    while let Some(option) = args.next() {
        let target = if option == "--file" && allow_file {
            &mut file
        } else if option == "--env-file" && allow_file {
            &mut env_file
        } else if option == "--runtime-dir" {
            &mut runtime_dir
        } else {
            return Err(format!("Opsi tidak dikenal: {}", option.to_string_lossy()).into());
        };
        if target.is_some() {
            return Err(format!("Opsi diberikan lebih dari sekali: {}", option.to_string_lossy()).into());
        }
        let value = args.next().ok_or_else(|| format!("Opsi {} memerlukan PATH", option.to_string_lossy()))?;
        if value.to_string_lossy().starts_with("--") {
            return Err(format!("Opsi {} memerlukan PATH", option.to_string_lossy()).into());
        }
        *target = Some(Path::new(value));
    }
    Ok((file, env_file, runtime_dir))
}

fn read_dotenv(path: &Path, explicit: bool) -> Result<std::collections::BTreeMap<String, String>, Box<dyn std::error::Error>> {
    const LIMIT: u64 = 1024 * 1024;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if !explicit && err.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(err) => return Err(format!("Tidak dapat membuka file dotenv: {err}").into()),
    };
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes)
        .map_err(|err| format!("Tidak dapat membaca file dotenv: {err}"))?;
    if bytes.len() > LIMIT as usize {
        return Err("File dotenv melebihi batas 1 MiB".into());
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| "File dotenv harus berupa UTF-8")?;
    rustdock_config::parse_dotenv(text)
}

fn lifecycle_options(
    options: &[OsString],
    allow_logs: bool,
) -> Result<(Option<&Path>, u64, bool), Box<dyn std::error::Error>> {
    let mut runtime_dir = None;
    let mut tail = None;
    let mut follow = false;
    let mut args = options.iter();
    while let Some(option) = args.next() {
        if option == "--runtime-dir" {
            if runtime_dir.is_some() {
                return Err("Opsi --runtime-dir diberikan lebih dari sekali".into());
            }
            let value = args.next().ok_or("Opsi --runtime-dir memerlukan PATH")?;
            if value.to_string_lossy().starts_with("--") {
                return Err("Opsi --runtime-dir memerlukan PATH".into());
            }
            runtime_dir = Some(Path::new(value));
        } else if option == "--follow" && allow_logs {
            if follow {
                return Err("Opsi --follow diberikan lebih dari sekali".into());
            }
            follow = true;
        } else if option == "--tail" && allow_logs {
            if tail.is_some() {
                return Err("Opsi --tail diberikan lebih dari sekali".into());
            }
            let value = args.next().and_then(|v| v.to_str()).ok_or("Opsi --tail memerlukan angka")?;
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err("Opsi --tail memerlukan angka nonnegatif".into());
            }
            tail = Some(value.parse::<u64>().map_err(|_| "Opsi --tail di luar rentang u64")?);
        } else {
            return Err(format!("Opsi tidak dikenal: {}", option.to_string_lossy()).into());
        }
    }
    Ok((runtime_dir, tail.unwrap_or(100), follow))
}

fn daemon_options(
    options: &[OsString],
    allow_foreground: bool,
) -> Result<(Option<&Path>, bool), Box<dyn std::error::Error>> {
    let mut runtime_dir = None;
    let mut foreground = false;
    let mut args = options.iter();
    while let Some(option) = args.next() {
        if option == "--foreground" && allow_foreground {
            if foreground {
                return Err("Opsi --foreground diberikan lebih dari sekali".into());
            }
            foreground = true;
        } else if option == "--runtime-dir" {
            if runtime_dir.is_some() {
                return Err("Opsi --runtime-dir diberikan lebih dari sekali".into());
            }
            let value = args.next().ok_or("Opsi --runtime-dir memerlukan PATH")?;
            if value.to_string_lossy().starts_with("--") {
                return Err("Opsi --runtime-dir memerlukan PATH".into());
            }
            runtime_dir = Some(Path::new(value));
        } else {
            return Err(format!("Opsi tidak dikenal: {}", option.to_string_lossy()).into());
        }
    }
    Ok((runtime_dir, foreground))
}

fn print_result(result: &str) {
    print!("{result}");
    if !result.is_empty() && !result.ends_with('\n') {
        println!();
    }
}

fn daemon_command(action: &OsString, runtime_dir: Option<&Path>, foreground: bool) -> Result<(), Box<dyn std::error::Error>> {
    if action == "__run" || (action == "start" && foreground) {
        rustdock_daemon::start(runtime_dir)?;
    } else if action == "start" {
        rustdock_daemon::start_background(runtime_dir)?;
    } else if action == "stop" {
        rustdock_daemon::stop(runtime_dir)?;
    } else {
        rustdock_daemon::status(runtime_dir)?;
        println!("Daemon aktif.");
    }
    Ok(())
}

fn validate_file(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    rustdock_config::validate_file(path)?;
    println!("Konfigurasi {} valid.", path.display());
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("Error: {error}");
        std::process::exit(1);
    }
}
