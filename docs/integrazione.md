# Integrare UnyCast

UnyCast è una libreria Rust per applicazioni che cercano ricevitori sulla LAN e controllano la riproduzione. L'applicazione decide quando fare la ricerca, presenta i risultati e passa alla libreria l'endpoint selezionato. La CLI serve per verifiche e diagnosi.

## Dipendenza Rust

Aggiungi il crate a un progetto che ha accesso al checkout. Per distribuire l'integrazione a un team, usa una revisione Git fissata invece del percorso locale.

```toml
[dependencies]
unycast = { path = "../tabloza-unycast/crates/unycast" }
```

| Operazione | API | Risultato |
|---|---|---|
| Ricerca | `discover(timeout)` | Snapshot con `devices` ed errori per protocollo. |
| Aggiornamenti | `watch(scan_timeout, interval)` | Worker che pubblica snapshot completi. `next_timeout` legge l'ultimo disponibile e `stop` chiude il worker. |
| Scelta | `options(device, Mode::Media)` | Endpoint e disponibilità del provider nella build corrente. |
| Verifica | `probe_media(endpoint)` | Esito del contatto con il servizio di controllo del ricevitore. |
| Avvio | `MediaSource::new(url, mime)`, `play(endpoint, &source)` | Handle `Session` legato all'endpoint e alla riproduzione avviata. |
| Controllo | `session.status()`, `session.stop()` | Stato corrente ed esito dell'arresto. |
| Flusso live | `Stream::start(config)`, `push_video`, `push_audio`, `wait_ready` | Flusso HLS servito in LAN dall'audio e dal video codificati dall'host. |
| Trasmissione | `mirror(endpoint, &stream)`, `mirror_with(…, CastOptions)` | `Session` sul ricevitore Google Cast che mostra il flusso. |
| Diagnosi | `running_apps(endpoint)` | App in esecuzione sul ricevitore Google Cast (es. per spiegare un `SessionConflict`). |

Le operazioni di rete sono bloccanti e vanno eseguite su un worker dell'applicazione. Una `Session` può essere trasferita tra thread. Conserva l'handle fino alla chiusura e serializza i comandi che riguardano lo stesso ricevitore. Chiamare `stop()` è un'operazione esplicita. Il rilascio dell'handle non genera traffico di rete.

## Selezionare un endpoint e avviare un media

Mostra `device.name` e associa l'ID del singolo endpoint all'opzione scelta. `options` restituisce `Experimental` per i provider media disponibili e `Unsupported` per le modalità che UnyCast non può eseguire. Una sonda riuscita conferma il canale di controllo. La compatibilità di un file specifico si verifica con la riproduzione.

```rust
use std::time::Duration;
use unycast::{CastError, ErrorCode, MediaSource, Session};

fn start_selected(
    endpoint_id: &str,
    media_url: &str,
) -> Result<Session, CastError> {
    let snapshot = unycast::discover(Duration::from_secs(4));
    let endpoint = snapshot.devices.iter()
        .flat_map(|device| &device.endpoints)
        .find(|endpoint| endpoint.id == endpoint_id)
        .ok_or(CastError {
            code: ErrorCode::InvalidEndpoint,
            message: "Ricevitore non più presente",
        })?;
    let source = MediaSource::new(media_url, "video/mp4")?;
    unycast::play(endpoint, &source)
}
```

Usa `session.status()` per distinguere caricamento, riproduzione, pausa, fine, sostituzione e errore. All'arresto, `Stopped` indica un comando accettato, `AlreadyIdle` una sessione già inattiva e `SourceChanged` una sorgente o sessione sostituita. Un arresto riuscito è idempotente. Il ricevitore scarica il contenuto dall'URL HTTP(S) ricevuto. Usa un URL direttamente riproducibile, raggiungibile anche dalla TV, e passa il tipo MIME del file. Il provider Cast attuale invia media con tipo di flusso `BUFFERED`.

## Trasmettere audio e video dal vivo

La libreria non cattura lo schermo: l'host (per esempio Electron con WebCodecs) codifica e consegna i frame. `Stream` li impacchetta in segmenti MPEG‑TS, mantiene una playlist HLS live e la serve via HTTP solo a indirizzi privati, link‑local o loopback, con un percorso casuale. `mirror` passa l'URL al ricevitore come contenuto `LIVE`.

