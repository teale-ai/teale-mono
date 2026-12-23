use super::{AudioGrant, Failure, Note, NoteSlots};
use std::{process::Stdio, sync::Arc};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
};

const WINDOW: usize = 16 * 16_000 * 2;
const LOOKAHEAD: usize = WINDOW / 2;
const SECOND: usize = 16_000 * 2;
const FRAME: usize = SECOND / 50;
const PAUSE: usize = 10;

// Where the first window of `pcm` ends: the middle of the quietest 200 ms
// (ten 20 ms frames by mean level) whose middle lies between 10 and 16 s of
// a full buffer, or within 4 s of the middle of a last 16 to 24 s, so that
// both windows are at most 16 s. However loud the quietest place, it is the
// cut: speech without a pause is cut inside a word, as at a fixed length.
// Of equally quiet places a full buffer ends at the latest (fewer, longer
// windows) and a last part at the one nearest its middle, then the later.
pub(super) fn cut(pcm: &[u8]) -> usize {
    let (lowest, highest, toward) = if pcm.len() == WINDOW + LOOKAHEAD {
        (10 * SECOND, WINDOW, WINDOW)
    } else {
        let middle = pcm.len() / 4 * 2;
        let lowest = middle
            .saturating_sub(4 * SECOND)
            .max(pcm.len().saturating_sub(WINDOW));
        (lowest, WINDOW.min(middle + 4 * SECOND), middle)
    };
    let levels: Vec<f64> = pcm.as_chunks::<FRAME>().0.iter().map(level).collect();
    let mut best = (f64::INFINITY, usize::MAX, toward);
    for (index, frames) in levels.windows(PAUSE).enumerate() {
        let end = (index + PAUSE / 2) * FRAME;
        if !(lowest..=highest).contains(&end) {
            continue;
        }
        let quiet = (frames.iter().sum::<f64>(), end.abs_diff(toward));
        if quiet <= (best.0, best.1) {
            best = (quiet.0, quiet.1, end);
        }
    }
    best.2
}

// The root mean square of a frame.
fn level(frame: &[u8; FRAME]) -> f64 {
    let (pairs, _) = frame.as_chunks::<2>();
    let power = pairs
        .iter()
        .map(|&sample| (i16::from_le_bytes(sample) as f64).powi(2))
        .sum::<f64>();
    (power / pairs.len() as f64).sqrt()
}

// V11's 20 ms frames, level/crossing modulation and periodicity screen.
// It only skips plain silence (including under 160 ms above the floor) and
// steady noise; every other window goes to the model, which decides the rest.
// It never refuses a window.
pub(super) fn speech(pcm: &[u8]) -> bool {
    const WIDTH: usize = 320;
    let (pairs, _) = pcm.as_chunks::<2>();
    let samples: Vec<f64> = pairs
        .iter()
        .map(|&sample| i16::from_le_bytes(sample) as f64)
        .collect();
    let frames: Vec<_> = samples
        .chunks(WIDTH)
        .map(|frame| {
            let n = frame.len() as f64;
            let mean = frame.iter().sum::<f64>() / n;
            let level = (frame.iter().map(|s| (s - mean).powi(2)).sum::<f64>() / n).sqrt();
            let crossings = frame
                .windows(2)
                .filter(|w| (w[0] >= mean) != (w[1] >= mean))
                .count();
            (level, crossings as f64 / n, frame)
        })
        .collect();
    let peak = frames.iter().map(|frame| frame.0).fold(0.0, f64::max);
    if peak < 32.0 {
        return false;
    }
    let active: Vec<_> = frames
        .iter()
        .filter(|f| f.0 >= (0.05 * peak).max(32.0) && f.2.len() == WIDTH)
        .collect();
    if active.len() < 8 {
        return false;
    }
    let mut levels: Vec<_> = active.iter().map(|f| f.0).collect();
    let mut crossings: Vec<_> = active.iter().map(|f| f.1).collect();
    levels.sort_unstable_by(f64::total_cmp);
    crossings.sort_unstable_by(f64::total_cmp);
    let (lo, hi) = (active.len() / 8, 7 * active.len() / 8);
    let modulation = levels[hi] / levels[lo];
    let variation = crossings[hi] - crossings[lo];
    if modulation < 1.45 && variation < 0.13 {
        return false;
    }
    // Steady noise: no periodic frame and even power in every 100 ms.
    if modulation < 1.8 && variation < 0.13 && frames.len() >= 25 {
        let mut selected = active.iter().step_by(active.len().div_ceil(96));
        if !selected.any(|f| periodic(f.2)) {
            let (groups, _) = frames.as_chunks::<5>();
            let powers = groups
                .iter()
                .map(|group| group.iter().map(|f| f.0 * f.0).sum::<f64>());
            let (low, high) = powers.fold((f64::INFINITY, 0.0_f64), |(lo, hi), p| {
                (lo.min(p), hi.max(p))
            });
            if low > 0.0 && high <= 1.4 * 1.4 * low {
                return false;
            }
        }
    }
    true
}

