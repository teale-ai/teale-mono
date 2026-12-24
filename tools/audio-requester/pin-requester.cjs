'use strict';
const crypto = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const root = path.join(os.homedir(), '.teale-pin-requester');
let stage = 'input';

function requireValid(ok) {
  if (!ok) throw new Error('invalid');
}

function stable(value) {
  if (Array.isArray(value)) return value.map(stable);
  if (!value || typeof value !== 'object') return value;
  return Object.fromEntries(Object.keys(value).sort().map(key => [key, stable(value[key])]));
}

function publicHex(key) {
  return crypto.createPublicKey(key).export({format:'der', type:'spki'}).subarray(-32).toString('hex');
}

function localKeys(create, directory=root) {
  stage = 'private device storage';
  const identity = path.join(directory, 'identity.json');
  if (create) fs.mkdirSync(directory, {mode:0o700});
  const folder = fs.lstatSync(directory);
  requireValid(folder.isDirectory() && folder.uid === process.getuid() && (folder.mode & 0o7777) === 0o700);
  if (create) {
    const generate = type => crypto.generateKeyPairSync(type).privateKey.export({type:'pkcs8',format:'pem'});
    fs.writeFileSync(identity, JSON.stringify({sign:generate('ed25519'), exchange:generate('x25519')}), {flag:'wx',mode:0o600});
  }
  const descriptor = fs.openSync(identity, fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW | fs.constants.O_NONBLOCK);
  try {
    const info = fs.fstatSync(descriptor);
    requireValid(info.isFile() && info.uid === process.getuid() && info.nlink === 1 && info.size < 2048 && (info.mode & 0o7777) === 0o600);
    const keys = JSON.parse(fs.readFileSync(descriptor, 'utf8'));
    const sign = crypto.createPrivateKey(keys.sign);
    const exchange = crypto.createPrivateKey(keys.exchange);
    requireValid(sign.asymmetricKeyType === 'ed25519' && exchange.asymmetricKeyType === 'x25519');
    return {sign, exchange, deviceID:publicHex(sign), wgPubkey:publicHex(exchange)};
  } finally {
    fs.closeSync(descriptor);
  }
}

async function gateway(route, token, body) {
  const headers = {'Content-Type':'application/json'};
  if (token) headers.Authorization = 'Bearer ' + token;
  const response = await fetch('https://gateway.teale.com/v1/' + route, {
    method:body ? 'POST':'GET', headers, redirect:'error', signal:AbortSignal.timeout(15000),
    body:body ? JSON.stringify(body):undefined
  });
  requireValid(response.ok);
  return response.json();
}

function argumentsFor(args) {
  const [action, label, file] = args;
  requireValid(['init','fingerprint','status','join','sync','request','accept'].includes(action));
  const sealed = ['request','accept'].includes(action);
  requireValid(args.length === (sealed ? 3 : action==='join' ? 2 : 1));
  if (sealed || action==='join') require('./pin-envelopes.cjs').checkLabel(label);
  return {action, label, file, sealed};
}

