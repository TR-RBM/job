use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

use super::{Arity, Command, Io, Jobs, Opt, Value, all, help, resolve};
use crate::cli2::candidates::{Candidate, JOB_KINDS, LIMIT, printable};
use crate::model::{Request, Response};
use crate::objects::Kind;

pub const KINDS: &[&str] = &[
    "job",
    "anyjob",
    "ended",
    "held",
    "waiting",
    "running",
    "suspended",
    "active",
    "updatable",
    "terminal",
    "explain",
    "target",
    "queue",
    "group",
    "object",
    "net",
    "netns",
    "netprofile",
    "netname",
    "profile",
    "class",
    "host",
    "label",
    "session",
    "device",
    "iomax",
    "ioweight",
    "iobfq",
    "attempt",
    "monitor",
    "operation",
    "states",
    "capabilities",
    "syscalls",
    "namespaces",
    "options",
    "names",
    "untranslated",
];
type Place = (&'static str, usize, String);

const STEP: Duration = Duration::from_millis(300);
const SIGNALS: &str = "HUP INT QUIT KILL TERM USR1 USR2 STOP CONT TSTP WINCH";
const SSH_CONFIG_BYTES: u64 = 1 << 20;
const IO_FIELDS: &[&str] = &["rbps=", "wbps=", "riops=", "wiops="];
const LOCAL: &[&str] = &[
    "monitor",
    "states",
    "capabilities",
    "syscalls",
    "namespaces",
];
const EXAMPLES: &[(&str, &str)] = &[
    ("SIZE", "4G"),
    ("DURATION", "30s"),
    ("RATE", "5Mbit"),
    ("LIST", "0-3,8"),
    ("MAJOR:MINOR,KEY=VALUE...", "8:0,rbps=50M"),
    ("MAJOR:MINOR=WEIGHT", "8:0=200"),
];

fn exchange(request: &Request) -> Option<Response> {
    crate::store::Store::validate_default_selection().ok()?;
    let mut stream = UnixStream::connect(crate::socket()).ok()?;
    stream.set_read_timeout(Some(STEP)).ok()?;
    stream.set_write_timeout(Some(STEP)).ok()?;
    let mut bytes = serde_json::to_vec(request).ok()?;
    bytes.push(b'\n');
    stream.write_all(&bytes).ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    serde_json::from_str(&line).ok()
}

fn bounded<T: Send + 'static>(work: impl FnOnce() -> Option<T> + Send + 'static) -> Option<T> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(work());
    });
    receiver.recv_timeout(STEP * 2).ok().flatten()
}

fn service(kind: &str, prefix: &str, job: Option<u64>) -> Vec<Candidate> {
    let request = Request::Extended {
        call: crate::cli2::Call::Complete {
            query: crate::cli2::candidates::Query {
                kind: kind.to_owned(),
                prefix: prefix.to_owned(),
                job,
                name: None,
            },
        },
    };
    match bounded(move || exchange(&request)) {
        Some(Response::Extended { answer }) => match *answer {
            crate::cli2::Answer::Candidates { candidates } => candidates,
            _ => Vec::new(),
        },
        Some(Response::Error { .. }) => earlier(kind),
        _ => Vec::new(),
    }
}

fn earlier(kind: &str) -> Vec<Candidate> {
    let mut found = Vec::new();
    if let Some(accepted) = crate::cli2::candidates::accepted(kind) {
        let request = Request::Extended {
            call: crate::cli2::Call::List {
                query: crate::cli2::listing::Query {
                    states: accepted
                        .states
                        .iter()
                        .map(|state| (*state).to_owned())
                        .collect(),
                    queue: None,
                    labels: Vec::new(),
                    limit: LIMIT as u64,
                    brief: true,
                    ids: None,
                    order: None,
                },
            },
        };
        if let Some(Response::Extended { answer }) = bounded(move || exchange(&request))
            && let crate::cli2::Answer::Jobs { listing } = *answer
        {
            found.extend(
                listing
                    .jobs
                    .iter()
                    .map(|entry| &entry.job)
                    .filter(|job| accepted.admits(job))
                    .map(crate::cli2::candidates::job),
            );
        }
    }
    let kinds: &[Kind] = match kind {
        "queue" => &[Kind::Queue],
        "group" => &[Kind::Group],
        "object" | "explain" | "target" => &[Kind::Group, Kind::Queue],
        _ => &[],
    };
    for kind in kinds {
        let request = Request::Object {
            kind: *kind,
            operation: crate::objects::Operation::List,
        };
        if let Some(Response::Objects { objects, .. }) = bounded(move || exchange(&request)) {
            found.extend(objects.iter().map(|view| {
                Candidate::new(
                    view.path.clone(),
                    crate::cli2::candidates::object_note(&view.object),
                )
            }));
        }
    }
    found
}

fn listed_words(kind: &str, head: &str) -> Vec<Candidate> {
    let Some(Value::List { alone, items, .. }) = super::table::LISTS
        .iter()
        .find(|value| matches!(value, Value::List { kind: known, .. } if *known == kind))
    else {
        return Vec::new();
    };
    let named: Vec<&str> = head.split(',').filter(|word| !word.is_empty()).collect();
    if named.is_empty() {
        return fixed(alone).into_iter().chain(fixed(items)).collect();
    }
    if named.iter().any(|word| alone.contains(word)) {
        return Vec::new();
    }
    fixed(items)
}

fn monitors() -> Vec<Candidate> {
    let found = bounded(|| {
        crate::display::open(None)
            .and_then(|display| display.monitors())
            .ok()
    })
    .unwrap_or_default();
    let mut offered: Vec<Candidate> = found
        .iter()
        .map(|monitor| {
            let mut note = monitor.geometry();
            if monitor.primary {
                note.push_str(", primary");
            }
            Candidate::new(monitor.name.clone(), note)
        })
        .collect();
    offered.extend(
        found
            .iter()
            .enumerate()
            .map(|(index, monitor)| Candidate::new(index.to_string(), &monitor.name)),
    );
    offered
}

