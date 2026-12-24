import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile

os.umask(0o077)
revision = '06f233fe06e710322aca913c1bc4249a0d71fce1'
manifest = {
    'config.json': (1272, '14c6c8cf48b64ebb1cb8b637e2b0fab3a9774972'),
    'tokenizer.json': (2480617, '3a5e2ba63acdcac9a19ba56cf9bd27f185bfff61'),
    'tokenizer_config.json': (282843, '06ffdc8308eae6bb7bd1fdd81e94b0a881a539ab'),
}
base = Path.home() / 'Library/Application Support/Teale/whisperkit/models'
model = base / 'argmaxinc/whisperkit-coreml/openai_whisper-large-v3-v20240930_turbo'
target = base / 'openai/whisper-large-v3'
for directory in [*target.parents, target, model.parent, model]:
    if directory.is_symlink():
        raise SystemExit('Unexpected symlink; no changes')
vocabulary = json.loads((model / 'config.json').read_bytes())['vocab_size']
languages = json.loads((model / 'generation_config.json').read_bytes())['lang_to_id']
if vocabulary != 51866 or languages.get('<|pt|>') != 50267:
    raise SystemExit('Unexpected model version')
target.parent.mkdir(mode=0o700, exist_ok=True)
present = target.exists()
with tempfile.TemporaryDirectory(prefix='.vocabulary-', dir=target.parent) as staging:
    folder = target if present else Path(staging) / target.name
    if not present:
        folder.mkdir(mode=0o700)
    parsed = {}
    for name, (length, expected) in manifest.items():
        path = folder / name
        if not present:
            url = f'https://huggingface.co/openai/whisper-large-v3/resolve/{revision}/{name}'
            subprocess.run(['/usr/bin/curl', '-q', '--proto', '=https', '--proto-redir', '=https',
                            '-fsSL', '--connect-timeout', '8', '--max-time', '35', '--max-filesize',
                            str(max(32768, length)), '-o', str(path), url], check=True)
        if path.is_symlink() or not path.is_file() or path.stat().st_size != length:
            raise SystemExit('Unexpected tokenizer file or length')
        raw = path.read_bytes()
        if hashlib.sha1(f'blob {length}\0'.encode() + raw).hexdigest() != expected:
            raise SystemExit('Tokenizer integrity check failed')
        parsed[name] = json.loads(raw)
    tokenizer = parsed['tokenizer.json']
    tokens = {item['content']: item['id'] for item in tokenizer['added_tokens']}
    if parsed['config.json']['vocab_size'] != vocabulary or parsed['tokenizer_config.json']['tokenizer_class'] not in ('WhisperTokenizer', 'WhisperTokenizerFast'):
        raise SystemExit('Unexpected tokenizer type or size')
    if any(tokens.get(tag) != index for tag, index in languages.items()):
        raise SystemExit('Language table does not match model')
    if set(tokens.values()) | set(tokenizer['model']['vocab'].values()) != set(range(vocabulary)):
        raise SystemExit('Incomplete vocabulary')
    if not present:
        if target.is_symlink() or target.exists():
            raise SystemExit('Existing cache left intact')
        folder.rename(target)
    print('Verified existing cache' if present else 'Staged verified tokenizer', len(manifest), 'files,', vocabulary, 'tokens,', len(languages), 'language markers, including pt and en')
