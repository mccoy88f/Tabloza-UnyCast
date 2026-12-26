'use strict';

const assert = require('node:assert/strict');
const http = require('node:http');
const { test } = require('node:test');
const unycast = require('@tabloza/unycast');

const airplay = {
  protocol: 'air-play',
  id: 'airplay',
  address: '127.0.0.1:7000',
  capabilities: [],
};

test('maps endpoints and typed failures across Node-API', async () => {
  const device = { id: 'test', name: 'Test receiver', endpoints: [airplay] };
  assert.deepEqual(unycast.options(device), [
    { endpoint: airplay, mode: 'media', support: 'experimental' },
  ]);
  assert.throws(() => unycast.options(device, 'invalid'), { code: 'UnsupportedMode' });
  await assert.rejects(unycast.discover({ timeoutMs: 1.5 }), { code: 'InvalidSource' });
  await assert.rejects(unycast.airplayPairStart({ ...airplay, protocol: 'google-cast' }), {
    code: 'UnsupportedMode',
  });
  const stream = unycast.createStream();
  try {
    await assert.rejects(unycast.mirror(airplay, stream, { targetDelayMs: 5000 }), {
      code: 'InvalidSource',
    });
    await assert.rejects(
      unycast.mirror(airplay, stream, { transport: 'streaming', airplayCredentials: 'x' }),
      { code: 'PairingRequired' },
    );
    await assert.rejects(
      unycast.mirror(airplay, stream, { transport: 'streaming', airplayPassword: 1 }),
    );
  } finally {
    stream.close();
  }
  await assert.rejects(unycast.probeMedia({}), { code: 'InvalidEndpoint' });
  await assert.rejects(
    unycast.play(airplay, { url: 'file:///video', mimeType: 'video/mp4' }),
    { code: 'InvalidSource' },
  );
});

test('discovers and closes a pending watch without blocking Node', { timeout: 8000 }, async () => {
  const snapshot = await unycast.discover({ timeoutMs: 30 });
  assert.ok(Array.isArray(snapshot.devices));
  assert.ok(Array.isArray(snapshot.errors));
  const monitor = unycast.watch({ scanTimeoutMs: 250, intervalMs: 1000 });
  try {
    assert.ok(Array.isArray((await monitor.next(4000)).devices));
    const pending = monitor.next(5000);
    await Promise.all([monitor.stop(), monitor.stop()]);
    assert.equal(await pending, null);
    assert.equal(await monitor.next(), null);
  } finally {
    await monitor.stop();
  }
});

test('probes, plays, queries and idempotently stops a simulated DLNA receiver', { timeout: 8000 }, async () => {
  let state = 'STOPPED';
  let uri = '';
  let stops = 0;
  const actions = [];
  const upnp = 'urn:schemas-upnp-org:service:AVTransport:1';
  const descriptor = '<root xmlns="urn:schemas-upnp-org:device-1-0"><device>'
    + '<deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>'
    + '<serviceList><service><serviceType>' + upnp + '</serviceType>'
    + '<controlURL>/control</controlURL></service></serviceList></device></root>';
  const server = http.createServer(async (request, response) => {
    response.setHeader('content-type', 'text/xml');
    if (request.url === '/renderer.xml' && request.method === 'GET') {
      response.end(descriptor);
      return;
    }
    const chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    const body = Buffer.concat(chunks).toString('utf8');
    const action = /#(\w+)"$/.exec(request.headers.soapaction ?? '')?.[1];
    actions.push(action);
    let data = '';
    switch (action) {
      case 'GetTransportInfo':
        data = '<CurrentTransportState>' + state + '</CurrentTransportState>'
          + '<CurrentTransportStatus>OK</CurrentTransportStatus><CurrentSpeed>1</CurrentSpeed>';
        break;
      case 'SetAVTransportURI':
        uri = /<CurrentURI>([^<]+)<\/CurrentURI>/.exec(body)?.[1];
        break;
      case 'GetMediaInfo':
        data = '<CurrentURI>' + uri + '</CurrentURI>';
        break;
      case 'Play':
        state = 'PLAYING';
        break;
      case 'Stop':
        state = 'STOPPED';
        stops += 1;
        break;
      default:
        response.writeHead(400).end();
        return;
    }
    response.end('<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">'
      + '<s:Body><u:' + action + 'Response xmlns:u="' + upnp + '">'
      + data + '</u:' + action + 'Response></s:Body></s:Envelope>');
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  try {
    const address = '127.0.0.1:' + server.address().port;
    const endpoint = {
      protocol: 'dlna',
      id: 'mock',
      address,
      description_url: 'http://' + address + '/renderer.xml',
      capabilities: [],
    };
    await unycast.probeMedia(endpoint);
    const session = await unycast.play(endpoint, {
      url: 'http://' + address + '/clip.mp4',
      mimeType: 'video/mp4',
    }, { replaceRunningApp: true });
    assert.equal(session.endpointId, 'mock');
    assert.equal(session.protocol, 'dlna');
    assert.equal(await session.status(), 'playing');
    assert.deepEqual(await Promise.all([session.stop(), session.stop()]), ['stopped', 'stopped']);
    assert.equal(stops, 1);
    assert.equal(await session.status(), 'idle');
    assert.ok(actions.includes('GetMediaInfo'));
  } finally {
    server.closeAllConnections();
    await new Promise((resolve) => server.close(resolve));
  }
});
