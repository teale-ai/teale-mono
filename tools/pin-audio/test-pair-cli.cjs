'use strict';
// The requester CLI end to end against a mocked gateway, with synthetic
// identities: init, fingerprint, request, sealed accept, status, signed sync.
const fs=require('node:fs');
const crypto=require('node:crypto');
const path=require('node:path');
const os=require('node:os');
const assert=require('node:assert/strict');
const {spawnSync}=require('node:child_process');

function mock() {
  const signer=crypto.generateKeyPairSync('ed25519');
  const {pinId,supplier,network,label}=process.env;
  let status=process.argv[2]==='sync'?'active':process.argv[2]==='status'?'pending':null;
  let deviceID;
  const challenge=crypto.randomBytes(32);
  global.fetch=async(url,settings)=>{
    assert(url.startsWith('https://gateway.teale.com/v1/'));
    assert.equal(settings.redirect,'error');
    const route=url.split('/v1/')[1];
    const args=settings.body&&JSON.parse(settings.body);
    let data;
    if (route==='auth/device/challenge') {
      deviceID=args.deviceID;
      data={nonce:challenge.toString('base64'),expiresAt:Date.now()/1000+90};
    } else if (route==='auth/device/exchange') {
      const key=crypto.createPublicKey({key:Buffer.from('302a300506032b6570032100'+deviceID,'hex'),type:'spki',format:'der'});
      assert(crypto.verify(null,challenge,key,Buffer.from(args.signature,'hex')));
      data={token:'mock'};
    } else if (route==='pins') {
      data={staff:[], memberships:status?[{pinId,name:network,status:process.env.fault==='membership'?null:status}]:[]};
    } else if (route==='pins/join' && args.nodePubkey===deviceID && args.displayName===label && args.joinCode==='DEMO-FAKE-AA') {
      status='pending';
      data={status:process.env.fault==='join'?'Partial':'submitted'};
    } else if (route==='pins/'+pinId+'/sync') {
      const netmap={issuedAt:Math.floor(Date.now()/1000),members:[{deviceId:deviceID,disabled:false,nodePubkey:deviceID,offersExit:false,servesModels:false,wgPubkey:args.wgPubkey},{deviceId:supplier,disabled:false,nodePubkey:supplier,servesModels:true}],name:network,pinId};
      data={membership:'active',settings:{dinContributionDefault:false,priorityPolicy:'pin_first'},netmap:{gatewayPubkey:signer.publicKey.export({format:'der',type:'spki'}).subarray(-32).toString('hex'),netmap,signature:crypto.sign(null,Buffer.from(JSON.stringify(netmap)),signer.privateKey).toString('hex')}};
    } else throw Error('unexpected action');
    return {ok:true,json:async()=>data};
  };
}

// The tools load here, not at the top: this file is also preloaded into each
// CLI child (-r), and a preloaded requester.cjs would stop the child running it.
async function test() {
  const {localKeys}=require('./requester.cjs');
  const packets=require('./envelopes.cjs');
  const {getRequest,processRequest}=require('./operator.cjs');
  const temp=fs.mkdtempSync(path.join(os.tmpdir(),'pin-cli-'));
  try {
    const pinId=crypto.randomUUID();
    const supplier=crypto.randomBytes(32).toString('hex');
    const network='example-audio-net';
    const label='Example-C';
    const operator=localKeys(true,path.join(temp,'fake-operator'));
    let fault='';
    const invoke=(...args)=>spawnSync(process.execPath,['-r',__filename,path.join(__dirname,'requester.cjs'),...args],{cwd:temp,env:{HOME:temp,PATH:'/usr/bin:/bin',pinId,supplier,network,label,fault},encoding:'utf8',timeout:12000});
    const call=(...args)=>{
      const proc=invoke(...args);
      if(proc.status!==0) throw Error('Failed '+args[0]);
      return proc.stdout.trim();
    };
    call('init');
    const fingerprint=call('fingerprint');
    assert.throws(()=>call('request',label,'request.bin'));
    packets.save(path.join(temp,'.teale-pin-requester','enrollment-public.json'),JSON.stringify({network,...packets.contact(operator)}));
    for (const bad of ['9bad','bad_label','a'.repeat(33)]) assert.throws(()=>call('request',bad,'request.bin'));
    call('request',label,'request.bin');
    const request=getRequest(operator,path.join(temp,'request.bin'),label,fingerprint,network);
    await processRequest('invite',operator,{network,pinId,supplier,members:[],api:async()=>({joinCode:'DEMO-FAKE-AA'})},request,path.join(temp,'reply.bin'));
    assert.throws(()=>call('accept','Other','reply.bin'));
    fault='join';
    const uncertain=invoke('accept',label,'reply.bin');
    assert.equal(uncertain.status,1);
    assert.equal(uncertain.stdout,'');
    assert.match(uncertain.stderr,/Remote: Join requested.*unconfirmed\.\nLocal: Sealed invitation binding saved\.\nNext: node requester\.cjs status/);
    fault='membership';
    const missing=invoke('status');
    assert.equal(missing.status,1);
    assert.equal(missing.stdout,'');
    fault='';
    assert.match(call('accept',label,'reply.bin'),/pending/);
    assert.equal(call('status'),'Membership in '+network+': pending');
    assert.match(call('sync'),/requester only/);
    console.log('Full synthetic CLI with mocked gateway: init, fingerprint, request, sealed accept, status, signed sync passed.');
  } finally { fs.rmSync(temp,{recursive:true,force:true}); }
}

if (require.main===module) test().catch(error=>{console.error('Failed check:',error.message.slice(0,30));process.exitCode=1;});
else mock();
