'use strict';
// No label is special: three boxes with differently shaped labels enroll into
// one network, the roster takes all three, refuses duplicates, and holds up to
// the gateway's 64 requesters in one sealed receipt.
const crypto=require('node:crypto');
const {strict:assert}=require('node:assert');
const packets=require('./envelopes.cjs');
const {getRequest,processRequest}=require('./operator.cjs');
const {add,secret}=require('./roster.cjs');
const {rehearsal,report}=require('./test-pair.cjs');
const labels=['Q','Example-Box-2','z'+'a1-'.repeat(10)+'9'];
const random=()=>crypto.randomBytes(32).toString('hex');
const synthetic=label=>({label,from:{deviceID:random(),wgPubkey:random()},digest:random()});

async function test(harness) {
  assert.deepEqual(labels.map(label=>label.length),[1,13,32]);
  const {operator,state,target}=harness;
  const pilot=random();
  let rows=[];
  for (const label of labels) {
    rows=add(rows,await harness.enroll(label),pilot);
    console.log(label+': enrolled and added to the roster.');
  }
  assert.deepEqual(rows.map(row=>row.label),labels);
  const value=secret(state.pinId,rows);
  assert.deepEqual(value.requesters.map(row=>row.device_id),rows.map(row=>row.from.deviceID));
  assert.deepEqual(value.requesters.map(row=>row.grant_sha256),rows.map(row=>row.digest));

  const variant=labels[1].toLowerCase();
  const {fingerprint,file}=await harness.submit(variant,'variant-box');
  const fourth=getRequest(operator,file,variant,fingerprint,state.network);
  await assert.rejects(processRequest('invite',operator,state,fourth,target('variant.response')));
  assert.throws(()=>add(rows,fourth,pilot));
  const second={...rows[0],label:'Second',digest:random()};
  await assert.rejects(processRequest('invite',operator,state,second,target('second.response')));
  assert.throws(()=>add(rows,second,pilot));
  assert.throws(()=>add(rows,{...synthetic('Fourth'),digest:pilot},pilot));
  assert.throws(()=>add(rows,{...synthetic('Fourth'),digest:rows[2].from.wgPubkey},pilot));
  assert.throws(()=>add(rows,synthetic('4th'),pilot));
  add(rows,synthetic('Fourth'),pilot);

  for (let index=rows.length; index<64; index++) rows=add(rows,synthetic('box-'+index),pilot);
  assert.equal(rows.length,64);
  assert.throws(()=>add(rows,synthetic('box-64'),pilot));
  const receipt=random();
  const sealed=target('roster-'+receipt+'.sealed');
  packets.save(sealed,packets.seal(operator,operator,{receipt,pinId:state.pinId,rows,merge:'0'.repeat(40),version:1},state.network));
  assert.throws(()=>packets.read(sealed,0o600));
  const opened=packets.unseal(operator,packets.read(sealed,0o600,32768),operator,state.network).payload;
  assert.deepEqual(opened.rows,rows);
  console.log('Roster: three labels, duplicates refused, 64 requesters sealed and reopened, 65 refused.');
}

const harness=rehearsal();
test(harness).catch(report).finally(harness.cleanup);
