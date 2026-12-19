'use strict';
// End-to-end synthetic check after activation: one encrypted request over the
// PIN data plane to the supplier, confirmed on the supplier. Driven by
// `requester.cjs prove <settings.json>`; settings format in README.md.
const os = require('node:os');
const crypto = require('node:crypto');
const net = require('node:net');
const dgram = require('node:dgram');
const {spawnSync} = require('node:child_process');
const {once} = require('node:events');
const {setTimeout: pause} = require('node:timers/promises');
const {strict: assert} = require('node:assert');
const wire = require('./wire.cjs');
const envelopes = require('./envelopes.cjs');
const digest = value => crypto.createHash('sha256').update(value).digest('hex');
const guard = value => { if (!value) throw new Error('check failed'); };

function settings(file) {
  const value = JSON.parse(envelopes.read(file, 0o600));
  assert.deepEqual(Object.keys(value).sort(), ['socksPort','supplierHost','supplierStatus']);
  const octets = typeof value.supplierHost === 'string' ? value.supplierHost.split('.') : [];
  assert(octets.length === 4 && octets.every(octet => /^(0|[1-9][0-9]{0,2})$/.test(octet) && Number(octet) <= 255));
  assert(Number.isInteger(value.socksPort) && value.socksPort > 0 && value.socksPort <= 65535);
  assert(Array.isArray(value.supplierStatus) && value.supplierStatus.length > 0);
  assert(value.supplierStatus.every(entry => typeof entry === 'string' && /^[^\x00-\x1f\x7f]{1,200}$/.test(entry)));
  return value;
}

async function proxy(tcp, udp, address, port) {
  const bytes = tcp[Symbol.asyncIterator]();
  async function exchange(query, length) {
    tcp.write(query);
    let result = Buffer.alloc(0);
    while (result.length < length) {
      const next = await bytes.next();
      guard(!next.done);
      result = Buffer.concat([result,next.value]);
    }
    guard(result.length === length && result[0] === 5 && result[1] === 0);
    return result;
  }
  await exchange(Buffer.of(5,1,0),2);
  const binding = await exchange(Buffer.of(5,3,0,1,0,0,0,0,0,0),10);
  guard(binding[3] === 1 && [0,127].includes(binding[4]));
  udp.connect(binding.readUInt16BE(8),'127.0.0.1');
  await once(udp,'connect');
  const header = Buffer.of(0,0,0,1,...address.split('.').map(Number),port>>8,port&255);
  const queue = [];
  let wake;
  udp.on('message',packet=>{
    if (!packet.subarray(0,10).equals(header) || packet.length>2048 || queue.length>=256) return;
    queue.push(packet.subarray(10));
    if (wake) wake();
  });
  return {
    send(type, packet) { udp.send(Buffer.concat([header,Buffer.of(type),packet])); },
    async receive(deadline) {
      while (!queue.length) {
        guard(deadline > Date.now());
        await new Promise((resolve,reject)=>{
          const timeout = setTimeout(()=>reject(new Error('timeout')),deadline-Date.now());
          wake = ()=>{ clearTimeout(timeout); wake = undefined; resolve(); };
        });
      }
      return queue.shift();
    }
  };
}

async function discover(socket,deviceID,privateKey,wgPubkey,peer,report) {
  const exchange = async (packet,field) => {
    const waiting = new Promise((resolve,reject)=>{
      const timeout = setTimeout(()=>reject(new Error('timeout')),8000);
      socket.onmessage = event=>{
        try {
          const message = JSON.parse(event.data);
          if (message[field]) { clearTimeout(timeout); resolve(message[field]); }
        } catch { clearTimeout(timeout); reject(new Error('invalid')); }
      };
    });
    socket.send(JSON.stringify(packet));
    return waiting;
  };
  const roster = await exchange({discover:{requestingNodeID:crypto.randomUUID()}},'discoverResponse');
  guard(!roster.peers.some(member=>member.nodeID===deviceID || member.wgPublicKey===wgPubkey));
  guard(roster.peers.some(member=>member.nodeID===peer.deviceId && member.wgPublicKey===peer.wgPubkey && member.capabilities.isAvailable===true));
  const hardware = {chipFamily:'unknown',chipName:os.type(),totalRAMGB:0,gpuCoreCount:0,memoryBandwidthGBs:0,tier:4};
  const capabilities = {hardware,isAvailable:false,loadedModels:[],maxModelSizeGB:0};
  const signature = crypto.sign(null,Buffer.from(deviceID),privateKey).toString('hex');
  report('Gateway sync verified. Relay registration requested, acknowledgement unconfirmed.');
  const result = await exchange({register:{nodeID:deviceID,publicKey:deviceID,wgPublicKey:wgPubkey,displayName:'PIN requester',capabilities,signature}},'registerAck');
  guard(result.nodeID === deviceID);
}

