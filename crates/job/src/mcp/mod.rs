use std::collections::BTreeSet;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;

use serde_json::{Map, Value, json};

const HELLO: &str = "{\"hello\":{\"versions\":{\"min\":1,\"max\":1},\"client\":\"mcp\"}}";
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const TEXT_LIMIT: usize = 30_000;
const RUN: &str = "run";
const RUN_BUDGET_SECONDS: u64 = 600;
const STILL_RUNNING: i32 = 75;
const NOT_FOUND: i64 = -32601;
const INVALID: i64 = -32602;
const PARSE: i64 = -32700;

pub struct Tool {
    pub name: String,
    pub route: Value,
}

struct Service {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next: u64,
    mandate: Option<u64>,
}

fn received(stream: &UnixStream) -> Result<(String, Option<std::os::fd::OwnedFd>), String> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let mut buffer = vec![0u8; 65_536];
    let mut vector = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    let mut control = [0u8; 64];
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut vector;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = control.len() as _;
    let got = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut message, libc::MSG_CMSG_CLOEXEC) };
    if got <= 0 {
        return Err("the service closed the connection".to_owned());
    }
    let mut descriptor = None;
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&message);
        if !header.is_null()
            && (*header).cmsg_level == libc::SOL_SOCKET
            && (*header).cmsg_type == libc::SCM_RIGHTS
        {
            let fd = std::ptr::read_unaligned(libc::CMSG_DATA(header).cast::<libc::c_int>());
            descriptor = Some(OwnedFd::from_raw_fd(fd));
        }
    }
    Ok((
        String::from_utf8_lossy(&buffer[..got as usize]).into_owned(),
        descriptor,
    ))
}

impl Service {
    fn open() -> Result<Self, String> {
        let socket = crate::paths::client_socket()?;
        let writer = UnixStream::connect(&socket).map_err(|error| {
            format!(
                "the service at {} is not reachable: {error}",
                socket.display()
            )
        })?;
        let reader = BufReader::new(writer.try_clone().map_err(|error| error.to_string())?);
        let mut service = Self {
            reader,
            writer,
            next: 1,
            mandate: None,
        };
        service.send(HELLO)?;
        let greeting = service.line()?;
        if greeting.get("hello").is_none() {
            return Err(format!("the service refused the greeting: {greeting}"));
        }
        service.claimed();
        Ok(service)
    }

    fn claimed(&mut self) {
        let id = self.next;
        self.next += 1;
        if self
            .send(&json!({"id": id, "op": "claim", "args": {"kind": "mandate"}}).to_string())
            .is_err()
        {
            return;
        }
        let Ok((line, descriptor)) = received(&self.writer) else {
            return;
        };
        let answer: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
        let (Some(mandate), Some(descriptor)) = (answer["ok"]["mandate"].as_u64(), descriptor)
        else {
            return;
        };
        let channel = UnixStream::from(descriptor);
        let Ok(reader) = channel.try_clone() else {
            return;
        };
        self.reader = BufReader::new(reader);
        self.writer = channel;
        self.mandate = Some(mandate);
    }

    fn send(&mut self, line: &str) -> Result<(), String> {
        writeln!(self.writer, "{line}").map_err(|error| error.to_string())
    }

    fn line(&mut self) -> Result<Value, String> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => Err("the service closed the connection".to_owned()),
            Ok(_) => serde_json::from_str(&line).map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        }
    }

    fn ask(&mut self, op: &str, args: Value) -> Result<(u64, Value), String> {
        let id = self.next;
        self.next += 1;
        self.send(&json!({"id": id, "op": op, "args": args}).to_string())?;
        Ok((id, self.line()?))
    }

    fn grammar(&mut self) -> Result<Vec<Value>, String> {
        let (_, answer) = self.ask("grammar", json!({"language": "en"}))?;
        if let Some(error) = answer.get("error") {
            return Err(error["message"].as_str().unwrap_or_default().to_owned());
        }
        Ok(answer["ok"]["routes"]
            .as_array()
            .cloned()
            .unwrap_or_default())
    }

    fn route(&mut self, words: &[String], force: bool) -> Result<Carried, String> {
        let (id, mut answer) = self.ask("route", json!({"words": words, "force": force}))?;
        let mut carried = Carried::default();
        loop {
            if answer["re"] != id {
                answer = self.line()?;
                continue;
            }
            if let Some(error) = answer.get("error") {
                carried
                    .errors
                    .push(error["message"].as_str().unwrap_or_default().to_owned());
                carried.status = 125;
                return Ok(carried);
            }
            if let Some(end) = answer.get("end") {
                carried.status = end["exit_status"].as_u64().unwrap_or(125);
                return Ok(carried);
            }
            if let Some(line) = answer["line"].as_str() {
                carried.keep(line, answer["stream"] == "err");
            }
            answer = self.line()?;
        }
    }
}

