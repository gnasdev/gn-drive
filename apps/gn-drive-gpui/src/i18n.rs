//! The window's two languages. The English sentence is the key, so a missing
//! translation shows English and the test below names it.

use std::collections::HashMap;
use std::fmt::{Display, Write};
use std::sync::LazyLock;

use crate::prefs;
use crate::vi::VI;

static TABLE: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| VI.iter().copied().collect());

/// `english` in the current language.
pub(crate) fn t(english: &str) -> &str {
    if prefs::is_vi() {
        TABLE.get(english).copied().unwrap_or(english)
    } else {
        english
    }
}

/// [`t`], then each `{name}` replaced by its value. One pass, so a value that
/// contains braces is left alone.
pub(crate) fn tf(english: &str, values: &[(&str, &dyn Display)]) -> String {
    fill(t(english), values)
}

fn fill(template: &str, values: &[(&str, &dyn Display)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        let found = rest.find('}').and_then(|close| {
            let value = values.iter().find(|(name, _)| *name == &rest[1..close])?;
            Some((close, value.1))
        });
        match found {
            Some((close, value)) => {
                let _ = write!(out, "{value}");
                rest = &rest[close + 1..];
            }
            None => {
                out.push('{');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    //! The check: every sentence the window shows has a Vietnamese line.
    //!
    //! A literal that reads like text must sit in `t(..)` or `tf(..)`, or in a
    //! block between `// i18n:table` and `// i18n:end` whose entries the
    //! caller passes to `t`. Text nobody reads (dev socket, thread names,
    //! matching engine output) is marked `// i18n:off` at the end of the line,
    //! or on its own line until `// i18n:on`.

    use std::collections::{BTreeSet, HashSet};
    use std::path::Path;

    use super::*;

    /// The same in both languages: names, and layouts made of values.
    const SAME: &[&str] = &[
        // Fragments of engine sentences to look for, never shown.
        "is not a whole path",
        "a folder could not be read",
        "GN Drive",
        "English",
        "Tiếng Việt",
        "Google Drive",
        "Dropbox",
        "OneDrive",
        "Box",
        "Yandex",
        "Google Photos",
        "WebDAV",
        "FlowCanvas",
        "rclone {rclone}",
        "{version} · {rclone}",
        "KiB",
        "MiB",
        "GiB",
        "TiB",
    ];

    /// Titles of menus and items the shared `ns-ui` crate builds.
    const FROM_NS_UI: &[&str] = &[
        "About GN Drive",
        "Hide GN Drive",
        "Hide Others",
        "Show All",
        "Quit GN Drive",
        "Edit",
        "Undo",
        "Redo",
        "Cut",
        "Copy",
        "Paste",
        "Select All",
        "Window",
        "Minimize",
        "Zoom",
        "Close Window",
        "Choose the machine this window works on",
        "Add Machine…",
        "Forget {machine}",
        "Add Machine",
        "SSH alias or user@host",
        "Uses your own SSH setup: config, keys, agent and known hosts. {tool} must already be installed there. Nothing is installed or copied.",
        "Connect",
    ];

    /// Files with no text for the reader: the table, the demo data, benches.
    const SKIPPED: &[&str] = &["vi.rs", "i18n.rs", "mock.rs", "bench.rs", "perf.rs"];

    struct Literal {
        line: usize,
        text: String,
        /// Written as the argument of `t(` or `tf(`.
        called: bool,
        table: bool,
        off: bool,
    }

    /// The source with its test modules blanked, line numbers kept. rustfmt
    /// closes a top-level module with a `}` in the first column.
    fn production(source: &str) -> String {
        let mut out = String::with_capacity(source.len());
        let mut lines = source.lines().peekable();
        let mut in_tests = false;
        while let Some(line) = lines.next() {
            let attribute = line.starts_with("#[cfg(test)]") || line.starts_with("#[cfg(all(test");
            in_tests |= attribute
                && lines
                    .peek()
                    .is_some_and(|next| next.starts_with("mod ") && next.ends_with('{'));
            if !in_tests {
                out.push_str(line);
            }
            out.push('\n');
            in_tests &= line != "}";
        }
        out
    }

    /// String literals as written, escapes kept, `\` line breaks joined.
    fn literals(source: &str) -> Vec<Literal> {
        let chars: Vec<char> = source.chars().collect();
        let mut out = Vec::new();
        let (mut at, mut line) = (0, 1);
        let (mut table, mut off) = (false, false);
        let starts = |at: usize, text: &str| {
            text.chars()
                .enumerate()
                .all(|(i, c)| chars.get(at + i) == Some(&c))
        };
        while at < chars.len() {
            match chars[at] {
                '\n' => {
                    line += 1;
                    at += 1;
                }
                '/' if starts(at, "//") => {
                    let end = (at..chars.len())
                        .find(|&i| chars[i] == '\n')
                        .unwrap_or(chars.len());
                    let comment: String = chars[at..end].iter().collect();
                    let alone = chars[..at]
                        .iter()
                        .rev()
                        .take_while(|&&c| c != '\n')
                        .all(|c| c.is_whitespace());
                    if comment.starts_with("// i18n:table") {
                        table = true;
                    } else if comment.starts_with("// i18n:end") {
                        table = false;
                    } else if comment.starts_with("// i18n:on") {
                        off = false;
                    } else if comment.starts_with("// i18n:off") {
                        if alone {
                            off = true;
                        } else {
                            for literal in out.iter_mut().rev() {
                                let literal: &mut Literal = literal;
                                if literal.line != line {
                                    break;
                                }
                                literal.off = true;
                            }
                        }
                    }
                    at = end;
                }
                // A character literal, so '"' does not open a string.
                '\'' if chars.get(at + 1) == Some(&'\\') => {
                    at += 3;
                    while chars.get(at).is_some_and(|&c| c != '\'') {
                        at += 1;
                    }
                    at += 1;
                }
                '\'' if chars.get(at + 2) == Some(&'\'') => at += 3,
                '"' => {
                    let before: String = chars[..at]
                        .iter()
                        .rev()
                        .skip_while(|c| c.is_whitespace())
                        .take(4)
                        .collect();
                    let mut chars_before = before.chars();
                    let called = chars_before.next() == Some('(') && {
                        let rest: String = chars_before.collect();
                        let name: String = rest
                            .chars()
                            .take_while(|c| c.is_alphanumeric() || *c == '_')
                            .collect();
                        name == "t" || name == "ft"
                    };
                    let (start, mut text) = (line, String::new());
                    at += 1;
                    while at < chars.len() && chars[at] != '"' {
                        if chars[at] == '\\' && chars.get(at + 1) == Some(&'\n') {
                            line += 1;
                            at += 2;
                            while chars.get(at).is_some_and(|c| c.is_whitespace()) {
                                at += 1;
                            }
                            continue;
                        }
                        if chars[at] == '\\' {
                            text.push('\\');
                            at += 1;
                        }
                        if chars[at] == '\n' {
                            line += 1;
                        }
                        text.push(chars[at]);
                        at += 1;
                    }
                    at += 1;
                    out.push(Literal {
                        line: start,
                        text,
                        called,
                        table,
                        off,
                    });
                }
                _ => at += 1,
            }
        }
        out
    }

    /// Two letters in a row, and either several words or a capitalised one.
    fn reads_like_text(text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let word = chars
            .windows(2)
            .any(|w| w[0].is_alphabetic() && w[1].is_alphabetic());
        let capitalised = chars.len() > 1 && chars[0].is_uppercase() && chars[1].is_lowercase();
        word && (text.trim().contains(' ') || capitalised)
    }

    /// The table stores what the compiler sees; sources are read as written.
    fn unescape(text: &str) -> String {
        text.replace("\\\"", "\"").replace("\\n", "\n")
    }

    fn sources() -> Vec<(String, String)> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut out = Vec::new();
        for dir in [root.clone(), root.join("engine")] {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let name = path.strip_prefix(&root).unwrap().display().to_string();
                if name.ends_with(".rs") && !SKIPPED.contains(&name.as_str()) {
                    out.push((name, std::fs::read_to_string(&path).unwrap()));
                }
            }
        }
        out
    }

    fn untranslated(name: &str, source: &str) -> Vec<String> {
        literals(&production(source))
            .into_iter()
            .filter(|l| !l.off)
            .filter_map(|l| {
                let text = unescape(&l.text);
                if SAME.contains(&text.as_str()) {
                    return None;
                }
                let listed = TABLE.contains_key(text.as_str());
                let problem = if (l.called || l.table) && !listed {
                    // Lower-case table values such as ids are not text.
                    if l.table && !l.called && !reads_like_text(&text) {
                        return None;
                    }
                    "has no Vietnamese"
                } else if !l.called && !l.table && reads_like_text(&text) {
                    "is not passed to t()"
                } else {
                    return None;
                };
                Some(format!("{name}:{}: {text:?} {problem}", l.line))
            })
            .collect()
    }

    #[test]
    fn every_string_in_the_window_has_a_translation() {
        let missing: Vec<String> = sources()
            .iter()
            .flat_map(|(name, source)| untranslated(name, source))
            .collect();
        assert!(missing.is_empty(), "\n{}", missing.join("\n"));
    }

    #[test]
    fn the_check_notices_a_bare_or_unknown_string() {
        let source = "fn a() { label(\"Brand new words\"); t(\"Also new\"); }\n";
        assert_eq!(untranslated("x.rs", source).len(), 2);
        let fine = "fn a() { t(\"Save\"); id(\"save-button\"); }\n";
        assert!(untranslated("x.rs", fine).is_empty());
    }

    #[test]
    fn text_after_a_test_module_is_still_checked() {
        let source = "#[cfg(test)]\nmod early {\n    fn a() { x(\"Only in a test\"); }\n}\nfn b() { label(\"Brand new words\"); }\n";
        let missing = untranslated("x.rs", source);
        assert_eq!(missing.len(), 1, "{missing:?}");
        assert!(missing[0].starts_with("x.rs:5:"), "{missing:?}");
    }

    #[test]
    fn the_table_has_no_repeats_or_leftovers_and_keeps_the_placeholders() {
        let mut used: HashSet<String> = FROM_NS_UI.iter().map(|s| s.to_string()).collect();
        for (_, source) in sources() {
            used.extend(
                literals(&production(&source))
                    .iter()
                    .map(|l| unescape(&l.text)),
            );
        }
        let holes = |text: &str| -> BTreeSet<String> {
            text.split('{')
                .skip(1)
                .filter_map(|part| part.split_once('}').map(|(name, _)| name.to_string()))
                .collect()
        };
        let mut seen = HashSet::new();
        for (english, vietnamese) in VI {
            assert!(seen.insert(english), "listed twice: {english:?}");
            assert!(used.contains(*english), "no longer used: {english:?}");
            assert!(!vietnamese.trim().is_empty(), "empty: {english:?}");
            assert_eq!(holes(english), holes(vietnamese), "{english:?}");
        }
    }

    #[test]
    fn values_fill_the_sentence_once() {
        assert_eq!(
            fill("{a} and {b}", &[("a", &"{b}"), ("b", &2)]),
            "{b} and 2"
        );
        assert_eq!(fill("keep {} and {x}", &[]), "keep {} and {x}");
    }
}
