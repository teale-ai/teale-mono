#!/usr/bin/env bash
set -euo pipefail
export PATH="/opt/homebrew/bin:/usr/local/bin:$PATH" NO_COLOR=1 GH_PROMPT_DISABLED=1
repo=teale-ai/teale-mono
if [[ $# != 3 || ! $1 =~ ^[0-9]+$ || ! $2 =~ ^[0-9a-f]{40}$ || ! $3 =~ ^[A-Z0-9]{10}$ ]]; then
    echo "Usage: bash verify-canary.sh RUN_ID FULL_COMMIT TRUSTED_TEAM_ID" >&2
    exit 2
fi
run=$1
revision=$2
team=$3
short=${revision:0:7}
target="repos/$repo/actions/runs/$run"
for attempt in {1..22}; do
    details=$(gh api "$target" --jq '[.head_sha,.head_branch,.event,.path,.status,(.conclusion//"pending")]|join(" ")')
    case "$details" in
        "$revision main workflow_dispatch .github/workflows/mac-app-release.yml completed success") break ;;
        "$revision main workflow_dispatch .github/workflows/mac-app-release.yml in_progress pending"|"$revision main workflow_dispatch .github/workflows/mac-app-release.yml queued pending") sleep 25 ;;
        *) printf 'Unexpected build state: %s\n' "$details"; exit 1 ;;
    esac
done
test "$details" = "$revision main workflow_dispatch .github/workflows/mac-app-release.yml completed success"
artifact=$(gh api "$target/artifacts" --jq 'if .total_count==1 then .artifacts[] | select(.expired==false and (.name|test("^mac-v[0-9.]+-canary-'"$short"'"))) | [.id,.digest]|@tsv else empty end')
read -r identifier digest <<< "$artifact"
[[ "$identifier" =~ ^[0-9]+$ && "$digest" =~ ^sha256:[0-9a-f]{64}$ ]]
root="$HOME/Library/Application Support/Teale"
test -d "$root" && test ! -L "$root"
stage=$(mktemp -d "$root/canary-${run}.XXXXXXXX")
cd "$stage"
printf 'Staging in %s\n' "$stage"
gh api "repos/$repo/actions/artifacts/$identifier/zip" > canary.zip
test "$(shasum -a 256 canary.zip | cut -d' ' -f1)" = "${digest#sha256:}"
echo 'GitHub artifact digest passed'
python3 -I - <<'PY'
import hashlib, pathlib, re, shutil, zipfile
with zipfile.ZipFile('canary.zip') as archive:
    for name in ['Teale.zip','checksums.txt']:
        assert archive.namelist().count(name)==1
        with archive.open(name) as source, open(name,'xb') as destination:
            shutil.copyfileobj(source,destination)
checks = pathlib.Path('checksums.txt').read_text().splitlines()
expected = [record[:64] for record in checks if re.fullmatch(r'[0-9a-f]{64}  Teale\.zip',record)]
assert expected == [hashlib.sha256(pathlib.Path('Teale.zip').read_bytes()).hexdigest()]
with zipfile.ZipFile('Teale.zip') as bundle:
    assert all(not name.startswith('/') and '..' not in name.split('/') and name.split('/')[0] in ('Teale.app','__MACOSX') for name in bundle.namelist())
print('Teale.zip checksum passed')
PY
ditto -x -k Teale.zip .
test ! -L Teale.app
grep -E '^[a-f0-9]{64}  Teale.app/Contents/MacOS/Teale$' checksums.txt | shasum -a 256 -c -
codesign --verify --deep --strict --verbose=2 -R='anchor apple generic and identifier "com.teale.app" and certificate leaf[subject.OU] = "'"$team"'" and certificate leaf[field.1.2.840.113635.100.6.1.13] exists' Teale.app
codesign -dv --verbose=4 Teale.app 2>&1 | grep -E '^Identifier=|^TeamIdentifier=|^Authority=|^Timestamp='
version=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' Teale.app/Contents/Info.plist)
[[ "$version" == *-"$short"* ]]
echo "Version: $version"
spctl --assess --type execute -vv "$stage/Teale.app"
