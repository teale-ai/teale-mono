//! `teale transcribe FILE [--json]` - the Linux and macOS requester for Teale's audio
//! transcription. Send a local Ogg Opus file to the existing gateway
//! route, authorised by the box's protected audio-only grant. No daemon,
//! wallet, config, other binary, or override of path, host or credential.
//!
//! Exit codes: 0 transcript, 2 no speech, 3 unavailable, 4 cost declined,
//! 5 invalid request. Diagnostics never carry audio, transcript or grant.

use std::ffi::{CString, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, Visitor};
use serde_json::value::RawValue;

pub const USAGE: &str =
    "usage: teale transcribe FILE [--json] [--model qwen3-asr-1.7b-8bit --language zh]";

const ENDPOINT: &str = "https://gateway.teale.com/v1/chat/completions";
const MAX_FILE: u64 = 64 * 1024 * 1024;
const MAX_REPLY: usize = 4 * 1024 * 1024;
const MAX_TEXT: usize = 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(1800);
const RETRY_WINDOW: Duration = Duration::from_secs(90);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const PROXY_READ_TIMEOUT: Duration = Duration::from_secs(10);
const TIMER_SLACK: Duration = Duration::from_secs(1);

const CREDENTIAL_DIRS: [&str; 2] = ["etc", "boxboxbox"];
const ACCOUNT_DIRS: [&str; 3] = ["Library", "Application Support", "Teale"];
const CREDENTIAL_NAME: &str = "teale-audio-transcription.credential";

const QWEN_MODEL: &str = "qwen3-asr-1.7b-8bit";
const QWEN_CREDENTIAL: &str = "teale-audio-qwen3-asr-1.7b-8bit.credential";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Selection {
    Auto,
    QwenMandarin,
}

pub const NO_SPEECH: i32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Unavailable,
    DeclinedCost,
    Invalid,
}

impl Failure {
    pub fn code(self) -> i32 {
        match self {
            Failure::Unavailable => 3,
            Failure::DeclinedCost => 4,
            Failure::Invalid => 5,
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Failure::Unavailable => "unavailable",
            Failure::DeclinedCost => "declined cost",
            Failure::Invalid => "invalid request",
        }
    }
}

use Failure::{DeclinedCost, Invalid, Unavailable};

/// The bearer grant. Its Debug form never shows the value.
struct Grant(String);

impl std::fmt::Debug for Grant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Grant(..)")
    }
}

/// Where the grant lives on a box and who must own it. Production: walk
/// from `/` through `etc` and `boxboxbox`, directories owned by root, the
/// file owned by the local `agent` user and group (the reference's contract).
struct CredentialPolicy {
    base: std::path::PathBuf,
    dir_owner: u32,
    agent_uid: u32,
    agent_gid: u32,
}

/// One walk to the grant, as data: the folder it starts at, the folders it
/// takes below it, who may own a folder on the way, the group that may hold
/// the last folder in the provisioning mode, and who must own the file and,
/// where checked, its group. A box's policy is one walk, a Mac account another.
#[derive(Clone)]
struct CredentialWalk {
    base: std::path::PathBuf,
    dirs: Vec<Vec<u8>>,
    dir_owners: Vec<u32>,
    provisioning_group: Option<u32>,
    owner: u32,
    group: Option<u32>,
}

/// A policy the walk to the grant is built from.
trait ToWalk {
    fn to_walk(&self) -> CredentialWalk;
}

impl ToWalk for CredentialPolicy {
    fn to_walk(&self) -> CredentialWalk {
        CredentialWalk {
            base: self.base.clone(),
            dirs: CREDENTIAL_DIRS
                .map(|name| name.as_bytes().to_vec())
                .to_vec(),
            dir_owners: vec![self.dir_owner],
            provisioning_group: Some(self.agent_gid),
            owner: self.agent_uid,
            group: Some(self.agent_gid),
        }
    }
}

impl ToWalk for CredentialWalk {
    fn to_walk(&self) -> CredentialWalk {
        self.clone()
    }
}

/// The fixed gateway route and the one client that may call it.
struct Endpoint {
    url: reqwest::Url,
    client: reqwest::Client,
}

/// Transport settings shared by production and the tests' private mock:
/// rustls with normal certificate and host validation, HTTPS only, no
/// redirects, proxies, automatic retries, referer or pooled reuse.
fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .use_rustls_tls()
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        .https_only(true)
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .referer(false)
        .pool_max_idle_per_host(0)
}

fn production_endpoint() -> Result<Endpoint, Failure> {
    let url = reqwest::Url::parse(ENDPOINT).map_err(|_| Unavailable)?;
    let client = client_builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|_| Unavailable)?;
    Ok(Endpoint { url, client })
}

