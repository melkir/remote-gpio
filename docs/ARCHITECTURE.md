# Architecture

`somfy` is a single Rust binary that drives Somfy RTS blinds from a Raspberry Pi through a CC1101 radio. It exposes them through a web UI, an HTTP/SSE/WebSocket API, native HomeKit, and a small operator CLI.

## System Context

```mermaid
flowchart LR
  user["Browser / PWA"] -->|"HTTP · SSE · WS"| somfy["somfy binary"]
  api["API clients · somfy remote"] -->|"HTTP · WS"| somfy
  home["Apple Home"] -->|"HAP TCP :5010"| somfy

  somfy -->|"SPI config + GDO0 waveform via pigpiod"| cc1101["CC1101 @ 433.42 MHz"]
  cc1101 -->|"RTS frames"| motors["Somfy RTS motors"]

  somfy -->|"systemd unit · config · state"| host["Raspberry Pi host"]
```

## Control Plane

```mermaid
flowchart TB
  pwa["Preact PWA"] --> axum
  rest["HTTP / WS clients"] --> axum
  remote["somfy remote"] --> axum
  hk["Apple Home"] --> hap

  axum["axum server (server.rs)"] -->|"model::Request"| blinds
  hap["HAP server (hap/)"] -->|"move_to"| blinds

  blinds["blinds::Blinds<br/>mutex · positions · timed moves"] -->|"send(channel, button)"| tx["rts::Transmitter<br/>rolling codes"]
  tx --> radio{"Radio"}
  radio -->|"driver = fake"| log["log frame"]
  radio -->|"driver = rts"| hw["CC1101 + pigpiod"]

  blinds -. "Snapshot watch" .-> axum
  blinds -. "Snapshot watch" .-> hap
```

| Module          | Role                                                                                                   |
| --------------- | ------------------------------------------------------------------------------------------------------ |
| `src/model.rs`  | `Channel` (`L1`–`L4`, `ALL`), `Percent` (0–100), `Button`, and the wire/CLI `Request` enum.            |
| `src/blinds.rs` | `Blinds`, the one controller: selection, estimated positions, timed partial moves, `positions.json`.   |
| `src/rts.rs`    | Frame encoding, waveform, rolling codes (`rts.json`), and the `Transmitter` with its `Radio`.          |
| `src/server.rs` | HTTP API and embedded PWA on `127.0.0.1:5002`.                                                         |
| `src/hap/`      | Native HomeKit bridge on port `5010` ([HAP.md](HAP.md)).                                               |
| `src/config.rs` | `/etc/somfy/config.toml`, state directory, atomic writes.                                              |
| `src/ops.rs`    | `install`, `upgrade`, `homekit`, and the `remote` HTTP client.                                         |

## Drivers

There is no driver abstraction. `rts::Transmitter` always owns the rolling codes; the `driver` key only picks its `Radio`:

| `driver` | Effect                                                                                        |
| -------- | --------------------------------------------------------------------------------------------- |
| `rts`    | Configures the CC1101 over spidev and clocks frames out through pigpiod. Default on Linux ARM. |
| `fake`   | Logs each frame; nothing is transmitted. Rolling codes still advance in `rts.json`. Default elsewhere. |

Unknown top-level config keys are ignored, so older configs with `[gpio]` / `[telis]` tables still load; `driver = "telis"` no longer parses.

## Wire API

`POST /command`, WebSocket text frames, and `somfy remote` share one serde-tagged enum, `model::Request` (`deny_unknown_fields`):

| `command`            | `channel` (`L1`–`L4`, `ALL`)                                   | `value`           |
| -------------------- | -------------------------------------------------------------- | ----------------- |
| `up`, `down`, `stop` | Optional; omitted means the current selection.                 | —                 |
| `select`             | Optional; omitted advances to the next channel.                | —                 |
| `prog`, `prog_long`  | Required.                                                      | —                 |
| `target`             | Optional, as for `up`.                                         | `0`–`100`, required |

Example: `{"command":"target","channel":"L2","value":50}`, or from the CLI `somfy remote target 50 L2`, `somfy remote prog-long L3`. `somfy remote status` prints the selection and `somfy remote watch` follows it.