fn ssh_hosts() -> Vec<Candidate> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let mut text = String::new();
    let read = std::fs::File::open(std::path::Path::new(&home).join(".ssh/config"))
        .and_then(|file| file.take(SSH_CONFIG_BYTES).read_to_string(&mut text));
    if read.is_err() {
        return Vec::new();
    }
    let mut found = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some(split) =
            line.find(|character: char| character.is_whitespace() || character == '=')
        else {
            continue;
        };
        if !line[..split].eq_ignore_ascii_case("host") {
            continue;
        }
        let names = line[split..]
            .trim_start_matches(|character: char| character.is_whitespace() || character == '=');
        for name in names.split_whitespace() {
            if !name.contains(['*', '?', '!']) {
                found.push(Candidate::new(name, "~/.ssh/config"));
            }
        }
    }
    found
}

fn fixed(words: &[&str]) -> Vec<Candidate> {
    words.iter().map(|word| Candidate::new(*word, "")).collect()
}

fn order(left: &Candidate, right: &Candidate) -> Ordering {
    match (left.value.parse::<u64>(), right.value.parse::<u64>()) {
        (Ok(left), Ok(right)) => left.cmp(&right),
        (Ok(_), Err(_)) => Ordering::Less,
        (Err(_), Ok(_)) => Ordering::Greater,
        _ => left.value.cmp(&right.value),
    }
}

fn offered(kind: &str, word: &str, rest: &[String]) -> Vec<Candidate> {
    let listed = LOCAL.contains(&kind) && kind != "monitor";
    let (head, prefix) = match word.rfind(',') {
        Some(at) if JOB_KINDS.contains(&kind) || kind == "iomax" || listed => word.split_at(at + 1),
        _ => ("", word),
    };
    let mut found = match kind {
        kind if listed => listed_words(kind, head),
        "monitor" => {
            let mut found = fixed(&["left", "right", "primary"]);
            found.extend(monitors());
            found
        }
        "host" => ssh_hosts(),
        "iomax" if !head.is_empty() => {
            let used: Vec<&str> = head
                .split(',')
                .filter_map(|field| field.split_once('=').map(|(key, _)| key))
                .collect();
            IO_FIELDS
                .iter()
                .filter(|field| !used.contains(&field.trim_end_matches('=')))
                .map(|field| Candidate::new(*field, ""))
                .collect()
        }
        _ => Vec::new(),
    };
    let needed = !LOCAL.contains(&kind) && !(kind == "iomax" && !head.is_empty());
    let job = rest.first().and_then(|text| text.parse::<u64>().ok());
    if needed && KINDS.contains(&kind) && (kind != "attempt" || job.is_some()) {
        found.extend(service(kind, prefix, job));
    }
    let mut named: Vec<&str> = head.split(',').collect();
    if JOB_KINDS.contains(&kind) {
        named.extend(rest.iter().flat_map(|operand| operand.split(',')));
    }
    found.retain(|candidate| {
        candidate.value.starts_with(prefix) && !named.contains(&candidate.value.as_str())
    });
    found.sort_by(order);
    found.dedup_by(|later, earlier| later.value == earlier.value);
    found.truncate(LIMIT);
    for candidate in &mut found {
        candidate.value = format!("{head}{}", candidate.value);
    }
    found
}

pub fn query(args: &[String]) -> ExitCode {
    let kind = args.first().map_or("", String::as_str);
    let word = args.get(1).map_or("", String::as_str);
    let lines: Vec<String> = match kind {
        "options" => resolve(&args[1..])
            .filter(|command| command.path.len() == args.len() - 1)
            .map_or_else(Vec::new, |command| {
                command
                    .options(false)
                    .into_iter()
                    .map(|option| {
                        format!(
                            "{}\t{}",
                            option.long,
                            if option.arity == Arity::Flag {
                                "flag"
                            } else {
                                "value"
                            }
                        )
                    })
                    .collect()
            }),
        "names" => short_names(),
        "line" => match line(&args[1..]) {
            Some(lines) => lines,
            None => return ExitCode::from(1),
        },
        "untranslated" => help::untranslated()
            .into_iter()
            .map(str::to_owned)
            .collect(),
        _ => offered(kind, word, args.get(2..).unwrap_or_default())
            .into_iter()
            .filter(|candidate| {
                !candidate
                    .value
                    .chars()
                    .any(|character| character.is_control() || character.is_whitespace())
            })
            .map(|candidate| {
                let note = printable(&candidate.description);
                if note.is_empty() {
                    candidate.value
                } else {
                    format!("{}\t{note}", candidate.value)
                }
            })
            .collect(),
    };
    let mut out = std::io::stdout().lock();
    for line in lines {
        if writeln!(out, "{line}").is_err() {
            break;
        }
    }
    ExitCode::SUCCESS
}

fn line(args: &[String]) -> Option<Vec<String>> {
    let (current, before) = args.split_last()?;
    let offer = crate::grammar::complete::offer(before)?;
    let mut found: Vec<Candidate> = offer
        .words
        .into_iter()
        .filter(|(word, _)| word.starts_with(current.as_str()))
        .map(|(word, help)| Candidate::new(&word, &help))
        .collect();
    for value in offer.values {
        if let Some(words) = words(value) {
            found.extend(
                words
                    .split_whitespace()
                    .filter(|word| word.starts_with(current.as_str()))
                    .map(|word| Candidate::new(word, "")),
            );
        } else if let Some(kind) = dynamic(value) {
            found.extend(offered(kind, current, &[]));
        }
    }
    found.dedup_by(|later, earlier| later.value == earlier.value);
    found.truncate(LIMIT);
    Some(
        found
            .into_iter()
            .map(|candidate| {
                let note = printable(&candidate.description);
                if note.is_empty() {
                    candidate.value
                } else {
                    format!("{}\t{note}", candidate.value)
                }
            })
            .collect(),
    )
}

fn short_names() -> Vec<String> {
    let mut lines = Vec::new();
    for command in all() {
        lines.push(format!(
            "command\t{}\t{}",
            command.name(),
            command.short.unwrap_or_default()
        ));
        for option in command.options(true) {
            if let Some(short) = option.short {
                lines.push(format!(
                    "option\t{}\t{}\t{short}",
                    command.name(),
                    option.long
                ));
            }
        }
    }
    lines
}