/// Entry point from main.rs. `args` are the words after `transcribe`.
pub async fn main(args: &[OsString]) -> i32 {
    if args.len() == 1 && (args[0] == "--help" || args[0] == "-h") {
        println!("{USAGE}");
        return 0;
    }
    let outcome = within(DEADLINE, async {
        let (path, json, selection) = parse_args(args)?;
        let policy = tokio::task::spawn_blocking(production_policy)
            .await
            .map_err(|_| Unavailable)??;
        let endpoint = production_endpoint()?;
        exchange(&path, selection, policy, &endpoint, |file: &File| {
            file.try_clone().map_err(|_| Invalid)
        })
        .await
        .map(|record| (record, json))
    })
    .await;
    finish(outcome, &mut io::stdout().lock())
}

/// The one finite overall deadline around the whole command.
async fn within<T>(
    limit: Duration,
    work: impl std::future::Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    tokio::time::timeout(limit, work)
        .await
        .unwrap_or(Err(Unavailable))
}

fn finish(outcome: Result<(Record, bool), Failure>, out: &mut dyn Write) -> i32 {
    let result = outcome.and_then(|(record, json)| {
        let text = render(&record, json);
        out.write_all(text.as_bytes())
            .and_then(|_| out.flush())
            .map_err(|_| Unavailable)?;
        Ok(if record.no_speech { NO_SPEECH } else { 0 })
    });
    match result {
        Ok(code) => code,
        Err(failure) => {
            eprintln!("{}", failure.message());
            failure.code()
        }
    }
}

fn parse_args(args: &[OsString]) -> Result<(Vec<u8>, bool, Selection), Failure> {
    let mut words = args.iter();
    let mut path = None;
    let (mut json, mut model, mut language) = (false, false, false);
    while let Some(word) = words.next() {
        match word.as_bytes() {
            b"--json" if !json => json = true,
            b"--model" if !model && words.next().is_some_and(|v| v == QWEN_MODEL) => model = true,
            b"--language" if !language && words.next().is_some_and(|v| v == "zh") => {
                language = true
            }
            bytes if bytes.starts_with(b"/") && path.is_none() => path = Some(bytes.to_vec()),
            _ => return Err(Invalid),
        }
    }
    let path = path.ok_or(Invalid)?;
    let selection = match (model, language) {
        (true, true) => Selection::QwenMandarin,
        (false, false) if args[0].as_bytes() == path => Selection::Auto,
        _ => return Err(Invalid),
    };
    if path.ends_with(b"/") || path.split(|b| *b == b'/').any(|part| part == b"..") {
        return Err(Invalid);
    }
    Ok((path, json, selection))
}

/// The whole request: grant, file, the POST (sent again while the gateway
/// drops it), verified reply.
async fn exchange<R: Read>(
    path: &[u8],
    selection: Selection,
    policy: impl ToWalk + Send + 'static,
    endpoint: &Endpoint,
    reopen: impl FnOnce(&File) -> Result<R, Failure> + Send + 'static,
) -> Result<Record, Failure> {
    let path = path.to_vec();
    let (grant, audio) = tokio::task::spawn_blocking(move || {
        let grant = read_grant(&policy, selection)?;
        read_audio(&path, reopen).map(|audio| (grant, audio))
    })
    .await
    .map_err(|_| Unavailable)??;
    post(endpoint, &grant, audio, selection).await
}

// ---------------------------------------------------------------- credential

/// Production policy: on a Mac the caller's own account, elsewhere the box's.
fn production_policy() -> Result<CredentialWalk, Failure> {
    if cfg!(target_os = "macos") {
        account_policy()
    } else {
        box_policy().map(|policy| policy.to_walk())
    }
}

/// A box: the uid and gid of the single `agent` entry in /etc/passwd and
/// /etc/group; the caller must be that user, real and effective (reference
/// lines 58-78).
fn box_policy() -> Result<CredentialPolicy, Failure> {
    let passwd = std::fs::read("/etc/passwd").map_err(|_| Invalid)?;
    let group = std::fs::read("/etc/group").map_err(|_| Invalid)?;
    let agent_uid = local_agent_id(&passwd)?;
    let agent_gid = local_agent_id(&group)?;
    // SAFETY: getuid and geteuid have no preconditions.
    let (uid, euid) = unsafe { (libc::getuid(), libc::geteuid()) };
    if uid != agent_uid || euid != agent_uid {
        return Err(Invalid);
    }
    Ok(CredentialPolicy {
        base: std::path::PathBuf::from("/"),
        dir_owner: 0,
        agent_uid,
        agent_gid,
    })
}