fn periodic(frame: &[f64]) -> bool {
    let (groups, _) = frame.as_chunks::<4>();
    let mut down: Vec<_> = groups
        .iter()
        .map(|group| group.iter().sum::<f64>() / 4.0)
        .collect();
    let mean = down.iter().sum::<f64>() / down.len() as f64;
    down.iter_mut().for_each(|v| *v -= mean);
    (10..51.min(down.len() / 2)).any(|lag| {
        let pairs = down.iter().zip(&down[lag..]);
        let (left, right, dot) = pairs.fold((0.0, 0.0, 0.0), |(a, b, d), (x, y)| {
            (a + x * x, b + y * y, d + x * y)
        });
        dot > 0.68 * f64::sqrt(left * right)
    })
}
const CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut index = 0;
    while index < 256 {
        let mut value = (index as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            value = if value >> 31 != 0 {
                (value << 1) ^ 0x04c11db7
            } else {
                value << 1
            };
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
};

// Single, complete, ordered Ogg Opus logical stream. No chained streams,
// foreign codecs, dangling continuation packets or trailing data.
pub(super) async fn check_ogg(mut data: &[u8]) -> Result<(), Failure> {
    let mut sequence = 0u32;
    let mut serial = None;
    let mut pending = false;
    let mut packets = 0usize;
    let mut packet_size = 0usize;
    let mut tags = Vec::new();
    let mut since_yield = 0;
    while !data.is_empty() {
        let header = data.get(..27).ok_or(Failure::Invalid)?;
        let flags = header[5];
        if &header[..5] != b"OggS\0"
            || flags & !7 != 0
            || (flags & 2 != 0) != (sequence == 0)
            || (flags & 1 != 0) != pending
            || header[18..22] != sequence.to_le_bytes()
        {
            return Err(Failure::Invalid);
        }
        let page_serial = &header[14..18];
        if serial.get_or_insert(page_serial) != &page_serial {
            return Err(Failure::Invalid);
        }
        let start = 27 + header[26] as usize;
        let laces = data.get(27..start).ok_or(Failure::Invalid)?;
        if laces.is_empty() {
            return Err(Failure::Invalid);
        }
        let end = start + laces.iter().map(|&n| n as usize).sum::<usize>();
        let page = data.get(..end).ok_or(Failure::Invalid)?;
        let mut crc = 0u32;
        for (index, &byte) in page.iter().enumerate() {
            let byte = if (22..26).contains(&index) { 0 } else { byte };
            crc = (crc << 8) ^ CRC_TABLE[((crc >> 24) as u8 ^ byte) as usize];
        }
        if header[22..26] != crc.to_le_bytes() {
            return Err(Failure::Invalid);
        }
        let payload = &page[start..];
        if sequence == 0
            && (laces != [19]
                || !payload.starts_with(b"OpusHead\x01")
                || !matches!(payload[9], 1 | 2)
                || payload[18] != 0
                || header[6..14] != [0; 8])
        {
            return Err(Failure::Invalid);
        }
        if sequence == 1 && !payload.starts_with(b"OpusTags") {
            return Err(Failure::Invalid);
        }
        let mut pos = 0;
        for &lace in laces {
            let next = pos + usize::from(lace);
            packet_size += usize::from(lace);
            if packets == 1 {
                if packet_size > 64 * 1024 {
                    return Err(Failure::Invalid);
                }
                tags.extend_from_slice(&payload[pos..next]);
            }
            if lace < 255 {
                if packet_size == 0 || (packets == 1 && !valid_tags(&tags)) {
                    return Err(Failure::Invalid);
                }
                packets += 1;
                packet_size = 0;
            }
            pos = next;
        }
        pending = laces.last() == Some(&255);
        if flags & 4 != 0 || end == data.len() {
            return if end == data.len() && !pending && packets > 2 {
                Ok(())
            } else {
                Err(Failure::Invalid)
            };
        }
        data = &data[end..];
        sequence = sequence.checked_add(1).ok_or(Failure::Invalid)?;
        since_yield += end;
        if since_yield >= 65536 {
            tokio::task::yield_now().await;
            since_yield = 0;
        }
    }
    Err(Failure::Invalid)
}

fn valid_tags(packet: &[u8]) -> bool {
    fn length(data: &mut &[u8]) -> Option<usize> {
        let (value, rest) = data.split_at_checked(4)?;
        *data = rest;
        Some(u32::from_le_bytes(value.try_into().ok()?) as usize)
    }
    fn field(data: &mut &[u8]) -> Option<()> {
        let size = length(data)?;
        *data = data.get(size..)?;
        Some(())
    }
    let Some(mut data) = packet.strip_prefix(b"OpusTags") else {
        return false;
    };
    if field(&mut data).is_none() {
        return false;
    }
    let Some(count) = length(&mut data) else {
        return false;
    };
    count <= data.len() / 4 && (0..count).all(|_| field(&mut data).is_some())
}

struct DecoderChild {
    child: Option<Child>,
    slot: Arc<NoteSlots>,
}

impl Drop for DecoderChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            let _ = child.start_kill();
            let slot = self.slot.clone();
            tokio::spawn(async move {
                let _slot = slot;
                let _ = child.wait().await;
            });
        }
    }
}

