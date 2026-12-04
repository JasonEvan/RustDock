# RustDock

RustDock adalah fondasi platform deployment berbasis Rust. CLI dan daemon lokal mendukung deployment satu container per aplikasi menggunakan Docker.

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

## Deployment Docker

Instal dan jalankan Docker Engine dan Docker CLI pada host daemon. User yang menjalankan daemon harus mempunyai akses ke Docker; akses ini memberi hak istimewa besar terhadap host. Autentikasi registry mengikuti konfigurasi Docker user tersebut.

```sh
# Jalankan daemon di background
rustdock daemon start

# Di direktori repository
rustdock deploy
rustdock ps
```

Gunakan `rustdock deploy --file PATH` untuk memilih file konfigurasi, dan `--runtime-dir PATH` pada command daemon, deploy, atau ps jika menggunakan runtime directory khusus.

Saat deployment berjalan, CLI menampilkan tahapan dan progres pull Docker secara langsung. Output ini adalah log proses deployment, bukan log aplikasi di dalam container.

`app.port` adalah port TCP container dan juga port host; binding hanya pada `127.0.0.1`, sehingga akses publik memerlukan reverse proxy atau pengaturan jaringan tambahan. `resources.memory` dan `resources.cpu` diterapkan sebagai batas Docker jika disediakan.

Deployment memakai strategi replace: image baru di-pull sebelum container lama diganti, tetapi penggantian menyebabkan downtime. Jika pembuatan atau startup container baru gagal setelah container lama dihapus, aplikasi dapat tetap offline. Status running tidak menjamin aplikasi sehat atau siap menerima trafik.

Docker menyimpan identitas dan status container yang dikelola RustDock; `rustdock ps` membaca status aktual, termasuk container yang berhenti. RustDock tidak mengubah container asing yang namanya bertabrakan. Deployment menolak konfigurasi untuk fitur yang belum didukung: blue-green, rollback otomatis, route, watch, vault, stress, dan logs.

## Lifecycle aplikasi

Gunakan nilai `app.name` sebagai nama aplikasi:

```sh
rustdock logs my-app
rustdock logs my-app --tail 20 --follow
rustdock restart my-app
rustdock stop my-app
rustdock remove my-app
```

`logs` menampilkan 100 baris terakhir secara default; `--tail 0 --follow` hanya mengikuti log baru. `Ctrl+C` menghentikan pembacaan log, bukan container. Sesi `--follow` mengikuti container yang ada saat command dimulai; jalankan ulang setelah redeploy untuk mengikuti container baru.

`stop` menghentikan container tanpa menghapusnya; `restart` juga dapat menjalankan container yang sudah berhenti. `remove` menolak container yang masih berjalan: hentikan dahulu. Penghapusan tidak menghapus image atau volume, tetapi **data di writable layer container akan hilang**. Command ini menerima `--runtime-dir PATH` untuk memilih daemon.

## Daemon

Jalankan daemon di background, periksa status, dan hentikan:

```sh
./target/release/rustdock daemon start
./target/release/rustdock daemon status
./target/release/rustdock daemon stop
```

Untuk menjalankan daemon di foreground, misalnya untuk melihat output langsung:

```sh
./target/release/rustdock daemon start --foreground
```

Daemon foreground juga dapat dihentikan dengan `Ctrl+C` atau `SIGTERM`. Daemon menggunakan Unix socket lokal dan tidak membuka port jaringan. Daemon belum menjalankan job terjadwal; `rustdock.yaml` di repository dibaca oleh CLI saat `deploy`, bukan otomatis oleh daemon.

Output daemon background ditambahkan ke `daemon.log` di direktori runtime. `stop` meminta shutdown; operasi Docker yang sedang berjalan dapat diselesaikan sebelum daemon benar-benar berhenti. Periksa `daemon status` untuk memastikan proses sudah berhenti.

Secara default direktori runtime adalah `$XDG_RUNTIME_DIR/rustdock` bila `XDG_RUNTIME_DIR` tersedia, atau `$HOME/.rustdock/run` jika tidak. Gunakan `--runtime-dir PATH` pada `start`, `status`, dan `stop` untuk memilih direktori lain; command harus menggunakan direktori yang sama. Direktori runtime harus privat dan dimiliki user yang menjalankan daemon. Satu daemon dapat berjalan per direktori runtime.

Daemon tidak otomatis dimulai setelah reboot dan tidak memasang service OS. Dukungan daemon saat ini ditujukan untuk Linux dan macOS.

## Pengembangan

```sh
cargo test --workspace
```

## Lisensi

MIT; lihat [LICENSE](LICENSE).
