//! The compile of the pattern of a log probe, which keeps the meaning Python's `re` gives it.

use std::iter::Peekable;
use std::str::Chars;

use fancy_regex::Regex;

/// The compiled pattern of a log probe.
#[derive(Debug)]
pub struct LogPattern {
    regex: Regex,
}

impl LogPattern {
    /// Whether the pattern occurs anywhere in `text`. A search abandoned at its backtrack limit finds nothing.
    #[must_use]
    pub fn search(&self, text: &str) -> bool {
        self.regex.is_match(text).unwrap_or(false)
    }
}

/// Why the pattern of a log probe is refused.
#[derive(Debug, thiserror::Error)]
pub enum LogPatternError {
    /// One of the flags `a`, `L`, and `u`.
    #[error("the inline flag `{flag}` is not supported")]
    Flag {
        /// The refused flag.
        flag: char,
    },
    /// A global flag group that removes a flag or does not start the pattern.
    #[error("the global flags `{group}` must start the pattern and cannot remove a flag")]
    GlobalFlags {
        /// The refused group.
        group: String,
    },
    /// An escape Python does not define, or one cut short.
    #[error("bad escape `\\{letter}`")]
    Escape {
        /// The character after the backslash.
        letter: char,
    },
    /// A `(?` group Python does not define, or one cut short.
    #[error("unknown group `{group}`")]
    Group {
        /// The start of the refused group.
        group: String,
    },
    /// The translated pattern does not compile.
    #[error("the pattern does not compile: {message}")]
    Refused {
        /// The refusal of the regular expression engine.
        message: String,
    },
}

/// Compiles the target of a log probe, read as a pattern of Python's `re`.
///
/// # Errors
///
/// A [`LogPatternError`] when the pattern has no equivalent that keeps its meaning.
pub fn log_pattern(target: &str) -> Result<LogPattern, LogPatternError> {
    let translated = Translation::of(target)?;
    match Regex::new(&translated) {
        Ok(regex) => Ok(LogPattern { regex }),
        Err(refusal) => Err(LogPatternError::Refused {
            message: refusal.to_string(),
        }),
    }
}

/// The inline flags that change how the pattern itself is read.
#[derive(Clone, Copy, Default)]
struct Flags {
    multiline: bool,
    verbose: bool,
}

impl Flags {
    /// These flags after `letters`, those following a `-` removed.
    fn with(mut self, letters: &str) -> Self {
        let mut set = true;
        for letter in letters.chars() {
            match letter {
                '-' => set = false,
                'm' => self.multiline = set,
                'x' => self.verbose = set,
                _ => {}
            }
        }
        self
    }
}

/// One pass over a pattern, from Python's dialect to that of `fancy-regex`.
struct Translation<'a> {
    rest: Peekable<Chars<'a>>,
    out: String,
    flags: Flags,
    /// The flags to restore as each open group closes.
    outer: Vec<Flags>,
    /// Whether nothing but comments and global flags has been read.
    at_start: bool,
}

impl<'a> Translation<'a> {
    fn of(pattern: &'a str) -> Result<String, LogPatternError> {
        let mut translation = Translation {
            rest: pattern.chars().peekable(),
            out: String::with_capacity(pattern.len()),
            flags: Flags::default(),
            outer: Vec::new(),
            at_start: true,
        };
        while let Some(next) = translation.rest.next() {
            translation.token(next)?;
        }
        Ok(translation.out)
    }

    fn token(&mut self, next: char) -> Result<(), LogPatternError> {
        if self.flags.verbose && matches!(next, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c') {
            // `fancy-regex` reads a vertical tab and a form feed as literals.
            let skipped = matches!(next, '\x0b' | '\x0c');
            self.out.push(if skipped { ' ' } else { next });
            return Ok(());
        }
        if self.flags.verbose && next == '#' {
            return self.line_comment();
        }
        if next == '(' {
            return self.group();
        }
        self.at_start = false;
        match next {
            '\\' => self.escape()?,
            '[' => self.class()?,
            '{' => self.brace(),
            '$' if !self.flags.multiline => self.out.push_str(r"(?=\n?\z)"),
            ')' => {
                if let Some(flags) = self.outer.pop() {
                    self.flags = flags;
                }
                self.out.push(next);
            }
            _ => self.out.push(next),
        }
        Ok(())
    }