fn local_agent_id(database: &[u8]) -> Result<u32, Failure> {
    let mut identity = None;
    for record in database.split_inclusive(|b| *b == b'\n') {
        if !record.starts_with(b"agent:") {
            continue;
        }
        let fields: Vec<&[u8]> = record.splitn(4, |b| *b == b':').collect();
        if identity.is_some()
            || fields.len() != 4
            || !(1..=10).contains(&fields[2].len())
            || !fields[2].iter().all(u8::is_ascii_digit)
        {
            return Err(Invalid);
        }
        let value: u64 = std::str::from_utf8(fields[2])
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or(Invalid)?;
        identity = Some(u32::try_from(value).map_err(|_| Invalid)?);
    }
    identity.ok_or(Invalid)
}

/// A Mac: the account of the real user, which must be the effective user
/// too. Its home folder comes from the account record, never from $HOME.
fn account_policy() -> Result<CredentialWalk, Failure> {
    // SAFETY: getuid and geteuid have no preconditions.
    let (uid, euid) = unsafe { (libc::getuid(), libc::geteuid()) };
    account_walk(uid, euid, &account_home(uid)?)
}

/// The walk for a Mac account: from `/` through every part of the absolute
/// `home`, then Library/Application Support/Teale. A folder on the way is
/// owned by root or the caller, with no provisioning mode; the file is the
/// caller's, its group not checked (mode 0400 gives a group nothing).
fn account_walk(uid: u32, euid: u32, home: &[u8]) -> Result<CredentialWalk, Failure> {
    if uid != euid || uid == 0 || !home.starts_with(b"/") {
        return Err(Invalid);
    }
    let dirs = home
        .split(|b| *b == b'/')
        .filter(|part| !part.is_empty())
        .chain(ACCOUNT_DIRS.iter().map(|name| name.as_bytes()))
        .map(<[u8]>::to_vec)
        .collect();
    Ok(CredentialWalk {
        base: std::path::PathBuf::from("/"),
        dirs,
        dir_owners: vec![0, uid],
        provisioning_group: None,
        owner: uid,
        group: None,
    })
}

