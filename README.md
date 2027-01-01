# Tabloza UnyCast

**English** · [Italiano](README.it.md)

A Rust library, with Node.js and Electron bindings, to **find receivers on the local network and send them media and live audio/video**: Google Cast, DLNA and AirPlay. Tabloza Companion is the first reference host. The library is host-agnostic: it knows nothing about Tabloza and does not capture the screen; the host encodes audio and video, the library packages and serves them and controls the receiver.

## Used by Tabloza

UnyCast is officially used, with the author's authorisation, by **[Tabloza.live](https://www.tabloza.live/en/)**, the platform for live entertainment: karaoke, quizzes, bingo and party games run by a host, with guests playing from their phones. Inside Tabloza Companion, the platform's desktop and Android app, it sends the event screen to the TV without cables.

## Status (3 December 2026)

| Feature | Google Cast | DLNA | AirPlay |
|---|---|---|---|
| Discovery | ✅ mDNS, verified | ✅ SSDP | ✅ mDNS |
| Receiver probe | ✅ | ✅ | ✅ |
| Media from a URL | ✅ experimental (Default Media Receiver) | ✅ experimental, hardware not tested | ✅ experimental (`POST /play`) |
| **Live, low latency** | ✅ **Cast Streaming**, ~0.5 s measured | — | ⚠️ AirPlay 2 TVs without FairPlay (Samsung, LG, TCL…), with the code on screen: **tested on a Samsung TU7000**; Macs, after accepting on screen: **tested on macOS 26**; pairing with a code tested on a simulated receiver only |
| Live, HLS | ✅ ~5 s measured | to do | ✅ receivers that accept `/play` without pairing (~2 s measured) |

Tested on a Sony BRAVIA KD‑65XE8596 (Android TV with Google Cast and an AirPlay server app). Details, measurements and fixes in [STATUS](docs/STATUS.md) (Italian); roadmap in [ROADMAP](docs/ROADMAP.md) and the [streaming plan](docs/piano-trasmissione.md).

## How live streaming works

```
host: capture → encode H.264 (Annex B, no B-frames) + AAC ADTS
        │ push_video / push_audio
        ▼
Stream ─┬─ live HLS over HTTP (LAN only, random path) ─► Default Media Receiver, AirPlay receivers (/play)
        ├─ AirPlay 2 screen mirroring (ChaCha20‑Poly1305) ─► TVs with AirPlay built in and Macs, no FairPlay
        └─ Cast Streaming sessions (AES‑128‑CTR encrypted RTP) ─► built-in «Chrome Mirroring» receiver
```

`mirror(endpoint, &stream)` picks the transport: on Google Cast it tries Cast Streaming and falls back to HLS if the receiver refuses; on AirPlay it hands the HLS playlist to the receiver, starting one segment behind the live edge. This covers AirPlay 1 receivers: older Apple TVs and receiver apps (for example on Android TV), also when they ask a PIN for mirroring only. AirPlay 2 receivers (`srcvers` 300 or more) get encrypted screen mirroring instead, H.264 and ALAC sound with a default delay of 250 ms, if they announce it without Apple FairPlay, as TVs from Samsung, LG or TCL do, or if they are Macs: someone has 15 seconds to press Accept in the AirPlay notification. They usually want the code shown on the TV once: `airplay_pair_start` ([notes](docs/airplay2-sessione.md)). Recent Apple TVs first get the HLS playlist in their play queue, without FairPlay and with a few seconds of delay; if they do not show it, mirroring is tried as on Macs. The queue was **tried on a Mac with macOS 26**, not on an Apple TV yet. Discovery marks receivers without video/HLS support as unsupported. The computer that searches never appears among the receivers, even with its own AirPlay receiver on. The library announces itself to receivers as «Tabloza UnyCast» (`cast_core::SENDER_NAME`). One `Stream` can feed several receivers at once. Audio and video are encoded once: the Cast Streaming receiver accepts the same AAC ADTS frames used for HLS.

### Settings on the AirPlay receiver

Sender and receiver must be on the same network. Macs need macOS 12 or later and the receiver turned on.

| Receiver | Setting |
|---|---|
| **Mac** (tried, macOS 26) | System Settings → General → AirDrop & Continuity (or AirDrop & Handoff): **AirPlay Receiver** on and **Allow AirPlay for** set to **Anyone on the Same Network**. “Current User” only accepts devices with the same Apple Account. The password is optional (`airplay_password`). Press Accept within 15 seconds at every start |
| **Samsung, LG, TCL… TVs** (tried a Samsung TU7000) | In the AirPlay settings: AirPlay on, and the code required **First time only** |
| **Recent Apple TVs** (never tried) | Settings → AirPlay and Apple Home → **Allow Access**: **Anyone on the Same Network** |

**FairPlay.** UnyCast does not use it, and these settings do not turn it off: they only decide who may connect. No bit says it is mandatory: bit 14 of `features` says the receiver knows it, and Macs announce it too and work without. A receiver that announces mirroring (bit 7) and FairPlay without HomeKit pairing (bit 46) has no other way in: discovery marks it `unsupported` with `reason: "fair-play"`. Recent Apple TVs announce both, and every project we found mirroring to them runs FairPlay: so `mirror` first sends them live video (HLS), which does not need it.

## Try it

```sh
cargo run --locked -p cast-cli -- discover --json --protocol all
cargo run --locked -p cast-cli -- media status 'ENDPOINT_ID' --json
cargo run --locked -p cast-cli -- stream 'ENDPOINT_ID' video.h264 audio.aac --duration 60 --json
```

