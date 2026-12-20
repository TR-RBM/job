use std::process::ExitCode;

mod completion;
mod help;
mod inspect;
mod messages;
pub mod output;
mod sets;
mod table;

pub use help::{synopsis, table};
pub use messages::{german, message, message_in};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Jobs {
    Unended,
    Any,
    Ended,
    Held,
    Waiting,
    Running,
    Suspended,
    Active,
    Updatable,
    Terminal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Io {
    Max,
    Weight,
    BfqWeight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value {
    JobId(Jobs),
    JobIdSet(Jobs),
    JobOrPath(Jobs),
    QueuePath,
    GroupPath,
    ObjectPath,
    File,
    Dir,
    Words(&'static [&'static [&'static str]]),
    List {
        kind: &'static str,
        alone: &'static [&'static str],
        items: &'static [&'static str],
    },
    Either(&'static [&'static str]),
    Network,
    NetworkName,
    Profile,
    Class,
    Signal,
    Program,
    Host,
    Label,
    Session,
    Device,
    IoDevice(Io),
    Attempt,
    Monitor,
    Operation,
    Service,
    Image,
    Integration,
    Key,
    User,
    Mandate,
    Change,
    SystemImage,
    ImagePackage,
    Partition,
    Package,
    Free,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arity {
    Flag,
    One,
    Many,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opt {
    pub long: &'static str,
    pub short: Option<&'static str>,
    pub arity: Arity,
    pub value: Value,
    pub meta: &'static str,
    pub help: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Group {
    pub heading: &'static str,
    pub legacy: bool,
    pub options: &'static [Opt],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Operand {
    pub name: &'static str,
    pub value: Value,
    pub required: bool,
    pub repeat: bool,
    pub help: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Section {
    Execution,
    Interaction,
    Inspection,
    Organization,
    Administration,
    Legacy,
    Internal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    Dispatch,
    Parser,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command {
    pub path: &'static [&'static str],
    pub short: Option<&'static str>,
    pub section: Section,
    pub summary: &'static str,
    pub groups: &'static [Group],
    pub operands: &'static [Operand],
    pub trailing_command: bool,
    pub end_of_options: bool,
    pub check: Check,
    pub exits: &'static [(&'static str, &'static str)],
    pub kind: Option<&'static str>,
    pub available: bool,
    pub hidden: bool,
    pub notes: &'static [&'static str],
}

impl Command {
    pub fn name(&self) -> String {
        self.path.join(" ")
    }

    pub fn short_name(&self) -> Option<String> {
        let words: Vec<&str> = (1..=self.path.len())
            .map(|depth| {
                all()
                    .find(|known| known.path == &self.path[..depth])
                    .and_then(|known| known.short)
                    .unwrap_or(self.path[depth - 1])
            })
            .collect();
        (words != self.path).then(|| words.join(" "))
    }

    pub fn groups(&self) -> Vec<&'static Group> {
        let mut groups: Vec<&'static Group> = self.groups.iter().collect();
        if self.kind.is_some_and(output::tabular) {
            groups.push(&table::FORMAT_TSV);
        } else if self.kind.is_some() {
            groups.push(&table::FORMAT);
        }
        groups.push(&table::HELP);
        groups
    }

    pub fn options(&self, legacy: bool) -> Vec<&'static Opt> {
        let mut options: Vec<&'static Opt> = Vec::new();
        for group in self.groups() {
            if group.legacy && !legacy {
                continue;
            }
            for option in group.options {
                if !options.iter().any(|known| known.long == option.long) {
                    options.push(option);
                }
            }
        }
        options
    }

    fn option(&self, word: &str, legacy: bool) -> Option<&'static Opt> {
        self.options(legacy)
            .into_iter()
            .find(|option| option.long == word || option.short == Some(word))
    }

    pub fn children(&self) -> Vec<&'static Command> {
        all()
            .filter(|command| {
                command.path.len() == self.path.len() + 1 && command.path.starts_with(self.path)
            })
            .collect()
    }
}

pub fn all() -> impl Iterator<Item = &'static Command> {
    table::COMMANDS
        .iter()
        .chain(table::QUEUE.iter())
        .chain(table::GROUP.iter())
        .chain(table::PRESETS.iter())
        .chain(table::INTEGRATION.iter())
}

pub fn resolve(words: &[String]) -> Option<&'static Command> {
    all()
        .filter(|command| {
            command.path.len() <= words.len()
                && command
                    .path
                    .iter()
                    .zip(words)
                    .all(|(name, word)| name == word)
        })
        .max_by_key(|command| command.path.len())
}

