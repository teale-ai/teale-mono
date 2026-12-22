'use strict';
// The operator configuration file: everything that differs between operators.
// Format: README.md; synthetic example: operator.example.json.
const path = require('node:path');
const {strict: assert} = require('node:assert');
const envelopes = require('./envelopes.cjs');

function text(value) {
  assert(typeof value === 'string' && /^[^\x00-\x1f\x7f]{1,200}$/.test(value));
  return value;
}

function fields(value, names) {
  assert(value && typeof value === 'object' && !Array.isArray(value));
  assert.deepEqual(Object.keys(value).sort(), [...names].sort());
  return value;
}

function list(value, check, least=1) {
  assert(Array.isArray(value) && value.length >= least && value.length <= 32);
  value.forEach(entry => check(entry));
  return value;
}

// The shared Qwen Macs: 0 to 4 {name, deviceId}, names and ids distinct.
function qwen(value=[]) {
  assert(Array.isArray(value) && value.length <= 4);
  const entries = value.map(entry => {
    fields(entry, ['name','deviceId']);
    return {name: text(entry.name), deviceId: envelopes.checkKey(entry.deviceId)};
  });
  assert(new Set(entries.map(entry => entry.name)).size === entries.length);
  assert(new Set(entries.map(entry => entry.deviceId)).size === entries.length);
  return entries;
}

function release(value) {
  fields(value, ['command','path','flyApp','githubRepo','requiredCommit','requiredPulls','minRelease','supplierCli','supplierAppVersion','healthUrl']);
  list(value.command, text, 0);
  list(value.path, entry => assert(text(entry) && !entry.includes(':')));
  assert(/^[a-z0-9][a-z0-9-]{0,62}$/.test(value.flyApp));
  assert(/^[A-Za-z0-9_.-]{1,100}\/[A-Za-z0-9_.-]{1,100}$/.test(value.githubRepo));
  assert(/^[0-9a-f]{40}$/.test(value.requiredCommit));
  list(value.requiredPulls, pull => assert(Number.isSafeInteger(pull) && pull > 0));
  assert(Number.isSafeInteger(value.minRelease) && value.minRelease > 0);
  list(value.supplierCli, text);
  assert(/^[A-Za-z0-9._+-]{1,64}$/.test(value.supplierAppVersion));
  assert(/^https:\/\/[^\s/]+\/\S*$/.test(value.healthUrl));
  return value;
}

function load(file=process.env.TEALE_PIN_OPERATOR_CONFIG) {
  assert(typeof file === 'string' && file.length > 0);
  file = path.resolve(file);
  const value = JSON.parse(envelopes.read(file, 0o600));
  const names = ['network','ownerEmails','apiKeyFile','stateDir','contactFile','pilotVerifierFile','supplier','release'];
  fields(value, Object.hasOwn(value, 'qwenSuppliers') ? [...names, 'qwenSuppliers'] : names);
  fields(value.supplier, ['name','deviceId']);
  const local = entry => path.resolve(path.dirname(file), text(entry));
  return Object.freeze({
    network: envelopes.checkNetwork(value.network),
    ownerEmails: list(value.ownerEmails, email => assert(typeof email === 'string' && /^[^\s@]{1,64}@[^\s@]{1,190}$/.test(email))).map(email => email.toLowerCase()),
    apiKeyFile: local(value.apiKeyFile),
    stateDir: local(value.stateDir),
    contactFile: local(value.contactFile),
    pilotVerifierFile: local(value.pilotVerifierFile),
    supplier: {name: text(value.supplier.name), deviceId: envelopes.checkKey(value.supplier.deviceId)},
    release: release(value.release),
    qwenSuppliers: qwen(value.qwenSuppliers)
  });
}

module.exports = {load, text};
