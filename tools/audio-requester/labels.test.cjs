'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const {argumentsFor} = require('./pin-requester.cjs');
const {validate} = require('./pin-envelopes.cjs');

test('one label travels unchanged through enrollment and the signed reply', () => {
  const label = 'example-lantern-47';
  for (const action of ['request', 'accept', 'join']) {
    const args = [action, label];
    if (action !== 'join') args.push('packet');
    assert.equal(argumentsFor(args).label, label);
    for (const bad of ['', '  ', 'a\nb', 'x'.repeat(129)]) {
      assert.throws(() => argumentsFor([action, bad, ...args.slice(2)]));
    }
  }
  const payload = {action: 'join', label, created: Date.now()};
  assert.equal(validate({payload}, 'join', label, 60000), payload);
  assert.throws(() => validate({payload}, 'join', 'example-other', 60000));
  assert.throws(() => validate({payload: {...payload, label: ''}}, 'join', '', 60000));
});

test('reject missing arguments before touching identity files or the gateway', () => {
  for (const action of ['request', 'accept', 'join']) assert.throws(() => argumentsFor([action]));
  assert.throws(() => argumentsFor(['sync', 'extra']));
  assert.equal(argumentsFor(['init']).action, 'init');
});
