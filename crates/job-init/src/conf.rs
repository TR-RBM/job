use std::ffi::CString;

use crate::crash::Action;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Text(String),
    List(Vec<String>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Table {
    pub name: Option<String>,
    pub line: usize,
    pub entries: Vec<(String, Value, usize)>,
}

impl Table {
    fn get(&self, key: &str) -> Option<&Value> {
        self.entries
            .iter()
            .find(|(known, _, _)| known == key)
            .map(|(_, value, _)| value)
    }

    pub fn place(&self, file: &str, key: Option<&str>) -> String {
        let mut place = file.to_owned();
        if let Some(kind) = &self.name {
            place.push_str(": ");
            place.push_str(kind);
            if let Some(Value::Text(name)) = self.get("name") {
                place.push_str(&format!(" \"{name}\""));
            }
            place.push_str(&format!(" (line {})", self.line));
        }
        if let Some(key) = key {
            place.push_str(": ");
            place.push_str(key);
            if let Some((_, _, line)) = self.entries.iter().find(|(known, _, _)| known == key) {
                place.push_str(&format!(" (line {line})"));
            }
        }
        place
    }

    fn text(&self, key: &str, file: &str) -> Result<Option<&str>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::Text(text)) => Ok(Some(text.as_str())),
            Some(Value::List(_)) => Err(format!(
                "{}: a quoted text is wanted, not a list",
                self.place(file, Some(key))
            )),
        }
    }

    fn list(&self, key: &str, file: &str) -> Result<Option<&[String]>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::List(items)) => Ok(Some(items.as_slice())),
            Some(Value::Text(_)) => Err(format!(
                "{}: a list such as [\"/path\", \"arg\"] is wanted, not a text",
                self.place(file, Some(key))
            )),
        }
    }
}

fn blank_trimmed(text: &str) -> &str {
    text.trim_matches([' ', '\t'])
}

fn without_comment(text: &str) -> &str {
    let mut quoted = false;
    let mut escaped = false;
    for (at, c) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '#' if !quoted => return blank_trimmed(text.get(..at).unwrap_or(text)),
            _ => {}
        }
    }
    text
}

fn unquote(text: &str, line: usize) -> Result<String, String> {
    let inner = text
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .ok_or_else(|| format!("line {line}: a value must be a quoted text or a list of them"))?;
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                _ => return Err(format!("line {line}: unknown escape in a text")),
            }
        } else if c == '"' {
            return Err(format!(
                "line {line}: a quote inside a text must be escaped"
            ));
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

fn split_list(inner: &str, line: usize) -> Result<Vec<String>, String> {
    let mut pieces = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for c in inner.chars() {
        if escaped {
            current.push(c);
            escaped = false;
            continue;
        }
        match c {
            '\\' if quoted => {
                current.push(c);
                escaped = true;
            }
            '"' => {
                quoted = !quoted;
                current.push(c);
            }
            ',' if !quoted => {
                pieces.push(blank_trimmed(&current).to_owned());
                current.clear();
            }
            _ => current.push(c),
        }
    }
    if quoted {
        return Err(format!("line {line}: a text in the list is not closed"));
    }
    pieces.push(blank_trimmed(&current).to_owned());
    if pieces.last().is_some_and(String::is_empty) {
        pieces.pop();
    }
    if blank_trimmed(inner).is_empty() {
        pieces.clear();
    }
    pieces
        .iter()
        .map(|piece| {
            if piece.is_empty() {
                Err(format!("line {line}: an empty place in the list"))
            } else {
                unquote(piece, line)
            }
        })
        .collect()
}

pub fn parse(source: &str) -> Result<Vec<Table>, String> {
    let mut tables = vec![Table::default()];
    for (index, raw) in source.lines().enumerate() {
        let line = index.saturating_add(1);
        if raw.chars().any(|c| (c < ' ' && c != '\t') || c == '\u{7f}') {
            return Err(format!("line {line}: a control character other than a tab"));
        }
        let text = without_comment(blank_trimmed(raw));
        if text.is_empty() {
            continue;
        }
        if let Some(header) = text
            .strip_prefix("[[")
            .and_then(|rest| rest.strip_suffix("]]"))
        {
            tables.push(Table {
                name: Some(blank_trimmed(header).to_owned()),
                line,
                entries: Vec::new(),
            });
            continue;
        }
        let (key, value) = text
            .split_once('=')
            .ok_or_else(|| format!("line {line}: expected key = value or [[table]]"))?;
        let key = blank_trimmed(key);
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(format!("line {line}: a key is letters, digits and _"));
        }
        let value = blank_trimmed(value);
        let parsed = match value
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            Some(inner) => Value::List(split_list(inner, line)?),
            None => Value::Text(unquote(value, line)?),
        };
        let table = tables
            .last_mut()
            .ok_or_else(|| format!("line {line}: no table"))?;
        if table.entries.iter().any(|(known, _, _)| known == key) {
            return Err(format!("line {line}: {key} is given twice"));
        }
        table.entries.push((key.to_owned(), parsed, line));
    }
    Ok(tables)
}

