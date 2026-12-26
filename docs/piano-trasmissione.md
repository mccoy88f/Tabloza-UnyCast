# Piano · trasmissione audio/video verso le TV

**Stato** — 3 dicembre 2026: per Google Cast fatti i passi 1, 2, 3, 5, 6, 7 e la **fase 2 (Cast Streaming, ~0,5 s)**; **fase 3 AirPlay** fatta per i video da URL e l'HLS live (~2,5 s), la duplicazione AirPlay 2 per le TV senza FairPlay è provata su una Samsung TU7000 (25 dicembre 2026). Restano DLNA live (passo 4) e l'integrazione in Companion (8). Vedi [STATUS](STATUS.md).
Completa le voci M2 («server media locale») e M3–M5 («acquisizione dedicata») della
[roadmap](ROADMAP.md). Primo utilizzatore: Tabloza Companion, che deve mandare lo Schermo
evento su una TV come fanno Chrome («Trasmetti scheda») e AirPlay.

## 1. Cosa fa oggi il codice

| Parte | Cosa c'è | Dove | Limite per la trasmissione |
|---|---|---|---|
| Modelli | `Protocol`, `Mode { Web, Media, Mirror }`, `Support`, `Endpoint`, `CastError` | `cast-core/src/lib.rs` | `Mirror` esiste solo come valore |
| Sorgente media | `MediaSource { url, mime }`; URL HTTP(S) senza credenziali; MIME solo `audio/*`, `video/*`, `image/*` | `cast-core/src/media.rs` | **Rifiuta** `application/x-mpegURL` (HLS): una playlist live non passa la validazione |
| Discovery | mDNS Cast e AirPlay, SSDP DLNA, snapshot e `watch` | `cast-discovery` | Cast e AirPlay annunciano `Mirror` con supporto `Unknown` |
| Scelta | `options(device, mode)` → `Experimental` solo per `Mode::Media` su Cast e DLNA | `unycast/src/lib.rs:26` | `Mirror` sempre `Unsupported` (test a riga 181) |
| Google Cast | Canale TLS + protobuf; `LAUNCH` del Default Media Receiver, `LOAD` con `streamType: "BUFFERED"`, stato e `STOP` della sola sessione propria | `cast-google/src/lib.rs`, `channel.rs` | Una connessione **per operazione**, nessun canale persistente; heartbeat solo durante una richiesta; solo payload JSON (`payload_type 0`), frame ≤ 64 KiB; niente `LIVE` |
| DLNA | Descrittore, `SetAVTransportURI` + `Play`, stato, `Stop` condizionato; DIDL con `protocolInfo="http-get:*:<mime>:*"` | `cast-dlna/src/lib.rs` | Nessun flag `DLNA.ORG_*` per contenuti live; nessuna lettura di `ConnectionManager/GetProtocolInfo` (formati accettati dalla TV) |
| Node | `discover`, `options`, `probeMedia`, `play`, `watch`; lavoro su `spawn_blocking`, `Session` in `Arc<Mutex>` | `unycast-node/src/lib.rs`, `npm/index.d.*` | Nessuna API per inviare audio/video |
| CLI | `discover`, `media probe/play`, `dlna probe/play` | `cast-cli/src/main.rs` | Riproduce solo URL esistenti |
| Qualità | 25 test Rust, CI fmt/clippy/test/build su Linux, macOS, Windows; pacchetti npm per 8 target; dipendenze con versione fissata (`=`) | `.github/workflows` | Nessun test di flusso o di temporizzazione |

**Conclusione.** La libreria sa trovare una TV e dirle «riproduci questo URL». Mancano tre cose:
un **flusso** da dare alla TV (impacchettamento + server in LAN), la **trasmissione a bassa
latenza** di Google Cast e un'**API** per l'host che produce audio e video.

## 2. Principio di architettura

La libreria **trasmette**, l'host **cattura e codifica**.

- Catturare una finestra e il suo audio dipende dal sistema e dal framework: Electron cattura le
  proprie finestre meglio di qualunque libreria esterna, e con WebCodecs usa l'encoder hardware
  (VideoToolbox, Media Foundation) senza ffmpeg.
- La libreria riceve **frame già codificati** (H.264 + AAC, poi Opus) con i loro tempi e si occupa
  di impacchettarli, servirli e controllare la TV. Resta piccola, testabile e senza codec nativi.
- Una cattura dentro la libreria (crate opzionale `cast-capture`) si valuta dopo, solo se serve a
  host diversi da Electron (§8).