    /// Copies a `#` comment of verbose mode through the newline that ends it.
    fn line_comment(&mut self) -> Result<(), LogPatternError> {
        self.out.push('#');
        while let Some(next) = self.rest.next() {
            if next == '\\' {
                match self.rest.next() {
                    // The comment goes on past an escaped newline, which `fancy-regex` would end it at.
                    Some('\n') => {}
                    Some(escaped) => self.out.extend([next, escaped]),
                    None => return Err(LogPatternError::Escape { letter: next }),
                }
                continue;
            }
            self.out.push(next);
            if next == '\n' {
                break;
            }
        }
        Ok(())
    }

    /// Copies a `(?#` comment, whose `(?` is already written, through its first unescaped `)`.
    fn group_comment(&mut self) {
        while let Some(next) = self.rest.next() {
            self.out.push(next);
            match next {
                '\\' => self.out.extend(self.rest.next()),
                ')' => break,
                _ => {}
            }
        }
    }

    /// Reads what follows a `(`.
    fn group(&mut self) -> Result<(), LogPatternError> {
        if self.rest.next_if_eq(&'?').is_none() {
            self.open("(", self.flags);
            return Ok(());
        }
        let Some(kind) = self.rest.next() else {
            return Err(unknown_group("(?"));
        };
        match kind {
            ':' | '=' | '!' | '>' => self.open(&format!("(?{kind}"), self.flags),
            '#' => {
                self.out.push_str("(?#");
                self.group_comment();
            }
            '<' => match self.rest.next_if(|next| matches!(next, '=' | '!')) {
                Some(look) => self.open(&format!("(?<{look}"), self.flags),
                None => return Err(unknown_group("(?<")),
            },
            'P' => match self.rest.next() {
                Some('<') => self.open("(?P<", self.flags),
                Some('=') => self.named_backreference()?,
                _ => return Err(unknown_group("(?P")),
            },
            '(' => self.conditional()?,
            first if first.is_ascii_alphabetic() || first == '-' => self.flag_group(first)?,
            other => return Err(unknown_group(&format!("(?{other}"))),
        }
        Ok(())
    }

    /// Writes the opener of a group inside which `flags` are in effect.
    fn open(&mut self, opener: &str, flags: Flags) {
        self.at_start = false;
        self.out.push_str(opener);
        self.outer.push(self.flags);
        self.flags = flags;
    }

    /// Reads `group)` after `(?(`, the group by its name or its number.
    fn conditional(&mut self) -> Result<(), LogPatternError> {
        let mut condition = String::new();
        let closed = loop {
            match self.rest.next() {
                Some(')') => break true,
                Some(next) => condition.push(next),
                None => break false,
            }
        };
        let reference = if condition.chars().all(|next| next.is_ascii_digit()) {
            let number = condition.parse::<u32>().ok().filter(|number| *number > 0);
            number.map(|number| number.to_string())
        } else {
            // `fancy-regex` reads a bare name as an expression to match, not as a group.
            is_name(&condition).then(|| format!("<{condition}>"))
        };
        match reference {
            Some(reference) if closed => {
                // The `)` that ends the condition does not close the group. The empty lookahead keeps
                // `fancy-regex` from reading a conditional with empty branches as a test of the group.
                self.open(&format!("(?({reference})(?=)"), self.flags);
                Ok(())
            }
            _ => Err(unknown_group(&format!("(?({condition}"))),
        }
    }

    /// Reads `name)` after `(?P=`.
    fn named_backreference(&mut self) -> Result<(), LogPatternError> {
        self.at_start = false;
        let mut name = String::new();
        while let Some(next) = self.rest.next_if(|next| in_a_name(*next)) {
            name.push(next);
        }
        if !is_name(&name) || self.rest.next_if_eq(&')').is_none() {
            return Err(unknown_group(&format!("(?P={name}")));
        }
        self.out.push_str(&format!(r"\k<{name}>"));
        Ok(())
    }

    /// Reads a group of inline flags, global or scoped, whose first letter is `first`.
    fn flag_group(&mut self, first: char) -> Result<(), LogPatternError> {
        let mut letters = String::from(first);
        while let Some(next) = self
            .rest
            .next_if(|next| next.is_ascii_alphabetic() || *next == '-')
        {
            letters.push(next);
        }
        if !letters.chars().all(|letter| "aLuimsx-".contains(letter)) {
            return Err(unknown_group(&format!("(?{letters}")));
        }
        if let Some(flag) = letters.chars().find(|letter| "aLu".contains(*letter)) {
            return Err(LogPatternError::Flag { flag });
        }
        match self.rest.next() {
            Some(':') => self.open(&format!("(?{letters}:"), self.flags.with(&letters)),
            Some(')') => {
                let group = format!("(?{letters})");
                if !self.at_start || letters.contains('-') {
                    return Err(LogPatternError::GlobalFlags { group });
                }
                self.flags = self.flags.with(&letters);
                self.out.push_str(&group);
            }
            _ => return Err(unknown_group(&format!("(?{letters}"))),
        }
        Ok(())
    }

