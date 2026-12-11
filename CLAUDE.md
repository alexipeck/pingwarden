# Pingwarden — project notes for Claude

Internet-outage tracker, shipped as a Docker container for Unraid (goal: Community Applications listing).

## Decisions already made (don't re-litigate)
- **Name:** Pingwarden (chosen 2026-12-05; formerly "Linkwatch"). Image/crate/binary: `pingwarden`.
- **Language:** Rust (owner's requirement). The original Go prototype was replaced; no Go remains.
- **License:** MIT OR Apache-2.0 (owner wants the most permissive option). `deny.toml` + CI enforce permissive-only dependencies.
- **HTTP:** plain `hyper` with a hand-written router in `src/server.rs`. Axum was dropped back when GPL-2.0 compatibility mattered; that constraint is gone, but the hyper code works and is tested, so keep it unless there's a reason.
- **Storage:** SQLite via `rusqlite` (bundled). One file: `/data/pingwarden.db`, WAL mode.
- **API format:** JSON, gzip-compressed when the client accepts it. The owner asked about this and accepted it.
- **Image and build (owner's choice, revised 2026-12-08):** the binary is compiled on the owner's Arch desktop as a **static `x86_64-unknown-linux-musl`** executable, **never on the NAS**, and runs in a `scratch` image (a few MB). An `archlinux:base` image was tried on 2026-12-05 (404 MB, glibc coupling to the build host) and dropped in favour of small. The Dockerfile only COPYs a prebuilt `target/x86_64-unknown-linux-musl/release/pingwarden` to `/pingwarden`. Building needs `rustup target add x86_64-unknown-linux-musl` and Arch's `musl` package (`musl-gcc`, for the bundled SQLite); `make-kit.sh` sets `CC_x86_64_unknown_linux_musl=musl-gcc` and refuses a non-static binary. No arm64 image (Unraid is x86_64).
- **Default port:** 7717 (picked at random above 1000, as requested).
- **Uptime semantics:** time when the host or container was down is *unknown* and excluded: uptime = up / (up + down). A target with no route for its address family (e.g. IPv6 on Docker's bridge) is skipped, not counted as down.

## Layout
- `src/config.rs`: env-var config (`CHECK_INTERVAL`, `TARGETS_IPV4/6`, …). An empty target list disables that family.
- `src/probe.rs`: ICMP via unprivileged ping sockets, falling back to raw sockets; a DNS probe as an alternative.
- `src/monitor.rs`: wall-clock-aligned rounds, gap detection, and the live status.
- `src/store.rs`: schema, writes, rollups, retention, plus unit tests and the `seed_demo` test.
- `src/server.rs`: embedded web UI (`web/`) and the API.
- `src/main.rs`: privileged setup, then drops to PUID:PGID (99:100).
- `unraid/pingwarden.xml` and `unraid/pingwarden.png`: the CA template and icon.
- `deploy/`: `deploy.sh [user@host]` (test, build, ship and install: the normal path), `make-kit.sh` (builds the binary and packages `dist/pingwarden-deploy-<ver>.tar.gz`) and `install-on-unraid.sh` (runs on the NAS: wraps the binary in the image, installs the template, runs `rebuild_container`, cleans up).
- `.github/workflows/docker.yml`: fmt, clippy, test and cargo-deny, then a static musl `cargo build --release` and an amd64 `scratch` image pushed to GHCR.

## Commands
```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo deny check licenses
PW_SEED_DIR=/tmp/pw cargo test seed_demo -- --ignored   # 3 days of demo data
DATA_DIR=/tmp/pw PUID=0 cargo run --release            # http://localhost:7717
deploy/deploy.sh                                        # build here, install on an Unraid host (default root@nas)
```

## Status (2026-12-09)
- Everything builds and the tests, clippy and cargo-deny all pass. The container was verified in Docker: unprivileged and raw ICMP, the DNS method, privilege drop, stop/start counted as unknown, a 6 s firewall outage measured exactly, healthcheck, and gzip. It runs on the owner's Unraid server (template-managed, Auto Start on).
- The owner's deployment details and private notes are in `CLAUDE.local.md` (gitignored). Keep host names, IPs and other personal details out of tracked files: this repo is public.
- **Public** at https://github.com/alexipeck/pingwarden. CI publishes `ghcr.io/alexipeck/pingwarden` (public; it inherits the repo's visibility): `edge` from `main`, and `X.Y.Z`, `X.Y` and `latest` from `v*` tags. `v0.1.0` was released 2026-12-09 and CI passed first time.
- To release: bump `version` in `Cargo.toml`, add a `<Changes>` entry in `unraid/pingwarden.xml`, commit, then `git tag -a vX.Y.Z && git push origin vX.Y.Z`.

## Next steps
1. ~~Publish v0.1.0 to GHCR~~ (done 2026-12-09).
2. Owner: open an Unraid forum support thread (Docker Containers section); put its URL in `<Support>` and in the README's Support section.
3. Owner: submit the repo to Community Applications.
4. ~~Add a UI screenshot to the README~~ (done 2026-12-11: `docs/screenshot-{light,dark}.png`, captured from a live instance with headless Chrome).
5. Bump the GitHub Actions to releases that run on Node 24 (CI warns that Node 20 is deprecated).