fn shortened(depth: usize) -> Vec<(String, &'static str, &'static str)> {
    completed()
        .into_iter()
        .filter(|command| command.path.len() == depth + 1)
        .filter_map(|command| {
            command
                .short
                .map(|short| (command.path[..depth].join(" "), short, command.path[depth]))
        })
        .collect()
}

fn completed() -> Vec<&'static Command> {
    all()
        .filter(|command| !command.hidden && command.available)
        .collect()
}

fn listed(value: Value) -> Vec<&'static str> {
    match value {
        Value::Words(lists) => lists.iter().flat_map(|list| list.iter().copied()).collect(),
        Value::Either(words) => words.to_vec(),
        Value::Signal => SIGNALS.split(' ').collect(),
        _ => Vec::new(),
    }
}

fn words(value: Value) -> Option<String> {
    let listed = listed(value);
    (!listed.is_empty()).then(|| listed.join(" "))
}

fn jobs(jobs: Jobs) -> &'static str {
    match jobs {
        Jobs::Unended => "job",
        Jobs::Any => "anyjob",
        Jobs::Ended => "ended",
        Jobs::Held => "held",
        Jobs::Waiting => "waiting",
        Jobs::Running => "running",
        Jobs::Suspended => "suspended",
        Jobs::Active => "active",
        Jobs::Updatable => "updatable",
        Jobs::Terminal => "terminal",
    }
}

fn dynamic(value: Value) -> Option<&'static str> {
    Some(match value {
        Value::JobId(kind) | Value::JobIdSet(kind) => jobs(kind),
        Value::JobOrPath(Jobs::Any) => "target",
        Value::JobOrPath(_) => "explain",
        Value::QueuePath => "queue",
        Value::GroupPath => "group",
        Value::ObjectPath => "object",
        Value::Network => "net",
        Value::NetworkName => "netname",
        Value::Profile => "profile",
        Value::Class => "class",
        Value::Host => "host",
        Value::Label => "label",
        Value::Session => "session",
        Value::Device => "device",
        Value::IoDevice(Io::Max) => "iomax",
        Value::IoDevice(Io::Weight) => "ioweight",
        Value::IoDevice(Io::BfqWeight) => "iobfq",
        Value::Attempt => "attempt",
        Value::Monitor => "monitor",
        Value::Operation => "operation",
        Value::Service => "service",
        Value::Image => "image",
        Value::Integration => "integration",
        Value::Key => "key",
        Value::User => "user",
        Value::Mandate => "mandate",
        Value::Change => "change",
        Value::SystemImage => "system_image",
        Value::ImagePackage => "image_package",
        Value::Partition => "partition",
        Value::Package => "package",
        Value::List { kind, .. } => kind,
        _ => return None,
    })
}

fn form(value: Value, meta: &str, help: &str) -> Option<String> {
    let described = matches!(
        value,
        Value::Free
            | Value::Either(_)
            | Value::Profile
            | Value::Class
            | Value::Host
            | Value::Label
            | Value::Session
            | Value::Device
            | Value::IoDevice(_)
            | Value::Attempt
            | Value::Monitor
            | Value::Operation
            | Value::NetworkName
    );
    if !described || meta.is_empty() {
        return None;
    }
    let example = EXAMPLES
        .iter()
        .find(|(name, _)| meta.split('|').next() == Some(*name))
        .map(|(_, example)| *example);
    Some(match example {
        Some(example) if !help.contains("for example") => {
            format!("{meta}: {help}, for example {example}")
        }
        _ => format!("{meta}: {help}"),
    })
}

fn option_form(option: &Opt) -> Option<String> {
    form(option.value, option.meta, option.help)
}

fn literals(meta: &str) -> String {
    meta.split('|')
        .filter(|word| {
            !word.is_empty()
                && word
                    .chars()
                    .all(|character| character.is_ascii_lowercase() || character == '-')
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn names(option: &Opt) -> Vec<&'static str> {
    std::iter::once(option.long).chain(option.short).collect()
}

fn valued(command: &Command) -> Vec<&'static str> {
    command
        .options(true)
        .into_iter()
        .filter(|option| option.arity != Arity::Flag)
        .flat_map(names)
        .collect()
}

fn subcommands(command: &Command) -> Vec<&'static str> {
    command
        .children()
        .into_iter()
        .filter(|child| !child.hidden && child.available)
        .map(|child| child.path[child.path.len() - 1])
        .collect()
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn operands(value: Value) -> bool {
    matches!(value, Value::JobId(_) | Value::JobIdSet(_) | Value::Attempt)
}

fn label(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "explain" | "target" => ("targets", "Job, Queue oder Gruppe"),
        "queue" => ("queues", "Queue"),
        "group" => ("groups", "Gruppe"),
        "object" => ("objects", "Queue oder Gruppe"),
        "net" | "netns" | "netprofile" | "netname" => ("networks", "network"),
        "profile" => ("profiles", "execution profile"),
        "class" => ("classes", "scheduling class"),
        "host" => ("hosts", "host"),
        "label" => ("labels", "label"),
        "session" => ("sessions", "session"),
        "device" | "iomax" | "ioweight" | "iobfq" => ("devices", "device"),
        "attempt" => ("attempts", "attempt"),
        "monitor" => ("monitors", "monitor"),
        "operation" => ("operations", "resource update"),
        kind if JOB_KINDS.contains(&kind) => ("jobs", "Job"),
        _ => ("values", "value"),
    }
}

fn bash_source(value: Value, meta: &str) -> Option<String> {
    if let Some(words) = words(value) {
        return Some(format!("compgen -W {} -- \"$cur\"", quote(&words)));
    }
    if let Some(kind) = dynamic(value) {
        let extra = if operands(value) {
            " $(_job_operands)"
        } else {
            ""
        };
        let asked = format!("\"${{words[0]}}\" __complete {kind} \"$cur\"{extra} 2>/dev/null");
        let literals = literals(meta);
        return Some(if literals.is_empty() {
            asked
        } else {
            format!("compgen -W {} -- \"$cur\"; {asked}", quote(&literals))
        });
    }
    match value {
        Value::File => Some("compgen -f -- \"$cur\"".to_owned()),
        Value::Dir => Some("compgen -d -- \"$cur\"".to_owned()),
        Value::Program => Some("compgen -c -- \"$cur\"".to_owned()),
        _ => None,
    }
}