    /// Reads an escape outside a class.
    fn escape(&mut self) -> Result<(), LogPatternError> {
        match self.rest.next() {
            // `fancy-regex` reads these two as word boundaries.
            Some(literal @ ('<' | '>')) => self.out.push(literal),
            Some('Z') => self.out.push_str(r"\z"),
            Some(digit) if digit.is_ascii_digit() => self.numeric_escape(digit)?,
            Some(letter) if letter.is_ascii_alphabetic() => {
                let escape = self.letter_escape(letter, "AbBdDsSwWzafnrtvxuUN")?;
                self.out.push_str(&escape);
            }
            other => {
                self.out.push('\\');
                self.out.extend(other);
            }
        }
        Ok(())
    }

    /// Reads an escape outside a class that starts with a digit: as Python does, a character code after a `0` or
    /// as three octal digits, and otherwise a reference to a group of one or two digits.
    fn numeric_escape(&mut self, first: char) -> Result<(), LogPatternError> {
        if first == '0' {
            let code = self.octal_code(first)?;
            self.out.push_str(&code);
            return Ok(());
        }
        let mut number = String::from(first);
        if let Some(second) = self.rest.next_if(char::is_ascii_digit) {
            number.push(second);
            if is_octal(first)
                && is_octal(second)
                && let Some(third) = self.rest.next_if(|next| is_octal(*next))
            {
                number.push(third);
                self.out.push_str(&character_code(&number, first)?);
                return Ok(());
            }
        }
        // A digit that follows is a literal, which `fancy-regex` would read into the reference.
        if self.rest.peek().is_some_and(char::is_ascii_digit) {
            self.out.push_str(&format!(r"(?:\{number})"));
        } else {
            self.out.push('\\');
            self.out.push_str(&number);
        }
        Ok(())
    }

    /// The character whose code is `first` and up to two more octal digits.
    fn octal_code(&mut self, first: char) -> Result<String, LogPatternError> {
        let mut digits = String::from(first);
        while digits.len() < 3 {
            let Some(digit) = self.rest.next_if(|next| is_octal(*next)) else {
                break;
            };
            digits.push(digit);
        }
        character_code(&digits, first)
    }

    /// The escape of `letter`, one of `known`, with the digits of a character code.
    fn letter_escape(&mut self, letter: char, known: &str) -> Result<String, LogPatternError> {
        let refused = LogPatternError::Escape { letter };
        if !known.contains(letter) {
            return Err(refused);
        }
        let digits = match letter {
            'x' => 2,
            'u' => 4,
            'U' => 8,
            _ => 0,
        };
        let mut escape = format!("\\{letter}");
        for _ in 0..digits {
            match self.rest.next_if(char::is_ascii_hexdigit) {
                Some(digit) => escape.push(digit),
                None => return Err(refused),
            }
        }
        Ok(escape)
    }

    /// Reads a class after its `[`, by Python's grammar: members and ranges, none of them a set operation.
    fn class(&mut self) -> Result<(), LogPatternError> {
        self.out.push('[');
        if self.rest.next_if_eq(&'^').is_some() {
            self.out.push('^');
        }
        let mut first = true;
        while let Some(next) = self.rest.next() {
            if next == ']' && !first {
                self.out.push(']');
                break;
            }
            first = false;
            let member = self.member(next)?;
            self.out.push_str(&member);
            if self.rest.next_if_eq(&'-').is_some() {
                match self.rest.next() {
                    Some(']') => {
                        self.out.push_str(r"\-]");
                        break;
                    }
                    Some(end) => {
                        let end = self.member(end)?;
                        self.out.push('-');
                        self.out.push_str(&end);
                    }
                    None => self.out.push('-'),
                }
            }
        }
        Ok(())
    }

