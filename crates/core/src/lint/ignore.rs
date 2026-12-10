//! The `[lint.ignore]` path patterns, compiled into matchers that answer for every pattern text.
//!
//! A pattern is matched against the path within its repository: `*` and `?` stay in one directory, `**` spans any
//! number. `compile` is total: any text yields a [`PathGlob`] or a [`GlobError`], never a panic.

use std::fmt::Write as _;

use fancy_regex::{Regex, RegexBuilder};

/// A compiled `[lint.ignore]` path pattern.
#[derive(Debug)]
pub struct PathGlob(Regex);

/// Why a pattern does not compile.
#[derive(Debug, thiserror::Error)]
pub enum GlobError {
    #[error("bad character range {low}-{high}")]
    Range { low: char, high: char },
    #[error("{0}")]
    Engine(String),
}

/// Compiles a pattern into a matcher, or answers why it cannot.
pub fn compile(pattern: &str) -> Result<PathGlob, GlobError> {
    let segments: Vec<&str> = pattern.split('/').collect();
    let only = segments.len() == 1;
    let mut parts = String::new();
    for (k, segment) in segments.iter().enumerate() {
        if *segment == "**" {
            parts.push_str(match (k, only) {
                (0, true) => ".*",
                (0, false) => "(?:.*/)?",
                _ => "(?:/.*)?",
            });
            continue;
        }
        if k > 0 && !(k == 1 && segments[0] == "**") {
            parts.push('/');
        }
        translate_segment(segment, &mut parts)?;
    }
    let text = format!("\\A(?s:{parts})\\z");
    RegexBuilder::new(&text)
        .delegate_size_limit(usize::MAX)
        .build()
        .map(PathGlob)
        .map_err(|error| GlobError::Engine(error.to_string()))
}

impl PathGlob {
    /// Whether the pattern matches the path within its repository; an engine error is no match.
    pub fn matches(&self, relative: &str) -> bool {
        self.0.is_match(relative).unwrap_or(false)
    }
}

fn literal(out: &mut String, c: char) {
    let _ = write!(out, "\\x{{{:x}}}", c as u32);
}

fn translate_segment(segment: &str, out: &mut String) -> Result<(), GlobError> {
    let chars: Vec<char> = segment.chars().collect();
    let mut b = 0;
    while b < chars.len() {
        match chars[b] {
            '*' => out.push_str("[^/]*"),
            '?' => out.push_str("[^/]"),
            '[' => {
                if let Some((end, class)) = class_at(&chars, b)? {
                    out.push_str(&class);
                    b = end + 1;
                    continue;
                }
                literal(out, '[');
            }
            c => literal(out, c),
        }
        b += 1;
    }
    Ok(())
}

/// The class opened at `b`, with the index of its closing `]`; `None` when it never closes.
fn class_at(chars: &[char], b: usize) -> Result<Option<(usize, String)>, GlobError> {
    let mut i = b + 1;
    if chars.get(i) == Some(&'!') {
        i += 1;
    }
    if chars.get(i) == Some(&']') {
        i += 1;
    }
    let Some(offset) = chars
        .get(i..)
        .and_then(|rest| rest.iter().position(|&c| c == ']'))
    else {
        return Ok(None);
    };
    let end = i + offset;
    let mut body = &chars[b + 1..end];
    let negated = body.first() == Some(&'!');
    if negated {
        body = &body[1..];
    }
    let mut class = String::from("[");
    if negated {
        class.push('^');
    }
    let mut j = 0;
    while j < body.len() {
        let x = body[j];
        match (body.get(j + 1), body.get(j + 2)) {
            (Some('-'), Some(&y)) => {
                if y < x {
                    return Err(GlobError::Range { low: x, high: y });
                }
                literal(&mut class, x);
                class.push('-');
                literal(&mut class, y);
                j += 3;
            }
            (Some('-'), None) => {
                literal(&mut class, x);
                literal(&mut class, '-');
                j += 2;
            }
            _ => {
                literal(&mut class, x);
                j += 1;
            }
        }
    }
    class.push(']');
    Ok(Some((end, class)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glob(pattern: &str) -> PathGlob {
        compile(pattern).unwrap_or_else(|error| panic!("{pattern}: {error}"))
    }

    fn check(pattern: &str, matching: &[&str], not_matching: &[&str]) {
        let g = glob(pattern);
        for m in matching {
            assert!(g.matches(m), "{pattern} should match {m}");
        }
        for m in not_matching {
            assert!(!g.matches(m), "{pattern} should not match {m}");
        }
    }

    #[test]
    fn the_glob_table_rows_hold() {
        check("results/*", &["results/a.md"], &["results/a/b.md"]);
        check("results/**", &["results", "results/a/b.md"], &["resultsx"]);
        check("**/a.md", &["a.md", "x/y/a.md"], &["xa.md"]);
        check("a/**/b", &["a/b", "a/x/y/b"], &["ab"]);
        check("a[!x]b", &["a/b", "ayb"], &["axb"]);
        assert!(matches!(
            compile("[z-a]"),
            Err(GlobError::Range {
                low: 'z',
                high: 'a'
            })
        ));
    }

    #[test]
    fn the_edge_patterns_hold() {
        check("**", &[".", "x/y"], &[]);
        check("a?c", &["abc"], &["a/c"]);
        check("a[b", &["a[b"], &["ab"]);
        check("[]a]", &["]", "a"], &["b"]);
        check("[^a]", &["^", "a"], &["b"]);
        check("[a-]", &["-", "a"], &["b"]);
        check("a.b", &["a.b"], &["axb"]);
        check("a\\b", &["a\\b"], &["ab"]);
    }

    #[test]
    fn every_short_pattern_answers_without_panicking() {
        let alphabet = [
            "[", "]", "!", "^", "-", "*", "?", "/", "\\", ".", "a", "z", "é",
        ];
        let mut patterns = vec![String::new()];
        let mut layer = vec![String::new()];
        for _ in 0..4 {
            layer = layer
                .iter()
                .flat_map(|p| alphabet.iter().map(move |c| format!("{p}{c}")))
                .collect();
            patterns.extend(layer.iter().cloned());
        }
        assert_eq!(patterns.len(), 30_941);
        for pattern in &patterns {
            match compile(pattern) {
                Ok(g) => {
                    let _ = g.matches("a/z");
                }
                Err(GlobError::Range { .. } | GlobError::Engine(_)) => {}
            }
        }
    }

    #[test]
    fn a_very_long_pattern_compiles_and_matches() {
        let g = glob(&"?".repeat(50_000));
        assert!(g.matches(&"x".repeat(50_000)));
        assert!(!g.matches(&"x".repeat(49_999)));
    }
}
