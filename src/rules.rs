//! Git's rules for names and settings, which need no repository.
//!
//! The tests compare them with libgit2 for as long as fit still uses it.

/// Whether git allows this as the full name of a ref, such as `refs/heads/main`.
pub fn is_ref_name(name: &str) -> bool {
    let odd = |c: char| c.is_ascii_control() || " ~^:?*[\\".contains(c);
    name.contains('/')
        && !name.contains(odd)
        && !name.contains("..")
        && !name.contains("@{")
        && !name.ends_with('.')
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

/// Whether a remote can have this name, which becomes a part of the names of refs.
pub fn is_remote_name(name: &str) -> bool {
    !name.is_empty() && is_ref_name(&format!("refs/remotes/{name}/x"))
}

/// What a setting that is on or off says, or nothing if it is neither. Any number but 0 is on.
pub fn parse_bool(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => Some(true),
        "false" | "no" | "off" | "" => Some(false),
        number => parse_int(number).map(|n| n != 0),
    }
}

/// A number of at most 32 bits, in lower case. It can end in k, m or g. As in C, one that
/// starts with 0x is hexadecimal, and one that starts with 0 is octal.
fn parse_int(value: &str) -> Option<i32> {
    let value = value.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let (value, unit) = match value.chars().last()? {
        'k' => (&value[..value.len() - 1], 1 << 10),
        'm' => (&value[..value.len() - 1], 1 << 20),
        'g' => (&value[..value.len() - 1], 1 << 30),
        _ => (value, 1_i64),
    };
    let (sign, value) = match value.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, value.strip_prefix('+').unwrap_or(value)),
    };
    let (digits, base) = match value.strip_prefix("0x") {
        Some(rest) => (rest, 16),
        None if value.starts_with('0') => (value, 8),
        None => (value, 10),
    };
    // Rust would take a second sign here.
    if digits.starts_with(['-', '+']) {
        return None;
    }
    let number = i64::from_str_radix(digits, base).ok()?;
    i32::try_from(number.checked_mul(sign * unit)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything that can be made of up to `most` of these pieces.
    fn all(pieces: &[&str], most: usize) -> Vec<String> {
        let mut found = vec![String::new()];
        let mut from = 0;
        for _ in 0..most {
            let to = found.len();
            for i in from..to {
                for piece in pieces {
                    found.push(format!("{}{piece}", found[i]));
                }
            }
            from = to;
        }
        found
    }

    #[test]
    fn names_follow_the_rules_of_libgit2() {
        let pieces = ["a", ".", "/", "@", "{", ".lock", "-", "é", "*", ":"];
        for name in all(&pieces, 5) {
            let full = format!("refs/heads/{name}");
            let theirs = git2::Reference::is_valid_name(&full);
            assert_eq!(is_ref_name(&full), theirs, "{full:?}");
            let theirs = git2::Remote::is_valid_name(&name);
            assert_eq!(is_remote_name(&name), theirs, "remote {name:?}");
        }
        // Each character on its own, but for 0, which cannot be passed on.
        for c in (1..=0x17f).filter_map(char::from_u32) {
            for name in [format!("refs/heads/a{c}b"), format!("refs/heads/{c}")] {
                let theirs = git2::Reference::is_valid_name(&name);
                assert_eq!(is_ref_name(&name), theirs, "{name:?}");
            }
        }
        assert!(!is_ref_name("refs/heads/a\0b"));
    }

    #[test]
    fn settings_follow_the_rules_of_libgit2() {
        let words = [
            "true", "YES", "On", "false", "no", "OFF", "", "maybe", "é", "tru",
        ];
        let numbers = all(
            &[
                "0", "1", "9", "-", "+", "k", "M", "g", ".", "x", "F", " ", "\t",
            ],
            4,
        );
        let big = [
            "2147483647",
            "2147483648",
            "-2147483648",
            "99999999999999999999",
            "2g",
            "0x7fffffff",
            "0x80000000",
            "-0X80000000",
            "017777777777",
            "\u{b}1",
            "\u{c}1",
            "\r\n1",
            "\u{a0}1",
        ];
        let words = words.into_iter().chain(big).map(String::from);
        for value in words.chain(numbers) {
            let theirs = git2::Config::parse_bool(value.as_str()).ok();
            assert_eq!(parse_bool(&value), theirs, "{value:?}");
        }
    }
}
