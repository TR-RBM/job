use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pointer(Vec<String>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointerError {
    pub text: String,
}

impl fmt::Display for PointerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{:?} is not a JSON Pointer: it is empty or starts with /, and ~ is followed by 0 or 1",
            self.text
        )
    }
}

impl std::error::Error for PointerError {}

fn unescaped(token: &str) -> Option<String> {
    let mut out = String::with_capacity(token.len());
    let mut characters = token.chars();
    while let Some(character) = characters.next() {
        if character == '~' {
            match characters.next() {
                Some('0') => out.push('~'),
                Some('1') => out.push('/'),
                _ => return None,
            }
        } else {
            out.push(character);
        }
    }
    Some(out)
}

impl Pointer {
    pub fn root() -> Pointer {
        Pointer(Vec::new())
    }

    pub fn parse(text: &str) -> Result<Pointer, PointerError> {
        if text.is_empty() {
            return Ok(Pointer::root());
        }
        let rest = text.strip_prefix('/').ok_or_else(|| PointerError {
            text: text.to_owned(),
        })?;
        rest.split('/')
            .map(unescaped)
            .collect::<Option<Vec<_>>>()
            .map(Pointer)
            .ok_or_else(|| PointerError {
                text: text.to_owned(),
            })
    }

    pub fn child(&self, token: &str) -> Pointer {
        let mut tokens = self.0.clone();
        tokens.push(token.to_owned());
        Pointer(tokens)
    }

    pub fn tokens(&self) -> &[String] {
        &self.0
    }

    pub fn parent_and_last(&self) -> Option<(Pointer, &str)> {
        let (last, parent) = self.0.split_last()?;
        Some((Pointer(parent.to_vec()), last.as_str()))
    }
}

impl fmt::Display for Pointer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for token in &self.0 {
            write!(
                formatter,
                "/{}",
                token.replace('~', "~0").replace('/', "~1")
            )?;
        }
        Ok(())
    }
}

impl Serialize for Pointer {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Pointer {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Pointer, D::Error> {
        let text = String::deserialize(deserializer)?;
        Pointer::parse(&text).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_escape_tilde_and_slash_and_read_back() {
        let pointer = Pointer::root().child("a/b").child("m~n").child("");
        assert_eq!(pointer.to_string(), "/a~1b/m~0n/");
        assert_eq!(Pointer::parse("/a~1b/m~0n/"), Ok(pointer));
        assert_eq!(
            Pointer::parse("/~01").map(|pointer| pointer.tokens().to_vec()),
            Ok(vec!["~1".to_owned()])
        );
        assert!(Pointer::parse("a").is_err());
        assert!(Pointer::parse("/a~2").is_err());
        assert!(Pointer::parse("/a~").is_err());
        assert_eq!(Pointer::parse(""), Ok(Pointer::root()));
    }
}