#[derive(Default)]
struct Carried {
    output: Vec<String>,
    errors: Vec<String>,
    status: u64,
    kept: usize,
    left_out: usize,
}

impl Carried {
    fn keep(&mut self, line: &str, error: bool) {
        if self.kept + line.len() > TEXT_LIMIT {
            self.left_out += 1;
            return;
        }
        self.kept += line.len() + 1;
        if error {
            self.errors.push(line.to_owned());
        } else {
            self.output.push(line.to_owned());
        }
    }

    fn result(&self) -> Value {
        let mut text = self.output.join("\n");
        if !self.errors.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&self.errors.join("\n"));
        }
        if self.left_out > 0 {
            text.push_str(&format!(
                "\n[{} more lines left out; ask for less, such as a log query with errors, grep, lines or tail]",
                self.left_out
            ));
        }
        json!({
            "content": [{"type": "text", "text": text}],
            "structuredContent": {
                "exit_status": self.status,
                "output": self.output,
                "errors": self.errors,
                "left_out_lines": self.left_out,
            },
            "isError": self.status != 0,
        })
    }
}

fn underscored(words: &str) -> String {
    words
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("_")
        .replace('-', "_")
}

fn offered(route: &Value, mandated: bool) -> bool {
    route["trailing_command"] != true
        && route["attach"] != true
        && route["kind"] != "writes"
        && (mandated || (route["effect"] == "reads" && route["administrative"] != true))
}

pub fn tools(routes: &[Value], mandated: bool) -> Vec<Tool> {
    let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();
    let mut names: BTreeSet<String> = BTreeSet::new();
    let mut ordered: Vec<&Value> = routes
        .iter()
        .filter(|route| offered(route, mandated))
        .collect();
    ordered.sort_by_key(|route| route["action"].as_array().is_none_or(Vec::is_empty));
    let mut tools = Vec::new();
    for route in ordered {
        let area = route["area"].as_str().unwrap_or_default();
        let name = route["name"].as_str().unwrap_or("absent");
        let command = match route["command"].as_array() {
            Some(words) if !words.is_empty() => route["command"].to_string(),
            _ => format!("action {}", route["action"]),
        };
        if !seen.insert((area.to_owned(), name.to_owned(), command)) {
            continue;
        }
        let action: Vec<&str> = route["action"]
            .as_array()
            .map(|words| words.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let base = if action.is_empty() {
            format!(
                "{}_{}",
                underscored(area),
                if name == "absent" { "list" } else { "show" }
            )
        } else {
            format!("{}_{}", underscored(area), underscored(&action.join(" ")))
        };
        let chosen = if names.contains(&base) {
            format!(
                "{base}_{}",
                underscored(
                    &route["command"]
                        .as_array()
                        .map(|words| words
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" "))
                        .unwrap_or_default()
                )
            )
        } else {
            base
        };
        if !names.insert(chosen.clone()) {
            continue;
        }
        tools.push(Tool {
            name: chosen,
            route: route.clone(),
        });
    }
    tools
}

fn property(help: &Value, repeat: bool) -> Value {
    let one = json!({"type": ["string", "number"]});
    let mut value = if repeat {
        json!({"type": "array", "items": one})
    } else {
        one
    };
    if let Some(help) = help.as_str().filter(|help| !help.is_empty()) {
        value["description"] = json!(help);
    }
    value
}