/// The home folder in the system's account record for `uid` (getpwuid_r).
/// No environment variable is read.
fn account_home(uid: u32) -> Result<Vec<u8>, Failure> {
    let mut buffer: Vec<libc::c_char> = vec![0; 1024];
    loop {
        // SAFETY: an all-zero passwd is valid (integers and null pointers).
        let mut record: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: every pointer is valid for the call and the length is the
        // buffer's own.
        let status = unsafe {
            libc::getpwuid_r(
                uid,
                &mut record,
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut found,
            )
        };
        if status == libc::ERANGE && buffer.len() < 1024 * 1024 {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if status != 0 || found.is_null() || record.pw_dir.is_null() {
            return Err(Invalid);
        }
        // SAFETY: on success pw_dir is a NUL-terminated string in buffer.
        let home = unsafe { std::ffi::CStr::from_ptr(record.pw_dir) };
        return Ok(home.to_bytes().to_vec());
    }
}

#[cfg(target_os = "linux")]
const DIR_FLAGS: libc::c_int =
    libc::O_PATH | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC;
#[cfg(target_os = "linux")]
const LEAF_FLAGS: libc::c_int = libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
#[cfg(not(target_os = "linux"))]
const DIR_FLAGS: libc::c_int =
    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC;
#[cfg(not(target_os = "linux"))]
const LEAF_FLAGS: libc::c_int =
    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC;

fn open_path(path: &[u8], flags: libc::c_int) -> Result<File, Failure> {
    let path = CString::new(path).map_err(|_| Invalid)?;
    // SAFETY: path is a valid NUL-terminated string; the fd is owned below.
    let fd = unsafe { libc::open(path.as_ptr(), flags) };
    own(fd)
}

fn open_at(dir: &File, name: &[u8], flags: libc::c_int) -> Result<File, Failure> {
    if name.is_empty() || name.contains(&b'/') {
        return Err(Invalid);
    }
    let name = CString::new(name).map_err(|_| Invalid)?;
    // SAFETY: dir is an open descriptor and name a valid C string.
    let fd = unsafe { libc::openat(std::os::fd::AsRawFd::as_raw_fd(dir), name.as_ptr(), flags) };
    own(fd)
}

fn own(fd: libc::c_int) -> Result<File, Failure> {
    if fd < 0 {
        return Err(Invalid);
    }
    // SAFETY: fd was just returned by open/openat and is owned by nobody else.
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// A parent directory must be owned by one of the expected owners and not
/// writable by group or others, except the provisioning mode 1771 with the
/// agent group on the grant's own directory (reference lines 42-46).
fn check_parent(
    dir: &File,
    owners: &[u32],
    provisioning_group: Option<u32>,
) -> Result<(), Failure> {
    let info = dir.metadata().map_err(|_| Invalid)?;
    let mode = info.mode() & 0o7777;
    let provisioning = provisioning_group == Some(info.gid()) && mode == 0o1771;
    if !info.is_dir() || !owners.contains(&info.uid()) || (mode & 0o022 != 0 && !provisioning) {
        return Err(Invalid);
    }
    Ok(())
}

/// The grant file: regular, mode 0400, owned by the walk's owner and, where
/// checked, its group, one link, 43 or 44 bytes (reference lines 49-55).
fn check_credential(file: &File, walk: &CredentialWalk) -> Result<u64, Failure> {
    let info = file.metadata().map_err(|_| Invalid)?;
    if !info.file_type().is_file()
        || info.mode() & 0o7777 != 0o400
        || info.uid() != walk.owner
        || walk.group.is_some_and(|gid| info.gid() != gid)
        || info.nlink() != 1
        || !(43..=44).contains(&info.size())
    {
        return Err(Invalid);
    }
    Ok(info.size())
}

/// Reopen a descriptor for reading. On Linux the walk holds O_PATH
/// descriptors (no open side effects), reopened through /proc/self/fd as
/// the reference does (lines 89, 142), then checked to be the same inode.
#[cfg(target_os = "linux")]
fn reopen(handle: &File) -> Result<File, Failure> {
    let fd = std::os::fd::AsRawFd::as_raw_fd(handle);
    let file = File::open(format!("/proc/self/fd/{fd}")).map_err(|_| Invalid)?;
    let (a, b) = (
        handle.metadata().map_err(|_| Invalid)?,
        file.metadata().map_err(|_| Invalid)?,
    );
    if a.dev() != b.dev() || a.ino() != b.ino() {
        return Err(Invalid);
    }
    Ok(file)
}

#[cfg(not(target_os = "linux"))]
fn reopen(handle: &File) -> Result<File, Failure> {
    handle.try_clone().map_err(|_| Invalid)
}

fn read_grant(policy: &impl ToWalk, selection: Selection) -> Result<Grant, Failure> {
    let walk = policy.to_walk();
    let base = walk.base.as_os_str().as_bytes();
    let mut dir = open_path(base, DIR_FLAGS)?;
    check_parent(&dir, &walk.dir_owners, None)?;
    for (index, name) in walk.dirs.iter().enumerate() {
        dir = open_at(&dir, name, DIR_FLAGS)?;
        let provisioning = walk
            .provisioning_group
            .filter(|_| index + 1 == walk.dirs.len());
        check_parent(&dir, &walk.dir_owners, provisioning)?;
    }
    let name = match selection {
        Selection::Auto => CREDENTIAL_NAME,
        Selection::QwenMandarin => QWEN_CREDENTIAL,
    };
    let handle = open_at(&dir, name.as_bytes(), LEAF_FLAGS)?;
    check_credential(&handle, &walk)?;
    let mut source = reopen(&handle)?;
    let raw = read_at_most(&mut source, 45)?;
    if raw.len() as u64 != check_credential(&source, &walk)? {
        return Err(Invalid);
    }
    grant_from(&raw)
}

/// 43 base64url characters (32 bytes), an optional final newline
/// (reference line 100).
fn grant_from(raw: &[u8]) -> Result<Grant, Failure> {
    let body = match raw {
        [body @ .., b'\n'] if raw.len() == 44 => body,
        _ if raw.len() == 43 => raw,
        _ => return Err(Invalid),
    };
    let url_safe = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-';
    if !body[..42].iter().all(url_safe) || !b"AEIMQUYcgkosw048".contains(&body[42]) {
        return Err(Invalid);
    }
    String::from_utf8(body.to_vec())
        .map(Grant)
        .map_err(|_| Invalid)
}

fn read_at_most(source: &mut impl Read, limit: usize) -> Result<Vec<u8>, Failure> {
    let mut data = Vec::with_capacity(limit);
    source
        .take(limit as u64)
        .read_to_end(&mut data)
        .map_err(|_| Invalid)?;
    Ok(data)
}

// --------------------------------------------------------------------- audio

/// Open FILE by walking from `/` with no symlink followed at any step, take
/// only a regular file of 1 byte to 64 MiB, read it whole, and validate it
/// as Ogg Opus before any request is made (reference lines 125-151).
fn read_audio<R: Read>(
    path: &[u8],
    reopen_reader: impl FnOnce(&File) -> Result<R, Failure>,
) -> Result<Vec<u8>, Failure> {
    let (dirs, leaf) = match path.iter().rposition(|b| *b == b'/') {
        Some(at) => (&path[..at], &path[at + 1..]),
        None => return Err(Invalid),
    };
    if leaf.is_empty() {
        return Err(Invalid);
    }
    let mut dir = open_path(b"/", DIR_FLAGS)?;
    for part in dirs.split(|b| *b == b'/').filter(|p| !p.is_empty()) {
        dir = open_at(&dir, part, DIR_FLAGS)?;
    }
    let handle = open_at(&dir, leaf, LEAF_FLAGS)?;
    let info = handle.metadata().map_err(|_| Invalid)?;
    if !info.file_type().is_file() || !(1..=MAX_FILE).contains(&info.size()) {
        return Err(Invalid);
    }
    let file = reopen(&handle)?;
    let size = info.size() as usize;
    let data = {
        let mut reader = reopen_reader(&file)?;
        read_exactly(&mut reader, size)?
    };
    let after = file.metadata().map_err(|_| Invalid)?;
    if after.size() != info.size() || after.ino() != info.ino() || after.dev() != info.dev() {
        return Err(Invalid);
    }
    validate_ogg_opus(&data)?;
    Ok(data)
}

/// Exactly `size` bytes, then end of file; a short read or growth is invalid.
fn read_exactly(reader: &mut impl Read, size: usize) -> Result<Vec<u8>, Failure> {
    let mut data = vec![0u8; size];
    let mut filled = 0;
    while filled < size {
        match reader.read(&mut data[filled..]) {
            Ok(0) => return Err(Invalid),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(Invalid),
        }
    }
    let mut probe = [0u8; 1];
    loop {
        match reader.read(&mut probe) {
            Ok(0) => return Ok(data),
            Ok(_) => return Err(Invalid),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(Invalid),
        }
    }
}

const fn ogg_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut r = (i as u32) << 24;
        let mut j = 0;
        while j < 8 {
            r = if r & 0x8000_0000 != 0 {
                (r << 1) ^ 0x04c1_1db7
            } else {
                r << 1
            };
            j += 1;
        }
        table[i] = r;
        i += 1;
    }
    table
}

