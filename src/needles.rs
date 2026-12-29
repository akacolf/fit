//! What a line must have in it for a regular expression to match.
//!
//! To look for some bytes is many times faster than to run a regular expression. Most of what
//! people search for has a word in it that nothing can match without, so files and lines that
//! lack it need no closer look.

/// For a pattern as `grep -E` takes it, bytes of which every line that matches has at least
/// one. `None` if that cannot be told. Where it is not certain what a pattern means, as systems
/// differ, this rather gives a shorter one or none.
pub fn needles(pattern: &str) -> Option<Vec<Vec<u8>>> {
    let mut all = Vec::new();
    // What may be the longest piece of this alternative, and the piece we are in.
    let (mut best, mut piece) = (String::new(), String::new());
    let mut depth = 0_u32;
    let mut rest = pattern.chars().peekable();
    while let Some(c) = rest.next() {
        let literal = match c {
            '\\' => {
                let c = rest.next()?;
                // The ends of a word or of the text, and not themselves.
                (c.is_ascii_punctuation() && !"<>`'".contains(c)).then_some(c)
            }
            '[' => {
                skip_set(&mut rest)?;
                None
            }
            '(' => {
                depth += 1;
                None
            }
            ')' => {
                depth = depth.checked_sub(1)?;
                None
            }
            // The last character may not have to be there.
            '*' | '?' | '+' => {
                piece.pop();
                None
            }
            '{' => {
                piece.pop();
                loop {
                    match rest.next()? {
                        '}' => break,
                        '0'..='9' | ',' => {}
                        // Then some systems take the brace for itself.
                        _ => return None,
                    }
                }
                None
            }
            '|' if depth == 0 => {
                keep(&mut best, &mut piece);
                all.push(std::mem::take(&mut best));
                None
            }
            '\n' | '\0' => return None,
            '.' | '^' | '$' | '|' => None,
            c => Some(c),
        };
        match literal {
            // What is in a group may be repeated or left out as a whole.
            Some(c) if depth == 0 => piece.push(c),
            _ => keep(&mut best, &mut piece),
        }
    }
    keep(&mut best, &mut piece);
    all.push(best);
    let useful = depth == 0 && all.iter().all(|needle| !needle.is_empty());
    useful.then(|| all.into_iter().map(String::into_bytes).collect())
}

/// A piece is over. Remember it if it is the longest.
fn keep(best: &mut String, piece: &mut String) {
    let piece = std::mem::take(piece);
    if piece.len() > best.len() {
        *best = piece;
    }
}

/// Pass over what follows `[`.
fn skip_set(rest: &mut std::iter::Peekable<std::str::Chars>) -> Option<()> {
    rest.next_if_eq(&'^');
    let mut first = true;
    loop {
        match rest.next()? {
            ']' if !first => return Some(()),
            '[' if rest.peek() == Some(&':') => {
                rest.next();
                while rest.next()? != ':' {}
                rest.next_if_eq(&']')?;
            }
            '[' if matches!(rest.peek(), Some('.' | '=')) => return None,
            // Some systems let it change what the next one means.
            '\\' => return None,
            _ => {}
        }
        first = false;
    }
}

#[cfg(test)]
mod tests {
    use super::needles;
    use crate::history::Pattern;

    #[test]
    fn the_longest_piece_that_has_to_be_there() {
        for (pattern, wanted) in [
            ("value 77$", Some(vec!["value 77"])),
            (r"fn \w+\(", Some(vec!["fn "])),
            (r"foo\.bar", Some(vec!["foo.bar"])),
            ("colou?r", Some(vec!["colo"])),
            ("TODO|FIXME", Some(vec!["TODO", "FIXME"])),
            ("(un)?known", Some(vec!["known"])),
            ("ab{2,3}cde", Some(vec!["cde"])),
            ("[a-z]+_id", Some(vec!["_id"])),
            ("(foo|bar)", None),
            ("foo|.", None),
            ("a{x|y}", None),
            (r"[\]|x]yz", None),
            ("", None),
            (".*", None),
        ] {
            let wanted: Option<Vec<Vec<u8>>> =
                wanted.map(|all| all.into_iter().map(|n| n.as_bytes().to_vec()).collect());
            assert_eq!(needles(pattern), wanted, "{pattern}");
        }
    }

    /// Whatever the regular expression matches, the needles must have let through.
    #[test]
    fn nothing_that_matches_is_passed_over() {
        let pieces = [
            "a", "b", "ab", "*", "+", "?", "{2}", "{", "}", "|", "(", ")", "^", "$", ".", "[ab]",
            "[^a]", "[", "]", r"\", r"\.", r"\(", r"\|", r"\b",
        ];
        let lines = [
            "", "a", "b", "ab", "ba", "aa", "bb", "aab", "abb", "abab", "a.b", "(a)", "a|b", "{",
            "a{2}", "a}", "]", "[ab]", r"\", r"a\b", "a+", "b*", "c",
        ];
        let mut patterns = vec![String::new()];
        let mut from = 0;
        for _ in 0..3 {
            let to = patterns.len();
            for i in from..to {
                for piece in pieces {
                    patterns.push(format!("{}{piece}", patterns[i]));
                }
            }
            from = to;
        }
        let mut useful = 0;
        for text in &patterns {
            let Some(needles) = needles(text) else {
                continue;
            };
            let Ok(pattern) = Pattern::without_needles(text) else {
                continue;
            };
            useful += 1;
            for line in lines {
                let has = |n: &Vec<u8>| crate::sys::contains(line.as_bytes(), n);
                assert!(
                    needles.iter().any(has) || !pattern.matches(line.as_bytes()),
                    "'{text}' matches '{line}', which has none of {needles:?}"
                );
            }
        }
        assert!(useful > 1_000, "only {useful}");
    }
}
