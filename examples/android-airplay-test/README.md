# Prova AirPlay (Android)

APK **usa e getta** per provare UnyCast sulle TV con AirPlay, soprattutto le Samsung che chiedono un codice. Trova le TV, chiede il codice, ripete un filmato di prova (orologio in movimento, lampo bianco e bip insieme ogni secondo) e prepara un rapporto da inviare. Non cattura lo schermo.

| Ricevitore | Cosa prova |
|---|---|
| TV AirPlay 2 senza FairPlay, Mac, Apple TV recenti (da provare) | Duplicazione cifrata |
| AirPlay 1 | Video da indirizzo (HLS servito dal telefono) |
| Apple TV meno recenti con FairPlay | Solo il video da indirizzo, per verificare se parte |

Il rapporto contiene modello di telefono e TV, passaggi ed errori. Non contiene nomi, indirizzi IP, codici o chiavi. Le credenziali dell'abbinamento restano nell'app: «Dimentica gli abbinamenti» le cancella.

## Compilare

```sh
rustup target add aarch64-linux-android armv7-linux-androideabi
export ANDROID_HOME=/percorso/sdk ANDROID_NDK=/percorso/ndk   # piattaforma 35, build-tools 35.0.0, NDK r28
./build.sh                                                     # build/unycast-prova-airplay.apk
```

Servono anche `cargo`, un JDK 17 o successivo, `ffmpeg` e `zip`; lo script è per Linux. L'APK è firmato con una chiave di prova creata in `build/`: se cambia, disinstalla la versione precedente.
