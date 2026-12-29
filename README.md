# camentropy

Streams camera sensor noise as 16-bit PCM over HTTP(S).

Requirements: Raspberry Pi OS with `python3-picamera2`, a camera sensor, the camera's overlay in `config.txt`. Tested only on a Pi 4 with a color IMX290.

`pixels.txt` has one `row,col,class` line per pixel, where `class` is `1` or `2`. On a color sensor all pixels must be under the same color filter, or the server exits. A pixel's filter depends on its position. For example, a color IMX290 normally reports RGGB: red at even rows and columns, blue at odd rows and columns, and green elsewhere.

The server only treats the classes differently in access: class 1 needs an API key once `api-keys.txt` has keys, class 2 is open. The intent is:

- Class 1: a few channels that are highly independent of each other, for use cases that need that.
- Class 2: all other good pixels. Some of them may have slight correlations.

The included `pixels.txt` was made for one particular IMX290 with the sensor fully covered. Green pixels were chosen given their greater abundance relative to red and blue pixels. On that setup, pixels in the same row, or in rows less than about 71 apart, are slightly correlated. So its green pixels come from rows that are 72 rows apart, without the pixels that are unstable or behave unlike the others. Class 1 therefore has only one pixel from each of the rows, and class 2 has the rest.

## Install

On the Pi, with [cargo-deb](https://crates.io/crates/cargo-deb):

```
cargo deb --output target/camentropy.deb
sudo apt install ./target/camentropy.deb
```

This installs and starts `camentropy.service`.

| path | contents |
|---|---|
| `/etc/camentropy/` | `pixels.txt`, `api-keys.txt` (one key per line), `cert.pem`, `key.pem` |
| `/var/lib/camentropy/` | the saved calibration and stats |

- The first install generates a self-signed certificate unless `cert.pem` or `key.pem` exists.
- `api-keys.txt` starts empty, which opens class 1 to everyone.
- `key.pem` and `api-keys.txt` must stay readable by the `camentropy` group.
- Restart the service after you change any of these files. Its ~40-minute calibration then starts over.
- To change the addresses, run `sudo systemctl edit camentropy` and replace `ExecStart`.
- `sudo apt purge camentropy` also deletes the keys, the certificate and the saved calibration.

## Run without installing

From a directory that contains `pixels.txt`, `cert.pem`, `key.pem` and, optionally, `api-keys.txt`:

```
cargo build --release
./target/release/camentropy [https address] [http address]
```

The calibration and stats are saved in `$XDG_CONFIG_HOME/camentropy`, by default `~/.config/camentropy`. `CAMENTROPY_WARMUP_FRAMES=3600` shortens the ~35-minute warmup to 60 seconds and `CAMENTROPY_STATS_FRAMES=1800` shortens the ~5-minute calibration to 30 seconds. Both can be done at the cost of less accurate stats.

## Addresses and certificates

The addresses default to `:8443` (HTTPS) and `:8080` (HTTP), on all interfaces. HTTP accepts only local clients: loopback, private, and link-local addresses, and IPv6 addresses in the server's own /64. That includes clients behind a reverse proxy or tunnel on the local network. Use `127.0.0.1:8080` to accept only the same machine.

The included `cert.pem` and `key.pem` are for testing only: the private key is public. The server warns while it uses them, and the installed service refuses to start with them. To make your own, with the server's host name in place of `example.local`:

```
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout key.pem -out cert.pem -days 3650 -subj "/CN=camentropy" -addext "subjectAltName=DNS:example.local,DNS:localhost,IP:127.0.0.1,IP:::1"
```

Use an ECDSA P-256 certificate as above; RSA handshakes cost the Pi far more. TLS prefers AES-GCM if the CPU has AES instructions (Pi 5) and ChaCha20-Poly1305 if not (Pi 4 and older).

## `GET /status.json`

```json
{
  "bit_depth": 16,
  "sampling_rate_hz": 60,
  "ready": false,
  "channels": [
    { "class": 1, "ids": ["723_772", "507_1108", "..."] },
    { "class": 2, "ids": ["939_236", "435_896", "..."] }
  ],
  "expected_channel_mean": "...",
  "expected_channel_variance": "...",
  "...": "...",
  "stats_sample_size": 16384
}
```

`ids` lists every channel ID (`row_col`) of the class.

Each `expected_channel_*` value is `"mean ± standard deviation"`, across all channels, of a per-channel statistic over the `stats_sample_size` calibration frames (by default 16384, about 5 minutes). Compare it only with statistics from windows of the same length. These values are `null` until the first calibration finishes.

## `GET /stream.pcm`

The body is `audio/L16`: interleaved signed 16-bit big-endian samples, one per channel per frame, in `X-Channel-IDs` order. Each sample is the pixel value minus its median (`X-Channel-Offsets`).

| param | meaning |
|---|---|
| `frames_per_chunk` | required, frames per written chunk |
| `ids` | optional, comma-separated channel IDs |
| `channels` | total channel count, by default the number of `ids`. Extra channels are picked at random from unused channels of `class` |
| `class` | `1` or `2`; required for random channels. If set, all `ids` must belong to it |

Authenticate with `Authorization: Bearer <key>`. Class 1 requires a key when `api-keys.txt` has keys. A wrong key always returns 401.

A request gets all of its channels or none. With an API key it takes channels from anonymous clients, whose streams then end, but never from other API-key clients. An anonymous request never takes a channel that is in use.

| status | when |
|---|---|
| 200 | streaming |
| 400 | invalid parameters |
| 401 | missing or invalid key |
| 409 | a requested channel is in use and cannot be taken (the body lists the channels) |
| 503 | not enough unused channels |

## License

    Copyright (C) 2026 Andika Wasisto
    
    This file is part of camentropy.
    
    camentropy is free software: you can redistribute it and/or modify it under
    the terms of the GNU Affero General Public License as published by the Free
    Software Foundation, either version 3 of the License, or (at your option)
    any later version.
    
    camentropy is distributed in the hope that it will be useful, but WITHOUT
    ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or
    FITNESS FOR A PARTICULAR PURPOSE.  See the GNU Affero General Public
    License for more details.
    
    You should have received a copy of the GNU Affero General Public License
    along with camentropy.  If not, see <https://www.gnu.org/licenses/>.