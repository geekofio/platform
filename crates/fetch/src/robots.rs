//! The parts of RFC 9309 that decide whether a path may be read.

use crate::config::PRODUCT;

#[derive(Debug, Default)]
pub(crate) struct Rules(Vec<(bool, String)>);

impl Rules {
    /// The rules of the groups that name this fetcher, or else of the groups for `*`.
    pub(crate) fn parse(text: &str) -> Self {
        let mut own = Vec::new();
        let mut any = Vec::new();
        let mut named = false;
        let (mut in_own, mut in_any, mut in_agents) = (false, false, false);
        for line in text.trim_start_matches('\u{feff}').split(['\n', '\r']) {
            let line = line.split('#').next().unwrap_or_default();
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let (key, value) = (key.trim().to_ascii_lowercase(), value.trim());
            if key == "user-agent" {
                if !in_agents {
                    (in_own, in_any, in_agents) = (false, false, true);
                }
                let token = value.split(['/', ' ', '\t']).next().unwrap_or_default();
                if token.eq_ignore_ascii_case(PRODUCT) {
                    (in_own, named) = (true, true);
                }
                in_any |= token == "*";
            } else if key == "allow" || key == "disallow" {
                in_agents = false;
                if value.is_empty() {
                    continue;
                }
                let rule = (key == "allow", pattern(value));
                if in_own {
                    own.push(rule.clone());
                }
                if in_any {
                    any.push(rule);
                }
            }
        }
        Self(if named { own } else { any })
    }

    /// The longest matching rule decides, and `Allow` wins a tie.
    pub(crate) fn allows(&self, path_and_query: &str) -> bool {
        // In a request these two are ordinary bytes, which a rule writes encoded.
        let path = normalise(path_and_query)
            .replace('*', "%2A")
            .replace('$', "%24");
        self.0
            .iter()
            .filter(|(_, pattern)| matches(pattern, &path))
            .map(|(allow, pattern)| (pattern.len(), *allow))
            .max()
            .is_none_or(|(_, allow)| allow)
    }
}

// `$` anchors only at the end of a rule, and anywhere else is an ordinary byte.
fn pattern(rule: &str) -> String {
    let rule = normalise(rule);
    match rule.strip_suffix('$') {
        Some(rest) => format!("{}$", rest.replace('$', "%24")),
        None => rule.replace('$', "%24"),
    }
}

// One spelling per octet, so that `/%70rivate` cannot pass a rule for `/private`.
fn normalise(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        let mut ahead = bytes.clone();
        let escaped = (byte == b'%')
            .then(|| Some(hex(ahead.next()?)? * 16 + hex(ahead.next()?)?))
            .flatten();
        let octet = match escaped {
            Some(octet) => {
                bytes = ahead;
                octet
            }
            None => byte,
        };
        let unreserved = octet.is_ascii_alphanumeric() || b"-._~".contains(&octet);
        // The URL parser encodes these in a path or a query, so both sides must.
        let literal =
            escaped.is_none() && octet.is_ascii_graphic() && !b"\"'<>^`{|}".contains(&octet);
        if unreserved || literal {
            out.push(char::from(octet));
        } else {
            out.push_str(&format!("%{octet:02X}"));
        }
    }
    out
}

fn hex(digit: u8) -> Option<u8> {
    char::from(digit)
        .to_digit(16)
        .and_then(|value| u8::try_from(value).ok())
}

// `*` matches any run of characters and a final `$` anchors the end. Each piece is searched once.
fn matches(pattern: &str, path: &str) -> bool {
    let (pattern, anchored) = match pattern.strip_suffix('$') {
        Some(rest) => (rest, true),
        None => (pattern, false),
    };
    let mut pieces = pattern.split('*');
    let first = pieces.next().unwrap_or_default();
    let Some(mut rest) = path.strip_prefix(first) else {
        return false;
    };
    let mut pieces = pieces.peekable();
    if pieces.peek().is_none() {
        return !anchored || rest.is_empty();
    }
    while let Some(piece) = pieces.next() {
        if anchored && pieces.peek().is_none() {
            return rest.ends_with(piece);
        }
        let Some(at) = rest.find(piece) else {
            return false;
        };
        rest = rest.get(at + piece.len()..).unwrap_or_default();
    }
    true
}

#[cfg(test)]
mod tests {
    use super::Rules;

