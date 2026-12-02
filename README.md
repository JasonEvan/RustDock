# RustDock

Fondasi workspace Rust untuk platform infrastruktur dan deployment. RustDock menyediakan CLI untuk membuat dan memvalidasi konfigurasi lokal serta menjalankan daemon lokal; deployment dan scheduler belum diimplementasikan.

## Struktur

- `crates/rustdock-cli`, `rustdock-daemon`, `rustdock-tui`: CLI, library daemon, dan antarmuka terminal.
- `crates/rustdock-core`, `rustdock-config`, `rustdock-events`: fondasi bersama, konfigurasi, dan event.
- `crates/rustdock-deploy`, `rustdock-route`, `rustdock-watch`, `rustdock-vault`: deployment, routing, pemantauan, dan secrets.
- `crates/rustdock-stress`, `rustdock-chaos`, `rustdock-trace`, `rustdock-logs`, `rustdock-clean`: pengujian beban, chaos, tracing, log, dan pembersihan.
- `examples/`, `benchmarks/`, `integration-tests/`, `docs/`, `scripts/`: direktori pendukung yang disiapkan untuk pengembangan berikutnya.

## CLI dan konfigurasi

Instal Rust melalui [rustup](https://rustup.rs/), lalu build dan jalankan CLI:

```sh
cargo build --release -p rustdock-cli
./target/release/rustdock --help
./target/release/rustdock init
./target/release/rustdock config validate
./target/release/rustdock config validate --file path/ke/rustdock.yaml
```

`init` membuat `rustdock.yaml` di direktori saat ini dan tidak menimpa file yang sudah ada. File tersebut berisi konfigurasi aplikasi minimal serta contoh bagian opsional yang dikomentari dan dijelaskan. Ganti nama aplikasi dan image contoh sesuai proyek.

`config validate` memeriksa format dan nilai konfigurasi tanpa menjalankan deployment. Secara default command membaca `rustdock.yaml` di direktori saat ini; gunakan `--file` untuk memilih file lain. Bagian konfigurasi opsional yang dikenali mencakup resources, deploy, route, watch, vault, stress, dan logs. Validasi berhasil tidak berarti fitur tersebut sudah diimplementasikan.

Format versi 1 mewajibkan `version`, serta `app.name`, `app.image`, dan `app.port` (1–65535). Field yang tidak dikenal ditolak. Bagian lain dan field di dalamnya bersifat opsional:

- `resources.memory`: angka positif dengan unit huruf kecil `b`, `kb`, `mb`, `gb`, `tb`, `kib`, `mib`, `gib`, atau `tib`; `resources.cpu`: angka positif dalam core.
- `deploy.strategy`: `blue-green`; `deploy.rollback` dan `route.tls`: `automatic`. Nilai lain belum didukung oleh skema.
- Durasi menggunakan angka positif dan unit `ms`, `s`, `m`, `h`, atau `d`. Persentase menggunakan angka 0–100 diikuti `%`.
- `vault.schedule`: cron numerik lima field, mendukung wildcard, daftar, rentang, dan langkah pada wildcard atau rentang. `vault.retention`: bilangan bulat positif.

## Daemon

Jalankan daemon di foreground pada satu terminal:

```sh
./target/release/rustdock daemon start
```

Periksa statusnya dari terminal lain:

```sh
./target/release/rustdock daemon status
```

Hentikan daemon dengan `Ctrl+C` atau sinyal `SIGTERM`. Daemon menggunakan Unix socket lokal, tidak membuka port jaringan, dan belum menjalankan deployment maupun job terjadwal. File `rustdock.yaml` di repository tidak otomatis dimuat oleh daemon.

Secara default direktori runtime adalah `$XDG_RUNTIME_DIR/rustdock` bila `XDG_RUNTIME_DIR` tersedia, atau `$HOME/.rustdock/run` jika tidak. Gunakan `--runtime-dir PATH` pada `start` dan `status` untuk memilih direktori lain; kedua command harus menggunakan direktori yang sama. Direktori runtime harus privat dan dimiliki user yang menjalankan daemon. Satu daemon dapat berjalan per direktori runtime.

Daemon belum menyediakan mode background atau integrasi service OS. Dukungan daemon saat ini ditujukan untuk Linux dan macOS.

## Pengembangan

```sh
cargo test --workspace
```

## Lisensi

MIT; lihat [LICENSE](LICENSE).
