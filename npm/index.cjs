'use strict';

const { platform, arch, report } = require('node:process');
const { optionalDependencies } = require('./package.json');

function codedError(code, message, cause) {
  return Object.assign(new Error(message, { cause }), { code });
}

function loadBinding() {
  const libc = platform === 'linux'
    ? (report.getReport().header.glibcVersionRuntime ? '-gnu' : '-musl')
    : '';
  const name = '@tabloza/unycast-' + platform + '-' + arch + libc;
  if (!Object.hasOwn(optionalDependencies, name)) {
    throw codedError('UnsupportedPlatform', 'No UnyCast binary is available for ' + platform + '/' + arch + libc);
  }

  let bindingPath;
  try {
    bindingPath = require.resolve(name);
  } catch (error) {
    if (error.code !== 'MODULE_NOT_FOUND') throw error;
    throw codedError('MissingNativeBinding', 'Install the optional platform package ' + name, error);
  }
  return require(bindingPath);
}

const binding = loadBinding();

function rethrow(error) {
  const details = /^\[UnyCast:([A-Za-z]+)\] (.*)$/s.exec(error.message);
  if (!details) throw error;
  throw codedError(details[1], details[2], error);
}

function nativeCall(operation) {
  try {
    const result = operation();
    return result instanceof Promise ? result.catch(rethrow) : result;
  } catch (error) {
    return rethrow(error);
  }
}

function milliseconds(value, maximum, name) {
  if (!Number.isSafeInteger(value) || value < 1 || value > maximum) {
    throw codedError('InvalidSource', name + ' must be an integer from 1 to ' + maximum);
  }
  return value;
}

async function discover({ timeoutMs = 4000 } = {}) {
  return nativeCall(() => binding.discover(milliseconds(timeoutMs, 30_000, 'timeoutMs')));
}

function options(device, mode = 'media') {
  return nativeCall(() => binding.options(device, mode));
}

async function probeMedia(endpoint) {
  return nativeCall(() => binding.probeMedia(endpoint));
}

/** `replaceRunningApp` (Google Cast) only after the user agreed to stop the running app. */
async function play(endpoint, { url, mimeType }, { replaceRunningApp = false, airplayCredentials } = {}) {
  const session = await nativeCall(() => binding.play(endpoint, url, mimeType, Boolean(replaceRunningApp), airplayCredentials));
  return Object.freeze({
    endpointId: session.endpointId,
    protocol: session.protocol,
    async status() {
      return nativeCall(() => session.status());
    },
    async stop() {
      return nativeCall(() => session.stop());
    },
  });
}

function micros(value, name) {
  if (!Number.isSafeInteger(value) || value < 0) {
    throw codedError('InvalidSource', name + ' must be a non-negative integer number of microseconds');
  }
  return value;
}

function bytes(data) {
  if (Buffer.isBuffer(data)) return data;
  if (data instanceof Uint8Array) return Buffer.from(data.buffer, data.byteOffset, data.byteLength);
  throw codedError('InvalidSource', 'Media data must be a Buffer or Uint8Array');
}

function wrapSession(session) {
  return Object.freeze({
    endpointId: session.endpointId,
    protocol: session.protocol,
    async status() {
      return nativeCall(() => session.status());
    },
    async stop() {
      return nativeCall(() => session.stop());
    },
  });
}

/**
 * Live stream on the LAN fed with encoded media: H.264 access units (Annex B, no B-frames)
 * and AAC-LC ADTS frames, each with its presentation time in microseconds.
 */
function createStream({ segmentMs = 2000, window = 8 } = {}) {
  const native = nativeCall(() => binding.createStream(milliseconds(segmentMs, 10_000, 'segmentMs'), window));
  return Object.freeze({
    pushVideo(data, ptsUs, keyframe = false) {
      return nativeCall(() => native.pushVideo(bytes(data), micros(ptsUs, 'ptsUs'), Boolean(keyframe)));
    },
    pushAudio(data, ptsUs) {
      return nativeCall(() => native.pushAudio(bytes(data), micros(ptsUs, 'ptsUs')));
    },
    async waitReady({ segments = 3, timeoutMs = 20_000 } = {}) {
      return nativeCall(() => native.waitReady(segments, milliseconds(timeoutMs, 120_000, 'timeoutMs')));
    },
    stats() {
      return nativeCall(() => native.stats());
    },
    takeKeyframeRequest() {
      return nativeCall(() => native.takeKeyframeRequest());
    },
    close() {
      return nativeCall(() => native.close());
    },
    native,
  });
}

/** Show a live stream on the selected receiver. `replaceRunningApp` only after the user agreed. */
async function mirror(endpoint, stream, {
  replaceRunningApp = false, transport = 'auto', airplayCredentials, airplayPassword, targetDelayMs,
} = {}) {
  if (targetDelayMs !== undefined) milliseconds(targetDelayMs, 2000, 'targetDelayMs');
  const session = await nativeCall(() => stream.native.mirror(
    endpoint, Boolean(replaceRunningApp), String(transport), airplayCredentials, targetDelayMs, airplayPassword,
  ));
  return wrapSession(session);
}

/**
 * Make an AirPlay TV show its pairing code. `finish(code)` returns the credentials to pass as
 * `airplayCredentials`: they hold a private key, store them like a password.
 */
async function airplayPairStart(endpoint) {
  const pairing = await nativeCall(() => binding.airplayPairStart(endpoint));
  return Object.freeze({
    async finish(code) {
      return nativeCall(() => pairing.finish(String(code)));
    },
  });
}

function watch({ scanTimeoutMs = 4000, intervalMs = 2000 } = {}) {
  const nativeWatch = nativeCall(() => binding.watch(
    milliseconds(scanTimeoutMs, 30_000, 'scanTimeoutMs'),
    milliseconds(intervalMs, 60_000, 'intervalMs'),
  ));
  return {
    async next(timeoutMs = 8000) {
      return nativeCall(() => nativeWatch.next(milliseconds(timeoutMs, 60_000, 'timeoutMs')));
    },
    async stop() {
      return nativeCall(() => nativeWatch.stop());
    },
  };
}

module.exports = { discover, options, probeMedia, play, watch, createStream, mirror, airplayPairStart };
