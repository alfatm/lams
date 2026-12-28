//! Turns text into plain words, the same way for a memory and for a query, so that `refreshToken`,
//! `refresh_token` and `src/auth/refresh-token.rs` meet.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

/// A longer compound is a blob, not a name.
const JOINED_MAX: usize = 64;

/// The words of the text, lowercase. After a compound such as `refresh_token` stands also its joined
/// form, `refreshtoken`: rarer than its parts, it ranks the exact name first.
pub fn plain(text: &str) -> String {
    static TOKEN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\p{L}\p{N}]+(?:[_./:-]+[\p{L}\p{N}]+)*").expect("a valid pattern"));
    let mut words: Vec<String> = Vec::new();
    for token in TOKEN.find_iter(text) {
        let token = token.as_str();
        words.extend(parts(token));
        let mut joined = BTreeSet::new();
        // A path is looked for by its last name too, and a field by its own.
        let names = token.split(['/', ':']);
        for name in names.clone().chain(names.flat_map(|name| name.split('.'))).chain([token]) {
            let parts = parts(name);
            let whole = parts.concat();
            if parts.len() > 1 && whole.len() <= JOINED_MAX {
                joined.insert(whole);
            }
        }
        words.extend(joined);
    }
    words.join(" ")
}

/// `HTTPServer_v2` is `http`, `server`, `v2`.
fn parts(name: &str) -> Vec<String> {
    let mut parts = Vec::new();
    for piece in name.split(|c: char| !c.is_alphanumeric()).filter(|piece| !piece.is_empty()) {
        let letters: Vec<char> = piece.chars().collect();
        let mut part = String::new();
        for (at, &letter) in letters.iter().enumerate() {
            let after_small = at > 0 && !letters[at - 1].is_uppercase();
            let before_small = letters.get(at + 1).is_some_and(|next| next.is_lowercase());
            if letter.is_uppercase() && !part.is_empty() && (after_small || before_small) {
                parts.push(std::mem::take(&mut part));
            }
            part.extend(letter.to_lowercase());
        }
        parts.push(part);
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellings_of_one_name_share_its_words() {
        for name in ["refreshToken", "refresh_token", "refresh-token", "RefreshToken", "REFRESH_TOKEN"] {
            assert_eq!(plain(name), "refresh token refreshtoken", "{name}");
        }
        assert_eq!(plain("HTTPServer"), "http server httpserver");
        assert_eq!(plain("E0716, v2 and 40001"), "e0716 v2 and 40001");
    }

    #[test]
    fn a_path_is_found_by_its_parts() {
        let words = plain("see `src/db/pool.rs`.");
        for word in ["see", "src", "db", "pool", "rs", "poolrs", "srcdbpoolrs"] {
            assert!(words.split(' ').any(|found| found == word), "{word}: {words}");
        }
        assert!(plain("config.auth.refreshTtl").split(' ').any(|word| word == "refreshttl"));
    }

    #[test]
    fn a_blob_is_not_joined() {
        let blob = ["ab1"; 40].join("-");
        assert!(plain(&blob).split(' ').all(|word| word == "ab1"));
    }
}