```
Host (Companion)                    UnyCast
 cattura → codifica H.264/AAC ──► StreamSink ─┬─ MPEG‑TS live su HTTP ─► DLNA (SetAVTransportURI)
                                              ├─ HLS live (segmenti)  ─► Cast Default Media Receiver (LOAD LIVE)
                                              └─ RTP Cast Streaming   ─► Cast ricevitore di duplicazione   (fase 2)
```

## 3. Fase 1 · Flusso in LAN (Cast e DLNA, latenza 2–10 s)

### 3.1 Nuovo crate `cast-stream`

| Componente | Contenuto | Test |
|---|---|---|
| Ingresso | `StreamSink::new(config)`: video H.264 (Annex B, SPS/PPS dal primo keyframe), audio AAC‑LC (ADTS o raw + AudioSpecificConfig); tempi in microsecondi; `push_video(&[u8], pts, keyframe)`, `push_audio(&[u8], pts)` | Rifiuto di tempi non crescenti, di un primo frame non chiave, di configurazioni mancanti |
| Muxer MPEG‑TS | PAT/PMT, PES video e audio, PCR, contatori di continuità, ripetizione PAT/PMT a ogni keyframe | Confronto byte‑per‑byte con fixture; verifica manuale con `ffprobe` documentata (non dipendenza) |
| Buffer | Ring dall'ultimo keyframe: chi si collega parte sempre da un'immagine completa; limite di memoria configurabile | Ingresso di un client a metà GOP |
| Segmenter HLS | Segmenti TS da ~1 s allineati ai keyframe, playlist live a finestra scorrevole (`#EXT-X-TARGETDURATION`, `#EXT-X-MEDIA-SEQUENCE`) | Playlist valida dopo N segmenti; nessun segmento oltre la finestra |
| Server HTTP | Ascolta sull'IP LAN scelto (porta effimera); percorso con token casuale non indovinabile; risponde **solo** a IP privati/link‑local; `GET /live.ts` (chunked, MPEG‑TS continuo) e `GET /live.m3u8` + segmenti; `HEAD` e `Range` minimi richiesti da alcune TV; più client contemporanei | Loopback: due client, client lento (scarta senza bloccare l'ingresso), richiesta da IP pubblico rifiutata |
| Scelta dell'interfaccia | IP locale verso il ricevitore (socket UDP «connect» verso l'IP della TV, nessun pacchetto inviato) | IP di loopback e LAN simulati |

Dipendenze: muxer e segmenter scritti in casa (formato piccolo e stabile, licenza nostra);
server su `std::net` con thread come il resto della libreria, oppure `tiny_http` se l'audit lo
accetta. Niente runtime asincrono nuovo.

### 3.2 Modifiche ai crate esistenti

- **`cast-core`**: `MediaSource` accetta `application/x-mpegURL`, `application/vnd.apple.mpegurl`
  e `video/mp2t`; nuovo campo `kind: Buffered | Live`.
- **`cast-google`**: `LOAD` con `streamType: "LIVE"` per i flussi live; la stessa gestione dei
  conflitti di oggi (`SessionConflict` se c'è un'altra app, es. Spotify come nella prova del 02/12).
- **`cast-dlna`**: per i live, `protocolInfo` con `DLNA.ORG_OP=00;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=…`
  (streaming, senza seek); lettura di `ConnectionManager/GetProtocolInfo` per scegliere
  `video/mp2t` o `video/vnd.dlna.mpeg-tts` secondo ciò che la TV dichiara.
- **`unycast`**: `options(device, Mode::Mirror)` → `Experimental` per Cast e DLNA quando il crate
  è presente; nuova funzione `mirror(endpoint, &Stream) -> Session` che sceglie HLS (Cast) o
  MPEG‑TS (DLNA), costruisce l'URL sull'interfaccia giusta e riusa `play`.
- **`unycast-node`**: `createStream({ video, audio })` → oggetto con `pushVideo(buffer, ptsUs,
  keyframe)`, `pushAudio(buffer, ptsUs)`, `stats()`, `close()`; `mirror(endpoint, stream)` →
  `Session`. I `Buffer` passano senza copie extra; se il consumo è lento si scartano i frame non
  chiave e `stats()` lo dice. Tipi TypeScript aggiornati.
- **`cast-cli`**: `unycast stream file.ts ENDPOINT_ID --json` ripete in loop un file TS come se
  fosse live, per provare le TV senza un host (il file di prova si genera con ffmpeg, istruzioni
  nella documentazione).

### 3.3 Verifica fase 1

1. Test su loopback per ogni componente (§3.1) + ciclo completo Cast/DLNA simulato, come i test
   attuali di `cast-dlna` e `cast-google`.
2. Hardware: BRAVIA KD‑65XE8596 (Cast) e una TV DLNA reale; 30 minuti di flusso, **latenza misurata**
   (orologio a schermo), ricollegamento dopo un buco di rete, stop e ripartenza.