fn named(words: &[String], depth: usize, word: &str) -> Option<&'static Command> {
    let below = |command: &&'static Command| {
        command.path.len() == depth + 1
            && command
                .path
                .iter()
                .zip(&words[..depth])
                .all(|(name, word)| name == word)
    };
    all()
        .filter(below)
        .find(|command| command.path[depth] == word)
        .or_else(|| {
            all()
                .filter(below)
                .find(|command| command.short == Some(word))
        })
}

fn canonical(words: &[String]) -> Vec<String> {
    let mut words = words.to_vec();
    let mut depth = 0;
    while depth < words.len() {
        let Some(command) = named(&words, depth, &words[depth]) else {
            break;
        };
        words[depth] = command.path[depth].to_owned();
        depth += 1;
    }
    words
}

pub fn spelled_out(words: &[String]) -> Vec<String> {
    let mut words = canonical(words);
    let Some(command) = resolve(&words) else {
        return words;
    };
    let start = command.path.len();
    if command.check != Check::None {
        let long: Vec<(usize, &'static str)> = scan(command, &words[start..], true)
            .into_iter()
            .filter_map(|token| match token {
                Token::Option { option, at, .. }
                    if option.short == Some(words[start + at].as_str()) =>
                {
                    Some((start + at, option.long))
                }
                _ => None,
            })
            .collect();
        for (at, name) in long {
            words[at] = name.to_owned();
        }
    }
    if command.path == ["help"] {
        let asked = canonical(&words[start..]);
        words.truncate(start);
        words.extend(asked);
    }
    words
}

enum Token<'a> {
    Option {
        option: &'static Opt,
        value: Option<&'a str>,
        at: usize,
    },
    Missing(&'static Opt),
    Unknown(&'a str),
    Operand(&'a str),
    End,
}

fn scan<'a>(command: &Command, args: &'a [String], legacy: bool) -> Vec<Token<'a>> {
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let word = args[index].as_str();
        if word == "--" {
            tokens.push(Token::End);
            break;
        }
        if !word.starts_with('-') || word.len() == 1 {
            tokens.push(Token::Operand(word));
            index += 1;
            continue;
        }
        let Some(option) = command.option(word, legacy) else {
            tokens.push(Token::Unknown(word));
            index += 1;
            continue;
        };
        if option.arity == Arity::Flag {
            tokens.push(Token::Option {
                option,
                value: None,
                at: index,
            });
            index += 1;
            continue;
        }
        match args.get(index + 1) {
            Some(value) => tokens.push(Token::Option {
                option,
                value: Some(value.as_str()),
                at: index,
            }),
            None => tokens.push(Token::Missing(option)),
        }
        index += 2;
    }
    tokens
}

fn wants_help(command: &Command, args: &[String]) -> bool {
    if command.check == Check::None {
        return args
            .first()
            .is_some_and(|word| word == "--help" || word == "-h");
    }
    scan(command, args, true).iter().any(
        |token| matches!(token, Token::Option { option, .. } if option.long == table::HELP_OPTION),
    )
}

pub fn check(prefix: &[&str], args: &[String]) -> Result<(), String> {
    let words: Vec<String> = prefix
        .iter()
        .map(|word| (*word).to_owned())
        .chain(args.iter().cloned())
        .collect();
    let Some(command) = resolve(&words) else {
        return Ok(());
    };
    if command.check == Check::None {
        return Ok(());
    }
    validate(command, &words[command.path.len()..])
}

pub fn check_object(kind: crate::objects::Kind, args: &[String]) -> Result<(), String> {
    check(
        &[match kind {
            crate::objects::Kind::Queue => "queue",
            crate::objects::Kind::Group => "group",
        }],
        args,
    )
}

pub fn listed(path: &[&str], flags: &[&str]) -> Result<(), String> {
    let words: Vec<String> = path.iter().map(|word| (*word).to_owned()).collect();
    let Some(command) = resolve(&words) else {
        return Ok(());
    };
    let flags: Vec<String> = flags.iter().map(|word| (*word).to_owned()).collect();
    let unknown = scan(command, &flags, true)
        .into_iter()
        .find_map(|token| match token {
            Token::Unknown(word) => Some(word.to_owned()),
            _ => None,
        });
    match unknown {
        Some(word) => {
            output::usage();
            let options: Vec<&str> = command
                .options(true)
                .into_iter()
                .map(|option| option.long)
                .collect();
            Err(text(
                "unknown option `{word}` for job {command}; it takes {options}; see job {command} --help",
                command,
                &word,
            )
            .replace("{options}", &options.join(", ")))
        }
        None => Ok(()),
    }
}

