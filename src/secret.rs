//! Finds secrets by their shape and by the name in front of them. It cannot find them all: a password in plain
//! words looks like any other word.

use std::sync::LazyLock;

use regex::Regex;

/// Shapes that are a secret wherever they stand.
const SHAPES: [(&str, &str); 25] = [
    ("LAMS token", r"\blams_[0-9a-f]{64}\b"),
    ("private key", r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----"),
    ("private key", r"\bAGE-SECRET-KEY-1[0-9A-Z]{50,}"),
    ("JSON web token", r"\beyJ[\w-]{10,}\.eyJ[\w-]{10,}\.[\w-]{10,}"),
    ("AWS access key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"),
    ("GitHub token", r"\b(?:gh[pousr]_[A-Za-z0-9]{30,}|github_pat_\w{30,})"),
    ("GitLab token", r"\bgl(?:pat|dt|rt|ptt|cbt|ft|soat|agent|oas)-[\w.-]{20,}"),
    ("Slack token", r"\bxox[abeoprs]-[\w-]{10,}|\bxapp-[\w-]{20,}|hooks\.slack\.com/services/T\w+/B\w+/\w+"),
    ("Discord webhook", r"\bdiscord(?:app)?\.com/api/webhooks/\d+/[\w-]{30,}"),
    ("Google key", r"\bAIza[\w-]{35}|\bya29\.[\w-]{20,}|\bGOCSPX-[\w-]{20,}"),
    ("Stripe key", r"\b(?:[srp]k|whsec)_(?:live_|test_)?[A-Za-z0-9]{20,}"),
    ("npm token", r"\bnpm_[A-Za-z0-9]{36}"),
    ("PyPI token", r"\bpypi-[\w-]{40,}"),
    ("Docker token", r"\bdckr_(?:pat|oat)_[\w-]{20,}"),
    ("Hugging Face token", r"\bhf_[A-Za-z0-9]{30,}"),
    ("crates.io token", r"\bcio[A-Za-z0-9]{32}\b"),
    ("Telegram token", r"\b\d{8,10}:AA[\w-]{33}\b"),
    ("SendGrid key", r"\bSG\.[\w-]{20,}\.[\w-]{20,}"),
    ("Vault token", r"\bhv[sbr]\.[\w-]{20,}"),
    ("DigitalOcean token", r"\bdo[opr]_v1_[a-f0-9]{40,}"),
    ("Shopify token", r"\bshp(?:at|ca|pa|ss)_[a-fA-F0-9]{32}"),
    ("Grafana token", r"\bgl(?:sa|c)_[A-Za-z0-9+/=_]{30,}"),
    ("API key", r"\b(?:gsk_|xai-|lin_api_|ATATT3)[\w-]{30,}"),
    ("Tailscale key", r"\btskey-[a-z]+-\w{10,}"),
    ("Azure signature", r"[?&]sig=[\w%+/-]{40,}"),
];

/// Places where the last group is a secret, unless it is a placeholder.
const PLACES: [(&str, &str); 5] = [
    ("API key", r"\b[srp]k-([\w-]{20,})"),
    ("authorization header", r"(?i)\b(?:bearer|basic|authorization\W+token)\s+([\w.~+/=-]{16,})"),
    ("token in a URL", r"(?i)\b[a-z][a-z0-9+.-]*://([\w-]{20,})@"),
    ("password", r"\bcurl\b[^\n]*?\s(?:-u|--user)\s+[^\s:]+:([^\s\x22'`]{6,})"),
    ("password", r"\b(?:mysql|mariadb|mysqldump)\b[^\n]*?\s-p([^\s\x22'`]{6,})"),
];

const URL_PASSWORD: &str = r"(?i)\b[a-z][a-z0-9+.-]*://([^\s/:@]*):([^\s/@]+)@";

/// What stands before a value, with its name: `x = v`, `x: v`, `"x": "v"`, `x: type = v`, `x := v`, `x => v`, `**x:** v`, `--x v`.
const NAMED: &str = r#"(?x)
    ([A-Za-z_][\w-]*) [\\"'`*\]]* [\ \t]*
    (?: :[\ \t]*&?[\w<>']+[\ \t]*= | [:=]=?>? )
    [\ \t]* [\\"'`*]* [\ \t]* [\\"'`]*
"#;
const FLAG: &str = r#"--([A-Za-z][\w-]*)[ \t]+["'`]?"#;

/// What kind of secret the text holds, if any. Never the secret itself.
pub fn find(text: &str) -> Option<&'static str> {
    static SHAPE_RULES: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| compile_all(&SHAPES));
    static PLACE_RULES: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| compile_all(&PLACES));
    let shaped = SHAPE_RULES.iter().find(|(_, shape)| shape.find_iter(text).any(|found| !is_sample(found.as_str())));
    let placed = || {
        PLACE_RULES.iter().find(|(_, place)| {
            place.captures_iter(text).any(|found| !is_placeholder(&found[1]) && looks_random(&found[1], NAME_JOINTS))
        })
    };
    let found = shaped.or_else(placed).map(|(kind, _)| *kind);
    found.or_else(|| url_password(text)).or_else(|| named(text))
}

fn compile(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

fn compile_all(rules: &[(&'static str, &str)]) -> Vec<(&'static str, Regex)> {
    rules.iter().map(|(kind, pattern)| (*kind, compile(pattern))).collect()
}

fn url_password(text: &str) -> Option<&'static str> {
    static RULE: LazyLock<Regex> = LazyLock::new(|| compile(URL_PASSWORD));
    // `postgres:postgres` and `guest:guest` are the defaults of a local server.
    let found = RULE.captures_iter(text).any(|found| found[1] != found[2] && !is_placeholder(&found[2]));
    found.then_some("password in a URL")
}

fn named(text: &str) -> Option<&'static str> {
    static RULES: LazyLock<[Regex; 2]> = LazyLock::new(|| [compile(NAMED), compile(FLAG)]);
    RULES.iter().find_map(|rule| {
        let mut start = 0;
        while let Some(found) = rule.captures_at(text, start) {
            // The next search starts at the value: in `note: password=…` it holds the next name.
            start = found.get_match().end();
            let kind = kind_of_name(&found[1]).filter(|kind| is_value_of(kind, value_at(&text[start..])));
            if kind.is_some() {
                return kind;
            }
        }
        None
    })
}

/// Cut short, so that a hostile text does not have its tail read again for every `=`.
fn value_at(text: &str) -> &str {
    let end = text.char_indices().take(256).find(|(_, c)| c.is_whitespace() || "\"'`,;\\".contains(*c));
    let limit = text.char_indices().nth(256).map_or(text.len(), |(at, _)| at);
    &text[..end.map_or(limit, |(at, _)| at)]
}

const PASSWORD: &str = "password";
const TOKEN: &str = "token or key";

/// What a value with this name is, by the words of the name: `dbPassword`, `AWS_SECRET_ACCESS_KEY`.
fn kind_of_name(name: &str) -> Option<&'static str> {
    /// Names of something about the secret.
    const ABOUT: [&str; 27] = [
        "file",
        "path",
        "dir",
        "hash",
        "at",
        "id",
        "name",
        "type",
        "kind",
        "url",
        "uri",
        "endpoint",
        "ttl",
        "count",
        "limit",
        "length",
        "size",
        "algorithm",
        "policy",
        "field",
        "column",
        "env",
        "stdin",
        "expiry",
        "version",
        "prefix",
        "public",
    ];
    const KEYS: [&str; 8] = ["api", "access", "auth", "private", "signing", "encryption", "secret", "account"];
    static CAMEL: LazyLock<Regex> = LazyLock::new(|| compile("([a-z0-9])([A-Z])"));
    let name = CAMEL.replace_all(name, "${1}_$2").to_lowercase();
    let words: Vec<&str> = name.split(['_', '-']).filter(|word| !word.is_empty()).collect();
    if words.contains(&"public") || words.last().is_some_and(|last| ABOUT.contains(last)) {
        return None;
    }
    let ends = |endings: &[&str]| words.iter().any(|word| endings.iter().any(|ending| word.ends_with(ending)));
    if ends(&["password", "passwd", "passphrase", "pwd"]) || words.contains(&"pass") {
        return Some(PASSWORD);
    }
    let is_key = words.windows(2).any(|pair| pair[1] == "key" && KEYS.contains(&pair[0]));
    (is_key || ends(&["token", "secret", "apikey", "credential", "credentials", "authorization"])).then_some(TOKEN)
}

/// What joins words into a name, as in `refresh-token.v2`.
const NAME_JOINTS: &[char] = &['-', '_', '.', '/', ':'];

fn is_value_of(kind: &str, value: &str) -> bool {
    let value = value.trim_end_matches(['.', ')', '*', ']', '}']);
    let (shortest, joints) = match kind {
        // `Summer-2024` is a password, `config.password2` is code.
        PASSWORD => (6, &['.', ':'][..]),
        _ => (16, NAME_JOINTS),
    };
    value.len() >= shortest && !is_placeholder(value) && !is_path(value) && looks_random(value, joints)
}

fn is_path(value: &str) -> bool {
    // A random value may start with `/`, but it has capitals.
    let relative = ["~/", "./", "../"].iter().any(|start| value.starts_with(start));
    relative || (value.starts_with('/') && !value.contains(|c: char| c.is_ascii_uppercase()))
}

/// `$TOKEN`, `${TOKEN}`, `<token>`, `{{ token }}`, `%TOKEN%`, `env::var(…)` and the words of documentation.
fn is_placeholder(value: &str) -> bool {
    const WORDS: [&str; 9] = ["password", "passwd", "pass", "pwd", "secret", "token", "postgres", "test", "admin"];
    static SHAPE: LazyLock<Regex> =
        LazyLock::new(|| compile(r"^(?:\$[A-Za-z_{(]|<|\{\{?\s*[A-Za-z_]|%\w+%$|&?[A-Za-z_][\w.:]*[(\[])"));
    let word = value.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
    SHAPE.is_match(value) || WORDS.contains(&word.as_str()) || is_sample(value)
}

/// Made up for a text: `ghp_xxxxxxxx`, `YOUR_TOKEN`, `AKIAIOSFODNN7EXAMPLE`, `****`, `sk-…`.
fn is_sample(value: &str) -> bool {
    const MARKS: [&str; 11] = [
        "your",
        "redacted",
        "example",
        "placeholder",
        "changeme",
        "change-me",
        "change_me",
        "xxxx",
        "****",
        "...",
        "…",
    ];
    let lower = value.to_lowercase();
    MARKS.iter().any(|mark| lower.contains(mark))
        || value.chars().all(|c| matches!(c, '*' | 'x' | 'X' | '.' | '-' | '_'))
}

/// Digits among letters. Words with joints between them are a name, even with a version at the end.
fn looks_random(value: &str, joints: &[char]) -> bool {
    let is_word = |part: &str| {
        let word = part.trim_end_matches(|c: char| c.is_ascii_digit());
        word.is_empty() || (part.len() - word.len() <= 2 && word.chars().all(|c| c.is_alphabetic() || c == '_'))
    };
    let parts: Vec<&str> = value.split(joints).filter(|part| !part.is_empty()).collect();
    let is_name = parts.len() > 1 && parts.iter().all(|part| is_word(part));
    value.contains(|c: char| c.is_ascii_digit()) && value.contains(char::is_alphabetic) && !is_name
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
            ("LAMS token", format!("lams_{}", "a1b2".repeat(16))),
            ("private key", "-----BEGIN OPENSSH PRIVATE KEY-----\nabc".to_owned()),
            ("private key", "-----BEGIN PGP PRIVATE KEY BLOCK-----".into()),
            ("private key", format!("AGE-SECRET-KEY-1{}", "Q2".repeat(29))),
            ("JSON web token", format!("{}.{}.{}", random("eyJ", 20), random("eyJ", 30), random("", 30))),
            ("AWS access key", format!("AKIA{}", "A1B2".repeat(4))),
            ("GitHub token", random("ghp_", 36)),
            ("GitHub token", random("github_pat_", 60)),
            ("GitLab token", random("glpat-", 20)),
            ("Slack token", random("xoxb-", 24)),
            ("Discord webhook", random("https://discord.com/api/webhooks/123456/", 60)),
            ("Google key", random("AIza", 35)),
            ("Stripe key", random("sk_live_", 24)),
            ("npm token", random("npm_", 36)),
            ("PyPI token", random("pypi-", 60)),
            ("Docker token", random("dckr_pat_", 27)),
            ("Hugging Face token", random("hf_", 34)),
            ("crates.io token", random("cio", 32)),
            ("Telegram token", random("123456789:AA", 33)),
            ("SendGrid key", format!("{}.{}", random("SG.", 22), random("", 43))),
            ("Vault token", random("hvs.", 24)),
            ("DigitalOcean token", format!("dop_v1_{}", "a1b2".repeat(16))),
            ("Shopify token", format!("shpat_{}", "a1b2".repeat(8))),
            ("Grafana token", random("glsa_", 41)),
            ("API key", random("gsk_", 52)),
            ("Tailscale key", random("tskey-auth-", 24)),
            ("Azure signature", random("https://x.blob.core.windows.net/a?sv=1&sig=", 44)),
        ] {
            assert_eq!(find(&format!("Saw {text} in the log")), Some(kind), "{text}");
        }
    }

    #[test]
    fn secrets_are_found_by_their_place() {
        for (kind, text) in [
            ("API key", random("sk-proj-", 40)),
            ("password in a URL", "postgres://lams:correcthorse@db/lams".to_owned()),
            ("password in a URL", "POSTGRES://app:S3cr%40t9x@db.acme.io/app".into()),
            ("token in a URL", format!("https://{}@git.acme.io/a/b", random("", 40))),
            ("authorization header", format!("Authorization: Bearer {}", random("", 32))),
            ("authorization header", format!("-H 'Authorization: token {}'", random("", 32))),
            (PASSWORD, "the DB_PASSWORD=hunter2 works".into()),
            (PASSWORD, "DB_PASSWORD=Xk9$mQ2vLp7".into()),
            (PASSWORD, "PASSWORD=\"p4ss%W0rd!9\"".into()),
            (PASSWORD, r#"{"password": "Summer2024!"}"#.into()),
            (PASSWORD, r#"{\"password\": \"Summer2024!\"}"#.into()),
            (PASSWORD, "SMTP_PASS=Summer-2024".into()),
            (PASSWORD, "**Password:** hunter2".into()),
            (PASSWORD, "**Password**: `hunter2`".into()),
            (PASSWORD, "dbPassword := \"hunter2\"".into()),
            (PASSWORD, "'password' => 'hunter2'".into()),
            (PASSWORD, "note: login with password=hunter2".into()),
            (PASSWORD, "psql --password hunter2".into()),
            (PASSWORD, "curl -s -u admin:hunter2 https://host".into()),
            (PASSWORD, "mysql -h db -uroot -phunter2 app".into()),
            (TOKEN, format!("const token: string = \"{}\"", random("", 24))),
            (TOKEN, format!("api_key = '{}'", random("", 20))),
            (TOKEN, format!("lams --api-key {}", random("", 20))),
            (TOKEN, format!("AWS_SECRET_ACCESS_KEY={}", random("", 40))),
            (TOKEN, format!("AWS_SECRET_ACCESS_KEY={}", random("/", 39))),
            (TOKEN, format!("AccountName=a;AccountKey={}==", random("", 86))),
            (TOKEN, "client_secret: 9f86d081884c7d659a2feaa0c55ad015".into()),
        ] {
            assert_eq!(find(&format!("Saw {text} in the log")), Some(kind), "{text}");
        }
    }

    #[test]
    fn a_long_hostile_text_is_read_quickly() {
        for piece in ["a=", "password=", "--token ", "curl -u ", "a://a:", "eyJ", "-----BEGIN ", "x: y<", "\\\"*"] {
            let text = piece.repeat(32 * 1024 / piece.len());
            let started = std::time::Instant::now();
            find(&text);
            assert!(started.elapsed().as_secs() < 5, "{piece}: {:?}", started.elapsed());
        }
    }

    #[test]
    fn what_agents_write_about_code_is_no_secret() {
        for text in [
            "Fixed in 0caa59d0c7e0f3a9b1d2e4f5a6b7c8d9e0f1a2b3",
            "image@sha256:38bdddef1b14dd2aeb989630f9e1a22793bc4704b5321b3c0cdf8c9ec80655f6",
            "memory 01a2be15-b7cf-74aa-a217-4eba9b2f6d58, tokenId: 01a2be15-b7cf-74aa-a217-4eba9b2f6d58",
            "Set LAMS_DB_PASSWORD=<password>, or password: ${DB_PASSWORD}, or password=$DB_PASSWORD1",
            "postgres://lams:<password>@127.0.0.1:5442/lams and postgres://user:password@host/db",
            "postgres://postgres:postgres@localhost:5432/app, amqp://guest:guest@mq, http://user:YOUR_PASSWORD@host",
            "https://github.com/acme/api and ssh://git@host:2222/acme/api",
            "ghp_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx, xoxb-your-token-here, AKIAIOSFODNN7EXAMPLE",
            "let token = config.auth.refresh_token_v2;",
            "token: refresh_token_rotation_v2",
            "secret_key = env::var(\"API_KEY_2024_ROTATED\"), token = tokens[index_of_1st]",
            "max_tokens: 4096, token_ttl = 3600s, token::refresh_with_backoff2",
            "tokenizer = meta-llama/Llama-3.1-8B-Instruct",
            "private_key: ~/.ssh/id_ed25519_deploy, password_file: /run/secrets/pg15pw, secret: /run/secrets/pg15password",
            "password_hash: argon2id, password_reset_at: 2024-01-02T10:00:00Z, PublicKeyToken=b77a5c561934e089",
            "The password is checked with argon2id; tokens live in the keyring",
            "Bearer authentication-with-refresh, then Authorization: Bearer $TOKEN",
            "pip install sk-learn-contrib-extras-package",
            "password: ********, password: str = None, --password-stdin sha256sum",
        ] {
            assert_eq!(find(text), None, "{text}");
        }
    }
}
