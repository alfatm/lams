//! Finds secrets by their shape. It cannot find them all: a password in plain words looks like any other word.

use std::sync::LazyLock;

use regex::Regex;

/// Shapes that are a secret wherever they stand.
const SHAPES: [(&str, &str); 14] = [
    ("private key", r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----"),
    ("private key", r"\bAGE-SECRET-KEY-1[0-9A-Z]{50,}"),
    ("JSON web token", r"\beyJ[\w-]{10,}\.eyJ[\w-]{10,}\.[\w-]{10,}"),
    ("AWS access key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"),
    ("GitHub token", r"\b(?:gh[pousr]_[A-Za-z0-9]{30,}|github_pat_\w{30,})"),
    ("GitLab token", r"\bgl(?:pat|dt|rt|ptt|cbt|ft|soat|agent|oas)-[\w.-]{20,}"),
    ("Slack token", r"\bxox[abeoprs]-[\w-]{10,}|\bxapp-[\w-]{20,}|hooks\.slack\.com/services/T\w+/B\w+/\w+"),
    ("Google key", r"\bAIza[\w-]{35}|\bya29\.[\w-]{20,}|\bGOCSPX-[\w-]{20,}"),
    ("Stripe key", r"\b(?:[srp]k|whsec)_(?:live_|test_)?[A-Za-z0-9]{20,}"),
    ("npm token", r"\bnpm_[A-Za-z0-9]{36}"),
    ("PyPI token", r"\bpypi-[\w-]{40,}"),
    ("Hugging Face token", r"\bhf_[A-Za-z0-9]{30,}"),
    ("crates.io token", r"\bcio[A-Za-z0-9]{32}\b"),
    ("Telegram token", r"\b\d{8,10}:AA[\w-]{33}\b"),
];

/// A value whose place says that it is a secret, unless it is a placeholder.
struct Named {
    kind: &'static str,
    /// Its first group is the value.
    pattern: &'static str,
    shortest: usize,
}

const NAMED: [Named; 5] = [
    // `sk-learn-contrib-extras-package` has the shape too, so the value has to look random.
    Named { kind: "API key", pattern: r"\b[srp]k-([\w-]{20,})", shortest: 20 },
    Named { kind: "password in a URL", pattern: r"\b[a-z][a-z0-9+.-]*://[^\s/:@]*:([^\s/@]+)@", shortest: 1 },
    Named { kind: "authorization header", pattern: r"(?i)\b(?:bearer|basic)\s+([\w.~+/=-]{16,})", shortest: 16 },
    Named {
        kind: "password",
        pattern: r#"(?i)(?:password|passwd|passphrase|pwd)[\w-]*["'`]?\s*[:=]\s*["'`]?([^\s"'`,;]+)"#,
        shortest: 7,
    },
    Named {
        kind: "token or key",
        pattern: r#"(?i)(?:secret|token|credential|(?:api|access|auth|private|signing|encryption)[_-]?key)[\w-]*["'`]?\s*[:=]\s*["'`]?([^\s"'`,;]+)"#,
        shortest: 16,
    },
];

/// What kind of secret the text holds, if any. Never the secret itself.
pub fn find(text: &str) -> Option<&'static str> {
    static SHAPED: LazyLock<Vec<(&str, Regex)>> =
        LazyLock::new(|| SHAPES.iter().map(|(kind, pattern)| (*kind, compile(pattern))).collect());
    static VALUES: LazyLock<Vec<(&Named, Regex)>> =
        LazyLock::new(|| NAMED.iter().map(|named| (named, compile(named.pattern))).collect());
    let shaped = SHAPED.iter().find(|(_, shape)| shape.is_match(text)).map(|(kind, _)| *kind);
    shaped.or_else(|| {
        let mut values = VALUES.iter().filter(|(named, pattern)| {
            pattern.captures_iter(text).any(|found| {
                let value = &found[1];
                let in_url = named.shortest == 1;
                value.len() >= named.shortest && !is_placeholder(value) && (in_url || looks_random(value))
            })
        });
        values.next().map(|(named, _)| named.kind)
    })
}

