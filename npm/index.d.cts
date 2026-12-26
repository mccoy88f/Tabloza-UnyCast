export type Protocol = 'google-cast' | 'dlna' | 'air-play' | 'miracast' | 'webrtc';
export type Mode = 'media' | 'web' | 'mirror';
export type Support = 'supported' | 'experimental' | 'unknown' | 'unsupported';
export type PlaybackState = 'idle' | 'loading' | 'playing' | 'paused'
  | 'failed' | 'source-changed' | 'unknown';
export type StopOutcome = 'stopped' | 'already-idle' | 'source-changed';

export type CastErrorCode = 'DiscoveryDenied' | 'NetworkUnreachable' | 'Timeout'
  | 'UnsupportedMode' | 'InvalidEndpoint' | 'InvalidSource' | 'SessionConflict'
  | 'ReceiverRejected' | 'PairingRequired' | 'PasswordRequired' | 'Internal';

export interface CastError {
  code: CastErrorCode;
  message: string;
}

export interface Capability {
  mode: Mode;
  support: Support;
  audio: boolean | null;
  /** Why it is unsupported: `fair-play` = a screen that opens only through Apple FairPlay. */
  reason?: 'fair-play';
}

export interface Endpoint {
  protocol: Protocol;
  id: string;
  address: string;
  description_url?: string;
  capabilities: Capability[];
}

export interface Device {
  id: string;
  name: string;
  endpoints: Endpoint[];
}

export interface DiscoverySnapshot {
  devices: Device[];
  errors: { protocol: Protocol; error: CastError }[];
}

export interface CastingOption {
  endpoint: Endpoint;
  mode: Mode;
  support: Support;
}

export interface MediaSource {
  url: string;
  mimeType: string;
}

export interface Session {
  readonly endpointId: string;
  readonly protocol: Protocol;
  status(): Promise<PlaybackState>;
  stop(): Promise<StopOutcome>;
}

export interface DiscoveryWatch {
  next(timeoutMs?: number): Promise<DiscoverySnapshot | null>;
  stop(): Promise<void>;
}

export function discover(options?: { timeoutMs?: number }): Promise<DiscoverySnapshot>;
export function options(device: Device, mode?: Mode): CastingOption[];
export function probeMedia(endpoint: Endpoint): Promise<void>;
/** `replaceRunningApp` (Google Cast): stop another running app. Only after the user agreed. */
export function play(endpoint: Endpoint, source: MediaSource, options?: { replaceRunningApp?: boolean; airplayCredentials?: string }): Promise<Session>;
export function watch(options?: { scanTimeoutMs?: number; intervalMs?: number }): DiscoveryWatch;

export interface StreamStats {
  videoFrames: number;
  audioFrames: number;
  segments: number;
  requests: number;
}

/** Live stream served on the LAN, fed with encoded H.264 (Annex B, no B-frames) and AAC ADTS. */
export interface Stream {
  pushVideo(data: Uint8Array, ptsUs: number, keyframe?: boolean): void;
  pushAudio(data: Uint8Array, ptsUs: number): void;
  waitReady(options?: { segments?: number; timeoutMs?: number }): Promise<void>;
  stats(): StreamStats;
  /** True once when a receiver needs a keyframe: make the encoder produce one now. */
  takeKeyframeRequest(): boolean;
  close(): void;
}

export function createStream(options?: { segmentMs?: number; window?: number }): Stream;
/**
 * `transport`: 'auto' (Cast Streaming or AirPlay 2 mirroring, else HLS), 'streaming' or 'hls'.
 * `airplayCredentials`: from `airplayPairStart`. Without them a TV that wants a code fails with
 * `PairingRequired`. `airplayPassword`: password of the receiver, needed at every session; without
 * it a protected receiver fails with `PasswordRequired`. `targetDelayMs` (AirPlay 2, 50-2000, default 250): capture to playback.
 */
export function mirror(endpoint: Endpoint, stream: Stream, options?: { replaceRunningApp?: boolean; transport?: 'auto' | 'streaming' | 'hls'; airplayCredentials?: string; airplayPassword?: string; targetDelayMs?: number }): Promise<Session>;

export interface AirPlayPairing {
  /** Code shown on the TV. Returns credentials holding a private key: store them safely. */
  finish(code: string): Promise<string>;
}

/** Make an AirPlay TV show its pairing code. */
export function airplayPairStart(endpoint: Endpoint): Promise<AirPlayPairing>;
