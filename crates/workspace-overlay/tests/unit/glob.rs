use super::{Pattern, matched, valid};
use std::path::Path;

/// Pattern, name, outcome (`E` for a malformed pattern) and validity, recorded
/// from doublestar v4.
const VECTORS: &str = include_str!("../data/glob.tsv");

#[test]
fn matches_and_validates_like_recorded_doublestar_decisions() {
    let mut count = 0;
    for line in VECTORS.lines() {
        let fields: Vec<_> = line.split('\t').collect();
        let [pattern, name, outcome, validity] = fields[..] else {
            panic!("malformed vector {line:?}");
        };
        // A configuration with a malformed pattern is refused. What its prefix
        // decides does not matter, but it must never match.
        let got = matched(pattern.as_bytes(), name.as_bytes(), true) == Ok(true);
        assert_eq!(got, outcome == "1", "{pattern:?} against {name:?}");
        assert_eq!(valid(pattern.as_bytes()), validity == "1", "{pattern:?}");
        count += 1;
    }
    assert!(count > 1000);
}

#[test]
fn directories_and_files_are_selected_by_what_their_pattern_can_hold() {
    let pattern = Pattern::new(".agents/**").unwrap();
    assert!(pattern.is_match(Path::new(".agents")));
    assert!(pattern.selects(Path::new(".agents"), true));
    // A file cannot hold what the pattern asks for.
    assert!(!pattern.selects(Path::new(".agents"), false));
    assert!(pattern.selects(Path::new(".agents/skills/x.md"), false));
    assert!(Pattern::new("**").unwrap().selects(Path::new("a"), false));
    let pattern = Pattern::new("{AGENTS.md,.agents/**}").unwrap();
    assert!(pattern.selects(Path::new("AGENTS.md"), false));
    assert!(pattern.selects(Path::new(".agents"), true));
    assert!(!pattern.selects(Path::new(".agents"), false));
    assert!(Pattern::new("[").is_err());
    assert!(Pattern::new("a{b").is_err());
}

#[test]
fn reach_and_containment_prune_only_what_can_never_match() {
    let reach = |glob: &str, path: &str| Pattern::new(glob).unwrap().may_reach(Path::new(path));
    for (glob, path, expected) in [
        ("**/*", "src", true),
        ("AGENTS.md", "AGENTS.md", true),
        ("AGENTS.md", "src", false),
        ("*.md", "src", false),
        ("*.md", "docs/a.md", false),
        ("docs/**/*.md", "docs", true),
        ("docs/**/*.md", "docs/a/b", true),
        ("docs/**/*.md", "src", false),
        (".agents/**", ".agents", true),
        (".agents/**", ".agents/skills/x", true),
        (".agents/**", "node_modules", false),
        // Half an alternative decides nothing.
        ("{AGENTS.md,.agents/**}", "src", true),
        ("a\\*", "src", true),
        ("AGENTS.md", ".", true),
    ] {
        assert_eq!(reach(glob, path), expected, "{glob} {path}");
    }
    let contain = |glob: &str, path: &str| Pattern::new(glob).unwrap().may_contain(Path::new(path));
    for (glob, path, expected) in [
        ("**/*", "a/b", true),
        ("*.md", "docs", false),
        ("docs/*.md", "docs", true),
        ("docs/*.md", "docs/a", false),
        ("docs/**", "docs/a", true),
        ("docs/**/x", "docs/a/b", true),
        ("docs/**/x", "src", false),
        ("{a,b/c}", "b", true),
        ("a\\*/b", "src", true),
        ("x", ".", true),
    ] {
        assert_eq!(contain(glob, path), expected, "{glob} {path}");
    }
}

#[test]
fn names_that_are_not_unicode_match_wildcards_but_no_literal() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let name = Path::new(OsStr::from_bytes(b"a\xff.md"));
    assert!(Pattern::new("*.md").unwrap().is_match(name));
    assert!(Pattern::new("a?.md").unwrap().is_match(name));
    assert!(!Pattern::new("aÿ.md").unwrap().is_match(name));
}