async function run() {
  const {action, label, file, sealed} = argumentsFor(process.argv.slice(2));
  const envelopes = require('./pin-envelopes.cjs');
  let address;
  if (!['init', 'fingerprint'].includes(action)) {
    address = JSON.parse(envelopes.read(path.join(root, 'enrollment-public.json')));
    envelopes.contact(address);
    envelopes.checkLabel(address.network);
    envelopes.checkLabel(address.purpose);
  }
  const keys = localKeys(action === 'init');
  const {sign, deviceID, wgPubkey} = keys;
  if (action === 'init') {
    console.log('Created a local requester identity. No network calls.');
    return;
  }
  if (action === 'fingerprint') {
    console.log(crypto.createHash('sha256').update(deviceID, 'ascii').digest('hex').slice(0,32));
    return;
  }
  let invite;
  const binding = path.join(root,'network.json');
  if (sealed) {
    stage = 'sealed enrollment';
    if (action === 'request') {
      const packet = envelopes.request(root,keys,address,label);
      envelopes.save(file,packet);
      console.log('Sealed request saved. Device fingerprint:',envelopes.fingerprint(deviceID));
      return;
    }
    invite = envelopes.invitation(root,keys,address,label,envelopes.read(file));
    envelopes.checkKey(invite.supplier);
    const expected = JSON.stringify({pinId:invite.pinId,supplier:invite.supplier});
    if (!fs.existsSync(binding)) envelopes.save(binding,expected);
    requireValid(envelopes.read(binding,0o600).toString()===expected);
  }
  stage = 'device authentication';
  const challenge = await gateway('auth/device/challenge', null, {deviceID});
  const nonce = Buffer.from(challenge.nonce, 'base64');
  requireValid(nonce.length === 32 && challenge.expiresAt > Date.now()/1000);
  const signature = crypto.sign(null, nonce, sign).toString('hex');
  const {token} = await gateway('auth/device/exchange', null, {deviceID, nonce:challenge.nonce, signature});
  requireValid(typeof token === 'string' && token.length > 0);
  const inspect = async () => {
    stage = 'membership';
    const records = await gateway('pins', token);
    requireValid(records.staff.length === 0 && records.memberships.length <= 1);
    const [member] = records.memberships;
    if (member) requireValid(member.name === address.network && /^[0-9a-f-]{36}$/.test(member.pinId));
    return member;
  };
  let member = await inspect();
  if (action === 'accept') {
    stage = 'sealed join';
    requireValid(!member);
    await gateway('pins/join', token, {joinCode:invite.joinCode, nodePubkey:deviceID, displayName:label});
    member = await inspect();
    requireValid(member?.status==='pending' && member.pinId===invite.pinId);
  } else if (action === 'join') {
    stage = 'protected enrollment';
    requireValid(!member && fs.fstatSync(0).isFIFO());
    const input = Buffer.alloc(16);
    let used = 0;
    while (used < input.length) {
      const count = fs.readSync(0, input, used, input.length - used, null);
      if (!count) break;
      used += count;
    }
    const joinCode = input.subarray(0,used).toString('utf8').replace(/\n$/, '');
    input.fill(0);
    requireValid(/^[A-Z0-9]{4}-[A-Z0-9]{4}-[A-Z0-9]{2}$/.test(joinCode));
    await gateway('pins/join', token, {joinCode, nodePubkey:deviceID, displayName:label});
    member = await inspect();
    requireValid(member?.status === 'pending');
  }
  if (action === 'sync') {
    stage = 'requester verification';
    requireValid(member?.status === 'active');
    const response = await gateway(`pins/${member.pinId}/sync`, token, {endpoints:[],wgPubkey,loadedModels:[],offersExit:false});
    requireValid(response.membership === 'active' && response.settings?.dinContributionDefault === false && response.settings?.priorityPolicy === 'pin_first');
    const signed = response.netmap;
    const key = crypto.createPublicKey({key:Buffer.concat([Buffer.from('302a300506032b6570032100','hex'), Buffer.from(signed.gatewayPubkey,'hex')]),type:'spki',format:'der'});
    const map = signed.netmap;
    requireValid(crypto.verify(null, Buffer.from(JSON.stringify(stable(map))), key, Buffer.from(signed.signature,'hex')));
    requireValid(map.pinId === member.pinId && map.name === address.network && Math.abs(Date.now()/1000-map.issuedAt)<120);
    if (fs.existsSync(binding)) {
      const expected=JSON.parse(require('./pin-envelopes.cjs').read(binding,0o600));
      requireValid(map.pinId===expected.pinId && map.members.filter(row=>row.deviceId===expected.supplier && row.nodePubkey===expected.supplier && row.servesModels===true && row.disabled===false).length===1);
    }
    const matches = map.members.filter(row=>row.deviceId===deviceID);
    requireValid(matches.length===1 && matches[0].nodePubkey===deviceID && matches[0].wgPubkey===wgPubkey && matches[0].disabled===false && matches[0].servesModels===false && [undefined,false].includes(matches[0].offersExit));
    console.log('Verified active requester only, no supply or exit.');
    return;
  }
  const status = member?.status || 'none';
  requireValid(['active','pending','disabled','none'].includes(status));
  console.log('PIN membership:',status);
}

module.exports={localKeys,argumentsFor};
if (require.main===module) run().catch(()=>{ console.error('Stopped at ' + stage); process.exitCode=1; });
