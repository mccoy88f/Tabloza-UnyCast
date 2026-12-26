# Stato del progetto

**2 dicembre 2026 · Primo incremento M0–M1**

| Area | Stato | Evidenza |
| --- | --- | --- |
| API Rust | Disponibile | Il crate `unycast` espone ricerca, snapshot periodici, scelta dell’endpoint, sonda e sessioni media. |
| Discovery Google Cast | Verificata sulla LAN | La CLI rileva la BRAVIA e i ricevitori Google Home via mDNS IPv4. |
| SSDP / DLNA | Discovery, sonda e riproduzione sperimentale implementate, hardware `not-tested` | Test UDP e SOAP su loopback, inclusi avvio, metadati DIDL-Lite, stop idempotente e cambio sorgente. |
| Google Cast media | Sperimentale | Sonda verificata sulla BRAVIA. Il ciclo LOAD, stato e STOP è coperto da una prova TLS su loopback. |
| AirPlay | Discovery mDNS IPv4 | Rilevato il ricevitore del Mac. La riproduzione e il mirroring AirPlay restano aperti. |
| npm ed Electron | Binding e pipeline disponibili | Il pacchetto espone ESM, CommonJS e TypeScript. La [guida di integrazione](integrazione.md) descrive compilazione, installazione e IPC. |

Verifica locale su Linux x86_64 con Rust 1.91.1. Formattazione, Clippy, build con lockfile e tre test passati. La CLI ha chiuso correttamente la finestra di ricerca e prodotto un array JSON vuoto nel cloud. La scadenza TTL sulla rete reale e il supporto su Windows, macOS e TV restano da verificare.

Il repository GitHub esistente è `mccoy88f/Tabloza-UnyCast`. Licenza PolyForm Noncommercial 1.0.0, © 2026 Antonello Migliorelli (file `LICENSE`); uso commerciale su richiesta.

## Prototipo pagina evento

Il repository contiene un sender Chrome e un Custom Web Receiver con una pagina evento demo isolata. I test del contratto usano un canale simulato. Il percorso su TV e l’arresto di una sessione reale restano `not-tested`, in attesa di App ID, hosting e ricevitore fisico. Electron resta da integrare.

Verificati tre test Rust e cinque test JavaScript, incluso lo stop della sola sessione avviata dal controller simulato.

## Build release e discovery SSDP

Su Linux x86_64 sono passati formattazione, Clippy, sei test Rust e cinque test JavaScript. La build release con lockfile ha prodotto la CLI `unycast`. Lo smoke test mDNS e SSDP ha restituito due array JSON vuoti nell’ambiente cloud. La prova UDP automatica usa un ricevitore simulato su loopback.

## Media DLNA sperimentale

Su Linux x86_64 sono passati formattazione, Clippy, 15 test Rust e 5 JavaScript. La build release ha eseguito il ciclo a tempo su un ricevitore HTTP/SOAP simulato e ha restituito `"stopped"`. La prova di riproduzione su un ricevitore fisico resta aperta.

## Metadati DLNA e stop anticipato

Su Linux x86_64 sono passati formattazione, Clippy, 17 test Rust e 5 JavaScript. La build release ha inviato DIDL-Lite a un ricevitore simulato e ha restituito `"stopped"` prima della scadenza dopo SIGINT. La gestione del tasto Ctrl+C su Windows e la riproduzione su una TV fisica restano da verificare.

## API di integrazione e sessioni Google Cast

Su macOS arm64, la discovery combinata ha rilevato Google Cast e AirPlay sulla LAN. La sonda Cast ha raggiunto la Sony KD‑65XE8596. La prova di riproduzione ha restituito `SessionConflict` perché la TV riportava Spotify come app attiva. Il provider ha preservato la sessione esistente. La riproduzione DLNA su hardware resta da verificare su un ricevitore che annunci AVTransport.

## Pacchetto npm

Gli archivi locali di `@tabloza/unycast` hanno superato installazione, import ESM e CommonJS, discovery, arresto del monitor e un ciclo DLNA simulato su macOS arm64 e Linux arm64 con glibc e musl. Le dichiarazioni TypeScript sono state compilate in modalità NodeNext con entrambi i formati di modulo. Il pacchetto installato su macOS ha rilevato la BRAVIA e raggiunto il suo servizio Google Cast. Gli altri target e l’esecuzione in Electron restano da verificare. Il pacchetto resta da pubblicare sul registro npm.

## Trasmissione live su Google Cast (fase 1 del piano)

