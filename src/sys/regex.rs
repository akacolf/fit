//! Regular expressions as `grep` takes them, written the way the crate `regex` takes them, for
//! systems whose library has none.

/// `None` if it makes no sense, or needs what the crate cannot do: `\1` and the like.
/// `extended` is as `grep -E` takes them, where `|`, `+` and `()` need no backslash.
pub fn translate(pattern: &str, extended: bool) -> Option<String> {
    let mut out = String::new();
    let mut rest = pattern.chars().peekable();
    // Where a `*` stands for itself, and `^` for the beginning of a line.
    let mut begins = true;
    let mut depth = 0_u32;
    while let Some(c) = rest.next() {
        let (c, escaped) = match c {
            '\\' => (rest.next()?, true),
            c => (c, false),
        };
        // Whether it means more than itself.
        let special = match c {
            '(' | ')' | '{' | '|' | '+' | '?' => escaped != extended,
            '*' | '.' | '[' | '^' | '$' => !escaped,
            '<' | '>' | 'b' | 'B' | 'w' | 'W' | 's' | 'S' => escaped,
            '1'..='9' if escaped => return None,
            _ => false,
        };
        let began = std::mem::replace(&mut begins, false);
        match c {
            _ if !special => literal(&mut out, c),
            '(' => {
                depth += 1;
                out.push('(');
                begins = true;
            }
            ')' => {
                depth = depth.checked_sub(1)?;
                out.push(')');
            }
            '|' => {
                out.push('|');
                begins = true;
            }
            '*' | '+' | '?' | '{' if began => {
                // Nothing to repeat.
                if extended || c != '*' {
                    return None;
                }
                literal(&mut out, c);
            }
            '{' => out += &times(&mut rest, extended)?,
            '[' => out += &set(&mut rest)?,
            // Without `-E`, a second one stands for itself.
            '^' if extended || (began && !out.ends_with('^')) => {
                out.push('^');
                begins = true;
            }
            '$' if extended || ends(&rest) => out.push('$'),
            '^' | '$' => literal(&mut out, c),
            '<' => out += r"\b{start}",
            '>' => out += r"\b{end}",
            'b' | 'B' | 'w' | 'W' | 's' | 'S' => out.extend(['\\', c]),
            c => out.push(c),
        }
    }
    (depth == 0).then_some(out)
}

type Rest<'a> = std::iter::Peekable<std::str::Chars<'a>>;

fn literal(out: &mut String, c: char) {
    if c.is_ascii_punctuation() {
        out.push('\\');
    }
    out.push(c);
}

/// Without `-E`, `$` is only the end of a line at the end of a pattern or group.
fn ends(rest: &Rest) -> bool {
    let next: String = rest.clone().take(2).collect();
    matches!(next.as_str(), "" | r"\)" | r"\|")
}

/// What follows `{`, as in `a{2,3}`.
fn times(rest: &mut Rest, extended: bool) -> Option<String> {
    let mut inner = String::new();
    loop {
        match rest.next()? {
            '\\' if !extended && rest.peek() == Some(&'}') => {}
            '}' => break,
            c @ ('0'..='9' | ',') => inner.push(c),
            _ => return None,
        }
    }
    let (from, to) = inner.split_once(',').unwrap_or((&inner, &inner));
    let number = |text: &str| text.parse::<u32>().ok();
    match (number(from)?, to) {
        (from, "") => Some(format!("{{{from},}}")),
        (from, to) => {
            let to = number(to).filter(|to| *to >= from)?;
            Some(format!("{{{from},{to}}}"))
        }
    }
}

