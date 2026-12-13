# `inst`

A fast internet and LAN/VPN speed test written in Rust, split into a reusable async core library (`inst-core`) and a unified terminal binary (`inst`) that switches between an interactive TUI, headless CLI, and built-in server via flags.

## Features

- **Unified TUI & CLI**: launches a live Ratatui dashboard on interactive terminals, or runs headless (`--run`, `--json`, or when piped).
- **Accurate Throughput**: multi-stream HTTP/1.1 keep-alive transfers with TCP slow-start warmup trimming and ACK-credited adaptive upload chunks (prevents OS send-buffer inflation).
- **Bufferbloat & Probe Loss**: measures unloaded latency alongside concurrent loaded latency on an isolated socket, reporting min/median/p95/jitter, probe loss `%`, and a Waveform-style **Bufferbloat Grade (`A+`–`F`)**.
- **Self-Hosted LAN/VPN Server (`--serve`)**: lightweight HTTP/1.1 server with optional **TLS 1.3** (`rustls` + `aws-lc-rs`), constant-time **Bearer token authentication**, and aggregate **artificial bandwidth throttling**.
- **Saved Profiles**: store each profile as a standalone `.json` file (managed under `~/.config/inst/profiles/` or any path on disk) with a `profiles.json` index for named entries and your default profile, editable from CLI or inside the TUI.
- **Public Default**: uses Cloudflare (`speed.cloudflare.com`) out of the box with no API key required.

## Workspace Layout

```text
├── Cargo.toml                 # Workspace root & shared dependencies
└── crates/
    ├── inst-core/             # UI-free async speed test library & built-in server
    │   ├── src/
    │   │   ├── lib.rs         # Public API facade
    │   │   ├── engine.rs      # Multi-stream measurement runner & cancellation
    │   │   ├── metrics.rs     # Latency, jitter, probe loss, bufferbloat grade, throughput
    │   │   ├── cloudflare.rs  # Cloudflare endpoints & header metadata parsing
    │   │   ├── profiles.rs    # Standalone profile JSON files & profiles.json index
    │   │   ├── server.rs      # Built-in HTTP/1.1 + TLS 1.3 + Bearer auth server
    │   │   ├── throttle.rs    # Virtual-clock byte-rate limiter
    │   │   ├── types.rs       # Strong domain types (BitRate, RateLimit, ByteSize, ...)
    │   │   └── error.rs       # Typed InstError
    │   └── tests/
    │       └── engine_integration.rs
    └── inst/                  # Unified CLI + TUI + --serve binary
        └── src/
            ├── main.rs        # CLI flags, plain output, --serve entry point
            └── tui/           # Ratatui state & dashboard rendering
```

## Build & Install

Requires Rust 1.85+ (edition 2024) and `cc`/`cmake` (for `aws-lc-rs`).

```bash
# Run directly from the workspace
cargo run --release --bin inst

# Or install `inst` into ~/.cargo/bin
cargo install --path crates/inst
```

## Usage

### Interactive TUI (default on terminals)

```bash
inst            # opens TUI automatically on a TTY
inst --tui      # force TUI explicitly
```

**TUI Controls**: `r` run/re-run · `c` cancel active run · `o` open options (`[p]` switch profile, `[s]` save profile, `[d]` set default, `[x]` delete profile) · `u` toggle `Mbps` / `MB/s` · `q` / `Esc` / `Ctrl-C` quit.

### Plain CLI & Scripting

```bash
# Run once directly without TUI
inst --run            # alias: --no-tui

# Machine-readable JSON output
inst --json

# Common options
inst --run --unit mbytes --streams 6 --duration 10
inst --run --ping-only --pings 20
inst --run --no-upload --ipv4
inst --run --limit 50mbps
inst --run --download-limit 100mbps --upload-limit 20mbps
```

### Artificial Throttling (Client & Server)

Both client runs and `--serve` accept `--limit <RATE>`, `--download-limit <RATE>`, and `--upload-limit <RATE>` (supports `bps`, `kbps`/`k`, `mbps`/`m`, `gbps`/`g`, `KB/s`, `MB/s`, `GB/s`, or a bare number as `Mbps`):

```bash
# Client-side cap (also configurable in TUI Options and saved in profiles)
inst --run --download-limit 25mbps --upload-limit 10MB/s

# Server-side aggregate cap across all client streams
inst --serve 0.0.0.0:8080 --limit 50mbps
inst --serve 0.0.0.0:8080 --download-limit 100mbps --upload-limit 20mbps
```

