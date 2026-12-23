'use strict';
// Runs on the operator's machine: rehearse, stage, activate or show the
// gateway's private audio roster, through roster-release.py on the release host.
const {strict:assert}=require('node:assert');
const {spawn,spawnSync}=require('node:child_process');
const path=require('node:path');
const fs=require('node:fs');
const crypto=require('node:crypto');
const packets=require('./envelopes.cjs');
const {localKeys}=require('./requester.cjs');
const {allowedNodes,inventory,getRequest,processRequest}=require('./operator.cjs');
const {text}=require('./config.cjs');
const fleetFile=path.join(__dirname,'..','..','gateway','gateway.toml');
// The gateway accepts 1 to 64 requesters (gateway/src/handlers/audio_relay.rs).
const most=64;
let stage='input';
let pendingFile;

// These lines describe this invocation. Never print the remote tool's raw output.
const failure = {remote:'This command made no remote change.', record:'No receipt was written.', next:'nothing to undo'};
const validID = value => typeof value==='string' && /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/.test(value);
const positive = value => Number.isSafeInteger(value) && value > 0;
const preflightStages = ['input','live rollout','configuration','main and deployment','preflight','supplier readiness'];
const releaseStages = new Set([...preflightStages,'deployment and health','stage and verify only',
  'release host lock','release host busy','release host identity','release reservation','recovery health','verify live roster value','rollback and health',
  'voice notes off']);
const pendingCommand='node roster.cjs pending';
const recoverCommand='node roster.cjs recover';
const voiceOff='Voice notes are off for every box: the gateway refused its audio settings.';
const rollbackCommand=receipt=>receipt===undefined?
  'Identify the previous receipt in operator records, then run node roster.cjs rollback with that receipt or absent.':
  'node roster.cjs rollback '+(receipt===null?'absent':receipt);
// A gateway older than the audio field in /health answers without it.
const unchecked=reply=>reply.audio==='unchecked'?' Voice notes not checked.':'';

function interrupted() {
  if (pendingFile && fs.existsSync(pendingFile)) failure.next=pendingCommand;
}

function reportFailure() {
  fs.writeSync(2,'Stopped at '+stage+'\nRemote: '+failure.remote+'\nLocal: '+failure.record+'\nNext: '+failure.next+'\n');
}

// Keep the event loop responsive to terminal signals during a release. A
// timeout ends the transport. The release host owns the writer's lifetime.
function callRelease(argv,input) {
  return new Promise((resolve,reject)=>{
    const child=spawn(argv[0],argv.slice(1),{detached:true,stdio:['pipe','pipe','ignore']});
    let output='';
    function stop() {
      interrupted();
      child.stdout.destroy();
      child.stdin.destroy();
      child.kill('SIGKILL');
      reject(Error('release response unavailable'));
    }
    const timer=setTimeout(stop,270000);
    child.on('error',reject);
    child.stdin.on('error',()=>{}); // close supplies the exit status and any structured reply
    child.stdout.setEncoding('utf8').on('data',chunk=>{
      output+=chunk;
      if (output.length>65536) stop();
    });
    child.on('close',status=>{
      clearTimeout(timer);
      resolve({status,stdout:output});
    });
    child.stdin.end(input);
  });
}