static OGG_CRC: [u32; 256] = ogg_crc_table();

fn ogg_crc(page: &[u8]) -> u32 {
    let mut crc = 0u32;
    for (i, byte) in page.iter().enumerate() {
        let byte = if (22..26).contains(&i) { 0 } else { *byte };
        crc = (crc << 8) ^ OGG_CRC[((crc >> 24) as u8 ^ byte) as usize];
    }
    crc
}

/// Strict Ogg Opus (RFC 3533, RFC 7845): every page well formed with a good
/// CRC, one logical stream, contiguous sequence numbers, BOS only on the
/// first page, nothing after EOS, no trailing bytes, no unfinished packet;
/// the first page holds only a valid OpusHead, the second packet is
/// OpusTags ending its page, and at least one audio packet follows.
fn validate_ogg_opus(data: &[u8]) -> Result<(), Failure> {
    let mut pos = 0usize;
    let mut serial = None;
    let mut sequence = 0u32;
    let mut open_packet: Option<Vec<u8>> = None;
    let mut packets = 0usize;
    let mut ended = false;
    while pos < data.len() {
        let page = &data[pos..];
        if ended || page.len() < 27 || &page[..4] != b"OggS" || page[4] != 0 {
            return Err(Invalid);
        }
        let flags = page[5];
        let granule = u64::from_le_bytes(page[6..14].try_into().map_err(|_| Invalid)?);
        let page_serial = u32::from_le_bytes(page[14..18].try_into().map_err(|_| Invalid)?);
        let page_sequence = u32::from_le_bytes(page[18..22].try_into().map_err(|_| Invalid)?);
        let crc = u32::from_le_bytes(page[22..26].try_into().map_err(|_| Invalid)?);
        let segments = page[26] as usize;
        let header = 27 + segments;
        if flags & !0x07 != 0 || segments == 0 || page.len() < header {
            return Err(Invalid);
        }
        let lacing = &page[27..header];
        let length = header + lacing.iter().map(|v| *v as usize).sum::<usize>();
        if page.len() < length || ogg_crc(&page[..length]) != crc {
            return Err(Invalid);
        }
        let first = serial.is_none();
        let continued = flags & 0x01 != 0;
        if (flags & 0x02 != 0) != first
            || *serial.get_or_insert(page_serial) != page_serial
            || page_sequence != sequence
            || continued != open_packet.is_some()
        {
            return Err(Invalid);
        }
        if first && (segments != 1 || lacing[0] == 255 || granule != 0) {
            return Err(Invalid);
        }
        sequence = sequence.checked_add(1).ok_or(Invalid)?;
        let mut body = header;
        let mut packet = open_packet.take().unwrap_or_default();
        for (index, value) in lacing.iter().enumerate() {
            let value = *value as usize;
            if packets < 2 {
                packet.extend_from_slice(&page[body..body + value]);
                if packet.len() > 1024 * 1024 {
                    return Err(Invalid);
                }
            }
            body += value;
            if value < 255 {
                match packets {
                    0 => opus_head(&packet)?,
                    1 if packet.len() < 16
                        || &packet[..8] != b"OpusTags"
                        || index + 1 != lacing.len()
                        || granule != 0 =>
                    {
                        return Err(Invalid);
                    }
                    _ => {}
                }
                packets += 1;
                packet.clear();
            }
        }
        if lacing[segments - 1] == 255 {
            open_packet = Some(packet);
        }
        ended = flags & 0x04 != 0;
        pos += length;
    }
    if packets < 3 || open_packet.is_some() {
        return Err(Invalid);
    }
    Ok(())
}