/// What follows `[`. A backslash in there is nothing special.
fn set(rest: &mut Rest) -> Option<String> {
    let mut out = String::from("[");
    if rest.next_if_eq(&'^').is_some() {
        out.push('^');
    }
    let mut first = true;
    loop {
        let c = rest.next()?;
        match c {
            ']' if !first => break,
            '[' if rest.peek() == Some(&':') => {
                rest.next();
                let mut name = String::new();
                loop {
                    match rest.next()? {
                        ':' => break,
                        c => name.push(c),
                    }
                }
                rest.next_if_eq(&']')?;
                out += &format!("[:{name}:]");
            }
            // `[.x.]` and `[=x=]` are about the order of a language.
            '[' if matches!(rest.peek(), Some('.' | '=')) => return None,
            '-' if first || rest.peek() == Some(&']') => out += r"\-",
            '-' => out.push('-'),
            c => literal(&mut out, c),
        }
        first = false;
    }
    out.push(']');
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::translate;

    /// What a line looks like to the crate, or `None` if it does not take the pattern.
    fn matches(pattern: &str, extended: bool, line: &str) -> Option<bool> {
        let regex = regex::bytes::Regex::new(&translate(pattern, extended)?).ok()?;
        Some(regex.is_match(line.as_bytes()))
    }

    #[test]
    fn what_a_pattern_means_depends_on_backslashes() {
        for (pattern, extended, line, wanted) in [
            ("a+", false, "aa", Some(false)),
            ("a+", false, "a+b", Some(true)),
            ("a+", true, "aa", Some(true)),
            (r"a\+", true, "aa", Some(false)),
            (r"\(ab\)\{2\}", false, "abab", Some(true)),
            (r"\(ab\)\{2\}", false, "ab{2}", Some(false)),
            ("(ab){2}", true, "abab", Some(true)),
            ("(ab)", false, "(ab)", Some(true)),
            ("*a", false, "x*a", Some(true)),
            ("a^b$c", false, "a^b$c", Some(true)),
            ("^a$", false, "a", Some(true)),
            (r"[\d]", false, r"\", Some(true)),
            (r"[\d]", false, "1", Some(false)),
            ("[]x]", false, "]", Some(true)),
            ("[^]x]", false, "]x", Some(false)),
            ("[a&&b]", false, "&", Some(true)),
            ("[[:digit:]-]", false, "-", Some(true)),
            ("fn main()", false, "fn main() {", Some(true)),
            (r"\<is\>", false, "this", Some(false)),
            (r"\<is\>", false, "it is", Some(true)),
            (r"\(", false, "(", None),
            ("(", true, "(", None),
            ("[a", false, "a", None),
            (r"\(a\)\1", false, "aa", None),
        ] {
            assert_eq!(matches(pattern, extended, line), wanted, "{pattern}");
        }
    }

    /// Where the system has such a library, both have to say the same about all short patterns.
    #[cfg(unix)]
    #[test]
    fn means_the_same_as_the_system() {
        use crate::history::Pattern;
        let pieces = [
            "a", "b", "*", "^", "$", ".", r"\(", r"\)", "(", ")", "[ab]", "[^a]", r"\*", "{",
        ];
        let lines = [
            "", "a", "b", "ab", "ba", "aab", "a*b", "(a)", "a^b", "a$b", "{", "a.b",
        ];
        let mut patterns = vec![String::new()];
        let mut from = 0;
        for _ in 0..4 {
            let to = patterns.len();
            for i in from..to {
                for piece in pieces {
                    patterns.push(format!("{}{piece}", patterns[i]));
                }
            }
            from = to;
        }
        let mut both = 0;
        for pattern in &patterns[1..] {
            let Ok(system) = Pattern::new(pattern) else {
                continue;
            };
            let Some(ours) = translate(pattern, false) else {
                continue;
            };
            let Ok(ours) = regex::bytes::Regex::new(&ours) else {
                continue;
            };
            both += 1;
            for line in lines {
                // What `^*` and `a**` mean is not laid down.
                if pattern.contains("**") || pattern.contains("^*") || pattern.contains(r"(*") {
                    continue;
                }
                assert_eq!(
                    ours.is_match(line.as_bytes()),
                    system.matches(line.as_bytes()),
                    "'{pattern}' on '{line}', as {ours}"
                );
            }
        }
        assert!(both > 10_000, "only {both}");
    }
}
