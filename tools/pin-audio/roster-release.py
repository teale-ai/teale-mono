"""Runs on the release host, fed one JSON request on stdin by roster.cjs.

Inspects, rehearses, stages or activates the gateway's private audio roster
(the TEALE_AUDIO_PIN Fly secret). Prints a JSON result or an error record
with the last observed remote state. Settings arrive with the request.
"""
import fcntl
import hashlib
import json
import os
import re
import stat
import subprocess
import sys
import uuid

name = 'TEALE_AUDIO_PIN'
pilot = 'TEALE_AUDIO_PILOT'
# The gateway accepts 1 to 64 requesters (gateway/src/handlers/audio_relay.rs).
most = 64
# The repo's CI: `rust` on the push to main, then `gateway-deploy` deploys that commit.
workflows = [('rust', 'push'), ('gateway-deploy', 'workflow_run')]
settings = {}
stage = 'input'
effect = 'unchanged'
observed = {}
lock_fd = None


def check(value):
    if not value:
        raise ValueError()


def text(value):
    return isinstance(value, str) and re.fullmatch(r'[^\x00-\x1f\x7f]{1,200}', value)


def configure(value):
    check(isinstance(value, dict) and set(value) == {
        'path', 'flyApp', 'githubRepo', 'requiredCommit', 'requiredPulls', 'minRelease',
        'supplierCli', 'supplierAppVersion', 'healthUrl'})
    check(isinstance(value['path'], list) and 1 <= len(value['path']) <= 32)
    check(all(text(entry) and ':' not in entry for entry in value['path']))
    check(isinstance(value['flyApp'], str) and re.fullmatch('[a-z0-9][a-z0-9-]{0,62}', value['flyApp']))
    check(isinstance(value['githubRepo'], str) and re.fullmatch('[A-Za-z0-9_.-]{1,100}/[A-Za-z0-9_.-]{1,100}', value['githubRepo']))
    check(isinstance(value['requiredCommit'], str) and re.fullmatch('[0-9a-f]{40}', value['requiredCommit']))
    check(isinstance(value['requiredPulls'], list) and 1 <= len(value['requiredPulls']) <= 32)
    check(all(type(pull) is int and pull > 0 for pull in value['requiredPulls']))
    check(type(value['minRelease']) is int and value['minRelease'] > 0)
    check(isinstance(value['supplierCli'], list) and 1 <= len(value['supplierCli']) <= 32)
    check(all(text(entry) for entry in value['supplierCli']))
    check(isinstance(value['supplierAppVersion'], str) and re.fullmatch('[A-Za-z0-9._+-]{1,64}', value['supplierAppVersion']))
    check(isinstance(value['healthUrl'], str) and re.fullmatch(r'https://[^\s/]+/\S*', value['healthUrl']))
    os.environ.update(PATH=':'.join(os.path.expanduser(entry) for entry in value['path']),
                      NO_COLOR='1', FLY_NO_UPDATE_CHECK='1', GH_PROMPT_DISABLED='1')
    return value