fn compile(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

/// `$TOKEN`, `<token>`, `{{ token }}`, `****`, `config.token(…)` and the words that documentation uses.
fn is_placeholder(value: &str) -> bool {
    const WORDS: [&str; 9] =
        ["password", "passwd", "pass", "pwd", "secret", "token", "changeme", "example", "placeholder"];
    let word = value.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
    value.contains(['$', '<', '{', '(', '[', '%'])
        || WORDS.contains(&word.as_str())
        || value.chars().all(|c| matches!(c, '*' | 'x' | 'X' | '.' | '…' | '-' | '_'))
}

/// Digits among letters. Words joined by `-`, `_`, `.`, `/` or `::` are a name, even with a version at the end.
fn looks_random(value: &str) -> bool {
    let has = |test: fn(&char) -> bool| value.chars().any(|c| test(&c));
    let is_name = |part: &str| {
        let word = part.trim_end_matches(|c: char| c.is_ascii_digit());
        part.chars().all(|c| c.is_ascii_digit())
            || (part.len() - word.len() <= 2 && word.chars().all(char::is_alphabetic))
    };
    let parts: Vec<&str> = value.split(['-', '_', '.', '/', ':']).filter(|part| !part.is_empty()).collect();
    let is_joined_name = parts.len() > 1 && parts.iter().all(|part| is_name(part));
    has(char::is_ascii_digit) && has(|c| c.is_alphabetic()) && !is_joined_name
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Put together here, so that no scanner takes this file for a leak.
    fn random(prefix: &str, length: usize) -> String {
        format!("{prefix}{}", "a1B2c3D4e5".chars().cycle().take(length).collect::<String>())
    }

    #[test]
    fn secrets_are_found_by_their_shape() {
        for (kind, text) in [
            ("private key", "-----BEGIN OPENSSH PRIVATE KEY-----\nabc".to_owned()),
            ("private key", "-----BEGIN PGP PRIVATE KEY BLOCK-----".into()),
            ("private key", format!("AGE-SECRET-KEY-1{}", "Q2".repeat(29))),
            ("JSON web token", format!("{}.{}.{}", random("eyJ", 20), random("eyJ", 30), random("", 30))),
            ("AWS access key", format!("AKIA{}", "A1B2".repeat(4))),
            ("GitHub token", random("ghp_", 36)),
            ("GitHub token", random("github_pat_", 60)),
            ("GitLab token", random("glpat-", 20)),
            ("Slack token", random("xoxb-", 24)),
            ("Google key", random("AIza", 35)),
            ("Stripe key", random("sk_live_", 24)),
            ("npm token", random("npm_", 36)),
            ("PyPI token", random("pypi-", 60)),
            ("Hugging Face token", random("hf_", 34)),
            ("crates.io token", random("cio", 32)),
            ("Telegram token", random("123456789:AA", 33)),
            ("API key", random("sk-proj-", 40)),
            ("password in a URL", "postgres://lams:correcthorse@db/lams".into()),
            ("authorization header", format!("Authorization: Bearer {}", random("", 32))),
            ("password", "the DB_PASSWORD=hunter2 works".into()),
            ("password", r#"{"password": "Summer2024!"}"#.into()),
            ("token or key", format!("api_key = '{}'", random("", 20))),
            ("token or key", format!("AWS_SECRET_ACCESS_KEY={}", random("", 40))),
            ("token or key", "client_secret: 9f86d081884c7d659a2feaa0c55ad015".into()),
        ] {
            assert_eq!(find(&format!("Saw {text} in the log")), Some(kind), "{text}");
        }
    }

    #[test]
    fn what_agents_write_about_code_is_no_secret() {
        for text in [
            "Fixed in 0caa59d0c7e0f3a9b1d2e4f5a6b7c8d9e0f1a2b3",
            "image@sha256:38bdddef1b14dd2aeb989630f9e1a22793bc4704b5321b3c0cdf8c9ec80655f6",
            "memory 01a2be15-b7cf-74aa-a217-4eba9b2f6d58",
            "Set LAMS_DB_PASSWORD=<password>, or password: ${DB_PASSWORD}",
            "postgres://lams:<password>@127.0.0.1:5442/lams and postgres://user:password@host/db",
            "https://github.com/acme/api and ssh://git@host:2222/acme/api",
            "let token = config.auth.refresh_token_v2;",
            "token: refresh_token_rotation_v2",
            "secret_key = env::var(\"API_KEY_2024_ROTATED\")",
            "max_tokens: 4096, token_ttl = 3600s",
            "The password is checked with argon2id; tokens live in the keyring",
            "Bearer authentication-with-refresh, then Authorization: Bearer $TOKEN",
            "pip install sk-learn-contrib-extras-package",
            "password: ********",
        ] {
            assert_eq!(find(text), None, "{text}");
        }
    }
}