fn opus_head(packet: &[u8]) -> Result<(), Failure> {
    if packet.len() < 19 || &packet[..8] != b"OpusHead" || packet[8] != 1 || packet[9] == 0 {
        return Err(Invalid);
    }
    let channels = packet[9] as usize;
    match packet[18] {
        0 if channels <= 2 && packet.len() == 19 => Ok(()),
        1 if channels <= 8 && packet.len() == 21 + channels => {
            let (streams, coupled) = (packet[19] as usize, packet[20] as usize);
            let valid = streams >= 1
                && coupled <= streams
                && packet[21..]
                    .iter()
                    .all(|m| *m == 255 || (*m as usize) < streams + coupled);
            if valid {
                Ok(())
            } else {
                Err(Invalid)
            }
        }
        _ => Err(Invalid),
    }
}

// --------------------------------------------------------------------- reply

#[derive(Debug, PartialEq, Eq)]
struct Record {
    no_speech: bool,
    text: String,
    language: Option<String>,
    tries: u32,
}

fn render(record: &Record, json: bool) -> String {
    if json {
        let status = if record.no_speech { "no_speech" } else { "ok" };
        let language = match &record.language {
            Some(tag) => serde_json::Value::from(tag.as_str()).to_string(),
            None => "null".to_string(),
        };
        format!(
            "{{\"status\":\"{status}\",\"text\":{},\"language\":{language},\"cost\":0,\"tries\":{}}}\n",
            serde_json::Value::from(record.text.as_str()),
            record.tries
        )
    } else if record.no_speech {
        String::new()
    } else {
        format!("{}\n", record.text)
    }
}

async fn post(
    endpoint: &Endpoint,
    grant: &Grant,
    audio: Vec<u8>,
    selection: Selection,
) -> Result<Record, Failure> {
    use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
    let mut bearer = HeaderValue::from_str(&format!("Bearer {}", grant.0)).map_err(|_| Invalid)?;
    bearer.set_sensitive(true);
    // Replays share the validated in-memory body and one opaque key. The
    // gateway currently enforces zero cost but does not cache results by key.
    let request = endpoint
        .client
        .post(endpoint.url.clone())
        .header(AUTHORIZATION, bearer)
        .header("Idempotency-Key", uuid::Uuid::new_v4().to_string())
        .header("Teale-Max-Cost", "0")
        .header(CONTENT_TYPE, "audio/ogg")
        .header(ACCEPT, "application/json")
        .body(audio);
    let request = match selection {
        Selection::Auto => request
            .header("Teale-Task", "audio.transcribe.v1")
            .header("Teale-Model", "teale/audio-auto"),
        Selection::QwenMandarin => request
            .header("Teale-Task", "audio.transcribe.v2")
            .header("Teale-Model", QWEN_MODEL)
            .header("Teale-Language", "zh"),
    };
    // Budget from the first send, including failed attempts and backoff.
    // Reserve time to connect. A live transcription can take much longer
    // than the retry window and remains subject to the command deadline.
    let deadline = tokio::time::Instant::now() + RETRY_WINDOW;
    let mut tries = 0;
    loop {
        tries += 1;
        let delay = Duration::from_secs(match tries {
            1 => 2,
            2 => 5,
            3 => 10,
            _ => 20,
        });
        match request.try_clone().ok_or(Unavailable)?.send().await {
            // A 502 to 504 is read like any reply first: a refusal in its
            // body, such as a declined cost, still ends the call at once.
            // A body not read in time counts as unavailable.
            Ok(response) if matches!(response.status().as_u16(), 502..=504) => {
                let limit = proxy_read_limit(tokio::time::Instant::now(), deadline, delay);
                match tokio::time::timeout_at(limit, read_reply(response, tries, selection)).await {
                    Ok(Err(Unavailable)) | Err(_) => {}
                    Ok(reply) => return reply,
                }
            }
            Ok(response) => return read_reply(response, tries, selection).await,
            Err(error) if dropped_request(&error) => {}
            Err(_) => return Err(Unavailable),
        }
        let next = tokio::time::Instant::now() + delay;
        if next + CONNECT_TIMEOUT > deadline {
            return Err(Unavailable);
        }
        tokio::time::sleep_until(next).await;
        if tokio::time::Instant::now() + CONNECT_TIMEOUT > deadline {
            return Err(Unavailable);
        }
    }
}