3. Node: smoke test npm che spinge frame sintetici e legge la playlist.

## 4. Fase 2 · Bassa latenza su Google Cast (< 0,5 s)

È il meccanismo di Chrome «Trasmetti scheda»: il mittente avvia il **ricevitore di duplicazione**
integrato nella TV, negozia i formati e invia RTP cifrato.

| Componente | Contenuto |
|---|---|
| Canale persistente | Oggi `Channel` si apre e si chiude a ogni operazione. Serve una connessione che resti aperta per tutta la trasmissione, con un thread lettore, heartbeat `PING/PONG` sempre attivo e messaggi correlati per `requestId` |
| Sessione | `LAUNCH` dell'app di duplicazione, negoziazione `OFFER`/`ANSWER` sul namespace di streaming, scelta di codec, risoluzione e bitrate |
| RTP/RTCP | Pacchettizzazione H.264 (o VP8) e Opus, cifratura AES con chiavi della sessione, report RTCP, richieste di keyframe e ritrasmissioni |
| Controllo | Adattamento del bitrate ai report, stop della sola sessione propria |
| API | `unycast::mirror` usa questo percorso quando la TV lo accetta, altrimenti la fase 1 |

Il protocollo non è documentato per terzi. **Spike prima di scrivere**: confrontare
`chromiacast` (già individuato nello spike 001) con l'implementazione di Chromium (Open
Screen, `cast/streaming`), verificando licenze, completezza e autenticazione del ricevitore.
L'host deve fornire anche **Opus** (WebCodecs `AudioEncoder` lo supporta).

## 5. Fase 3 · AirPlay (da studiare)

- **Video da URL** (Apple TV, TV con AirPlay 2): stesso flusso HLS della fase 1, se l'abbinamento
  richiesto dalla TV è praticabile senza componenti Apple.
- **Duplicazione AirPlay**: possibile sulle TV che non chiedono FairPlay (Samsung, LG, TCL), con
  abbinamento e cifratura: vedi [airplay2-sessione](airplay2-sessione.md). Provata su una Samsung TU7000.
  I Mac lo annunciano ma funzionano senza (macOS 26). Le Apple TV recenti sono da provare.

## 6. Ordine di lavoro

| Passo | Consegna | Esce quando |
|---|---|---|
| 1 | `cast-core`: MIME live e `kind` | Test verdi |
| 2 | `cast-stream`: ingresso, muxer TS, buffer | Fixture e test di ingresso a metà GOP |
| 3 | `cast-stream`: server HTTP + interfaccia LAN | Test loopback multi‑client e rifiuto IP esterni |
| 4 | DLNA live (`protocolInfo`, `GetProtocolInfo`) + `unycast::mirror` per DLNA | Prova su TV DLNA reale |
| 5 | Segmenter HLS + Cast `LIVE` | Prova su BRAVIA |
| 6 | CLI `stream` | Prova da riga di comando su entrambe |
| 7 | Node `createStream` / `mirror` + tipi + smoke npm | Pacchetti degli 8 target |
| 8 | Integrazione in Companion (repository Tabloza) | 30 min di Schermo su TV |
| 9 | Spike Cast Streaming → fase 2 | Decisione documentata |

Ogni passo aggiorna [STATUS.md](STATUS.md) con evidenze, come fatto finora.

## 7. Rischi

- **Latenza della fase 1** (2–10 s per buffer della TV): adatta a karaoke, tombola, classifiche;
  non a quiz e voti a tempo. Per questi serve la fase 2.
- **Compatibilità TV**: profili H.264 e AAC accettati variano; partire da H.264 High@4.1 1080p30
  e AAC‑LC 48 kHz stereo, le combinazioni più diffuse.
- **Rete del locale**: mDNS/SSDP e connessioni TV → PC bloccati su reti ospiti o con isolamento
  dei client; il server deve dare un errore chiaro se la TV non scarica il flusso.
- **Sicurezza**: il flusso è in chiaro sulla LAN (fase 1); token nel percorso e risposta solo a IP
  locali. Nessuna credenziale nell'URL, come già richiesto da `parse_media_url`.
- **Protocollo Cast Streaming** non documentato e soggetto a cambi lato Google.

## 8. Decisioni aperte

1. Server HTTP su `std::net` scritto in casa o `tiny_http` (audit e dimensioni).
2. Fase 2 basata su `chromiacast` o implementazione propria da Open Screen.
3. Cattura nella libreria (`cast-capture`) per host non Electron: rimandata finché non c'è un
   secondo host.
4. Titolare del copyright e pubblicazione npm dello scope `@tabloza` (già aperte in STATUS).
