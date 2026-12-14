use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::pointer::Pointer;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
pub enum Operation {
    Add { path: Pointer, value: Value },
    Remove { path: Pointer },
    Replace { path: Pointer, value: Value },
    Test { path: Pointer, value: Value },
}

pub type Patch = Vec<Operation>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PatchError {
    Root { index: usize },
    NoParent { index: usize, path: String },
    Exists { index: usize, path: String },
    Absent { index: usize, path: String },
    Differs { index: usize, path: String },
    InsideArray { index: usize, path: String },
    NoBefore { index: usize, path: String },
}

impl fmt::Display for PatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PatchError::Root { index } => write!(
                formatter,
                "operation {index} names the whole document; name a member"
            ),
            PatchError::NoParent { index, path } => write!(
                formatter,
                "operation {index}: the object that would hold {path} does not exist"
            ),
            PatchError::Exists { index, path } => write!(
                formatter,
                "operation {index}: {path} exists already, and an add without a test before it creates"
            ),
            PatchError::Absent { index, path } => {
                write!(formatter, "operation {index}: {path} does not exist")
            }
            PatchError::Differs { index, path } => write!(
                formatter,
                "operation {index}: {path} is no longer as the test expects; it was changed since"
            ),
            PatchError::InsideArray { index, path } => write!(
                formatter,
                "operation {index}: {path} lies inside an array; an array is written as one value"
            ),
            PatchError::NoBefore { index, path } => write!(
                formatter,
                "operation {index}: {path} has no test before it, so its earlier value is unknown and it cannot be undone"
            ),
        }
    }
}

impl std::error::Error for PatchError {}

impl Operation {
    pub fn path(&self) -> &Pointer {
        match self {
            Operation::Add { path, .. }
            | Operation::Remove { path }
            | Operation::Replace { path, .. }
            | Operation::Test { path, .. } => path,
        }
    }
}

fn container<'a>(
    document: &'a mut Value,
    parent: &Pointer,
    index: usize,
    path: &Pointer,
) -> Result<&'a mut Map<String, Value>, PatchError> {
    let mut at = document;
    for token in parent.tokens() {
        at = match at {
            Value::Object(members) => {
                members.get_mut(token).ok_or_else(|| PatchError::NoParent {
                    index,
                    path: path.to_string(),
                })?
            }
            Value::Array(_) => {
                return Err(PatchError::InsideArray {
                    index,
                    path: path.to_string(),
                });
            }
            _ => {
                return Err(PatchError::NoParent {
                    index,
                    path: path.to_string(),
                });
            }
        };
    }
    match at {
        Value::Object(members) => Ok(members),
        Value::Array(_) => Err(PatchError::InsideArray {
            index,
            path: path.to_string(),
        }),
        _ => Err(PatchError::NoParent {
            index,
            path: path.to_string(),
        }),
    }
}

fn tested(patch: &[Operation], index: usize) -> bool {
    index > 0
        && matches!(&patch[index - 1], Operation::Test { path, .. } if path == patch[index].path())
}

fn step(document: &mut Value, patch: &[Operation], index: usize) -> Result<(), PatchError> {
    let operation = &patch[index];
    let path = operation.path();
    let (parent, last) = path.parent_and_last().ok_or(PatchError::Root { index })?;
    let members = container(document, &parent, index, path)?;
    let text = || path.to_string();
    match operation {
        Operation::Test { value, .. } => match members.get(last) {
            Some(present) if present == value => Ok(()),
            Some(_) => Err(PatchError::Differs {
                index,
                path: text(),
            }),
            None => Err(PatchError::Absent {
                index,
                path: text(),
            }),
        },
        Operation::Add { value, .. } => {
            if !tested(patch, index) && members.contains_key(last) {
                return Err(PatchError::Exists {
                    index,
                    path: text(),
                });
            }
            members.insert(last.to_owned(), value.clone());
            Ok(())
        }
        Operation::Replace { value, .. } => match members.get_mut(last) {
            Some(present) => {
                *present = value.clone();
                Ok(())
            }
            None => Err(PatchError::Absent {
                index,
                path: text(),
            }),
        },
        Operation::Remove { .. } => members.remove(last).map(|_| ()).ok_or(PatchError::Absent {
            index,
            path: text(),
        }),
    }
}

pub fn apply(document: &Value, patch: &[Operation]) -> Result<Value, PatchError> {
    let mut changed = document.clone();
    for index in 0..patch.len() {
        step(&mut changed, patch, index)?;
    }
    Ok(changed)
}

