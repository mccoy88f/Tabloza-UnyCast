# UnyCast for Node.js and Electron

UnyCast discovers media receivers on a local network and exposes controls to the host application. The host chooses how to present receivers and which endpoint to use. The addon requires Node.js 22 or later. Load it in Electron's main or utility process.

| Protocol | Discovery | Playback |
|---|---|---|
| Google Cast | IPv4 mDNS | Experimental HTTP(S) media and live streams via the Default Media Receiver |
| DLNA | IPv4 SSDP | Experimental HTTP(S) media via AVTransport |
| AirPlay | IPv4 mDNS | Experimental media from a URL and live HLS on AirPlay 1 receivers; screen mirroring to AirPlay 2 TVs without FairPlay (tested on a Samsung TU7000) and to Macs (tested on macOS 26, accept the request on screen) |

## Use an endpoint selected by the host

```js
import { discover, options, probeMedia, play } from '@tabloza/unycast';

const snapshot = await discover({ timeoutMs: 4000 });
const candidates = snapshot.devices.flatMap((device) =>
  options(device, 'media')
    .filter((option) => option.support !== 'unsupported')
    .map(({ endpoint }) => ({ name: device.name, endpoint })),
);

// Present candidates in your application and use the exact endpoint selected.
async function startSelected(endpoint, mediaUrl) {
  await probeMedia(endpoint);
  return play(endpoint, { url: mediaUrl, mimeType: 'video/mp4' });
}
```

Use `session.status()` to query playback and `session.stop()` to stop it. Retain the session handle until stop completes. Releasing it performs no network I/O. Use a media URL the receiver can fetch directly. A successful probe confirms the control channel. Codec and file support depend on the receiver.

The computer that searches is not listed, even with its own AirPlay receiver on. Discovery reports individual provider errors in `snapshot.errors` and keeps the devices found by successful providers. Playback and probe failures reject with `error.code` and `error.message`. Other supported entry points include CommonJS `require('@tabloza/unycast')` and the exported TypeScript types.

## Stream live audio and video

The host encodes; UnyCast packages and serves. Push H.264 access units (Annex B, no B-frames) and AAC ADTS frames with microsecond timestamps, then show the stream on a Google Cast receiver.

```js
import { createStream, mirror } from '@tabloza/unycast';

const stream = createStream({ segmentMs: 2000, window: 8 });
// From your encoder (e.g. WebCodecs in Electron):
stream.pushVideo(accessUnit, ptsUs, isKeyframe);
stream.pushAudio(adtsFrame, ptsUs);

await stream.waitReady({ segments: 3 });
const session = await mirror(endpoint, stream, { replaceRunningApp: false });
// later
await session.stop();
stream.close();
```

On Google Cast, `mirror` uses Cast Streaming (the protocol behind Chrome «Cast tab»): about 0.5 s of delay and no player UI on the TV. It falls back to HLS (a few seconds) if the receiver refuses; `transport: 'streaming' | 'hls'` forces one. Poll `stream.takeKeyframeRequest()` and make your encoder emit a keyframe when it returns true. The HLS stream is served over HTTP to LAN addresses only. `replaceRunningApp: true` stops another app on the receiver: use it only after the user agreed.

## Monitor discovery

```js
import { watch } from '@tabloza/unycast';

const monitor = watch({ scanTimeoutMs: 4000, intervalMs: 2000 });
try {
  const snapshot = await monitor.next(8000);
  // A null result means the wait expired or the monitor was stopped.
} finally {
  await monitor.stop();
}
```

The monitor returns the latest completed snapshot. Stopping wakes pending readers and waits for the current scan to close. In Electron, pass discovery results and locally assigned session IDs through IPC. Keep the native session handles in the process that owns the addon.

## Platform packages

The package uses an optional native package for each target: macOS and Windows on x64 and arm64, and Linux glibc and musl on x64 and arm64. Keep optional dependencies enabled during install. A release must provide the platform package at the same version as this package.

Use Google Cast on a trusted LAN with explicitly selected receivers. The experimental Cast TLS connection does not authenticate receiver identity. Use media links without credentials or secret tokens. DLNA controllers share AVTransport state, and two controllers using the same URL can be indistinguishable.

## AirPlay 2 TVs that show a code

```js
import { airplayPairStart, mirror } from '@tabloza/unycast';

const pairing = await airplayPairStart(endpoint);       // the TV shows a code
const credentials = await pairing.finish(codeFromUser); // keep it like a password
const session = await mirror(endpoint, stream, { airplayCredentials: credentials });
```

`mirror` fails with `PairingRequired` when the TV wants a code and has no valid pairing. It fails with `PasswordRequired` when the receiver (a Mac, for example) is protected by a password: ask the user and pass `airplayPassword` at every session, a saved pairing does not replace it. A wrong password gives `ReceiverRejected`. The TV reads the sender's clock over UDP: allow incoming UDP in the firewall (ports 7880-7889 are tried first), or `status` fails with `NetworkUnreachable`. `targetDelayMs` (default 250) can be raised if the TV drops pictures or sound.
