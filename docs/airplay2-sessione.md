# AirPlay 2: stato del lavoro

Aggiornato al 26 dicembre 2026. Lavoro **sperimentale**.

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
- i modelli che annunciano PTP: tranne le Apple TV, qui si usa NTP.

### Mac

macOS 26 annuncia FairPlay (bit 14, `features` `0x4A7FCFD5,0x38174FDE`) ma accetta la sessione descritta sopra senza `/fp-setup`: la chiave del video deriva dal segreto dell'abbinamento. Il primo `SETUP` resta in attesa finché l'utente non preme «Accetta» nella notifica; dopo 15 secondi, o con «Rifiuta», risponde 400 (nei log di ControlCenter: `User denied AirPlay connection`). Per questo ai Mac non si ripropone la sessione nell'altro ordine: comparirebbe una seconda notifica.

Sul Mac «Consenti AirPlay per» deve essere «Chiunque utilizzi la stessa rete» o «Tutti»: con «Utente attuale» passano solo i dispositivi con lo stesso account Apple ([Apple](https://support.apple.com/guide/mac-help/mchl6a407f99/mac)), e noi non lo siamo. Non c'entra FairPlay. A un 403 su `/pair-pin-start` la libreria risponde indicando questa impostazione; che sia proprio 403 la risposta con «Utente attuale» è dedotto, non provato.

Provato il 26 dicembre 2026 su MacBook Air M1, macOS 26.6.2 (`sourceVersion` 960.13.1), con mittente sullo stesso Mac.

### Apple TV recenti (da provare)

[doubletake](https://github.com/omarroth/doubletake), provato su Apple TV 4K (`AppleTV11,1`, `AppleTV14,1`) e su Mac, usa per entrambi lo stesso percorso: anche lì la chiave del video deriva dal segreto dell'abbinamento, non da FairPlay. Un'Apple TV 4K annuncia `0x4A7FDFD5,0x3C177FDE`: i bit del Mac più 12, 44, 45 e 58. Per questo `mirror` accetta chi annuncia FairPlay insieme al pairing HomeKit (bit 46).

Con le Apple TV (`model` `AppleTV*` e bit 46) `mirror` segue il comportamento di doubletake, riscritto senza copiarne il codice:

- **codice sullo schermo**: `X-Apple-HKP: 5` con `X-Apple-Client-ID`; in M5 il TLV `0x12` porta il permesso `com.apple.ScreenCapture` (OPACK). Pair-verify usa lo stesso tipo, con `X-Apple-PD: 1`: per questo le credenziali salvate finiscono con `:screen`. Se la Apple TV rifiuta il tipo 5 si passa al 3;
- **orologio**: `timingProtocol: PTP` con `timingPeerInfo`. La Apple TV dà il nome del suo orologio (`ClockID`) nella risposta o in un evento `updateTimingPeerInfo`; l'ora si ricava da `X-Apple-RequestReceivedTimestamp` + `X-Apple-ProcessingTime`. Il nome va nei byte 40–47 dell'intestazione dei fotogrammi e nei pacchetti audio `0xD7`. Senza nome entro 2 secondi si ricomincia con NTP.

Il metodo presume che quelle date e l'orologio PTP abbiano la stessa origine. **Sul Mac non è così**: nella prova l'orologio PTP segnava 4760 s e le date 305224 s, e i fotogrammi non venivano mai mostrati. Se una Apple TV resta ferma sul primo fotogramma, è la prima cosa da controllare.

FairPlay (`/fp-setup`) non è implementato: doubletake lo esegue prima del `SETUP`, e nessuna fonte trovata dice se una Apple TV accetta di saltarlo. Le implementazioni note contengono costanti ricavate dal software di Apple. Verifica del 26 dicembre 2026: anche [Kite](https://github.com/itsHenry35/Kite) e il [ramo di pyatv](https://github.com/lcd1232/pyatv/pull/1) provato su tvOS 27 eseguono `/fp-setup`.

### Video da URL nella coda (`mirror/queue.rs`)

Strada senza FairPlay: il ricevitore scarica da solo la playlist HLS. `POST /play` non mostra più niente sui ricevitori recenti; servono, in ordine:

1. sulle Apple TV, una seconda sessione `isRemoteControlOnly` (`timingProtocol: None`) aperta accanto: senza, su tvOS 26.6 il video veniva scaricato ma non mostrato;
2. `SETUP` senza `isScreenMirroringSession`, canale eventi, `GET /info` in RTSP (in HTTP tvOS 27 risponde 403), `RECORD`;
3. `SETUP` di uno stream di tipo 130, che dà lo `streamID`;
4. `POST /command` in **HTTP/1.1** sulla stessa connessione: `insertPlayQueueItem`, `setProperty` (due), `setRate 1`. Nessun `/feedback` in mezzo;
5. attesa di `playbackState: playing` sul canale eventi.

L'orologio è NTP; se una Apple TV non parte si riprova con PTP. Fermare = chiudere la sessione (`stop` mette solo in pausa).

Fonti dei fatti, senza copia di codice: discussioni di pyatv [#2846](https://github.com/postlund/pyatv/pull/2846) e [#2899](https://github.com/postlund/pyatv/pull/2899), provate dagli autori su tvOS 26.5–27.2.1 (anche dirette HLS), e note di [send-airplay2](https://github.com/ilyalissoboi/send-airplay2). Su tvOS **27.2** due persone segnalano problemi (una: chiusura dopo circa 30 secondi), risolti per una di loro con la 27.2.1.

Prova del 26 dicembre 2026 su MacBook Air M1, macOS 26, con password: immagini e suono visti e sentiti in una prova di 24 secondi, poi un minuto sempre «playing» senza chiusure, segmenti da 1 secondo. AVPlayer sullo stesso flusso: 35 secondi senza blocchi. **Apple TV vera: da provare.**

### Password del ricevitore

Con «Richiedi password» il Mac accende il bit 7 (`0x80`) di `statusFlags` in `/info` (`0x4` → `0x284`). La password prende il posto di `3939` nell'abbinamento di passaggio (`X-Apple-HKP: 4`) e la sessione prosegue come sopra. Osservato su macOS 26.6.2:

- con `3939` o una password errata, M4 porta l'errore 2; per il secondo successivo ogni M1 riceve l'errore 3 con l'attesa in secondi (TLV `0x08`), anche con la password giusta. La libreria aspetta e riprova una volta;
- l'abbinamento permanente (`X-Apple-HKP: 3`) riesce con la password al posto del codice, ma dopo pair-verify il `SETUP` risponde 401 con `WWW-Authenticate: Digest realm="airplay"`: le credenziali salvate non bastano. La risposta Digest non è implementata, perché l'abbinamento di passaggio con la password la rende superflua;
- la richiesta «Accetta» compare comunque.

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