pub fn schema(tool: &Tool) -> Value {
    let route = &tool.route;
    let mut properties = Map::new();
    let mut required = Vec::new();
    if route["name"] != "absent" {
        let kind = route["name_kind"].as_str().unwrap_or("name");
        properties.insert(
            "name".to_owned(),
            json!({"type": ["string", "number"], "description": format!("the {kind} this acts on")}),
        );
        required.push(json!("name"));
    }
    for keyword in route["keywords"].as_array().into_iter().flatten() {
        if let Some(word) = keyword["word"].as_str() {
            properties.insert(
                word.to_owned(),
                property(&keyword["help"], keyword["repeat"] == true),
            );
        }
    }
    for switch in route["switches"].as_array().into_iter().flatten() {
        if let Some(word) = switch["word"].as_str() {
            let mut value = json!({"type": "boolean"});
            if let Some(help) = switch["help"].as_str().filter(|help| !help.is_empty()) {
                value["description"] = json!(help);
            }
            properties.insert(word.to_owned(), value);
        }
    }
    for operand in route["operands"].as_array().into_iter().flatten() {
        if let Some(name) = operand["name"].as_str() {
            let key = name.to_lowercase().replace(['-', '.'], "_");
            properties.insert(
                key.clone(),
                property(&operand["help"], operand["repeat"] == true),
            );
            if operand["required"] == true {
                required.push(json!(key));
            }
        }
    }
    let mut description = route["help"].as_str().unwrap_or_default().to_owned();
    if let Some(syntax) = route["syntax"].as_str() {
        description.push_str(&format!(" (as typed: {syntax})"));
    }
    json!({
        "name": tool.name,
        "description": description.trim(),
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        },
        "annotations": {
            "readOnlyHint": route["effect"] == "reads",
            "destructiveHint": route["effect"] != "reads",
            "openWorldHint": false,
        },
    })
}

pub fn run_schema() -> Value {
    let text = |description: &str| json!({"type": "string", "description": description});
    json!({
        "name": RUN,
        "description": "Run one program as a Job and wait for it up to wait_seconds; the answer is the Job's summary: exit status, run time, peak memory, why it was stopped, and the lines that matter. No shell reads argv: a pipe, a redirection or a glob is not one. A Job still running when the wait ends keeps running; wait for it with job_wait and read it with job_log.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "argv": {"type": "array", "items": {"type": "string"}, "minItems": 1, "description": "the program and its arguments"},
                "dir": text("the working directory; the server's own when left out"),
                "queue": text("the Queue to use"),
                "memory": text("memory to reserve, such as 4G"),
                "cores": {"type": ["string", "number"], "description": "cores to reserve"},
                "time": text("stop the Job after this long, such as 30m"),
                "wait_seconds": {"type": "integer", "minimum": 1, "description": "how long to wait for the end before answering; 600 when left out"},
            },
            "required": ["argv"],
            "additionalProperties": false,
        },
        "annotations": {"readOnlyHint": false, "destructiveHint": true, "openWorldHint": true},
    })
}