def lock_release(app):
    global lock_fd, stage
    stage = 'release host lock'
    path = os.path.expanduser('~/.teale-roster-' + app + '.lock')
    lock_fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    info = os.fstat(lock_fd)
    check(stat.S_ISREG(info.st_mode) and stat.S_IMODE(info.st_mode) == 0o600)
    check(info.st_uid == os.geteuid() and info.st_nlink == 1)
    try:
        fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        stage = 'release host busy'
        raise

    # Keep the identity at a fixed offset. Replacing the file or changing
    # release accounts must not let recovery reconcile under a different lock.
    header = os.read(lock_fd, 37)
    if not header:
        header = (str(uuid.uuid4()) + '\n').encode()
        check(os.write(lock_fd, header) == len(header))
        os.fsync(lock_fd)
        parent = os.open(os.path.dirname(path), os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(parent)
        finally:
            os.close(parent)
    identity = header[:36].decode()
    check(header == (str(uuid.UUID(identity)) + '\n').encode())
    return identity


def set_reservation(attempt):
    os.lseek(lock_fd, 37, os.SEEK_SET)
    os.ftruncate(lock_fd, 37)
    if attempt:
        check(os.write(lock_fd, attempt.encode()) == len(attempt))
    os.fsync(lock_fd)


def command(*args, data=b'', timeout=40, mutation=False):
    # A killed helper may leave flyctl alive. Its inherited open file
    # description holds the same flock until the last writer exits.
    result = subprocess.run(args, capture_output=True, input=data,
                            timeout=None if mutation else timeout,
                            pass_fds=(lock_fd,) if mutation else (),
                            start_new_session=mutation)
    check(result.returncode == 0)
    return result.stdout


def github(route, projection=None):
    args = ['gh', 'api', 'repos/' + settings['githubRepo'] + '/' + route]
    if projection:
        args.extend(['--jq', projection])
    return json.loads(command(*args))


def inventory():
    rows = json.loads(command('flyctl', 'secrets', 'list', '-a', settings['flyApp'], '--json'))
    check(isinstance(rows, list) and len({row['name'] for row in rows}) == len(rows))
    result = {}
    for row in rows:
        status = row['status']
        if row['name'] == name:
            observed['status'] = status if status in ('Staged', 'Deployed', 'Partial', 'Unknown') else 'unrecognized'
        check(status in (('Staged', 'Deployed') if row['name'] == name else ('Deployed',)))
        check(isinstance(row['digest'], str) and row['digest'])
        result[row['name']] = (status, hashlib.sha256(row['digest'].encode()).hexdigest())
    check(pilot in result)
    if name not in result:
        observed['status'] = 'absent'
    return result


def live_machine():
    app = settings['flyApp']
    status = json.loads(command('flyctl', 'status', '-a', app, '--json'))
    check(status['Name'] == app and status['Status'] == 'deployed')
    machine, = status['Machines']
    check(machine['state'] == 'started')
    release = json.loads(command('flyctl', 'releases', '-a', app, '--json'))[0]
    version = str(release['Version'])
    check(release['Status'] == 'complete' and re.fullmatch('[1-9][0-9]*', version))
    check(version == str(machine['config']['metadata']['fly_release_version']))
    observed['version'] = int(version)
    check(isinstance(machine['checks'], list) and machine['checks'])
    check(all(row['status'] == 'passing' for row in machine['checks']))
    return int(version), machine.get('id')


def live():
    return live_machine()[0]


def snapshot(release, entries):
    status, receipt = entries.get(name, ('absent', None))
    others = {key: row for key, row in entries.items() if key != name}
    guard = hashlib.sha256(json.dumps(others, sort_keys=True).encode()).hexdigest()
    return {'version': release, 'receipt': receipt, 'status': status, 'otherSecrets': guard}


def healthy():
    global stage
    reply = command('curl', '-q', '--max-time', '12', '--fail', '--silent', '--proto', '=https',
                    '--write-out', r'\n%{http_code}', settings['healthUrl'])
    body, code = reply.rsplit(b'\n', 1)
    check(code == b'200')
    health = json.loads(body)
    # A gateway that refused its audio settings at start still answers ok.
    if health.get('audio') == 'off':
        stage = 'voice notes off'
        check(False)
    check(health['status'] == 'ok')
    # A gateway older than the audio field leaves voice notes unchecked.
    if 'audio' not in health:
        return 'unchecked'
    check(health['audio'] == 'on')
    return 'on'


def rollback(release, previous, target, data, reimport=False):
    global stage, effect
    stage = 'rollback and health'
    app = settings['flyApp']
    others = {key: row for key, row in previous.items() if key != name}
    if target is None and name not in previous:
        return {'receipt': None, 'version': release, 'audio': healthy()}
    effect = 'rollback requested'
    if target is None:
        command('flyctl', 'secrets', 'unset', '--stage', name, '-a', app, mutation=True)
    else:
        command('flyctl', 'secrets', 'import', '--stage', '-a', app, data=data, mutation=True)
    staged = inventory()
    status, digest = staged.pop(name)
    check(status == 'Staged' and staged == others and live() == release)
    # Import used the exact bytes of the selected sealed receipt. A changed
    # digest needs independent value verification before a receipt can be bound.
    if target is not None:
        check(digest == target or reimport is True)
    command('flyctl', 'secrets', 'deploy', '-a', app, mutation=True)
    updated = live()
    check(updated > release)
    expected = others if target is None else {**others, name: ('Deployed', digest)}
    check(inventory() == expected)
    return {'receipt': digest if target is not None else None, 'version': updated, 'audio': healthy()}


def run():
    global settings, stage, effect
    payload = json.load(sys.stdin)
    check(isinstance(payload, dict))
    mode = payload['mode']
    check(mode in ('inspect', 'rehearse', 'stage', 'staged', 'activate', 'recover', 'verify-live', 'observe', 'prepare-rollback', 'rollback'))
    settings = configure(payload['settings'])
    identity = lock_release(settings['flyApp'])
    stage = 'release host identity'
    if mode in ('stage', 'activate', 'rollback', 'recover', 'verify-live') or 'lockId' in payload:
        check(payload.get('lockId') == identity)
    stage = 'release reservation'
    attempt = payload.get('attempt')
    if attempt is not None:
        check(isinstance(attempt, str) and str(uuid.UUID(attempt)) == attempt)
    if mode in ('stage', 'activate', 'rollback'):
        check(attempt and os.read(lock_fd, 37) == attempt.encode())
        set_reservation(None)
    elif mode in ('recover', 'verify-live'):
        # Fence a request still buffered by a local transport or an ssh server.
        set_reservation(None)
    stage = 'live rollout'
    release, machine_id = live_machine()
    previous = inventory()
    check(release >= settings['minRelease'])
    before = snapshot(release, previous)
    pin = before['receipt']
    if mode == 'verify-live':
        stage = 'verify live roster value'
        check(before['status'] == 'Deployed' and before['version'] == payload['version'])
        check(before['receipt'] == payload['receipt'] and before['otherSecrets'] == payload['otherSecrets'])
        expected = payload['valueHash']
        check(re.fullmatch('[0-9a-f]{64}', expected))
        # The shell builtin handles the value inside the gateway. Only the
        # digest crosses stdout. Never put the value in a process argument.
        check(isinstance(machine_id, str) and re.fullmatch('[0-9a-f]{1,32}', machine_id))
        probe = (f"""sh -c 'test "$FLY_MACHINE_ID" = "{machine_id}" && """
                 """test -n "$TEALE_AUDIO_PIN" && printf %s "$TEALE_AUDIO_PIN" | sha256sum'""")
        output = command('flyctl', 'ssh', 'console', '-a', settings['flyApp'], '-C', probe)
        check(output == (expected + '  -\n').encode())
        check(live_machine() == (release, machine_id) and inventory() == previous)
    if mode in ('recover', 'verify-live', 'observe'):
        audio = None
        if before['status'] != 'Staged':
            stage = 'recovery health'
            audio = healthy()
        return {**before, 'audio': audio}
    if mode in ('staged', 'activate'):
        check(before['status'] == 'Staged')
    elif mode not in ('prepare-rollback', 'rollback'):
        check(before['status'] in ('absent', 'Deployed'))
    if mode in ('inspect', 'staged', 'prepare-rollback'):
        if attempt:
            set_reservation(attempt)
            return {**before, 'lockId': identity}
        return before
    check(type(payload['version']) is int and all(payload[key] == value for key, value in before.items()))
    if mode == 'rollback' and payload['target'] is None:
        return rollback(release, previous, None, None)
    stage = 'configuration'
    config = payload['config']
    check(isinstance(config, dict) and set(config) in ({'pin_id', 'requesters'}, {'pin_id', 'requesters', 'qwen_suppliers'}))
    check(isinstance(config['pin_id'], str) and str(uuid.UUID(config['pin_id'])) == config['pin_id'])
    check(isinstance(config['requesters'], list) and 1 <= len(config['requesters']) <= most)
    values = set()
    for row in config['requesters']:
        check(isinstance(row, dict) and set(row) == {'device_id', 'grant_sha256'})
        for field in row.values():
            check(isinstance(field, str) and re.fullmatch('[0-9a-f]{64}', field) and field != '0' * 64 and field not in values)
            values.add(field)
    # The shared Qwen Macs, as the gateway parses them. It also counts its
    # primary from TEALE_AUDIO_PILOT, which only the gateway can read.
    if 'qwen_suppliers' in config:
        suppliers = config['qwen_suppliers']
        check(isinstance(suppliers, list) and 1 <= len(suppliers) <= 4)
        devices = {row['device_id'] for row in config['requesters']}
        ids, keys = set(), set()
        for row in suppliers:
            check(isinstance(row, dict) and set(row) == {'supplier_id', 'supplier_public_hex'})
            for field in row.values():
                check(isinstance(field, str) and re.fullmatch('[0-9a-f]{64}', field) and field != '0' * 64)
            check(row['supplier_id'] not in ids | devices and row['supplier_public_hex'] not in keys)
            ids.add(row['supplier_id'])
            keys.add(row['supplier_public_hex'])
    data = (name + "='" + json.dumps(config, separators=(',', ':')) + "'\n").encode()
    if mode == 'rollback':
        target = payload['target']
        check(isinstance(target, str) and re.fullmatch('[0-9a-f]{64}', target))
        reimport = payload.get('reimport', False)
        check(type(reimport) is bool)
        if reimport:
            check(before['status'] == 'Staged' and before['receipt'] != target)
        return rollback(release, previous, target, data, reimport)
    if mode == 'rehearse':
        return {'rehearsed': True, 'version': release}
    stage = 'main and deployment'
    main = github('commits/main')
    check(re.fullmatch('[0-9a-f]{40}', main['sha']) and main['sha'] == payload['merge'])
    for pull in settings['requiredPulls']:
        info = github('pulls/' + str(pull), 'select(.state == "closed") | {merged}')
        check(info['merged'] is True)
    check(github('compare/' + settings['requiredCommit'] + '...' + main['sha'])['status'] in ('identical', 'ahead'))
    for workflow, event in workflows:
        route = f"actions/workflows/{workflow}.yml/runs?event={event}&head_sha={main['sha']}"
        select = f'select(.status == "completed" and .event == "{event}")'
        projection = '{workflow_runs: [.workflow_runs[0] | ' + select + ' | {id, head_sha, head_branch, conclusion}]}'
        latest = github(route, projection)['workflow_runs'][0]
        check(latest['head_sha'] == main['sha'] and latest['head_branch'] == 'main' and latest['conclusion'] == 'success')
        check(type(latest['id']) is int and latest['id'] > 0)
    # Preserve every matching job, including unfinished duplicates. Missing or
    # nonterminal status yields a null conclusion and cannot authorize release.
    projection = '{jobs: [.jobs[] | select(.name == "fly-deploy") | {name, conclusion: (if .status == "completed" then .conclusion else null end)}]}'
    jobs = github(f"actions/runs/{latest['id']}/jobs", projection)['jobs']
    deploy_job, = [job for job in jobs if job['name'] == 'fly-deploy']
    check(deploy_job['conclusion'] == 'success')
    stage = 'preflight'
    if mode == 'activate':
        check(live() == release and inventory() == previous)
        stage = 'supplier readiness'
        status = json.loads(command(*settings['supplierCli'], '--json', 'status'))
        check(isinstance(status['appVersion'], str) and settings['supplierAppVersion'] in status['appVersion'] and status['settings']['wanRelayStatus'] == 'connected')
        check(status['isServerRunning'] is True and status['settings']['wanBusy'] is False)
        check(github('commits/main')['sha'] == main['sha'] and live() == release and inventory() == previous)
        stage = 'deployment and health'
        effect = 'deploy requested'
        observed.clear()
        try:
            command('flyctl', 'secrets', 'deploy', '-a', settings['flyApp'], mutation=True)
        except Exception:
            # A timeout or nonzero exit does not establish whether Fly applied it.
            if live() > release and inventory() == {**previous, name: ('Deployed', pin)}:
                effect = 'roster deployed'
            raise
        effect = 'deploy returned'
        updated = live()
        check(updated > release)
        check(inventory() == {**previous, name: ('Deployed', pin)})
        effect = 'roster deployed'
        return {'deployed': True, 'version': updated, 'audio': healthy()}
    check(github('commits/main')['sha'] == main['sha'] and live() == release and inventory() == previous)
    stage = 'stage and verify only'
    effect = 'import requested'
    observed.clear()
    try:
        command('flyctl', 'secrets', 'import', '--stage', '-a', settings['flyApp'], data=data, mutation=True)
    except Exception:
        live()
        inventory()
        raise
    effect = 'import returned'
    current = inventory()
    status, receipt = current.pop(name)
    previous.pop(name, None)
    check(status == 'Staged' and previous == current and receipt != pin and live() == release)
    return {'receipt': receipt, 'version': release, 'staged': True}


try:
    print(json.dumps(run()))
except Exception:
    print(json.dumps({'error': stage, 'effect': effect, **observed}))
    sys.exit(1)
