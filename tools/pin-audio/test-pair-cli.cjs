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
  if (process.env.mac) {
    // A Mac for place: its account record's folder is HOME, and no call may
    // reach the gateway.
    const info=os.userInfo();
    Object.defineProperty(process,'platform',{value:'darwin'});
    os.userInfo=()=>({...info,homedir:process.env.HOME});
    global.fetch=async()=>{ throw Error('network'); };
    return;
  }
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

// place: the grant from audio.next into the Mac command's folder, with a
// temporary home and platform handed in, and the CLI on a pretended Mac.
async function testPlace() {
  const {localKeys,place}=require('./requester.cjs');
  const packets=require('./envelopes.cjs');
  const temp=fs.mkdtempSync(path.join(os.tmpdir(),'pin-place-'));
  const home=os.homedir();
  const name='teale-audio-transcription.credential';
  try {
    let count=0;
    const account=(support=true)=>{
      const folder=path.join(temp,'account-'+(++count));
      const directory=path.join(folder,'.teale-pin-requester');
      fs.mkdirSync(path.join(folder,'Library',support?'Application Support':''),{recursive:true});
      localKeys(true,directory);
      const grant=crypto.randomBytes(32).toString('base64url');
      packets.save(path.join(directory,'audio.next'),grant,0o400);
      const teale=path.join(folder,'Library','Application Support','Teale');
      process.env.HOME=folder;
      return {folder,directory,grant,teale,target:path.join(teale,name),settings:{platform:'darwin',home:folder,directory}};
    };
    const refused=(settings,why)=>assert.throws(()=>place(settings),Error,why);
    // Only on a Mac, only for the account record's folder, an absolute one;
    // each account is whole, so only the rule in question can refuse it.
    let a=account();
    refused({...a.settings,platform:'linux'},'a box');
    const b=account();
    process.env.HOME=a.folder;
    refused(b.settings,'not the record');
    const cwd=process.cwd();
    process.chdir(temp);
    process.env.HOME=path.basename(b.folder);
    try { refused({...b.settings,home:path.basename(b.folder)},'relative'); } finally { process.chdir(cwd); }
    process.env.HOME=a.folder;
    assert(!fs.existsSync(a.teale) && !fs.existsSync(b.teale),'nothing made');
    // audio.next as the tool reads it: mode 0400 and the grant's form.
    fs.chmodSync(path.join(a.directory,'audio.next'),0o600);
    refused(a.settings,'audio.next 0600');
    fs.writeFileSync(path.join(a.directory,'audio.next'),'B'.repeat(43));
    fs.chmodSync(path.join(a.directory,'audio.next'),0o400);
    refused(a.settings,'not a grant');
    assert(!fs.existsSync(a.teale),'nothing made');
    // Library/Application Support must exist and is never made.
    a=account(false);
    refused(a.settings,'no Application Support');
    assert(!fs.existsSync(path.join(a.folder,'Library','Application Support')));
    // Teale: a link, someone else's, or writable by group or others is refused.
    a=account();
    const real=path.join(a.folder,'real');
    fs.mkdirSync(real,{mode:0o700});
    fs.symlinkSync(real,a.teale);
    refused(a.settings,'Teale a link');
    assert.deepEqual(fs.readdirSync(real),[]);
    fs.unlinkSync(a.teale);
    for (const mode of [0o770,0o702]) {
      fs.mkdirSync(a.teale);
      fs.chmodSync(a.teale,mode);
      refused(a.settings,'Teale '+mode.toString(8));
      fs.rmdirSync(a.teale);
    }
    fs.mkdirSync(a.teale,{mode:0o700});
    refused({...a.settings,uid:process.getuid()+1},'Teale not the caller\'s');
    fs.rmdirSync(a.teale);
    // Placed: Teale made 0700, a temporary file in it (exclusive, 0400),
    // synced, then linked into place; the same bytes, 0400, one link.
    const seen=[];
    const {openSync,fsyncSync,linkSync}=fs;
    const read=packets.read;
    const buffers=[];
    fs.openSync=(file,flags,mode)=>{ if (path.dirname(String(file))===a.teale) seen.push(['open',path.basename(String(file)),flags,mode]); return openSync(file,flags,mode); };
    fs.fsyncSync=fd=>{ seen.push(['sync']); return fsyncSync(fd); };
    fs.linkSync=(from,to)=>{ seen.push(['link',path.dirname(from)===a.teale,to]); return linkSync(from,to); };
    packets.read=(...args)=>{ const data=read(...args); buffers.push(data); return data; };
    let steps;
    try {
      assert.equal(place(a.settings),'Audio credential placed for teale transcribe. No network calls.');
      steps=seen.length;
      assert.equal(place(a.settings),'Audio credential already in place. No network calls.');
    } finally { Object.assign(fs,{openSync,fsyncSync,linkSync}); packets.read=read; }
    assert.equal(steps,3);
    assert.deepEqual(seen.slice(3).map(step=>step[0]),['open'],'in place: only read');
    assert.match(seen[0][1],/^\.teale-audio-transcription\.credential\.[0-9a-f]{16}$/);
    assert.deepEqual(seen.slice(0,3).map(step=>step[0]),['open','sync','link']);
    assert.deepEqual([seen[0][2],seen[0][3],seen[2][1],seen[2][2]],['wx',0o400,true,a.target]);
    assert(buffers.length===3 && buffers.every(data=>data.every(byte=>byte===0)),'buffers cleared');
    assert.equal(fs.statSync(a.teale).mode&0o7777,0o700);
    const placed=fs.lstatSync(a.target);
    assert(placed.isFile() && (placed.mode&0o7777)===0o400 && placed.nlink===1);
    assert.equal(fs.readFileSync(a.target,'utf8'),a.grant);
    assert.deepEqual(fs.readdirSync(a.teale),[name]);
    // A file there with other bytes, or one that appears before the link:
    // stopped, nothing changed, no temporary file left.
    a=account();
    fs.mkdirSync(a.teale,{mode:0o700});
    const other=crypto.randomBytes(32).toString('base64url');
    packets.save(a.target,other,0o400);
    refused(a.settings,'other bytes');
    assert.equal(fs.readFileSync(a.target,'utf8'),other);
    assert.deepEqual(fs.readdirSync(a.teale),[name]);
    fs.chmodSync(a.target,0o600);
    fs.unlinkSync(a.target);
    fs.linkSync=(from,to)=>{ packets.save(to,other,0o400); return linkSync(from,to); };
    try { refused(a.settings,'appeared'); } finally { fs.linkSync=linkSync; }
    assert.equal(fs.readFileSync(a.target,'utf8'),other);
    assert.deepEqual(fs.readdirSync(a.teale),[name]);
    // The CLI: answered before any gateway call, never prints the grant,
    // stops on this box, and on a pretended Mac places it once.
    a=account();
    const cli=(mac)=>spawnSync(process.execPath,['-r',__filename,path.join(__dirname,'requester.cjs'),'place'],{cwd:temp,env:{HOME:a.folder,PATH:'/usr/bin:/bin',mac},encoding:'utf8',timeout:12000});
    const box=cli('');
    assert.deepEqual([box.status,box.stdout,box.stderr],[1,'','Stopped at credential place\n']);
    const first=cli('1');
    const again=cli('1');
    assert.deepEqual([first.status,first.stdout,first.stderr],[0,'Audio credential placed for teale transcribe. No network calls.\n','']);
    assert.deepEqual([again.status,again.stdout,again.stderr],[0,'Audio credential already in place. No network calls.\n','']);
    assert.equal(fs.readFileSync(a.target,'utf8'),a.grant);
    console.log('place: Mac only, account folder, grant form, no folder made above Teale, Teale refusals, exclusive synced link, same bytes, never replaced, never printed, CLI passed.');
  } finally {
    process.env.HOME=home;
    fs.rmSync(temp,{recursive:true,force:true});
  }
}

if (require.main===module) test().then(testPlace).catch(error=>{console.error('Failed check:',error.message.slice(0,30));process.exitCode=1;});
else mock();
