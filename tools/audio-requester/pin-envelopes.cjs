'use strict';
const crypto = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const {spawnSync} = require('node:child_process');
const {strict: assert} = require('node:assert');
const sodium = `
import ctypes, sys
lib=ctypes.CDLL('libsodium.so.23')
if lib.sodium_init() < 0 or lib.crypto_box_sealbytes()!=48: sys.exit(1)
raw=sys.stdin.buffer.read(8193)
if not 32<len(raw)<=8192: sys.exit(1)
if sys.argv[1]=='seal':
    body=raw[32:]
    out=ctypes.create_string_buffer(len(body)+48)
    result=lib.crypto_box_seal(out,body,ctypes.c_ulonglong(len(body)),raw[:32])
elif sys.argv[1]=='open' and len(raw)>112:
    body=raw[64:]
    out=ctypes.create_string_buffer(len(body)-48)
    result=lib.crypto_box_seal_open(out,body,ctypes.c_ulonglong(len(body)),raw[:32],raw[32:64])
else: sys.exit(1)
if result: sys.exit(1)
sys.stdout.buffer.write(out.raw)
`;

function checkLabel(value) {
  assert(typeof value === 'string' && value.length > 0 && value === value.trim());
  assert(Buffer.byteLength(value) <= 128 && !/[\u0000-\u001f\u007f]/u.test(value));
  return value;
}

function checkKey(value) {
  assert.equal(typeof value, 'string');
  assert(/^[0-9a-f]{64}$/.test(value) && !/^0+$/.test(value));
  return value;
}

function digest(data) {
  return crypto.createHash('sha256').update(data).digest('hex');
}

function fingerprint(deviceID) {
  return digest(checkKey(deviceID)).slice(0,32);
}

function box(operation, ...buffers) {
  const input = Buffer.concat(buffers);
  const result = spawnSync('/usr/bin/python3', ['-I','-c',sodium,operation], {
    input, timeout:5000, maxBuffer:10000, env:{PATH:'/usr/bin:/bin'}
  });
  input.fill(0);
  assert.equal(result.status,0);
  return result.stdout;
}

function contact(keys) {
  return {deviceID:checkKey(keys.deviceID),wgPubkey:checkKey(keys.wgPubkey)};
}

function seal(keys, address, payload) {
  const body = Buffer.from(JSON.stringify({purpose:checkLabel(address.purpose),from:contact(keys),to:contact(address),payload}));
  const signed = Buffer.concat([crypto.sign(null,body,keys.sign),body]);
  return box('seal',Buffer.from(address.wgPubkey,'hex'),signed);
}

function unseal(keys, data, expected, purpose) {
  const secret = Buffer.from(keys.exchange.export({format:'jwk'}).d,'base64url');
  const signed = box('open',Buffer.from(checkKey(keys.wgPubkey),'hex'),secret,data);
  secret.fill(0);
  const body = signed.subarray(64);
  const record = JSON.parse(body);
  const from = contact(record.from);
  const publicKey = crypto.createPublicKey({format:'der',type:'spki',key:Buffer.from('302a300506032b6570032100'+from.deviceID,'hex')});
  assert(crypto.verify(null,body,publicKey,signed.subarray(0,64)));
  assert.equal(record.purpose,checkLabel(purpose));
  assert.deepEqual(record.to,contact(keys));
  if (typeof expected==='string') assert.equal(fingerprint(from.deviceID),expected);
  else assert.deepEqual(from,contact(expected));
  return {from,payload:record.payload};
}

function read(file, mode) {
  const fd=fs.openSync(file,fs.constants.O_RDONLY|fs.constants.O_NOFOLLOW|fs.constants.O_NONBLOCK);
  try {
    const info=fs.fstatSync(fd);
    assert(info.isFile() && info.uid===process.getuid() && info.nlink===1 && info.size>0 && info.size<=4096);
    if (mode!==undefined) assert.equal(info.mode&0o7777,mode);
    const data=fs.readFileSync(fd);
    assert.equal(data.length,info.size);
    return data;
  } finally { fs.closeSync(fd); }
}

function save(file, bytes, mode=0o600) {
  fs.writeFileSync(file,bytes,{mode,flag:'wx'});
}

function request(root,keys,address,label) {
  const grantPath=path.join(root,'audio.next');
  if (!fs.existsSync(grantPath)) save(grantPath,crypto.randomBytes(32).toString('base64url'),0o400);
  const grant=read(grantPath,0o400);
  assert(/^[A-Za-z0-9_-]{42}[AEIMQUYcgkosw048]$/.test(grant.toString()));
  const payload={action:'enroll',label,grant_sha256:digest(grant),created:Date.now()};
  grant.fill(0);
  return seal(keys,address,payload);
}

function validate(record,action,label,ttl) {
  const value=record.payload;
  assert(value.label===checkLabel(label) && value.action===action);
  assert(Number.isSafeInteger(value.created) && value.created<=Date.now()+30000 && Date.now()-value.created<ttl);
  return value;
}

function invitation(root,keys,address,label,data) {
  const value=validate(unseal(keys,data,address,address.purpose),'join',label,30*60*1000);
  assert.equal(value.grant_sha256,digest(read(path.join(root,'audio.next'),0o400)));
  assert(/^[A-Z0-9]{4}-[A-Z0-9]{4}-[A-Z0-9]{2}$/.test(value.joinCode));
  assert(/^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/.test(value.pinId));
  return value;
}

module.exports={checkLabel,checkKey,digest,fingerprint,contact,seal,unseal,read,save,request,validate,invitation};
