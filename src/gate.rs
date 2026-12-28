//! The one gate every text passes before it is stored.

use std::sync::LazyLock;

use regex::Regex;

use crate::memory::{Draft, Scope};
use crate::{Error, Result, secret};

pub const TITLE_MAX_CHARS: usize = 200;
pub const CONTENT_MAX_BYTES: usize = 32 * 1024;
/// Every other text: a topic key, an author, a branch, a file.
pub const FIELD_MAX_BYTES: usize = 512;
/// The share of letters outside the Latin script above which a text is not English.
const FOREIGN_LETTERS_MAX: f64 = 0.3;

pub fn check(draft: &Draft) -> Result<()> {
    required("title", &draft.title)?;
    if draft.title.chars().count() > TITLE_MAX_CHARS {
        return Err(Error::invalid("title", format!("longer than {TITLE_MAX_CHARS} characters")));
    }
    if draft.title.contains('\n') {
        return Err(Error::invalid("title", "it must be one line"));
    }
    required("content", &draft.content)?;
    if draft.content.len() > CONTENT_MAX_BYTES {
        return Err(Error::invalid("content", format!("longer than {CONTENT_MAX_BYTES} bytes")));
    }
    required("author", &draft.author)?;
    short("author", &draft.author)?;
    let source = &draft.source;
    for (field, value) in [
        ("topic_key", &draft.topic_key),
        ("source.branch", &source.branch),
        ("source.commit", &source.commit),
        ("source.file", &source.file),
        ("source.symbol", &source.symbol),
        ("source.session", &source.session),
    ] {
        if let Some(value) = value {
            required(field, value)?;
            short(field, value)?;
        }
    }
    english("title", &draft.title)?;
    english("content", &draft.content)
}

pub fn check_scope(scope: &Scope) -> Result<()> {
    if let Scope::Branch(key) | Scope::Session(key) = scope {
        required("scope_key", key)?;
        short("scope_key", key)?;
    }
    Ok(())
}

/// The name of a project made by hand.
pub fn check_name(name: &str) -> Result<()> {
    required("name", name)?;
    short("name", name)
}

fn required(field: &'static str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(Error::invalid(field, "it is empty"));
    }
    if value.contains('\0') {
        return Err(Error::invalid(field, "it holds a NUL character"));
    }
    // Every text passes here, so none reaches the database unchecked.
    match secret::find(value) {
        Some(kind) => Err(Error::SecretFound { field, kind }),
        None => Ok(()),
    }
}

fn short(field: &'static str, value: &str) -> Result<()> {
    if value.len() > FIELD_MAX_BYTES {
        return Err(Error::invalid(field, format!("longer than {FIELD_MAX_BYTES} bytes")));
    }
    Ok(())
}

