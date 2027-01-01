# Native HomeKit (HAP) Server

`somfy serve` can run a native HomeKit Accessory Protocol server next to the HTTP API. The Home app talks straight to the Rust binary — no Homebridge, no Node. The code is concrete, with no traits: `src/hap/mod.rs` (accessory database, characteristic reads/writes, events), `state.rs` (identity, setup code, QR, mDNS), `pairing.rs` (TLV8, SRP, pair-setup/verify, `/pairings`), and `server.rs` (HTTP/1.1 + encrypted sessions).

## Enabling HomeKit

HomeKit is **off by default**. Set it in `/etc/somfy/config.toml`, then apply:

```toml
homekit = true
```

```bash
sudo somfy install
```

If the HAP server fails to start, `serve` logs a warning and keeps running without HomeKit.

## Pairing

```bash
somfy homekit
```

prints the paired status, setup code, and setup URI, plus a QR code while unpaired (and a reminder if `homekit` is off). It reads `hap.json` from the state directory, creating it if missing, so run it as the service user, e.g. `sudo -u <service-user> somfy homekit`.

In iOS Home → Add Accessory, scan the QR code. The bridge appears as **Somfy XXXXXX** with four `WindowCovering` tiles.

`somfy homekit --reset` generates a new identity and setup code and drops every pairing. It refuses to run while the service is active, since the running server would save its old identity over the reset:

```bash
sudo systemctl stop somfy
sudo -u <service-user> somfy homekit --reset
sudo systemctl start somfy
```

Pair-setup is refused while the bridge is already paired, and after 100 wrong setup codes until the next reset.

## Wire Layout

- **Port `5010`**, a dedicated TCP listener on all interfaces. It is separate from axum on `127.0.0.1:5002` because after pair-verify the socket switches to HAP's own AEAD framing.
- **mDNS**: `_hap._tcp.local.` via `mdns-sd`, instance `Somfy XXXXXX`. TXT: `id`, `c#`, `s#`, `sf`, `ff=0`, `ci=2` (bridge), `md`, `pv=1.1`, `sh`. The record is announced again when the first pairing is added or the last one removed, so `sf` always tells Home whether the bridge can be added.
- **Accessory database**: bridge (`aid=1`) plus four `WindowCovering` accessories (`aid=2..5`) for `L1`–`L4`. `ALL` is not an accessory.

| iid | Service / characteristic                                  | Perms        |
| --: | --------------------------------------------------------- | ------------ |
|   1 | AccessoryInformation (`3E`)                               |              |
|   2 | Identify (`14`)                                           | `pw`         |
| 3–7 | Manufacturer, Model, Name, Serial, Firmware               | `pr`         |
|   8 | Bridge: ProtocolInformation (`A2`) · Blind: WindowCovering (`8C`) |      |
|   9 | Bridge: Version (`37`) · Blind: CurrentPosition (`6D`)    | `pr` / `pr ev` |
|  10 | TargetPosition (`7C`)                                     | `pr pw ev`   |
|  11 | PositionState (`72`), 0 closing · 1 opening · 2 stopped   | `pr ev`      |

## Persistent State

`hap.json` holds the device ID, setup code and setup ID, Ed25519 long-term secret key, `c#`/`s#`, paired controllers, and the failed-setup counter. It lives in the state directory with mode `0600` and survives upgrades. Blind positions are in `positions.json` ([ARCHITECTURE.md](ARCHITECTURE.md#persistence)).

## Crypto + Protocol

| Concern             | Implementation (`src/hap/`)                                                                                         |
| ------------------- | ------------------------------------------------------------------------------------------------------------------- |
| TLV8                | `pairing.rs`, with fragment reassembly.                                                                             |
| SRP-6a / SHA-512    | In-tree in `pairing.rs`, 3072-bit group (RFC 5054). The upstream `srp` crate ships only the simplified M1 form, which iOS rejects. |
| Pair-Setup (M1–M6)  | `pairing.rs`: SRP proof, then signed Ed25519 exchange; the new controller is stored as admin.                       |
| Pair-Verify (M1–M4) | `pairing.rs`: X25519 ECDH, Ed25519 mutual auth, HKDF-SHA512 session keys.                                           |
| `/pairings`         | Add, list and remove, admin callers only; up to 16 controllers. Home adds the people a home is shared with. Removing the last admin drops every pairing.                                                 |
| Session framing     | `server.rs`: ChaCha20-Poly1305, 2-byte length as AAD, per-direction counters, max 1024 plaintext bytes per frame.   |
| HTTP                | Hand-rolled on `tokio` + `httparse`; requests capped at 16 KiB.                                                     |

## Connections

Each connection runs one `tokio::select!` over socket reads and the controller's `watch<Snapshot>`:

1. **Plain phase**: only `POST /pair-setup` and `POST /pair-verify`; anything else gets `401`. After pair-verify M4, the reply goes out in the clear and everything after it is encrypted.
2. **Encrypted phase**: `GET /accessories`, `GET /characteristics?id=…`, `PUT /characteristics`, `POST /pairings`.
3. **Events**: the connection keeps its own set of subscribed `(aid, iid)` and the last snapshot it saw. On each snapshot change it diffs `CurrentPosition`, `TargetPosition`, and `PositionState` for subscribed characteristics and sends one `EVENT/1.0` message. There is no broadcast channel or bridge task.

Connections that have not completed pair-verify are limited to 16 at a time and 2 minutes each, since anyone on the LAN can open one. A peer that stops reading for 30 s is dropped.

Reads are cancellation-safe: ciphertext accumulates in a buffer filled with `read`, and frames are decrypted only once complete, so an event winning the `select!` never loses bytes.

EVENT push is what clears the iOS "Opening…" / "Closing…" spinner (it waits for `PositionState = 2` with `CurrentPosition` equal to `TargetPosition`) and keeps grouped Home writes reflected on each tile.

## `PUT /characteristics`

Per entry:

- `{aid, iid, ev}` toggles the subscription (`NotificationNotSupported` for non-evented characteristics).
- `{aid, iid, value}` on `TargetPosition` (0–100) queues a target; all targets in the request go to `Blinds::move_to` together, so a grouped Home write of all four blinds in one direction becomes a single `ALL` frame. A target equal to the current position halts a timed move heading elsewhere (sending `stop`). Movement follows [timed positioning](HARDWARE.md#timed-positioning).
- Identify writes are accepted and do nothing; other writes get `ReadOnly`.

The reply is `204` when every entry succeeded, `207` with per-entry statuses otherwise (`-70402` on the affected targets if the radio fails), and `400` if the body is malformed.

## Identity Stability

Home remembers the bridge by its `hap.json` identity and the accessory database ids. Treat them as compatibility surfaces:

- Keep `device_id`, `setup_id`, and the long-term key stable; regenerating them (`--reset`) forces re-pairing.
- Keep aids and iids stable. Changing them makes Home lose room, name, and automation associations.
- `positions.json` keys (`"2"`–`"5"`) are the blind aids.
