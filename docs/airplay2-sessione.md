# AirPlay 2: stato del lavoro

Aggiornato al 25 dicembre 2026. Lavoro **sperimentale**.

## Duplicazione dello schermo sulle TV senza FairPlay

`crates/cast-airplay/src/mirror/`. Molte TV con AirPlay integrato annunciano la duplicazione (bit 7 di `features`) senza FairPlay (bit 14 a zero). Esempio Samsung: `0x7F8AD0,0x38BCF46`. A queste basta l'abbinamento con il codice.

1. Pair-verify con le credenziali salvate, o abbinamento di passaggio se la TV non chiede codici. Da qui le richieste sono RTSP sul canale cifrato.
2. `SETUP` della sessione (orologio NTP), poi del flusso audio (tipo 96) e video (tipo 110). Se la TV rifiuta la prima richiesta, si riprova con la sessione e l'audio insieme.
3. `RECORD`, `POST /feedback` ogni 2 secondi, `TEARDOWN` alla fine.
4. Video: H.264 su TCP, intestazione di 128 byte, ChaCha20-Poly1305, con l'ora in cui mostrare ogni fotogramma.
5. Audio: AAC dell'host decodificato, portato a 44,1 kHz e inviato come ALAC non compresso su UDP; un pacchetto di sincronia al secondo, reinvio dei pacchetti persi.
6. La TV legge via UDP l'orologio monotono del mittente, lo stesso scritto nei pacchetti.

| Prova | Esito |
|---|---|
| Ricevitore simulato nei test Rust (`mirror/tests.rs`): codice, sessione nei due ordini, orologio, decifratura di video e audio, reinvio, chiusura dalla TV, FairPlay rifiutato | ✅ |
| Fotogrammi x264 1080p inviati al ricevitore simulato e decodificati con ffmpeg: uguali agli originali | ✅ (prova manuale, 75 fotogrammi) |
| Fotogrammi ALAC decodificati da Symphonia: uguali | ✅ |
| **Samsung TU7000** (`UTU7000`, `sourceVersion` 377.25.06, `features` `0x7F8AD0,0x38BCB46`), da un telefono Android 17 con l'app di prova, 1080p30 e ritardo 250 ms | ✅ tre sessioni da 4 a 9 secondi: immagini, movimento, suono e sincronia corretti; `TEARDOWN` accettato |
| Codice di abbinamento su una TV vera | ❌ **da fare**: la Samsung provata non lo chiedeva |
| Sessione lunga, altre marche | ❌ da fare |
| Ricevitore con FairPlay (Mac o Apple TV, modello non rilevato), video da URL | ❌ prima 403 su `/play`, `/pair-setup` e `/pair-pin-start`; poi `/play` risponde 200 ma il ricevitore non scarica il flusso e `/playback-info` risponde 500, come sul Mac (vedi sotto) |

Sulla Samsung sono confermati la parte finale del record `avcC` (`02 00 00 00`), il primo ordine dei `SETUP`, l'orologio NTP e il ritardo di 250 ms. Il ricevitore simulato conferma solo la coerenza interna. Da verificare:

- il comportamento con «Richiedi codice: ogni volta»;
- i modelli che annunciano PTP: qui si usa solo NTP.

Fonte del protocollo: [MirrorBridge](https://github.com/draczer01/mirrorbridge) (MIT, vedi `THIRD_PARTY_NOTICES.md`), esclusa la sua cartella `fairplay/`.

Come provare: `unycast airplay pair ENDPOINT_ID --json`, credenziali in `UNYCAST_AIRPLAY_CREDENTIALS`, poi `unycast stream ENDPOINT_ID video.h264 audio.aac --duration 60 --json`.

## Abbinamento e canale cifrato (provato su macOS 26, ricevitore AirPlay di ControlCenter, AirTunes 960.13.1)

- **Abbinamento di passaggio** senza PIN (`X-Apple-HKP: 4`, SRP-6a 3072 bit SHA-512, utente `Pair-Setup`, codice `3939`, flag TLV `0x10`), poi canale cifrato ChaCha20-Poly1305 con chiavi `Control-Salt` / `Control-Write-Encryption-Key` / `Control-Read-Encryption-Key`.
- **Abbinamento con PIN** (`X-Apple-HKP: 3`): `POST /pair-pin-start` e **subito** M1 di `/pair-setup` sulla stessa connessione (il Mac mostra il codice in quel momento), poi M3–M6 con il codice; scambio delle chiavi Ed25519 firmate (`Pair-Setup-Encrypt-*`, `Pair-Setup-Controller-Sign-*`, `Pair-Setup-Accessory-Sign-*`, nonce `PS-Msg05`/`PS-Msg06`). Le credenziali (`Credentials::encode`) contengono la chiave privata del mittente.
- **Pair-verify** con le credenziali salvate (X25519 + Ed25519, `Pair-Verify-Encrypt-*`, nonce `PV-Msg02`/`PV-Msg03`): accesso senza PIN alle connessioni successive.
- **Nome del mittente**: `X-Apple-Client-Name: Tabloza UnyCast` compare nel popup del PIN e nella richiesta di permesso del Mac.
- **Sessione AirPlay 2**: `SETUP rtsp://…` con plist (`timingProtocol: NTP`, `timingPort`, `isMultiSelectAirPlay`, `groupUUID`, …) risponde 200 con `eventPort` solo se il mittente risponde alle richieste di orologio NTP (pacchetti `0xD2` → risposta `0xD3`). Il canale eventi usa `Events-Salt` / `Events-Read-Encryption-Key` (scrittura del mittente) / `Events-Write-Encryption-Key`.

## Cosa non funziona: video da URL su Mac

`POST /play` (plist binario) risponde 200, ma il player non parte e `GET /playback-info` risponde 500. Log di ControlCenter (`log stream --predicate 'subsystem == "com.apple.airplay" AND process == "ControlCenter"'`):

```
APReceiverRequestProcessorMediaControl  Translate v1 messages to v2? t
APReceiverRequestProcessorMediaControl  AirPlay Video via WiFi of '<uuid>' () at 0.000000 (+0.000000) NULL
AirPlayReceiverKit                      Starting APv2 playback
AirPlayReceiverKit                      Incoming message does not contain sessionID
AirPlayError  mcProcessor_requestProcessGetPlaybackInfo:1629: false condition
```

L'indirizzo del video arriva vuoto al player e manca un `sessionID` che la traduzione v1→v2 non ricava dal nostro `/play`. Né l'intestazione `Session` (il `SETUP` non la restituisce) né `sessionID` nel plist cambiano l'esito. **pyatv 0.18 fallisce allo stesso punto** (500 su `/playback-info` dopo l'abbinamento con PIN; senza PIN il suo `SETUP` non cifrato riceve 400).

## Come riprendere il video da URL

- Provare su una **Apple TV** vera: pyatv documenta `play_url` lì.
- Per il Mac: osservare cosa manda un iPhone (probabilmente un canale comandi AirPlay 2 diverso da `/play`).
- Il codice di prova del video da URL (`experiment.rs`) è stato tolto: resta nella storia del ramo `airplay2-session`.

Fonti usate come riferimento per l'abbinamento (nessun codice copiato): pyatv (MIT), specifica non ufficiale openairplay, wiki di UxPlay, AriaCast e music-assistant/airplay-cli (GPL, solo lettura).