async function remote(settings,payload) {
  const {command:prefix,...release}=settings;
  const script=fs.readFileSync(path.join(__dirname,'roster-release.py'),'utf8');
  const command='ulimit -c 0; exec /usr/bin/python3 -I -S -c '+"'"+script.replaceAll("'", "'\\''")+"'";
  const argv=prefix.length?[...prefix,command]:['/bin/sh','-c',command];
  const importing=payload.mode==='stage';
  const deploying=payload.mode==='activate';
  const rollingBack=payload.mode==='rollback';
  const list='flyctl secrets list -a '+release.flyApp+' --json';
  if (importing || deploying) {
    failure.remote=importing?'Import requested. The roster may already be staged.':'Deploy requested. A newer release may already be live.';
    failure.next=pendingCommand;
  } else if (rollingBack) {
    failure.remote='Rollback requested. The earlier roster may be staged or live.';
    failure.next=pendingCommand;
  }
  const result=await callRelease(argv,JSON.stringify({...payload,settings:release}));
  const reply=JSON.parse(result.stdout);
  if (result.status!==0) {
    assert(result.status===1 && releaseStages.has(reply.error));
    stage=reply.error;
    const stopped=Error('release stopped');
    if (reply.error==='release host busy') {
      failure.remote='A release command still holds the release-host lock. Current roster state is unknown. Wait for it to finish.';
      if (!importing && !deploying && !rollingBack) failure.next=failure.record.includes('pending record retained')?recoverCommand:'Retry this command after the release finishes.';
    } else if (reply.error==='release host identity') {
      failure.remote='The release host did not open the lock recorded for this attempt. Retry using the original release account and lock file.';
    } else if (reply.error==='release host lock') {
      failure.remote='Cannot open the release-host lock. Current roster state is unknown.';
    } else if (reply.effect==='unchanged' && preflightStages.includes(reply.error) && (importing || deploying)) {
      failure.remote=deploying?'The roster was already staged on release '+payload.version+'. This command did not request a deploy.':'This command made no remote change.';
      stopped.beforeMutation=true;
      failure.next='nothing to undo';
    } else if (importing && reply.effect==='import requested' && reply.status) {
      const status=['Staged','Deployed','Unknown','Partial'].includes(reply.status)?reply.status:'unconfirmed';
      failure.next=list;
      failure.remote='Import result unconfirmed. Fly reports roster status '+status+(positive(reply.version)?' on release '+reply.version:'')+'.';
    } else if (importing && reply.effect==='import returned') {
      const status=['Staged','Deployed','Unknown','Partial'].includes(reply.status)?reply.status:'unconfirmed';
      failure.next=list;
      failure.remote='Fly accepted the import from release '+payload.version+'. Roster status: '+status+'.';
    } else if (deploying && ['deploy requested','deploy returned','roster deployed'].includes(reply.effect) && positive(reply.version) && reply.version>payload.version) {
      failure.remote='Newer release '+reply.version+' is live. '+(reply.effect!=='roster deployed'?'Roster and health verification did not finish.':
        'The roster was deployed. '+(reply.error==='voice notes off'?voiceOff:'Health is unverified.'));
      if (['Unknown','Partial','unrecognized'].includes(reply.status)) failure.remote+=' Fly reports roster status '+reply.status+'.';
      failure.next='flyctl status -a '+release.flyApp+' --json';
    } else if (rollingBack && reply.error==='voice notes off') {
      failure.remote=(reply.effect==='unchanged'?'No rollback write was needed.':'The rollback was deployed'+(positive(reply.version)?' on release '+reply.version:'')+'.')+' '+voiceOff;
    }
    if (['recover','observe','verify-live'].includes(payload.mode) && ['live rollout','recovery health','verify live roster value','voice notes off'].includes(reply.error)) {
      const seen=['absent','Deployed','Staged','Unknown','Partial','unrecognized'].includes(reply.status)?reply.status:'unconfirmed';
      failure.remote='Observed roster: '+seen+(positive(reply.version)?' on release '+reply.version:'')+
        ({ 'recovery health':'. Health verification failed.', 'verify live roster value':'. Live value or snapshot verification failed.',
          'live rollout':'. Release or inventory verification failed.', 'voice notes off':'. '+voiceOff }[reply.error]);
    } else if (!importing && !deploying && !rollingBack && ['Unknown','Partial','unrecognized'].includes(reply.status)) {
      failure.remote='Fly reports roster status '+reply.status+'. This command made no remote change.';
    }
    throw stopped;
  }
  // Replies of commands that end on the health check carry its audio field: on,
  // unchecked, or null where recovery skips health for a staged roster.
  const observed=['audio','otherSecrets','receipt','status','version'];
  const fields={
    rollback:['audio','receipt','version'],stage:['receipt','staged','version'],activate:['audio','deployed','version'],rehearse:['rehearsed','version'],
    recover:observed,observe:observed,'verify-live':observed
  };
  const reserving=payload.attempt && ['inspect','staged','prepare-rollback'].includes(payload.mode);
  const expected=reserving?['lockId','otherSecrets','receipt','status','version']:
    fields[payload.mode] || ['otherSecrets','receipt','status','version'];
  assert.deepEqual(Object.keys(reply).sort(),expected);
  if (reserving) assert(validID(reply.lockId));
  if (expected.includes('audio')) assert(['on','unchecked'].includes(reply.audio) || (expected===observed && reply.audio===null && reply.status==='Staged'));
  return reply;
}

function checkSnapshot(reply) {
  assert(positive(reply.version));
  packets.checkKey(reply.otherSecrets);
  assert(['Staged','Deployed','absent'].includes(reply.status));
  if (reply.status==='absent') assert.equal(reply.receipt,null);
  else packets.checkKey(reply.receipt);
  return reply;
}

