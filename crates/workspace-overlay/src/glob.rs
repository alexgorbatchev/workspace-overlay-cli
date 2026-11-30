//! Path globs with the doublestar semantics that configurations are written for.
//!
//! The matcher follows bmatcuk/doublestar v4 (MIT, copyright 2014 Bob Matcuk):
//! `*` and `?` stay within one component, a `**` component spans any number of
//! them, `dir/**` selects `dir` itself, and braces hold alternatives, which can
//! contain separators.
use crate::{Error, Result};
use std::{os::unix::ffi::OsStrExt, path::Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Malformed;

/// A validated glob for paths relative to a layer or for project names.
#[derive(Debug, Clone)]
pub struct Pattern {
    text: String,
}

impl Pattern {
    pub fn new(text: &str) -> Result<Self> {
        if !valid(text.as_bytes()) {
            return Err(Error::Invalid(format!("invalid glob {text:?}")));
        }
        Ok(Self { text: text.into() })
    }
    pub fn is_match(&self, path: &Path) -> bool {
        matched(self.text.as_bytes(), path.as_os_str().as_bytes(), true).unwrap_or(false)
    }
    /// Whether an existing entry is selected. `dir/**` selects `dir` only while
    /// it is a directory.
    pub(crate) fn selects(&self, path: &Path, directory: bool) -> bool {
        matched(self.text.as_bytes(), path.as_os_str().as_bytes(), directory).unwrap_or(false)
    }
    /// Whether the pattern could ever select `path` or something beneath it.
    /// Each component prefix is matched with the same engine; a prefix that
    /// cuts an alternative in half, and an escape, stay undecided.
    pub(crate) fn may_reach(&self, path: &Path) -> bool {
        if path == Path::new(".") || self.text.contains('\\') {
            return true;
        }
        let name = path.as_os_str().as_bytes();
        let mut glob = self.text.as_str();
        loop {
            if matched(glob.as_bytes(), name, true) != Ok(false) {
                return true;
            }
            match glob.rfind('/') {
                Some(0) => return true,
                Some(end) => glob = &glob[..end],
                None => return false,
            }
        }
    }
    /// Whether a directory can hold selected entries, so a source walk enters it.
    pub(crate) fn may_contain(&self, directory: &Path) -> bool {
        if directory == Path::new(".") || self.text.contains('\\') {
            return true;
        }
        let name = directory.as_os_str().as_bytes();
        let mut end = 0;
        while end < self.text.len() {
            let next = self.text[end..]
                .find('/')
                .map_or(self.text.len(), |at| end + at);
            let last = next == self.text.len();
            let spans = self.text[end..next] == *"**";
            if (!last || spans) && matched(&self.text.as_bytes()[..next], name, true) != Ok(false) {
                return true;
            }
            end = next + 1;
        }
        // A separator inside braces makes the component prefixes meaningless.
        self.text.contains('{') && self.text.contains('/')
    }
}

/// Decode one character; an invalid byte stands for itself, outside Unicode.
fn decode(bytes: &[u8]) -> (u32, usize) {
    let length = match bytes[0] {
        0..0x80 => return (u32::from(bytes[0]), 1),
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 0,
    };
    bytes
        .get(..length)
        .and_then(|part| std::str::from_utf8(part).ok())
        .and_then(|text| text.chars().next())
        .map_or((0x11_0000 + u32::from(bytes[0]), 1), |c| {
            (u32::from(c), c.len_utf8())
        })
}

const SEPARATOR: u32 = b'/' as u32;
const UNSET: u32 = 0x10_ffff;

#[derive(Clone, Copy, Default)]
struct Backtrack {
    double: Option<(usize, usize)>,
    single: Option<(usize, usize)>,
}

fn matched(pattern: &[u8], name: &[u8], directory: bool) -> std::result::Result<bool, Malformed> {
    resume(pattern, name, directory, Backtrack::default(), 0, 0)
}

fn resume(
    pattern: &[u8],
    name: &[u8],
    directory: bool,
    mut back: Backtrack,
    mut at: usize,
    mut pos: usize,
) -> std::result::Result<bool, Malformed> {
    let mut start = true;
    'scan: while pos < name.len() {
        if at < pattern.len() {
            match pattern[at] {
                b'*' => {
                    at += 1;
                    if pattern.get(at) == Some(&b'*') {
                        at += 1;
                        if start {
                            if at >= pattern.len() {
                                return Ok(true);
                            }
                            if pattern[at] == b'/' {
                                at += 1;
                                back = Backtrack {
                                    double: Some((at, pos)),
                                    single: None,
                                };
                                continue;
                            }
                        }
                    }
                    start = false;
                    back.single = Some((at, pos));
                    continue;
                }
                b'?' => {
                    start = false;
                    let (c, length) = decode(&name[pos..]);
                    if c != SEPARATOR {
                        at += 1;
                        pos += length;
                        continue;
                    }
                }
                b'[' => {
                    start = false;
                    let (c, length) = decode(&name[pos..]);
                    let (found, next) = class(pattern, at + 1, c)?;
                    at = next;
                    if found {
                        pos += length;
                        continue;
                    }
                }
                b'{' => {
                    let close = closing(&pattern[at + 1..]).ok_or(Malformed)? + at + 1;
                    let mut from = at + 1;
                    loop {
                        let comma = alternative(&pattern[from..close]).map(|i| i + from);
                        let to = comma.unwrap_or(close);
                        let expanded =
                            [&pattern[..at], &pattern[from..to], &pattern[close + 1..]].concat();
                        if resume(&expanded, name, directory, back, at, pos)? {
                            return Ok(true);
                        }
                        match comma {
                            Some(comma) => from = comma + 1,
                            None => return Ok(false),
                        }
                    }
                }
                byte => {
                    if byte == b'\\' {
                        at += 1;
                        if at >= pattern.len() {
                            return Err(Malformed);
                        }
                    }
                    let (want, width) = decode(&pattern[at..]);
                    let (c, length) = decode(&name[pos..]);
                    if want == c {
                        at += width;
                        pos += length;
                        start = want == SEPARATOR;
                        continue;
                    }
                }
            }
        }
        if let Some((resume_at, from)) = back.single {
            let (c, length) = decode(&name[from..]);
            if c != SEPARATOR {
                back.single = Some((resume_at, from + length));
                at = resume_at;
                pos = from + length;
                start = false;
                continue;
            }
        }
        if let Some((resume_at, from)) = back.double
            && let Some(separator) = name[from..].iter().position(|byte| *byte == b'/')
        {
            pos = from + separator + 1;
            back.double = Some((resume_at, pos));
            at = resume_at;
            start = true;
            continue 'scan;
        }
        return if valid(pattern) {
            Ok(false)
        } else {
            Err(Malformed)
        };
    }
    empty(&pattern[at..], directory)
}

