'use strict';
// Operator check, no inference sent: the configured supplier is available on
// the relay, is in the gateway's allowed_node_ids and advertises audio
// transcription. With --private, it is also the
// supplier of the operator's PIN. Reads TEALE_PIN_OPERATOR_CONFIG (README.md).
// The audio constants are the protocol's (protocol/src/audio.rs).
const fs = require('node:fs');
const path = require('node:path');
const config = require('./config.cjs');
const {allowedNodes} = require('./operator.cjs');
const [flag, ...rest] = process.argv.slice(2);
const privateCheck = flag === '--private';
let expected;
try {
    if (rest.length || (flag !== undefined && !privateCheck)) throw Error();
    expected = config.load().supplier.deviceId;
    const fleet = fs.readFileSync(path.join(__dirname, '..', '..', 'gateway', 'gateway.toml'), 'utf8');
    if (!allowedNodes(fleet).includes(expected)) throw Error();
} catch {
    console.error('Usage: node discover.cjs [--private], with TEALE_PIN_OPERATOR_CONFIG set; its supplier must be in gateway/gateway.toml.');
    process.exit(1);
}
const connection = new WebSocket('wss://relay.teale.com/ws');
function fail() {
    console.error('Expected supplier availability or capabilities not verified.');
    process.exit(1);
}
const timeout = setTimeout(fail, 16000);
connection.onerror = fail;
connection.onopen = () => connection.send(JSON.stringify({discover: {requestingNodeID: crypto.randomUUID()}}));
connection.onmessage = async event => {
    try {
        const roster = JSON.parse(event.data)?.discoverResponse?.peers;
        if (!Array.isArray(roster)) return;
        const matches = roster.filter(peer => peer.nodeID === expected);
        if (matches.length !== 1) fail();
        const supplier = matches[0].capabilities;
        if (supplier.isAvailable !== true || ('onACPower' in supplier && supplier.onACPower !== true)) fail();
        const ready = supplier.audioCapabilities?.some(offer =>
            offer.capability === 'audio.transcribe.v1' && offer.model === 'whisper-large-v3-turbo' &&
            ['pt','en'].every(language => offer.languages.includes(language)));
        if (!ready) fail();
        if (privateCheck) {
            const {supplier: device, members} = await require('./operator.cjs').inventory(config.load());
            const record = members.filter(row => row.deviceId === device);
            if (device !== expected || record.length !== 1 || record[0].wgPubkey !== matches[0].wgPublicKey) fail();
            console.log('Verified matching private network and relay supplier identity.');
        }
        clearTimeout(timeout);
        console.log('Supplier available via the relay, Whisper Turbo pt/en advertised. No inference sent.');
        connection.close();
    } catch { fail(); }
};