// flock attaches to this open file description. The operator process keeps
// it open after the short Python child exits, including across the remote call.
function lockDirectory(directory) {
  const fd=fs.openSync(directory,fs.constants.O_RDONLY|fs.constants.O_DIRECTORY);
  try {
    const lock=spawnSync('/usr/bin/python3',['-I','-S','-c','import fcntl, sys\ntry: fcntl.flock(3, fcntl.LOCK_EX | fcntl.LOCK_NB)\nexcept BlockingIOError: sys.exit(75)'],
      {stdio:['ignore','ignore','ignore',fd]});
    if (lock.status===75) {
      failure.record='Another operator command holds the local state directory lock.';
      failure.next='Wait for the other operator command to finish, then retry this command.';
    }
    assert.equal(lock.status,0);
    return fd;
  } catch (error) { fs.closeSync(fd); throw error; }
}

// The directory is locked. Publish only a complete, flushed file and keep
// the old receipt in place until the rename. Sync the directory entry too.
function persist(file,bytes,directoryFd,onRename) {
  const tmp=path.join(path.dirname(file),crypto.randomUUID()+path.extname(file));
  try {
    fs.writeFileSync(tmp,bytes,{mode:0o600,flag:'wx',flush:true});
    fs.renameSync(tmp,file);
    onRename();
    fs.fsyncSync(directoryFd);
  } finally { fs.rmSync(tmp,{force:true}); }
}

// Labels, device ids, exchange keys and grants are unique; no grant is the pilot's.
function checkRows(rows,excluded) {
  assert(rows.length<=most);
  const labels=new Set();
  const unique=new Set([excluded]);
  for (const row of rows) {
    const label=packets.checkLabel(row.label).toLowerCase();
    assert(!labels.has(label));
    labels.add(label);
    for (const value of [row.from.deviceID,row.from.wgPubkey,row.digest]) {
      assert(!unique.has(packets.checkKey(value)));
      unique.add(value);
    }
  }
  return rows;
}

function add(previous,request,excluded) {
  return checkRows([...previous,request],excluded);
}

// A batch: every request appended in order through add, so its checks and
// the cap hold for each. at(index) runs before each one.
function addAll(previous,requests,excluded,at=()=>{}) {
  let rows=previous;
  requests.forEach((request,index)=>{
    at(index);
    rows=add(rows,request,excluded);
  });
  return rows;
}

// The TEALE_AUDIO_PIN value for a roster. qwen_suppliers only when the
// shared Qwen list has entries, so a roster without one keeps today's bytes.
function secret(pinId,rows,suppliers=[]) {
  const value={pin_id:pinId,requesters:rows.map(row=>({device_id:row.from.deviceID,grant_sha256:row.digest}))};
  if (suppliers.length) value.qwen_suppliers=suppliers.map(entry=>({supplier_id:entry.supplier_id,supplier_public_hex:entry.supplier_public_hex}));
  return value;
}

// A receipt or record without qwenSuppliers has no shared Qwen list.
const listOf=record=>record.qwenSuppliers || [];
const withList=suppliers=>suppliers.length?{qwenSuppliers:suppliers}:{};

// A batch manifest: 1 to 32 entries {label, fingerprint, request}, each request
// path relative to the manifest's folder. The requests open later, as one box's.
function readManifest(file) {
  const outer=stage;
  stage='manifest';
  const folder=path.dirname(path.resolve(file));
  const entries=JSON.parse(packets.read(file,undefined,16384));
  assert(Array.isArray(entries) && entries.length>=1 && entries.length<=32);
  const checked=entries.map((entry,index)=>{
    stage='manifest: entry '+(index+1);
    assert(entry && typeof entry==='object' && !Array.isArray(entry));
    assert.deepEqual(Object.keys(entry).sort(),['fingerprint','label','request']);
    assert(text(entry.request) && !path.isAbsolute(entry.request));
    return {label:entry.label,fingerprint:entry.fingerprint,request:path.resolve(folder,entry.request)};
  });
  // A later fault is not the manifest's: it stops where one box's would.
  stage=outer;
  return checked;
}

