# RustDock

RustDock adalah fondasi platform deployment berbasis Rust. CLI dan daemon lokal mendukung deployment satu container per aplikasi menggunakan Docker.

## Struktur

- `crates/rustdock-cli`, `rustdock-daemon`, `rustdock-tui`: CLI, library daemon, dan antarmuka terminal.
- `crates/rustdock-core`, `rustdock-config`, `rustdock-events`: fondasi bersama, konfigurasi, dan event.
- `crates/rustdock-deploy`, `rustdock-route`, `rustdock-watch`, `rustdock-vault`: deployment, routing, pemantauan, dan secrets.
- `crates/rustdock-stress`, `rustdock-chaos`, `rustdock-trace`, `rustdock-logs`, `rustdock-clean`: pengujian beban, chaos, tracing, log, dan pembersihan.
- `examples/`, `benchmarks/`, `integration-tests/`, `docs/`, `scripts/`: direktori pendukung yang disiapkan untuk pengembangan berikutnya.

## Instalasi di VPS Linux

Unduh satu binary `rustdock` untuk Linux x86_64 atau ARM64 dari [GitHub Releases](https://github.com/JasonEvan/RustDock/releases). Instalasi tidak membutuhkan Rust atau Cargo. Gunakan tag yang sudah diterbitkan; perintah di bawah memakai `v0.1.0` sebagai contoh:

```sh
version=v0.1.0
curl -fLo install.sh "https://github.com/JasonEvan/RustDock/releases/download/$version/install.sh" && \
  sh install.sh --version "$version" && \
  rustdock --version
```

Installer memilih aset berdasarkan arsitektur, memeriksa `SHA256SUMS` dan versi binary, lalu memasang ke `/usr/local/bin`. Untuk instalasi tanpa `sudo`, gunakan `sh install.sh --version "$version" --prefix "$HOME/.local"` dan pastikan `$HOME/.local/bin` ada di `PATH`. Installer mengunduh aset dari `JasonEvan/RustDock` secara default.

Untuk upgrade, unduh installer dan jalankan dengan tag yang baru. Gunakan `--allow-downgrade` hanya jika memang ingin kembali ke versi binary yang lebih lama. Installer tidak menyentuh state dan container, serta tidak me-restart daemon. Jika daemon masih memakai binary lama, jalankan `rustdock daemon stop`, tunggu sampai berhenti, lalu jalankan `rustdock daemon start`.

### Instalasi manual

Di direktori kosong, unduh arsip dan checksum dari tag yang sama. Untuk ARM64 gunakan `rustdock-linux-aarch64.tar.gz`:

```sh
version=v0.1.0
base="https://github.com/JasonEvan/RustDock/releases/download/$version"
archive=rustdock-linux-x86_64.tar.gz
curl -fLO "$base/$archive" && \
  curl -fLO "$base/SHA256SUMS" && \
  awk -v name="$archive" '$2 == name {print}' SHA256SUMS | sha256sum --check -
```

Hanya jika verifikasi melaporkan `OK`, lanjutkan dengan `tar -xzf "$archive"` dan `sudo install -m 0755 rustdock /usr/local/bin/rustdock`. Checksum mendeteksi aset yang rusak atau tidak cocok; checksum yang diunduh dari rilis yang sama bukan tanda tangan independen.

### Setup VPS setelah instalasi

Pasang Docker Engine dan Docker CLI secara terpisah, lalu pastikan `docker info` berhasil dari user yang akan menjalankan RustDock. Akses Docker memberikan hak tinggi terhadap host. Jalankan `rustdock daemon start` dan `rustdock daemon status`. Jika memakai HTTPS melalui domain atau blue-green, lihat [routing HTTPS](#routing-https-dengan-caddy).

Installer tidak memasang Docker, Caddy, atau service systemd, dan tidak mengubah firewall. Instalasi binary saja tidak memulihkan aplikasi setelah VPS reboot.

### Menerbitkan rilis

Samakan versi `crates/rustdock-cli/Cargo.toml` dan `Cargo.lock`, lalu push tag stabil yang cocok, misalnya `v0.1.0` untuk versi `0.1.0`. Workflow **Linux release** memakai runner Linux native untuk masing-masing arsitektur, memeriksa versi executable, lalu menguji binary sebelum menerbitkan arsip dan installer dari draft release. Jika workflow berhenti setelah membuat draft, periksa draft sebelum mengulang; workflow tidak mengganti aset rilis yang sudah ada.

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
- `deploy.strategy`: `replace` (default) atau `blue-green`; `deploy.rollback` dan `route.tls`: `automatic`.
- Durasi menggunakan angka positif dan unit `ms`, `s`, `m`, `h`, atau `d`. Persentase menggunakan angka 0–100 diikuti `%`.
- `vault.schedule`: cron numerik lima field, mendukung wildcard, daftar, rentang, dan langkah pada wildcard atau rentang. `vault.retention`: bilangan bulat positif.

## Dashboard terminal

Ketik `rustdock` di terminal interaktif atau gunakan `rustdock ui --runtime-dir PATH` jika daemon memakai direktori runtime khusus. Dashboard hanya-baca; jika daemon belum aktif, jalankan `rustdock daemon start` di shell, lalu tekan `r` untuk mencoba lagi. Di pipe atau CI, `rustdock` tanpa argumen menampilkan bantuan.

- `↑` / `↓` atau `j` / `k`: pilih aplikasi.
- `l`: lihat 100 baris terakhir log, dibatasi 256 KiB. `Esc` kembali; `rustdock logs <app> --follow` tetap dipakai untuk live tail.
- `r`: perbarui layar aktif. Daftar juga diperbarui setiap 10 detik saat dibuka.
- `q` atau `Ctrl+C`: keluar ke shell.

Kolom health memakai hasil watch yang sudah ada. Dashboard tidak melakukan health check baru dan tidak mengubah container. Gunakan subcommand CLI untuk deploy, rollback, atau tindakan lifecycle.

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

`app.port` adalah port TCP container. Pada `replace`, port host sama; pada `blue-green`, Docker memilih port host yang kosong. Keduanya hanya dipublikasikan ke `127.0.0.1`. `resources.memory` dan `resources.cpu` diterapkan per container.

Strategi default `replace` menyebabkan downtime. Container sebelumnya disimpan untuk rollback; jika deployment baru gagal, aplikasi dapat tetap offline sampai dipulihkan. Status running tidak menjamin aplikasi siap menerima trafik.

Docker menyimpan identitas dan status container yang dikelola RustDock; `rustdock ps` membaca status aktual, termasuk container yang berhenti. Deployment menolak fitur yang belum didukung seperti vault, stress, dan logs.

## Blue-green deployment

Tambahkan `deploy.strategy: blue-green` pada konfigurasi aplikasi yang memiliki `app.healthcheck` dan route Caddy. Jika aplikasi sudah berjalan, domainnya harus sama dengan route aktif. Blue-green tidak mendukung `app.volumes` atau perpindahan dari container aktif yang masih memasang volume Docker.

```yaml
version: 1
app:
  name: web
  image: nginxinc/nginx-unprivileged:alpine
  port: 8080
  healthcheck:
    path: /
deploy:
  strategy: blue-green
route:
  domain: web.example.com
  tls: automatic
```

Selama kandidat diperiksa langsung di port loopback yang terpisah, Caddy tetap melayani versi lama dan `rustdock ps` menandai `candidate testing`. Setelah kandidat sehat dan route baru terverifikasi, RustDock menghentikan versi lama dan menyimpannya untuk rollback. Jika kandidat gagal sebelum perpindahan, route lama tetap aktif; pesan deploy menunjukkan cara memeriksa log kandidat.

Siapkan RAM untuk dua container selama perpindahan. Aplikasi dengan migrasi database atau background worker tetap harus aman saat dua versi berjalan bersamaan. Koneksi panjang seperti WebSocket dapat terputus saat container lama dihentikan.

Setelah daemon restart, RustDock mencocokkan jurnal dengan ID container dan upstream aktif di Caddy. Jika tidak dapat dipastikan container mana yang melayani traffic, RustDock mempertahankan keduanya dan mencatat detailnya di log daemon.

## Rollback deployment

```sh
rustdock rollback <app>
```

Rollback mengaktifkan container deployment sebelumnya, termasuk image dan environment lamanya, tanpa membaca ulang `.env`. RustDock menguji versi sebelumnya sebelum mengalihkan Caddy jika kedua versi bisa berjalan di port yang terpisah. Jika tidak, rollback memakai strategi replace dengan downtime.

Untuk mencoba pemulihan otomatis saat penggantian container gagal:

```yaml
deploy:
  rollback: automatic
```

Tanpa opsi itu, rollback tetap manual. Jika container baru gagal berjalan, tidak lolos health check, atau route gagal diterapkan, RustDock mencoba memulihkan versi sebelumnya satu kali apabila identitas container dan kondisi routing bisa diverifikasi. Gagal validasi atau pull sebelum penggantian tidak memicu rollback. `rustdock deploy` tetap keluar dengan kode bukan nol meskipun rollback berhasil.

RustDock mempertahankan satu deployment sebelumnya setelah deployment berhasil; rollback belum tersedia pada deployment pertama. Image dan volume tidak dihapus otomatis. **Isi volume dan migrasi database tidak ikut di-rollback**: pastikan aplikasi versi lama kompatibel dengan data saat ini.

Jika daemon sedang berhenti atau state tidak bisa dipastikan, RustDock tidak memulai rollback otomatis. Periksa log daemon, `rustdock ps`, dan jurnal `deployments/deployments.json` di direktori state. Jalankan rollback manual jika log menunjukkan kandidat yang dapat diperiksa identitasnya. Jangan menghapus atau mengganti nama container ketika kondisi jurnal dan route belum jelas.

## Health check HTTP

Tambahkan health check opsional di bawah `app`:

```yaml
  healthcheck:
    path: /health
    interval: 2s
    timeout: 1s
    retries: 15
```

Daemon memeriksa path di port loopback yang dipublikasikan Docker; hanya respons HTTP 2xx yang dianggap sehat dan redirect tidak diikuti. Tanpa health check, deployment replace berhasil jika container berjalan. Blue-green mewajibkan health check kandidat berhasil sebelum Caddy mengalihkan traffic.

Nilai di atas adalah default. Interval dan timeout harus positif; interval maksimal 60 detik, timeout maksimal 5 detik, dan retries 1–60. Total batas timeout probe dan jeda adalah `retries × timeout + (retries - 1) × interval`, tidak lebih dari 300 detik; waktu pemeriksaan Docker tidak termasuk dalam perhitungan tersebut.

`rustdock ps` menampilkan kolom health: `starting` selama deploy menunggu, `healthy` atau `unhealthy` dari probe terbaru, `stopped` jika container berhenti, dan `not configured` tanpa health check. Hasil probe bukan jaminan aplikasi akan tetap sehat setelah pemeriksaan.

### Monitoring berkala

Tambahkan bagian ini di tingkat teratas `rustdock.yaml` untuk aplikasi yang memiliki `app.healthcheck`, lalu deploy:

```yaml
watch:
  interval: 15s
```

`watch.interval` minimal `1s` dan dihitung setelah probe sebelumnya selesai. Watch memakai path dan timeout health check; interval dan jumlah percobaan di `app.healthcheck` tetap hanya mengatur pengecekan kesiapan saat deploy. Tanpa `watch.interval`, daemon tidak melakukan polling HTTP untuk aplikasi tersebut.

`rustdock ps` menampilkan hasil watch terakhir dan umurnya di `LAST CHECK`, tanpa memicu probe tambahan. `pending` berarti belum ada hasil untuk target aktif yang bisa diverifikasi. Probe tidak diarahkan ke kandidat blue-green atau container rollback yang berhenti. Watch mengikuti versi aktif setelah cutover, rollback, atau restart daemon. Hasil probe tidak disimpan ke disk.

Log daemon mencatat perubahan `healthy` ↔ `unhealthy`, bukan setiap probe. Watch memeriksa HTTP langsung di port loopback aplikasi, bukan DNS, TLS, atau traffic lewat Caddy. Fitur ini tidak melakukan restart, rollback, atau mengirim notifikasi otomatis. `watch.alerts` boleh ada di konfigurasi, tetapi belum dijalankan.

## Environment dan volume aplikasi

```yaml
app:
  name: golden-backend
  image: registry.example.com/backend:latest
  port: 3000
  environment:
    APP_ENV: production
    DATABASE_URL:
      from_env: GOLDEN_DATABASE_URL
  volumes:
    - name: data
      mount: /var/lib/golden
```

Nilai environment literal harus berupa string YAML. Untuk `from_env`, RustDock mencari nilai di `.env` pada direktori yang sama dengan file YAML; jika key tidak ada, RustDock memakai environment daemon. Jika tidak ada di keduanya, deployment gagal sebelum container diganti. Nilai kosong tetap valid. Perubahan `.env` berlaku pada deploy berikutnya tanpa restart daemon.

```sh
rustdock deploy --file /srv/app/rustdock.yaml
rustdock deploy --file /srv/app/rustdock.yaml --env-file /srv/secrets/app.env
```

File `.env` default boleh tidak ada; file `--env-file` eksplisit wajib ada. Path `--env-file` relatif dihitung dari direktori saat ini. Hanya key yang direferensikan oleh `from_env` yang dikirim ke daemon. Nilai literal di YAML tidak digantikan oleh `.env`.

Format `.env` adalah satu `NAMA=nilai` per baris, dengan nama `[A-Za-z_][A-Za-z0-9_]*`. Baris kosong dan baris komentar `#` diabaikan. Nilai boleh kosong atau diapit kutip tunggal/ganda; spasi tepi pada nilai tanpa kutip dipertahankan. `#` dalam nilai adalah teks. Key duplikat, nilai multiline, dan sintaks `export` ditolak. File dibaca sebagai data: tidak ada eksekusi shell, escape sequence, atau ekspansi `$VAR`/`${VAR}`. Nilai tidak boleh mengandung NUL, carriage return, atau baris baru karena memakai format env-file Docker.

Jangan commit `.env` berisi rahasia; tambahkan `.env` ke `.gitignore` repository aplikasi secara manual. RustDock tidak mengubah file atau permission pengguna.

`from_env` bukan vault: nilai dapat dilihat oleh pihak yang bisa meng-inspect container Docker. Nilai literal juga dapat dibaca dari file YAML. Selama deployment, nilai disimpan dalam file environment privat sementara dan dibersihkan setelah digunakan; file dapat tertinggal jika proses dibunuh paksa. Amankan host dan akses Docker. Jika environment dikonfigurasi, output mentah pull Docker disembunyikan untuk mengurangi risiko kebocoran nilai; tahapan deployment tetap ditampilkan.

`volumes` menggunakan Docker named volume dengan namespace aplikasi, bukan bind mount ke host. Data bertahan setelah redeploy, stop, restart, dan `remove`; volume tidak otomatis dihapus walaupun dihapus dari YAML. Nama volume yang sudah digunakan oleh resource tanpa label RustDock yang sesuai ditolak. Writable layer container tetap hilang saat container diganti atau dihapus.

## Routing HTTPS dengan Caddy

Di Linux, RustDock menyiapkan instance Caddy khusus secara otomatis saat deploy membutuhkan routing. Tambahkan route pada `rustdock.yaml`, lalu jalankan `rustdock deploy`:

```yaml
route:
  domain: api.example.com
  tls: automatic
```

RustDock menggunakan Docker untuk menjalankan `rustdock_caddy` dengan akses ke port aplikasi di loopback host. Image `caddy:2-alpine` hanya di-pull jika belum tersedia. Deploy tanpa route tidak membuat container Caddy. Container Caddy dipakai ulang, dan data TLS tersimpan di subdirektori `caddy/` di dalam direktori state RustDock. Jangan mengekspos admin socket atau menghapus direktori tersebut jika masih membutuhkan sertifikatnya.

Port 80 dan 443 harus bisa dipakai Caddy. RustDock tidak akan menghentikan web server atau mengambil alih container lain jika ada konflik. Periksa `docker logs --tail 50 rustdock_caddy` jika Caddy kelolaan RustDock gagal start. Menjalankan proxy otomatis memerlukan Docker Engine lokal dengan dukungan host networking Linux. Fitur ini tidak memasang service systemd dan tidak menjamin pemulihan aplikasi setelah reboot VPS.

### Caddy manual

Untuk platform lain atau jika ingin mengelola Caddy sendiri, gunakan instance khusus RustDock, bukan instance yang sudah melayani konfigurasi lain. Instal Caddy secara terpisah dan jalankan sebagai user yang sama dengan daemon RustDock. Siapkan direktori state privat dan konfigurasi bootstrap JSON:

```sh
mkdir -p "$HOME/.local/share/rustdock"
chmod 700 "$HOME/.local/share/rustdock"
printf '{"admin":{"listen":"unix/%s/.local/share/rustdock/caddy-admin.sock"}}\n' "$HOME" > "$HOME/.local/share/rustdock/caddy-bootstrap.json"
caddy run --config "$HOME/.local/share/rustdock/caddy-bootstrap.json"
```

Contoh tersebut menjalankan Caddy di foreground. Untuk penggunaan permanen, administrator perlu mengatur service OS khusus dengan user, direktori HOME, dan izin yang sesuai. Caddy memerlukan izin bind port 80/443; pada Linux hal ini biasanya diatur melalui service dan `CAP_NET_BIND_SERVICE`. Jangan menjalankan daemon RustDock sebagai root hanya untuk membuka port.

Admin API pada Unix socket dapat mengubah seluruh konfigurasi Caddy. Direktori dan socket harus privat; jangan mengeksposnya ke jaringan. RustDock menyimpan state dan data Caddy di `$HOME/.local/share/rustdock`. `RUSTDOCK_STATE_DIR` dapat memilih direktori state absolut lain, dan `RUSTDOCK_CADDY_ADMIN_SOCKET` memilih path socket absolut lain; parent socket harus privat dan dimiliki user yang sama. Gunakan environment yang sama saat menjalankan daemon dan menyiapkan Caddy. Backup direktori state secara aman karena berisi private key sertifikat.


DNS domain harus mengarah ke VPS, port 80 dan 443 TCP harus tersedia dan dapat diakses, serta Caddy harus dapat mengakses CA. Jika ada record IPv6, pastikan juga dapat dijangkau. Domain wildcard belum didukung. Periksa konfigurasi melalui `rustdock route status <app>`. Route diterima Caddy **tidak menjamin sertifikat sudah diterbitkan atau HTTPS sudah dapat diakses**; periksa log Caddy untuk masalah DNS, firewall, atau sertifikat.

Satu domain hanya boleh dimiliki satu aplikasi. `stop` dan `restart` mempertahankan route; `remove` melepaskannya. Jika deployment berhasil tetapi update route gagal, container baru bisa tetap berjalan. Route sebelumnya tetap dipertahankan bila perubahan ditolak.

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

`stop` menghentikan container tanpa menghapusnya; `restart` juga dapat menjalankan container yang sudah berhenti. `remove` menolak container yang masih berjalan: hentikan dahulu. Penghapusan juga menghapus container cadangan rollback, tetapi tidak menghapus image atau volume. **Data di writable layer container yang dihapus akan hilang**. Command ini menerima `--runtime-dir PATH` untuk memilih daemon.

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