pub fn seconds(text: &str) -> Result<u32, String> {
    let (number, unit) = match text.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((at, _)) => (text.get(..at).unwrap_or(""), text.get(at..).unwrap_or("")),
        None => {
            return Err(format!(
                "{text}: a duration is a number with its unit, such as 30s or 2m"
            ));
        }
    };
    let value: u32 = number.parse().map_err(|_| {
        if number.is_empty() {
            format!("{text}: not a duration such as 30s or 2m")
        } else {
            format!("{text}: too long")
        }
    })?;
    let seconds = match unit {
        "s" => Ok(value),
        "m" => value
            .checked_mul(60)
            .ok_or_else(|| format!("{text}: too long")),
        _ => Err(format!("{text}: the unit is s or m")),
    }?;
    if seconds == 0 {
        return Err(format!("{text}: must be at least 1s"));
    }
    Ok(seconds)
}

fn absolute(path: &str) -> bool {
    path.starts_with('/') && !path.split('/').any(|part| part == "..")
}

fn device(path: &str) -> bool {
    absolute(path)
        && path
            .strip_prefix("/dev/")
            .is_some_and(|rest| !rest.is_empty())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Emergency,
    Continue,
}

#[derive(Debug)]
pub struct Program {
    pub argv: Vec<CString>,
}

