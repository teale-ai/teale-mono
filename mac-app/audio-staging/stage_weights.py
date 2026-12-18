import hashlib
import json
import os
import pathlib
import shutil
import subprocess
import tempfile
import urllib.parse

os.umask(0o077)
revision = '0f63a7800b00dd0226abd051b906c246e1907482'
repository = 'argmaxinc/whisperkit-coreml'
model = 'openai_whisper-large-v3-v20240930_turbo'
base = pathlib.Path.home() / 'Library/Application Support/Teale/whisperkit/models' / repository
target = base / model
for directory in [*reversed(base.parents), base, target]:
    if directory.is_symlink():
        raise SystemExit('Unexpected symlink in model path')
base.mkdir(mode=0o700, parents=True, exist_ok=True)
curl = ['/usr/bin/curl', '-q', '--proto', '=https', '--proto-redir', '=https', '-fsSL', '--connect-timeout', '15', '--max-time', '360', '--retry', '2']
manifest = json.loads(subprocess.check_output(curl + [f'https://huggingface.co/api/models/{repository}/revision/{revision}?blobs=true']))
files = [item for item in manifest['siblings'] if item['rfilename'].startswith(model + '/')]
if manifest['sha'] != revision or len(files) != 24 or sum(item['size'] for item in files) != 1638464446:
    raise SystemExit('Unexpected model manifest')


def verify(path, item):
    if not path.is_file() or path.is_symlink() or path.stat().st_size != item['size']:
        raise SystemExit('Invalid model file')
    if 'lfs' in item:
        digest = hashlib.sha256()
        expected = item['lfs']['sha256']
    else:
        digest = hashlib.sha1(('blob %d\0' % item['size']).encode())
        expected = item['blobId']
    with path.open('rb') as source:
        for block in iter(lambda: source.read(1024 * 1024), b''):
            digest.update(block)
    if digest.hexdigest() != expected:
        raise SystemExit('Model digest mismatch')


present = target.exists()
if not present and shutil.disk_usage(base).free < 4 * 1024**3:
    raise SystemExit('Not enough free disk space')
with tempfile.TemporaryDirectory(prefix='.staging-', dir=base) as temporary:
    root = base if present else pathlib.Path(temporary)
    for index, item in enumerate(files, 1):
        name = item['rfilename']
        path = root / name
        if '..' in path.parts or root.resolve() not in path.resolve().parents:
            raise SystemExit('Invalid model path')
        if not present:
            path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
            url = f'https://huggingface.co/{repository}/resolve/{revision}/{urllib.parse.quote(name)}'
            subprocess.run(curl + ['--max-filesize', str(max(32768, item['size'])), '-o', str(path), url], check=True)
        verify(path, item)
        if index % 6 == 0:
            print('Verified', index, 'of', len(files), flush=True)
    if not present:
        if target.exists() or target.is_symlink():
            raise SystemExit('Existing model left intact')
        (root / model).rename(target)
print('Verified existing cache' if present else 'Model staged atomically', '1638464446 bytes')