    fn allows(robots: &str, path: &str) -> bool {
        Rules::parse(robots).allows(path)
    }

    #[test]
    fn patterns() {
        for (pattern, matching, not) in [
            ("/a", "/a/b", "/b/a"),
            ("/a$", "/a", "/ab"),
            ("/*.pdf", "/x/y.pdf?q", "/x/pdf"),
            ("/*.pdf$", "/x.pdf.pdf", "/x.pdf?q"),
            ("*/b", "/a/b", "/ab"),
            ("/a*b*c", "/axxbyyc", "/axxcyyb"),
            ("/a*a$", "/aa", "/a"),
            ("/*ab*ab", "/abab", "/ab"),
            ("/a**", "/a", "/b"),
            ("/q?x=", "/q?x=1", "/q?y="),
            ("/%7ea", "/~a", "/a"),
            ("/a%2fb", "/a%2Fb", "/a/b"),
            ("/é", "/%C3%A9", "/e"),
            ("/100%", "/100%", "/100"),
            ("/file-%2A", "/file-*", "/file-x"),
            ("/file-%2a", "/file-%2A", "/file-x"),
            ("/a%24", "/a$", "/a"),
            ("/a%24$", "/a$", "/a$b"),
            ("/a$b", "/a$b", "/ab"),
            ("/a|b", "/a%7Cb", "/ab"),
            ("/a%7Cb", "/a|b", "/ab"),
        ] {
            let robots = format!("User-agent: *\nDisallow: {pattern}");
            assert!(!allows(&robots, matching), "{pattern} {matching}");
            assert!(allows(&robots, not), "{pattern} {not}");
        }
    }

    #[test]
    fn a_rule_matches_what_the_url_parser_sends() {
        // `#` starts a comment, `\` is read as `/`, and `%` and `?` are URL syntax.
        let bytes = (b'!'..=b'~').filter(|byte| !b"#%?\\".contains(byte));
        for c in bytes.map(char::from).chain([' ', 'é']) {
            let url = url::Url::parse(&format!("https://a.test/x{c}y?q={c}z")).unwrap();
            let sent = &url[url::Position::BeforePath..url::Position::AfterQuery];
            // A rule can name `*` and `$` only encoded.
            let written = match c {
                '*' => "%2A".to_owned(),
                '$' => "%24".to_owned(),
                c => c.to_string(),
            };
            for pattern in [format!("/x{written}y"), format!("/*?q={written}z")] {
                let robots = format!("User-agent: *\nDisallow: {pattern}");
                assert!(!allows(&robots, sent), "{pattern} {sent}");
            }
        }
    }

    #[test]
    fn the_longest_match_wins_and_allow_wins_a_tie() {
        let robots = "User-agent: *\nDisallow: /a\nAllow: /a/b\nDisallow: /a/b/c";
        assert!(!allows(robots, "/a/x"));
        assert!(allows(robots, "/a/b"));
        assert!(!allows(robots, "/a/b/c"));
        assert!(allows("User-agent: *\nDisallow: /a\nAllow: /a", "/a"));
        assert!(allows("User-agent: *\nAllow: /a\nDisallow: /a", "/a"));
    }

    #[test]
    fn groups() {
        let shared = "User-agent: other\nUser-agent: geekofio-fetch/1.0\nDisallow: /a";
        assert!(!allows(shared, "/a"));
        let named_first = "User-agent: geekofio-fetch\nUser-agent: other\nDisallow: /a";
        assert!(!allows(named_first, "/a"));
        let split = "User-agent: geekofio-fetch\nDisallow: /a\nUser-agent: x\nDisallow: /b\nUser-agent: geekofio-fetch\nDisallow: /c";
        assert!(!allows(split, "/a") && allows(split, "/b") && !allows(split, "/c"));
        let other = "User-agent: geekofio\nDisallow: /a";
        assert!(allows(other, "/a"));
        let named_but_empty = "User-agent: geekofio-fetch\nDisallow:\n\nUser-agent: *\nDisallow: /";
        assert!(allows(named_but_empty, "/a"));
        let untidy =
            "\u{feff}USER-AGENT : * # all\r\nSitemap: https://a.test/s\r\nDISALLOW : /a # no";
        assert!(!allows(untidy, "/a"));
        assert!(!allows("User-agent: *\rDisallow: /a", "/a"));
        assert!(allows("Disallow: /a", "/a"));
    }
}
