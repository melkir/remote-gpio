# RemoteGPIO

Self-hosted Somfy RTS controller for Raspberry Pi with native HomeKit, a Preact PWA, and live SSE/WebSocket sync.

<video src="https://github.com/user-attachments/assets/4dbb72bf-5b67-4a23-8322-f3749d19901c" autoplay loop muted playsinline></video>

The service acts as five virtual RTS remotes (`L1`–`L4`, `ALL`) and transmits through a CC1101 radio; `driver = "fake"` logs frames instead, for local development. The web API, PWA, and HomeKit all go through the same controller.

### Quick Start

```bash
brew install mise
mise install       # toolchain: rust, bun, zig
mise run install   # Rust and frontend dependencies
mise run dev
```

### Install on a Pi

```bash
curl -fsSL https://raw.githubusercontent.com/melkir/remote-gpio/main/install.sh | sudo bash
```

The script downloads the latest stable Pi binary, installs it at `/usr/local/bin/somfy`, writes the systemd unit, and starts the service. The web UI and API listen on `127.0.0.1:5002` (loopback only).

Next steps:

- Configure: edit `/etc/somfy/config.toml` (driver, blind travel times, `homekit = true`), then apply with `sudo somfy install` (idempotent). Wiring and pairing: [docs/HARDWARE.md](docs/HARDWARE.md).
- HomeKit pairing code and QR: `somfy homekit`. See [docs/HAP.md](docs/HAP.md).
- Logs: `journalctl -u somfy -f`.

### Health and recovery

Run `curl -sS http://127.0.0.1:5002/health` on the Pi. This reads controller state without transmitting. HTTP 200 means ready. HTTP 503 indicates shutdown, a failed last transmission or a movement-state write error. Check `journalctl -u somfy` for command duration (`elapsed_ms`) and timed-stop delays (`late_ms`).

- `last_send_ok` starts at `null`. A successful send clears a previous failure. `send_failures` counts failed sends since startup. The motors provide no acknowledgement.
- `uncertain` lists channels whose position estimates may be stale after an interrupted move, invalid state, or a Stop pressed while the blind was at rest (motors take that as "go to my position"). Startup never moves a blind. Partial targets for a listed blind are refused until it finishes a full open or close. Up, Down and Stop remain available. HomeKit still shows the last estimate.
- If `storage_error` is true, check free space and state directory permissions. The controller still attempts commands, but crash recovery may be incomplete until a successful checkpoint.

### Upgrade

The new `positions.json` format resets older numeric estimates to 100% and marks them uncertain. After upgrading, fully open or close each blind once. Radio and HomeKit pairings are unaffected.

```bash
sudo somfy upgrade
```

Pulls the latest stable release (`--nightly` for the moving build), verifies its SHA-256, checks that it runs, swaps the binary, then runs the new binary's `install` to apply its systemd unit and restart the service. If the service is not healthy within 75 s, the previous binary is restored.

### Versioning

- Push to `main` → CI cross-compiles for armv7 and refreshes the moving `nightly` prerelease.
- Tag `vX.Y.Z` → stable release + `SHA256SUMS`.
- `somfy --version` reports the embedded git SHA and build date.

Release from a clean `main`: `mise run release --execute`. The Pi upgrades with `sudo somfy upgrade` (CI never SSHs to the device).

### Documentation

| Doc                                          | Contents                                              |
| -------------------------------------------- | ----------------------------------------------------- |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | System boundaries, runtime flows, drivers, tradeoffs  |
| [docs/HARDWARE.md](docs/HARDWARE.md)         | Wiring, GPIO/RTS setup, pairing, blind timings        |
| [docs/RTS_DRIVER.md](docs/RTS_DRIVER.md)     | RTS frame format, waveform, pigpiod                   |
| [docs/HAP.md](docs/HAP.md)                   | HomeKit protocol and pairing lifecycle                |
| [CLAUDE.md](CLAUDE.md)                       | Contributor/agent conventions                         |