pub fn run_arguments(arguments: &Map<String, Value>) -> Result<Vec<String>, String> {
    let known = run_schema()["inputSchema"]["properties"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    if let Some(unknown) = arguments.keys().find(|key| !known.contains_key(*key)) {
        return Err(format!("{RUN} takes no argument {unknown}"));
    }
    let argv = match arguments.get("argv") {
        Some(Value::Array(items)) if !items.is_empty() => items
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect::<Option<Vec<String>>>()
            .ok_or_else(|| format!("{RUN}: argv holds only strings"))?,
        _ => return Err(format!("{RUN} needs argv: the program and its arguments")),
    };
    let seconds = match arguments.get("wait_seconds") {
        None => RUN_BUDGET_SECONDS,
        Some(value) => value
            .as_u64()
            .filter(|seconds| *seconds > 0)
            .ok_or_else(|| format!("{RUN}: wait_seconds is a whole number above 0"))?,
    };
    let mut words = vec![
        "run".to_owned(),
        "--summary".to_owned(),
        "--budget".to_owned(),
        format!("{seconds}s"),
    ];
    for (key, option) in [
        ("dir", "--dir"),
        ("queue", "--queue"),
        ("memory", "--mem"),
        ("cores", "--cores"),
        ("time", "--time"),
    ] {
        if let Some(value) = arguments.get(key) {
            let value = text(value).ok_or_else(|| format!("{RUN}: {key} is a string"))?;
            words.push(option.to_owned());
            words.push(value);
        }
    }
    words.push("--".to_owned());
    words.extend(argv);
    Ok(words)
}

fn ran(words: &[String]) -> Value {
    let program = std::env::current_exe().unwrap_or_else(|_| crate::grammar::program().into());
    let output = std::process::Command::new(program)
        .args(words)
        .stdin(std::process::Stdio::null())
        .output();
    let output = match output {
        Ok(output) => output,
        Err(error) => {
            return json!({"content": [{"type": "text", "text": error.to_string()}], "isError": true});
        }
    };
    let status = output.status.code().unwrap_or(125);
    let mut carried = Carried {
        status: u64::try_from(status).unwrap_or(125),
        ..Carried::default()
    };
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        carried.keep(line, false);
    }
    for line in String::from_utf8_lossy(&output.stderr).lines() {
        carried.keep(line, true);
    }
    let mut result = carried.result();
    if status == STILL_RUNNING {
        result["isError"] = json!(false);
        result["structuredContent"]["running"] = json!(true);
    }
    result
}

fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn values(value: &Value) -> Result<Vec<String>, String> {
    match value {
        Value::Array(items) => items
            .iter()
            .map(|item| text(item).ok_or_else(|| format!("{item} is not a string or number")))
            .collect(),
        other => text(other)
            .map(|one| vec![one])
            .ok_or_else(|| format!("{other} is not a string or number")),
    }
}