impl Program {
    fn from(items: &[String], place: &str) -> Result<Program, String> {
        let first = items
            .first()
            .ok_or_else(|| format!("{place}: the program is missing"))?;
        if !absolute(first) {
            return Err(format!(
                "{place}: {first} is not an absolute path without a .. part"
            ));
        }
        let argv = items
            .iter()
            .map(|item| {
                CString::new(item.as_str()).map_err(|_| format!("{place}: a NUL byte in {item}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Program { argv })
    }
}

#[derive(Debug)]
pub struct Step {
    pub name: String,
    pub program: Program,
    pub limit_s: u32,
    pub failure: Failure,
    pub skip_if: Option<CString>,
    pub run_if: Option<CString>,
    pub terminal: Option<CString>,
}

#[derive(Debug)]
pub struct Settings {
    pub crash: Action,
    pub reboot_delay_s: u32,
    pub jobd: Program,
    pub jobd_ready_s: u32,
    pub grace_s: u32,
    pub label_wait_s: u32,
    pub getty: Option<Program>,
    pub emergency: Program,
    pub log: CString,
    pub mirror: Option<CString>,
    pub screen: CString,
    pub screen_login: Option<Program>,
    pub services: CString,
    pub drop_after_boot: Vec<u32>,
}

fn only(table: &Table, allowed: &[&str], file: &str) -> Result<(), String> {
    for (key, _, _) in &table.entries {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("{}: unknown key", table.place(file, Some(key))));
        }
    }
    Ok(())
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

const CAPABILITIES: [(&str, u32); 8] = [
    ("CAP_SYS_MODULE", 16),
    ("CAP_SYS_RAWIO", 17),
    ("CAP_SYS_BOOT", 22),
    ("CAP_SYS_TIME", 25),
    ("CAP_MAC_OVERRIDE", 32),
    ("CAP_MAC_ADMIN", 33),
    ("CAP_SYSLOG", 34),
    ("CAP_BPF", 39),
];

fn capability(name: &str) -> Option<u32> {
    CAPABILITIES
        .iter()
        .find(|(known, _)| *known == name)
        .map(|(_, number)| *number)
}

#[derive(Debug)]
pub struct Chosen {
    pub settings: Settings,
    pub refused: Option<String>,
    pub fatal: bool,
}

pub fn chosen(loaded: Result<Settings, String>, system: bool) -> Result<Chosen, String> {
    match loaded {
        Ok(settings) => Ok(Chosen {
            settings,
            refused: None,
            fatal: false,
        }),
        Err(message) => settings("").map(|defaults| Chosen {
            settings: defaults,
            refused: Some(message),
            fatal: system,
        }),
    }
}

pub fn absent(directory: &str, file: &str) -> bool {
    std::fs::symlink_metadata(format!("{directory}/{file}"))
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

pub fn settings(init: &str) -> Result<Settings, String> {
    let file = "init.toml";
    let tables = parse(init).map_err(|error| format!("{file}: {error}"))?;
    if let Some(table) = tables.get(1) {
        return Err(format!(
            "{}: no tables are allowed",
            table.place(file, None)
        ));
    }
    let top = tables.first().cloned().unwrap_or_default();
    let at = |key: &str| top.place(file, Some(key));
    only(
        &top,
        &[
            "crash_action",
            "reboot_delay",
            "jobd",
            "jobd_ready",
            "grace",
            "label_wait",
            "getty",
            "emergency",
            "log",
            "mirror",
            "screen",
            "screen_login",
            "services",
            "drop_after_boot",
        ],
        file,
    )?;
    let crash = match top.text("crash_action", file)?.unwrap_or("freeze") {
        "freeze" => Action::Freeze,
        "reboot" => Action::Reboot,
        other => {
            return Err(format!(
                "{}: freeze or reboot is wanted, not {other}",
                at("crash_action")
            ));
        }
    };
    let duration = |key: &str, default: u32| -> Result<u32, String> {
        match top.text(key, file)? {
            None => Ok(default),
            Some(text) => seconds(text).map_err(|error| format!("{}: {error}", at(key))),
        }
    };
    let program = |key: &str, default: &[&str]| -> Result<Program, String> {
        match top.list(key, file)? {
            Some(items) => Program::from(items, &at(key)),
            None => Program::from(&strings(default), &at(key)),
        }
    };
    let getty = match top.list("getty", file)? {
        Some([]) => None,
        Some(items) => Some(Program::from(items, &at("getty"))?),
        None => Some(Program::from(
            &strings(&["/sbin/agetty", "--noclear", "console", "linux"]),
            &at("getty"),
        )?),
    };
    let c_text = |key: &str, text: &str| {
        CString::new(text).map_err(|_| format!("{}: a NUL byte in the text", at(key)))
    };
    let log_path = top.text("log", file)?.unwrap_or("/run/job/boot.log");
    if !absolute(log_path) {
        return Err(format!(
            "{}: an absolute path without a .. part is wanted",
            at("log")
        ));
    }
    let log = c_text("log", log_path)?;
    let mirror = match top.text("mirror", file)? {
        Some(path) if absolute(path) => Some(c_text("mirror", path)?),
        Some(_) => {
            return Err(format!(
                "{}: a directory named by an absolute path without a .. part is wanted",
                at("mirror")
            ));
        }
        None => None,
    };
    let screen_path = top.text("screen", file)?.unwrap_or("/dev/tty1");
    if !screen_path.is_empty() && !device(screen_path) {
        return Err(format!(
            "{}: a terminal device such as /dev/tty1 is wanted, or \"\" for no screen",
            at("screen")
        ));
    }
    if screen_path.len() >= crate::screen::PATH_BYTES {
        return Err(format!(
            "{}: a path of at most {} bytes is wanted",
            at("screen"),
            crate::screen::PATH_BYTES.saturating_sub(1)
        ));
    }
    let screen = c_text("screen", screen_path)?;
    let screen_login = match (top.list("screen_login", file)?, screen_path) {
        (_, "") | (Some([]), _) => None,
        (Some(items), _) => Some(Program::from(items, &at("screen_login"))?),
        (None, path) => match path.strip_prefix("/dev/").filter(|tty| !tty.is_empty()) {
            Some(tty) => Some(Program::from(
                &strings(&["/sbin/agetty", "--noclear", tty, "linux"]),
                &at("screen_login"),
            )?),
            None => None,
        },
    };
    let drop_after_boot = match top.list("drop_after_boot", file)? {
        Some(names) => names
            .iter()
            .map(|name| {
                capability(name).ok_or_else(|| {
                    format!(
                        "{}: {name} is not a capability job-init knows",
                        at("drop_after_boot")
                    )
                })
            })
            .collect::<Result<Vec<u32>, String>>()?,
        None => Vec::new(),
    };
    let services = c_text(
        "services",
        top.text("services", file)?.unwrap_or("/etc/job/services"),
    )?;
    if !services.is_empty() && !services.to_str().is_ok_and(absolute) {
        return Err(format!(
            "{}: an absolute directory without a .. part or \"\" is wanted",
            at("services")
        ));
    }
    Ok(Settings {
        crash,
        reboot_delay_s: duration("reboot_delay", 10)?,
        jobd: program(
            "jobd",
            &[
                "/usr/bin/jobd",
                "--system",
                "--foreground",
                "--level",
                "system",
            ],
        )?,
        jobd_ready_s: duration("jobd_ready", 60)?,
        grace_s: duration("grace", 10)?,
        label_wait_s: duration("label_wait", 30)?,
        getty,
        emergency: program("emergency", &["/sbin/sulogin"])?,
        log,
        mirror,
        screen,
        screen_login,
        services,
        drop_after_boot,
    })
}

pub fn steps(boot: &str) -> Result<Vec<Step>, String> {
    let file = "boot.toml";
    let mut steps = Vec::new();
    let tables = parse(boot).map_err(|error| format!("{file}: {error}"))?;
    let wanted = tables
        .iter()
        .filter(|table| table.name.as_deref() == Some("step"))
        .count();
    if wanted > crate::screen::STEPS {
        return Err(format!(
            "{file}: {wanted} steps, and job-init holds at most {}",
            crate::screen::STEPS
        ));
    }
    for table in tables {
        match table.name.as_deref() {
            None if table.entries.is_empty() => continue,
            None => {
                let first = table.entries.first().map(|(key, _, _)| key.as_str());
                return Err(format!(
                    "{}: everything belongs to a [[step]]",
                    table.place(file, first)
                ));
            }
            Some("step") => {}
            Some(_) => {
                return Err(format!(
                    "{}: the only table is [[step]]",
                    table.place(file, None)
                ));
            }
        }
        let at = |key: &str| table.place(file, Some(key));
        only(
            &table,
            &[
                "name", "run", "time", "failure", "skip_if", "run_if", "terminal",
            ],
            file,
        )?;
        let name = table
            .text("name", file)?
            .ok_or_else(|| format!("{}: a step needs a name", at("name")))?
            .to_owned();
        if name.is_empty() {
            return Err(format!(
                "{}: a step needs a name that is not empty",
                at("name")
            ));
        }
        if steps.iter().any(|earlier: &Step| earlier.name == name) {
            return Err(format!(
                "{}: an earlier step has this name already",
                at("name")
            ));
        }
        let run = table
            .list("run", file)?
            .ok_or_else(|| format!("{}: a step needs run = [\"/path\", ...]", at("run")))?;
        let program = Program::from(run, &at("run"))?;
        let limit_s = seconds(
            table
                .text("time", file)?
                .ok_or_else(|| format!("{}: a step needs a time limit", at("time")))?,
        )
        .map_err(|error| format!("{}: {error}", at("time")))?;
        let failure = match table.text("failure", file)?.ok_or_else(|| {
            format!(
                "{}: a step needs failure = \"emergency\" or \"continue\"",
                at("failure")
            )
        })? {
            "emergency" => Failure::Emergency,
            "continue" => Failure::Continue,
            other => {
                return Err(format!(
                    "{}: emergency or continue is wanted, not {other}",
                    at("failure")
                ));
            }
        };
        let c_text = |key: &str, text: &str| {
            CString::new(text).map_err(|_| format!("{}: a NUL byte in the text", at(key)))
        };
        let skip_if = match table.text("skip_if", file)? {
            Some(path) if absolute(path) => Some(c_text("skip_if", path)?),
            Some(path) => {
                return Err(format!(
                    "{}: {path} is not an absolute path without a .. part",
                    at("skip_if")
                ));
            }
            None => None,
        };
        let run_if = match table.text("run_if", file)? {
            Some(path) if absolute(path) => Some(c_text("run_if", path)?),
            Some(path) => {
                return Err(format!(
                    "{}: {path} is not an absolute path without a .. part",
                    at("run_if")
                ));
            }
            None => None,
        };
        let terminal = match table.text("terminal", file)? {
            Some(path) if device(path) => Some(c_text("terminal", path)?),
            Some(path) => {
                return Err(format!(
                    "{}: {path} is not a device under /dev without a .. part",
                    at("terminal")
                ));
            }
            None => None,
        };
        steps.push(Step {
            name,
            program,
            limit_s,
            failure,
            skip_if,
            run_if,
            terminal,
        });
    }
    Ok(steps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unusable_init_toml_is_a_failure_in_system_mode() {
        let chosen = chosen(settings("logg = \"/run/a\"\n"), true);
        assert!(chosen.is_ok_and(|chosen| chosen.fatal && chosen.refused.is_some()));
    }

    #[test]
    fn an_unusable_init_toml_falls_back_to_the_defaults_outside_system_mode() {
        let chosen = chosen(settings("logg = \"/run/a\"\n"), false);
        assert!(chosen.is_ok_and(|chosen| !chosen.fatal && chosen.refused.is_some()));
    }

    #[test]
    fn a_usable_init_toml_is_no_failure() {
        let chosen = chosen(settings("log = \"/run/a\"\n"), true);
        assert!(chosen.is_ok_and(|chosen| {
            chosen.refused.is_none() && !chosen.fatal && chosen.settings.log.as_bytes() == b"/run/a"
        }));
    }

    #[test]
    fn a_refused_file_says_where() {
        let boot = "[[step]]\nname = \"a\"\nrun = [\"/bin/true\"]\ntime = \"3s\"\nfailure = \"continue\"\n\n[[step]]\nname = \"mount var\"\nrun = [\"/bin/mount\"]\ntiem = \"3s\"\nfailure = \"continue\"\n";
        assert_eq!(
            steps(boot).err().as_deref(),
            Some("boot.toml: step \"mount var\" (line 7): tiem (line 10): unknown key")
        );
        let unnamed = "[[step]]\nrun = [\"/bin/true\"]\n";
        assert_eq!(
            steps(unnamed).err().as_deref(),
            Some("boot.toml: step (line 1): name: a step needs a name")
        );
        let late = "[[step]]\nname = \"a\"\nrun = [\"/bin/true\"]\ntime = \"1h\"\nfailure = \"continue\"\n";
        assert_eq!(
            steps(late).err().as_deref(),
            Some("boot.toml: step \"a\" (line 1): time (line 4): 1h: the unit is s or m")
        );
        assert_eq!(
            settings("log = \"/run/a\"\ngrace = [\"3s\"]\n")
                .err()
                .as_deref(),
            Some("init.toml: grace (line 2): a quoted text is wanted, not a list")
        );
    }

    #[test]
    fn a_number_too_large_for_a_duration_is_called_too_long() {
        assert_eq!(
            seconds("99999999999s"),
            Err("99999999999s: too long".to_owned())
        );
        assert_eq!(seconds("71582789m"), Err("71582789m: too long".to_owned()));
        assert_eq!(seconds("71582788m"), Ok(4_294_967_280));
    }

    #[test]
    fn a_comment_after_a_value_or_a_header_is_ignored() {
        let found = steps(
            "[[step]] # first\nname = \"a\" # the name\nrun = [\"/bin/true\"] # run\ntime = \"3s\"\nfailure = \"continue\"\n",
        );
        assert_eq!(found.map(|steps| steps.len()), Ok(1));
    }

    #[test]
    fn a_hash_inside_a_text_is_kept() {
        let tables = parse("log = \"/run/a#b\"\n");
        assert_eq!(
            tables.map(|t| t.first().and_then(|t| t.get("log").cloned())),
            Ok(Some(Value::Text("/run/a#b".to_owned())))
        );
    }

    #[test]
    fn a_list_where_a_text_belongs_is_refused() {
        assert!(settings("crash_action = [\"reboot\"]\n").is_err());
        assert!(settings("grace = [\"3s\"]\n").is_err());
        assert!(settings("log = [\"/a\"]\n").is_err());
    }

    #[test]
    fn a_mirror_is_an_absolute_directory() {
        let found = settings("mirror = \"/run/esp/job-init\"\n");
        assert_eq!(
            found.map(|settings| settings.mirror),
            Ok(Some(CString::from(c"/run/esp/job-init")))
        );
        assert!(settings("mirror = \"esp/job-init\"\n").is_err());
        assert!(settings("").is_ok_and(|settings| settings.mirror.is_none()));
    }

    #[test]
    fn a_text_where_a_list_belongs_is_refused() {
        assert!(settings("jobd = \"/opt/jobd\"\n").is_err());
    }

    #[test]
    fn an_empty_place_in_a_list_is_refused_and_a_trailing_comma_allowed() {
        assert!(parse("run = [\"/bin/a\",,\"b\"]\n").is_err());
        assert!(parse("run = [\"/bin/a\", \"b\",]\n").is_ok());
        assert!(parse("getty = [,]\n").is_err());
        assert!(parse("getty = []\n").is_ok());
    }

    #[test]
    fn the_wait_for_labels_is_a_setting_with_30_s_as_its_default() {
        assert_eq!(settings("").map(|found| found.label_wait_s), Ok(30));
        assert_eq!(
            settings("label_wait = \"2m\"\n").map(|found| found.label_wait_s),
            Ok(120)
        );
        assert!(settings("label_wait = \"0s\"\n").is_err());
    }

    #[test]
    fn zero_durations_are_refused() {
        assert!(settings("jobd_ready = \"0s\"\n").is_err());
        assert!(seconds("0s").is_err());
        assert!(seconds("0m").is_err());
        assert_eq!(seconds("2m"), Ok(120));
    }

    #[test]
    fn unknown_keys_and_relative_programs_are_refused() {
        assert!(settings("crash = \"reboot\"\n").is_err());
        assert!(settings("jobd = [\"jobd\"]\n").is_err());
    }

    #[test]
    fn an_empty_getty_list_means_no_getty() {
        assert!(settings("getty = []\n").is_ok_and(|s| s.getty.is_none()));
    }

    #[test]
    fn the_screen_defaults_to_tty1_with_a_login_that_keeps_it() {
        let found = settings("").ok();
        assert_eq!(
            found.as_ref().map(|s| s.screen.as_bytes().to_vec()),
            Some(b"/dev/tty1".to_vec())
        );
        let login = found.and_then(|s| s.screen_login).map(|p| p.argv);
        assert_eq!(
            login,
            Some(vec![
                CString::from(c"/sbin/agetty"),
                CString::from(c"--noclear"),
                CString::from(c"tty1"),
                CString::from(c"linux")
            ])
        );
    }

    #[test]
    fn an_empty_screen_means_no_screen_and_no_login_on_it() {
        let found = settings("screen = \"\"\n").ok();
        assert!(found.is_some_and(|s| s.screen.is_empty() && s.screen_login.is_none()));
        assert!(settings("screen_login = []\n").is_ok_and(|s| s.screen_login.is_none()));
    }

    #[test]
    fn capabilities_to_drop_after_boot_are_named_and_checked() {
        assert!(
            settings("drop_after_boot = [\"CAP_MAC_ADMIN\"]\n")
                .is_ok_and(|s| s.drop_after_boot == vec![33])
        );
        assert!(settings("drop_after_boot = [\"CAP_FLY\"]\n").is_err());
        assert!(settings("").is_ok_and(|s| s.drop_after_boot.is_empty()));
    }

    #[test]
    fn a_step_may_be_skipped_when_a_path_exists() {
        let found = steps(
            "[[step]]\nname = \"a\"\nrun = [\"/bin/true\"]\ntime = \"3s\"\nfailure = \"continue\"\nskip_if = \"/dev/mapper/usr-crypt\"\n",
        );
        assert!(found.is_ok_and(|steps| {
            steps
                .first()
                .is_some_and(|step| step.skip_if.as_deref() == Some(c"/dev/mapper/usr-crypt"))
        }));
        assert!(steps("[[step]]\nname = \"a\"\nrun = [\"/bin/true\"]\ntime = \"3s\"\nfailure = \"continue\"\nskip_if = \"relative\"\n").is_err());
    }

    #[test]
    fn a_step_may_run_only_when_a_path_exists() {
        let found = steps(
            "[[step]]\nname = \"a\"\nrun = [\"/bin/true\"]\ntime = \"3s\"\nfailure = \"continue\"\nrun_if = \"/run/disk.key\"\n",
        );
        assert!(found.is_ok_and(|steps| {
            steps
                .first()
                .is_some_and(|step| step.run_if.as_deref() == Some(c"/run/disk.key"))
        }));
        assert!(steps("[[step]]\nname = \"a\"\nrun = [\"/bin/true\"]\ntime = \"3s\"\nfailure = \"continue\"\nrun_if = \"relative\"\n").is_err());
    }

    #[test]
    fn a_step_needs_every_field() {
        assert!(steps("[[step]]\nname = \"a\"\nrun = [\"/bin/true\"]\ntime = \"3s\"\n").is_err());
    }

    fn step_with(lines: &str) -> String {
        format!(
            "[[step]]\nname = \"a\"\nrun = [\"/bin/true\"]\ntime = \"3s\"\nfailure = \"continue\"\n{lines}"
        )
    }

    #[test]
    fn every_capability_has_the_kernels_number() {
        let named = settings(
            "drop_after_boot = [\"CAP_SYS_MODULE\", \"CAP_SYS_RAWIO\", \"CAP_SYS_BOOT\", \"CAP_SYS_TIME\", \"CAP_MAC_OVERRIDE\", \"CAP_MAC_ADMIN\", \"CAP_SYSLOG\", \"CAP_BPF\"]\n",
        );
        assert!(named.is_ok_and(|s| s.drop_after_boot == vec![16, 17, 22, 25, 32, 33, 34, 39]));
    }

    #[test]
    fn a_duration_carries_its_unit() {
        assert_eq!(seconds("30s"), Ok(30));
        assert!(seconds("30").is_err());
        assert!(seconds("500").is_err());
        assert!(steps("[[step]]\nname = \"a\"\nrun = [\"/bin/true\"]\ntime = \"3\"\nfailure = \"continue\"\n").is_err());
        assert!(seconds("99999999999s").is_err_and(|message| message.contains("too long")));
    }

    #[test]
    fn the_log_and_the_screen_are_checked_like_the_other_paths() {
        assert!(settings("log = \"boot.log\"\n").is_err());
        assert!(settings("log = \"/run/../etc/boot.log\"\n").is_err());
        assert!(settings("screen = \"tty1\"\n").is_err());
        assert!(settings("screen = \"/dev/\"\n").is_err());
        assert!(settings("screen = \"/dev/../etc/passwd\"\n").is_err());
        assert!(settings("screen = \"/dev/tty2\"\n").is_ok());
        let long = format!("screen = \"/dev/{}\"\n", "t".repeat(59));
        assert!(settings(&long).is_err_and(|message| message.contains("63")));
        let fits = format!("screen = \"/dev/{}\"\n", "t".repeat(58));
        assert!(settings(&fits).is_ok());
        assert!(settings("screen = \"\"\n").is_ok_and(|s| s.screen_login.is_none()));
    }

    #[test]
    fn a_path_with_a_parent_part_is_refused_everywhere() {
        assert!(steps(&step_with("terminal = \"/dev/../etc/passwd\"\n")).is_err());
        assert!(steps(&step_with("skip_if = \"/run/../etc/x\"\n")).is_err());
        assert!(steps(&step_with("skip_if = \"/run/.../x\"\n")).is_ok());
        assert!(settings("mirror = \"/run/../esp\"\n").is_err());
        assert!(settings("services = \"/etc/../x\"\n").is_err());
        assert!(settings("emergency = [\"/sbin/../bin/sh\"]\n").is_err());
        assert!(settings("emergency = [\"//sbin//sulogin\", \"..\"]\n").is_ok());
        assert!(absolute("/"));
        assert!(!absolute(""));
        assert!(!absolute("/.."));
    }

    #[test]
    fn a_step_has_a_name_of_its_own() {
        let nameless = step_with("").replace("name = \"a\"", "name = \"\"");
        assert!(steps(&nameless).is_err());
        let twice = format!("{}{}", step_with(""), step_with(""));
        assert!(steps(&twice).is_err());
        let two = format!(
            "{}{}",
            step_with(""),
            step_with("").replace("\"a\"", "\"b\"")
        );
        assert!(steps(&two).is_ok_and(|found| found.len() == 2));
    }

    #[test]
    fn a_file_that_is_not_there_is_told_from_one_that_is() {
        let directory =
            std::env::temp_dir().join(format!("job-init-{}-absent", std::process::id()));
        let _ = std::fs::create_dir_all(&directory);
        let place = directory.to_string_lossy().into_owned();
        assert!(absent(&place, "init.toml"));
        assert!(std::fs::write(directory.join("init.toml"), b"").is_ok());
        assert!(!absent(&place, "init.toml"));
        let _ = std::fs::remove_file(directory.join("init.toml"));
        let _ = std::fs::remove_dir(&directory);
    }
    struct Draws(u64);

    impl Draws {
        fn below(&mut self, bound: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(self.0.wrapping_shr(33))
                .unwrap_or(0)
                .checked_rem(bound)
                .unwrap_or(0)
        }

        fn one_of<'a>(&mut self, choices: &[&'a str]) -> &'a str {
            choices
                .get(self.below(choices.len()))
                .copied()
                .unwrap_or("")
        }

        fn value(&mut self) -> String {
            let pieces = [
                "\"", "\"", "\\\"", "\\\\", "\\n", "\\t", "\\", "#", "[", "]", ",", ",", " ", "\t",
                "=", "a", "/", "ä", "'", "\\u0041", "\u{7f}", "\u{1}", "\u{a0}", "0",
            ];
            let inside = [
                "a", "b", "/", " ", "#", ",", "]", "[", "\\\"", "\\\\", "\\n", "\\t", "ä", "=",
                "a", "b", "/", " ", "#", ",", "]", "[", "\\\"", "\\\\", "\\n", "\\t", "ä", "=",
                "\t", "-", "\u{7f}", "\u{a0}",
            ];
            let text = |draws: &mut Draws| {
                let body: String = (0..draws.below(6)).map(|_| draws.one_of(&inside)).collect();
                format!("\"{body}\"")
            };
            match self.below(5) {
                0 => (0..self.below(10)).map(|_| self.one_of(&pieces)).collect(),
                1 | 2 => text(self),
                _ => {
                    let items: Vec<String> = (0..self.below(4)).map(|_| text(self)).collect();
                    let between = self.one_of(&[",", ", ", " , ", ",\t", ", ", ",", ",\u{a0}"]);
                    let end = self.one_of(&["", "", "", ",", ", ", " ", ",,"]);
                    let close = self.one_of(&["]", "]", "]", "]", "]", " ]", "] ]", ""]);
                    format!("[{}{end}{close}", items.join(between))
                }
            }
        }

        fn document(&mut self) -> (bool, String) {
            let headed = self.below(3) == 0;
            let mut text = String::new();
            if headed {
                text.push_str(self.one_of(&["[[step]]\n", "[[ step ]] # first\n", "[[step]]\r\n"]));
            }
            for _ in 0..self.below(3).saturating_add(1) {
                let key = self.one_of(&["a", "b", "k_1", "c", "d", "e9"]);
                let equals = self.one_of(&[" = ", "=", " =\t", " = ", "=", "\t=\u{a0}"]);
                let tail = self.one_of(&[
                    "",
                    "",
                    "",
                    " # note",
                    "# [x]",
                    " ",
                    "\t",
                    "",
                    "\u{a0}",
                    " # \u{7f}",
                ]);
                text.push_str(&format!("{key}{equals}{}{tail}\n", self.value()));
            }
            (headed, text)
        }
    }

    fn as_toml(value: &Value) -> toml::Value {
        match value {
            Value::Text(text) => toml::Value::String(text.clone()),
            Value::List(items) => {
                toml::Value::Array(items.iter().cloned().map(toml::Value::String).collect())
            }
        }
    }

    #[test]
    fn control_characters_and_foreign_blanks_are_refused_as_in_toml() {
        assert!(parse("k = \"a\tb\"\n").is_ok());
        assert_eq!(
            parse("k = \"a\u{7f}b\"\n"),
            Err("line 1: a control character other than a tab".to_owned())
        );
        assert!(parse("k = \"a\" # \u{1}\n").is_err());
        assert!(parse("k = \"a\u{a0}b\"\n").is_ok());
        assert!(parse("k = \"a\"\u{a0}\n").is_err());
        assert!(parse("k =\u{a0}\"a\"\n").is_err());
    }

    #[test]
    fn what_is_accepted_means_the_same_to_a_toml_parser() {
        let mut draws = Draws(20_261_013);
        let (mut accepted, mut refused_there, mut read_otherwise) = (0u32, Vec::new(), Vec::new());
        for _ in 0..20_000 {
            let (headed, document) = draws.document();
            let Ok(tables) = parse(&document) else {
                continue;
            };
            accepted = accepted.saturating_add(1);
            let ours: toml::Table = tables
                .get(usize::from(headed))
                .map(|table| table.entries.iter())
                .into_iter()
                .flatten()
                .map(|(key, value, _)| (key.clone(), as_toml(value)))
                .collect();
            match document.parse::<toml::Table>() {
                Err(_) => refused_there.push(document),
                Ok(theirs) => {
                    let theirs = match theirs.get("step").and_then(toml::Value::as_array) {
                        Some(steps) if headed => {
                            steps.first().and_then(toml::Value::as_table).cloned()
                        }
                        _ => Some(theirs),
                    };
                    if theirs.as_ref() != Some(&ours) {
                        read_otherwise.push(document);
                    }
                }
            }
        }
        assert_eq!(
            refused_there.first(),
            None,
            "{} refused",
            refused_there.len()
        );
        assert_eq!(
            read_otherwise.first(),
            None,
            "{} differ",
            read_otherwise.len()
        );
        assert!(accepted >= 3_000, "{accepted} accepted");
    }

    #[test]
    fn more_steps_than_the_screen_holds_are_refused_with_the_number() {
        let many = |count: usize| {
            (0..count)
                .map(|index| step_with("").replace("\"a\"", &format!("\"s{index}\"")))
                .collect::<String>()
        };
        assert!(steps(&many(56)).is_ok_and(|found| found.len() == 56));
        assert!(
            steps(&many(57)).is_err_and(|message| message.contains("57") && message.contains("56"))
        );
    }
}
