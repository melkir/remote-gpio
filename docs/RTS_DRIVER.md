# RTS Protocol Reference

The Somfy RTS frame format, waveform timings, rolling codes, and the pigpiod and CC1101 details behind `src/rts.rs`. For wiring, configuration, and pairing, see [HARDWARE.md](HARDWARE.md). For its place in the system, see [ARCHITECTURE.md](ARCHITECTURE.md#drivers).

## Radio

- Frequency: **433.42 MHz** (not 433.92).
- Modulation: OOK.
- Encoding: Manchester. Rising edge = `1`, falling edge = `0`.
- Payload: 56 bits, MSB first.
- **Frames per press:** 4 (1 initial + 3 repeats); 20 for `prog_long` ([pairing](HARDWARE.md#pairing)).

## Frame Layout (7 bytes, before obfuscation)

| Byte | Meaning                                       | Notes                                                    |
| ---: | --------------------------------------------- | -------------------------------------------------------- |
|    0 | Key byte                                      | `0xA7` (matches Pi-Somfy).                               |
|    1 | Command (high nibble) + checksum (low nibble) | Command is `code << 4`.                                  |
| 2..3 | Rolling code                                  | Big-endian `u16`.                                        |
| 4..6 | Remote address                                | Big-endian 24-bit ID (frame[4] = MSB, frame[6] = LSB).   |

| Button                | Code  |
| --------------------- | ----: |
| `Stop` ("my")         | `0x1` |
| `Up`                  | `0x2` |
| `Down`                | `0x4` |
| `Prog` / `ProgLong`   | `0x8` |

**Checksum:** with byte 1's low nibble at `0`, XOR every byte and every byte shifted right by 4; OR the low nibble of the result into byte 1.

**Obfuscation:** `for i in 1..7: frame[i] ^= frame[i - 1]` (in place, so `frame[i - 1]` is already obfuscated).

## Waveform Timings

Patent-derived (US7860481 B2, 1280 µs bit period) and cross-checked against Pi-Somfy. Not configurable.

| Segment                |   Duration |
| ---------------------- | ---------: |
| Wake-up high           |  `9415 µs` |
| Wake-up low            | `89565 µs` |
| Hardware sync high     |  `2560 µs` |
| Hardware sync low      |  `2560 µs` |
| Software sync high     |  `4550 µs` |
| Software sync low      |   `640 µs` |
| Manchester half-symbol |   `640 µs` |
| Inter-frame gap        | `30415 µs` |

Per frame:

1. **First frame only:** wake-up high, then wake-up low.
2. **Hardware sync:** 2 high/low cycles on the first frame, **7** on repeats.
3. **Software sync:** high, then low.
4. **Payload:** 56 Manchester bits, MSB first. Bit `1` is low then high; bit `0` is high then low.
5. **Inter-frame gap** (low).

Idle is low. Pulses use the GPIO mask `1 << rts.gpio.gdo0`.

## Rolling Codes

Each channel (`L1`–`L4`, `ALL`) is an independent virtual remote with a random, unique 24-bit ID and its own rolling code, starting at 1. State lives in `$STATE_DIRECTORY/rts.json` and is kept by both drivers (`fake` advances codes too):

```json
{
  "schema_version": 1,
  "channels": {
    "L1": { "remote_id": 12345, "reserved_until": 17 },
    "L2": { "remote_id": 12346, "reserved_until": 1 },
    "L3": { "remote_id": 12347, "reserved_until": 1 },
    "L4": { "remote_id": 12348, "reserved_until": 1 },
    "ALL": { "remote_id": 12349, "reserved_until": 1 }
  }
}
```

All five channels must be present with a non-zero ID. Older files that also carry `selected_channel` still load; the field is ignored.

**Write-ahead reserve** (`RESERVE = 16`):

1. The next code lives in memory, starting at the persisted `reserved_until`.
2. When it reaches `reserved_until`, `reserved_until + 16` is written to disk (fsynced temp file + rename, mode `0600`) *before* the code is used.
3. The in-memory code advances as soon as it is handed out, even if transmission then fails: the motor may already have heard it, so it never goes out with a different command. Repeat frames within one press, and the one retry after a pigpiod error, reuse the same code.
4. After a restart, codes resume from `reserved_until`, skipping up to 16 unused codes per channel. Receivers absorb that; a code is never replayed.

Rolling the persisted code back below a motor's last-seen value desyncs that virtual remote until it is re-paired.

## Pigpiod Client

pigpiod owns GDO0 timing: 640 µs half-symbols need DMA-driven waves, not async sleeps. `somfy` speaks the pigpiod socket protocol directly (no `libpigpio`), and connects **only** to loopback port `8888` (`127.0.0.1`, then `::1`). pigpiod is unauthenticated, so this is a security boundary; `somfy install` configures `pigpiod -l`.

Each command is a 16-byte little-endian header (`cmd`, `p1`, `p2`, extension length) plus an optional extension. The 16-byte reply echoes `cmd` and ends with a status; a negative status is reported as `pigpiod command <cmd> failed with error <n>`. Socket reads and writes time out after 5 s.

| Cmd     | Purpose                                              |
| ------- | ---------------------------------------------------- |
| `MODES` | Set GDO0 to output (on connect)                      |
| `WRITE` | Drive GDO0 low (on connect)                          |
| `WVCLR` | Clear stale waves (on connect)                       |
| `WVNEW` | Begin a new waveform                                 |
| `WVAG`  | Append pulses: `{gpioOn, gpioOff, usDelay}` as `u32`s |
| `WVCRE` | Build the wave, returns its id                       |
| `WVTX`  | Transmit the wave once                               |
| `WVBSY` | Poll until transmission completes                    |
| `WVHLT` | Abort the wave if transmission failed                |
| `WVDEL` | Free the wave id (always, once created)              |

## Transmission Flow

At startup with `driver = "rts"`: open spidev (mode 0, 4 MHz), strobe `SRES`, write the CC1101 register table, then connect to pigpiod, retrying for up to 60 s while it starts.

```text
Transmitter::send(channel, button)
  → take the next rolling code (persisting a new reserve if needed)
  → encode + obfuscate the 7-byte frame, log it
  → build the pulse train (4 or 20 frames)
  → [rts only] WVNEW, WVAG, WVCRE → CC1101 STX → WVTX
               → sleep the wave duration, poll WVBSY
               → (WVHLT on failure) → WVDEL → CC1101 SIDLE
  → on failure: reconnect to pigpiod and retry once, same frame
```

If both attempts fail, the code stays spent and the error reaches the client (`500` over HTTP). The `Transmitter` sits behind a mutex inside `Blinds`, so wave operations never overlap.

## CC1101 Configuration

Asynchronous serial OOK at 433.42 MHz with a 26 MHz crystal. The Pi generates the full Manchester pulse train, so packet handling, whitening, CRC, and radio-side Manchester stay off.

| Register(s)      | Value              | Purpose                                |
| ---------------- | ------------------ | -------------------------------------- |
| `IOCFG0`         | `0x0D`             | GDO0 is the async TX data input        |
| `PKTCTRL0`       | `0x30`             | Async serial mode                      |
| `FREQ2..0`       | `0x10 0xAB 0x85`   | 433.42 MHz                             |
| `MDMCFG4..2`     | `0xF5 0x83 0x30`   | ~2.4 kBaud, OOK, no sync word          |
| `MCSM0`          | `0x18`             | Calibrate on IDLE → TX                 |
| `FREND0`         | `0x11`             | Use `PATABLE[1]` for OOK "on"          |
| `FSCAL3..0`      | `0xE9 0x2A 0x00 0x1F` | Frequency synthesizer calibration   |
| `TEST2..0`       | `0x81 0x35 0x09`   | Vendor test settings                   |
| `PATABLE`        | `0x00 0xC6`        | Off, ~10 dBm                           |

The radio is strobed to TX only while a wave plays and back to `SIDLE` afterwards.

## Verifying Changes Without Hardware

`mise run radio-diff [REF]` ([`scripts/radio-diff.py`](../scripts/radio-diff.py)) compares the working tree's radio output byte for byte with a hardware-proven git ref (default `v0.9.3`). It builds the ref in a temporary worktree (cached under `target/radio-diff/<sha>`), then runs each binary with `driver = "rts"` against:

- a recording pigpiod on `127.0.0.1:8888` that answers every command with success, and
- a plain file as the SPI device (off Linux, `open_spi` writes to a file instead of spidev),

sends the same scripted presses (`up`, `down`, `stop`, `prog`, `prog_long`, group commands, and a timed `target` that ends in a `stop`) over HTTP, and diffs every pigpiod command including the full waveforms, every SPI byte, and the resulting `rts.json`. Both runs start from the same seeded `rts.json`, so frames must match exactly. It runs on macOS only: on Linux both binaries insist on a real spidev.

What it cannot cover is pigpiod's DMA timing and the CC1101 itself, which the reference release has already driven on a Pi. SPI write boundaries are not visible in the file sink; `CC1101_INIT` keeps one entry per SPI transaction to make them easy to review.

## External References

- PushStack Somfy RTS Protocol writeup: <https://pushstack.wordpress.com/somfy-rts-protocol/>
- homebridge-rpi-rts: <https://github.com/wibberryd/homebridge-rpi-rts/blob/master/RpiGpioRts.js>
- ESPSomfy-RTS: <https://github.com/rstrouse/ESPSomfy-RTS>
- pigpio: <https://github.com/joan2937/pigpio>
- pigs socket command reference: <https://manpages.ubuntu.com/manpages/jammy/man1/pigs.1.html>
- TI CC1101 datasheet: <https://www.ti.com/lit/gpn/CC1101>
- Somfy RTS waveform patent (US7860481 B2): <https://patents.google.com/patent/US7860481B2/>