    /// One member of a class, written so that it stands for itself.
    fn member(&mut self, next: char) -> Result<String, LogPatternError> {
        Ok(match next {
            '\\' => match self.rest.next() {
                Some(letter) if letter.is_ascii_alphabetic() => {
                    self.letter_escape(letter, "bdDsSwWafnrtvxuUN")?
                }
                // A class holds no reference: every digit escape in it is a character code.
                Some(digit) if is_octal(digit) => self.octal_code(digit)?,
                Some(digit) if digit.is_ascii_digit() => {
                    return Err(LogPatternError::Escape { letter: digit });
                }
                other => std::iter::once('\\').chain(other).collect(),
            },
            '[' | ']' | '&' | '~' | '-' => format!("\\{next}"),
            _ => next.to_string(),
        })
    }

    /// Reads a `{`, which opens a quantifier only as `{m}`, `{m,}`, `{,n}`, `{m,n}`, or `{,}`.
    fn brace(&mut self) {
        let mut ahead = self.rest.clone();
        let mut body = String::new();
        let closed = loop {
            match ahead.next() {
                Some('}') => break true,
                Some(next) if next.is_ascii_digit() || (next == ',' && !body.contains(',')) => {
                    body.push(next);
                }
                _ => break false,
            }
        };
        if !closed || body.is_empty() {
            self.out.push_str(r"\{");
            return;
        }
        self.rest = ahead;
        self.out.push('{');
        if body.starts_with(',') {
            self.out.push('0');
        }
        self.out.push_str(&body);
        self.out.push('}');
    }
}

fn is_octal(digit: char) -> bool {
    digit.is_digit(8)
}

/// The escape of the character with the octal code `digits`, which Python bounds at `377`.
fn character_code(digits: &str, first: char) -> Result<String, LogPatternError> {
    match u8::from_str_radix(digits, 8) {
        Ok(code) => Ok(format!(r"\x{{{code:x}}}")),
        Err(_) => Err(LogPatternError::Escape { letter: first }),
    }
}

fn in_a_name(next: char) -> bool {
    next == '_' || next.is_alphanumeric()
}

fn is_name(name: &str) -> bool {
    name.starts_with(|first: char| !first.is_numeric()) && name.chars().all(in_a_name)
}

