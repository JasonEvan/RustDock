# RustDock

Fondasi workspace Rust untuk platform infrastruktur dan deployment. Proyek ini baru berupa kerangka; fitur deployment dan pengelolaan infrastruktur belum diimplementasikan.

## Struktur

- `crates/rustdock-cli`, `rustdock-daemon`, `rustdock-tui`: titik masuk CLI, daemon, dan antarmuka terminal.
- `crates/rustdock-core`, `rustdock-config`, `rustdock-events`: fondasi bersama, konfigurasi, dan event.
- `crates/rustdock-deploy`, `rustdock-route`, `rustdock-watch`, `rustdock-vault`: deployment, routing, pemantauan, dan secrets.
- `crates/rustdock-stress`, `rustdock-chaos`, `rustdock-trace`, `rustdock-logs`, `rustdock-clean`: pengujian beban, chaos, tracing, log, dan pembersihan.
- `examples/`, `benchmarks/`, `integration-tests/`, `docs/`, `scripts/`: direktori pendukung yang disiapkan untuk pengembangan berikutnya.

## Pengembangan

Instal Rust melalui [rustup](https://rustup.rs/), lalu jalankan:

```sh
cargo check --workspace
cargo test --workspace
```

## Lisensi

MIT; lihat [LICENSE](LICENSE).