| Ingresso | Formato richiesto |
|---|---|
| Video | H.264 Annex B, un access unit per chiamata, **senza B‑frame**; il primo keyframe con SPS e PPS. Profilo provato: High, 720p/1080p, keyframe ogni 1–2 s |
| Audio | AAC‑LC in frame ADTS (48 kHz stereo provato) |
| Tempi | Microsecondi crescenti, stesso orologio per audio e video |

```rust,no_run
use std::time::Duration;
use unycast::{CastError, Endpoint, Stream, StreamConfig};

fn show(endpoint: &Endpoint) -> Result<(), CastError> {
    let stream = Stream::start(StreamConfig::default())?; // segmenti da 2 s, finestra 8
    // L'host chiama stream.push_video(au, pts_us, keyframe) e stream.push_audio(adts, pts_us).
    stream.wait_ready(3, Duration::from_secs(20))?;
    let mut session = unycast::mirror(endpoint, &stream)?;
    // …
    session.stop()?;
    stream.close();
    Ok(())
}
```

Su Google Cast `mirror` usa **Cast Streaming** (il protocollo di «Trasmetti scheda» di Chrome): avvia il ricevitore integrato «Chrome Mirroring», negozia i flussi e invia RTP cifrato con un ritardo di riproduzione di 400 ms (circa 0,5 s misurati), senza interfaccia del lettore sulla TV. Se il ricevitore rifiuta i formati, ripiega su HLS nel Default Media Receiver (circa 5 s con segmenti da 0,5 s). `CastOptions::transport` forza `Streaming` o `Hls`.

Quando un ricevitore si aggancia o perde un'immagine, `stream.take_keyframe_request()` diventa vero una volta: l'host deve far produrre subito un keyframe al suo encoder. Le sessioni Cast Streaming ricevono i frame da `Stream` attraverso un `FrameSink`; i pacchetti segnalati come persi vengono reinviati da una breve cronologia.

Con l'HLS il ricevitore parte `start_behind` segmenti dietro la diretta (`EXT-X-START`). Valori misurati: segmenti da 0,5 s e `start_behind: 1` danno ~2 s su un'app AirPlay e ~5 s sul Default Media Receiver; i valori predefiniti (2 s, 3) sono i più prudenti. Se il ricevitore ha un'altra app attiva, `mirror` restituisce `SessionConflict`; `mirror_with` con `replace_running_app: true` la chiude, da usare solo dopo la conferma dell'utente. Lo stesso vale per i file: `play_with` in Rust, `play(endpoint, media, { replaceRunningApp: true })` in Node.

## AirPlay

`play` e `mirror` funzionano anche sugli endpoint AirPlay che accettano video da URL senza abbinamento (Apple TV meno recenti, app ricevitore come quelle per Android TV). La libreria usa l'API HTTP di AirPlay: `POST /play` con l'URL, `GET /playback-info` per lo stato e `POST /stop`, su una sola connessione tenuta aperta per tutta la riproduzione, perché alcuni ricevitori fermano il video quando il mittente si scollega. Per il live `mirror` passa la playlist HLS con partenza un segmento dietro la diretta: con segmenti da 0,5 s (keyframe ogni 0,5 s) il ritardo misurato è di circa 2 s.

La discovery legge `features` dal record TXT e segna come non supportati i ricevitori senza video/HLS; `pw=true` non basta a escluderli, perché le app ricevitore proteggono con il PIN solo la duplicazione.

### TV con AirPlay 2 (Samsung, LG, TCL e altre)

Le TV con AirPlay integrato non accettano il video da URL, ma quelle che annunciano la duplicazione dello schermo senza FairPlay di Apple la ricevono da `mirror`, con lo stesso `Stream`: la discovery indica `Mirror` da provare e `Media` non supportato. Funziona anche sui Mac, che annunciano FairPlay ma non lo pretendono: bisogna premere «Accetta» nella notifica AirPlay entro 15 secondi, altrimenti `mirror` restituisce `ReceiverRejected`. Le Apple TV recenti (4K) con `Transport::Auto` ricevono prima la playlist HLS nella coda di riproduzione, senza FairPlay (`mirror` aspetta tre segmenti e poi che la TV dica «playing»), e se non la mostrano la stessa sessione dei Mac: **mai provate su una vera**. `Transport::Hls` usa la coda anche sui Mac, `Transport::Streaming` solo la duplicazione; quelle con AirPlay 1 ricevono il video da URL.