// The configured Qwen Macs as the settings list them. Each is one active,
// serving, exit-free member of that name on Teale's fleet; its exchange key is
// the one the gateway matches. Counting the supplier, at most four Macs, each
// with its own key, none of them a requester. The owner account is not checked.
function resolveSuppliers(config,authority,rows) {
  const fleet=allowedNodes(fs.readFileSync(fleetFile,'utf8'));
  const named=name=>{
    const matches=authority.members.filter(row=>row.displayName===name);
    assert.equal(matches.length,1);
    return matches[0];
  };
  const suppliers=config.qwenSuppliers.map(({name,deviceId})=>{
    const member=named(name);
    assert(member.deviceId===deviceId && member.nodePubkey===deviceId && member.status==='active');
    assert(member.servesModels===true && member.offersExit===false && fleet.includes(deviceId));
    return {supplier_id:deviceId,supplier_public_hex:packets.checkKey(member.wgPubkey)};
  });
  const hosts=new Map([[authority.supplier,named(config.supplier.name).wgPubkey]]);
  for (const entry of suppliers) {
    assert(!rows.some(row=>row.from.deviceID===entry.supplier_id));
    assert([undefined,entry.supplier_public_hex].includes(hosts.get(entry.supplier_id)));
    hosts.set(entry.supplier_id,entry.supplier_public_hex);
  }
  assert(hosts.size<=4 && new Set(hosts.values()).size===hosts.size);
  assert(new Set(suppliers.map(entry=>entry.supplier_public_hex)).size===suppliers.length);
  return suppliers;
}

function display(rows,pinId,showValue,suppliers) {
  const value=JSON.stringify(secret(pinId,rows,suppliers));
  console.log(rows.map(row=>packets.checkLabel(row.label)).join(' '));
  console.log(showValue?value:'SHA-256 '+crypto.createHash('sha256').update(value).digest('hex'));
}

function showPending(intent,archived) {
  if (intent.mode==='rollback' && intent.rollback===null) console.log('Intended roster: absent.');
  else display(intent.rows,intent.pinId,false,listOf(intent));
  console.log((archived?'Archived ':'Pending ')+intent.mode+' from release '+intent.before.version+'.');
  console.log('Recorded roster:',intent.before.status,'on release',intent.before.version+'.');
  if (intent.mode==='activate') console.log('Staged receipt: node roster.cjs show '+intent.before.receipt);
  if (intent.rollback!==undefined) {
    console.log(intent.rollback?'Previous roster: node roster.cjs show '+intent.rollback:
      'Previous roster: absent.');
  } else console.log('Earlier receipt unknown. Identify the rollback target from the operator records.');
  if (intent.rollbackAttempt) console.log('Rollback requested:',intent.rollbackAttempt.target || 'absent');
}

function verifyRecovery(intent,current,rollbackArg,opened) {
  // Restore the baseline, or prove the observed digest has a completed
  // receipt for this exact intent. Never adopt an unknown staged digest.
  // Older staging receipts have no rollback pointer. For those receipts
  // the operator can identify a specific previously deployed receipt.
  let rollback=intent.rollbackAttempt?intent.rollbackAttempt.target:intent.rollback;
  if (rollbackArg!==undefined) {
    assert(intent.mode==='activate' && rollback===undefined);
    rollback=rollbackArg==='absent'?null:rollbackArg;
  }
  const restored=current.receipt===rollback && current.status===(rollback===null?'absent':'Deployed');
  if (restored) {
    if (rollback!==null) assert.equal(opened(rollback).pinId,intent.pinId);
  } else {
    assert(rollbackArg===undefined && intent.mode!=='rollback' && !intent.rollbackAttempt);
    assert(current.receipt);
    const receipt=opened(current.receipt);
    assert.equal(receipt.pinId,intent.pinId);
    assert.deepEqual(receipt.rows,intent.rows);
    assert.deepEqual(listOf(receipt),listOf(intent));
    assert.equal(receipt.merge,intent.merge);
    assert.equal(receipt.version,intent.before.version);
    if (intent.mode==='activate') assert.equal(current.receipt,intent.before.receipt);
    assert(current.status==='Staged'?current.version===intent.before.version:current.version>intent.before.version);
  }
}