fn validate(command: &Command, args: &[String]) -> Result<(), String> {
    let fail = |key: &str, word: &str| {
        output::usage();
        Err(text(key, command, word))
    };
    for token in scan(command, args, false) {
        match token {
            Token::Unknown(word) => {
                return fail(
                    "unknown option `{word}` for job {command}; see job {command} --help",
                    word,
                );
            }
            Token::Missing(option) => {
                return fail(
                    "option `{word}` of job {command} needs a value; see job {command} --help",
                    option.long,
                );
            }
            Token::End if !command.trailing_command && !command.end_of_options => {
                return fail(
                    "job {command} takes no `{word}`; see job {command} --help",
                    "--",
                );
            }
            Token::Option {
                option,
                value: Some(value),
                ..
            } if option.long == table::FORMAT_OPTION
                && !output::formats(command.kind).contains(&value) =>
            {
                return fail(
                    if command.kind.is_some_and(output::tabular) {
                        "`{word}` is not an output format of job {command}; write text, json or tsv"
                    } else {
                        "`{word}` is not an output format of job {command}; write text or json"
                    },
                    value,
                );
            }
            _ => {}
        }
    }
    Ok(())
}

fn misused(command: &Command, args: &[String]) -> bool {
    let tokens = scan(command, args, true);
    if tokens.iter().any(|token| {
        matches!(token, Token::Unknown(_) | Token::Missing(_))
            || (matches!(token, Token::End) && command.end_of_options)
    }) {
        return tokens
            .iter()
            .any(|token| matches!(token, Token::Unknown(_) | Token::Missing(_)));
    }
    let count = tokens
        .iter()
        .filter(|token| matches!(token, Token::Operand(_)))
        .count();
    let least = command
        .operands
        .iter()
        .filter(|operand| operand.required)
        .count();
    let open =
        command.operands.iter().any(|operand| operand.repeat) || !command.children().is_empty();
    count < least || (!open && count > command.operands.len())
}

fn operands<'a>(command: &Command, args: &'a [String]) -> Vec<&'a str> {
    scan(command, args, false)
        .into_iter()
        .filter_map(|token| match token {
            Token::Operand(word) => Some(word),
            _ => None,
        })
        .collect()
}

fn value<'a>(command: &Command, args: &'a [String], long: &str) -> Option<&'a str> {
    scan(command, args, false)
        .into_iter()
        .find_map(|token| match token {
            Token::Option { option, value, .. } if option.long == long => value,
            _ => None,
        })
}

fn values<'a>(command: &Command, args: &'a [String], long: &str) -> Vec<&'a str> {
    scan(command, args, false)
        .into_iter()
        .filter_map(|token| match token {
            Token::Option { option, value, .. } if option.long == long => value,
            _ => None,
        })
        .collect()
}

pub fn given(command: &Command, args: &[String], long: &str) -> bool {
    scan(command, args, false)
        .iter()
        .any(|token| matches!(token, Token::Option { option, .. } if option.long == long))
}

fn text(key: &str, command: &Command, word: &str) -> String {
    message(key)
        .replace("{word}", word)
        .replace("{command}", &command.name())
}

pub fn global_options() -> &'static Group {
    &table::GLOBAL
}

pub fn placed(command: &Command, args: &[String], added: &[&str]) -> Vec<String> {
    let start = command.path.len().min(args.len());
    let rest = &args[start..];
    let mut dropped: Vec<usize> = Vec::new();
    for token in scan(command, rest, true) {
        match token {
            Token::Option {
                option,
                value: Some(value),
                at,
            } if option.long == table::FORMAT_OPTION && output::FORMATS.contains(&value) => {
                dropped.extend([at, at + 1]);
            }
            Token::Option { option, at, .. } if option.long == "--json" => dropped.push(at),
            _ => {}
        }
    }
    let end = rest
        .iter()
        .position(|word| word == "--")
        .unwrap_or(rest.len());
    let mut words: Vec<String> = args[..start].to_vec();
    words.extend(
        rest[..end]
            .iter()
            .enumerate()
            .filter(|(at, _)| !dropped.contains(at))
            .map(|(_, word)| word.clone()),
    );
    for option in added {
        if *option == "--json" || !given(command, rest, option) {
            words.push((*option).to_owned());
        }
    }
    words.extend(rest[end..].iter().cloned());
    words
}

pub fn takes_set(args: &[String]) -> bool {
    resolve(args).is_some_and(|command| sets::routed(command, &args[command.path.len()..]))
}

pub fn arguments() -> Vec<String> {
    output::arguments().to_vec()
}

fn scope(word: &str) -> Option<bool> {
    match word {
        "--system" => Some(true),
        "--user" => Some(false),
        _ => None,
    }
}

