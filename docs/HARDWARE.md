# Hardware

`somfy` transmits Somfy RTS frames at 433.42 MHz through a CC1101 radio. Each channel (`L1`–`L4`, `ALL`) is a separate virtual remote with its own 24-bit ID and rolling code, persisted in `rts.json`. The protocol itself is in [RTS_DRIVER.md](RTS_DRIVER.md); this page covers setup.

## CC1101 wiring

| CC1101 | Raspberry Pi                       | Notes                                   |
| ------ | ---------------------------------- | --------------------------------------- |
| VCC    | 3.3V only                          | The CC1101 is **not** 5V tolerant.      |
| GND    | GND                                |                                         |
| SCLK   | SPI0 SCLK / BCM11                  |                                         |
| MOSI   | SPI0 MOSI / BCM10                  |                                         |
| MISO   | SPI0 MISO / BCM9                   |                                         |
| CSN    | SPI0 CE0 / BCM8 (`/dev/spidev0.0`) |                                         |
| GDO0   | BCM18                              | Drives the OOK data line in async mode. |

A 433.42 MHz tuned antenna on the CC1101 ANT pad is required for usable range.

## Configuration

Settings live in `/etc/somfy/config.toml` (or `--config`). Edit it with `sudo`, validate it with `somfy check`, then apply with `sudo somfy install`, which is idempotent: it writes a default config if none exists, sets up loopback-only pigpiod when `driver = "rts"`, refreshes the systemd unit, and restarts the service.

```toml
driver = "rts"        # "rts" (default on the Pi) or "fake" (log frames, transmit nothing)
homekit = false

[rts]
spi_device = "/dev/spidev0.0"

[rts.gpio]
gdo0 = 18             # BCM pin wired to GDO0
```

The values above are the defaults and match the wiring table. The unit only grants the service access to `rts.spi_device`. GDO0 is driven by pigpiod, which `somfy` reaches on loopback port `8888` only.

## Pairing

Each channel is paired independently. There are two flows, depending on whether you already have a paired remote.

**Adding the Pi as a new remote (recommended).** Long-press the PROG button on an already-paired remote until the motor jogs (~5 s), then:

```bash
somfy remote prog L1
```

**Pi as the master remote.** Without another paired remote, the Pi has to put the motor into pair-listen itself with a 20-frame burst:

```bash
somfy remote prog-long L1
```

The motor jogs to acknowledge it has registered the channel. Run the same command again to unregister.

`ALL` is a separate virtual remote; pair it with every motor that should react to all-channel commands:

```bash
for channel in L1 L2 L3 L4; do somfy remote prog-long "$channel"; done; somfy remote prog ALL
```

## Timed positioning

Nothing reports the blinds' physical position, so percentages are estimated from per-blind travel times. They drive the PWA, the API `target` command, and HomeKit. The default is 10 s each way for every blind. Time your blinds, put the values (in milliseconds) in `/etc/somfy/config.toml`, then run `sudo somfy install`:

```toml
[positioning.l1]
open_ms = 8500
close_ms = 9200
slack_ms = 2700
```

`open_ms` and `close_ms` must be greater than 0, and `slack_ms` must not exceed either.

How a move is planned:

- **Endpoint targets** (`0` or `100`) send `down` or `up` and rely on the motor's own limits.
- **Interior targets** (`1`–`99`) send `up` or `down`, then `stop` after the proportional share of the travel time.
- **`slack_ms`** (default `0`) is closed-end slack included in the full-travel times: it is subtracted from proportional travel, then added back only for upward moves that start from `0`.
- **All four blinds** moving the same direction in one request start with a single `ALL` frame. If all four then reach interior targets together (within 0.5 s), one `ALL` `stop` halts them; otherwise each gets its own `stop` at its own completion time.
