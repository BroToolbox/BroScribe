//! Case-insensitive glob matching for window title patterns.

/// Whether `text` matches `pattern` as a whole, ignoring case: `*` matches
/// any run of characters (including none), `?` exactly one.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    if pattern.is_ascii() && text.is_ascii() {
        return glob_match_slice(pattern.as_bytes(), text.as_bytes(), b'*', b'?', |a, b| {
            a.eq_ignore_ascii_case(&b)
        });
    }
    let p: Vec<char> = pattern.chars().flat_map(char::to_lowercase).collect();
    let t: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
    glob_match_slice(&p, &t, '*', '?', |a, b| a == b)
}

fn glob_match_slice<T: Copy + PartialEq>(
    p: &[T],
    t: &[T],
    star_tok: T,
    any_tok: T,
    eq: impl Fn(T, T) -> bool,
) -> bool {
    let (mut pi, mut ti) = (0, 0);
    // Position of the last `*` and the text index it is currently covering up to.
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == any_tok || (p[pi] != star_tok && eq(p[pi], t[ti]))) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == star_tok {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            // Let the last `*` swallow one more character and retry.
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == star_tok)
}

#[cfg(test)]
mod tests {
    use super::glob_match;

    #[test]
    fn matches_globs() {
        assert!(glob_match("Meet - *", "Meet - abc-defg-hij"));
        assert!(glob_match("meet - *", "MEET - x"));
        assert!(glob_match(
            "*meet.google.com*",
            "https://meet.google.com/abc"
        ));
        assert!(glob_match("*huddle*", "Huddle in #general"));
        assert!(glob_match("Meet – *", "Meet – abc"));
        assert!(glob_match("a?c", "abc"));
        assert!(glob_match("*", ""));
        assert!(glob_match("a*b*c", "aXXbYYc"));
        assert!(!glob_match("Meet - *", "Inbox - Mail"));
        assert!(!glob_match("a?c", "ac"));
        assert!(!glob_match("abc", "abcd"));
        assert!(!glob_match("a*b", "aXXc"));
    }
}
