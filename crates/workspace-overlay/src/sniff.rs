use cap_std::fs::{Dir, Metadata, MetadataExt, OpenOptions, OpenOptionsExt};
use lru::LruCache;
use parking_lot::Mutex;
use std::{
    fs::File,
    io,
    num::NonZeroUsize,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::Arc,
};

const FILE_LIMIT: usize = 64;
const SNIFF_LENGTH: usize = 512;
#[derive(PartialEq, Eq)]
struct Fingerprint {
    dev: u64,
    ino: u64,
    ctime: i64,
    nanos: i64,
    mode: u32,
    uid: u32,
    gid: u32,
}
impl From<&Metadata> for Fingerprint {
    fn from(info: &Metadata) -> Self {
        Self {
            dev: info.dev(),
            ino: info.ino(),
            ctime: info.ctime(),
            nanos: info.ctime_nsec(),
            mode: info.mode(),
            uid: info.uid(),
            gid: info.gid(),
        }
    }
}
struct Entry {
    fingerprint: Fingerprint,
    file: File,
}
pub(crate) struct Cache {
    files: Mutex<LruCache<(usize, PathBuf), Arc<Entry>>>,
}
impl Cache {
    pub(crate) fn new() -> Self {
        Self {
            files: Mutex::new(LruCache::new(
                NonZeroUsize::new(FILE_LIMIT).expect("positive descriptor limit"),
            )),
        }
    }
    pub(crate) fn clear(&self) {
        self.files.lock().clear();
    }
    pub(crate) fn read(
        &self,
        root: &Dir,
        layer: usize,
        path: &Path,
        info: &Metadata,
        bytes: &mut [u8],
        offset: u64,
    ) -> io::Result<usize> {
        let key = (layer, path.to_path_buf());
        let fingerprint = Fingerprint::from(info);
        let hit = self
            .files
            .lock()
            .get(&key)
            .filter(|entry| entry.fingerprint == fingerprint)
            .cloned();
        let entry = if let Some(hit) = hit {
            hit
        } else {
            // Opening outside the LRU lock keeps unrelated native reads concurrent.
            // Arc pins descriptors during eviction; only contents are read afresh.
            let mut options = OpenOptions::new();
            options.read(true).custom_flags(libc::O_NONBLOCK);
            let opened = Arc::new(Entry {
                fingerprint,
                file: root.open_with(path, &options)?.into_std(),
            });
            let mut files = self.files.lock();
            if let Some(hit) = files
                .get(&key)
                .filter(|entry| entry.fingerprint == opened.fingerprint)
            {
                hit.clone()
            } else {
                files.put(key.clone(), opened.clone());
                opened
            }
        };
        match entry.file.read_at(bytes, offset) {
            Ok(count) => Ok(count),
            Err(err) => {
                let mut files = self.files.lock();
                if files
                    .peek(&key)
                    .is_some_and(|current| Arc::ptr_eq(current, &entry))
                {
                    files.pop(&key);
                }
                Err(err)
            }
        }
    }
}