/// Tells scripts apart, not languages: French passes. Quotations are left out, unless they are all there is.
fn english(field: &'static str, text: &str) -> Result<()> {
    static QUOTED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?s:```.*?```)|`[^`\n]+`|"[^"\n]+"|«[^»\n]+»|“[^”\n]+”"#).expect("a valid pattern")
    });
    let own_words = QUOTED.replace_all(text, " ");
    let share = foreign_share(&own_words).or_else(|| foreign_share(text));
    if share.is_some_and(|share| share > FOREIGN_LETTERS_MAX) {
        return Err(Error::NotEnglish { field });
    }
    Ok(())
}

/// `None` when there are no letters.
fn foreign_share(text: &str) -> Option<f64> {
    let (mut letters, mut foreign) = (0_u32, 0_u32);
    for letter in text.chars().filter(|c| c.is_alphabetic()) {
        letters += 1;
        // Latin ends here with its extensions A and B.
        foreign += u32::from(letter > '\u{24F}');
    }
    (letters > 0).then(|| f64::from(foreign) / f64::from(letters))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Source;

    fn draft(title: &str, content: &str) -> Draft {
        Draft {
            kind: "lesson".into(),
            title: title.into(),
            content: content.into(),
            topic_key: None,
            pinned: false,
            review_at: None,
            expires_at: None,
            source: Source::default(),
            author: "test".into(),
        }
    }

    fn refused_field(draft: &Draft) -> Option<(&'static str, &'static str)> {
        let error = check(draft).err()?;
        match error {
            Error::NotEnglish { field } => Some(("not_english", field)),
            Error::Invalid { field, .. } => Some(("invalid", field)),
            Error::SecretFound { field, .. } => Some(("secret_found", field)),
            other => panic!("unexpected {other}"),
        }
    }

    #[test]
    fn russian_text_is_refused_and_a_russian_quotation_is_not() {
        let title = "Race in token refresh";
        assert_eq!(refused_field(&draft(title, "The refresh is not idempotent")), None);
        assert_eq!(refused_field(&draft(title, "Обновление не идемпотентно")), Some(("not_english", "content")));
        assert_eq!(refused_field(&draft("Гонка при обновлении", "It races")), Some(("not_english", "title")));
        for quoted in [
            "The dialog says \"Не удалось сохранить файл, попробуйте позже\"",
            "The dialog says «Не удалось сохранить файл, попробуйте позже»",
            "The log has `Ошибка подключения к базе данных`",
            "The log:\n```\nОшибка подключения\nк базе данных\n```\nmeans a stale password",
        ] {
            assert_eq!(refused_field(&draft(title, quoted)), None, "{quoted}");
        }
    }

    #[test]
    fn quoting_the_whole_text_does_not_pass_it() {
        let whole = draft("Race", "\"Обновление токена не идемпотентно\"");
        assert_eq!(refused_field(&whole), Some(("not_english", "content")));
    }

    #[test]
    fn a_secret_is_refused_in_every_field() {
        let secret = format!("ghp_{}", "a1B2".repeat(9));
        type Put = fn(&mut Draft, String);
        let fields: [(&str, Put); 9] = [
            ("title", |draft, text| draft.title = text),
            ("content", |draft, text| draft.content = text),
            ("author", |draft, text| draft.author = text),
            ("topic_key", |draft, text| draft.topic_key = Some(text)),
            ("source.branch", |draft, text| draft.source.branch = Some(text)),
            ("source.commit", |draft, text| draft.source.commit = Some(text)),
            ("source.file", |draft, text| draft.source.file = Some(text)),
            ("source.symbol", |draft, text| draft.source.symbol = Some(text)),
            ("source.session", |draft, text| draft.source.session = Some(text)),
        ];
        for (field, put) in fields {
            let mut draft = draft("t", "x");
            put(&mut draft, secret.clone());
            let error = check(&draft).unwrap_err();
            assert!(!error.to_json().to_string().contains("a1B2"), "{error}");
            assert_eq!(refused_field(&draft), Some(("secret_found", field)));
        }
        assert_eq!(check_scope(&Scope::Session(secret.clone())).unwrap_err().code(), "secret_found");
        assert_eq!(check_name(&secret).unwrap_err().code(), "secret_found");
    }

    #[test]
    fn text_without_letters_and_names_with_accents_pass() {
        assert_eq!(refused_field(&draft("404", "10.0.0.1:5432")), None);
        assert_eq!(refused_field(&draft("Łukasz owns the déploiement", "Ask Łukasz Żółć")), None);
    }

    #[test]
    fn limits_admit_the_last_size_and_refuse_the_next() {
        assert_eq!(refused_field(&draft(&"é".repeat(TITLE_MAX_CHARS), "x")), None);
        assert_eq!(refused_field(&draft(&"t".repeat(TITLE_MAX_CHARS + 1), "x")), Some(("invalid", "title")));
        assert_eq!(refused_field(&draft("t", &"x".repeat(CONTENT_MAX_BYTES))), None);
        assert_eq!(refused_field(&draft("t", &"x".repeat(CONTENT_MAX_BYTES + 1))), Some(("invalid", "content")));
        assert_eq!(refused_field(&draft("t", " \n")), Some(("invalid", "content")));
        assert_eq!(refused_field(&draft("a\nb", "x")), Some(("invalid", "title")));
        assert_eq!(refused_field(&draft("t", "a\0b")), Some(("invalid", "content")));
        let mut long_file = draft("t", "x");
        long_file.source.file = Some("f".repeat(FIELD_MAX_BYTES + 1));
        assert_eq!(refused_field(&long_file), Some(("invalid", "source.file")));
    }
}
