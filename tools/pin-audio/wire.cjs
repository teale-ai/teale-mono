'use strict';
// Noise_IK initiator for the PIN data plane (docs/pin-noise-protocol.md),
// checked against the golden vectors before every use.
const crypto = require('node:crypto');
const path = require('node:path');
const assert = require('node:assert/strict');
const empty = Buffer.alloc(0);
const concat = (...parts) => Buffer.concat(parts);
const hex = text => Buffer.from(text, 'hex');
const hash = (...pieces) => crypto.createHash('blake2s256').update(concat(...pieces)).digest();
const mac = (key, bytes) => crypto.createHmac('blake2s256', key).update(bytes).digest();
const rawPublic = secret => crypto.createPublicKey(secret).export({type:'spki', format:'der'}).subarray(-32);
const privateFrom = bytes => crypto.createPrivateKey({key:concat(hex('302e020100300506032b656e04220420'), bytes),type:'pkcs8',format:'der'});

function derive(secret, remote) {
  assert.equal(remote.length, 32);
  const publicKey = crypto.createPublicKey({key:concat(hex('302a300506032b656e032100'),remote), type:'spki',format:'der'});
  const shared = crypto.diffieHellman({privateKey:secret, publicKey});
  return Buffer.from(crypto.hkdfSync('sha256',shared,empty,empty,32));
}

function mix(key, input) {
  const seed = mac(key,input);
  const first = mac(seed, Buffer.of(1));
  return [first, mac(seed, concat(first,Buffer.of(2)))];
}

function transform(key, count, ad, data, opening=false) {
  const nonce = Buffer.alloc(12);
  nonce.writeBigUInt64LE(count,4);
  const make = opening ? crypto.createDecipheriv : crypto.createCipheriv;
  const cipher = make('chacha20-poly1305', key, nonce, {authTagLength:16});
  cipher.setAAD(ad);
  if (opening) {
    assert.ok(data.length >= 16);
    cipher.setAuthTag(data.subarray(-16));
    return concat(cipher.update(data.subarray(0,-16)),cipher.final());
  }
  return concat(cipher.update(data),cipher.final(),cipher.getAuthTag());
}

function initiate(local, remote, ephemeral, timestamp) {
  const protocol = hash(Buffer.from('Noise_IK_25519_ChaChaPoly_BLAKE2s'));
  const ephemeralPublic = rawPublic(ephemeral);
  const firstHash = hash(hash(protocol, remote),ephemeralPublic);
  const shared = derive(ephemeral,remote);
  const [chainOne, keyOne] = mix(protocol,shared);
  const sealedKey = transform(keyOne,0n,firstHash,rawPublic(local));
  const secondHash = hash(firstHash,sealedKey);
  const [chainTwo, keyTwo] = mix(chainOne,derive(local,remote));
  const sealedTime = transform(keyTwo,0n,secondHash,timestamp);
  const message = concat(ephemeralPublic,sealedKey,sealedTime);
  function finish(response) {
    assert.equal(response.length,60);
    const publicBytes = response.subarray(0,32);
    const thirdHash = hash(hash(secondHash,sealedTime),publicBytes);
    const [chainThree] = mix(chainTwo,derive(ephemeral,publicBytes));
    const [chainFour, keyFour] = mix(chainThree,shared);
    transform(keyFour,0n,thirdHash,response.subarray(32),true);
    const [sending, receiving] = mix(chainFour,empty);
    let sent = 0n;
    const seen = new Set();
    return {
      seal(data) {
        const counter = Buffer.alloc(8);
        counter.writeBigUInt64LE(sent);
        return concat(counter,transform(sending,sent++,empty,data));
      },
      open(packet) {
        assert.ok(packet.length >= 24);
        const count = packet.readBigUInt64LE();
        assert.ok(count < 256n && !seen.has(count));
        const plain = transform(receiving,count,empty,packet.subarray(8),true);
        seen.add(count);
        return plain;
      }
    };
  }
  return {message,finish};
}

function test() {
  const sample = require(path.join(__dirname,'..','..','protocol','tests','fixtures','noise_vectors.json'));
  const state = initiate(privateFrom(hex(sample.initiatorStaticPrivate)),hex(sample.responderStaticPublic),privateFrom(hex(sample.initiatorEphemeralPrivate)),hex(sample.initiatorHandshakePayload));
  assert.deepEqual(state.message,hex(sample.message1));
  const response = hex(sample.message2);
  const channel = state.finish(response);
  assert.deepEqual(channel.seal(Buffer.from('pin-vector-i2r')),hex(sample.transportI2R_0));
  assert.deepEqual(channel.seal(Buffer.from('pin-vector-i2r-again')),hex(sample.transportI2R_1));
  const reply = hex(sample.transportR2I_0);
  const corrupt = Buffer.from(reply);
  corrupt[10] ^= 1;
  assert.throws(()=>channel.open(corrupt));
  assert.equal(channel.open(reply).toString(),'pin-vector-r2i');
  assert.throws(()=>channel.open(reply));
  response[37] ^= 1;
  assert.throws(()=>state.finish(response));
}

function start(local,remote) {
  test();
  const now = Date.now();
  const timestamp = Buffer.alloc(12);
  timestamp.writeBigUInt64BE(BigInt(Math.floor(now/1000)));
  timestamp.writeUInt32BE(now%1000*1000000,8);
  return initiate(local,hex(remote),crypto.generateKeyPairSync('x25519').privateKey,timestamp);
}

module.exports = {start, test};
if (require.main === module) {
  test();
  console.log('Swift vectors match both directions; altered handshake, corrupted packet and replay rejected.');
}