/// When the read of a 502 to 504 reply must end: PROXY_READ_TIMEOUT after
/// its headers, and while another try can follow, no later than the last
/// moment that leaves that try its backoff and connect time, with
/// TIMER_SLACK to spare for a late timer. The last try has no later one to
/// protect, so a slow refusal there is still read.
fn proxy_read_limit(
    now: tokio::time::Instant,
    deadline: tokio::time::Instant,
    delay: Duration,
) -> tokio::time::Instant {
    let limit = now + PROXY_READ_TIMEOUT;
    match deadline.checked_sub(CONNECT_TIMEOUT + delay + TIMER_SLACK) {
        Some(retry_by) if retry_by > now => limit.min(retry_by),
        _ => limit,
    }
}

/// Only called before response headers. A refused request, bad certificate
/// or malformed reply must never become retryable just because it exits 3.
fn dropped_request(error: &reqwest::Error) -> bool {
    use std::error::Error;

    if error.is_timeout() {
        return true;
    }
    let mut cause = error.source();
    while let Some(err) = cause {
        if let Some(mut io) = err.downcast_ref::<io::Error>() {
            // The TLS connector wraps handshake I/O errors in ErrorKind::Other.
            while let Some(inner) = io.get_ref().and_then(|e| e.downcast_ref::<io::Error>()) {
                io = inner;
            }
            return dropped_io(io.kind(), error.is_connect());
        }
        if err
            .downcast_ref::<hyper::Error>()
            .is_some_and(hyper::Error::is_incomplete_message)
        {
            return true;
        }
        cause = err.source();
    }
    false
}

/// An I/O failure the gateway's side can cause and later clear. A local
/// refusal, such as a firewall or sandbox denying the socket, never clears.
fn dropped_io(kind: io::ErrorKind, connecting: bool) -> bool {
    use std::io::ErrorKind;

    match kind {
        ErrorKind::ConnectionRefused
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted
        | ErrorKind::HostUnreachable
        | ErrorKind::NetworkUnreachable
        | ErrorKind::NetworkDown
        | ErrorKind::BrokenPipe
        | ErrorKind::TimedOut
        | ErrorKind::UnexpectedEof => true,
        ErrorKind::InvalidData | ErrorKind::InvalidInput | ErrorKind::PermissionDenied => false,
        _ => connecting,
    }
}

fn single_header<'a>(
    headers: &'a reqwest::header::HeaderMap,
    name: &str,
) -> Result<Option<&'a str>, Failure> {
    let mut values = headers.get_all(name).iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(Unavailable);
    }
    first
        .map(|v| v.to_str().map_err(|_| Unavailable))
        .transpose()
}

fn json_media_type(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("application/json") else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    let Some(rest) = rest.trim_start().strip_prefix(';') else {
        return false;
    };
    matches!(
        rest.trim_start().strip_prefix("charset="),
        Some("utf-8") | Some("\"utf-8\"")
    )
}

async fn read_reply(
    mut response: reqwest::Response,
    tries: u32,
    selection: Selection,
) -> Result<Record, Failure> {
    let status = response.status().as_u16();
    if (300..400).contains(&status) {
        return Err(Unavailable);
    }
    let headers = response.headers();
    if !single_header(headers, "content-type")?.is_some_and(json_media_type) {
        return Err(Unavailable);
    }
    if !single_header(headers, "content-encoding")?
        .is_none_or(|v| v.eq_ignore_ascii_case("identity"))
    {
        return Err(Unavailable);
    }
    let length = single_header(headers, "content-length")?;
    if let Some(transfer) = single_header(headers, "transfer-encoding")? {
        if !transfer.eq_ignore_ascii_case("chunked") || length.is_some() {
            return Err(Unavailable);
        }
    }
    let length = match length {
        Some(v) if (1..=10).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_digit()) => {
            let n: usize = v.parse().map_err(|_| Unavailable)?;
            if n > MAX_REPLY {
                return Err(Unavailable);
            }
            Some(n)
        }
        Some(_) => return Err(Unavailable),
        None => None,
    };
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Unavailable)? {
        if data.len() + chunk.len() > MAX_REPLY {
            return Err(Unavailable);
        }
        data.extend_from_slice(&chunk);
    }
    if length.is_some_and(|n| n != data.len()) {
        return Err(Unavailable);
    }
    parse_reply(status, &data, tries, selection)
}

/// A flat JSON object with no duplicate keys; values kept raw.
struct RawObject(Vec<(String, Box<RawValue>)>);

impl<'de> Deserialize<'de> for RawObject {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Fields;
        impl<'de> Visitor<'de> for Fields {
            type Value = RawObject;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RawObject, A::Error> {
                let mut fields: Vec<(String, Box<RawValue>)> = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    if fields.iter().any(|(k, _)| *k == key) {
                        return Err(A::Error::custom("duplicate key"));
                    }
                    let value = map.next_value::<Box<RawValue>>()?;
                    fields.push((key, value));
                }
                Ok(RawObject(fields))
            }
        }
        deserializer.deserialize_map(Fields)
    }
}