Nuovo crate `cast-stream`: segmenti MPEG‑TS, playlist HLS live e server HTTP limitato alla LAN, dal video H.264 e dall'audio AAC codificati dall'host. `unycast::mirror`, `mirror_with` (sostituzione dell'app attiva su conferma), `running_apps`; nella CLI `stream` (file in loop o `--live` da pipe) e `media status`; in Node `createStream` e `mirror`. 37 test Rust, formattazione e Clippy puliti su macOS arm64.

Prove su Sony BRAVIA KD‑65XE8596, 2 dicembre 2026:

- flusso di prova 1080p30 6 Mbit/s e 720p30 2,5 Mbit/s con AAC 48 kHz: riproduzione per 60 s, stop della sola sessione propria;
- Schermo evento di Tabloza catturato da una finestra Electron fuori schermo, codificato da ffmpeg in tempo reale e trasmesso con `--live 25` per 60 s: immagine e audio corretti;
- Node: `createStream`, invio in tempo reale, `mirror` e `stop` dal binding;
- Spotify attivo sulla TV: `SessionConflict` senza modifiche; con `--replace` l'app viene chiusa.

Correzioni emerse sul campo: avvio delle app e `LOAD` live richiedono più di 5 s su Android TV (attesa portata a 20 s); le risposte del ricevitore indirizzate a tutti i mittenti ora vengono riconosciute; con segmenti da 1 s e senza `EXT-X-START` il lettore restava sul bordo della diretta e mostrava di continuo la barra di caricamento (ora segmenti da 2 s, partenza tre segmenti indietro). Latenza osservata circa 6–8 s. DLNA live e bassa latenza (Cast Streaming) restano da fare.

## Latenza misurata e prima prova Cast Streaming

Misure con un orologio sovrimpresso al video dal vivo (Sony BRAVIA KD‑65XE8596, 2 dicembre 2026):

| Ricevitore | Trasporto | Segmenti, partenza | Ritardo |
|---|---|---|---|
| App «Android AirPlay» sulla TV (si presenta come AppleTV3,2, senza password) | `POST /play` del flusso HLS | 2 s, 3 dietro | ~7 s |
| stessa | stessa | 1 s, 1 dietro | ~3 s |
| stessa | stessa | 0,5 s, 1 dietro | ~2 s, fluido |
| Google Cast, Default Media Receiver | HLS `LIVE` | 0,5 s, 1 dietro | ~5 s, barra solo all'avvio |

`StreamConfig` ha ora `start_behind` (segmenti di partenza dietro la diretta) e la CLI `--segment-ms` e `--behind`. I keyframe devono cadere almeno ogni segmento.

Prova di fattibilità Cast Streaming (`cast_google::streaming`, CLI `cast-streaming`): avvio del ricevitore integrato «Chrome Mirroring» (`0F5096E8`), OFFER/ANSWER sul namespace `webrtc`, RTP cifrato AES‑128‑CTR e sender report RTCP. La BRAVIA ha accettato H.264 720p con ritardo di 400 ms, ha confermato ogni frame (feedback RTCP «CAST») senza perdite in 30 s; immagine fluida confermata a vista. Solo video, senza ritrasmissioni: versione completa in corso.

## Cast Streaming completo

`cast_google::streaming` gestisce video e audio con SSRC, chiavi e numerazione dei frame separati, controllo dell'app attiva prima dell'avvio, reinvio dei pacchetti segnalati persi nel feedback Cast, richiesta di keyframe su perdita d'immagine e stato della sessione dalle conferme del ricevitore. `Stream` alimenta le sessioni attraverso `FrameSink`; `unycast::mirror` sceglie Cast Streaming su Google Cast e ripiega su HLS (`Transport::Auto`), con `Transport::Streaming` e `Transport::Hls` per forzarli. Node: `mirror(…, { transport })` e `takeKeyframeRequest()`. 41 test Rust, formattazione e Clippy puliti su macOS arm64.

Sulla BRAVIA, 3 dicembre 2026: il ricevitore ha accettato H.264 e AAC. L'AAC senza intestazione ADTS fermava il ricevitore dopo circa 7 s; con i frame ADTS, come quelli usati dall'HLS, la riproduzione regge. Orologio dal vivo trasmesso con `mirror` automatico: **circa 0,5 s di ritardo**, nessuna barra di caricamento, audio corretto, nessuna richiesta al server HLS.

## AirPlay nella libreria

Nuovo crate `cast-airplay`: video da URL con l'API HTTP di AirPlay (`POST /play`, `GET /playback-info`, `POST /stop`) su una sola connessione tenuta aperta, sonda, stop idempotente, `ReceiverRejected` per i ricevitori che richiedono l'abbinamento (403/470). La discovery legge `features` e `pw` dal TXT e segna come non supportati i ricevitori senza video/HLS o con password. `unycast::play` e `mirror` funzionano sugli endpoint AirPlay; `mirror` passa la playlist HLS con partenza un segmento dietro la diretta (`?behind=1`, nuovo `Stream::url_for_behind`). Correzione: il server del flusso ascolta su IPv4, perché su Windows un socket IPv6 non accetta client IPv4 (CI Windows di nuovo verde). 46 test Rust.

Prova del 3 dicembre 2026 sull'app «Android AirPlay» della BRAVIA (si presenta come AppleTV3,2, senza password): orologio dal vivo con `mirror`, segmenti da 0,5 s, **circa 2,5 s di ritardo**, audio corretto, stop accettato. La duplicazione dello schermo AirPlay richiede FairPlay e resta esclusa.

## Nome del mittente e app AirPlay con PIN (3 dicembre 2026)

- La libreria si presenta come «Tabloza UnyCast»: `X-Apple-Client-Name` e `X-Apple-Device-ID` su AirPlay (il nome compare nei popup di macOS), `userAgent` nel `CONNECT` di Google Cast. Costante `cast_core::SENDER_NAME`.
- Discovery AirPlay: `pw=true` non segna più il ricevitore come non supportato. L'app «Android AirPlay» con «require PIN» attivo accetta comunque il video da URL (PIN solo per la duplicazione): diretta provata, 143 segmenti scaricati.
- Riprova sulla BRAVIA: app AirPlay (file, 16 segmenti) e Google Cast (Cast Streaming, 938 fotogrammi, Spotify sostituito con consenso).
- AirPlay 2 (abbinamento con PIN e di passaggio, pair-verify, canale cifrato, sessione con orologio NTP): ramo `airplay2-session`, note in `docs/airplay2-sessione.md` di quel ramo. Sul Mac il video da URL non parte (stesso limite di pyatv).

## Duplicazione AirPlay 2 per TV senza FairPlay (25 dicembre 2026)

- Corretta l'affermazione precedente: FairPlay serve per Apple TV e Mac, non per le TV che non lo annunciano (Samsung, LG, TCL).
- `mirror` invia H.264 e ALAC cifrati alle TV AirPlay 2 con abbinamento a codice; `airplayPairStart`, `airplayCredentials` e `targetDelayMs` disponibili anche in Node.
- Prove **con fixture**: ricevitore simulato in Rust, test Node del binding su Linux x64. Prove **su hardware**: Samsung TU7000, immagini e suono sincronizzati, senza codice. Un ricevitore con FairPlay non riproduce nemmeno il video da URL (403, oppure 200 senza scaricare il flusso): Mac e Apple TV recenti restano esclusi. Dettagli in [airplay2-sessione](airplay2-sessione.md).

## Duplicazione AirPlay 2 sui Mac (26 dicembre 2026)

- Corretta l'affermazione precedente: i Mac annunciano FairPlay (bit 14) ma accettano la stessa sessione delle TV, senza handshake FairPlay. Discovery e `mirror` li riconoscono dal pairing HomeKit (bit 46).
- Prova **su hardware**: MacBook Air M1 con macOS 26.6.2, mittente sullo stesso Mac, 720p30, abbinamento di passaggio. Immagini a tutto schermo; dai log del ricevitore nessun fotogramma scartato e nessun pacchetto audio perso. Restano da provare un mittente su un altro dispositivo e l'ascolto della sincronia.
- **Password** del ricevitore: `airplay_password` in Rust, `airplayPassword` in Node, `UNYCAST_AIRPLAY_PASSWORD` nella CLI; nuovo errore `PasswordRequired`. Provata sullo stesso Mac dalla CLI: assente, errata e giusta (sessione in `playing`, dopo «Accetta»). Non provata su TV.
- Le Apple TV 4K annunciano gli stessi bit e ora `mirror` ci prova, con l'abbinamento per chi invia lo schermo (`X-Apple-HKP: 5`) e sull'orologio della Apple TV (PTP), con ripiego su abbinamento 3 e NTP: solo ricevitore simulato, **nessuna prova su hardware**.
- Il PTP è stato provato sul Mac e **scartato lì**: sessione in `playing` ma 222 fotogrammi ricevuti e nessuno mostrato. I Mac restano su NTP. Dettagli in [airplay2-sessione](airplay2-sessione.md).