pub fn inverse(patch: &[Operation]) -> Result<Patch, PatchError> {
    let mut groups: Vec<Patch> = Vec::new();
    let mut index = 0;
    while index < patch.len() {
        let operation = &patch[index];
        let before = match (operation, patch.get(index + 1)) {
            (Operation::Test { path, value }, Some(next)) if next.path() == path => {
                index += 1;
                Some(value.clone())
            }
            (Operation::Test { .. }, _) => {
                groups.push(vec![operation.clone()]);
                index += 1;
                continue;
            }
            _ => None,
        };
        let operation = &patch[index];
        let path = operation.path().clone();
        let no_before = || PatchError::NoBefore {
            index,
            path: path.to_string(),
        };
        let group = match (operation, before) {
            (Operation::Add { value, .. }, Some(old)) => vec![
                Operation::Test {
                    path: path.clone(),
                    value: value.clone(),
                },
                Operation::Add {
                    path: path.clone(),
                    value: old,
                },
            ],
            (Operation::Add { value, .. }, None) => vec![
                Operation::Test {
                    path: path.clone(),
                    value: value.clone(),
                },
                Operation::Remove { path: path.clone() },
            ],
            (Operation::Replace { value, .. }, Some(old)) => vec![
                Operation::Test {
                    path: path.clone(),
                    value: value.clone(),
                },
                Operation::Replace {
                    path: path.clone(),
                    value: old,
                },
            ],
            (Operation::Remove { .. }, Some(old)) => vec![Operation::Add {
                path: path.clone(),
                value: old,
            }],
            (Operation::Replace { .. } | Operation::Remove { .. }, None) => {
                return Err(no_before());
            }
            (Operation::Test { .. }, _) => vec![operation.clone()],
        };
        groups.push(group);
        index += 1;
    }
    Ok(groups.into_iter().rev().flatten().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(text: &str) -> Pointer {
        Pointer::parse(text).unwrap_or_default()
    }

    fn sample() -> Value {
        json!({"interface": {"eth0": {"mtu": 1500, "address": {"192.0.2.5/24": {}}}}})
    }

    fn change() -> Patch {
        vec![
            Operation::Test {
                path: at("/interface/eth0/mtu"),
                value: json!(1500),
            },
            Operation::Replace {
                path: at("/interface/eth0/mtu"),
                value: json!(9000),
            },
            Operation::Add {
                path: at("/interface/eth0/address/198.51.100.7~124"),
                value: json!({}),
            },
            Operation::Test {
                path: at("/interface/eth0/address/192.0.2.5~124"),
                value: json!({}),
            },
            Operation::Remove {
                path: at("/interface/eth0/address/192.0.2.5~124"),
            },
        ]
    }

    #[test]
    fn a_change_and_its_inverse_lead_back_to_the_document() {
        let before = sample();
        let after = apply(&before, &change()).unwrap_or_default();
        assert_eq!(after["interface"]["eth0"]["mtu"], 9000);
        assert!(after["interface"]["eth0"]["address"]["198.51.100.7/24"].is_object());
        assert!(after["interface"]["eth0"]["address"]["192.0.2.5/24"].is_null());
        let undo = inverse(&change()).unwrap_or_default();
        assert_eq!(apply(&after, &undo), Ok(before));
    }

    #[test]
    fn a_failing_operation_leaves_nothing_changed() {
        let mut stale = change();
        stale[0] = Operation::Test {
            path: at("/interface/eth0/mtu"),
            value: json!(1400),
        };
        assert_eq!(
            apply(&sample(), &stale),
            Err(PatchError::Differs {
                index: 0,
                path: "/interface/eth0/mtu".to_owned()
            })
        );
    }

    #[test]
    fn an_add_without_a_test_creates_and_refuses_what_exists() {
        let create = vec![Operation::Add {
            path: at("/interface/eth0"),
            value: json!({}),
        }];
        assert!(matches!(
            apply(&sample(), &create),
            Err(PatchError::Exists { index: 0, .. })
        ));
    }

    #[test]
    fn an_undo_is_refused_once_a_later_change_touched_the_object() {
        let after = apply(&sample(), &change()).unwrap_or_default();
        let later = apply(
            &after,
            &[
                Operation::Test {
                    path: at("/interface/eth0/mtu"),
                    value: json!(9000),
                },
                Operation::Replace {
                    path: at("/interface/eth0/mtu"),
                    value: json!(1280),
                },
            ],
        )
        .unwrap_or_default();
        let undo = inverse(&change()).unwrap_or_default();
        assert!(matches!(
            apply(&later, &undo),
            Err(PatchError::Differs { .. })
        ));
    }

    #[test]
    fn untested_replace_and_remove_have_no_inverse_and_arrays_are_one_value() {
        let untested = vec![Operation::Remove {
            path: at("/interface/eth0/mtu"),
        }];
        assert!(matches!(
            inverse(&untested),
            Err(PatchError::NoBefore { .. })
        ));
        let into_array = vec![Operation::Add {
            path: at("/list/0"),
            value: json!(1),
        }];
        assert!(matches!(
            apply(&json!({"list": [0]}), &into_array),
            Err(PatchError::InsideArray { .. })
        ));
    }

    #[test]
    fn operations_read_and_write_as_json_patch() {
        let text = serde_json::to_string(&change()).unwrap_or_default();
        assert!(text.starts_with(r#"[{"op":"test","path":"/interface/eth0/mtu","value":1500}"#));
        let read: Patch = serde_json::from_str(&text).unwrap_or_default();
        assert_eq!(read, change());
        assert!(
            serde_json::from_str::<Patch>(r#"[{"op":"move","from":"/a","path":"/b"}]"#).is_err()
        );
    }
}
