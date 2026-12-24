'use strict';
// Runs on the box being enrolled. Its identity and grant stay in
// ~/.teale-pin-requester; see README.md for the commands and their order.
const crypto = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const envelopes = require('./envelopes.cjs');
const root = path.join(os.homedir(), '.teale-pin-requester');
const argumentCount = {init:3, fingerprint:3, place:3, status:3, sync:3, join:4, prove:4, request:5, accept:5};
let stage = 'input';
let change;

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

// On a Mac, puts the grant where `teale transcribe` reads it:
// <home>/Library/Application Support/Teale/teale-audio-transcription.credential,
// <home> being the account record's folder, as the command takes it. Local
// only; it never replaces a file. A box's place belongs to the box.
function place({platform=process.platform, home=os.userInfo().homedir, directory=root, uid=process.getuid()}={}) {
  stage = 'credential place';
  requireValid(platform === 'darwin' && typeof home === 'string' && path.isAbsolute(home) && home === os.homedir());
  const grant = envelopes.read(path.join(directory, 'audio.next'), 0o400);
  let temporary;
  try {
    requireValid(/^[A-Za-z0-9_-]{42}[AEIMQUYcgkosw048]$/.test(grant.toString()));
    const support = path.join(home, 'Library', 'Application Support');
    requireValid(fs.lstatSync(path.dirname(support)).isDirectory() && fs.lstatSync(support).isDirectory());
    const folder = path.join(support, 'Teale');
    if (!fs.existsSync(folder) && !isLink(folder)) fs.mkdirSync(folder, {mode:0o700});
    const info = fs.lstatSync(folder);
    requireValid(info.isDirectory() && info.uid === uid && (info.mode & 0o022) === 0);
    const target = path.join(folder, 'teale-audio-transcription.credential');
    if (fs.existsSync(target) || isLink(target)) {
      const there = envelopes.read(target, 0o400);
      const same = there.equals(grant);
      there.fill(0);
      requireValid(same);
      return 'Audio credential already in place. No network calls.';
    }
    temporary = path.join(folder, '.teale-audio-transcription.credential.' + crypto.randomBytes(8).toString('hex'));
    const descriptor = fs.openSync(temporary, 'wx', 0o400);
    try {
      for (let done = 0; done < grant.length;) done += fs.writeSync(descriptor, grant, done, grant.length - done);
      const written = fs.fstatSync(descriptor);
      requireValid(written.size === grant.length && (written.mode & 0o7777) === 0o400);
      fs.fsyncSync(descriptor);
    } finally {
      fs.closeSync(descriptor);
    }
    // A rename would replace a file that stands there; a link never does.
    fs.linkSync(temporary, target);
    return 'Audio credential placed for teale transcribe. No network calls.';
  } finally {
    grant.fill(0);
    if (temporary) fs.rmSync(temporary, {force:true});
  }
}

function isLink(file) {
  try {
    return fs.lstatSync(file).isSymbolicLink();
  } catch (error) {
    if (error.code === 'ENOENT') return false;
    throw error;
  }
}

async function gateway(route, token, body) {
  const headers = {'Content-Type':'application/json'};
  if (token) headers.Authorization = 'Bearer ' + token;
  const response = await fetch('https://gateway.teale.com/v1/' + route, {
    method:body ? 'POST':'GET', headers, redirect:'error', signal:AbortSignal.timeout(15000),
    body:body ? JSON.stringify(body):undefined
  });
  requireValid(response.ok===true);
  return response.json();
}