async function run() {
  const args=process.argv.slice(2);
  const [mode,label,fingerprint,file]=args;
  const changing=mode==='stage' || mode==='activate';
  // stage|activate takes <label> <fingerprint> <request>, --batch <manifest> or
  // --suppliers, then <main-sha> <release>. A label never starts with a dash.
  const form=changing && label==='--batch'?'batch':changing && label==='--suppliers'?'suppliers':'box';
  const [merge,version]=args.slice({box:4,batch:3,suppliers:2}[form]);
  const rollbackMode=mode==='rollback';
  const verified=mode==='recover' && label==='--verified-live';
  let liveProof;
  const attempt=changing || rollbackMode?crypto.randomUUID():undefined;
  if (changing) {
    assert(args.length==={box:6,batch:5,suppliers:4}[form] && /^[0-9a-f]{40}$/.test(merge));
    assert(/^[1-9][0-9]*$/.test(version) && positive(Number(version)));
  } else if (mode==='show') {
    assert(args.length===2 || (args.length===3 && fingerprint==='--show-value'));
  } else if (mode==='pending') {
    assert(args.length===1 || (args.length===2 && validID(label)));
  } else if (verified) {
    const [,,sourceReceipt,observedReceipt,release]=args;
    assert(args.length===5 && packets.checkKey(sourceReceipt) && packets.checkKey(observedReceipt));
    assert(/^[1-9][0-9]*$/.test(release) && positive(Number(release)));
    liveProof={sourceReceipt,observedReceipt,version:Number(release)};
  } else if (rollbackMode) {
    assert((args.length===2 || (args.length===3 && fingerprint==='--reimport' && label!=='absent')) &&
      (label==='absent' || packets.checkKey(label)));
  } else if (mode==='recover') {
    assert(args.length===1 || (args.length===2 && (label==='absent' || packets.checkKey(label))));
  } else {
    assert(mode==='rehearse' && args.length===1);
  }
  stage='configuration';
  const config=require('./config.cjs').load();
  const keys=localKeys(false,config.stateDir);
  const receiptFile=receipt=>path.join(config.stateDir,'roster-'+packets.checkKey(receipt)+'.sealed');
  const unseal=file=>packets.unseal(keys,packets.read(file,0o600,32768),keys,config.network).payload;
  const seal=payload=>packets.seal(keys,keys,payload,config.network);
  const opened=receipt=>{
    const payload=unseal(receiptFile(receipt));
    assert.equal(payload.receipt,receipt);
    return payload;
  };
  if (mode==='show') {
    stage='open receipt';
    const receipt=opened(label);
    display(receipt.rows,receipt.pinId,args.length===3,listOf(receipt));
    return;
  }

  const app=config.release.flyApp;
  pendingFile=path.join(config.stateDir,'roster.pending');
  stage='operator state lock';
  const fd=lockDirectory(config.stateDir);
  try {
    const archive=id=>path.join(config.stateDir,'roster-attempt-'+id+'.record');
    function readIntent(file) {
      const kind=file===pendingFile?'Pending record':'Archived attempt';
      const present=fs.existsSync(file);
      failure.remote='Current release-host state has not been observed.';
      failure.record=kind+(present?' present. Its contents could not be verified.':' not found.');
      failure.next=present?'Check the operator configuration, identity and file access, then run '+pendingCommand+
        (file===pendingFile?'':' '+label)+'.':'Check the operator state directory and attempt ID.';
      const intent=unseal(file);
      assert.equal(intent.app,app);
      checkSnapshot(intent.before);
      assert(['stage','activate','rollback'].includes(intent.mode));
      return intent;
    }
    function needsLegacyRecovery(intent) {
      if (validID(intent.before.lockId)) return false;
      failure.record='Sealed pending record retained. The previous tool used no release-host lock.';
      failure.next='Confirm the old operator, release helper and Fly children have all exited, then reconcile this record with the previous tool.';
      return true;
    }
    function archiveIntent(current) {
      stage='archive pending receipt';
      const id=crypto.randomUUID();
      fs.renameSync(pendingFile,archive(id));
      failure.record='Pending record archived, directory flush unconfirmed.';
      failure.next=pendingCommand+' '+id;
      fs.fsyncSync(fd);
      console.log('Pending record cleared. Observed roster:',current.status,'on release',current.version+(current.audio==='unchecked'?'.'+unchecked(current):''));
      console.log('Archived attempt: '+pendingCommand+' '+id);
    }
    if (mode==='pending' || mode==='recover') {
      stage='pending receipt';
      const archived=mode==='pending' && Boolean(label);
      const intent=readIntent(archived?archive(label):pendingFile);
      if (mode==='pending') showPending(intent,archived);
      if (archived) return;
      failure.record='Sealed pending record retained.';
      failure.remote='Could not confirm the current release-host state.';
      failure.next=recoverCommand;
      const rollback=intent.rollbackAttempt?intent.rollbackAttempt.target:intent.rollback;
      let rollbackNext=rollbackCommand(rollback);
      stage='reconcile pending receipt';
      let current;
      try {
        // A lock acquired by this version cannot prove an older, unguarded
        // helper has exited. Observe old attempts, but leave them sealed.
        const legacy=needsLegacyRecovery(intent);
        let request={mode:mode==='pending' || legacy?'observe':'recover',lockId:intent.before.lockId};
        let source;
        if (verified && !legacy) {
          assert(liveProof.sourceReceipt===rollback || (!intent.rollbackAttempt && intent.mode==='activate' && liveProof.sourceReceipt===intent.before.receipt));
          source=opened(liveProof.sourceReceipt);
          assert.equal(source.pinId,intent.pinId);
          if (!intent.rollbackAttempt && intent.mode==='activate' && liveProof.sourceReceipt===intent.before.receipt) {
            assert.deepEqual(source.rows,intent.rows);
            assert.deepEqual(listOf(source),listOf(intent));
            assert.equal(source.merge,intent.merge);
            assert.equal(source.version,intent.before.version);
          }
          request={mode:'verify-live',lockId:intent.before.lockId,receipt:liveProof.observedReceipt,version:liveProof.version,otherSecrets:intent.before.otherSecrets,
            valueHash:packets.digest(Buffer.from(JSON.stringify(secret(source.pinId,source.rows,listOf(source)))))};
        }
        current=checkSnapshot(await remote(config.release,request));
        failure.remote='Observed roster: '+current.status+' on release '+current.version+
          (current.receipt?' (receipt '+current.receipt+')':'')+'.';
        if (legacy) throw Error('legacy pending record');
        assert.equal(current.otherSecrets,intent.before.otherSecrets,'Other secrets changed.');
        assert(current.version>=intent.before.version,'The release predates this attempt.');
        if (verified) {
          // Only bind independently checked LIVE bytes to an existing sealed
          // receipt. Never adopt an unrecognized staged digest or invent rows.
          assert(current.status==='Deployed' && current.receipt===liveProof.observedReceipt && current.version===liveProof.version);
          if (intent.mode==='activate' && liveProof.sourceReceipt===intent.before.receipt && !intent.rollbackAttempt)
            assert(current.version>intent.before.version);
          stage='write verified live receipt';
          failure.next='node roster.cjs '+args.join(' ');
          const dest=receiptFile(current.receipt);
          if (fs.existsSync(dest)) {
            const prior=opened(current.receipt);
            assert.deepEqual(secret(prior.pinId,prior.rows,listOf(prior)),secret(source.pinId,source.rows,listOf(source)));
          }
          persist(dest,seal({...source,receipt:current.receipt}),fd,()=>{
            failure.record='Verified live receipt written. Sealed pending record retained.';
          });
        } else {
          try {
            verifyRecovery(intent,current,mode==='recover'?label:undefined,opened);
          } catch (error) {
            if (intent.rollbackAttempt?.target && current.status==='Staged' && current.receipt!==rollback) {
              failure.remote+=' Check the saved rollback value and other secrets before explicitly re-importing.';
              rollbackNext+=' --reimport';
            }
            const known=!intent.rollbackAttempt && intent.mode==='activate'?intent.before.receipt:rollback;
            if (current.status==='Deployed' && known) {
              failure.remote+=' For a changed Fly digest, verify the known value with '+recoverCommand+
                ' --verified-live '+known+' '+current.receipt+' '+current.version+'.';
            }
            throw error;
          }
        }
        if (mode==='pending') {
          console.log(failure.remote);
          console.log('Record retained. Run recovery to fence delayed commands and check again.');
          console.log('Next: '+recoverCommand);
        } else archiveIntent(current);
      } catch (error) {
        if (stage==='reconcile pending receipt' && failure.record==='Sealed pending record retained.') {
          const why=['Other secrets changed.','The release predates this attempt.'].includes(error.message)?error.message:
            verified?'Verified value, source receipt or live observation did not match.':
            current?'No matching completed receipt or restored baseline was verified.':'No complete snapshot received. Wait and retry recovery.';
          failure.remote+=' '+why;
          if (why.startsWith('No matching') || verified) failure.next=rollbackNext;
        }
        if (['recovery health','verify live roster value','voice notes off'].includes(stage)) failure.next=rollbackNext;
        if (stage==='live rollout') failure.remote+=' Wait for a stable release and retry recovery.';
        needsLegacyRecovery(intent);
        if (mode!=='pending') throw error;
        console.log(failure.remote);
        console.log(failure.record);
        console.log('Next: '+failure.next);
      }
      return;
    }

    if (rollbackMode) {
      stage='prepare rollback';
      const target=label==='absent'?null:label;
      const existing=fs.existsSync(pendingFile)?readIntent(pendingFile):null;
      if (existing) {
        if (needsLegacyRecovery(existing)) throw Error('legacy pending record');
        failure.record='Sealed pending record retained.';
        failure.next=pendingCommand;
        const savedTarget=existing.rollbackAttempt?existing.rollbackAttempt.target:existing.rollback;
        if (savedTarget!==undefined) assert.equal(target,savedTarget);
      }
      const current=checkSnapshot(await remote(config.release,{mode:'prepare-rollback',attempt,lockId:existing?.before.lockId}));
      if (existing) {
        assert.equal(current.otherSecrets,existing.before.otherSecrets);
        assert(current.version>=existing.before.version);
      }
      if (fingerprint==='--reimport') {
        assert(existing?.rollbackAttempt?.target===target && current.status==='Staged' && current.receipt!==target);
      }
      const {pinId}=await inventory(config);
      if (existing) assert.equal(existing.pinId,pinId);
      const source=target?opened(target):null;
      if (source) assert.equal(source.pinId,pinId);
      const rows=source?source.rows:[];
      const suppliers=source?listOf(source):[];
      const intent=existing || {mode,app,before:current,pinId,rows,rollback:target,...withList(suppliers)};
      intent.rollbackAttempt={attempt,target};
      persist(pendingFile,seal(intent),fd,()=>{
        failure.record='Pending rollback record written, directory flush unconfirmed.';
        failure.next=pendingCommand;
      });
      failure.record='Sealed pending record retained.';
      stage='rollback response';
      const result=await remote(config.release,{mode,attempt,target,reimport:fingerprint==='--reimport',config:secret(pinId,rows,suppliers),...current});
      assert(positive(result.version) && result.version>=current.version);
      if (target===null) assert.equal(result.receipt,null);
      else packets.checkKey(result.receipt);
      // A rollback can itself be interrupted. Keep the original evidence until
      // a separate locked recovery verifies the restored value and its receipt.
      if (result.receipt===target) {
        console.log('Rollback checked on release',result.version+'. Pending record retained.'+unchecked(result));
        console.log('Next: '+recoverCommand);
      } else {
        console.log('Rollback deploy completed on release',result.version+'. The live value needs verification. Pending record retained.'+unchecked(result));
        console.log('Next: '+recoverCommand+' --verified-live '+target+' '+result.receipt+' '+result.version);
      }
      return;
    }

    if (fs.existsSync(pendingFile)) {
      failure.record='An earlier sealed pending record exists.';
      failure.next='node roster.cjs pending';
      throw Error('pending');
    }
    const entries=form==='batch'?readManifest(fingerprint):undefined;
    const excluded=packets.checkKey(packets.read(config.pilotVerifierFile,0o600).toString().trim());
    stage='roster';
    const authority=await inventory(config);
    const current=checkSnapshot(await remote(config.release,{mode:mode==='activate'?'staged':'inspect',attempt}));
    assert(mode==='activate'?current.status==='Staged':form==='suppliers'?current.status==='Deployed':['Deployed','absent'].includes(current.status));
    let previous=[];
    let rollback=current.receipt;
    let base=null;
    if (current.receipt) {
      const state=current.status==='Staged'?'staged':'deployed';
      failure.remote='Roster is '+state+' on release '+current.version+'. This command made no remote change.';
      failure.record='Existing receipt has not been verified. No new record written.';
      failure.next='flyctl secrets list -a '+app+' --json';
      const receipt=opened(current.receipt);
      assert.equal(receipt.pinId,authority.pinId);
      failure.record='Existing receipt verified. No new record written.';
      failure.next='nothing to undo';
      if (mode==='activate') {
        rollback=receipt.previousReceipt;
        if (rollback!==undefined && rollback!==null) packets.checkKey(rollback);
        assert(receipt.merge===merge && receipt.version===Number(version));
        failure.remote='Roster is staged on release '+current.version+'. This command has not requested deployment.';
        failure.record='Completed staging receipt retained. No activation record written.';
      }
      previous=receipt.rows;
      base=receipt;
    }
    const random=()=>crypto.randomBytes(32).toString('hex');
    // In a batch the Stopped at line names the manifest entry or row that failed.
    const at=index=>{ if (entries) stage='roster: entry '+(index+1); };
    const requests=mode==='rehearse'?[{label:'rehearsal-'+crypto.randomBytes(4).toString('hex'),from:{deviceID:random(),wgPubkey:random()},digest:random()}]:
      form==='batch'?entries.map((entry,index)=>{at(index); return getRequest(keys,entry.request,entry.label,entry.fingerprint,config.network);}):
      form==='box'?[getRequest(keys,file,label,fingerprint,config.network)]:[];
    stage='roster';
    if (mode==='activate') {
      // The staged receipt records how many rows its stage added; a box stage none.
      assert.equal(base.added,{box:undefined,batch:requests.length,suppliers:0}[form]);
      assert.deepEqual(form==='box'?[previous.pop()]:previous.splice(previous.length-requests.length),requests);
    }
    if (form==='suppliers') assert(previous.length>0);
    const rows=form==='suppliers'?checkRows(previous,excluded):addAll(previous,requests,excluded,at);
    // The live list carries over; activate deploys the staged one.
    let suppliers=base?listOf(base):[];
    if (form==='suppliers') {
      stage='qwen suppliers';
      const resolved=resolveSuppliers(config,authority,rows);
      if (mode==='stage') assert.notDeepEqual(resolved,suppliers);
      else assert.deepEqual(resolved,suppliers);
      suppliers=resolved;
    }
    stage='roster';
    if (changing) {
      assert.equal(current.version,Number(version));
      stage='verify every active device';
      for (const row of rows) {
        if (entries) stage='verify every active device: '+row.label;
        await processRequest('verify',keys,authority,row);
      }
    }
    const pinId=authority.pinId;
    if (mode==='rehearse') {
      stage='rehearsal';
      const result=await remote(config.release,{mode,config:secret(pinId,rows,suppliers),...current});
      assert(result.rehearsed===true && result.version===current.version);
      console.log('Rehearsed against release',current.version,'with disposable input. No changes.');
      return;
    }

    stage='write pending receipt';
    const receiptState=mode==='activate'?'Completed staging receipt retained.':'No new completed receipt.';
    persist(pendingFile,seal({mode,app,before:current,pinId,rows,merge,rollback,attempt,...withList(suppliers)}),fd,()=>{
      failure.record='Pending record written, directory flush unconfirmed. '+receiptState;
      failure.next='node roster.cjs recover';
    });
    failure.record='Sealed pending record retained. '+receiptState;
    stage='release response';
    let result;
    try {
      result=await remote(config.release,{mode,attempt,config:secret(pinId,rows,suppliers),merge,...current});
    } catch (error) {
      if (stage==='voice notes off') failure.next=rollbackCommand(rollback);
      if (error.beforeMutation===true) {
        // A valid release error explicitly said it never called import/deploy.
        failure.next='node roster.cjs recover';
        fs.unlinkSync(pendingFile);
        failure.record='Pending record removed. '+receiptState;
        fs.fsyncSync(fd);
        failure.next='nothing to undo';
      }
      throw error;
    }
    if (mode==='stage') {
      assert(result.staged===true && result.version===current.version && result.receipt!==current.receipt);
      const receipt=packets.checkKey(result.receipt);
      failure.remote='Roster is staged on release '+current.version+'.';
      failure.next='node roster.cjs pending';
      stage='seal receipt';
      const target=receiptFile(receipt);
      if (fs.existsSync(target)) {
        const earlier=opened(receipt);
        assert.deepEqual(secret(earlier.pinId,earlier.rows,listOf(earlier)),secret(pinId,rows,suppliers));
      }
      const added=form==='box'?{}:{added:requests.length};
      persist(target,seal({receipt,pinId,rows,merge,version:current.version,previousReceipt:current.receipt,...added,...withList(suppliers)}),fd,()=>{
        failure.record='Sealed pending record retained. Completed receipt written, directory flush unconfirmed.';
      });
      failure.record='Sealed pending record and completed staging receipt recorded.';
      fs.rmSync(target+'.next',{force:true});
    } else {
      assert(result.deployed===true && positive(result.version) && result.version>current.version);
      failure.remote='Newer release '+result.version+' is live. Roster deployed and health verified.';
    }
    stage='clear pending receipt';
    failure.next='node roster.cjs recover';
    fs.unlinkSync(pendingFile);
    failure.record='Completed staging receipt retained. Pending record removed, directory flush unconfirmed.';
    failure.next='flyctl secrets list -a '+app+' --json';
    fs.fsyncSync(fd);
    if (mode==='stage') console.log('PIN configuration staged only. Retained',previous.length,'existing requesters.'+
      {box:'',batch:' Added '+requests.length+'.',suppliers:' Qwen suppliers: '+suppliers.length+'.'}[form]);
    else console.log('Private roster deployed on healthy release',result.version,'with pilot intact. Synthetic check still required.'+unchecked(result));
  } finally { fs.closeSync(fd); }
}

module.exports={add,addAll,secret};
if (require.main===module) {
  for (const [signal,code] of [['SIGINT',130],['SIGHUP',129],['SIGTERM',143]]) {
    process.once(signal,()=>{
      stage+=' ('+signal+')';
      interrupted();
      reportFailure();
      process.exit(code);
    });
  }
  run().catch(()=>{reportFailure(); process.exitCode=1;});
}
