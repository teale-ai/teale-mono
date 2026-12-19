'use strict';
// Runs on the operator's machine: init, inventory, invite, approve, verify.
// Reads the operator configuration named by TEALE_PIN_OPERATOR_CONFIG (README.md).
const fs = require('node:fs');
const path = require('node:path');
const {strict:assert} = require('node:assert');
const {localKeys} = require('./requester.cjs');
const packets = require('./envelopes.cjs');
const fleetFile = path.join(__dirname,'..','..','gateway','gateway.toml');
const argumentCount = {init:3, inventory:3, invite:7, approve:6, verify:6};
let stage='input';
let change;

function one(rows, test) {
  const matches=rows.filter(test);
  assert.equal(matches.length,1);
  return matches[0];
}

// Device ids in the gateway's allowed_node_ids list, comments ignored.
function allowedNodes(toml) {
  const parts=toml.split(/^[ \t]*allowed_node_ids[ \t]*=[ \t]*\[/m);
  assert.equal(parts.length,2);
  const list=parts[1].replace(/#.*$/gm,'').split(']')[0];
  return [...list.matchAll(/"([a-f0-9]{64})"/g)].map(match=>match[1]);
}

async function inventory(config) {
  stage='operator identity';
  const token=packets.read(config.apiKeyFile,0o600).toString().trim();
  const call=async (route,method='GET',body)=>{
    const response=await fetch('https://gateway.teale.com/v1/'+route,{
      method,headers:{Authorization:'Bearer '+token,'Content-Type':'application/json'},
      redirect:'error',signal:AbortSignal.timeout(15000),body:body?JSON.stringify(body):undefined
    });
    assert.equal(response.ok,true);
    return response.json();
  };
  const owner=await call('account/summary');
  assert(typeof owner.email==='string' && config.ownerEmails.includes(owner.email.toLowerCase()));
  const {pinId}=one((await call('pins')).staff,net=>net.role==='admin' && net.name===config.network);
  assert(/^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/.test(pinId));
  const api=(suffix,...args)=>call('pins/'+pinId+suffix,...args);
  stage='private network';
  const detail=await api('');
  assert(detail.pinId===pinId && detail.name===config.network && detail.yourRole==='admin');
  assert(detail.settings.dinContributionDefault===false && detail.settings.priorityPolicy==='pin_first');
  const members=await api('/members');
  assert(Array.isArray(members) && members.every(row=>['active','pending','disabled'].includes(row.status)));
  const expected=config.supplier.deviceId;
  assert(allowedNodes(fs.readFileSync(fleetFile,'utf8')).includes(expected));
  const supplier=one(members,row=>row.displayName===config.supplier.name);
  assert(supplier.deviceId===expected && supplier.nodePubkey===expected && supplier.status==='active');
  assert(supplier.servesModels===true && supplier.offersExit===false && owner.devices.some(device=>device.device_id===expected));
  packets.checkKey(supplier.wgPubkey);
  return {api,network:config.network,pinId,supplier:expected,members};
}

function getRequest(keys,file,label,fingerprint,network) {
  assert(packets.checkLabel(label) && /^[0-9a-f]{32}$/.test(fingerprint));
  const message=packets.unseal(keys,packets.read(file),fingerprint,network);
  const payload=packets.validate(message,'enroll',label,24*3600*1000);
  const digest=packets.checkKey(payload.grant_sha256);
  assert(new Set([message.from.deviceID,message.from.wgPubkey,keys.deviceID,keys.wgPubkey,digest]).size===5);
  return {from:message.from,label,digest};
}

async function processRequest(action,keys,authority,request,output) {
  const {from,label,digest}=request;
  const {api,network,pinId,supplier,members}=authority;
  const id=from.deviceID;
  assert(id!==supplier);
  assert(!members.some(row=>packets.sameLabel(row.displayName,label) && row.deviceId!==id));
  if (action==='invite') {
    stage='device-bound invitation';
    assert(!members.some(row=>row.deviceId===id));
    const {joinCode}=await api('/join-code');
    assert(/^[A-Z0-9]{4}-[A-Z0-9]{4}-[A-Z0-9]{2}$/.test(joinCode));
    const packet=packets.seal(keys,from,{action:'join',label,pinId,supplier,grant_sha256:digest,joinCode,created:Date.now()},network);
    packets.save(output,packet);
    return 'Sealed invitation saved; no membership change.';
  }
  const check=(roster,status)=>{
    const member=one(roster,row=>row.deviceId===id);
    assert(member.nodePubkey===id && member.status===status && member.pinId===pinId);
    assert(member.displayName===label && member.offersExit===false);
    return member;
  };
  const resource='/members/'+id;
  if (action==='approve') {
    stage='match pending device';
    check(members,'pending');
    change={remote:'Requester-only role update requested. Result unconfirmed.',next:'node operator.cjs inventory '+id};
    assert.equal((await api(resource,'PATCH',{servesModels:false})).status,'ok');
    change.remote='Gateway accepted the requester-only role update. Approval has not been requested.';
    assert.equal(check(await api('/members'),'pending').servesModels,false);
    stage='approve requester only';
    change.remote='Requester-only role confirmed. Approval requested, membership unconfirmed.';
    assert.equal((await api(resource+'/approve','POST',{})).status,'active');
    change.remote='Gateway reported active membership. The membership read-back did not finish.';
    assert.equal(check(await api('/members'),'active').servesModels,false);
    return 'Active requester only. Device sync still required.';
  }
  assert.equal(action,'verify');
  stage='verify synced device';
  const member=check(members,'active');
  const models=JSON.parse(member.loadedModels);
  assert(member.wgPubkey===from.wgPubkey && member.servesModels===false && Array.isArray(models) && models.length===0);
  return 'Active requester and exchange identity verified. No supply or exit.';
}

async function run() {
  const [action,label,fingerprint,file,output]=process.argv.slice(2);
  const inspectDevice=action==='inventory' && process.argv.length===4;
  assert(inspectDevice || (Object.hasOwn(argumentCount,action) && process.argv.length===argumentCount[action]));
  if (inspectDevice) packets.checkKey(label);
  stage='configuration';
  const config=require('./config.cjs').load();
  if (action==='inventory') {
    const {members}=await inventory(config);
    if (inspectDevice) {
      const device=members.filter(row=>row.deviceId===label);
      assert(device.length<=1);
      if (device.length) {
        assert.equal(typeof device[0].servesModels,'boolean');
        assert.equal(typeof device[0].offersExit,'boolean');
        console.log('Membership:',device[0].status,'serves models:',device[0].servesModels,'offers exit:',device[0].offersExit);
      } else console.log('Membership: absent');
      return;
    }
    console.log('Verified admin, network and supplier. Active:',members.filter(row=>row.status==='active').length,'pending:',members.filter(row=>row.status==='pending').length);
    return;
  }
  const keys=localKeys(action==='init',config.stateDir);
  const contact={network:config.network,...packets.contact(keys)};
  if (action==='init') {
    packets.save(config.contactFile,JSON.stringify(contact));
    console.log('Enrollment contact created. No network changes.');
    return;
  }
  assert.deepEqual(packets.operatorContact(config.contactFile),contact);
  stage='request signature and independent fingerprint';
  const request=getRequest(keys,file,label,fingerprint,config.network);
  const authority=await inventory(config);
  console.log(await processRequest(action,keys,authority,request,output));
}

module.exports={allowedNodes,inventory,getRequest,processRequest};
if (require.main===module) run().catch(()=>{
  console.error('Stopped at '+stage);
  if (change) {
    console.error('Remote: '+change.remote);
    console.error('Local: No local file was changed by approval.');
    console.error('Next: '+change.next);
  }
  process.exitCode=1;
});