async function run() {
  const [action, first, second] = process.argv.slice(2);
  requireValid(Object.hasOwn(argumentCount, action) && process.argv.length === argumentCount[action]);
  const sealed = ['request','accept'].includes(action);
  const label = sealed || action === 'join' ? envelopes.checkLabel(first) : undefined;
  const keys = localKeys(action === 'init');
  const {sign, deviceID, wgPubkey} = keys;
  if (action === 'init') {
    console.log('Created a local requester identity. No network calls.');
    return;
  }
  if (action === 'fingerprint') {
    console.log(envelopes.fingerprint(deviceID));
    return;
  }
  if (action === 'place') {
    console.log(place());
    return;
  }
  stage = 'operator contact';
  const address = envelopes.operatorContact(path.join(root,'enrollment-public.json'));
  const {network} = address;
  let invite, settings;
  const binding = path.join(root,'network.json');
  if (sealed) {
    stage = 'sealed enrollment';
    if (action === 'request') {
      const packet = envelopes.request(root,keys,address,label);
      envelopes.save(second,packet);
      console.log('Sealed request saved. Device fingerprint:',envelopes.fingerprint(deviceID));
      return;
    }
    invite = envelopes.invitation(root,keys,address,label,envelopes.read(second));
    envelopes.checkKey(invite.supplier);
    const expected = JSON.stringify({pinId:invite.pinId,supplier:invite.supplier});
    if (!fs.existsSync(binding)) envelopes.save(binding,expected);
    requireValid(envelopes.read(binding,0o600).toString()===expected);
    change={remote:'No join requested.',record:'Sealed invitation binding saved.'};
  }
  if (action === 'prove') {
    stage = 'proof settings';
    settings = require('./proof.cjs').settings(first);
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
    requireValid(Array.isArray(records.staff) && records.staff.length===0);
    requireValid(Array.isArray(records.memberships) && records.memberships.length<=1);
    const [member] = records.memberships;
    if (records.memberships.length) requireValid(member && ['active','pending','disabled'].includes(member.status) && member.name === network && /^[0-9a-f-]{36}$/.test(member.pinId));
    return member;
  };
  const join = async joinCode => {
    change={remote:'Join requested. Membership unconfirmed.',record:invite?'Sealed invitation binding saved.':'No invitation binding written.'};
    const reply=await gateway('pins/join', token, {joinCode,nodePubkey:deviceID,displayName:label});
    requireValid(reply.status==='submitted');
    change.remote='Join submitted. Pending membership unconfirmed.';
    return inspect();
  };
  let member = await inspect();
  if (action === 'accept') {
    stage = 'sealed join';
    requireValid(!member);
    member = await join(invite.joinCode);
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
    member = await join(joinCode);
    requireValid(member?.status === 'pending');
  }
  if (action === 'sync' || action === 'prove') {
    stage = 'requester verification';
    requireValid(member?.status === 'active');
    change={remote:'Device sync requested. Gateway changes unconfirmed.',record:'No sync result written locally.'};
    const response = await gateway(`pins/${member.pinId}/sync`, token, {endpoints:[],wgPubkey,loadedModels:[],offersExit:false});
    requireValid(response.membership === 'active' && response.settings?.dinContributionDefault === false && response.settings?.priorityPolicy === 'pin_first');
    change.remote='Gateway accepted device sync. Signed map verification did not finish.';
    const signed = response.netmap;
    const key = crypto.createPublicKey({key:Buffer.concat([Buffer.from('302a300506032b6570032100','hex'), Buffer.from(signed.gatewayPubkey,'hex')]),type:'spki',format:'der'});
    const map = signed.netmap;
    requireValid(crypto.verify(null, Buffer.from(JSON.stringify(stable(map))), key, Buffer.from(signed.signature,'hex')));
    requireValid(map.pinId === member.pinId && map.name === network && Math.abs(Date.now()/1000-map.issuedAt)<120);
    let supplier;
    if (fs.existsSync(binding)) {
      const expected=JSON.parse(envelopes.read(binding,0o600));
      const rows=map.members.filter(row=>row.deviceId===expected.supplier && row.nodePubkey===expected.supplier && row.servesModels===true && row.disabled===false);
      requireValid(map.pinId===expected.pinId && rows.length===1);
      supplier=rows[0];
    }
    const matches = map.members.filter(row=>row.deviceId===deviceID);
    requireValid(matches.length===1 && matches[0].nodePubkey===deviceID && matches[0].wgPubkey===wgPubkey && matches[0].disabled===false && matches[0].servesModels===false && [undefined,false].includes(matches[0].offersExit));
    if (action === 'sync') {
      console.log('Verified active requester only, no supply or exit.');
      return;
    }
    requireValid(supplier);
    change.remote='Gateway device sync verified. Supplier proof incomplete.';
    await require('./proof.cjs').proof({deviceID, privateKey:sign, agreement:keys.exchange, wgPubkey, signed, peer:supplier, step:name=>{ stage = name; }, report:state=>{change.remote=state;}}, settings);
    return;
  }
  const status = member ? member.status : 'none';
  console.log('Membership in '+network+':',status);
}

module.exports={localKeys,place};
if (require.main===module) run().catch(()=>{
  console.error('Stopped at '+stage);
  if (change) {
    console.error('Remote: '+change.remote);
    console.error('Local: '+change.record);
    console.error('Next: node requester.cjs status');
  }
  process.exitCode=1;
});