// Two streaming passes keep memory independent of decoded duration. Validate
// the complete media before inference. Fixed fd-only demux/decode commands
// never receive a path, URL, grant, argument or environment from the caller.
pub(super) async fn decode(
    ogg: &[u8],
    grant: &AudioGrant,
    lifetime: &tokio::sync::watch::Receiver<()>,
    slot: &Arc<NoteSlots>,
    note: &mut Note,
) -> Result<(), Failure> {
    for validate_only in [true, false] {
        grant.check()?;
        let mut command = Command::new("/usr/bin/prlimit");
        command.env_clear().env("LC_ALL", "C").args([
            "--core=0",
            "--nofile=32",
            "--as=805306368",
            "--cpu=300",
            "--fsize=0",
            "--",
            "/usr/bin/ffmpeg",
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-max_error_rate",
            "0",
            "-max_alloc",
            "67108864",
            "-filter_threads",
            "1",
            "-threads",
            "1",
            "-protocol_whitelist",
            "pipe",
            "-format_whitelist",
            "ogg",
            "-codec_whitelist",
            "opus,libopus",
            "-err_detect",
            "explode",
            "-f",
            "ogg",
            "-i",
            "pipe:0",
            "-map",
            "0:a:0",
            "-vn",
            "-sn",
            "-dn",
            "-threads",
            "1",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-c:a",
            "pcm_s16le",
            "-f",
            if validate_only { "null" } else { "s16le" },
            "pipe:1",
        ]);
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| Failure::Unavailable)?;
        let mut owned = DecoderChild {
            child: Some(child),
            slot: slot.clone(),
        };
        let child = owned.child.as_mut().ok_or(Failure::Unavailable)?;
        let mut input = child.stdin.take().ok_or(Failure::Unavailable)?;
        let mut output = child.stdout.take().ok_or(Failure::Unavailable)?;
        let feed = async move {
            input.write_all(ogg).await.map_err(|_| Failure::Invalid)?;
            input.shutdown().await.map_err(|_| Failure::Invalid)
        };
        let consume = async {
            let mut window = vec![0; WINDOW + LOOKAHEAD];
            let mut filled = 0;
            let mut seen = false;
            loop {
                let n = output
                    .read(&mut window[filled..])
                    .await
                    .map_err(|_| Failure::Unavailable)?;
                if n == 0 {
                    break;
                }
                if validate_only {
                    return Err(Failure::Invalid);
                }
                filled += n;
                seen = true;
                if filled == window.len() {
                    let end = cut(&window);
                    note.submit(&window[..end], grant, lifetime).await?;
                    window.copy_within(end.., 0);
                    filled -= end;
                }
            }
            if !validate_only && !seen {
                return Err(Failure::Invalid);
            }
            if filled > WINDOW {
                let end = cut(&window[..filled]);
                note.submit(&window[..end], grant, lifetime).await?;
                note.submit(&window[end..filled], grant, lifetime).await?;
            } else if filled != 0 {
                note.submit(&window[..filled], grant, lifetime).await?;
            }
            Ok(())
        };
        let processing = tokio::try_join!(feed, consume);
        if processing.is_err() {
            let _ = child.kill().await;
        }
        let status = child.wait().await.map_err(|_| Failure::Unavailable)?;
        processing?;
        if !status.success() {
            tracing::warn!("audio rejected: decoder");
            return Err(Failure::Invalid);
        }
    }
    Ok(())
}
