use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

const HELP: &str = "\
RustDock — konfigurasi aplikasi lokal

Penggunaan: rustdock <COMMAND>

Commands:
  init             Membuat rustdock.yaml tanpa menimpa file yang ada
  config validate  Memvalidasi konfigurasi [--file PATH]
  daemon start     Menjalankan daemon di latar belakang [--foreground] [--runtime-dir PATH]
  daemon stop      Menghentikan daemon [--runtime-dir PATH]
  daemon status    Memeriksa daemon [--runtime-dir PATH]
                   Stop menunggu pekerjaan Docker yang sedang berjalan selesai.
  deploy           Deploy aplikasi [--file PATH] [--runtime-dir PATH]
  ps               Menampilkan deployment [--runtime-dir PATH]

Opsi:
  -h, --help       Menampilkan bantuan
  -V, --version    Menampilkan versi
";

const TEMPLATE: &str = "\
# Versi format konfigurasi yang didukung.
version: 1

# Wajib: ganti nama dan image contoh dengan aplikasi Anda.
app:
  name: my-app
  image: example.com/my-app:latest
  port: 3000

# Batas resource aplikasi: memory menggunakan unit seperti mb,
# dan cpu adalah jumlah core (misalnya 0.5 untuk setengah core).
# resources:
#   memory: 512mb
#   cpu: 0.5

# Fitur berikut belum dijalankan oleh deployment dan tidak didukung.
# Strategi deployment dan cara rollback saat deployment gagal.
# deploy:
#   strategy: blue-green
#   rollback: automatic

# Domain aplikasi dan pengaturan TLS.
# route:
#   domain: api.example.com
#   tls: automatic

# Interval pemantauan dan ambang alert penggunaan CPU dan memory.
# watch:
#   interval: 5s
#   alerts:
#     cpu: 90%
#     memory: 85%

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
            let (file, runtime_dir) = deployment_options(options, true)?;
            let path = file.unwrap_or_else(|| Path::new("rustdock.yaml"));
            let yaml = std::fs::read_to_string(path)
                .map_err(|err| format!("Tidak dapat membaca {}: {err}", path.display()))?;
            rustdock_config::deployment_from_str(&yaml)?;
            let mut stdout = std::io::stdout().lock();
            let mut output_error = None;
            let result = rustdock_daemon::deploy(runtime_dir, &yaml, &mut |chunk| {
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
            let (_, runtime_dir) = deployment_options(options, false)?;
            print_result(&rustdock_daemon::list(runtime_dir)?);
        }
        _ => return Err("Perintah atau argumen tidak dikenal. Gunakan rustdock --help.".into()),
    }
    Ok(())
}

fn deployment_options(
    options: &[OsString],
    allow_file: bool,
) -> Result<(Option<&Path>, Option<&Path>), Box<dyn std::error::Error>> {
    let mut file = None;
    let mut runtime_dir = None;
    let mut args = options.iter();
    while let Some(option) = args.next() {
        let target = if option == "--file" && allow_file {
            &mut file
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
    Ok((file, runtime_dir))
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
