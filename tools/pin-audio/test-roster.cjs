'use strict';
// The roster tool and roster-release.py end to end, offline: a mocked gateway,
// fake flyctl, gh, curl and supplier CLI, synthetic identities. Three labels go
// through rehearse, stage and activate. The fault table checks failures. The
// README's rollback is followed and the rolled-back box is added again.
const fs=require('node:fs');
const os=require('node:os');
const path=require('node:path');
const crypto=require('node:crypto');
const assert=require('node:assert/strict');
const {spawn,spawnSync}=require('node:child_process');
const random=()=>crypto.randomBytes(32).toString('hex');

const fake=String.raw`import json, os, sys
folder = os.path.dirname(os.path.abspath(sys.argv[0]))
tool, cache, args = sys.argv[1], sys.argv[2], sys.argv[3:]
with open(os.path.join(folder, 'commands'), 'a') as log:
    print(tool, *args, file=log)
with open(os.path.join(folder, 'state.json')) as file:
    raw_state = file.read()
    state = json.loads(raw_state)

def done(value=None, raw=False, code=0, changed=False):
    if changed:
        with open(os.path.join(folder, 'state.json'), 'w') as file:
            json.dump(state, file)
    if value is not None:
        reply = value if raw else json.dumps(value)
        if cache and not changed and not raw and code == 0 and all('\n' not in arg for arg in args):
            key = ''.join(str(len(arg.encode())) + ':' + arg for arg in args)
            with open(cache + '.new', 'w') as file:
                print(raw_state, key, reply, sep='\n', file=file)
            os.replace(cache + '.new', cache)
        sys.stdout.write(reply)
    sys.exit(code)

app = ['-a', state['app']]
name = 'TEALE_AUDIO_PIN'
rows = state['secrets']
if tool == 'flyctl':
    if state.get('pauseOperation') and args[:2] == ['secrets', state['pauseOperation']]:
        import time
        with open(os.path.join(folder, 'blocked'), 'w') as file:
            print(os.getppid(), file=file)
        until = time.monotonic() + 45
        while not os.path.exists(os.path.join(folder, 'resume')):
            assert time.monotonic() < until
            time.sleep(.025)
    probe = (f"""sh -c 'test "$FLY_MACHINE_ID" = "{state['machineID']}" && """
             """test -n "$TEALE_AUDIO_PIN" && printf %s "$TEALE_AUDIO_PIN" | sha256sum'""")
    if args == ['ssh', 'console', *app, '-C', probe] and state.get('livePin'):
        import hashlib
        done(hashlib.sha256(state['livePin'].encode()).hexdigest() + '  -\n', raw=True)
    if args == ['status', *app, '--json']:
        done({'Name': state['app'], 'Status': state.get('appStatus', 'deployed'),
              'Machines': [{'id': state['machineID'], 'state': state.get('machineState', 'started'),
                            'checks': [{'status': state.get('machineCheck', 'passing')}],
                            'config': {'metadata': {'fly_release_version': str(state['release'])}}}]})
    if args == ['releases', *app, '--json']:
        done([{'Status': state.get('releaseStatus', 'complete'), 'Version': state['release']}])
    if args == ['secrets', 'list', *app, '--json']:
        done([{'name': key, 'status': row['status'], 'digest': row['digest']} for key, row in rows.items()])
    if args == ['secrets', 'import', '--stage', *app]:
        import hashlib, re
        line = re.fullmatch(r"TEALE_AUDIO_PIN='([^'\r\n]+)'\n", sys.stdin.read())
        if line is None:
            sys.exit(2)
        value = line[1]
        config = json.loads(value)
        assert set(config) in ({'pin_id', 'requesters'}, {'pin_id', 'requesters', 'qwen_suppliers'}) and isinstance(config['requesters'], list) and 1 <= len(config.get('qwen_suppliers', [0])) <= 4 and all(isinstance(row, dict) and list(row) == ['supplier_id', 'supplier_public_hex'] for row in config.get('qwen_suppliers', []))
        rows[name] = {'status': state.get('importStatus', 'Staged'),
                      'digest': state.get('importDigest') or hashlib.sha256(value.encode()).hexdigest()[:16], 'value': value}
        done(changed=True, code=1 if state.get('importExit') else 0)
    if args == ['secrets', 'unset', '--stage', name, *app] and name in rows:
        rows[name]['unset'] = True
        rows[name]['status'] = 'Staged'
        done(changed=True)
    if args == ['secrets', 'deploy', *app] and name in rows and rows[name]['status'] == 'Staged':
        if state.get('beforeDeployExit'):
            done(code=1)
        if rows[name].pop('unset', False):
            del rows[name]
        else:
            rows[name]['status'] = state.get('deployStatus', 'Deployed')
            if state.get('deployDigest'):
                rows[name]['digest'] = state['deployDigest']
        state['livePin'] = rows.get(name, {}).get('value')
        state['release'] += 1
        done(changed=True, code=1 if state.get('deployExit') else 0)
if tool == 'gh' and len(args) in (2,4) and args[0] == 'api':
    prefix = 'repos/' + state['repo'] + '/'
    assert args[1].startswith(prefix)
    route = args[1][len(prefix):]
    if route == 'commits/main' and not args[2:]:
        drift = state.pop('drift', False)
        if drift:
            rows['OTHER_SETTING']['digest'] = 'changed'
        done({'sha': state['main']}, changed=drift)
    if route == 'pulls/1' and args[2:] == ['--jq','select(.state == "closed") | {merged}']:
        if state.get('pullState','closed') != 'closed':
            done()
        done({'merged': state.get('merged', True)})
    if route == 'compare/' + state['base'] + '...' + state['main'] and not args[2:]:
        done({'status': state.get('comparison', 'ahead')})
    for number, workflow, event in ((1, 'rust', 'push'), (2, 'gateway-deploy', 'workflow_run')):
        select = 'select(.status == "completed" and .event == "' + event + '")'
        projection = '{workflow_runs: [.workflow_runs[0] | ' + select + ' | {id, head_sha, head_branch, conclusion}]}'
        expected_route = 'actions/workflows/' + workflow + '.yml/runs?event=' + event + '&head_sha=' + state['main']
        if route == expected_route and args[2:] == ['--jq',projection]:
            if state.get('runStatus','completed') != 'completed' or state.get('event',event) != event:
                done({'workflow_runs': []})
            done({'workflow_runs': [{'id': state.get('rustID' if workflow == 'rust' else 'runID', number), 'head_sha': state['main'],
                                     'head_branch': 'main', 'conclusion': state.get('conclusion', 'success')}]})
    projection = '{jobs: [.jobs[] | select(.name == "fly-deploy") | {name, conclusion: (if .status == "completed" then .conclusion else null end)}]}'
    if route == 'actions/runs/2/jobs' and args[2:] == ['--jq',projection]:
        conclusion = state.get('jobConclusion','success') if state.get('jobStatus','completed') == 'completed' else None
        done({'jobs': [{'name': 'fly-deploy', 'conclusion': conclusion}]})
if tool == 'curl' and args == ['-q', '--max-time', '12', '--fail', '--silent', '--proto', '=https',
                               '--write-out', r'\n%{http_code}', state['health']]:
    done(json.dumps({'status': state.get('healthStatus', 'ok'), **({'audio': state['healthAudio']} if 'healthAudio' in state else {})}) + '\n' + state.get('httpCode', '200'), raw=True)
if tool == 'teale-cli' and args == ['--json', 'status']:
    done({'appVersion': '1.0 (example-build)', 'isServerRunning': state.get('running', True),
          'settings': {'wanRelayStatus': state.get('relay','connected'), 'wanBusy': state['busy']}})
sys.exit(2)
`;

// Keep the external command boundary. Repeated read-only requests can replay a
// previously validated answer only for byte-identical state and argument lists.
// Every mutation and cache miss still executes the strict Python double.
const fixtureCommand=`#!/bin/sh
export LC_ALL=C
tool=\${0##*/}
folder=\${0%/*}
slot=''
case "$tool:$1:$2" in
  flyctl:status:-a) slot=status ;;
  flyctl:releases:-a) slot=releases ;;
  flyctl:secrets:list) slot=inventory ;;
  gh:api:*/commits/main) slot=main ;;
  gh:api:*/pulls/*) slot=pull ;;
  gh:api:*/compare/*) slot=compare ;;
  gh:api:*/workflows/rust.yml/*) slot=rust ;;
  gh:api:*/workflows/gateway-deploy.yml/*) slot=deploy-workflow ;;
  gh:api:*/jobs) slot=jobs ;;
esac
cache=''
if [ -n "$slot" ]; then
  cache="$folder/reply-$slot"
  if [ -f "$cache" ]; then
    IFS= read -r state < "$folder/state.json" || :
    key=''
    for arg do key="$key\${#arg}:$arg"; done
    if { IFS= read -r saved && IFS= read -r request && IFS= read -r reply; } < "$cache" &&
       [ "$state" = "$saved" ] && [ "$key" = "$request" ]; then
      printf '%s\\n' "$tool $*" >> "$folder/commands"
      printf '%s' "$reply"
      exit 0
    fi
  fi
fi
exec /usr/bin/python3 -S "$folder/fixture.py" "$tool" "$cache" "$@"
`;

