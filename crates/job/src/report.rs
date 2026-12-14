use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;

use serde_json::{Map, Value, json};

const HELLO: &str = "{\"hello\":{\"versions\":{\"min\":1,\"max\":1},\"client\":\"job report\"}}";

fn value<'a>(arguments: &'a [String], at: &mut usize, option: &str) -> Result<&'a str, String> {
    *at += 1;
    arguments.get(*at).map(String::as_str).ok_or_else(|| {
        format!("option `{option}` of job report needs a value; see job report --help")
    })
}

fn number(text: &str, option: &str) -> Result<u64, String> {
    text.parse()
        .map_err(|_| format!("`{text}` is not a whole number for {option}; see job report --help"))
}

fn request(arguments: &[String]) -> Result<(Map<String, Value>, bool), String> {
    let mut progress = Map::new();
    let mut clear_progress = false;
    let mut question = None;
    let mut choices = Vec::new();
    let mut clear_question = false;
    let mut paused = None;
    let mut json = false;
    let mut at = 0;
    while at < arguments.len() {
        let option = arguments[at].as_str();
        match option {
            "--done" => {
                progress.insert(
                    "done".into(),
                    number(value(arguments, &mut at, option)?, option)?.into(),
                );
            }
            "--total" => {
                progress.insert(
                    "total".into(),
                    number(value(arguments, &mut at, option)?, option)?.into(),
                );
            }
            "--unit" => {
                progress.insert("unit".into(), value(arguments, &mut at, option)?.into());
            }
            "--text" => {
                progress.insert("text".into(), value(arguments, &mut at, option)?.into());
            }
            "--clear-progress" => clear_progress = true,
            "--question" => question = Some(value(arguments, &mut at, option)?.to_owned()),
            "--choice" => choices.push(value(arguments, &mut at, option)?.to_owned()),
            "--clear-question" => clear_question = true,
            "--paused" => paused = Some(true),
            "--resumed" => paused = Some(false),
            "--json" => json = true,
            other => {
                return Err(format!(
                    "unknown option `{other}` for job report; see job report --help"
                ));
            }
        }
        at += 1;
    }
    let mut args = Map::new();
    if clear_progress {
        args.insert("progress".into(), Value::Null);
    } else if !progress.is_empty() {
        if !progress.contains_key("done") {
            return Err(
                "job report needs --done with --total, --unit or --text; see job report --help"
                    .into(),
            );
        }
        args.insert("progress".into(), Value::Object(progress));
    }
    if clear_question {
        args.insert("waiting".into(), Value::Null);
    } else if let Some(question) = question {
        args.insert(
            "waiting".into(),
            json!({"question": question, "choices": choices}),
        );
    } else if !choices.is_empty() {
        return Err("job report takes --choice only with --question; see job report --help".into());
    }
    if let Some(paused) = paused {
        args.insert("paused".into(), paused.into());
    }
    if args.is_empty() {
        return Err("job report needs --done, --question, --paused, --resumed or one of the --clear options; see job report --help".into());
    }
    Ok((args, json))
}

fn asked(args: Map<String, Value>) -> Result<Value, String> {
    asked_for("report", Value::Object(args))
}

fn asked_for(op: &str, args: Value) -> Result<Value, String> {
    let socket = crate::paths::client_socket()?;
    let mut writer = UnixStream::connect(&socket).map_err(|error| {
        format!(
            "the service at {} is not reachable: {error}",
            socket.display()
        )
    })?;
    let mut reader = BufReader::new(writer.try_clone().map_err(|error| error.to_string())?);
    let mut line = String::new();
    let mut said = |writer: &mut UnixStream, text: &str| -> Result<Value, String> {
        writeln!(writer, "{text}").map_err(|error| error.to_string())?;
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => Err("the service closed the connection".to_owned()),
            Ok(_) => serde_json::from_str(&line).map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        }
    };
    let greeting = said(&mut writer, HELLO)?;
    let offered = greeting["hello"]["capabilities"]
        .as_array()
        .is_some_and(|names| names.iter().any(|name| name == "report"));
    if !offered {
        return Err("the service does not take report; it is older than this job".to_owned());
    }
    let answer = said(
        &mut writer,
        &json!({"id": 1, "op": op, "args": args}).to_string(),
    )?;
    match answer.get("ok") {
        Some(ok) => Ok(ok.clone()),
        None => Err(answer["error"]["message"]
            .as_str()
            .unwrap_or("the service refused the report")
            .to_owned()),
    }
}

pub fn described(id: u64) -> Vec<String> {
    let Ok(answer) = asked_for("job", json!({"id": id})) else {
        return Vec::new();
    };
    let report = &answer["row"]["report"];
    let mut lines = Vec::new();
    let progress = &report["progress"];
    if let Some(done) = progress["done"].as_u64() {
        let unit = progress["unit"].as_str().unwrap_or_default();
        let amount = match progress["total"].as_u64() {
            Some(total) => format!("{done} of {total} {unit}"),
            None => format!("{done} {unit}"),
        };
        let text = progress["text"].as_str().unwrap_or_default();
        let line = if text.is_empty() {
            format!("progress: {}", amount.trim_end())
        } else {
            format!("progress: {} ({})", text, amount.trim_end())
        };
        lines.push(line);
    }
    if report["paused"] == true {
        lines.push("paused by the program in the Job".to_owned());
    }
    if let Some(question) = report["waiting"]["question"].as_str() {
        let choices: Vec<&str> = report["waiting"]["choices"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        lines.push(if choices.is_empty() {
            format!("waits for an answer: {question}")
        } else {
            format!("waits for an answer: {question} ({})", choices.join(", "))
        });
    }
    lines
}

pub fn command(arguments: &[String]) -> Result<ExitCode, String> {
    let (args, json) = request(arguments)?;
    let answer = asked(args)?;
    if json {
        println!("{answer}");
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn progress_and_question_become_one_request() {
        let (args, json) = request(&words(
            "--done 3 --total 10 --unit files --question Replace? --choice yes --choice no",
        ))
        .unwrap();
        assert!(!json);
        assert_eq!(
            args["progress"],
            json!({"done": 3, "total": 10, "unit": "files"})
        );
        assert_eq!(
            args["waiting"],
            json!({"question": "Replace?", "choices": ["yes", "no"]})
        );
    }

    #[test]
    fn paused_and_resumed_become_the_member_paused() {
        let (args, _) = request(&words("--done 3 --paused")).unwrap();
        assert_eq!(args["paused"], true);
        let (args, _) = request(&words("--resumed")).unwrap();
        assert_eq!(args["paused"], false);
        assert!(args.get("progress").is_none());
    }

    #[test]
    fn a_report_without_done_or_question_is_refused() {
        assert!(request(&words("--total 10")).is_err());
        assert!(request(&words("--choice yes")).is_err());
        assert!(request(&[]).is_err());
    }
}