/// Match one character class, returning the position after its bracket.
fn class(pattern: &[u8], mut at: usize, c: u32) -> std::result::Result<(bool, usize), Malformed> {
    let negate = matches!(pattern.get(at), Some(b'!' | b'^'));
    if negate {
        at += 1;
    }
    if matches!(pattern.get(at), None | Some(b']')) {
        return Err(Malformed);
    }
    let mut found = false;
    let mut last = UNSET;
    while *pattern.get(at).ok_or(Malformed)? != b']' {
        let (mut want, width) = decode(&pattern[at..]);
        at += width;
        if last < UNSET && want == u32::from(b'-') && !matches!(pattern.get(at), None | Some(b']'))
        {
            if pattern[at] == b'\\' {
                at += 1;
            }
            let (end, width) = decode(
                pattern
                    .get(at..)
                    .filter(|p| !p.is_empty())
                    .ok_or(Malformed)?,
            );
            at += width;
            found |= (last..=end).contains(&c);
            last = UNSET;
            continue;
        }
        if want == u32::from(b'\\') {
            let (escaped, width) = decode(
                pattern
                    .get(at..)
                    .filter(|p| !p.is_empty())
                    .ok_or(Malformed)?,
            );
            want = escaped;
            at += width;
        }
        found |= want == c;
        last = want;
    }
    Ok((found != negate, at + 1))
}

/// Whether the rest of a pattern accepts the end of a name.
fn empty(pattern: &[u8], directory: bool) -> std::result::Result<bool, Malformed> {
    match pattern {
        b"" | b"*" | b"**" | b"**/" => return Ok(true),
        b"/**" | b"/**/" => return Ok(directory),
        [b'{', rest @ ..] => {
            let close = closing(rest).ok_or(Malformed)?;
            let mut from = 0;
            loop {
                let comma = alternative(&rest[from..close]).map(|i| i + from);
                let to = comma.unwrap_or(close);
                if empty(&[&rest[from..to], &rest[close + 1..]].concat(), directory)? {
                    return Ok(true);
                }
                match comma {
                    Some(comma) => from = comma + 1,
                    None => return Ok(false),
                }
            }
        }
        _ => {}
    }
    if valid(pattern) {
        Ok(false)
    } else {
        Err(Malformed)
    }
}

/// Visit the bytes outside escapes and classes with the brace depth before each.
fn scan(text: &[u8], mut visit: impl FnMut(usize, u8) -> bool) -> Option<usize> {
    let mut at = 0;
    while at < text.len() {
        match text[at] {
            b'\\' => at += 1,
            b'[' => {
                at += 1;
                while at < text.len() && text[at] != b']' {
                    if text[at] == b'\\' {
                        at += 1;
                    }
                    at += 1;
                }
            }
            byte => {
                if visit(at, byte) {
                    return Some(at);
                }
            }
        }
        at += 1;
    }
    None
}

/// Find the brace closing an alternation whose opening brace precedes `text`.
fn closing(text: &[u8]) -> Option<usize> {
    let mut depth = 1;
    scan(text, |_, byte| {
        match byte {
            b'{' => depth += 1,
            b'}' => depth -= 1,
            _ => {}
        }
        depth == 0
    })
}

/// Find the comma ending the first alternative of `text`.
fn alternative(text: &[u8]) -> Option<usize> {
    let mut depth = 0;
    scan(text, |_, byte| {
        match byte {
            b'{' => depth += 1,
            b'}' => depth -= 1,
            b',' => return depth == 0,
            _ => {}
        }
        false
    })
}

fn valid(text: &[u8]) -> bool {
    let mut depth = 0usize;
    let mut at = 0;
    while at < text.len() {
        match text[at] {
            b'\\' => {
                at += 1;
                if at >= text.len() {
                    return false;
                }
            }
            b'[' => {
                at += 1;
                if matches!(text.get(at), Some(b'!' | b'^')) {
                    at += 1;
                }
                if matches!(text.get(at), None | Some(b']')) {
                    return false;
                }
                loop {
                    match text.get(at) {
                        None => return false,
                        Some(b']') => break,
                        Some(b'\\') => at += 2,
                        Some(_) => at += 1,
                    }
                }
            }
            b'{' => depth += 1,
            b'}' => match depth.checked_sub(1) {
                Some(less) => depth = less,
                None => return false,
            },
            _ => {}
        }
        at += 1;
    }
    depth == 0
}

#[cfg(test)]
#[path = "../tests/unit/glob.rs"]
mod tests;