fn arms(lines: &mut Vec<String>, indent: &str, bodies: &[(String, Vec<String>)]) {
    let mut merged: Vec<(String, Vec<String>)> = Vec::new();
    for (body, patterns) in bodies {
        match merged.iter_mut().find(|(known, _)| known == body) {
            Some((_, known)) => known.extend(patterns.iter().cloned()),
            None => merged.push((body.clone(), patterns.clone())),
        }
    }
    for (body, patterns) in merged {
        lines.push(format!("{indent}{}) {body} ;;", patterns.join("|")));
    }
}

fn fill(sources: &[String]) -> String {
    let files = sources
        .iter()
        .any(|source| source.starts_with("compgen -f") || source.starts_with("compgen -d"));
    format!(
        "mapfile -t COMPREPLY < <({}); _job_trim{}",
        sources.join("; "),
        if files {
            "; compopt -o filenames 2>/dev/null"
        } else {
            ""
        }
    )
}

const BASH_HEAD: &str = r#"# Generated by `job completion bash` from the shared command definition.
# Change crates/job/src/commands/table.rs, then write this file again.
_job_trim() {
    local index breaks=${COMP_WORDBREAKS:- } head
    COMPREPLY=("${COMPREPLY[@]%%$'\t'*}")
    if [[ ${#COMPREPLY[@]} == 1 && ${COMPREPLY[0]} == *[=:,] ]]; then
        compopt -o nospace 2>/dev/null
    fi
    head=${cur%"${cur##*[$breaks]}"}
    [[ $head == *[@$] ]] && head=${head%?}
    if [[ -n $head ]]; then
        for index in "${!COMPREPLY[@]}"; do
            COMPREPLY[index]=${COMPREPLY[index]#"$head"}
        done
    fi
    compopt -o nosort 2>/dev/null
    return 0
}
_job_operands() {
    local index=$first word
    while (( index < cword )); do
        word=${words[index]}
        if [[ $word == -* ]]; then
            case " $valued " in *" $word "*) index=$((index + 1)) ;; esac
        else
            printf '%s\n' "$word"
        fi
        index=$((index + 1))
    done
}
_job_command() {
    local offset
    if declare -F _comp_command_offset >/dev/null || declare -F _command_offset >/dev/null; then
        for (( offset = 1; offset < COMP_CWORD; offset++ )); do
            [[ ${COMP_WORDS[offset]} == -- ]] && break
        done
        if declare -F _comp_command_offset >/dev/null; then
            _comp_command_offset $((offset + 1))
        else
            _command_offset $((offset + 1))
        fi
        return
    fi
    if (( cword == $1 + 1 )); then
        mapfile -t COMPREPLY < <(compgen -c -- "$cur")
    else
        mapfile -t COMPREPLY < <(compgen -f -- "$cur")
        compopt -o filenames 2>/dev/null
    fi
}
_job_complete() {
    local cur prev key first count index word opts valued line cword dashes=0
    local -a words
    line=${COMP_LINE:0:COMP_POINT}
    read -r -a words <<< "$line"
    [[ -z $line || $line == *[[:space:]] ]] && words+=("")
    cword=$(( ${#words[@]} - 1 ))
    (( cword >= 1 )) || return
    cur=${words[cword]}
    prev=${words[cword-1]}
    COMPREPLY=()
    for (( index = 1; index < cword; index++ )); do
        if [[ ${words[index]} == -- ]]; then
            dashes=$index
            break
        fi
    done
    if (( cword == 1 )); then
        mapfile -t COMPREPLY < <(compgen -W @TOP@ -- "$cur")
        return
    fi
    local found
    if (( ! dashes )) && found=$("${words[0]}" __complete line "${words[@]:1:cword-1}" "$cur" 2>/dev/null); then
        [[ -n $found ]] && mapfile -t COMPREPLY <<< "$found"
        _job_trim
        return
    fi
    key=${words[1]}
    case "$key" in
@FIRST@
    esac
    first=2
    if (( cword > 2 )); then
        word=${words[2]}
        case "$key $word" in
@SECOND@
        esac
        case "$key $word" in
            @PAIRS@) key="$key $word"; first=3 ;;
        esac
    fi
    if (( dashes )); then
        case "$key" in
            @TRAILING@) _job_command "$dashes" ;;
        esac
        return
    fi
    opts=
    valued=
    case "$key" in"#;

fn bash() -> String {
    let commands = completed();
    let top: Vec<&str> = commands
        .iter()
        .filter(|command| command.path.len() == 1)
        .map(|command| command.path[0])
        .chain(
            super::table::GLOBAL
                .options
                .iter()
                .map(|option| option.long),
        )
        .collect();
    let pairs: Vec<String> = commands
        .iter()
        .filter(|command| command.path.len() == 2)
        .map(|command| quote(&command.name()))
        .collect();
    let trailing: Vec<String> = commands
        .iter()
        .filter(|command| command.trailing_command)
        .map(|command| quote(&command.name()))
        .collect();
    let first: Vec<String> = shortened(0)
        .into_iter()
        .map(|(_, short, long)| format!("        {}) key={} ;;", quote(short), quote(long)))
        .collect();
    let second: Vec<String> = shortened(1)
        .into_iter()
        .map(|(parent, short, long)| {
            format!(
                "            {}) word={} ;;",
                quote(&format!("{parent} {short}")),
                quote(long)
            )
        })
        .collect();
    let mut lines: Vec<String> = BASH_HEAD
        .replace("@FIRST@", &first.join("\n"))
        .replace("@SECOND@", &second.join("\n"))
        .replace("@TOP@", &quote(&top.join(" ")))
        .replace("@PAIRS@", &pairs.join("|"))
        .replace("@TRAILING@", &trailing.join("|"))
        .lines()
        .map(str::to_owned)
        .collect();
    let lists: Vec<(String, Vec<String>)> = commands
        .iter()
        .map(|command| {
            let options: Vec<&str> = command
                .options(true)
                .into_iter()
                .map(|option| option.long)
                .collect();
            (
                format!(
                    "opts={}; valued={}",
                    quote(&options.join(" ")),
                    quote(&valued(command).join(" "))
                ),
                vec![quote(&command.name())],
            )
        })
        .collect();
    arms(&mut lines, "        ", &lists);
    lines.push("    esac".to_owned());
    let mut sources: BTreeMap<&str, Vec<Option<String>>> = BTreeMap::new();
    for command in &commands {
        for option in command.options(true) {
            if option.arity != Arity::Flag {
                for name in names(option) {
                    let known = sources.entry(name).or_default();
                    let source = bash_source(option.value, option.meta);
                    if !known.contains(&source) {
                        known.push(source);
                    }
                }
            }
        }
    }
    let mut values: Vec<(String, Vec<String>)> = Vec::new();
    for command in &commands {
        for option in command.options(true) {
            let Some(source) = bash_source(option.value, option.meta) else {
                continue;
            };
            if option.arity == Arity::Flag {
                continue;
            }
            for name in names(option) {
                let pattern = if sources[name].len() == 1 {
                    format!("*:{name}")
                } else {
                    quote(&format!("{}:{name}", command.name()))
                };
                match values.iter_mut().find(|(known, _)| *known == source) {
                    Some((_, patterns)) => {
                        if !patterns.contains(&pattern) {
                            patterns.push(pattern);
                        }
                    }
                    None => values.push((source.clone(), vec![pattern])),
                }
            }
        }
    }
    lines.extend([
        "    case \" $valued \" in".to_owned(),
        "        *\" $prev \"*)".to_owned(),
        "            case \"$key:$prev\" in".to_owned(),
    ]);
    let values: Vec<(String, Vec<String>)> = values
        .into_iter()
        .map(|(source, patterns)| (fill(&[source]), patterns))
        .collect();
    arms(&mut lines, "                ", &values);
    lines.extend([
        "            esac".to_owned(),
        "            return ;;".to_owned(),
        "    esac".to_owned(),
        "    if [[ $cur == -* ]]; then".to_owned(),
        "        mapfile -t COMPREPLY < <(compgen -W \"$opts\" -- \"$cur\")".to_owned(),
        "        return".to_owned(),
        "    fi".to_owned(),
        "    count=0".to_owned(),
        "    index=$first".to_owned(),
        "    while (( index < cword )); do".to_owned(),
        "        word=${words[index]}".to_owned(),
        "        if [[ $word == -* ]]; then".to_owned(),
        "            case \" $valued \" in *\" $word \"*) index=$((index + 1)) ;; esac".to_owned(),
        "        else".to_owned(),
        "            count=$((count + 1))".to_owned(),
        "        fi".to_owned(),
        "        index=$((index + 1))".to_owned(),
        "    done".to_owned(),
        "    case \"$key:$count\" in".to_owned(),
    ]);
    let mut exact: Vec<(String, Vec<String>)> = Vec::new();
    let mut open: Vec<(String, Vec<String>)> = Vec::new();
    for command in &commands {
        let children = subcommands(command);
        for (index, operand) in command.operands.iter().enumerate() {
            let mut sources = Vec::new();
            if index == 0 && !children.is_empty() {
                sources.push(format!(
                    "compgen -W {} -- \"$cur\"",
                    quote(&children.join(" "))
                ));
            }
            sources.extend(bash_source(operand.value, operand.name));
            if sources.is_empty() {
                continue;
            }
            exact.push((
                fill(&sources),
                vec![quote(&format!("{}:{index}", command.name()))],
            ));
            if operand.repeat {
                open.push((
                    fill(&sources),
                    vec![format!("{}*", quote(&format!("{}:", command.name())))],
                ));
            }
        }
        if command.operands.is_empty() && !children.is_empty() {
            exact.push((
                fill(&[format!(
                    "compgen -W {} -- \"$cur\"",
                    quote(&children.join(" "))
                )]),
                vec![quote(&format!("{}:0", command.name()))],
            ));
        }
    }
    arms(&mut lines, "        ", &exact);
    arms(&mut lines, "        ", &open);
    lines.extend([
        "    esac".to_owned(),
        "}".to_owned(),
        "complete -F _job_complete job".to_owned(),
    ]);
    lines.join("\n")
}

fn fish_keys(commands: &[&Command]) -> String {
    commands
        .iter()
        .map(|command| {
            if command.path.len() == 1 {
                command.path[0].to_owned()
            } else {
                format!("\"{}\"", command.name())
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn fish_source(value: Value, meta: &str) -> String {
    if let Some(words) = words(value) {
        return format!(" -x -a {}", quote(&words));
    }
    if let Some(kind) = dynamic(value) {
        let literals = literals(meta);
        let joined = if literals.is_empty() {
            String::new()
        } else {
            format!("{literals} ")
        };
        let extra = if operands(value) {
            " (__job_operands)"
        } else {
            ""
        };
        return format!(" -x -a '{joined}(__job_candidates {kind}{extra})'");
    }
    match value {
        Value::File => " -r -F".to_owned(),
        Value::Dir => " -x -a '(__fish_complete_directories)'".to_owned(),
        Value::Program => " -x -a '(__fish_complete_command)'".to_owned(),
        _ => " -x".to_owned(),
    }
}

fn fish() -> String {
    let commands = completed();
    let pairs: Vec<String> = commands
        .iter()
        .filter(|command| command.path.len() == 2)
        .map(|command| quote(&command.name()))
        .collect();
    let mut every: Vec<&str> = Vec::new();
    for command in &commands {
        for name in valued(command) {
            if !every.contains(&name) {
                every.push(name);
            }
        }
    }
    let mut lines: Vec<String> = [
        "# Generated by `job completion fish` from the shared command definition.",
        "# Change crates/job/src/commands/table.rs, then write this file again.",
    ]
    .map(str::to_owned)
    .to_vec();
    lines.push(format!("set -g __job_pairs {}", pairs.join(" ")));
    lines.push(format!("set -g __job_valued {}", every.join(" ")));
    let trailing: Vec<String> = commands
        .iter()
        .filter(|command| command.trailing_command)
        .map(|command| quote(&command.name()))
        .collect();
    lines.push(format!("set -g __job_trailing {}", trailing.join(" ")));
    lines.push("function __job_long".to_owned());
    lines.push("    switch \"$argv[1]:$argv[2]\"".to_owned());
    for (parent, short, long) in shortened(0).into_iter().chain(shortened(1)) {
        lines.push(format!(
            "        case {}",
            quote(&format!("{parent}:{short}"))
        ));
        lines.push(format!("            echo {long}"));
    }
    lines.push("        case '*'".to_owned());
    lines.push("            echo $argv[2]".to_owned());
    lines.push("    end".to_owned());
    lines.push("end".to_owned());
    lines.extend(
        [
            "function __job_key",
            "    set -l words (commandline -opc)",
            "    set -e words[1]",
            "    test (count $words) -ge 1; or return",
            "    set -l first (__job_long '' $words[1])",
            "    if test (count $words) -ge 2",
            "        set -l pair \"$first \"(__job_long $first $words[2])",
            "        if contains -- $pair $__job_pairs",
            "            echo $pair",
            "            return",
            "        end",
            "    end",
            "    echo $first",
            "end",
            "function __job_in",
            "    contains -- -- (commandline -opc); and return 1",
            "    string match -q -- '--*=*' (commandline -ct); and return 1",
            "    set -l key (__job_key)",
            "    test -n \"$key\"; and contains -- $key $argv",
            "end",
            "function __job_count",
            "    set -l words (commandline -opc)",
            "    set -e words[1]",
            "    set -l index (math (count (string split ' ' -- (__job_key))) + 1)",
            "    set -l count 0",
            "    while test $index -le (count $words)",
            "        if string match -q -- '-*' $words[$index]",
            "            if contains -- $words[$index] $__job_valued",
            "                set index (math $index + 1)",
            "            end",
            "        else",
            "            set count (math $count + 1)",
            "        end",
            "        set index (math $index + 1)",
            "    end",
            "    echo $count",
            "end",
            "function __job_operand",
            "    __job_in $argv[3..]; and test (__job_count) $argv[1] $argv[2]",
            "end",
            "function __job_operands",
            "    set -l words (commandline -opc)",
            "    set -e words[1]",
            "    set -l index (math (count (string split ' ' -- (__job_key))) + 1)",
            "    while test $index -le (count $words)",
            "        if string match -q -- '-*' $words[$index]",
            "            if contains -- $words[$index] $__job_valued",
            "                set index (math $index + 1)",
            "            end",
            "        else",
            "            echo $words[$index]",
            "        end",
            "        set index (math $index + 1)",
            "    end",
            "end",
            "function __job_after",
            "    contains -- -- (commandline -opc); and contains -- (__job_key) $__job_trailing",
            "end",
            "function __job_command",
            "    set -l words (commandline -opc)",
            "    set -l index (contains -i -- -- $words)",
            "    set -e words[1..$index]",
            "    set -l token (commandline -ct)",
            "    complete -C (string join ' ' -- (string escape -- $words) \"$token\")",
            "end",
            "function __job_candidates",
            "    set -l kind $argv[1]",
            "    set -e argv[1]",
            "    set -l token (commandline -ct)",
            "    command job __complete $kind \"$token\" $argv 2>/dev/null",
            "end",
            "function __job_line_words",
            "    set -l words (commandline -opc)",
            "    set -e words[1]",
            "    command job __complete line $words (commandline -ct) 2>/dev/null",
            "end",
            "function __job_new",
            "    set -l words (commandline -opc)",
            "    test (count $words) -ge 2; or return 1",
            "    set -e words[1]",
            "    command job __complete line $words '' >/dev/null 2>/dev/null",
            "end",
            "complete -c job -f",
            "complete -c job -n __job_new -x -a '(__job_line_words)'",
            "complete -c job -n __job_after -x -a '(__job_command)'",
        ]
        .map(str::to_owned),
    );
    for command in commands.iter().filter(|command| command.path.len() == 1) {
        lines.push(format!(
            "complete -c job -n 'test (count (commandline -opc)) -eq 1' -a {} -d {}",
            command.path[0],
            quote(command.summary)
        ));
    }
    for option in super::table::GLOBAL.options {
        lines.push(format!(
            "complete -c job -n 'test (count (commandline -opc)) -eq 1' -l {} -d {}",
            option.long.trim_start_matches('-'),
            quote(option.help)
        ));
    }
    for command in &commands {
        for child in command.children() {
            if !child.hidden && child.available {
                lines.push(format!(
                    "complete -c job -n '__job_operand -eq 0 {}' -a {} -d {}",
                    fish_keys(&[command]),
                    child.path[child.path.len() - 1],
                    quote(child.summary)
                ));
            }
        }
    }
    let mut options: Vec<(&Opt, Vec<&Command>)> = Vec::new();
    for command in &commands {
        for option in command.options(true) {
            match options.iter_mut().find(|(known, _)| *known == option) {
                Some((_, users)) => users.push(command),
                None => options.push((option, vec![command])),
            }
        }
    }
    for (option, users) in options {
        let mut line = format!(
            "complete -c job -n '__job_in {}' -l {}",
            fish_keys(&users),
            option.long.trim_start_matches('-')
        );
        if let Some(short) = option.short {
            line.push_str(&format!(" -s {}", short.trim_start_matches('-')));
        }
        if option.arity != Arity::Flag {
            let source = fish_source(option.value, option.meta);
            if source.contains(" -a ") {
                lines.push(format!("{line}{source}"));
                line.push_str(" -x");
            } else {
                line.push_str(&source);
            }
        }
        let text = if option.arity == Arity::Flag {
            None
        } else {
            option_form(option)
        };
        line.push_str(&format!(
            " -d {}",
            quote(text.as_deref().unwrap_or(option.help))
        ));
        lines.push(line);
    }
    let mut operands: Vec<(Place, Vec<&Command>)> = Vec::new();
    for command in &commands {
        for (index, operand) in command.operands.iter().enumerate() {
            let source = fish_source(operand.value, operand.name);
            if source == " -x" {
                continue;
            }
            let place = (
                if operand.repeat { "-ge" } else { "-eq" },
                index,
                source.replace(" -x", "").replace(" -r", ""),
            );
            match operands.iter_mut().find(|(known, _)| *known == place) {
                Some((_, users)) => users.push(command),
                None => operands.push((place, vec![command])),
            }
        }
    }
    for ((comparison, index, source), users) in operands {
        lines.push(format!(
            "complete -c job -n '__job_operand {comparison} {index} {}'{source}",
            fish_keys(&users)
        ));
    }
    lines.join("\n")
}

fn zsh_source(value: Value, meta: &str, form: Option<String>) -> Option<String> {
    let explanation = quote(form.as_deref().unwrap_or(""));
    if let Some(words) = words(value) {
        let quoted: Vec<String> = words.split(' ').map(quote).collect();
        return Some(format!("_job_words {explanation} {}", quoted.join(" ")));
    }
    if let Some(kind) = dynamic(value) {
        let (tag, name) = label(kind);
        let extra = if operands(value) {
            " ${(f)\"$(_job_operands)\"}"
        } else {
            ""
        };
        return Some(format!(
            "_job_values {tag} {} {explanation} {} {kind}{extra}",
            quote(form.as_deref().unwrap_or(name)),
            quote(&literals(meta))
        ));
    }
    match value {
        Value::File => Some("_files".to_owned()),
        Value::Dir => Some("_files -/".to_owned()),
        Value::Program => Some("_command_names -e".to_owned()),
        _ => form.map(|form| format!("_message -r {}", quote(&form))),
    }
}

fn described(name: &str, text: &str) -> String {
    quote(&format!("{}:{text}", name.replace(':', "\\:")))
}

fn zsh() -> String {
    let commands = completed();
    let top: Vec<String> = commands
        .iter()
        .filter(|command| command.path.len() == 1)
        .map(|command| described(command.path[0], command.summary))
        .collect();
    let global: Vec<String> = super::table::GLOBAL
        .options
        .iter()
        .map(|option| described(option.long, option.help))
        .collect();
    let pairs: Vec<String> = commands
        .iter()
        .filter(|command| command.path.len() == 2)
        .map(|command| quote(&command.name()))
        .collect();
    let mut lines: Vec<String> = [
        "#compdef job",
        "# Generated by `job completion zsh` from the shared command definition.",
        "# Change crates/job/src/commands/table.rs, then write this file again.",
        "_job_words() {",
        "    local form=$1 word",
        "    local -a closed open explanation",
        "    shift",
        "    [[ -n $form ]] && explanation=(-X \"$form\")",
        "    for word in \"$@\"; do",
        "        if [[ $word == *[=:,] ]]; then open+=(\"$word\"); else closed+=(\"$word\"); fi",
        "    done",
        "    (( $#closed )) && compadd \"${explanation[@]}\" -- \"${closed[@]}\"",
        "    (( $#open )) && compadd -S '' \"${explanation[@]}\" -- \"${open[@]}\"",
        "    return 0",
        "}",
        "_job_values() {",
        "    local tag=$1 descr=$2 form=$3 kind=$5 line value shown",
        "    local -a lines closed open closedshown openshown expl",
        "    integer width=0",
        "    lines=(${=4})",
        "    shift 5",
        "    lines+=(${(f)\"$($words[1] __complete $kind \"$PREFIX\" \"$@\" 2>/dev/null)\"})",
        "    for line in $lines; do",
        "        value=${line%%$'\\t'*}",
        "        (( $#value > width )) && width=$#value",
        "    done",
        "    for line in $lines; do",
        "        value=${line%%$'\\t'*}",
        "        [[ -n $value ]] || continue",
        "        shown=$value",
        "        [[ $line == *$'\\t'* ]] && shown=\"${(r:width:)value} -- ${line#*$'\\t'}\"",
        "        if [[ $value == *[=:,] ]]; then",
        "            open+=(\"$value\"); openshown+=(\"$shown\")",
        "        else",
        "            closed+=(\"$value\"); closedshown+=(\"$shown\")",
        "        fi",
        "    done",
        "    (( $#closed )) && _wanted -V $tag expl \"$descr\" compadd -l -d closedshown -- \"${closed[@]}\"",
        "    (( $#open )) && _wanted -V $tag expl \"$descr\" compadd -l -S '' -d openshown -- \"${open[@]}\"",
        "    (( $#closed + $#open )) || { [[ -n $form ]] && _message -r \"$form\" }",
        "    return 0",
        "}",
        "_job_operands() {",
        "    local word",
        "    integer index=$first",
        "    while (( index < CURRENT )); do",
        "        word=$words[index]",
        "        if [[ $word == -* ]]; then",
        "            (( ${valued[(Ie)$word]} )) && (( index++ ))",
        "        else",
        "            print -r -- $word",
        "        fi",
        "        (( index++ ))",
        "    done",
        "}",
        "_job() {",
        "    local key prev word",
        "    local -a opts valued choices",
        "    integer first count index",
        "    index=2",
        "    while (( index < CURRENT )); do",
        "        if [[ $words[index] == -- ]]; then",
        "            shift $index words",
        "            (( CURRENT -= index ))",
        "            _normal",
        "            return",
        "        fi",
        "        (( index++ ))",
        "    done",
        "    if (( CURRENT == 2 )); then",
        "        if [[ $PREFIX == -* ]]; then",
    ]
    .map(str::to_owned)
    .to_vec();
    lines.push(format!("            choices=({})", global.join(" ")));
    lines.push("            _describe -t options 'job option' choices".to_owned());
    lines.push("        else".to_owned());
    lines.push(format!("            choices=({})", top.join(" ")));
    lines.push("            _describe -t commands 'job command' choices".to_owned());
    lines.extend(
        [
            "        fi",
            "        return",
            "    fi",
            "    local found",
            "    if found=$($words[1] __complete line \"${(@)words[2,CURRENT-1]}\" \"$PREFIX\" 2>/dev/null); then",
            "        local -a lines vals",
            "        local entry",
            "        lines=(${(f)found})",
            "        for entry in $lines; do vals+=(\"${entry%%$'\\t'*}\"); done",
            "        (( $#vals )) && compadd -- \"${vals[@]}\"",
            "        return 0",
            "    fi",
            "    key=$words[2]",
            "    case \"$key\" in",
        ]
        .map(str::to_owned),
    );
    for (_, short, long) in shortened(0) {
        lines.push(format!("        {}) key={} ;;", quote(short), quote(long)));
    }
    lines.extend(
        [
            "    esac",
            "    first=3",
            "    if (( CURRENT > 3 )); then",
            "        word=$words[3]",
            "        case \"$key $word\" in",
        ]
        .map(str::to_owned),
    );
    for (parent, short, long) in shortened(1) {
        lines.push(format!(
            "            {}) word={} ;;",
            quote(&format!("{parent} {short}")),
            quote(long)
        ));
    }
    lines.extend(["        esac", "        case \"$key $word\" in"].map(str::to_owned));
    lines.push(format!(
        "            {}) key=\"$key $word\"; first=4 ;;",
        pairs.join("|")
    ));
    lines.extend(
        [
            "        esac",
            "    fi",
            "    prev=$words[CURRENT-1]",
            "    case \"$key\" in",
        ]
        .map(str::to_owned),
    );
    let lists: Vec<(String, Vec<String>)> = commands
        .iter()
        .map(|command| {
            let options: Vec<String> = command
                .options(true)
                .into_iter()
                .map(|option| described(option.long, option.help))
                .collect();
            (
                format!(
                    "opts=({}); valued=({})",
                    options.join(" "),
                    valued(command).join(" ")
                ),
                vec![quote(&command.name())],
            )
        })
        .collect();
    arms(&mut lines, "        ", &lists);
    lines.push("    esac".to_owned());
    let mut sources: BTreeMap<&str, Vec<Option<String>>> = BTreeMap::new();
    for command in &commands {
        for option in command.options(true) {
            if option.arity != Arity::Flag {
                for name in names(option) {
                    let known = sources.entry(name).or_default();
                    let source = zsh_source(option.value, option.meta, option_form(option));
                    if !known.contains(&source) {
                        known.push(source);
                    }
                }
            }
        }
    }
    let mut values: Vec<(String, Vec<String>)> = Vec::new();
    for command in &commands {
        for option in command.options(true) {
            let Some(source) = zsh_source(option.value, option.meta, option_form(option)) else {
                continue;
            };
            if option.arity == Arity::Flag {
                continue;
            }
            for name in names(option) {
                let pattern = if sources[name].len() == 1 {
                    format!("*:{name}")
                } else {
                    quote(&format!("{}:{name}", command.name()))
                };
                match values.iter_mut().find(|(known, _)| *known == source) {
                    Some((_, patterns)) => {
                        if !patterns.contains(&pattern) {
                            patterns.push(pattern);
                        }
                    }
                    None => values.push((source.clone(), vec![pattern])),
                }
            }
        }
    }
    lines.extend(
        [
            "    if (( ${valued[(Ie)$prev]} )); then",
            "        case \"$key:$prev\" in",
        ]
        .map(str::to_owned),
    );
    arms(&mut lines, "            ", &values);
    lines.extend(
        [
            "        esac",
            "        return",
            "    fi",
            "    if [[ $PREFIX == -* ]]; then",
            "        _describe -t options 'option' opts",
            "        return",
            "    fi",
            "    count=0",
            "    index=$first",
            "    while (( index < CURRENT )); do",
            "        word=$words[index]",
            "        if [[ $word == -* ]]; then",
            "            (( ${valued[(Ie)$word]} )) && (( index++ ))",
            "        else",
            "            (( count++ ))",
            "        fi",
            "        (( index++ ))",
            "    done",
            "    case \"$key:$count\" in",
        ]
        .map(str::to_owned),
    );
    let mut exact: Vec<(String, Vec<String>)> = Vec::new();
    let mut open: Vec<(String, Vec<String>)> = Vec::new();
    for command in &commands {
        let children: Vec<String> = command
            .children()
            .into_iter()
            .filter(|child| !child.hidden && child.available)
            .map(|child| described(child.path[child.path.len() - 1], child.summary))
            .collect();
        let offer = format!(
            "choices=({}); _describe -t commands 'subcommand' choices",
            children.join(" ")
        );
        for (index, operand) in command.operands.iter().enumerate() {
            let mut sources = Vec::new();
            if index == 0 && !children.is_empty() {
                sources.push(offer.clone());
            }
            sources.extend(zsh_source(
                operand.value,
                operand.name,
                form(operand.value, operand.name, operand.help),
            ));
            if sources.is_empty() {
                continue;
            }
            exact.push((
                sources.join("; "),
                vec![quote(&format!("{}:{index}", command.name()))],
            ));
            if operand.repeat {
                open.push((
                    sources.join("; "),
                    vec![format!("{}*", quote(&format!("{}:", command.name())))],
                ));
            }
        }
        if command.operands.is_empty() && !children.is_empty() {
            exact.push((offer, vec![quote(&format!("{}:0", command.name()))]));
        }
    }
    arms(&mut lines, "        ", &exact);
    arms(&mut lines, "        ", &open);
    lines.extend([
        "    esac".to_owned(),
        "}".to_owned(),
        "_job \"$@\"".to_owned(),
    ]);
    lines.join("\n")
}

pub fn script(command: &Command, args: &[String]) -> Result<ExitCode, String> {
    match args {
        [shell] if shell == "bash" => println!("{}", bash()),
        [shell] if shell == "fish" => println!("{}", fish()),
        [shell] if shell == "zsh" => println!("{}", zsh()),
        _ => {
            super::output::usage();
            return Err(help::unreadable(command, &args.join(" ")));
        }
    }
    Ok(ExitCode::SUCCESS)
}
