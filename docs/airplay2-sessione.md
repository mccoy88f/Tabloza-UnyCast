# AirPlay 2: stato del lavoro (ramo `airplay2-session`)

Stato al 3 dicembre 2026. Lavoro **sperimentale**, non su `main`.

## Cosa funziona (provato su macOS 26, ricevitore AirPlay di ControlCenter, AirTunes 960.13.1)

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

## Come riprendere

- Provare su una **Apple TV** vera: pyatv documenta `play_url` lì.
- Per il Mac: osservare cosa manda un iPhone (probabilmente un canale comandi AirPlay 2 diverso da `/play`).
- Codice di prova: `crates/cast-airplay/src/experiment.rs`, attivo con `UNYCAST_AIRPLAY_AP2=1`; abbinamento: `unycast airplay pair ENDPOINT_ID --json`, credenziali in `UNYCAST_AIRPLAY_CREDENTIALS`, tracce con `UNYCAST_DEBUG=1`.

Fonti usate come riferimento (nessun codice copiato): pyatv (MIT), specifica non ufficiale openairplay, wiki di UxPlay, AriaCast e music-assistant/airplay-cli (GPL, solo lettura).
