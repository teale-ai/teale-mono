'use strict';
// Offline pairing rehearsal with synthetic identities and a mocked PIN: request,
// invite, accept, approve and verify, with tamper, identity, role, duplicate,
// age, network and label-shape checks. test-three-labels.cjs reuses the harness.
const fs=require('node:fs');
const os=require('node:os');
const path=require('node:path');
const crypto=require('node:crypto');
const {strict:assert}=require('node:assert');
const packets=require('./envelopes.cjs');
const {localKeys}=require('./requester.cjs');
const {getRequest,processRequest}=require('./operator.cjs');
const badLabels=['','1box','-box','box_a','box a','box.a','bøx','a'.repeat(33),42,undefined,null];

function rehearsal() {
  const folder=fs.mkdtempSync(path.join(os.tmpdir(),'pair-rehearsal-'));
  const target=name=>path.join(folder,name);
  const keys=name=>localKeys(true,target(name));
  const operator=keys('operator');
  const stranger=keys('unrelated');
  const network='Example Net';
  const pinId=crypto.randomUUID();
  const supplier=crypto.randomBytes(32).toString('hex');
  const joinCode='DEMO-FAKE-AA';
  const membership=[];
  const codes=new Set();
  const pairing={network,...packets.contact(operator)};
  const api=async (route,method,body)=>{
    if (route==='/join-code') return {joinCode};
    if (route==='/members') return membership;
    const member=membership.find(row=>'/members/'+row.deviceId===route.replace(/\/approve$/,''));
    if (method==='PATCH' && member && route==='/members/'+member.deviceId) {
      assert.deepEqual(body,{servesModels:false});
      member.servesModels=false;
      return {status:"ok"};
    } else if (method==='POST' && member && route==='/members/'+member.deviceId+'/approve') {
      assert(!member.servesModels && !member.offersExit && member.status==='pending');
      member.status='active';
      return {status:'active'};
    } else throw Error('unexpected action');
  };
  const state={api,members:membership,network,pinId,supplier};

  async function submit(label,name=label) {
    const box=keys(name);
    const fingerprint=packets.fingerprint(box.deviceID);
    const packet=packets.request(target(name),box,pairing,label);
    const file=target(name+'.box');
    packets.save(file,packet);
    return {box,fingerprint,packet,file};
  }

  async function enroll(label) {
    const {box,fingerprint,packet,file}=await submit(label);
    const grant=packets.read(target(label+'/audio.next'),0o400);
    assert.equal(grant.length,43);
    const digest=packets.digest(grant);
    assert(!codes.has(digest));
    codes.add(digest);
    assert(!packet.includes(grant) && !packet.includes(digest) && !packet.includes(box.deviceID));
    const request=getRequest(operator,file,label,fingerprint,network);
    assert.equal(request.digest,digest);
    assert.equal(packets.purpose(network),'example net-audio-v1');
    assert.throws(()=>getRequest(operator,file,label,fingerprint,'Other Net'));
    const other=label.toLowerCase()==='other'?'Another':'Other';
    const variant=label===label.toUpperCase()?label.toLowerCase():label.toUpperCase();
    assert.throws(()=>getRequest(operator,file,other,fingerprint,network));
    assert.throws(()=>getRequest(operator,file,variant,fingerprint,network));
    for (const bad of badLabels) assert.throws(()=>getRequest(operator,file,bad,fingerprint,network));
    assert.throws(()=>getRequest(operator,file,label,packets.fingerprint(stranger.deviceID),network));
    assert.throws(()=>packets.unseal(stranger,packet,fingerprint,network));
    const corrupt=Buffer.from(packet);
    corrupt[54]^=1;
    assert.throws(()=>packets.unseal(operator,corrupt,fingerprint,network));
    assert.throws(()=>packets.unseal(operator,packet.subarray(0,57),fingerprint,network));
    assert.throws(()=>packets.validate({payload:{action:'join',label,created:Date.now()-60000}},'join',label,5000));
    const reply=target(label+'.response');
    await processRequest('invite',operator,state,request,reply);
    const response=packets.read(reply);
    assert(!response.includes(joinCode) && !response.includes(pinId));
    assert.equal(packets.invitation(target(label),box,pairing,label,response).joinCode,joinCode);
    assert.throws(()=>packets.invitation(target(label),box,stranger,label,response));
    assert.throws(()=>packets.invitation(target(label),stranger,pairing,label,response));
    assert.throws(()=>packets.invitation(target(label),box,pairing,other,response));
    assert.throws(()=>packets.invitation(target(label),box,{...pairing,network:'Other Net'},label,response));
    assert.throws(()=>packets.save(reply,response));
    await assert.rejects(processRequest('approve',operator,state,request));
    const member={deviceId:box.deviceID,nodePubkey:box.deviceID,displayName:label,pinId,status:'pending',servesModels:true,offersExit:true,loadedModels:'[]'};
    membership.push(member);
    await assert.rejects(processRequest('approve',operator,state,request));
    member.offersExit=false;
    await processRequest('approve',operator,state,request);
    assert(!member.servesModels && !member.offersExit && member.status==='active');
    await assert.rejects(processRequest('verify',operator,state,request));
    member.wgPubkey=box.wgPubkey;
    await processRequest('verify',operator,state,request);
    await assert.rejects(processRequest('approve',operator,state,request));
    return request;
  }

  return {operator,state,target,submit,enroll,cleanup:()=>fs.rmSync(folder,{recursive:true,force:true})};
}

function report(error) {
  console.error('Pairing rehearsal failed:',error.name,error.stack.split('\n').filter(line=>line.includes(' at ')).slice(0,3));
  process.exitCode=1;
}

module.exports={rehearsal,report};
if (require.main===module) {
  const harness=rehearsal();
  const labels=['Example-A','Example-B'];
  (async()=>{
    for (const label of labels) {
      await harness.enroll(label);
      console.log(label+': synthetic pairing, tamper, identity and requester role checks passed.');
    }
  })().catch(report).finally(harness.cleanup);
}
