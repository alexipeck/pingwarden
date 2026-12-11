# Pingwarden

[![build](https://github.com/alexipeck/pingwarden/actions/workflows/docker.yml/badge.svg)](https://github.com/alexipeck/pingwarden/actions/workflows/docker.yml)
[![image](https://img.shields.io/badge/image-ghcr.io%2Falexipeck%2Fpingwarden-blue)](https://github.com/alexipeck/pingwarden/pkgs/container/pingwarden)
[![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-green)](#license)

**Know exactly when your internet went down, and for how long.**

Pingwarden is a small self-hosted monitor for your internet connection. It probes a few public DNS resolvers at a fixed interval and records every outage, plus latency and packet loss for each target. A built-in web UI shows your uptime, an outage log and graphs for any period. It is built for Unraid but runs anywhere Docker does.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshot-dark.png">
  <img alt="Pingwarden's web UI: uptime tiles, a connectivity timeline with one 30-second outage and a period that was not monitored, latency and packet-loss charts, per-target statistics and the outage log" src="docs/screenshot-light.png">
</picture>

- **Catches short drops.** Check as often as every second, or as rarely as once an hour.
- **Honest uptime.** If the server or container was off, that time is shown as *not monitored* and left out of the uptime figure. It is never counted as downtime.
- **Works while the internet is down.** The UI and its charting library are inside the image; nothing loads from a CDN.
- **Graphs for any period:** 15 minutes, 1 hour, 6 hours, 24 hours, 7/30/90 days, 1 year, or a custom range. Drag across a chart to zoom in.
- **Outage log with CSV export,** showing when each outage started and how long it lasted.
- **Tiny and self-contained.** One static Rust binary of about 3 MB, with SQLite built in, in an otherwise empty image: no shell, no libc, no package manager. No accounts, no telemetry.
- **Unprivileged.** It runs as `99:100` by default and needs no extra capabilities or `--privileged`.

## Install

### Unraid

Install **Pingwarden** from the *Apps* tab (Community Applications). The defaults work as they are: click *Apply*, then open the WebUI from the Docker tab.

Before the listing is available, you can add the template by hand. On the server, run:

```bash
wget -O /boot/config/plugins/dockerMan/templates-user/my-Pingwarden.xml \
  https://raw.githubusercontent.com/alexipeck/pingwarden/main/unraid/pingwarden.xml
```

Then go to *Docker → Add Container*, pick **Pingwarden** from the *Template* list and click *Apply*.

### Docker

```bash
docker run -d --name pingwarden \
  --restart unless-stopped \
  -p 7717:7717 \
  -v /path/to/pingwarden:/data \
  ghcr.io/alexipeck/pingwarden:latest
```

Then open `http://<host>:7717/`.

### Docker Compose

```yaml
services:
  pingwarden:
    image: ghcr.io/alexipeck/pingwarden:latest
    container_name: pingwarden
    restart: unless-stopped
    ports:
      - "7717:7717"
    volumes:
      - ./pingwarden:/data
    environment:
      CHECK_INTERVAL: "5"
```

Images are published for `linux/amd64`. Tags: `latest` (newest release), `X.Y.Z` and `X.Y` (a specific release), and `edge` (the current `main` branch).

## Configuration

Every setting is an environment variable. On Unraid they are all in the template; the less common ones are under *Show more settings*.

| Variable | Default | Description |
|---|---|---|
| `CHECK_INTERVAL` | `5` | Time between check rounds, from 1 second to 1 hour. Plain numbers are seconds; `90s`, `2m` and `1h` also work. |
| `TARGETS_IPV4` | `1.1.1.1,8.8.8.8,9.9.9.9` | Comma-separated IP addresses (not hostnames). Optional labels: `Name=address`, e.g. `Cloudflare=1.1.1.1`. An empty value disables IPv4. |
| `TARGETS_IPV6` | `2606:4700:4700::1111,2001:4860:4860::8888,2620:fe::fe` | Same format as `TARGETS_IPV4`. An empty value disables IPv6. |
| `CHECK_METHOD` | `icmp` | `icmp` pings each target. `dns` sends a `. NS` query to each target on UDP port 53 and counts any reply as success. |
| `CHECK_TIMEOUT` | `2` | Seconds to wait for each reply. Capped at 90% of the interval. |
| `UP_THRESHOLD` | `1` | How many targets must reply for the connection to count as online. |
| `RAW_RETENTION_DAYS` | `7` | Days to keep every individual check. Older data is kept as 1-minute summaries. |
| `HISTORY_RETENTION_DAYS` | `0` | Days to keep the 1-minute summaries and the outage log. `0` keeps them forever. |
| `PORT` | `7717` | Port the web server listens on inside the container. Only change it with host networking; otherwise change the published port. |
| `PUID` / `PGID` | `99` / `100` | User and group the process runs as, and that own `/data`. |
| `LOG_LEVEL` | `info` | `debug`, `info`, `warn` or `error`. |

All data is in one SQLite file, `/data/pingwarden.db`. With 6 targets, raw data takes about 12 MB per day at a 1 s interval, or 2.5 MB per day at 5 s. Long-term history takes about 9 MB per month.

## How status and uptime are calculated

Each **check round** probes every target at the same moment. The round's result applies to the whole interval that follows it:

| Round result | Status | Counts as |
|---|---|---|
| Every target replied | **Up** | up |
| At least `UP_THRESHOLD` targets replied (default 1), but not all | **Partial loss** | up |
| Fewer than `UP_THRESHOLD` targets replied | **Down** | down |
| No round ran (container or host off, or the process was paused) | **Not monitored** | excluded |

**Uptime = up / (up + down).** Time that was not monitored appears in grey on the timeline and in its own tile, but it does not affect the percentage. IPv4 and IPv6 uptime are calculated the same way, each from its own targets.

**Outages** are runs of consecutive *down* rounds. If monitoring stopped during an outage, the outage is marked *end unknown*. If the connection was already down when monitoring started, it is marked *already down when monitoring started*.

A target is skipped for a round, rather than counted as failed, when the container has no route for its address family. That is the usual case for IPv6 on Docker's default bridge network. A machine without IPv6 therefore never reports an IPv6 outage; its IPv6 uptime simply shows *n/a*.

## Networking

### ICMP permissions

The process starts as root only long enough to open its ICMP sockets and `chown /data`, then drops to `PUID:PGID`. On a bridge network it uses unprivileged ping sockets, which Docker enables inside containers. With host networking it falls back to raw sockets, using Docker's default `NET_RAW` capability. No extra flags are needed. If ICMP cannot be used at all, set `CHECK_METHOD=dns`.

### IPv6

Docker's default `bridge` network usually has no IPv6, so the IPv6 targets are skipped. To monitor IPv6, use one of these:
- **Host** networking. The UI is then on port `7717` of the host, or whatever `PORT` is set to.
- A network with IPv6 enabled. On Unraid that is a custom network such as `br0`, with IPv6 turned on in *Settings → Docker*.

### Security

The UI is read-only and has no authentication. Keep it on your LAN, or put it behind a reverse proxy that adds authentication. All UI requests use relative URLs, so it also works under a sub-path.

## Troubleshooting

- **IPv6 shows *n/a* or *no route*.** The container has no IPv6 connectivity; see [IPv6](#ipv6). This is not counted as an outage.
- **Every target fails although the internet works.** Something between the server and the internet is dropping ping. Set `CHECK_METHOD=dns`.
- **The container stops with an `open database` error.** `PUID:PGID` cannot write to the folder mounted at `/data`. At start-up Pingwarden hands that folder to `PUID:PGID`; this fails on some network shares and read-only mounts. Point `/data` at a local folder, or set `PUID`/`PGID` to the folder's owner.
- **Times look wrong.** The UI shows times in your browser's time zone; the server stores UTC.
- **More detail.** Set `LOG_LEVEL=debug` and read the container log.

## API

The UI is built on a small read-only JSON API. All times are Unix milliseconds. Responses are gzip-compressed when the client accepts it.

- `GET /api/status`: the current status and the result of the latest round
- `GET /api/summary?from=&to=`: uptime, downtime, outage count and per-target statistics
- `GET /api/series?from=&to=&points=`: bucketed timeline, latency and loss
- `GET /api/outages?from=&to=[&format=csv]`
- `GET /healthz`: used by the image's `HEALTHCHECK`. It fails only if the check loop stalls, not when the internet is down.

## Building from source

Pingwarden is written in Rust. It uses `hyper` for HTTP, `tokio` for async I/O and `rusqlite` with bundled SQLite for storage. The web UI is plain JavaScript and [uPlot](https://github.com/leeoniya/uPlot), embedded into the binary at compile time.

Run the checks:

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo deny check licenses
```

Fill a database with 3 days of synthetic history, then run against it at http://localhost:7717:

```bash
PW_SEED_DIR=/tmp/pw cargo test seed_demo -- --ignored
DATA_DIR=/tmp/pw PUID=0 cargo run --release
```

### Building the image

The Dockerfile does not compile anything; it copies a static binary into an empty image. Build the binary first. This needs the musl target and a musl C compiler for SQLite (`musl` on Arch, `musl-tools` on Debian and Ubuntu):

```bash
rustup target add x86_64-unknown-linux-musl
CC_x86_64_unknown_linux_musl=musl-gcc cargo build --release --locked --target x86_64-unknown-linux-musl
docker build -t pingwarden .
```

### Deploying a local build to Unraid

`deploy/deploy.sh root@your-server` builds and installs a local build over SSH, without a registry. It runs the tests, builds the static binary, and packages it with the Dockerfile, template and an installer (`deploy/make-kit.sh` does just this part). It then copies the package to the server and runs `install-on-unraid.sh` there.

On the server nothing is compiled. The installer wraps the binary in an image and installs the user template `my-Pingwarden.xml`. It then creates the container through Unraid's own `rebuild_container`, so Auto Start, Edit and the WebUI link work as for any template. On later runs it only changes the template's image, so settings edited in the Docker tab are kept.

## Support

Report bugs and ask questions in [GitHub issues](https://github.com/alexipeck/pingwarden/issues).

## License

Pingwarden is dual-licensed under **MIT OR Apache-2.0**: you may use it under either licence. See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE).

CI checks with `cargo deny` (see `deny.toml`) that every dependency compiled into the binary carries a permissive licence. Bundled third-party code:
- SQLite: public domain
- uPlot: MIT (`web/vendor/uPlot.LICENSE`)
- musl libc, statically linked: MIT

The image ships Pingwarden's licence texts in `/licenses`.