function mock() {
  // Faults are injected at the file boundary, outside the program under test.
  if (process.env.localFault==='transport timeout') {
    // Drive the production timeout callback only after the test writer is
    // inside its mutation. The assertion does not depend on machine speed.
    const schedule=global.setTimeout;
    global.setTimeout=(callback,delay,...args)=>{
      if (delay!==270000) return schedule(callback,delay,...args);
      return setInterval(()=>{
        if (fs.existsSync(path.join(process.cwd(),'bin','blocked'))) callback();
      },25);
    };
  }
  const write=fs.writeFileSync;
  fs.writeFileSync=function(file,...args) {
    if (typeof file==='string' && process.env.localFault && file.endsWith('.'+process.env.localFault))
      throw Object.assign(Error('disk full'),{code:'ENOSPC'});
    return write.call(fs,file,...args);
  };
  let finalRenamed=false;
  const rename=fs.renameSync;
  fs.renameSync=function(from,to) {
    rename.call(fs,from,to);
    finalRenamed=process.env.localFault==='final flush' && to.endsWith('.sealed');
  };
  const sync=fs.fsyncSync;
  fs.fsyncSync=function(fd) {
    if (fs.fstatSync(fd).isDirectory() && (process.env.localFault==='directory flush' || finalRenamed)) throw Error('flush failed');
    return sync.call(fs,fd);
  };
  const unlink=fs.unlinkSync;
  fs.unlinkSync=function(file) {
    if (process.env.localFault==='clear' && file.endsWith('roster.pending')) throw Error('read only');
    return unlink.call(fs,file);
  };
  const {network,pinId,supplier,members}=process.env;
  let updatedRole=false, approved=false;
  global.fetch=async(url,settings)=>{
    assert(url.startsWith('https://gateway.teale.com/v1/'));
    const route=url.split('/v1/')[1];
    const roster=JSON.parse(members);
    if (process.argv[2]==='approve') {
      const member=roster[roster.length-1];
      const resource='pins/'+pinId+'/members/'+member.deviceId;
      const fault=process.env.localFault;
      if (route===resource && settings.method==='PATCH') {
        assert.deepEqual(JSON.parse(settings.body),{servesModels:false});
        updatedRole=true;
        return {ok:true,json:async()=>({status:fault==='role ack'?'Partial':'ok'})};
      }
      if (route===resource+'/approve' && settings.method==='POST') {
        assert(updatedRole);
        assert.deepEqual(JSON.parse(settings.body),{});
        approved=true;
        return {ok:true,json:async()=>({status:fault==='approve ack'?'pending':'active'})};
      }
      member.status=approved && fault!=='approve readback'?'active':'pending';
      member.servesModels=updatedRole && fault==='role readback';
    }
    assert.equal(settings.method,'GET');
    const data={
      'account/summary':{email:'Owner@Example.com',devices:[{device_id:supplier}]},
      'pins':{staff:[{role:'admin',name:network,pinId}]},
      ['pins/'+pinId]:{pinId,name:network,yourRole:'admin',settings:{dinContributionDefault:false,priorityPolicy:'pin_first'}},
      ['pins/'+pinId+'/members']:roster
    }[route];
    assert(data);
    return {ok:true,json:async()=>data};
  };
}