fn unknown_group(group: &str) -> LogPatternError {
    LogPatternError::Group {
        group: group.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{LogPatternError, log_pattern};

    #[track_caller]
    fn assert_search(pattern: &str, found: &[&str], missed: &[&str]) {
        let compiled = log_pattern(pattern).unwrap_or_else(|error| panic!("{pattern:?}: {error}"));
        for text in found {
            assert!(compiled.search(text), "{pattern:?} should find in {text:?}");
        }
        for text in missed {
            assert!(!compiled.search(text), "{pattern:?} should miss {text:?}");
        }
    }

    #[track_caller]
    fn refusal(pattern: &str) -> LogPatternError {
        let error = log_pattern(pattern).expect_err(pattern);
        assert!(!error.to_string().is_empty(), "{pattern:?}");
        error
    }

    #[test]
    fn dollar_also_matches_before_a_final_newline() {
        assert_search(
            "ready$",
            &["ready", "ready\n"],
            &["ready\nmore", "ready\n\n"],
        );
        assert_search("(?m)ready$", &["ready\nmore"], &["readymore"]);
        assert_search(r"a\$", &["a$b"], &["a"]);
        assert_search("[$]", &["$"], &["a"]);
    }

    #[test]
    fn end_of_text_escapes_match_only_at_the_end() {
        assert_search(r"done\Z", &["done", "all done"], &["done\n", "done more"]);
        assert_search(r"done\z", &["done"], &["done\n"]);
    }

    #[test]
    fn multiline_is_followed_into_and_out_of_scoped_groups() {
        assert_search("(?m:a$)", &["a\nb"], &[]);
        assert_search("(?m:x)a$", &["xa\n"], &["xa\nb"]);
        assert_search("(?m:(?-m:a$))", &["a\n"], &["a\nb"]);
        assert_search("(?m)(?-m:a$)", &["a\n"], &["a\nb"]);
        assert_search("(?m)(?:a$)", &["a\nb"], &[]);
        assert_search("(?i)(?m)a$", &["A\nb"], &[]);
        assert_search("(?#c)(?m)a$", &["a\nb"], &[]);
        assert_search("(?x) # c\n (?m)a$", &["a\nb"], &[]);
        assert_search("(a)(?(1)b|c)$", &["ab\n"], &["ab\nmore"]);
    }

    #[test]
    fn named_backreferences_and_open_minimums_are_respelled() {
        assert_search("(?P<w>a)(?P=w)", &["aa"], &["a"]);
        assert_search("a{,2}b", &["b", "aab"], &["a"]);
        assert_search("^a{,2}b", &["aab"], &["aaab"]);
        assert_search("^a{,}b$", &["b", "aaaab"], &["a{,}b"]);
        assert_search("^a{2}b{1,}c{1,2}$", &["aabbbcc"], &["abc"]);
    }

    #[test]
    fn a_brace_that_starts_no_quantifier_is_literal() {
        for literal in ["a{x", "a{", "a{}", "a{1", "a{1,2,3}", "a{ 2}", "a{-1}"] {
            assert_search(literal, &[literal], &["a"]);
        }
        assert_search(r"a\b{start}", &["a{start}"], &["a"]);
    }

    #[test]
    fn class_members_are_literals() {
        assert_search("[[]", &["["], &["a"]);
        assert_search("[a&&b]", &["&", "a", "b"], &["c"]);
        assert_search("[a~~b]", &["~"], &["c"]);
        assert_search("^[+--]$", &["+", ",", "-"], &["."]);
        assert_search("^[a-c-e]$", &["b", "-", "e"], &["d"]);
        assert_search("^[a-]$", &["a", "-"], &["b"]);
        assert_search("^[]a]$", &["]", "a"], &["b"]);
        assert_search("^[^]a]$", &["b"], &["]", "a"]);
        assert_search("^[[:alpha:]]$", &[":]", "a]"], &["b"]);
        assert_search(r"^[\]\[\x41-\x43]$", &["]", "[", "B"], &["D"]);
        assert_search("^[{,2}$]$", &["{", "$", ","], &["0"]);
    }

    #[test]
    fn the_unchanged_constructs_keep_their_meaning() {
        assert_search("(?i)READY", &["ready"], &["read"]);
        assert_search("(?s)a.b", &["a\nb"], &["ab"]);
        assert_search(r"\d", &["\u{663}"], &["x"]);
        assert_search(r"^\w\s\b", &["\u{e9} x"], &["- x"]);
        assert_search("port", &["the port is open"], &["pot"]);
        for pattern in [r"(a)\1", "(?=x)", "(?!x)", "(?<=a)b", "(?<!a)b", "(?>a)"] {
            assert!(log_pattern(pattern).is_ok(), "{pattern:?}");
        }
    }

    #[test]
    fn comments_open_no_class_and_set_no_flag() {
        assert_search("(?#[)a$", &["a\n"], &["a\nb"]);
        assert_search(r"(?#\)[)a$", &["a\n"], &["a\nb"]);
        assert_search("(?x)a$ # (?u) [", &["a\n"], &["a\nb"]);
        assert_search("(?x)# [\na$", &["a\n"], &["a\nb"]);
        assert_search("(?x:a # [\n)$", &["a\n"], &["a\nb"]);
        assert_search("a#$", &["a#\n"], &["a"]);
    }

    #[test]
    fn verbose_mode_skips_every_whitespace_python_skips() {
        for space in [' ', '\t', '\n', '\r', '\x0b', '\x0c'] {
            assert_search(&format!("(?x)a{space}b"), &["ab"], &[&format!("a{space}b")]);
            assert_search(&format!("(?x)^a{space}{{2}}$"), &["aa"], &["a"]);
            assert_search(&format!("(?x)^[{space}]$"), &[&space.to_string()], &["a"]);
        }
        assert_search("a\x0bb", &["a\x0bb"], &["ab"]);
    }

    #[test]
    fn a_verbose_comment_goes_on_past_an_escaped_newline() {
        assert_search("(?x)^a#\\\nb", &["a", "ac"], &["b"]);
        assert_search("(?x)^a#\\\nb\nc$", &["ac"], &["abc"]);
        assert_search("(?x)^a#\\\\\nb$", &["ab"], &["a"]);
        let error = refusal("(?x)a#\\");
        assert!(matches!(error, LogPatternError::Escape { .. }), "{error:?}");
    }

    #[test]
    fn a_condition_names_a_group() {
        for pattern in [
            "^(?P<n>a)?(?(n)b|c)$",
            "^(a)?(?(1)b|c)$",
            "^(a)?(?(01)b|c)$",
        ] {
            assert_search(pattern, &["ab", "c"], &["nb", "b", "a"]);
        }
        for pattern in [
            "(a)(?(0)b)",
            "(a)(?((?=a))b)",
            "(a)(?(+1)b)",
            "(a)(?()b)",
            "(a)(?(1",
        ] {
            let error = refusal(pattern);
            assert!(
                matches!(error, LogPatternError::Group { .. }),
                "{pattern:?}: {error:?}"
            );
        }
    }

    #[test]
    fn a_condition_with_empty_branches_always_matches() {
        for pattern in ["^(a)?(?(1))$", "^(a)?(?(1)|)$", "^(?P<n>a)?(?(n)(?#c))$"] {
            assert_search(pattern, &["", "a"], &["b"]);
        }
        assert_search("^(a)?(?(1)|c)$", &["a", "c"], &["", "ac"]);
        assert_search("^(a)?(?(1)b)$", &["ab", ""], &["a", "b"]);
    }

    #[test]
    fn digit_escapes_are_read_as_codes_or_references_as_python_reads_them() {
        assert_search(r"(a)\01", &["a\x01"], &["aa"]);
        assert_search(r"(a)\001", &["a\x01"], &["aa"]);
        assert_search(r"^\0\0128$", &["\x00\n8"], &["\x00128"]);
        assert_search(r"^\101\1011$", &["AA1"], &["A"]);
        assert_search(r"^[\1][\0][\101-\103]$", &["\x01\0B"], &["10B"]);
        assert_search(
            r"^(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)\108$",
            &["abcdefghijj8"],
            &["abcdefghija08"],
        );
        for pattern in [r"\400", r"[\777]", r"[\8]"] {
            let error = refusal(pattern);
            assert!(
                matches!(error, LogPatternError::Escape { .. }),
                "{pattern:?}: {error:?}"
            );
        }
    }

    #[test]
    fn the_flags_without_an_equivalent_are_refused_in_every_group() {
        for (pattern, flag) in [
            (r"(?a)\w", 'a'),
            ("(?L)a", 'L'),
            ("(?u)a", 'u'),
            ("(?iu)a", 'u'),
            (r"(?a:\w)", 'a'),
            ("x(?-u:a)", 'u'),
        ] {
            let error = refusal(pattern);
            assert!(
                matches!(error, LogPatternError::Flag { flag: found } if found == flag),
                "{pattern:?}: {error:?}"
            );
        }
    }

    #[test]
    fn global_flags_are_refused_after_the_start_or_when_they_remove_a_flag() {
        for pattern in ["x(?m)y", "a|(?i)b", "((?i)a)", "(?-i)a", "(?i-s)a"] {
            let error = refusal(pattern);
            assert!(
                matches!(error, LogPatternError::GlobalFlags { .. }),
                "{pattern:?}: {error:?}"
            );
        }
    }

    #[test]
    fn escapes_python_does_not_define_are_refused() {
        for pattern in [
            r"\h", r"[\h]", r"\G", r"\K", r"\k<a>", r"\p{L}", r"[\B]", r"[\Z]", r"\x{41}",
            r"[\x4]", r"\u12",
        ] {
            let error = refusal(pattern);
            assert!(
                matches!(error, LogPatternError::Escape { .. }),
                "{pattern:?}: {error:?}"
            );
        }
    }

    #[test]
    fn groups_python_does_not_define_are_refused() {
        for pattern in [
            "(?U)a",
            "(?<w>a)",
            "(?|a)",
            "(?)",
            "(?",
            "(?P>w)",
            "(a)(?P=1)",
        ] {
            let error = refusal(pattern);
            assert!(
                matches!(error, LogPatternError::Group { .. }),
                "{pattern:?}: {error:?}"
            );
        }
    }

    #[test]
    fn what_the_engine_refuses_carries_its_cause() {
        for pattern in [
            "(",
            "a)",
            "[a",
            "[a--]",
            "a\\",
            r"\N{DASH}",
            r"\1",
            r"(a)\2",
            "(?(a)b|c)",
            "(?(n)b)(?P<n>a)",
            "(?x:a#c\\\n)b",
        ] {
            let error = refusal(pattern);
            assert!(
                matches!(&error, LogPatternError::Refused { message } if !message.is_empty()),
                "{pattern:?}: {error:?}"
            );
        }
    }

    #[test]
    fn escaped_angle_brackets_are_literals() {
        assert_search(r"\<a\>", &["<a>"], &["a"]);
        assert_search(r"^[\<\>]$", &["<", ">"], &["a"]);
    }

    #[test]
    fn a_search_abandoned_at_its_limit_finds_nothing() {
        assert_search(r"^(a+)+\1b", &["aab"], &[&"a".repeat(40)]);
    }
}