Un ricevitore con lo schermo che si apre solo con FairPlay ha `Mirror` `unsupported` e `reason: "fair-play"`: l'host può mostrarlo come «non compatibile» invece di nasconderlo come un altoparlante. Le impostazioni da controllare sui ricevitori sono nel [README](../README.it.md#impostazioni-sul-ricevitore-airplay).

**Stato: provato su una Samsung serie TU7000 (2020), che non chiedeva codici. L'abbinamento con codice è provato solo con il ricevitore simulato.**

Di solito la TV chiede un codice. L'abbinamento si fa una volta e restituisce credenziali da conservare come una password, perché contengono una chiave privata:

```rust,no_run
use unycast::{CastError, CastOptions, Endpoint, Session, Stream};

fn pair(endpoint: &Endpoint, ask_user: impl Fn() -> String) -> Result<String, CastError> {
    let pairing = unycast::airplay_pair_start(endpoint)?; // la TV mostra il codice
    Ok(pairing.finish(&ask_user())?.encode())
}

fn show_on_tv(endpoint: &Endpoint, stream: &Stream, saved: String) -> Result<Session, CastError> {
    let options = CastOptions { airplay_credentials: Some(saved), ..CastOptions::default() };
    unycast::mirror_with(endpoint, stream, options)
}
```

- `PairingRequired`: mancano le credenziali o la TV non le riconosce più. Ripeti l'abbinamento. Sulle Samsung imposta «Richiedi codice» su «Solo la prima volta»: con «Ogni volta» la TV può rifiutare le credenziali salvate.
- `PasswordRequired`: il ricevitore è protetto da una password scelta da chi lo gestisce (sui Mac «Richiedi password»). Chiedila all'utente e passala in `airplay_password` (`airplayPassword` in Node) **a ogni sessione**: l'abbinamento salvato non la sostituisce. Se è errata, `mirror` restituisce `ReceiverRejected`; se il ricevitore non la chiede più, viene ignorata. Su un Mac resta comunque da premere «Accetta».
- Non serve `wait_ready`: la duplicazione non usa i segmenti HLS. All'avvio `take_keyframe_request()` diventa vero e l'host deve produrre un keyframe con SPS e PPS.
- **Firewall**: la TV legge l'orologio del mittente via UDP. L'ingresso UDP deve essere consentito all'applicazione; la libreria prova prima le porte 7880–7889. Se entro 10 secondi la TV non ci riesce, `status` restituisce `NetworkUnreachable`.
- `target_delay_ms` (da 50 a 2000, 250 predefinito) è il tempo fra cattura e riproduzione. Aumentalo se la TV perde immagini o audio.
- L'audio AAC viene convertito in ALAC a 44,1 kHz; mono e stereo soltanto. La libreria non cambia il volume della TV.
- `Transport::Streaming` forza la duplicazione, `Transport::Hls` il video da URL.

## Discovery e disponibilità

| Protocollo | Discovery combinata | Riproduzione tramite UnyCast |
|---|---|---|
| Google Cast | mDNS IPv4 | Default Media Receiver, file multimediali HTTP(S). |
| DLNA | SSDP IPv4 | MediaRenderer con AVTransport e descrittore HTTP su IPv4 locale. |
| AirPlay | mDNS IPv4 | Video da URL e HLS live su ricevitori AirPlay 1; duplicazione dello schermo su TV AirPlay 2 senza FairPlay e su Mac. |

L'unione degli endpoint per IPv4 condiviso è un'euristica uno a uno valida nello snapshot. Gli endpoint con corrispondenze ambigue rimangono in voci distinte. Tratta gli ID come identificatori opachi e ricontrolla la presenza dell'endpoint prima di iniziare. Per ogni scansione, considera autorevoli le sparizioni solo per i protocolli che hanno risposto senza errori. Il monitor ripete scansioni periodiche. Gli aggiornamenti seguono la frequenza e la durata configurate.

