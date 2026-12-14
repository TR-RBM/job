use std::cell::RefCell;

const LONGEST: usize = 64;

thread_local! {
    static READER: RefCell<Option<String>> = const { RefCell::new(None) };
}

struct Restore(Option<String>);

impl Drop for Restore {
    fn drop(&mut self) {
        let before = self.0.take();
        READER.with(|reader| reader.replace(before));
    }
}

pub fn well_shaped(tag: &str) -> bool {
    tag.len() <= LONGEST
        && tag.split('-').enumerate().all(|(index, subtag)| {
            (1..=8).contains(&subtag.len())
                && if index == 0 {
                    subtag.len() >= 2 && subtag.bytes().all(|byte| byte.is_ascii_alphabetic())
                } else {
                    subtag.bytes().all(|byte| byte.is_ascii_alphanumeric())
                }
        })
}

pub fn from_posix(value: &str) -> String {
    if value == "C" || value == "POSIX" || value.starts_with("C.") {
        return "en".to_owned();
    }
    let tag = value
        .split(['.', '@'])
        .next()
        .unwrap_or_default()
        .replace('_', "-");
    if well_shaped(&tag) {
        tag
    } else {
        "en".to_owned()
    }
}

fn environment() -> String {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.is_empty())
        .unwrap_or_default()
}

pub fn from_environment() -> String {
    match environment().as_str() {
        "" => "en".to_owned(),
        value => from_posix(value),
    }
}

pub fn posix_of(tag: &str) -> String {
    format!("{}.UTF-8", tag.replace('-', "_"))
}

pub fn within<T>(language: Option<&str>, work: impl FnOnce() -> T) -> T {
    let before = READER.with(|reader| reader.replace(language.map(str::to_owned)));
    let _restore = Restore(before);
    work()
}

pub fn language() -> Option<String> {
    READER.with(|reader| reader.borrow().clone())
}

pub fn german() -> bool {
    match language() {
        Some(tag) => tag
            .split('-')
            .next()
            .is_some_and(|primary| primary.eq_ignore_ascii_case("de")),
        None => environment().starts_with("de"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tag_has_letters_first_and_short_subtags() {
        for good in [
            "en",
            "de",
            "de-DE",
            "de-AT",
            "zh-Hant-TW",
            "sr-Latn-RS",
            "es-419",
        ] {
            assert!(well_shaped(good), "{good}");
        }
        for bad in [
            "",
            "d",
            "de_DE",
            "de-",
            "-de",
            "1de",
            "de-toolongsub",
            "de DE",
            "dé",
        ] {
            assert!(!well_shaped(bad), "{bad}");
        }
        assert!(!well_shaped(&format!("de{}", "-abcdefgh".repeat(8))));
    }

    #[test]
    fn a_posix_locale_becomes_a_tag_by_a_005_s_steps() {
        assert_eq!(from_posix("de_DE.UTF-8"), "de-DE");
        assert_eq!(from_posix("de_AT@euro"), "de-AT");
        assert_eq!(from_posix("en_US.UTF-8"), "en-US");
        assert_eq!(from_posix("C"), "en");
        assert_eq!(from_posix("POSIX"), "en");
        assert_eq!(from_posix("C.UTF-8"), "en");
        assert_eq!(from_posix("de"), "de");
        assert_eq!(from_posix("not a locale"), "en");
        assert_eq!(posix_of("de-DE"), "de_DE.UTF-8");
        assert_eq!(from_posix(&posix_of("zh-Hant-TW")), "zh-Hant-TW");
    }

    #[test]
    fn the_reader_s_language_holds_while_a_request_is_handled_and_not_after() {
        assert_eq!(language(), None);
        let inside = within(Some("de-AT"), || (language(), german()));
        assert_eq!(inside, (Some("de-AT".to_owned()), true));
        assert_eq!(language(), None);
        assert!(within(Some("en-GB"), || !german()));
        assert!(within(Some("DE"), german));
        let nested = within(Some("de"), || within(Some("en"), german));
        assert!(!nested);
        let caught = std::panic::catch_unwind(|| within(Some("de"), || panic!("inside")));
        assert!(caught.is_err());
        assert_eq!(language(), None);
    }
}
