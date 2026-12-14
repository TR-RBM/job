use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::patch::Patch;
use crate::pointer::Pointer;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    pub counter: u64,
    pub digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Peer {
    Console,
    Address(String),
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub session: u64,
    pub peer: Peer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Requires {
    Confirmed,
    Keyword(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Consequence {
    pub kind: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<u64>,
    pub requires: Requires,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub severity: String,
    pub topic: String,
    pub object: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandedFile {
    pub name: String,
    pub base64: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<usize>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Version,
    Grammar,
    Prepare {
        words: Vec<String>,
        #[serde(default)]
        candidate: Patch,
    },
    PrepareFile {
        words: Vec<String>,
        #[serde(default)]
        candidate: Patch,
        word: usize,
    },
    Check {
        version: Version,
        patch: Patch,
        #[serde(default)]
        sessions: Vec<Session>,
    },
    Apply {
        change: u64,
        version: Version,
        patch: Patch,
    },
    Act {
        words: Vec<String>,
        #[serde(default)]
        sessions: Vec<Session>,
        #[serde(default)]
        force: bool,
    },
    ActSecret {
        words: Vec<String>,
        #[serde(default)]
        sessions: Vec<Session>,
        #[serde(default)]
        force: bool,
        word: usize,
    },
    Read {
        what: String,
        #[serde(default)]
        arguments: Map<String, Value>,
    },
    Watch {
        words: Vec<String>,
        rows: Window,
        #[serde(default)]
        interest: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        points: Option<Points>,
        #[serde(default)]
        arguments: Map<String, Value>,
    },
    WatchNext {
        watch: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interest: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        end: bool,
    },
}

pub const WINDOW_LIMIT: u64 = 1000;

pub const POINTS_LIMIT: u64 = 1000;

pub const PUSHES_LIMIT: usize = 1000;

#[derive(Deserialize)]
struct WindowWire {
    offset: u64,
    limit: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "WindowWire")]
pub struct Window {
    offset: u64,
    limit: u64,
}

impl Window {
    pub fn new(offset: u64, limit: u64) -> Result<Window, String> {
        if limit > WINDOW_LIMIT {
            return Err(format!(
                "a watch asks at most {WINDOW_LIMIT} rows at once, not {limit}"
            ));
        }
        Ok(Window { offset, limit })
    }

    pub fn offset(self) -> u64 {
        self.offset
    }

    pub fn limit(self) -> u64 {
        self.limit
    }
}

impl TryFrom<WindowWire> for Window {
    type Error = String;

    fn try_from(wire: WindowWire) -> Result<Window, String> {
        Window::new(wire.offset, wire.limit)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct Points(u64);

impl Points {
    pub fn get(self) -> u64 {
        self.0
    }
}

impl TryFrom<u64> for Points {
    type Error = String;

    fn try_from(points: u64) -> Result<Points, String> {
        if points == 0 || points > POINTS_LIMIT {
            return Err(format!(
                "a chart asks 1 to {POINTS_LIMIT} points, not {points}"
            ));
        }
        Ok(Points(points))
    }
}

impl From<Points> for u64 {
    fn from(points: Points) -> u64 {
        points.0
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<Value>", into = "Vec<Value>")]
pub struct PushList(Vec<Value>);

impl PushList {
    pub fn new(pushes: Vec<Value>) -> Result<PushList, String> {
        if pushes.len() > PUSHES_LIMIT {
            return Err(format!(
                "a watch answers at most {PUSHES_LIMIT} pushes at once, not {}",
                pushes.len()
            ));
        }
        Ok(PushList(pushes))
    }

    pub fn into_vec(self) -> Vec<Value> {
        self.0
    }

    pub fn as_slice(&self) -> &[Value] {
        &self.0
    }
}

impl TryFrom<Vec<Value>> for PushList {
    type Error = String;

    fn try_from(pushes: Vec<Value>) -> Result<PushList, String> {
        PushList::new(pushes)
    }
}

impl From<PushList> for Vec<Value> {
    fn from(pushes: PushList) -> Vec<Value> {
        pushes.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Version(Version),
    Grammar {
        digest: String,
        routes: Vec<Value>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        languages: Vec<String>,
    },
    Prepared {
        patch: Patch,
        display: String,
        version: Version,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        also: Vec<Vec<String>>,
    },
    Checked {
        diff: Vec<String>,
        #[serde(default)]
        consequences: Vec<Consequence>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        findings: Vec<Finding>,
    },
    Applied {
        before: Version,
        after: Version,
        inverse: Patch,
        #[serde(default)]
        diff: Vec<String>,
    },
    Acted {
        lines: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<HandedFile>,
    },
    Consequences(Vec<Consequence>),
    Read(Value),
    Watching {
        snapshot: Value,
        watch: String,
    },
    Pushed {
        pushes: PushList,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        persons: Vec<String>,
    },
    Refused(Refusal),
    Stale {
        holds: Version,
    },
    Failed {
        reason: String,
    },
    Partial {
        reason: String,
        objects: Vec<Pointer>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asked {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(flatten)]
    pub request: Request,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answered {
    pub re: u64,
    #[serde(flatten)]
    pub answer: Answer,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_watch_and_its_next_pushes_are_plain_requests_and_answers() {
        let asked = Asked {
            id: 7,
            language: None,
            request: Request::Watch {
                words: vec!["firewall".into(), "log".into(), "view".into()],
                rows: Window {
                    offset: 0,
                    limit: 40,
                },
                interest: Vec::new(),
                points: None,
                arguments: Map::new(),
            },
        };
        assert_eq!(
            serde_json::to_value(&asked).ok(),
            Some(
                json!({"id": 7, "op": "watch", "words": ["firewall", "log", "view"], "rows": {"offset": 0, "limit": 40}, "interest": [], "arguments": {}})
            )
        );
        let next = Asked {
            id: 8,
            language: None,
            request: Request::WatchNext {
                watch: "w1".into(),
                interest: None,
                end: false,
            },
        };
        let text = serde_json::to_string(&next).unwrap_or_default();
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap_or_default(),
            json!({"id": 8, "op": "watch_next", "watch": "w1"})
        );
        assert_eq!(serde_json::from_str::<Asked>(&text).ok(), Some(next));
        let pushed = Answered {
            re: 8,
            answer: Answer::Pushed {
                pushes: PushList(vec![json!({"push": "heartbeat", "at_ms": 1})]),
                persons: Vec::new(),
            },
        };
        assert_eq!(
            serde_json::to_value(&pushed).ok(),
            Some(json!({"re": 8, "pushed": {"pushes": [{"push": "heartbeat", "at_ms": 1}]}}))
        );
    }

    #[test]
    fn the_window_and_the_points_are_bounded_on_the_wire() {
        let watch = |limit: u64, points: u64| {
            serde_json::from_value::<Asked>(
                json!({"id": 1, "op": "watch", "words": ["firewall", "statistics", "view"],
                "rows": {"offset": 0, "limit": limit}, "points": points}),
            )
        };
        assert!(watch(1000, 1000).is_ok());
        assert!(
            watch(1001, 1000)
                .err()
                .is_some_and(|e| e.to_string().contains("at most 1000 rows"))
        );
        assert!(
            watch(1000, 1001)
                .err()
                .is_some_and(|e| e.to_string().contains("1 to 1000 points"))
        );
        assert!(watch(10, 0).is_err());
        assert!(Window::new(0, 1001).is_err());
        assert_eq!(Window::new(5, 1000).map(Window::limit), Ok(1000));
    }

    #[test]
    fn a_pushed_answer_holds_at_most_a_thousand_pushes_on_the_wire() {
        let pushed = |count: usize| {
            let pushes: Vec<Value> = (0..count)
                .map(|n| json!({"push": "heartbeat", "at_ms": n}))
                .collect();
            serde_json::from_value::<Answered>(json!({"re": 3, "pushed": {"pushes": pushes}}))
        };
        assert!(
            matches!(pushed(1000), Ok(Answered { answer: Answer::Pushed { pushes, .. }, .. }) if pushes.as_slice().len() == 1000)
        );
        assert!(
            pushed(1001)
                .err()
                .is_some_and(|e| e.to_string().contains("at most 1000 pushes"))
        );
        assert!(PushList::new(vec![Value::Null; 1001]).is_err());
    }

    #[test]
    fn requests_and_answers_are_one_json_object_per_line() {
        let asked = Asked {
            id: 4,
            language: None,
            request: Request::Check {
                version: Version {
                    counter: 7,
                    digest: "ab".to_owned(),
                },
                patch: Vec::new(),
                sessions: vec![Session {
                    session: 812,
                    peer: Peer::Address("198.51.100.42".to_owned()),
                    local: Some("192.0.2.39".to_owned()),
                    uid: None,
                }],
            },
        };
        let text = serde_json::to_string(&asked).unwrap_or_default();
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap_or_default(),
            json!({"id": 4, "op": "check", "version": {"counter": 7, "digest": "ab"}, "patch": [], "sessions": [{"session": 812, "peer": {"address": "198.51.100.42"}, "local": "192.0.2.39"}]})
        );
        assert_eq!(serde_json::from_str::<Asked>(&text).ok(), Some(asked));
        let answered = Answered {
            re: 4,
            answer: Answer::Stale {
                holds: Version {
                    counter: 8,
                    digest: "cd".to_owned(),
                },
            },
        };
        let text = serde_json::to_string(&answered).unwrap_or_default();
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap_or_default(),
            json!({"re": 4, "stale": {"holds": {"counter": 8, "digest": "cd"}}})
        );
        assert_eq!(serde_json::from_str::<Answered>(&text).ok(), Some(answered));
    }

    #[test]
    fn the_reader_s_language_rides_beside_the_operation() {
        let asked = Asked {
            id: 9,
            language: Some("de-DE".to_owned()),
            request: Request::Prepare {
                words: vec!["printer".to_owned()],
                candidate: Vec::new(),
            },
        };
        assert_eq!(
            serde_json::to_value(&asked).ok(),
            Some(
                json!({"id": 9, "language": "de-DE", "op": "prepare", "words": ["printer"], "candidate": []})
            )
        );
        let plain: Result<Asked, _> =
            serde_json::from_str(r#"{"id":2,"op":"prepare","words":["printer"]}"#);
        assert!(
            matches!(
                &plain,
                Ok(Asked {
                    language: None,
                    request: Request::Prepare { .. },
                    ..
                })
            ),
            "{plain:?}"
        );
    }

    #[test]
    fn a_grammar_line_keeps_its_language_where_it_always_was() {
        let line = r#"{"id":3,"op":"grammar","language":"de"}"#;
        let asked: Result<Asked, _> = serde_json::from_str(line);
        assert!(
            matches!(&asked, Ok(Asked { language: Some(language), request: Request::Grammar, .. }) if language == "de"),
            "{asked:?}"
        );
        let sent = asked
            .ok()
            .and_then(|asked| serde_json::to_value(asked).ok());
        assert_eq!(sent, serde_json::from_str::<Value>(line).ok());
    }

    #[test]
    fn a_grammar_answer_names_its_languages_only_when_it_has_them() {
        let silent = Answer::Grammar {
            digest: "d".to_owned(),
            routes: Vec::new(),
            languages: Vec::new(),
        };
        assert_eq!(
            serde_json::to_value(&silent).ok(),
            Some(json!({"grammar": {"digest": "d", "routes": []}}))
        );
        let declared: Result<Answer, _> = serde_json::from_str(
            r#"{"grammar":{"digest":"d","routes":[],"languages":["en","de"]}}"#,
        );
        assert!(
            matches!(&declared, Ok(Answer::Grammar { languages, .. }) if languages == &["en", "de"]),
            "{declared:?}"
        );
    }

    #[test]
    fn a_console_session_differs_from_one_whose_peer_is_unknown() {
        assert_eq!(
            serde_json::to_value(Peer::Console).ok(),
            Some(json!("console"))
        );
        assert_eq!(
            serde_json::to_value(Peer::Unknown).ok(),
            Some(json!("unknown"))
        );
        assert_ne!(Peer::Console, Peer::Unknown);
    }
}