impl RawObject {
    fn keys_are(&self, expected: &[&str]) -> bool {
        self.0.len() == expected.len() && expected.iter().all(|k| self.get(k).is_some())
    }
    fn get(&self, key: &str) -> Option<&str> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v.get())
    }
    fn string(&self, key: &str) -> Option<String> {
        self.get(key)
            .and_then(|raw| serde_json::from_str::<String>(raw).ok())
    }
}

/// A JSON number token is zero when every digit of its mantissa is zero
/// (as the reference's Decimal.is_zero; no float rounding).
fn number_is_zero(raw: &str) -> Option<bool> {
    let first = raw.bytes().next()?;
    if !(first == b'-' || first.is_ascii_digit()) {
        return None;
    }
    let mantissa = raw.split(['e', 'E']).next()?;
    Some(
        mantissa
            .bytes()
            .filter(u8::is_ascii_digit)
            .all(|b| b == b'0'),
    )
}

fn error_code(code: &str) -> bool {
    let bytes = code.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

fn language_tag(tag: &str) -> bool {
    if tag.len() > 63 {
        return false;
    }
    let mut parts = tag.split('-');
    let primary = parts.next().unwrap_or_default();
    (2..=8).contains(&primary.len())
        && primary.bytes().all(|b| b.is_ascii_alphabetic())
        && parts.all(|p| (1..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn parse_reply(
    status: u16,
    data: &[u8],
    tries: u32,
    selection: Selection,
) -> Result<Record, Failure> {
    let text = std::str::from_utf8(data).map_err(|_| Unavailable)?;
    let record: RawObject = serde_json::from_str(text).map_err(|_| Unavailable)?;
    if !(200..300).contains(&status) {
        let error = record.string("error");
        let Some(error) = error.filter(|e| record.keys_are(&["error"]) && error_code(e)) else {
            return Err(Unavailable);
        };
        if status == 402 || error == "cost_declined" || error == "declined_cost" {
            return Err(DeclinedCost);
        }
        if matches!(status, 400 | 413 | 415 | 422) {
            return Err(Invalid);
        }
        return Err(Unavailable);
    }
    if !record.keys_are(&["status", "text", "language", "cost"]) {
        return Err(Unavailable);
    }
    match record.get("cost").and_then(number_is_zero) {
        None => return Err(Unavailable),
        Some(false) => return Err(DeclinedCost),
        Some(true) => {}
    }
    let state = record.string("status");
    let body = record.string("text");
    let language_raw = record.get("language").unwrap_or_default();
    if state.as_deref() == Some("no_speech")
        && body.as_deref() == Some("")
        && language_raw == "null"
    {
        return Ok(Record {
            no_speech: true,
            text: String::new(),
            language: None,
            tries,
        });
    }
    let language = record
        .string("language")
        .filter(|tag| language_tag(tag) && (selection == Selection::Auto || tag == "zh"));
    match (state.as_deref(), body, language) {
        (Some("ok"), Some(body), Some(language)) => Ok(Record {
            no_speech: false,
            text: transcript(&body)?,
            language: Some(language),
            tries,
        }),
        _ => Err(Unavailable),
    }
}

/// Unicode general category Cf (format), as of Unicode 16.
fn is_format(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2
        | 0x180E | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F
        | 0xFEFF | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD | 0x13430..=0x1343F
        | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A | 0xE0001 | 0xE0020..=0xE007F)
}

/// Nonempty, bounded, tabs and line breaks folded to spaces, no control,
/// format or separator characters except a joiner inside a word
/// (reference lines 227-240). Accents and every other letter stay as sent.
fn transcript(value: &str) -> Result<String, Failure> {
    if value.chars().count() > MAX_TEXT || value.len() > MAX_TEXT {
        return Err(Unavailable);
    }
    let value: String = value
        .chars()
        .map(|c| {
            if matches!(c, '\r' | '\n' | '\t') {
                ' '
            } else {
                c
            }
        })
        .collect();
    if value.trim().is_empty() {
        return Err(Unavailable);
    }
    let chars: Vec<char> = value.chars().collect();
    for (index, c) in chars.iter().enumerate() {
        if matches!(c, '\u{200C}' | '\u{200D}')
            && index > 0
            && index + 1 < chars.len()
            && chars[index - 1].is_alphanumeric()
            && chars[index + 1].is_alphanumeric()
        {
            continue;
        }
        if c.is_control() || is_format(*c) || matches!(c, '\u{2028}' | '\u{2029}') {
            return Err(Unavailable);
        }
    }
    Ok(value)
}

#[cfg(test)]
#[path = "transcribe_tests.rs"]
mod tests;