| Route           | Behavior                                                                                                                  |
| --------------- | ------------------------------------------------------------------------------------------------------------------------- |
| `POST /command` | `200` on success, `500` with the error text when the radio fails. Malformed bodies are rejected by axum's `Json` extractor (e.g. `422` for an unknown command, a missing channel on `prog`, or `value` > 100). |
| `GET /health`   | Passive controller snapshot with readiness, transmission history, storage status and uncertain channels. See [operator notes](../README.md#health-and-recovery). |
| `GET /channel`  | Selected channel as plain text.                                                                                           |
| `GET /events`   | SSE `selection` events: the current channel on connect, then each change.                                                 |
| `GET /ws`       | Pushes the selected channel as text; processes `Request` JSON frames in order per connection. Invalid or failed commands send best-effort errors via a bounded queue, formatted as `{"error":"…"}` to the sender. Pings every 30 s. A browser `Origin` that does not match `Host` gets 403; a reverse proxy must keep the original `Host`. |
| fallback        | Embedded PWA (`app/dist`, via rust-embed). In development, use the Vite dev server on port 5173, which proxies the API.   |

## Controller

`blinds::Blinds` is the only path to the radio:

- **Serialization.** A `tokio::sync::Mutex` is held for the whole of every press, move, and timed-move completion, so commands never interleave. Radio I/O runs in `spawn_blocking`.
- **State.** One `watch::Sender<Snapshot>` holds controller health, `selected: Channel` and `[Position { current, target }; 4]`. SSE/WS derive selection changes from it; each HAP connection diffs snapshots for events. Motion state (opening / closing / stopped) is derived from `target` vs `current`, never stored.
- **Selection** is UI state only: it is not persisted and starts at `L1`.
- **Positions** are estimates; there are no sensors. Every movement is a timed move from the current estimate: `up` and `down` run toward 100 / 0 for the full remaining travel time, and `target` runs toward its value, then sends `stop` after the proportional travel time from [timed positioning](HARDWARE.md#timed-positioning). `stop` freezes the estimate, interpolated along the move in flight. Each blind's move starts from where it is when its own frame has gone out, and a timed stop that fails before transmission leaves the motor heading to its limit. If either transmission attempt may have reached the motor and the retry fails, the controller cancels stale timers and marks the position uncertain. It rejects partial targets for that channel until a complete open or close. Endpoint targets (0/100) send no `stop`. When all four blinds head the same way, one `ALL` frame starts them, and when all four started via `ALL` and reach interior targets together, one `ALL` `stop` halts them. RTS motors at rest treat `stop` as "go to my position", so timed moves never send it to a resting blind. A manual Stop does go out, and marks each blind that was at rest uncertain, because the controller does not know where "my" is.
- A manual Stop received during or within 500 ms after a successful timed stop for all addressed blinds is coalesced to avoid triggering the “my” preset. A new direction resets this guard.
- **Timed moves** are tasks in a `JoinSet`, with a per-blind `AbortHandle`. An `up` / `down` / `stop` press on a blind cancels its timed move; a new target replaces it.
- **Persistence.** Whenever a `current` value changes, `positions.json` is rewritten. `prog` / `prog_long` do not touch positions.

```mermaid
sequenceDiagram
  participant C as Client (HTTP / WS / HAP)
  participant B as Blinds
  participant T as Transmitter
  participant W as Snapshot watch

  C->>B: target 50 on L2
  B->>B: save L2 as uncertain in positions.json
  B->>T: Down on L2
  B->>W: L2 target = 50 (closing)
  B-->>C: OK
  Note over B: timed task sleeps travel(100 → 50)
  B->>T: Stop on L2
  B->>W: L2 current = target = 50 (stopped)
  B->>B: save positions.json
```

On SIGINT/SIGTERM, `serve` stops accepting commands other than `stop` and waits up to 60 s for timed moves so their final `stop` goes out and the result is saved; a second signal exits immediately. Moves still running when it exits are recorded at the end stop they were heading for, since the motor runs on without its `stop`. After an abrupt exit the motor may have continued or lost power. The controller retains its last estimate and marks the affected channel uncertain. A full uninterrupted trip to an end stop clears the flag, even if the saved estimate already matched that endpoint.

## Persistence

State lives in `$STATE_DIRECTORY` (systemd `StateDirectory=somfy`), else `SOMFY_STATE_DIR`, else `/var/lib/somfy` (release) or `./hap-state` (debug). Files are written mode `0600` via fsynced temp file + rename.

| File             | Owner         | Contents                                                                     |
| ---------------- | ------------- | ---------------------------------------------------------------------------- |
| `rts.json`       | `rts.rs`      | Per-channel remote ID and rolling-code reserve ([RTS_DRIVER.md](RTS_DRIVER.md#rolling-codes)). |
| `positions.json` | `positions.rs` | Estimate and recovery flag per HomeKit aid, e.g. `"2": {"position": 75, "uncertain": true}`. |
| `hap.json`       | `hap/state.rs`| HomeKit identity and pairings ([HAP.md](HAP.md#persistent-state)).           |

Before transmitting a direction, the controller atomically saves all four estimates with `uncertain` set for each active, newly requested or previously uncertain blind. On completion it saves the updated position and flag together. Startup never sends a command. Missing files are normal on first use. Invalid entries, including the previous numeric format, default to 100% and remain uncertain until a full trip to an end stop.

## Deployment

The release artifact is one binary with the PWA embedded and git SHA / build date in `--version`. Operator commands:

- `somfy install [--user]` (root, idempotent): writes a default config if missing; when `driver = "rts"`, installs pigpio if needed and configures it loopback-only (`pigpiod -l`); renders `/etc/systemd/system/somfy.service` (service user: `--user`, else the installed unit's `User=`, else `$SUDO_USER`); chowns the state directory to the service user; enables and restarts the service. Re-run it after editing `/etc/somfy/config.toml`.
- `somfy check`: loads the config and exits non-zero if it is invalid.
- `somfy upgrade [--nightly]` (root): downloads the latest release, verifies it against `SHA256SUMS`, runs its `check` against the current config, renames it over `/usr/local/bin/somfy`, then runs the new binary's `install` (so its own unit template applies), which restarts. If `/health` does not answer 200 within 75 s, it restores the previous binary (kept as `/usr/local/bin/.somfy.previous`), runs that binary's `install`, and exits non-zero.
- `somfy homekit [--reset]`: see [HAP.md](HAP.md#pairing).

Restarts and logs go through `systemctl` / `journalctl -u somfy` directly. The unit (`assets/somfy.service.tmpl`) runs as the service user with `ProtectSystem=strict`, no capabilities, and `DevicePolicy=closed` allowing only the configured SPI device; GPIO is driven by pigpiod, not by `somfy`.

## Architectural Decisions

| Decision                       | Why                                                                                        | Tradeoff                                                               |
| ------------------------------ | ------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------- |
| One controller, one mutex      | Presses, timed stops, and selection changes can never interleave on the radio.             | A slow transmit delays every other client.                             |
| One `watch<Snapshot>`          | Every observer (SSE, WS, each HAP connection) derives what it needs from the same state.   | Observers see the latest state, not every intermediate one.            |
| Derived motion state           | Opening/closing/stopped cannot drift from positions.                                       | —                                                                      |
| Runtime `fake` radio           | Develop and test the full stack without hardware, with real rolling-code bookkeeping.      | —                                                                      |
| RTS write-ahead rolling codes  | No code is ever replayed after a crash.                                                    | A crash can burn up to 16 unused codes per channel.                    |
| pigpiod for RTS timing         | 640 µs Manchester half-symbols need DMA timing outside the async runtime.                  | A local pigpiod daemon, locked to loopback because it is unauthenticated. |
| Native HAP server              | No Homebridge or Node on the appliance.                                                    | The repo owns HAP protocol, crypto, and pairing.                       |
| Estimated positions            | Useful state for HomeKit and the UI without encoders.                                      | Positions are timing estimates.                                        |
| Single self-managing binary    | Install and upgrade ship in the CLI.                                                       | systemd and pigpiod setup live in this repo.                           |

## Related Docs

- [HARDWARE.md](HARDWARE.md): CC1101 wiring, pairing, blind timings.
- [RTS_DRIVER.md](RTS_DRIVER.md): RTS frames, waveform, rolling codes, pigpiod, CC1101 registers.
- [HAP.md](HAP.md): HomeKit pairing, identity, sessions, events.