pub fn words(tool: &Tool, arguments: &Map<String, Value>) -> Result<Vec<String>, String> {
    let route = &tool.route;
    let schema = schema(tool);
    let known = schema["inputSchema"]["properties"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    if let Some(unknown) = arguments.keys().find(|key| !known.contains_key(*key)) {
        return Err(format!("{} takes no argument {unknown}", tool.name));
    }
    let mut words: Vec<String> = route["area"]
        .as_str()
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if route["name"] != "absent" {
        let name = arguments
            .get("name")
            .and_then(text)
            .ok_or_else(|| format!("{} needs name", tool.name))?;
        words.push(name);
    }
    words.extend(
        route["action"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned),
    );
    for keyword in route["keywords"].as_array().into_iter().flatten() {
        let Some(word) = keyword["word"].as_str() else {
            continue;
        };
        if let Some(value) = arguments.get(word) {
            for one in values(value)? {
                words.push(word.to_owned());
                words.push(one);
            }
        }
    }
    for switch in route["switches"].as_array().into_iter().flatten() {
        if let Some(word) = switch["word"].as_str()
            && arguments.get(word) == Some(&Value::Bool(true))
        {
            words.push(word.to_owned());
        }
    }
    for operand in route["operands"].as_array().into_iter().flatten() {
        let Some(name) = operand["name"].as_str() else {
            continue;
        };
        let key = name.to_lowercase().replace(['-', '.'], "_");
        match arguments.get(&key) {
            Some(value) => words.extend(values(value)?),
            None if operand["required"] == true => {
                return Err(format!("{} needs {key}", tool.name));
            }
            None => {}
        }
    }
    Ok(words)
}

struct Server {
    service: Option<Service>,
    tools: Option<Vec<Tool>>,
    changed: bool,
    lost: Option<u64>,
}

fn mandate_moved(before: Option<u64>, after: Option<u64>) -> (bool, Option<u64>) {
    match (before, after) {
        (before, after) if before == after => (false, None),
        (Some(old), None) => (true, Some(old)),
        _ => (true, None),
    }
}

impl Server {
    fn current(&mut self) -> Result<(), String> {
        let fresh = Service::open()?;
        if let Some(old) = &self.service {
            let (moved, lost) = mandate_moved(old.mandate, fresh.mandate);
            if moved {
                self.tools = None;
                self.changed = true;
                self.lost = lost;
            }
        }
        self.service = Some(fresh);
        Ok(())
    }

    fn service(&mut self) -> Result<&mut Service, String> {
        if self.service.is_none() {
            self.service = Some(Service::open()?);
        }
        self.service
            .as_mut()
            .ok_or_else(|| "the service is not reachable".to_owned())
    }

    fn tools(&mut self) -> Result<&[Tool], String> {
        if self.tools.is_none() {
            let service = self.service()?;
            let mandated = service.mandate.is_some();
            let routes = service.grammar()?;
            self.tools = Some(tools(&routes, mandated));
        }
        Ok(self.tools.as_deref().unwrap_or_default())
    }

    fn call(&mut self, params: &Value) -> Result<Value, (i64, String)> {
        let name = params["name"]
            .as_str()
            .ok_or((INVALID, "tools/call needs name".to_owned()))?
            .to_owned();
        let empty = Map::new();
        let arguments = params["arguments"].as_object().unwrap_or(&empty);
        if name == RUN {
            return Ok(match run_arguments(arguments) {
                Ok(words) => ran(&words),
                Err(text) => json!({"content": [{"type": "text", "text": text}], "isError": true}),
            });
        }
        self.current().map_err(|text| (INVALID, text))?;
        let lost = self.lost;
        let tools = self.tools().map_err(|text| (INVALID, text))?;
        let tool = tools.iter().find(|tool| tool.name == name).ok_or_else(|| {
            (
                INVALID,
                match lost {
                    Some(mandate) => format!(
                        "there is no tool {name}: mandate {mandate} was revoked or has ended and no other mandate covers this session; a person grants a new one in the management portal"
                    ),
                    None => format!("there is no tool {name}"),
                },
            )
        })?;
        let words = match words(tool, arguments) {
            Ok(words) => words,
            Err(text) => {
                return Ok(json!({"content": [{"type": "text", "text": text}], "isError": true}));
            }
        };
        let force = tool.route["asks"] == true;
        let carried = self
            .service()
            .and_then(|service| service.route(&words, force))
            .map_err(|text| {
                self.service = None;
                (INVALID, text)
            })?;
        Ok(carried.result())
    }

    fn answer(&mut self, method: &str, params: &Value) -> Result<Value, (i64, String)> {
        match method {
            "initialize" => {
                let asked = params["protocolVersion"].as_str().unwrap_or_default();
                let version = VERSIONS
                    .iter()
                    .find(|version| **version == asked)
                    .copied()
                    .unwrap_or(VERSIONS[1]);
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": true}},
                    "serverInfo": {"name": crate::grammar::program(), "version": env!("CARGO_PKG_VERSION")},
                    "instructions": "Each tool is one line of the system's command grammar; its answer is what the command prints and its exit status. Read a Job's output through its log queries rather than in full.",
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => {
                self.current().map_err(|text| (INVALID, text))?;
                self.changed = false;
                let tools = self.tools().map_err(|text| (INVALID, text))?;
                Ok(json!({"tools": std::iter::once(run_schema())
                    .chain(tools.iter().map(schema))
                    .collect::<Vec<_>>()}))
            }
            "tools/call" => self.call(params),
            other => Err((NOT_FOUND, format!("this server does not answer {other}"))),
        }
    }
}

fn reply(out: &mut impl Write, value: &Value) -> io::Result<()> {
    writeln!(out, "{value}")?;
    out.flush()
}

pub fn command(arguments: &[String]) -> Result<ExitCode, String> {
    if let Some(word) = arguments.first() {
        return Err(format!("mcp takes no argument {word}"));
    }
    let mut server = Server {
        service: None,
        tools: None,
        changed: false,
        lost: None,
    };
    let stdin = io::stdin();
    let mut out = io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line.map_err(|error| error.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            reply(
                &mut out,
                &json!({"jsonrpc": "2.0", "id": null, "error": {"code": PARSE, "message": "not JSON"}}),
            )
            .map_err(|error| error.to_string())?;
            continue;
        };
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        let method = message["method"].as_str().unwrap_or_default();
        let answer = match server.answer(method, &message["params"]) {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, text)) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}})
            }
        };
        reply(&mut out, &answer).map_err(|error| error.to_string())?;
        if std::mem::take(&mut server.changed) {
            reply(
                &mut out,
                &json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}),
            )
            .map_err(|error| error.to_string())?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mandate_that_ends_or_changes_rebuilds_the_tools_and_names_what_was_lost() {
        assert_eq!(mandate_moved(Some(4), Some(4)), (false, None));
        assert_eq!(mandate_moved(None, None), (false, None));
        assert_eq!(mandate_moved(Some(4), None), (true, Some(4)));
        assert_eq!(mandate_moved(Some(4), Some(5)), (true, None));
        assert_eq!(mandate_moved(None, Some(5)), (true, None));
    }

    fn route(area: &str, name: &str, action: &[&str], command: &[&str]) -> Value {
        json!({
            "area": area, "name": name, "name_kind": "queue", "action": action, "command": command,
            "keywords": [{"word": "memory", "repeat": false, "help": "memory"}],
            "switches": [{"word": "detail", "help": ""}],
            "operands": [], "trailing_command": false, "attach": false,
            "administrative": false, "effect": "reads", "asks": false, "help": "", "syntax": "",
        })
    }

    #[test]
    fn a_reading_route_becomes_one_tool_and_its_arguments_become_words() {
        let mut acting = route("queue", "named", &["configure"], &["queue", "set"]);
        acting["effect"] = json!("acts");
        let routes = vec![
            route("queue", "named", &[], &["queue", "show"]),
            route("queue", "named", &["show"], &["queue", "show"]),
            route("queue", "absent", &[], &["queue", "list"]),
            acting,
        ];
        let found = tools(&routes, false);
        let names: Vec<&str> = found.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, ["queue_show", "queue_list"]);
        let arguments = json!({"name": "builds", "memory": "8G", "detail": true});
        assert_eq!(
            words(&found[0], arguments.as_object().unwrap()),
            Ok(["queue", "builds", "show", "memory", "8G", "detail"]
                .map(str::to_owned)
                .to_vec())
        );
        let stray = json!({"name": "builds", "priority": 3});
        assert!(words(&found[0], stray.as_object().unwrap()).is_err());
    }

    #[test]
    fn a_domain_listing_beside_its_actions_keeps_its_own_tool() {
        let mut sending = route("mail", "absent", &["send"], &[]);
        sending["effect"] = json!("acts");
        let routes = vec![
            route("mail", "named", &["show"], &[]),
            sending,
            route("mail", "absent", &[], &[]),
        ];
        let names: Vec<String> = tools(&routes, true)
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert_eq!(names, ["mail_show", "mail_send", "mail_list"]);
    }

    #[test]
    fn a_writing_route_is_never_a_tool_even_under_a_mandate() {
        let mut writing = route("message channel", "named", &["write"], &[]);
        writing["effect"] = json!("acts");
        writing["kind"] = json!("writes");
        let routes = vec![route("message channel", "named", &[], &[]), writing];
        let names: Vec<String> = tools(&routes, true)
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert_eq!(names, ["message_channel_show"]);
    }

    #[test]
    fn run_takes_argv_and_never_a_shell_line() {
        let arguments =
            json!({"argv": ["cargo", "test", "-p", "job"], "memory": "8G", "wait_seconds": 30});
        assert_eq!(
            run_arguments(arguments.as_object().unwrap()),
            Ok([
                "run",
                "--summary",
                "--budget",
                "30s",
                "--mem",
                "8G",
                "--",
                "cargo",
                "test",
                "-p",
                "job"
            ]
            .map(str::to_owned)
            .to_vec())
        );
        for refused in [
            json!({"argv": []}),
            json!({"argv": "cargo test"}),
            json!({"argv": ["true"], "shell": "bash"}),
            json!({"argv": ["true"], "wait_seconds": 0}),
        ] {
            assert!(
                run_arguments(refused.as_object().unwrap()).is_err(),
                "{refused}"
            );
        }
    }
}
