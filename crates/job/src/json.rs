use std::collections::BTreeMap;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

pub fn value<T: Serialize + ?Sized>(item: &T) -> Value {
    serde_json::to_value(item)
        .expect("job's own types serialise to JSON: their maps have string keys and no Serialize of theirs fails")
}

pub fn pretty<T: Serialize + ?Sized>(item: &T) -> String {
    serde_json::to_string_pretty(item)
        .expect("job's own types serialise to JSON: their maps have string keys and no Serialize of theirs fails")
}

pub fn bytes<T: Serialize + ?Sized>(item: &T) -> Vec<u8> {
    serde_json::to_vec(item)
        .expect("job's own types serialise to JSON: their maps have string keys and no Serialize of theirs fails")
}

pub fn fields<T: Serialize + ?Sized>(item: &T) -> BTreeMap<String, Value> {
    match value(item) {
        Value::Object(map) => map.into_iter().collect(),
        _ => BTreeMap::new(),
    }
}

pub fn from_fields<T: DeserializeOwned, K: Into<String>>(
    fields: BTreeMap<K, Value>,
) -> Result<T, String> {
    serde_json::from_value(Value::Object(
        fields
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
    ))
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize, serde::Deserialize, Debug, PartialEq, Default)]
    struct Pair {
        left: Option<u64>,
        right: String,
    }

    #[test]
    fn fields_and_back_give_the_same_value() {
        let pair = Pair {
            left: Some(3),
            right: "r".into(),
        };
        let back: Pair = from_fields(fields(&pair)).unwrap();
        assert_eq!(back, pair);
    }

    #[test]
    fn a_value_that_is_no_object_has_no_fields() {
        assert!(fields(&7_u8).is_empty());
    }

    #[test]
    fn fields_of_the_wrong_type_are_refused_with_the_reason() {
        let mut wrong = BTreeMap::new();
        wrong.insert("left".to_owned(), Value::from("three"));
        let refused = from_fields::<Pair, _>(wrong).unwrap_err();
        assert!(refused.contains("invalid type"), "{refused}");
    }
}