### Profiles

Each profile is a versioned (`"version": 1`) standalone `.json` file (secrets like `auth_token` are intentionally never written to profiles; keep passing tokens via `INST_AUTH_TOKEN` or `--auth-token`). A lightweight versioned `$XDG_CONFIG_HOME/inst/profiles.json` (or `~/.config/inst/profiles.json`) tracks named profile paths and the optional `default` (either a name or a direct `.json` path).

Option precedence: **built-in defaults → default profile (or `--profile`) → explicit CLI flags**.

```bash
# Save a named profile (writes ~/.config/inst/profiles/office-lan.json) and set as default
inst --save-profile office-lan --url https://192.168.1.10:8443 --ca-cert cert.pem --streams 6 --set-default

# Save or load a standalone profile anywhere on disk
inst --save-profile ./vpn.json --duration 5 --unit mbytes
inst --profile ./vpn.json --run

# Manage profiles
inst --list-profiles
inst --profile office-lan --set-default
inst --no-profile --run              # ignore default profile for one run
inst --clear-default
inst --delete-profile office-lan
```

### Self-Hosted LAN / VPN Server (`--serve`)

Plain HTTP on a trusted LAN:

```bash
# Server (defaults to 0.0.0.0:8080)
inst --serve 0.0.0.0:8080 --label Office-LAN

# Client
inst --url http://<server-ip>:8080
```

With **TLS 1.3** and **Bearer token auth**:

```bash
# Generate a self-signed leaf certificate (note: CA:FALSE + SAN required by rustls-webpki)
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -keyout key.pem -out cert.pem -days 365 \
  -subj "/CN=speedtest.local" \
  -addext "basicConstraints=critical,CA:FALSE" \
  -addext "subjectAltName=DNS:speedtest.local,IP:192.168.1.10"

# Start server (TLS 1.3 only; /__down and /__up require Bearer auth; /health stays public)
INST_AUTH_TOKEN="replace-with-strong-secret" \
  inst --serve 0.0.0.0:8443 --label Home-VPN --tls-cert cert.pem --tls-key key.pem

# Run client with CA/cert verification
INST_AUTH_TOKEN="replace-with-strong-secret" \
  inst --url https://192.168.1.10:8443 --ca-cert cert.pem
```

> **Security note**: `INST_AUTH_TOKEN` is only read automatically for `--serve` or non-default `--url` targets, so an exported token is never sent to `speed.cloudflare.com`. Use `--insecure` only for throwaway local tests without `--ca-cert`.

## Metrics & Bufferbloat Grading

| Metric | How it is measured |
| --- | --- |
| **Unloaded latency** | Sequential lightweight HTTP probes on a warmed keep-alive connection (`min`, `median`, `p95`, consecutive-sample `jitter`, and `loss %`). |
| **Download** | `N` concurrent HTTP/1.1 streaming `GET /__down` requests using adaptive `256 KB`–`4 MB` chunks; initial warmup window discarded to exclude TCP slow-start. |
| **Upload** | `N` concurrent HTTP/1.1 `POST /__up` requests using adaptive `64 KB`–`4 MB` chunks credited only after HTTP `200 OK` (no kernel send-buffer inflation). |
| **Loaded latency** | Periodic probes on a dedicated HTTP client isolated from bulk transfer sockets (4s max per-probe timeout so severe stalls register as loss). |
| **Bufferbloat grade** | Worst added median latency (`loaded - unloaded`) across download/upload: **A+** `<5ms`, **A** `<30ms`, **B** `<60ms`, **C** `<200ms`, **D** `<400ms`, **F** `>=400ms`. |

## Using `inst-core` as a Library

```rust
use inst_core::{Config, Unit, run};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> inst_core::Result<()> {
    let result = run(&Config::default(), None, CancellationToken::new()).await?;
    if let Some(dl) = &result.download {
        println!("Download: {} ({})", dl.rate.format(Unit::Mbps), dl.bytes);
    }
    if let Some(bloat) = &result.bufferbloat {
        println!("Bufferbloat: {} ({})", bloat.grade, bloat.grade.summary());
    }
    Ok(())
}
```

## Development

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --open
```

## License

Licensed under [MIT License](LICENSE).