Sulla LAN il provider Cast usa TLS, con prova di possesso della chiave nella connessione. L'identità del ricevitore Cast non è ancora autenticata dal provider. Usa questo percorso sperimentale su reti fidate, verso un ricevitore esplicitamente selezionato, con media privi di credenziali o token. Per DLNA, l'istanza AVTransport è condivisa e il controllo della sorgente si basa sull'URL corrente. Due controller che usano lo stesso URL possono risultare indistinguibili.

## CLI di diagnosi

```sh
cargo run --locked -p cast-cli -- discover --json --protocol all
cargo run --locked -p cast-cli -- media probe 'ENDPOINT_ID' --json
cargo run --locked -p cast-cli -- media play 'ENDPOINT_ID' 'https://example.org/demo.mp4' --mime video/mp4 --duration 15 --json
cargo run --locked -p cast-cli -- media status 'ENDPOINT_ID' --json
cargo run --locked -p cast-cli -- stream 'ENDPOINT_ID' video.h264 audio.aac --duration 60 [--replace] [--live 25] [--delay-ms 250] --json
cargo run --locked -p cast-cli -- airplay pair 'ENDPOINT_ID' --json
```

`airplay pair` chiede il codice mostrato sulla TV e stampa le credenziali; `stream` le legge dalla variabile d'ambiente `UNYCAST_AIRPLAY_CREDENTIALS`. La password di un ricevitore protetto va in `UNYCAST_AIRPLAY_PASSWORD`.

`stream` ripete in loop i file (o, con `--live FPS`, li legge mentre un encoder li scrive, ad esempio due named pipe di ffmpeg) e li trasmette; con `local` al posto dell'ID serve solo il flusso e ne stampa l'URL. File di prova:

```sh
ffmpeg -f lavfi -i testsrc2=size=1280x720:rate=30 -t 20 -c:v libx264 -bf 0 -g 60 -x264-params aud=1 -pix_fmt yuv420p -f h264 video.h264
ffmpeg -f lavfi -i sine=frequency=440:sample_rate=48000 -t 20 -c:a aac -ac 2 -f adts audio.aac
```

Con `UNYCAST_DEBUG=1` la CLI stampa i messaggi Cast e le richieste HTTP del ricevitore.

Copia `ENDPOINT_ID` da `devices[].endpoints[].id` e sostituisci l'URL di esempio con un file raggiungibile. `media play` stampa i cambi di stato su stderr e il risultato dello stop su stdout. Ctrl+C richiede lo stop della sessione della CLI. Se una richiesta di rete è in corso, lo stop viene eseguito appena termina.

## Node.js ed Electron

Il pacchetto `@tabloza/unycast` espone l’API tramite Node‑API, con import ESM, `require` CommonJS e dichiarazioni TypeScript. Le operazioni di rete del binding restituiscono Promise e vengono eseguite su worker. La [documentazione del pacchetto](../npm/README.md) include esempi di discovery, selezione, sessioni e monitoraggio.

In Electron, carica il binding nel main process o in un utility process con Node.js 22 o successivo. Comunica con il renderer tramite IPC e conserva gli handle `Session` nel processo che li ha creati. Se distribuisci l’app in un archivio ASAR, includi il pacchetto nativo della piattaforma e configura l’estrazione del file `.node`.

### Costruire e installare

Dalla radice del repository, con Node.js 22 o successivo, Rust e gli strumenti di compilazione della piattaforma:

```sh
npm --prefix npm run artifacts
```

Il comando compila l’addon, crea il pacchetto portabile e quello nativo in `target/npm/artifacts/<target>` e prova l’installazione con entrambi gli archivi. Per esempio, da un progetto che usa Node.js su macOS arm64:

```sh
npm install /percorso/tabloza-unycast-0.1.0.tgz /percorso/tabloza-unycast-darwin-arm64-0.1.0.tgz
```

Il workflow [npm packages](../.github/workflows/npm-packages.yml) costruisce e prova gli otto binari x64 e arm64 per macOS, Windows e Linux, con glibc e musl per Linux. L’artefatto aggregato `unycast-npm-distribution` contiene il pacchetto portabile e i pacchetti nativi. Per un rilascio, conferma licenza e accesso allo scope npm `@tabloza`, usa la stessa versione per tutti gli archivi e pubblica prima i pacchetti nativi. Il workflow produce gli archivi senza pubblicarli.