fn global(args: &mut Vec<String>) {
    let mut chosen = None;
    while let Some(system) = args.first().and_then(|word| scope(word)) {
        args.remove(0);
        if chosen.is_some_and(|earlier| earlier != system) {
            eprintln!("job: {}", message("--user and --system exclude each other"));
            std::process::exit(i32::from(crate::EXIT_SERVICE_ERROR));
        }
        chosen = Some(system);
    }
    match chosen {
        Some(true) => crate::paths::enter_system_mode(),
        Some(false) => crate::paths::enter_user_mode(),
        None => {}
    }
    if std::env::var_os("JOB_SYSTEM").is_none() && crate::services::root_under_job_init() {
        crate::paths::enter_system_mode();
    }
}

fn rewritten() -> (Vec<String>, Option<&'static str>) {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    global(&mut args);
    if let Some(answer) = crate::grammar::help_request(&args) {
        match answer {
            Ok(text) => {
                println!("{text}");
                std::process::exit(0);
            }
            Err(refusal) => {
                eprintln!("{}: {refusal}", crate::grammar::program());
                std::process::exit(i32::from(crate::EXIT_SERVICE_ERROR));
            }
        }
    }
    if let Some(asked) = crate::grammar::question(&args) {
        let refused = |text: String| -> ! {
            eprintln!("{}: {text}", crate::grammar::program());
            std::process::exit(i32::from(crate::EXIT_SERVICE_ERROR));
        };
        if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            refused(
                message("{line} asks before it acts; add force to act without asking")
                    .replace("{line}", &asked),
            );
        }
        eprint!(
            "{} ",
            message("{line}: type yes to go on:").replace("{line}", &asked)
        );
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err() || answer.trim_end() != "yes" {
            eprintln!(
                "{}: {}",
                crate::grammar::program(),
                message("nothing was done")
            );
            std::process::exit(1);
        }
    }
    let args = match crate::grammar::translated(&args) {
        Ok(Some(earlier)) => earlier,
        Ok(None) => args,
        Err(refusal) => {
            eprintln!("{}: {refusal}", crate::grammar::program());
            std::process::exit(i32::from(crate::EXIT_SERVICE_ERROR));
        }
    };
    let mut args = spelled_out(&args);
    let Some(command) = resolve(&args) else {
        return (args, None);
    };
    let Some(kind) = command.kind else {
        return (args, None);
    };
    let mut selected = None;
    let start = command.path.len();
    let found: Vec<(usize, String)> = scan(command, &args[start..], true)
        .into_iter()
        .filter_map(|token| match token {
            Token::Option {
                option,
                value: Some(value),
                at,
            } if option.long == table::FORMAT_OPTION && output::FORMATS.contains(&value) => {
                Some((start + at, value.to_owned()))
            }
            _ => None,
        })
        .collect();
    let mut plain = given(command, &args[start..], "--json");
    for (at, value) in found.into_iter().rev() {
        args.drain(at..at + 2);
        if value == "json" {
            selected = Some(kind);
            if !plain {
                args.insert(at, "--json".to_owned());
                plain = true;
            }
        }
    }
    (args, selected)
}

pub fn dispatch(args: &[String]) -> Result<Option<ExitCode>, String> {
    let Some(first) = args.first() else {
        eprintln!("{}", help::short());
        return Ok(Some(ExitCode::from(crate::EXIT_SERVICE_ERROR)));
    };
    if first == "--help" || first == "-h" {
        println!("{}", help::short());
        return Ok(Some(ExitCode::SUCCESS));
    }
    let Some(command) = resolve(args) else {
        return Ok(None);
    };
    let rest = &args[command.path.len()..];
    if command.path == ["help"] {
        return help::command(rest);
    }
    if wants_help(command, rest) {
        println!("{}", help::usage(command));
        return Ok(Some(ExitCode::SUCCESS));
    }
    if command.check == Check::Dispatch {
        validate(command, rest)?;
    }
    if command.check != Check::None && misused(command, rest) {
        output::usage();
    }
    if sets::routed(command, rest) {
        return sets::run(command, rest).map(Some);
    }
    match command.path {
        ["completion"] => completion::script(command, rest).map(Some),
        ["__complete"] => Ok(Some(completion::query(rest))),
        ["list"] => inspect::list(command, rest).map(Some),
        ["show"] => inspect::show(command, rest).map(Some),
        ["move"] => inspect::moved(command, rest).map(Some),
        ["explain"] => inspect::explained(command, rest),
        ["queue", "list"] | ["group", "list"] => inspect::objects(command, rest),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::scope;

    #[test]
    fn only_the_two_service_words_choose_a_service() {
        assert_eq!(scope("--system"), Some(true));
        assert_eq!(scope("--user"), Some(false));
        assert_eq!(scope("list"), None);
    }
}