// The tools load here, not at the top: this file is also preloaded into each
// roster child (-r), and a preloaded roster.cjs would stop the child running it.
async function test() {
  const packets=require('./envelopes.cjs');
  const {localKeys}=require('./requester.cjs');
  const {allowedNodes}=require('./operator.cjs');
  const temp=fs.mkdtempSync(path.join(os.tmpdir(),'pin-roster-'));
  try {
    const bin=path.join(temp,'bin');
    fs.mkdirSync(bin);
    fs.writeFileSync(path.join(bin,'fixture.py'),fake);
    for (const tool of ['flyctl','gh','curl','teale-cli']) fs.writeFileSync(path.join(bin,tool),fixtureCommand,{mode:0o700});
    const transport=path.join(bin,'transport');
    fs.writeFileSync(transport,String.raw`#!/usr/bin/python3 -S
import json, os, subprocess, sys, time
data = sys.stdin.buffer.read()
mode = json.loads(data)['mode']
fault = os.getenv('localFault')
mutation = mode in ('stage', 'activate', 'rollback')
if fault == 'delayed start' and mutation:
    with open('bin/delayed', 'w') as marker:
        marker.write('waiting')
    deadline = time.monotonic() + 45
    while not os.path.exists('bin/resume'):
        assert time.monotonic() < deadline
        time.sleep(.025)
result = subprocess.run(['/bin/sh', '-c', sys.argv[1]], input=data, stdout=subprocess.PIPE)
if mutation and fault == 'delayed start':
    with open('bin/delayed-result', 'w') as marker:
        marker.write(str(result.returncode))
if mutation and fault == 'lost reply':
    sys.exit(1)
if mutation and fault == 'mixed reply':
    reply = json.loads(result.stdout)
    reply['status'] = 'Unknown'
    print(json.dumps(reply))
else:
    sys.stdout.buffer.write(result.stdout)
sys.exit(result.returncode)
`,{mode:0o700});
    const network='example-audio-net';
    const pinId=crypto.randomUUID();
    const supplier=allowedNodes(fs.readFileSync(path.join(__dirname,'..','..','gateway','gateway.toml'),'utf8'))[0];
    const main=random().slice(0,40);
    const state={app:'example-gateway',repo:'example-org/example-repo',main,base:random().slice(0,40),health:'https://gateway.example/health',busy:false,release:7,machineID:random().slice(0,14),
      secrets:{TEALE_AUDIO_PILOT:{status:'Deployed',digest:'pilot-digest'},OTHER_SETTING:{status:'Deployed',digest:'other-digest'}}};
    const flyState=()=>JSON.parse(fs.readFileSync(path.join(bin,'state.json'),'utf8'));
    const setFly=change=>fs.writeFileSync(path.join(bin,'state.json'),JSON.stringify({...flyState(),...change}));
    fs.writeFileSync(path.join(bin,'state.json'),JSON.stringify(state));
    const config={network,ownerEmails:['owner@example.com'],apiKeyFile:'api-key',stateDir:'state',contactFile:'enrollment-public.json',pilotVerifierFile:'pilot.txt',
      supplier:{name:'example-supplier',deviceId:supplier},
      release:{command:[],path:[bin],flyApp:state.app,githubRepo:state.repo,requiredCommit:state.base,requiredPulls:[1],minRelease:5,
        supplierCli:['teale-cli'],supplierAppVersion:'example-build',healthUrl:state.health}};
    const configFile=path.join(temp,'operator.json');
    packets.save(configFile,JSON.stringify(config));
    packets.save(path.join(temp,'api-key'),'example-token');
    packets.save(path.join(temp,'pilot.txt'),random()+'\n');
    const operator=localKeys(true,path.join(temp,'state'));
    packets.save(path.join(temp,config.contactFile),JSON.stringify({network,...packets.contact(operator)}));
    const members=[{displayName:'example-supplier',deviceId:supplier,nodePubkey:supplier,status:'active',servesModels:true,offersExit:false,wgPubkey:random()}];
    let localFault='';
    function usePrefix(enabled) {
      config.release.command=enabled?[transport]:[];
      fs.writeFileSync(configFile,JSON.stringify(config));
    }
    const commandArgs=args=>['-r',__filename,path.join(__dirname,'roster.cjs'),...args];
    const options=()=>({cwd:temp,env:{HOME:temp,localFault,PATH:'/usr/bin:/bin',TEALE_PIN_OPERATOR_CONFIG:configFile,
      network,pinId,supplier,members:JSON.stringify(members)},encoding:'utf8'});
    const roster=(...args)=>spawnSync(process.execPath,commandArgs(args),{...options(),timeout:60000});
    // A spawn error and a signal come first: a child the timeout ended reads
    // as ETIMEDOUT, not as an exit status with empty stderr.
    const outcome=(args,result)=>args[0]+': '+(result.error?result.error.message+'. ':'')+
      (result.signal?'Signal '+result.signal+'. ':'')+result.stderr;
    const ok=(...args)=>{
      const result=roster(...args);
      assert.equal(result.status,0,outcome(args,result));
      return result.stdout.trim();
    };
    const stops=(where,...args)=>{
      const result=roster(...args);
      assert(!result.error,outcome(args,result));
      assert.notEqual(result.status,0);
      assert(result.stderr.includes('Stopped at '+where),outcome(args,result));
    };
    const runTool=(tool,args,input)=>spawnSync(path.join(bin,tool),args,{input,encoding:'utf8',timeout:5000});
    const fly=(args,input)=>{
      const result=runTool('flyctl',[...args,'-a',state.app],input);
      assert.equal(result.status,0,'flyctl '+args.join(' '));
    };
    const app=['-a',state.app];
    const healthArgs=['-q','--max-time','12','--fail','--silent','--proto','=https','--write-out',String.raw`\n%{http_code}`,state.health];
    const prefix='repos/'+state.repo+'/';
    for (const [tool,args,input] of [
      ['flyctl',['status',...app]],['flyctl',['releases',...app,'--json','--extra']],
      ['flyctl',['secrets','list',...app]],['flyctl',['secrets','import','--stage',...app],'TEALE_AUDIO_PIN=x\n'],
      ['flyctl',['secrets','import','--stage',...app],"TEALE_AUDIO_PIN='{}' junk\n"],
      ['flyctl',['secrets','deploy',...app,'--extra']],['gh',['api',prefix+'pulls/1/extra']],
      ['gh',['api',prefix+'commits/main','unexpected']],['gh',['api',prefix+'actions/workflows/rust.yml/runs?event=push']],
      ['curl',[...healthArgs,'--extra']],['curl',['--unknown',state.health]]
    ]) assert.equal(runTool(tool,args,input).status,2,'double accepted '+tool+' '+args.join(' '));
    function testApprovalFailures(args,deviceID) {
      for (const [fault,message] of [
        ['role ack','Requester-only role update requested. Result unconfirmed.'],
        ['role readback','Gateway accepted the requester-only role update. Approval has not been requested.'],
        ['approve ack','Requester-only role confirmed. Approval requested, membership unconfirmed.'],
        ['approve readback','Gateway reported active membership. The membership read-back did not finish.']
      ]) {
        localFault=fault;
        const proc=spawnSync(process.execPath,['-r',__filename,path.join(__dirname,'operator.cjs'),'approve',...args],options());
        assert.equal(proc.status,1);
        assert.equal(proc.stdout,'');
        assert.deepEqual(proc.stderr.trimEnd().split('\n').slice(1),['Remote: '+message,
          'Local: No local file was changed by approval.','Next: node operator.cjs inventory '+deviceID]);
      }
      localFault='';
      console.log('testApprovalFailures passed.');
    }

    // Restore an independent operator and release-host fixture before each cell.
    // Stage × post-deploy health is not applicable: staging never deploys.
    async function testReleaseFaultMatrix(args,release) {
      const stateDir=path.join(temp,'state');
      const journal=path.join(stateDir,'roster.pending');
      const log=path.join(bin,'commands');
      function snapshot(name) {
        const directory=path.join(temp,name);
        fs.cpSync(stateDir,directory,{recursive:true});
        return {directory,fly:flyState()};
      }
      function restore(saved) {
        localFault='';
        usePrefix(false);
        fs.rmSync(stateDir,{recursive:true});
        fs.mkdirSync(stateDir,{mode:0o700});
        fs.cpSync(saved.directory,stateDir,{recursive:true});
        fs.writeFileSync(path.join(bin,'state.json'),JSON.stringify(saved.fly));
        fs.writeFileSync(log,'');
      }
      function failed(mode,remote,local,next) {
        const result=roster(mode,...args,main,String(release));
        assert.equal(result.status,1,mode+' '+result.stderr);
        assert.equal(result.stdout,'');
        const lines=result.stderr.trimEnd().split('\n');
        assert.equal(lines.length,4,result.stderr);
        assert.match(lines[0],/^Stopped at /);
        assert.match(lines[1],remote,result.stderr);
        assert.match(lines[2],local,result.stderr);
        assert.match(lines[3],next,result.stderr);
        return lines;
      }
      const launch=mode=>ok(mode,...args,main,String(release));
      const clean=snapshot('clean');
      launch('stage');
      const staged=snapshot('staged');
      const list=/^Next: flyctl secrets list -a example-gateway --json$/;
      const status=/^Next: flyctl status -a example-gateway --json$/;
      for (const mode of ['stage','activate']) {
        const start=mode==='stage'?clean:staged;
        const isStage=mode==='stage';
        for (const fault of ['Unknown','Partial','local write','unhealthy after deploy','non-integer run id']) {
          if (isStage && fault==='unhealthy after deploy') continue;
          restore(start);
          if (fault==='Unknown' || fault==='Partial') {
            setFly(isStage?{importStatus:fault}:{deployStatus:fault});
            failed(mode,isStage?new RegExp('^Remote: Fly accepted the import.*'+fault):new RegExp('^Remote: Newer release 8 is live.*Fly reports roster status '+fault),
              /^Local: Sealed pending record retained/,isStage?list:status);
            assert.equal(flyState().secrets.TEALE_AUDIO_PIN.status,fault);
            assert.equal(flyState().release,isStage?release:release+1);
            assert.match(ok('pending'),/SHA-256 [a-f0-9]{64}/);
            stops('live rollout','recover');
            assert(fs.existsSync(journal));
          } else if (fault==='local write') {
            localFault='pending';
            failed(mode,isStage?/^Remote: This command made no remote change/:/^Remote: Roster is staged/,
              isStage?/^Local: No receipt was written/:/^Local: Completed staging receipt retained/,/^Next: nothing to undo$/);
            assert.deepEqual(flyState(),start.fly);
            assert(!fs.existsSync(journal));
          } else if (fault==='unhealthy after deploy') {
            setFly({healthStatus:'unavailable'});
            failed('activate',/^Remote: Newer release 8 is live\. The roster was deployed\. Health is unverified/,
              /^Local: Sealed pending record retained\. Completed staging receipt retained/,status);
            assert.equal(flyState().release,release+1);
            assert.equal(flyState().secrets.TEALE_AUDIO_PIN.status,'Deployed');
            const refused=roster('recover');
            assert.equal(refused.status,1);
            assert.match(refused.stderr,/Observed roster: Deployed on release 8.*Health verification failed/);
            assert.match(refused.stderr,/Next: node roster.cjs rollback absent/);
            setFly({healthStatus:'ok'});
            assert.match(ok('recover'),/Deployed on release 8/);
          } else {
            setFly({runID:'2'});
            failed(mode,isStage?/^Remote: This command made no remote change/:/^Remote: The roster was already staged/,
              /^Local: Pending record removed/,/^Next: nothing to undo$/);
            assert(!fs.readFileSync(log,'utf8').includes('/jobs'));
            assert.deepEqual(flyState().secrets,start.fly.secrets);
            assert(!fs.existsSync(journal));
          }
        }

        // Valid inventory enum, wrong terminal state: only the postcondition
        // rejects it. Unknown/Partial above separately exercise the allowlist
        // on a recover read, which has no stage/activate postcondition.
        restore(start);
        setFly(isStage?{importStatus:'Deployed'}:{deployStatus:'Staged'});
        failed(mode,isStage?/^Remote: Fly accepted the import.*Deployed/:/^Remote: Newer release 8 is live.*verification did not finish/,
          /^Local: Sealed pending record retained/,isStage?list:status);
        assert(fs.existsSync(journal));

        restore(start);
        localFault='directory flush';
        failed(mode,isStage?/^Remote: This command made no remote change/:/^Remote: Roster is staged/,
          /^Local: Pending record written, directory flush unconfirmed/,/^Next: node roster.cjs recover$/);
        assert.deepEqual(flyState(),start.fly);
        assert(fs.existsSync(journal));
        localFault='';
        assert.match(ok('recover'),/Pending record cleared/);

        restore(start);
        setFly(isStage?{importExit:true}:{deployExit:true});
        failed(mode,isStage?/^Remote: Import result unconfirmed.*Staged on release 7/:/^Remote: Newer release 8 is live.*roster was deployed/,
          /^Local: Sealed pending record retained/,isStage?list:status);
        assert.equal(flyState().secrets.TEALE_AUDIO_PIN.status,isStage?'Staged':'Deployed');
        assert(fs.existsSync(journal));

        // Disk errors at the final receipt/cleanup boundary occur after Fly
        // changed. Check the actual saved intent, recovery and remote version.
        restore(start);
        localFault=isStage?'sealed':'clear';
        failed(mode,isStage?/^Remote: Roster is staged on release 7/:/^Remote: Newer release 8 is live/,
          /^Local: Sealed pending record retained/,isStage?/^Next: node roster.cjs pending$/:/^Next: node roster.cjs recover$/);
        localFault='';
        const intent=packets.unseal(operator,packets.read(journal,0o600,32768),operator,network).payload;
        assert.equal(intent.mode,mode);
        assert.equal(intent.rows[0].label,args[0]);
        assert.equal(intent.before.version,release);
        if (isStage) {
          assert.equal(fs.readdirSync(stateDir).filter(file=>file.endsWith('.sealed')).length,0);
          stops('reconcile pending receipt','recover');
          fly(['secrets','unset','--stage','TEALE_AUDIO_PIN']);
          fly(['secrets','deploy']);
        }
        const saved=packets.read(journal,0o600,32768);
        const recovered=ok('recover');
        assert.match(recovered,/Pending record cleared/);
        const archiveID=recovered.match(/Archived attempt: node roster\.cjs pending ([0-9a-f-]{36})/)[1];
        const archive=path.join(stateDir,'roster-attempt-'+archiveID+'.record');
        assert.deepEqual(packets.read(archive,0o600,32768),saved);
        assert.match(ok('pending',archiveID),/SHA-256 [a-f0-9]{64}/);
        assert(!fs.existsSync(journal));

        // The remote command actually ran but its response was lost. The
        // operator must see uncertainty and keep the record for reconciliation.
        for (const fault of ['lost reply','mixed reply']) {
          restore(start);
          localFault=fault;
          usePrefix(true);
          failed(mode,isStage?/^Remote: Import requested.*may already be staged/:/^Remote: Deploy requested.*may already be live/,
            /^Local: Sealed pending record retained/,/^Next: node roster.cjs pending$/);
          assert(fs.existsSync(journal));
          assert.equal(flyState().secrets.TEALE_AUDIO_PIN.status,isStage?'Staged':'Deployed');
        }
      }
      for (const [field,value,where] of [
        ['appStatus','Unknown','live rollout'],['machineState','Partial','live rollout'],
        ['machineCheck','Unknown','live rollout'],['releaseStatus','Partial','live rollout'],
        ['merged',false,'main and deployment'],['pullState','open','main and deployment'],
        ['pullState',null,'main and deployment'],['runStatus',null,'main and deployment'],
        ['event','pull_request','main and deployment'],['jobStatus',null,'main and deployment'],
        ['comparison','diverged','main and deployment'],['runStatus','in_progress','main and deployment'],
        ['conclusion','cancelled','main and deployment'],['jobStatus','in_progress','main and deployment'],
        ['jobConclusion','skipped','main and deployment'],['busy',0,'supplier readiness'],
        ['running','true','supplier readiness'],['relay','Unknown','supplier readiness'],
        ['runID',true,'main and deployment'],['runID',-1,'main and deployment'],
        ['runID',0,'main and deployment'],['runID',1.5,'main and deployment'],['rustID',false,'main and deployment'],
        ['httpCode','302','deployment and health']
      ]) {
        restore(staged);
        setFly({[field]:value});
        stops(where,'activate',...args,main,String(release));
        if (field==='runID') assert(!fs.readFileSync(log,'utf8').includes('/jobs'));
      }
      restore(clean);
      localFault='final flush';
      failed('stage',/^Remote: Roster is staged/,/^Local: Sealed pending record retained. Completed receipt written, directory flush unconfirmed/,
        /^Next: node roster.cjs pending$/);
      localFault='';
      assert.match(ok('recover'),/Staged on release 7/);
      assert.match(launch('activate'),/healthy release 8/);

      // A completed staging receipt may still match after a rollback stops
      // between unset and deploy. Only a restored target settles that request.
      restore(clean);
      localFault='final flush';
      failed('stage',/^Remote: Roster is staged/,/^Local: Sealed pending record retained/,/^Next: node roster.cjs pending$/);
      localFault='';
      setFly({beforeDeployExit:true});
      stops('rollback and health','rollback','absent');
      const partialRollback=roster('recover');
      assert.equal(partialRollback.status,1);
      assert.match(partialRollback.stderr,/Observed roster: Staged.*No matching completed receipt/);
      assert.match(partialRollback.stderr,/Next: node roster.cjs rollback absent/);
      setFly({beforeDeployExit:false});
      assert.match(ok('rollback','absent'),/Rollback checked/);
      assert.match(ok('recover'),/absent on release 8/);

      restore(staged);
      const source=packets.digest(Buffer.from(staged.fly.secrets.TEALE_AUDIO_PIN.digest));
      setFly({deployDigest:'changed-at-deploy'});
      failed('activate',/^Remote: Newer release 8 is live.*verification did not finish/,/^Local: Sealed pending record retained/,status);
      const observed=packets.digest(Buffer.from(flyState().secrets.TEALE_AUDIO_PIN.digest));
      const verify=['recover','--verified-live',source,observed,String(release+1)];
      assert(roster('recover').stderr.includes('node roster.cjs '+verify.join(' ')));
      assert.match(ok(...verify),/Deployed on release 8/);
      assert.equal(ok('show',source),ok('show',observed));

      // An unhealthy first deployment can instead be rolled back and reconciled.
      restore(staged);
      const restoredReceipt=fs.readdirSync(stateDir).find(file=>file.endsWith('.sealed'));
      const restoredPath=path.join(stateDir,restoredReceipt);
      const legacy=packets.unseal(operator,packets.read(restoredPath,0o600,32768),operator,network).payload;
      delete legacy.previousReceipt;
      fs.writeFileSync(restoredPath,packets.seal(operator,operator,legacy,network));
      setFly({healthStatus:'unavailable'});
      failed('activate',/^Remote: Newer release 8 is live/,/^Local: Sealed pending record retained/,status);
      fly(['secrets','unset','--stage','TEALE_AUDIO_PIN']);
      assert.equal(flyState().secrets.TEALE_AUDIO_PIN.unset,true);
      fly(['secrets','deploy']);
      setFly({healthStatus:'ok'});
      stops('reconcile pending receipt','recover');
      assert.match(ok('recover','absent'),/absent on release 9/);
      restore(clean);
      localFault='directory flush';
      failed('stage',/^Remote: This command made no remote change/,/^Local: Pending record written/,/^Next: node roster.cjs recover$/);
      localFault='';
      const hostLock=path.join(temp,'.teale-roster-'+state.app+'.lock');
      fs.renameSync(hostLock,hostLock+'.saved');
      try {
        const otherHost=roster('recover');
        assert.equal(otherHost.status,1);
        assert.match(otherHost.stderr,/did not open the lock recorded for this attempt/);
        assert(fs.existsSync(journal));
      } finally {
        fs.renameSync(hostLock+'.saved',hostLock);
      }
      const old=packets.unseal(operator,packets.read(journal,0o600,32768),operator,network).payload;
      delete old.attempt;
      delete old.before.lockId;
      fs.writeFileSync(journal,packets.seal(operator,operator,old,network));
      assert.match(ok('pending'),/previous tool used no release-host lock/);
      assert.match(roster('recover').stderr,/reconcile this record with the previous tool/);
      assert.match(roster('rollback','absent').stderr,/reconcile this record with the previous tool/);
      assert(fs.existsSync(journal));
      fs.writeFileSync(journal,'unreadable fixture');
      for (const command of ['pending','recover']) {
        const unreadable=roster(command);
        assert.equal(unreadable.status,1);
        assert.match(unreadable.stderr,/Current release-host state has not been observed/);
        assert.match(unreadable.stderr,/Pending record present. Its contents could not be verified/);
        assert.match(unreadable.stderr,/Next: Check the operator configuration.*node roster.cjs pending/);
      }
      assert(fs.existsSync(journal));
      restore(clean);
      // Another operator process holds the same directory lock across commands.
      const fd=fs.openSync(stateDir,'r');
      try {
        const lock=spawnSync('/usr/bin/python3',['-I','-c','import fcntl; fcntl.flock(3,fcntl.LOCK_EX)'],
          {stdio:['ignore','ignore','ignore',fd]});
        assert.equal(lock.status,0);
        const busy=roster('stage',...args,main,String(release));
        assert.equal(busy.status,1);
        assert.match(busy.stderr,/Another operator command holds the local state directory lock/);
        assert.match(busy.stderr,/Next: Wait for the other operator command to finish/);
        assert.deepEqual(flyState(),clean.fly);
      } finally { fs.closeSync(fd); }
      async function waitFor(file) {
        const until=Date.now()+45000;
        while (!fs.existsSync(file)) {
          assert(Date.now()<until,'timed out waiting for '+path.basename(file));
          await new Promise(resolve=>setTimeout(resolve,25));
        }
      }
      async function testInterruptedRelease(mode,prefix,interruption) {
        const isStage=mode==='stage';
        restore(isStage?clean:staged);
        usePrefix(prefix);
        const blocked=path.join(bin,'blocked'), resume=path.join(bin,'resume');
        fs.rmSync(blocked,{force:true});
        fs.rmSync(resume,{force:true});
        setFly({pauseOperation:isStage?'import':'deploy'});
        if (interruption==='timeout') localFault='transport timeout';
        const call=mode==='rollback'?['rollback','absent']:[mode,...args,main,String(release)];
        const child=spawn(process.execPath,commandArgs(call),options());
        let err='',out='';
        child.stderr.on('data',chunk=>{err+=chunk;});
        child.stdout.on('data',chunk=>{out+=chunk;});
        const ended=new Promise((resolve,reject)=>{child.once('error',reject);child.once('close',resolve);});
        try {
          await waitFor(blocked);
          if (interruption==='orphan') {
            process.kill(Number(fs.readFileSync(blocked,'utf8')),'SIGKILL');
          } else if (interruption!=='timeout') child.kill(interruption);
          await ended;
          assert.equal(out,'');
          if (interruption!=='SIGKILL') {
            assert.match(err,/Remote: (Import|Deploy|Rollback) requested/);
            assert.match(err,/Local: Sealed pending record retained/);
            assert.match(err,/Next: node roster.cjs pending\n$/);
          }
          localFault='';
          const busy=roster('recover');
          assert.equal(busy.status,1);
          assert.equal(busy.stdout,'');
          assert.match(busy.stderr,/release command still holds the release-host lock/);
          assert.match(busy.stderr,/Next: node roster.cjs recover/);
          assert.match(ok('pending'),/Current roster state is unknown/);
          assert(fs.existsSync(journal));
        } finally {
          fs.writeFileSync(resume,'go');
        }
        // The writer has a gate, not a sleep. Wait for the lock to be free.
        const until=Date.now()+45000;
        let result;
        do {
          result=roster('recover');
          if (!result.stderr.includes('release host busy')) break;
          assert(Date.now()<until);
          await new Promise(resolve=>setTimeout(resolve,25));
        } while (true);
        if (isStage) {
          assert.equal(result.status,1);
          assert.match(result.stderr,/Observed roster: Staged on release 7/);
          assert.match(result.stderr,/No matching completed receipt/);
          assert.match(result.stderr,/Next: node roster.cjs rollback absent/);
          assert(fs.existsSync(journal));
          assert.match(ok('rollback','absent'),/Rollback checked/);
          assert.match(ok('recover'),/absent on release 8/);
        } else {
          assert.equal(result.status,0,result.stderr);
          assert.match(result.stdout,mode==='rollback'?/absent on release 8/:/Deployed on release 8/);
          assert(fs.readFileSync(log,'utf8').includes('curl -q'));
        }
        assert(!fs.existsSync(journal));
      }

      await testInterruptedRelease('activate',false,'SIGINT');
      await testInterruptedRelease('stage',true,'SIGHUP');
      await testInterruptedRelease('activate',true,'SIGTERM');
      await testInterruptedRelease('stage',false,'orphan');
      await testInterruptedRelease('activate',true,'SIGKILL');
      await testInterruptedRelease('stage',false,'timeout');
      await testInterruptedRelease('rollback',true,'SIGHUP');
      console.log('testInterruptedRelease passed.');

      // An ssh prefix can receive stdin and start Python AFTER recovery.
      // The already consumed reservation must keep that delayed call inert.
      restore(clean);
      usePrefix(true);
      localFault='delayed start';
      fs.rmSync(path.join(bin,'resume'),{force:true});
      const delayed=spawn(process.execPath,commandArgs(['stage',...args,main,String(release)]),{...options(),stdio:'ignore'});
      const ended=new Promise(resolve=>delayed.once('close',resolve));
      try {
        await waitFor(path.join(bin,'delayed'));
        delayed.kill('SIGKILL');
        await ended;
        localFault='';
        assert.match(ok('recover'),/absent on release 7/);
      } finally {
        fs.writeFileSync(path.join(bin,'resume'),'go');
      }
      await waitFor(path.join(bin,'delayed-result'));
      assert.equal(fs.readFileSync(path.join(bin,'delayed-result'),'utf8'),'1');
      assert.deepEqual(flyState(),clean.fly);
      restore(clean);
      console.log('testDelayedReleaseStart and testReleaseFaultMatrix passed.');
    }
    function rollback(receipt) {
      function listed() {
        const result=runTool('flyctl',['secrets','list',...app,'--json']);
        assert.equal(result.status,0);
        return JSON.parse(result.stdout);
      }
      const others=rows=>rows.filter(row=>row.name!=='TEALE_AUDIO_PIN');
      const before=listed();
      assert(others(before).every(row=>row.status==='Deployed'));
      const release=flyState().release;
      if (receipt) {
        const digest=ok('show',receipt).split('\n')[1];
        const value=ok('show',receipt,'--show-value').split('\n')[1];
        assert.equal(digest,'SHA-256 '+packets.digest(Buffer.from(value)));
        fly(['secrets','import','--stage'],"TEALE_AUDIO_PIN='"+value+"'\n");
      } else fly(['secrets','unset','--stage','TEALE_AUDIO_PIN']);
      const staged=listed();
      assert.deepEqual(others(staged),others(before));
      const pin=staged.find(row=>row.name==='TEALE_AUDIO_PIN');
      assert.equal(pin.status,'Staged');
      if (receipt) assert.equal(packets.digest(Buffer.from(pin.digest)),receipt);
      fly(['secrets','deploy']);
      const after=listed();
      assert.deepEqual(others(after),others(before));
      const deployed=after.find(row=>row.name==='TEALE_AUDIO_PIN');
      if (receipt) {
        assert.equal(deployed.status,'Deployed');
        assert.equal(deployed.digest,pin.digest);
      } else assert.equal(deployed,undefined);
      const status=runTool('flyctl',['status',...app,'--json']);
      const releases=runTool('flyctl',['releases',...app,'--json']);
      assert.equal(status.status,0);
      assert.equal(releases.status,0);
      const appStatus=JSON.parse(status.stdout);
      const [live]=JSON.parse(releases.stdout);
      assert.equal(appStatus.Status,'deployed');
      assert(appStatus.Machines[0].checks.every(row=>row.status==='passing'));
      assert.equal(live.Status,'complete');
      assert.equal(live.Version,release+1);
      const health=runTool('curl',healthArgs);
      assert.equal(health.status,0);
      const [body,http]=health.stdout.split('\n');
      assert.equal(http,'200');
      assert.equal(JSON.parse(body).status,'ok');
    }

    const enrolled=[];
    for (const label of ['Q','Example-Box-2','z'+'a1-'.repeat(10)+'9']) {
      const box=localKeys(true,path.join(temp,'box-'+enrolled.length));
      const file=path.join(temp,'request-'+enrolled.length);
      packets.save(file,packets.request(path.join(temp,'box-'+enrolled.length),box,{network,...packets.contact(operator)},label));
      const args=[label,packets.fingerprint(box.deviceID),file];
      const release=flyState().release;
      assert.match(ok('rehearse'),new RegExp('Rehearsed against release '+release));
      stops('verify every active device','stage',...args,main,String(release));
      members.push({displayName:label,deviceId:box.deviceID,nodePubkey:box.deviceID,pinId,status:'active',servesModels:false,offersExit:false,wgPubkey:box.wgPubkey,loadedModels:'[]'});
      if (!enrolled.length) {
        testApprovalFailures(args,box.deviceID);
        await testReleaseFaultMatrix(args,release);
      }
      stops('roster','stage',...args,main,String(release+1));
      stops('live rollout','activate',...args,main,String(release));
      assert.match(ok('stage',...args,main,String(release)),new RegExp('Retained '+enrolled.length+' existing'));
      stops('live rollout','stage',...args,main,String(release));
      stops('live rollout','rehearse');
      setFly({busy:true});
      stops('supplier readiness','activate',...args,main,String(release));
      setFly({busy:false,main:random().slice(0,40)});
      stops('main and deployment','activate',...args,main,String(release));
      setFly({main});
      if (!enrolled.length) {
        const secrets=flyState().secrets;
        setFly({drift:true});
        stops('preflight','activate',...args,main,String(release));
        setFly({secrets});
      }
      assert.equal(flyState().secrets.TEALE_AUDIO_PIN.status,'Staged');
      assert.match(ok('activate',...args,main,String(release)),new RegExp('deployed on healthy release '+(release+1)));
      const receipt=crypto.createHash('sha256').update(flyState().secrets.TEALE_AUDIO_PIN.digest).digest('hex');
      enrolled.push({label,deviceID:box.deviceID,args,receipt});
      stops('roster','stage',...args,main,String(release+1));
      const live=flyState().secrets;
      assert.equal(live.TEALE_AUDIO_PIN.status,'Deployed');
      assert.deepEqual(live.TEALE_AUDIO_PILOT,state.secrets.TEALE_AUDIO_PILOT);
      assert.deepEqual(live.OTHER_SETTING,state.secrets.OTHER_SETTING);
      const value=JSON.parse(live.TEALE_AUDIO_PIN.value);
      assert.equal(value.pin_id,pinId);
      assert.deepEqual(value.requesters.map(row=>row.device_id),enrolled.map(row=>row.deviceID));
      console.log(label+': rehearsed, staged and activated; guards held.');
    }
    const latest=flyState().secrets.TEALE_AUDIO_PIN.value;
    const [labels,summary]=ok('show',enrolled[2].receipt).split('\n');
    assert.equal(summary,'SHA-256 '+packets.digest(Buffer.from(latest)));
    const shown=ok('show',enrolled[2].receipt,'--show-value').split('\n')[1];
    assert.equal(labels,enrolled.map(row=>row.label).join(' '));
    assert.deepEqual(JSON.parse(shown),JSON.parse(latest));
    console.log('Roster show returns the deployed value for rollback.');

    // README rollback: put the second receipt's value back and deploy it, as
    // flyctl on the release host would. Then add the third box once more,
    // under a new label and past a receipt left half-written by a crash.
    function testChangedRollbackDigest(source) {
      const original=ok('show',source,'--show-value').split('\n')[1];
      setFly({importDigest:'changed-on-reimport'});
      const release=flyState().release;
      stops('rollback and health','rollback',source);
      assert.equal(flyState().release,release);
      assert.equal(flyState().secrets.TEALE_AUDIO_PIN.status,'Staged');
      assert(ok('pending').includes('Next: node roster.cjs rollback '+source+' --reimport'));
      const reimported=ok('rollback',source,'--reimport');
      assert.match(reimported,/live value needs verification. Pending record retained/);
      const after=flyState();
      assert.equal(after.livePin,original);
      const digest=packets.digest(Buffer.from(after.secrets.TEALE_AUDIO_PIN.digest));
      assert.notEqual(digest,source);
      const prior=ok('show',source);
      const command=['recover','--verified-live',source,digest,String(after.release)];
      const refused=roster('recover');
      assert.equal(refused.status,1);
      assert(reimported.includes('Next: node roster.cjs '+command.join(' ')));
      assert(refused.stderr.includes('node roster.cjs '+command.join(' ')));
      assert.match(ok('pending'),/No matching completed receipt/);
      stops('verify live roster value',...command.slice(0,-1),String(release));
      stops('verify live roster value','recover','--verified-live',source,source,String(after.release));
      setFly({livePin:original+' '});
      stops('verify live roster value',...command);
      assert(!fs.existsSync(path.join(temp,'state','roster-'+digest+'.sealed')));
      setFly({livePin:original,healthStatus:'unavailable'});
      stops('recovery health',...command);
      setFly({healthStatus:'ok'});
      assert.match(ok(...command),/Pending record cleared/);
      assert.equal(ok('show',digest),prior);
      assert.match(ok('rehearse'),/No changes/);
      setFly({importDigest:null});
      console.log('testChangedRollbackDigest passed.');
    }
    testChangedRollbackDigest(enrolled[1].receipt);
    const [earlier,value]=ok('show',enrolled[1].receipt,'--show-value').split('\n');
    assert.equal(earlier,enrolled.slice(0,2).map(row=>row.label).join(' '));
    rollback(enrolled[1].receipt);
    assert.equal(flyState().livePin,value);
    assert.match(ok('rehearse'),/No changes/);
    const third=localKeys(false,path.join(temp,'box-2'));
    const again=path.join(temp,'request-again');
    packets.save(again,packets.request(path.join(temp,'box-2'),third,{network,...packets.contact(operator)},'Renamed-Box'));
    const args=['Renamed-Box',packets.fingerprint(third.deviceID),again];
    packets.save(path.join(temp,'state','roster-'+enrolled[2].receipt+'.sealed.next'),'stale');
    const release=flyState().release;
    stops('verify every active device','stage',...args,main,String(release));
    members.find(row=>row.deviceId===third.deviceID).displayName='Renamed-Box';
    assert.match(ok('stage',...args,main,String(release)),/Retained 2 existing/);
    assert.match(ok('activate',...args,main,String(release)),new RegExp('deployed on healthy release '+(release+1)));
    assert.equal(flyState().secrets.TEALE_AUDIO_PIN.value,latest);
    assert.equal(ok('show',enrolled[2].receipt).split('\n')[0],[...earlier.split(' '),'Renamed-Box'].join(' '));
    console.log('Rolled back one box, added it again under a new label: receipt replaced, same value deployed.');

    rollback(null);
    assert.equal(flyState().livePin,null);
    assert.equal(flyState().secrets.TEALE_AUDIO_PIN,undefined);
    assert.deepEqual(flyState().secrets,state.secrets);
    assert.match(ok('rehearse'),/No changes/);
    await testBatchAndQwen();

    // Several boxes in one stage through a manifest, and the shared Qwen list:
    // resolved by stage --suppliers, carried by later stages, restored by rollback.
    async function testBatchAndQwen() {
      const stateDir=path.join(temp,'state');
      const journal=path.join(stateDir,'roster.pending');
      const log=path.join(bin,'commands');
      const folder=path.join(temp,'manifests');
      fs.mkdirSync(folder);
      const pin=()=>flyState().secrets.TEALE_AUDIO_PIN;
      const receiptOf=()=>packets.digest(Buffer.from(pin().digest));
      const live=()=>flyState().release;
      const files=()=>Object.fromEntries(fs.readdirSync(stateDir).map(name=>[name,fs.readFileSync(path.join(stateDir,name))]));
      const writes=()=>fs.readFileSync(log,'utf8').split('\n').filter(line=>/^flyctl secrets (import|unset|deploy) /.test(line)).length;
      // A refusal leaves Fly, the state folder and the commands Fly saw as they were.
      function refused(where,...args) {
        const fly=flyState(), saved=files(), before=writes();
        stops(where,...args);
        assert.deepEqual(flyState(),fly);
        assert.deepEqual(files(),saved);
        assert.equal(writes(),before);
        assert(!fs.existsSync(journal));
      }
      let boxes=0;
      function newBox(label,{status='active',created}={}) {
        const root=path.join(temp,'batch-box-'+boxes), file=path.join(temp,'batch-request-'+boxes);
        boxes++;
        const box=localKeys(true,root);
        const contact={network,...packets.contact(operator)};
        packets.save(file,created===undefined?packets.request(root,box,contact,label):
          packets.seal(box,contact,{action:'enroll',label,grant_sha256:random(),created},network));
        members.push({displayName:label,deviceId:box.deviceID,nodePubkey:box.deviceID,pinId,status,servesModels:false,offersExit:false,wgPubkey:box.wgPubkey,loadedModels:'[]'});
        const grant=created===undefined?packets.digest(packets.read(path.join(root,'audio.next'),0o400)):undefined;
        return {label,fingerprint:packets.fingerprint(box.deviceID),request:'../'+path.basename(file),file,row:{device_id:box.deviceID,grant_sha256:grant}};
      }
      // Request paths are relative to the manifest's own folder, not to the working directory.
      let manifests=0;
      function manifest(entries,raw) {
        const file=path.join(folder,'manifest-'+(manifests++)+'.json');
        fs.writeFileSync(file,raw===undefined?JSON.stringify(entries.map(({label,fingerprint,request})=>({label,fingerprint,request}))):raw);
        return file;
      }
      const batch=(mode,file)=>[mode,'--batch',file,main,String(live())];
      const single=(mode,box)=>[mode,box.label,box.fingerprint,box.file,main,String(live())];
      const suppliersForm=mode=>[mode,'--suppliers',main,String(live())];
      // The settings value as text, keys in the gateway's order.
      const quoted=(key,value)=>'"'+key+'":"'+value+'"';
      const valueText=(rows,suppliers=[])=>'{'+quoted('pin_id',pinId)+',"requesters":['+
        rows.map(row=>'{'+quoted('device_id',row.device_id)+','+quoted('grant_sha256',row.grant_sha256)+'}').join(',')+']'+
        (suppliers.length?',"qwen_suppliers":['+suppliers.map(entry=>'{'+quoted('supplier_id',entry.supplier_id)+','+
          quoted('supplier_public_hex',entry.supplier_public_hex)+'}').join(',')+']':'')+'}';
      const fleet=allowedNodes(fs.readFileSync(path.join(__dirname,'..','..','gateway','gateway.toml'),'utf8'));
      const macs=[1,2,3,4].map(n=>({displayName:'qwen-mac-'+n,deviceId:fleet[n],nodePubkey:fleet[n],pinId,status:'active',servesModels:true,offersExit:false,wgPubkey:random()}));
      members.push(...macs);
      const named=mac=>({name:mac.displayName,deviceId:mac.deviceId});
      const listed=chosen=>chosen.map(mac=>({supplier_id:mac.deviceId,supplier_public_hex:mac.wgPubkey}));
      function configure(entries) {
        config.qwenSuppliers=entries;
        fs.writeFileSync(configFile,JSON.stringify(config));
      }
      fs.writeFileSync(log,'');
      configure([macs[0],macs[1]].map(named));
      refused('roster',...suppliersForm('stage'));

      // Manifest shapes, each refused before anything opens or is written.
      const shape=newBox('Shape-Box');
      const good={label:shape.label,fingerprint:shape.fingerprint,request:shape.request};
      const link=path.join(folder,'link.json');
      fs.symlinkSync(manifest([shape]),link);
      for (const [where,file] of [
        ['manifest',manifest(null,'{}')],['manifest',manifest(null,'[]')],['manifest',manifest(null,JSON.stringify(Array(33).fill(good)))],
        ['manifest: entry 1',manifest(null,JSON.stringify([{label:good.label,fingerprint:good.fingerprint}]))],
        ['manifest: entry 2',manifest(null,JSON.stringify([good,{...good,extra:true}]))],
        ['manifest: entry 1',manifest(null,JSON.stringify([{...good,request:shape.file}]))],
        ['manifest: entry 1',manifest(null,JSON.stringify([{...good,request:''}]))],
        ['manifest: entry 1',manifest(null,JSON.stringify([{...good,request:'x'.repeat(201)}]))],
        ['manifest',link],['manifest',manifest(null,JSON.stringify([good]).padEnd(16385))]
      ]) refused(where,...batch('stage',file));
      refused('roster: entry 1',...batch('stage',manifest(null,JSON.stringify([{...good,fingerprint:'0'.repeat(32)}]).padEnd(16384))));
      console.log('Batch manifest shapes refused, nothing written.');

      // The pilot verifier file is read after the manifest: a fault in it stops
      // a batch where it stops one box, not at the last manifest entry.
      const pilotFile=path.join(temp,config.pilotVerifierFile), pilotBytes=fs.readFileSync(pilotFile);
      const shapes=manifest([shape,shape]);
      for (const fault of [()=>fs.rmSync(pilotFile),()=>fs.chmodSync(pilotFile,0o644),()=>fs.writeFileSync(pilotFile,'not-a-key\n')]) {
        fault();
        for (const args of [single('stage',shape),batch('stage',shapes)]) refused('operator state lock',...args);
        fs.rmSync(pilotFile,{force:true});
        packets.save(pilotFile,pilotBytes);
      }
      console.log('A missing, world-readable or malformed pilot verifier file stops a batch where it stops one box.');

      // Three boxes through one manifest: one import, one deploy, one new release.
      const first=['Batch-A','Batch-B','Batch-C'].map(label=>newBox(label));
      const firstFile=manifest(first);
      const start=live();
      fs.writeFileSync(log,'');
      assert.equal(ok(...batch('stage',firstFile)),'PIN configuration staged only. Retained 0 existing requesters. Added 3.');
      let rows=first.map(box=>box.row);
      assert.equal(pin().value,valueText(rows));
      assert.match(ok(...batch('activate',firstFile)),new RegExp('deployed on healthy release '+(start+1)));
      assert.equal(live(),start+1);
      assert.equal(writes(),2);
      assert.equal(flyState().livePin,valueText(rows));
      const [labels,hash]=ok('show',receiptOf()).split('\n');
      assert.equal(labels,'Batch-A Batch-B Batch-C');
      assert.equal(hash,'SHA-256 '+packets.digest(Buffer.from(flyState().livePin)));
      console.log('Batch of three: one release, manifest order, show gives the live hash.');

      // All or nothing: entry 2 fails, nothing is staged.
      const fourth=newBox('Batch-D'), fifth=newBox('Batch-E');
      const notActive=newBox('Batch-P',{status:'pending'});
      const stale=newBox('Batch-S',{created:Date.now()-25*3600*1000});
      refused('roster: entry 2',...batch('stage',manifest([fourth,{...fifth,fingerprint:fourth.fingerprint},fifth])));
      refused('verify every active device: Batch-P',...batch('stage',manifest([fourth,notActive,fifth])));
      refused('roster: entry 2',...batch('stage',manifest([fourth,stale,fifth])));
      refused('roster: entry 2',...batch('stage',manifest([fourth,fourth])));
      refused('roster: entry 1',...batch('stage',manifest([first[0]])));
      console.log('Batch all or nothing: a failing entry stages nothing.');

      // activate takes the form its stage had, the same entries in the same order.
      const second=manifest([fourth,fifth]);
      assert.equal(ok(...batch('stage',second)),'PIN configuration staged only. Retained 3 existing requesters. Added 2.');
      const sixth=newBox('Batch-F');
      const stagedAt=live();
      for (const args of [batch('activate',manifest([fifth,fourth])),batch('activate',manifest([fourth])),
        batch('activate',manifest([fourth,fifth,sixth])),single('activate',fifth),suppliersForm('activate')]) {
        refused('roster',...args);
        assert.equal(live(),stagedAt);
        assert.equal(pin().status,'Staged');
      }
      assert.match(ok(...batch('activate',second)),/deployed on healthy release/);
      rows=[...rows,fourth.row,fifth.row];
      assert.equal(flyState().livePin,valueText(rows));
      assert.equal(ok(...single('stage',sixth)),'PIN configuration staged only. Retained 5 existing requesters.');
      assert.equal(pin().value,valueText([...rows,sixth.row]));
      refused('roster',...batch('activate',manifest([sixth])));
      refused('roster',...suppliersForm('activate'));
      assert.match(ok(...single('activate',sixth)),/deployed on healthy release/);
      rows=[...rows,sixth.row];
      const withoutList=receiptOf(), rowsWithoutList=rows;
      console.log('Activate forms match their stage; five-argument values keep today\'s shape.');

      // stage --suppliers: the resolved list, byte for byte, rows untouched.
      const supplierMember=members.find(row=>row.displayName===config.supplier.name);
      const two=[macs[0],macs[1]];
      assert.equal(ok(...suppliersForm('stage')),'PIN configuration staged only. Retained 6 existing requesters. Qwen suppliers: 2.');
      const withTwo=valueText(rows,listed(two));
      assert.equal(pin().value,withTwo);
      assert.equal(ok('show',receiptOf(),'--show-value').split('\n')[1],withTwo);
      assert.equal(ok('show',receiptOf()).split('\n')[1],'SHA-256 '+packets.digest(Buffer.from(withTwo)));
      assert.match(ok(...suppliersForm('activate')),/deployed on healthy release/);
      assert.equal(flyState().livePin,withTwo);
      refused('qwen suppliers',...suppliersForm('stage'));
      // Each entry must resolve to one active, serving, exit-free fleet member with its own key.
      configure([macs[0],macs[1],macs[2]].map(named));
      const third=macs[2];
      for (const change of [{displayName:'qwen-mac-renamed'},{deviceId:fleet[6]},{nodePubkey:fleet[6]},{status:'pending'},
        {servesModels:false},{offersExit:true},{wgPubkey:'not-a-key'},{wgPubkey:random().toUpperCase()},
        {wgPubkey:supplierMember.wgPubkey},{wgPubkey:macs[0].wgPubkey}]) {
        const saved={...third};
        Object.assign(third,change);
        refused('qwen suppliers',...suppliersForm('stage'));
        Object.assign(third,saved);
      }
      members.push({...third,deviceId:fleet[7],nodePubkey:fleet[7],wgPubkey:random()});
      refused('qwen suppliers',...suppliersForm('stage'));
      members.pop();
      const outsider=random();
      members.push({...third,displayName:'qwen-outsider',deviceId:outsider,nodePubkey:outsider,wgPubkey:random()});
      configure([named(macs[0]),named(macs[1]),{name:'qwen-outsider',deviceId:outsider}]);
      refused('qwen suppliers',...suppliersForm('stage'));
      members.pop();
      configure(macs.map(named));
      refused('qwen suppliers',...suppliersForm('stage'));
      // Four Macs counting the primary, which may stand in the list itself.
      const four=[supplierMember,macs[0],macs[1],macs[2]];
      configure(four.map(named));
      assert.equal(ok(...suppliersForm('stage')),'PIN configuration staged only. Retained 6 existing requesters. Qwen suppliers: 4.');
      configure(four.slice(0,3).map(named));
      refused('qwen suppliers',...suppliersForm('activate'));
      configure(four.map(named));
      const key=third.wgPubkey;
      third.wgPubkey=random();
      refused('qwen suppliers',...suppliersForm('activate'));
      third.wgPubkey=key;
      assert.match(ok(...suppliersForm('activate')),/deployed on healthy release/);
      const list=listed(four);
      assert.equal(flyState().livePin,valueText(rows,list));
      const withList=receiptOf(), rowsWithList=rows;
      console.log('stage and activate --suppliers: resolved list deployed, every resolution failure refused.');

      // Box stages, a batch and rehearse carry the live list unchanged.
      const seventh=newBox('Batch-G');
      assert.equal(ok(...single('stage',seventh)),'PIN configuration staged only. Retained 6 existing requesters.');
      rows=[...rows,seventh.row];
      assert.equal(pin().value,valueText(rows,list));
      assert.match(ok(...single('activate',seventh)),/deployed on healthy release/);
      const pair=[newBox('Batch-H'),newBox('Batch-I')];
      const pairFile=manifest(pair);
      assert.match(ok(...batch('stage',pairFile)),/Retained 7 existing requesters\. Added 2\.$/);
      assert.match(ok(...batch('activate',pairFile)),/deployed on healthy release/);
      rows=[...rows,...pair.map(box=>box.row)];
      assert.equal(flyState().livePin,valueText(rows,list));
      assert.match(ok('rehearse'),/No changes/);
      const carried=receiptOf();
      console.log('The live Qwen list is carried by box and batch stages.');

      // The gateway's audio field in /health after a deploy.
      const eighth=newBox('Batch-J');
      ok(...single('stage',eighth));
      setFly({healthAudio:'off'});
      const deployedAt=live();
      const off=roster(...single('activate',eighth));
      assert.equal(off.status,1);
      assert.match(off.stderr,/^Stopped at voice notes off\nRemote: Newer release \d+ is live\. The roster was deployed\. Voice notes are off for every box/);
      assert(off.stderr.endsWith('Next: node roster.cjs rollback '+carried+'\n'),off.stderr);
      assert.equal(live(),deployedAt+1);
      const stillOff=roster('recover');
      assert.match(stillOff.stderr,/^Stopped at voice notes off\n.*Voice notes are off/);
      assert(stillOff.stderr.endsWith('Next: node roster.cjs rollback '+carried+'\n'),stillOff.stderr);
      setFly({healthAudio:'on'});
      assert.equal(ok('rollback',carried),'Rollback checked on release '+(deployedAt+2)+'. Pending record retained.\nNext: node roster.cjs recover');
      assert.match(ok('recover'),new RegExp('^Pending record cleared. Observed roster: Deployed on release '+(deployedAt+2)+'\n'));
      assert.equal(flyState().livePin,valueText(rows,list));
      ok(...single('stage',eighth));
      const onAt=live();
      assert.equal(ok(...single('activate',eighth)),'Private roster deployed on healthy release '+(onAt+1)+' with pilot intact. Synthetic check still required.');
      rows=[...rows,eighth.row];
      setFly({healthAudio:'unknown'});
      const ninth=newBox('Batch-K');
      ok(...single('stage',ninth));
      stops('deployment and health',...single('activate',ninth));
      stops('recovery health','recover');
      setFly({healthAudio:undefined});
      assert.match(ok('recover'),/Pending record cleared. Observed roster: Deployed on release \d+\. Voice notes not checked\.\n/);
      rows=[...rows,ninth.row];
      const tenth=newBox('Batch-L');
      ok(...single('stage',tenth));
      const olderAt=live();
      assert.equal(ok(...single('activate',tenth)),'Private roster deployed on healthy release '+(olderAt+1)+' with pilot intact. Synthetic check still required. Voice notes not checked.');
      rows=[...rows,tenth.row];
      assert.equal(flyState().livePin,valueText(rows,list));
      console.log('Health audio field: off stops with the way back, on as today, absent not checked, other refused.');

      // Rollback restores the exact value of the receipt named, list included or not.
      setFly({healthAudio:'on'});
      assert.match(ok('rollback',withList),/^Rollback checked on release \d+\. Pending record retained\./);
      assert.equal(flyState().livePin,valueText(rowsWithList,list));
      assert.match(ok('recover'),/Pending record cleared/);
      assert.match(ok('rollback',withoutList),/^Rollback checked on release \d+\. Pending record retained\./);
      assert.equal(flyState().livePin,valueText(rowsWithoutList));
      assert(!flyState().livePin.includes('qwen_suppliers'));
      assert.match(ok('recover'),/Pending record cleared/);
      assert.match(ok('rehearse'),/No changes/);
      setFly({healthAudio:'off'});
      const offRollback=roster('rollback',withList);
      assert.match(offRollback.stderr,/^Stopped at voice notes off\nRemote: The rollback was deployed on release \d+\. Voice notes are off/);
      assert(offRollback.stderr.endsWith('Next: node roster.cjs pending\n'),offRollback.stderr);
      setFly({healthAudio:'on'});
      assert.match(ok('recover'),/Pending record cleared/);
      assert.equal(flyState().livePin,valueText(rowsWithList,list));
      console.log('Rollback to receipts with and without the list restores their bytes.');

      // A changed Fly digest on re-import: the live value check covers the list.
      setFly({importDigest:'changed-with-list'});
      stops('rollback and health','rollback',withList);
      const reimported=ok('rollback',withList,'--reimport');
      assert.match(reimported,/live value needs verification/);
      assert.equal(flyState().livePin,valueText(rowsWithList,list));
      const observed=receiptOf();
      assert.notEqual(observed,withList);
      assert.match(ok('recover','--verified-live',withList,observed,String(live())),/Pending record cleared/);
      assert.equal(ok('show',observed,'--show-value'),ok('show',withList,'--show-value'));
      setFly({importDigest:null,healthAudio:undefined});
      console.log('Verified live value with the list bound to the changed digest.');

      // An empty configured list removes the live one.
      configure([]);
      assert.equal(ok(...suppliersForm('stage')),'PIN configuration staged only. Retained 6 existing requesters. Qwen suppliers: 0.');
      assert.equal(pin().value,valueText(rowsWithList));
      assert.match(ok(...suppliersForm('activate')),/deployed on healthy release/);
      assert.equal(flyState().livePin,valueText(rowsWithList));
      refused('qwen suppliers',...suppliersForm('stage'));

      // The release host's shape rules for the list, called directly.
      const {command:hostPrefix,...hostSettings}=config.release;
      const host=input=>{
        const result=spawnSync('/usr/bin/python3',['-I',path.join(__dirname,'roster-release.py')],{
          input:JSON.stringify({settings:hostSettings,...input}),encoding:'utf8',env:{HOME:temp,PATH:'/usr/bin:/bin'}});
        return {exit:result.status,...JSON.parse(result.stdout)};
      };
      assert.equal(hostPrefix.length,0);
      const {exit,...snapshot}=host({mode:'inspect'});
      assert.equal(exit,0);
      const requester={device_id:random(),grant_sha256:random()};
      const entries=n=>Array.from({length:n},()=>({supplier_id:random(),supplier_public_hex:random()}));
      const rehearse=extra=>host({mode:'rehearse',...snapshot,config:{pin_id:pinId,requesters:[requester],...extra}});
      for (const extra of [{},{qwen_suppliers:entries(1)},{qwen_suppliers:entries(4)}])
        assert.deepEqual(rehearse(extra),{exit:0,rehearsed:true,version:snapshot.version});
      const [one]=entries(1);
      for (const bad of [[],entries(5),null,'x',{},[null],[[one.supplier_id,one.supplier_public_hex]],[{supplier_id:one.supplier_id}],
        [{...one,extra:'x'}],[{...one,supplier_id:one.supplier_id.toUpperCase()}],[{...one,supplier_public_hex:one.supplier_public_hex.slice(1)}],
        [{...one,supplier_id:'0'.repeat(64)}],[{...one,supplier_public_hex:1}],[{...one,supplier_id:one.supplier_id+'\n'}],
        [one,{...entries(1)[0],supplier_id:one.supplier_id}],[one,{...entries(1)[0],supplier_public_hex:one.supplier_public_hex}],
        [{...one,supplier_id:requester.device_id}]]) {
        const reply=rehearse({qwen_suppliers:bad});
        assert.equal(reply.exit,1,JSON.stringify(bad));
        assert.equal(reply.error,'configuration');
        assert.equal(reply.effect,'unchanged');
      }
      assert.equal(rehearse({fallback_suppliers:entries(1)}).error,'configuration');
      console.log('Release host refuses every malformed Qwen list before any write.');

      // The configuration field, loaded directly.
      const example=JSON.parse(fs.readFileSync(path.join(__dirname,'operator.example.json'),'utf8'));
      assert.equal(example.qwenSuppliers.length,1);
      delete example.qwenSuppliers;
      const loadFile=path.join(temp,'qwen-config.json');
      const load=value=>{
        fs.rmSync(loadFile,{force:true});
        packets.save(loadFile,JSON.stringify(value===undefined?example:{...example,qwenSuppliers:value}));
        return require('./config.cjs').load(loadFile).qwenSuppliers;
      };
      const mac=n=>({name:'qwen-mac-'+n,deviceId:fleet[n]});
      assert.deepEqual(load(undefined),[]);
      assert.deepEqual(load([]),[]);
      assert.deepEqual(load([mac(1)]),[mac(1)]);
      assert.deepEqual(load([1,2,3,4].map(mac)),[1,2,3,4].map(mac));
      for (const bad of [[1,2,3,4,5].map(mac),[{...mac(1),extra:true}],[{name:mac(1).name}],[{...mac(1),deviceId:'0'.repeat(64)}],
        [{...mac(1),deviceId:fleet[1].toUpperCase()}],[{...mac(1),name:''}],[mac(1),{...mac(2),name:mac(1).name}],
        [mac(1),{...mac(2),deviceId:fleet[1]}],{},null,mac(1).name]) assert.throws(()=>load(bad),JSON.stringify(bad));
      console.log('qwenSuppliers configuration: 0 to 4 distinct entries load, others refused.');
    }
    const example=path.join(temp,'operator.example.json');
    fs.copyFileSync(path.join(__dirname,'operator.example.json'),example);
    fs.chmodSync(example,0o600);
    require('./config.cjs').load(example);
    console.log('operator.example.json is a valid configuration.');
    const badConfig=JSON.parse(fs.readFileSync(example));
    badConfig.release.requiredPulls=[];
    fs.writeFileSync(example,JSON.stringify(badConfig));
    assert.throws(()=>require('./config.cjs').load(example));
    const {command,...settings}=config.release;
    const invalid=spawnSync('/usr/bin/python3',['-I',path.join(__dirname,'roster-release.py')],{
      input:JSON.stringify({mode:'inspect',settings:{...settings,requiredPulls:[]}}),encoding:'utf8'});
    assert.equal(invalid.status,1);
    assert.equal(JSON.parse(invalid.stdout).error,'input');
  } finally { fs.rmSync(temp,{recursive:true,force:true}); }
}

if (require.main===module) {
  test().catch(error=>{console.error('Roster test failed:',error.message); process.exitCode=1;});
} else mock();