async function proof({deviceID, privateKey, agreement, wgPubkey, signed, peer, step, report=()=>{}}, {supplierHost:address, socksPort, supplierStatus}) {
  const expected = {network:digest(signed.netmap.pinId),gateway:digest(signed.gatewayPubkey),requester:digest(deviceID),supplier:digest(peer.deviceId),requesterKey:digest(wgPubkey),supplierKey:digest(peer.wgPubkey)};
  function status(receipt='') {
    const result = spawnSync(supplierStatus[0],supplierStatus.slice(1),{input:JSON.stringify({...expected,receipt}),timeout:14000,encoding:'utf8'});
    guard(result.status===0);
    const value = JSON.parse(result.stdout);
    guard(['connected','known','confirmed'].every(field=>typeof value[field]==='boolean'));
    return value;
  }
  step('compare signed rosters on both devices');
  guard(!status().connected);
  const endpoints = peer.endpoints.filter(endpoint=>endpoint.kind==='lan' && endpoint.addr.startsWith(address+':'));
  guard(endpoints.length===1);
  const port = Number(endpoints[0].addr.split(':')[1]);
  guard(Number.isInteger(port) && port>1024 && port<=65535);
  const handshake = wire.start(agreement,peer.wgPubkey);
  const socket = new WebSocket('wss://relay.teale.com/ws');
  let tcp, udp;
  try {
    step('Teale requester discovery');
    await once(socket,'open',{signal:AbortSignal.timeout(10000)});
    await discover(socket,deviceID,privateKey,wgPubkey,peer,report);
    report('Gateway sync and relay registration verified. No inference requested.');
    step('supplier sees requester');
    const limit = Date.now()+70000;
    while (!status().known) {
      guard(Date.now()<limit && socket.readyState===1);
      await pause(4500);
    }
    step('private device transport');
    tcp = net.createConnection(socksPort,'127.0.0.1');
    tcp.setTimeout(100000,()=>tcp.destroy());
    udp = dgram.createSocket('udp4');
    const path = await proxy(tcp,udp,address,port);
    step('PIN handshake');
    path.send(1,handshake.message);
    const response = await path.receive(Date.now()+10000);
    guard(response[0]===2);
    const channel = handshake.finish(response.subarray(1));
    step('confirm authenticated requester on supplier');
    guard(status().connected && socket.readyState===1 && Math.abs(Date.now()/1000-signed.netmap.issuedAt)<150);
    const requestID = crypto.randomUUID();
    const request = {model:peer.loadedModels[0],messages:[{role:'user',content:'What is 19 plus 23? Reply only with the two digits. /no_think'}],temperature:0,max_tokens:64,stream:true};
    const json = Buffer.from(JSON.stringify({inferenceRequest:{_0:{requestID,streaming:true,request}}}));
    guard(json.length<1096);
    const size = Buffer.alloc(4);
    size.writeUInt32BE(json.length);
    step('single encrypted synthetic PIN request');
    const started = Date.now();
    report('Synthetic inference requested. Supplier completion unconfirmed.');
    path.send(4,channel.seal(Buffer.concat([size,json])));
    let text = '';
    for (;;) {
      const incoming = await path.receive(started+60000);
      if (incoming.length===1 && incoming[0]===3) continue;
      guard(incoming[0]===4);
      const payload = channel.open(incoming.subarray(1));
      guard(payload.length===payload.readUInt32BE()+4);
      const message = JSON.parse(payload.subarray(4));
      if (message.heartbeat || message.heartbeatAck) continue;
      const content = message.inferenceChunk?._0 || message.inferenceComplete?._0;
      guard(content?.requestID.toLowerCase()===requestID);
      if (message.inferenceComplete) break;
      text += content.chunk.choices?.[0]?.delta?.content || '';
    }
    const elapsed = Date.now()-started;
    step('verify supplier PIN receipt and synthetic result');
    const receipt = status(requestID);
    if (receipt.confirmed) report('Supplier confirmed one synthetic request. Answer verification did not finish.');
    const correct=text.replace(/<think>[\s\S]*?<\/think>/g,'').trim()==='42';
    guard(receipt.confirmed && correct);
    console.log('PIN receipt exactly once:',receipt.confirmed,'correct answer:',correct,'request ms:',elapsed);
  } finally {
    socket.close();
    tcp?.destroy();
    udp?.close();
  }
}

module.exports = {settings, proof};