/// Signatures of the HTTP content sniffing table, with `None` for bytes that
/// any value satisfies. Their types are never text.
const SIGNATURES: &[&[Option<u8>]] = &[
    &bytes(*b"\0\0\x01\0"),
    &bytes(*b"\0\0\x02\0"),
    &bytes(*b"BM"),
    &bytes(*b"GIF87a"),
    &bytes(*b"GIF89a"),
    &container(*b"RIFF", *b"WEBPVP"),
    &bytes(*b"\x89PNG\r\n\x1a\n"),
    &bytes(*b"\xff\xd8\xff"),
    &container(*b"FORM", *b"AIFF"),
    &bytes(*b"ID3"),
    &bytes(*b"OggS\0"),
    &bytes(*b"MThd\0\0\0\x06"),
    &container(*b"RIFF", *b"AVI "),
    &container(*b"RIFF", *b"WAVE"),
    &bytes(*b"\x1a\x45\xdf\xa3"),
    &bytes(*b"\0\x01\0\0"),
    &bytes(*b"OTTO"),
    &bytes(*b"ttcf"),
    &bytes(*b"wOFF"),
    &bytes(*b"wOF2"),
    &bytes(*b"\x1f\x8b\x08"),
    &bytes(*b"PK\x03\x04"),
    &bytes(*b"Rar!\x1a\x07\0"),
    &bytes(*b"Rar!\x1a\x07\x01\0"),
    &bytes(*b"\0asm"),
];
const fn bytes<const N: usize>(text: [u8; N]) -> [Option<u8>; N] {
    let mut pattern = [None; N];
    let mut at = 0;
    while at < N {
        pattern[at] = Some(text[at]);
        at += 1;
    }
    pattern
}
/// A four-byte form type, four bytes of length, and the content type.
const fn container<const N: usize>(form: [u8; 4], content: [u8; N]) -> [Option<u8>; 14] {
    let mut pattern = [None; 14];
    let mut at = 0;
    while at < 4 {
        pattern[at] = Some(form[at]);
        at += 1;
    }
    at = 0;
    while at < N {
        pattern[at + 8] = Some(content[at]);
        at += 1;
    }
    pattern
}
fn signature(data: &[u8], pattern: &[Option<u8>]) -> bool {
    // Trailing wildcards pad the shorter container patterns.
    let length = pattern
        .iter()
        .rposition(Option::is_some)
        .map_or(0, |last| last + 1);
    data.len() >= length
        && pattern[..length]
            .iter()
            .zip(data)
            .all(|(want, byte)| want.is_none_or(|want| want == *byte))
}
fn mp4(data: &[u8]) -> bool {
    if data.len() < 12 || &data[4..8] != b"ftyp" {
        return false;
    }
    let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    // Bytes 12 to 15 hold the version of the major brand.
    data.len() >= size
        && size.is_multiple_of(4)
        && (8..size)
            .step_by(4)
            .any(|at| at != 12 && &data[at..at + 3] == b"mp4")
}
/// Embedded OpenType: an ignored header followed by its magic number.
fn embedded_font(data: &[u8]) -> bool {
    data.get(34..36) == Some(b"LP")
}

/// Whether the first 512 bytes do not look like text: the rules of HTTP content
/// sniffing, in their order, with every type outside `text/` counted as binary.
pub(crate) fn binary(bytes: &[u8]) -> bool {
    let bytes = &bytes[..bytes.len().min(SNIFF_LENGTH)];
    let space = |byte: &u8| matches!(byte, b'\t' | b'\n' | b'\x0c' | b'\r' | b' ');
    let content = &bytes[bytes.iter().take_while(|byte| space(byte)).count()..];
    let tags: [&[u8]; 17] = [
        b"<!DOCTYPE HTML",
        b"<HTML",
        b"<HEAD",
        b"<SCRIPT",
        b"<IFRAME",
        b"<H1",
        b"<DIV",
        b"<FONT",
        b"<TABLE",
        b"<A",
        b"<STYLE",
        b"<TITLE",
        b"<B",
        b"<BODY",
        b"<BR",
        b"<P",
        b"<!--",
    ];
    if content.starts_with(b"<?xml")
        || tags.iter().any(|tag| {
            content.len() > tag.len()
                && content[..tag.len()].eq_ignore_ascii_case(tag)
                && b" >".contains(&content[tag.len()])
        })
    {
        return false;
    }
    if bytes.starts_with(b"%PDF-") || bytes.starts_with(b"%!PS-Adobe-") {
        return true;
    }
    if bytes.len() >= 4
        && (bytes.starts_with(b"\xef\xbb\xbf")
            || bytes.starts_with(b"\xfe\xff")
            || bytes.starts_with(b"\xff\xfe"))
    {
        return false;
    }
    SIGNATURES.iter().any(|pattern| signature(bytes, pattern))
        || mp4(bytes)
        || embedded_font(bytes)
        || content
            .iter()
            .any(|b| matches!(*b, 0..=8 | 11 | 14..=26 | 28..=31))
}
