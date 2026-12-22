'use strict';
// No label is special: three boxes with differently shaped labels enroll into
// one network, the roster takes all three, refuses duplicates, and holds up to
// the gateway's 64 requesters in one sealed receipt.
const crypto=require('node:crypto');
const {strict:assert}=require('node:assert');
const packets=require('./envelopes.cjs');
const {getRequest,processRequest}=require('./operator.cjs');
const {add,addAll,secret}=require('./roster.cjs');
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

  // A batch goes through add for every entry: a batch past 64 is refused whole,
  // and at() names the entry that crossed the cap.
  const batch=[1,2,3,4,5].map(index=>synthetic('batch-'+index));
  let reached;
  assert.throws(()=>addAll(rows.slice(0,62),batch,pilot,index=>{reached=index;}));
  assert.equal(reached,2);
  assert.throws(()=>addAll(rows.slice(0,60),batch,pilot));
  assert.deepEqual(addAll(rows.slice(0,60),batch.slice(0,4),pilot),[...rows.slice(0,60),...batch.slice(0,4)]);
  assert.throws(()=>addAll(rows.slice(0,60),[batch[0],{...batch[1],label:batch[0].label}],pilot));
  assert.deepEqual(addAll(rows,[],pilot),rows);

  // Without a Qwen list the value keeps today's keys; with one, the list follows.
  const suppliers=[1,2,3,4].map(()=>({supplier_id:random(),supplier_public_hex:random()}));
  assert.equal(JSON.stringify(secret(state.pinId,rows,[])),JSON.stringify(secret(state.pinId,rows)));
  assert.deepEqual(Object.keys(secret(state.pinId,rows)),['pin_id','requesters']);
  const listed=secret(state.pinId,rows,suppliers.map(entry=>({supplier_public_hex:entry.supplier_public_hex,supplier_id:entry.supplier_id})));
  assert.deepEqual(Object.keys(listed),['pin_id','requesters','qwen_suppliers']);
  assert.equal(JSON.stringify(listed.qwen_suppliers),JSON.stringify(suppliers));
  const withList=random();
  const sealedList=target('roster-'+withList+'.sealed');
  packets.save(sealedList,packets.seal(operator,operator,{receipt:withList,pinId:state.pinId,rows,merge:'0'.repeat(40),version:1,
    previousReceipt:receipt,added:0,qwenSuppliers:suppliers},state.network));
  const reopened=packets.unseal(operator,packets.read(sealedList,0o600,32768),operator,state.network).payload;
  assert.deepEqual(reopened.rows,rows);
  assert.deepEqual(reopened.qwenSuppliers,suppliers);
  console.log('Roster: a batch past 64 refused whole; 64 requesters and four Qwen suppliers sealed and reopened.');
}

const harness=rehearsal();
test(harness).catch(report).finally(harness.cleanup);
