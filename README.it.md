# Tabloza UnyCast

[English](README.md) · **Italiano**

Libreria Rust, con binding per Node.js ed Electron, per **trovare i ricevitori sulla rete locale e trasmettere loro media e audio/video dal vivo**: Google Cast, DLNA e AirPlay. Tabloza Companion è il primo host di riferimento. La libreria è agnostica: non conosce Tabloza e non cattura lo schermo; l'host codifica audio e video e la libreria li impacchetta, li serve e controlla il ricevitore.

## Usata da Tabloza

UnyCast è usata ufficialmente, con l'autorizzazione dell'autore, da **[Tabloza.live](https://www.tabloza.live)**, la piattaforma per le serate dal vivo: karaoke, quiz, bingo e giochi di gruppo condotti da un animatore, con il pubblico che gioca dal telefono. Dentro Tabloza Companion, l'app della piattaforma per computer e Android, porta lo schermo della serata sulla TV senza cavi.

## Stato (3 dicembre 2026)

| Funzione | Google Cast | DLNA | AirPlay |
|---|---|---|---|
| Discovery | ✅ mDNS, verificata | ✅ SSDP | ✅ mDNS |
| Sonda del ricevitore | ✅ | ✅ | ✅ |
| Media da URL | ✅ sperimentale (Default Media Receiver) | ✅ sperimentale, hardware da provare | ✅ sperimentale (`POST /play`) |
| **Dal vivo, bassa latenza** | ✅ **Cast Streaming**, ~0,5 s misurati | — | ⚠️ TV AirPlay 2 senza FairPlay (Samsung, LG, TCL…), con il codice sullo schermo: **provata su Samsung TU7000**; Mac, dopo «Accetta» sullo schermo: **provata su macOS 26**; abbinamento con codice provato solo sul ricevitore simulato |
| Dal vivo, HLS | ✅ ~5 s misurati | da fare | ✅ ricevitori che accettano `/play` senza abbinamento (~2 s misurati) |

Prove su Sony BRAVIA KD‑65XE8596 (Android TV con Google Cast e un'app server AirPlay). Dettagli, misure e correzioni in [STATUS](docs/STATUS.md); roadmap in [ROADMAP](docs/ROADMAP.md) e [piano di trasmissione](docs/piano-trasmissione.md).

## Come funziona la trasmissione dal vivo

```
host: cattura → codifica H.264 (Annex B, senza B-frame) + AAC ADTS
        │ push_video / push_audio
        ▼
Stream ─┬─ HLS live su HTTP (solo LAN, percorso casuale) ─► Default Media Receiver, ricevitori AirPlay (/play)
        ├─ duplicazione AirPlay 2 (ChaCha20‑Poly1305) ─► TV con AirPlay integrato e Mac, senza FairPlay
        └─ sessioni Cast Streaming (RTP cifrato AES‑128‑CTR) ─► ricevitore «Chrome Mirroring» integrato
```

`mirror(endpoint, &stream)` sceglie da solo: su Google Cast prova Cast Streaming e, se il ricevitore lo rifiuta, ripiega su HLS; su AirPlay passa al ricevitore la playlist HLS, con partenza un segmento dietro la diretta. Questo vale per i ricevitori AirPlay 1: Apple TV meno recenti e app ricevitore (per esempio su Android TV), anche quando chiedono un PIN solo per la duplicazione dello schermo. I ricevitori AirPlay 2 (`srcvers` 300 o più) ricevono invece la duplicazione cifrata dello schermo, H.264 e audio ALAC con 250 ms di ritardo predefinito, se la annunciano senza FairPlay di Apple, come fanno le TV Samsung, LG o TCL, oppure se sono Mac: lì bisogna premere «Accetta» nella notifica AirPlay entro 15 secondi. Di solito chiedono una volta il codice mostrato sulla TV: `airplay_pair_start` ([note](docs/airplay2-sessione.md)). Le Apple TV recenti ricevono prima la playlist HLS nella loro coda di riproduzione, senza FairPlay e con qualche secondo di ritardo; se non la mostrano, si prova la duplicazione come sui Mac. La coda è **provata su un Mac con macOS 26**, non ancora su una Apple TV. La discovery segna come non supportati i ricevitori senza video/HLS. Il computer che cerca non compare mai tra i ricevitori, nemmeno con il suo ricevitore AirPlay acceso. La libreria si presenta ai ricevitori come «Tabloza UnyCast» (`cast_core::SENDER_NAME`). Lo stesso `Stream` può alimentare più ricevitori insieme. Audio e video si codificano una volta sola: il ricevitore Cast Streaming accetta l'AAC ADTS usato anche dall'HLS.

### Impostazioni sul ricevitore AirPlay

Mittente e ricevitore devono stare sulla stessa rete. Per i Mac servono macOS 12 o successivo e il ricevitore attivo.

| Ricevitore | Impostazione |
|---|---|
| **Mac** (provato, macOS 26) | Impostazioni di Sistema → Generali → AirDrop e Continuity (o AirDrop e Handoff): **Ricevitore AirPlay** attivo e **Consenti AirPlay per** su **Chiunque utilizzi la stessa rete**. «Utente attuale» accetta solo dispositivi con lo stesso account Apple. La password è facoltativa (`airplay_password`). A ogni avvio premere «Accetta» entro 15 secondi |
| **TV Samsung, LG, TCL…** (provata una Samsung TU7000) | Nelle impostazioni AirPlay: AirPlay attivo e richiesta del codice su **Solo la prima volta** |
| **Apple TV recenti** (mai provate) | Impostazioni → AirPlay e Apple Home → **Accesso**: **Tutte le persone sulla stessa rete** |

**FairPlay.** UnyCast non lo usa, e queste impostazioni non lo disattivano: decidono solo chi può collegarsi. Nessun bit dice che è obbligatorio: il bit 14 di `features` dice che il ricevitore lo conosce, e lo annunciano anche i Mac, che funzionano senza. Chi annuncia la duplicazione (bit 7) e FairPlay senza l'abbinamento HomeKit (bit 46) non ha altra strada: la discovery lo segna `unsupported` con `reason: "fair-play"`. Le Apple TV recenti annunciano entrambi, e i progetti che abbiamo trovato a duplicarvi lo schermo eseguono tutti FairPlay: per questo `mirror` manda loro prima il video in diretta (HLS), che non lo richiede.

## Provare

```sh
cargo run --locked -p cast-cli -- discover --json --protocol all
cargo run --locked -p cast-cli -- media status 'ENDPOINT_ID' --json
cargo run --locked -p cast-cli -- stream 'ENDPOINT_ID' video.h264 audio.aac --duration 60 --json
```

`stream` accetta anche `--live FPS` (legge da named pipe mentre ffmpeg scrive), `--transport auto|streaming|hls`, `--segment-ms`, `--behind` e `--replace` (chiude l'app attiva sul ricevitore, solo dopo il consenso dell'utente). Con `local` al posto dell'ID serve soltanto il flusso HLS. `UNYCAST_DEBUG=1` stampa i messaggi Cast e le richieste HTTP. Come preparare i file di prova: [guida di integrazione](docs/integrazione.md#cli-di-diagnosi).

Compilare la CLI: `cargo build --workspace --release --locked` (eseguibile `target/release/unycast`).

## Integrare

- Rust: [guida di integrazione](docs/integrazione.md) (`discover`, `options`, `play`, `Stream`, `mirror`, `running_apps`).
- Node.js ed Electron: [pacchetto `@tabloza/unycast`](npm/README.md) (`createStream`, `mirror`, tipi TypeScript), costruito con `npm --prefix npm run artifacts`.

## Struttura

| Crate | Ruolo |
|---|---|
| `cast-core` | Modelli, errori, sorgenti media |
| `cast-discovery` | mDNS (Google Cast, AirPlay) e SSDP (DLNA) |
| `cast-google` | Canale Cast v2 su TLS, Default Media Receiver, Cast Streaming |
| `cast-dlna` | AVTransport |
| `cast-airplay` | Video AirPlay da URL (`/play`, `/playback-info`, `/stop`), abbinamento con codice, duplicazione AirPlay 2 |
| `cast-stream` | Muxer MPEG‑TS, playlist HLS live, server HTTP, uscite verso sessioni Cast Streaming |
| `unycast` | API pubblica |
| `unycast-node` | Binding Node‑API |
| `cast-cli` | CLI `unycast` per diagnosi e prove |

## Librerie usate e licenze

Dipendenze dirette (versioni fissate in `Cargo.lock`):

| Libreria | Versione | Licenza | Uso |
|---|---|---|---|
| [mdns-sd](https://github.com/keepsimple1/mdns-sd) | 0.22.1 | Apache-2.0 OR MIT | Discovery mDNS |
| [ureq](https://github.com/algesten/ureq) | 3.1.4 | MIT OR Apache-2.0 | Client HTTP DLNA |
| [roxmltree](https://github.com/RazrFalcon/roxmltree) | 0.21.1 | MIT OR Apache-2.0 | XML DLNA |
| [url](https://github.com/servo/rust-url) | 2.5.7 | MIT OR Apache-2.0 | URL e validazione |
| [rustls](https://github.com/rustls/rustls) | 0.23.47 | Apache-2.0 OR ISC OR MIT | TLS del canale Cast |
| [ring](https://github.com/briansmith/ring) | 0.17.14 | Apache-2.0 AND ISC | Crittografia di rustls, valori casuali |
| [prost](https://github.com/tokio-rs/prost) | 0.14.6 | Apache-2.0 | Protobuf Cast v2 |
| [aes](https://github.com/RustCrypto/block-ciphers) | 0.8.4 | MIT OR Apache-2.0 | Cifratura Cast Streaming |
| [ctr](https://github.com/RustCrypto/block-modes) | 0.9.2 | MIT OR Apache-2.0 | Modalità CTR |
| [serde](https://github.com/serde-rs/serde), [serde_json](https://github.com/serde-rs/json) | 1.0.228, 1.0.150 | MIT OR Apache-2.0 | Serializzazione |
| [ctrlc](https://github.com/Detegr/rust-ctrlc) | 3.5.1 | MIT OR Apache-2.0 | Ctrl+C nella CLI |
| [napi, napi-derive, napi-build](https://github.com/napi-rs/napi-rs) | 3.16.3, 3.7.2, 2.7.0 | MIT | Binding Node‑API |
| [rcgen](https://github.com/rustls/rcgen) (solo test) | 0.14.10 | MIT OR Apache-2.0 | Certificati dei ricevitori simulati |

Riferimenti di protocollo: la struttura dei frame Cast v2 segue la [definizione Chromium](https://chromium.googlesource.com/chromium/src/+/main/components/media_router/common/providers/cast/channel/proto/cast_channel.proto); Cast Streaming è stato implementato prendendo come riferimento [Open Screen](https://chromium.googlesource.com/openscreen/) (BSD-3-Clause), senza includerne il codice. Muxer MPEG‑TS, playlist HLS e server HTTP sono scritti nel progetto.

Le dipendenze transitive includono anche licenze Unicode-3.0, BSD-3-Clause e ISC: elenco e obblighi in [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES.md). Chi distribuisce i binari deve includere [THIRD_PARTY_LICENSES.txt](THIRD_PARTY_LICENSES.txt), con i testi completi; si rigenera con `node scripts/licenses.mjs` quando cambiano le dipendenze.

## Marchi

Google Cast, Chromecast e Android TV sono marchi di Google LLC. AirPlay e Apple TV sono marchi di Apple Inc. DLNA è un marchio della Digital Living Network Alliance. Sony e BRAVIA sono marchi di Sony Group Corporation. Tutti gli altri marchi appartengono ai rispettivi proprietari. Tabloza UnyCast è un progetto indipendente, non affiliato, approvato o certificato da nessuno di loro; i marchi sono citati solo per descrivere la compatibilità.

## Licenza

© 2026 Antonello Migliorelli, [PolyForm Noncommercial 1.0.0](LICENSE): uso, modifica e condivisione liberi per scopi non commerciali, conservando l'indicazione dell'autore.

[Tabloza.live](https://www.tabloza.live) è autorizzata all'uso commerciale. Per tutti gli altri **l'uso commerciale richiede un permesso**, concesso caso per caso: si chiede aprendo una [issue](https://github.com/mccoy88f/Tabloza-UnyCast/issues).

Le dipendenze mantengono le proprie licenze (MIT, Apache-2.0, ISC, BSD-3-Clause, Unicode-3.0, Zlib, Unlicense e, per Symphonia, MPL-2.0), elencate in [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES.md).