`stream` also takes `--live FPS` (reads named pipes while ffmpeg writes them), `--transport auto|streaming|hls`, `--segment-ms`, `--behind` and `--replace` (stops the app running on the receiver; only with the user's consent). Use `local` instead of an ID to serve the HLS stream only. `UNYCAST_DEBUG=1` prints Cast messages and HTTP requests. Preparing test files: [integration guide](docs/integrazione.md#cli-di-diagnosi).

Build the CLI with `cargo build --workspace --release --locked` (binary `target/release/unycast`).

## Integrate

- Rust: [integration guide](docs/integrazione.md) (`discover`, `options`, `play`, `Stream`, `mirror`, `running_apps`).
- Node.js and Electron: [`@tabloza/unycast` package](npm/README.md) (`createStream`, `mirror`, TypeScript types), built with `npm --prefix npm run artifacts`.

## Layout

| Crate | Role |
|---|---|
| `cast-core` | Models, errors, media sources |
| `cast-discovery` | mDNS (Google Cast, AirPlay) and SSDP (DLNA) |
| `cast-google` | Cast v2 channel over TLS, Default Media Receiver, Cast Streaming |
| `cast-dlna` | AVTransport |
| `cast-airplay` | AirPlay video from a URL (`/play`, `/playback-info`, `/stop`), pairing with a code, AirPlay 2 screen mirroring |
| `cast-stream` | MPEG‑TS muxer, live HLS playlist, HTTP server, outputs to Cast Streaming sessions |
| `unycast` | Public API |
| `unycast-node` | Node‑API binding |
| `cast-cli` | `unycast` CLI for diagnostics and tests |

## Libraries and licences

Direct dependencies (versions pinned in `Cargo.lock`):

| Library | Version | Licence | Use |
|---|---|---|---|
| [mdns-sd](https://github.com/keepsimple1/mdns-sd) | 0.22.1 | Apache-2.0 OR MIT | mDNS discovery |
| [ureq](https://github.com/algesten/ureq) | 3.1.4 | MIT OR Apache-2.0 | DLNA HTTP client |
| [roxmltree](https://github.com/RazrFalcon/roxmltree) | 0.21.1 | MIT OR Apache-2.0 | DLNA XML |
| [url](https://github.com/servo/rust-url) | 2.5.7 | MIT OR Apache-2.0 | URLs and validation |
| [rustls](https://github.com/rustls/rustls) | 0.23.47 | Apache-2.0 OR ISC OR MIT | TLS for the Cast channel |
| [ring](https://github.com/briansmith/ring) | 0.17.14 | Apache-2.0 AND ISC | rustls cryptography, random values |
| [prost](https://github.com/tokio-rs/prost) | 0.14.6 | Apache-2.0 | Cast v2 protobuf |
| [aes](https://github.com/RustCrypto/block-ciphers) | 0.8.4 | MIT OR Apache-2.0 | Cast Streaming encryption |
| [ctr](https://github.com/RustCrypto/block-modes) | 0.9.2 | MIT OR Apache-2.0 | CTR mode |
| [serde](https://github.com/serde-rs/serde), [serde_json](https://github.com/serde-rs/json) | 1.0.228, 1.0.150 | MIT OR Apache-2.0 | Serialisation |
| [ctrlc](https://github.com/Detegr/rust-ctrlc) | 3.5.1 | MIT OR Apache-2.0 | Ctrl+C in the CLI |
| [napi, napi-derive, napi-build](https://github.com/napi-rs/napi-rs) | 3.16.3, 3.7.2, 2.7.0 | MIT | Node‑API binding |
| [rcgen](https://github.com/rustls/rcgen) (tests only) | 0.14.10 | MIT OR Apache-2.0 | Certificates for simulated receivers |

Protocol references: Cast v2 frames follow the [Chromium definition](https://chromium.googlesource.com/chromium/src/+/main/components/media_router/common/providers/cast/channel/proto/cast_channel.proto); Cast Streaming was implemented using Chromium's [Open Screen](https://chromium.googlesource.com/openscreen/) (BSD-3-Clause) as a reference, without including its code. The MPEG‑TS muxer, HLS playlist and HTTP server are written in this project.

Transitive dependencies also carry Unicode-3.0, BSD-3-Clause and ISC licences: list and obligations in [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES.md). Ship [THIRD_PARTY_LICENSES.txt](THIRD_PARTY_LICENSES.txt), the full licence texts, with any binary; regenerate it with `node scripts/licenses.mjs` when dependencies change.

## Trademarks

Google Cast, Chromecast and Android TV are trademarks of Google LLC. AirPlay and Apple TV are trademarks of Apple Inc. DLNA is a trademark of the Digital Living Network Alliance. Sony and BRAVIA are trademarks of Sony Group Corporation. All other trademarks belong to their respective owners. Tabloza UnyCast is an independent project, not affiliated with, endorsed or certified by any of them; trademarks are used only to describe compatibility.

## Licence

© 2026 Antonello Migliorelli, [PolyForm Noncommercial 1.0.0](LICENSE): free to use, modify and share for noncommercial purposes, keeping the author's notice.

[Tabloza.live](https://www.tabloza.live/en/) is authorised to use it commercially. For everyone else, **commercial use needs permission**, granted case by case: ask by opening an [issue](https://github.com/mccoy88f/Tabloza-UnyCast/issues).

Dependencies keep their own licences (MIT, Apache-2.0, ISC, BSD-3-Clause, Unicode-3.0, Zlib, Unlicense and, for Symphonia, MPL-2.0), listed in [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES.md).
