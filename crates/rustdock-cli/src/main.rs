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
  daemon start     Menjalankan daemon di foreground [--runtime-dir PATH]
  daemon status    Memeriksa daemon [--runtime-dir PATH]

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
        [daemon, action] if daemon == "daemon" && (action == "start" || action == "status") => {
            daemon_command(action, None)?;
        }
        [daemon, action, option, path]
            if daemon == "daemon" && (action == "start" || action == "status") && option == "--runtime-dir" =>
        {
            daemon_command(action, Some(Path::new(path)))?;
        }
        _ => return Err("Perintah atau argumen tidak dikenal. Gunakan rustdock --help.".into()),
    }
    Ok(())
}

fn daemon_command(action: &OsString, runtime_dir: Option<&Path>) -> Result<(), Box<dyn std::error::Error>> {
    if action == "start" {
        rustdock_daemon::start(runtime_dir)?;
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
