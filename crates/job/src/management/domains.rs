use std::collections::BTreeMap;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use job_domain::{
    Answer, Client, Consequence, Patch, Points, Request, Requires, Session, Version, Window,
};
use serde_json::{Map, Value, json};

use super::Shared;
use super::management_service::{Failure, Rollback, settled};
use crate::management::history::{self, DomainPart, DomainStaged};
use crate::model::Response;
use crate::services::domain::within;
use crate::shim::now_ms;

const QUICK: Duration = Duration::from_secs(5);
const SLOW: Duration = Duration::from_secs(60);
const AGENT_CONFIRM_MINUTES: u64 = 10;
const STAGED: &str = "staged";
const READS: &str = "reads";
const SUBMITS: &str = "submits";
const WRITES: &str = "writes";

type Cached = (u64, String, Vec<Value>, Vec<String>);

static GRAMMARS: Mutex<BTreeMap<(String, String), Cached>> = Mutex::new(BTreeMap::new());
static COMMITS: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug)]
pub struct Known {
    pub name: String,
    pub socket: PathBuf,
    pub areas: Vec<String>,
    pub queues: Option<String>,
    pub submits: Vec<PathBuf>,
    pub job: Option<u64>,
    pub phase: String,
}

impl Known {
    fn down(&self) -> String {
        format!(
            "{} belongs to the domain {}, whose service is {}; x service {} shows why",
            self.areas.join(", "),
            self.name,
            self.phase,
            self.name
        )
    }
}

pub fn known(shared: &Shared) -> Vec<Known> {
    let daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
    daemon.domains_known()
}

fn area_of(known: &[Known], words: &[String]) -> Option<(Known, usize)> {
    let two = (words.len() >= 2).then(|| format!("{} {}", words[0], words[1]));
    for domain in known {
        if let Some(two) = &two
            && domain.areas.contains(two)
        {
            return Some((domain.clone(), 2));
        }
    }
    let one = words.first()?;
    known
        .iter()
        .find(|domain| domain.areas.contains(one))
        .map(|domain| (domain.clone(), 1))
}

pub fn owner(shared: &Shared, words: &[String]) -> Option<(Known, usize)> {
    area_of(&known(shared), words)
}

fn ask(known: &Known, timeout: Duration, request: Request) -> Result<Answer, String> {
    ask_carrying(known, timeout, request, None)
}

fn ask_carrying(
    known: &Known,
    timeout: Duration,
    request: Request,
    file: Option<std::os::fd::BorrowedFd<'_>>,
) -> Result<Answer, String> {
    asked(known, timeout, request, file).map_err(Unasked::text)
}

fn reads_language(known: &Known) -> bool {
    described(known, "en").is_ok_and(|(_, _, languages)| !languages.is_empty())
}

fn ask_in(
    known: &Known,
    timeout: Duration,
    request: Request,
    file: Option<std::os::fd::BorrowedFd<'_>>,
    language: Option<&str>,
) -> Result<Answer, String> {
    asked_in(known, timeout, request, file, language).map_err(Unasked::text)
}

enum Unasked {
    NotSent(String),
    Unanswered(String),
}

impl Unasked {
    fn text(self) -> String {
        match self {
            Self::NotSent(text) | Self::Unanswered(text) => text,
        }
    }
}

fn asked(
    known: &Known,
    timeout: Duration,
    request: Request,
    file: Option<std::os::fd::BorrowedFd<'_>>,
) -> Result<Answer, Unasked> {
    let language = crate::reader::language().filter(|_| reads_language(known));
    asked_in(known, timeout, request, file, language.as_deref())
}

fn asked_in(
    known: &Known,
    timeout: Duration,
    request: Request,
    file: Option<std::os::fd::BorrowedFd<'_>>,
    language: Option<&str>,
) -> Result<Answer, Unasked> {
    if known.job.is_none() {
        return Err(Unasked::NotSent(known.down()));
    }
    let stream = UnixStream::connect(&known.socket).map_err(|error| {
        Unasked::NotSent(format!(
            "the domain {} does not answer at {}: {error}",
            known.name,
            known.socket.display()
        ))
    })?;
    stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(timeout)))
        .map_err(|error| Unasked::NotSent(error.to_string()))?;
    let mut client = Client::over(stream)
        .map_err(|error| Unasked::NotSent(error.to_string()))?
        .in_language(language);
    let answered = match file {
        Some(fd) => client.ask_with(request, fd),
        None => client.ask(request),
    };
    answered.map_err(|error| {
        Unasked::Unanswered(format!(
            "the domain {} did not answer within {} s: {error}",
            known.name,
            timeout.as_secs()
        ))
    })
}

fn refusal_text(known: &Known, refusal: &job_domain::Refusal) -> String {
    match &refusal.source {
        Some(source) => format!("{}: {} ({source})", known.name, refusal.reason),
        None => format!("{}: {}", known.name, refusal.reason),
    }
}

fn unexpected(known: &Known, answer: &Answer) -> String {
    match answer {
        Answer::Refused(refusal) => refusal_text(known, refusal),
        Answer::Failed { reason } => format!("{}: {reason}", known.name),
        Answer::Stale { holds } => format!(
            "{} changed since this was prepared (it now holds version {}); configuration discard, then stage again",
            known.name, holds.counter
        ),
        Answer::Partial { reason, objects } => format!(
            "{} is in a wrong state: {reason}; these objects differ from both versions: {}",
            known.name,
            objects
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => format!("{} answered unexpectedly: {other:?}", known.name),
    }
}

pub fn grammar(known: &Known, language: &str) -> Result<(String, Vec<Value>), String> {
    described(known, language).map(|(digest, routes, _)| (digest, routes))
}

fn described(known: &Known, language: &str) -> Result<(String, Vec<Value>, Vec<String>), String> {
    let job = known.job.ok_or_else(|| known.down())?;
    let key = (known.name.clone(), language.to_owned());
    if let Some((cached_job, digest, routes, languages)) =
        GRAMMARS.lock().unwrap_or_else(|p| p.into_inner()).get(&key)
        && *cached_job == job
    {
        return Ok((digest.clone(), routes.clone(), languages.clone()));
    }
    match ask_in(known, QUICK, Request::Grammar, None, Some(language))? {
        Answer::Grammar {
            digest,
            routes,
            languages,
        } => {
            GRAMMARS.lock().unwrap_or_else(|p| p.into_inner()).insert(
                key,
                (job, digest.clone(), routes.clone(), languages.clone()),
            );
            Ok((digest, routes, languages))
        }
        other => Err(unexpected(known, &other)),
    }
}

fn route_matches(route: &Value, words: &[String], area_words: usize) -> Option<usize> {
    let mut at = area_words;
    if route["name"] == "named" {
        words.get(at)?;
        at += 1;
    }
    let action: Vec<&str> = route["action"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for word in &action {
        if words.get(at).map(String::as_str) != Some(*word) {
            return None;
        }
        at += 1;
    }
    Some(action.len())
}

pub enum Needed {
    File { word: usize, path: String },
    Secret { word: usize, keyword: String },
    Typed { keyword: String },
}

pub fn needed(shared: &Shared, words: &[String]) -> Option<Needed> {
    let (known, area_words) = owner(shared, words)?;
    let (_, routes) = grammar(&known, "en").ok()?;
    let area = words[..area_words].join(" ");
    let route = routes
        .iter()
        .filter(|route| route["area"] == area.as_str())
        .filter_map(|route| route_matches(route, words, area_words).map(|length| (length, route)))
        .max_by_key(|(length, _)| *length)
        .map(|(_, route)| route)?;
    let keywords = route["keywords"].as_array()?;
    let of_kind = |kind: &str| -> Vec<&str> {
        keywords
            .iter()
            .filter(|keyword| keyword["value"]["kind"] == kind)
            .filter_map(|keyword| keyword["word"].as_str())
            .collect()
    };
    let all: Vec<&str> = keywords
        .iter()
        .filter_map(|keyword| keyword["word"].as_str())
        .collect();
    let secrets = of_kind("secret");
    if let Some((at, word)) = words
        .iter()
        .enumerate()
        .skip(area_words)
        .find(|(_, word)| secrets.contains(&word.as_str()))
    {
        return Some(match words.get(at + 1) {
            Some(next) if !all.contains(&next.as_str()) && next != "force" => Needed::Typed {
                keyword: word.clone(),
            },
            _ => Needed::Secret {
                word: at,
                keyword: word.clone(),
            },
        });
    }
    let files = of_kind("file");
    words
        .iter()
        .enumerate()
        .skip(area_words)
        .find(|(_, word)| files.contains(&word.as_str()))
        .and_then(|(at, _)| {
            words.get(at + 1).map(|path| Needed::File {
                word: at + 1,
                path: path.clone(),
            })
        })
}

pub fn kind_of(routes: &[Value], words: &[String], area_words: usize) -> Option<(String, String)> {
    let area = words[..area_words].join(" ");
    routes
        .iter()
        .filter(|route| route["area"] == area.as_str())
        .filter_map(|route| route_matches(route, words, area_words).map(|length| (length, route)))
        .max_by_key(|(length, _)| *length)
        .and_then(|(_, route)| {
            let kind = route["kind"].as_str()?.to_owned();
            let action = route["action"]
                .as_array()
                .and_then(|action| action.first())
                .and_then(Value::as_str)
                .unwrap_or("show")
                .to_owned();
            Some((kind, action))
        })
}

pub struct Carried {
    pub lines: Vec<String>,
    pub staged: bool,
    pub submit: Option<Submission>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Submission {
    pub domain: String,
    pub queue: String,
    pub argv: Vec<String>,
}

pub fn submission(known: &Known, value: &Value) -> Result<Submission, String> {
    let refused = |why: String| format!("{} prepared a Job that {why}", known.name);
    let queue = value["queue"]
        .as_str()
        .ok_or_else(|| refused("names no queue".to_owned()))?
        .trim_start_matches('/')
        .to_owned();
    let argv: Vec<String> = value["argv"]
        .as_array()
        .and_then(|argv| {
            argv.iter()
                .map(|word| word.as_str().map(str::to_owned))
                .collect::<Option<Vec<String>>>()
        })
        .filter(|argv| !argv.is_empty())
        .ok_or_else(|| refused("has no argument vector".to_owned()))?;
    let queues = known
        .queues
        .as_deref()
        .ok_or_else(|| refused("goes to a queue, but its declaration names none".to_owned()))?;
    if queue == queues || !within(queues, &queue) {
        return Err(refused(format!(
            "goes to {queue}, outside the group {queues}"
        )));
    }
    if !known
        .submits
        .iter()
        .any(|program| program.as_os_str() == argv[0].as_str())
    {
        return Err(refused(format!(
            "runs {}, which its declaration does not list under submits",
            argv[0]
        )));
    }
    Ok(Submission {
        domain: known.name.clone(),
        queue,
        argv,
    })
}

pub fn line_with(
    shared: &Shared,
    words: &[String],
    uid: u32,
    management: Option<&super::Claimed>,
    file: Option<(usize, std::os::fd::OwnedFd)>,
    secret: Option<(usize, std::os::fd::OwnedFd)>,
) -> Option<Result<Carried, String>> {
    let (known, area_words) = owner(shared, words)?;
    Some(carried_line(
        shared, &known, area_words, words, uid, management, file, secret,
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a separate input of the call; no existing type groups them"
)]
fn carried_line(
    shared: &Shared,
    known: &Known,
    area_words: usize,
    words: &[String],
    uid: u32,
    management: Option<&super::Claimed>,
    file: Option<(usize, std::os::fd::OwnedFd)>,
    secret: Option<(usize, std::os::fd::OwnedFd)>,
) -> Result<Carried, String> {
    let force = words.iter().any(|word| word == "force");
    let secret = secret.map(|(word, fd)| {
        let forces = words[..word.min(words.len())]
            .iter()
            .filter(|earlier| *earlier == "force")
            .count();
        (word - forces, fd)
    });
    let words: Vec<String> = words
        .iter()
        .filter(|word| *word != "force")
        .cloned()
        .collect();
    let (digest, routes) = grammar(known, "en")?;
    let (kind, action) = kind_of(&routes, &words, area_words).ok_or_else(|| {
        format!(
            "`{}` is not a line of the domain {}; ? after the area lists its lines",
            words.join(" "),
            known.name
        )
    })?;
    let area = words[..area_words].join(" ");
    if kind == SUBMITS {
        let mut arguments = Map::new();
        arguments.insert("words".to_owned(), json!(words));
        arguments.insert("uid".to_owned(), json!(uid));
        if let Some(user) = crate::users::name_of(uid) {
            arguments.insert("user".to_owned(), json!(user));
        }
        arguments.insert("force".to_owned(), json!(force));
        return match ask(
            known,
            QUICK,
            Request::Read {
                what: "submission".to_owned(),
                arguments,
            },
        )? {
            Answer::Read(value) => Ok(Carried {
                lines: Vec::new(),
                staged: false,
                submit: Some(submission(known, &value)?),
            }),
            other => Err(unexpected(known, &other)),
        };
    }
    if kind == WRITES {
        let route = format!("{area} {action}");
        return written(
            known,
            &words,
            &route,
            uid,
            management,
            file.is_some() || secret.is_some(),
        );
    }
    if kind == READS {
        let arguments = read_arguments(shared, known, &words, uid, management);
        return match ask(
            known,
            QUICK,
            Request::Read {
                what: "line".to_owned(),
                arguments,
            },
        )? {
            Answer::Read(value) => {
                audit_named(&value, uid, management, &words);
                Ok(Carried {
                    lines: text_lines(&value),
                    staged: false,
                    submit: None,
                })
            }
            other => Err(unexpected(known, &other)),
        };
    }
    let claimed = management.ok_or_else(|| {
        format!(
            "`{}` administers the system; it is carried on the management channel of an admin login",
            words.join(" ")
        )
    })?;
    if let Some(mandate) = claimed.mandate {
        let (found, current) = shared
            .mandate(mandate)
            .ok_or_else(|| format!("mandate {mandate} no longer exists"))?;
        if !current {
            return Err(format!(
                "mandate {mandate} is revoked or has ended; a person grants a new one in the management portal"
            ));
        }
        if !found.covers(&area, &action) {
            return Err(format!("mandate {mandate} does not cover {area} {action}"));
        }
    }
    if secret.is_some() && (kind == STAGED || kind == READS || kind == SUBMITS) {
        return Err(format!(
            "`{}` carries a secret, which only an act takes; a secret never enters the history",
            words.join(" ")
        ));
    }
    if file.is_some() && kind != STAGED {
        return Err(format!(
            "`{}` names a file, which only a staged line takes",
            words.join(" ")
        ));
    }
    if kind == STAGED {
        return stage(shared, known, &digest, &words, claimed, file);
    }
    let sessions = shared.domain_sessions();
    let acted = match &secret {
        Some((word, fd)) => ask_carrying(
            known,
            SLOW,
            Request::ActSecret {
                words: words.clone(),
                sessions,
                force,
                word: *word,
            },
            Some(std::os::fd::AsFd::as_fd(fd)),
        ),
        None => ask(
            known,
            SLOW,
            Request::Act {
                words: words.clone(),
                sessions,
                force,
            },
        ),
    };
    match acted? {
        Answer::Acted { mut lines, file } => {
            if let Some(file) = file {
                lines.push(handed_file(management, &file)?);
            }
            Ok(Carried {
                lines,
                staged: false,
                submit: None,
            })
        }
        Answer::Consequences(consequences) => Err(format!(
            "{}; add force to carry it out",
            consequence_text(&consequences)
        )),
        other => Err(unexpected(known, &other)),
    }
}

pub const HANDED_FILE_LIMIT: usize = 10 << 20;

fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    let text = text.trim();
    if text.len() > HANDED_FILE_LIMIT.div_ceil(3) * 4 {
        return Err("the domain handed a file larger than 10 MiB".to_owned());
    }
    crate::clientif::base64::decoded(text)
        .ok_or_else(|| "the domain's file is not base64".to_owned())
}

fn last_error(what: &str) -> String {
    format!("{what}: {}", std::io::Error::last_os_error())
}

fn opened_at(
    directory: libc::c_int,
    name: &std::ffi::CStr,
    flags: libc::c_int,
    mode: libc::mode_t,
) -> Option<std::os::fd::OwnedFd> {
    job_sys::fs::open_at(directory, name, flags | libc::O_NOFOLLOW, mode).ok()
}

fn status_of(fd: &std::os::fd::OwnedFd) -> Option<libc::stat> {
    job_sys::fs::status(std::os::fd::AsRawFd::as_raw_fd(fd)).ok()
}

fn save_handed(
    home: &std::path::Path,
    uid: u32,
    gid: u32,
    name: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let shown = home.join("captures");
    let home_name = std::ffi::CString::new(home.as_os_str().as_bytes())
        .map_err(|_| format!("{}: not a path", home.display()))?;
    let home_fd = opened_at(
        libc::AT_FDCWD,
        &home_name,
        libc::O_RDONLY | libc::O_DIRECTORY,
        0,
    )
    .ok_or_else(|| last_error(&home.display().to_string()))?;
    // SAFETY: the name is a NUL-terminated string literal.
    let made = unsafe { libc::mkdirat(home_fd.as_raw_fd(), c"captures".as_ptr(), 0o700) } == 0;
    if !made && std::io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST) {
        return Err(last_error(&shown.display().to_string()));
    }
    let directory = opened_at(
        home_fd.as_raw_fd(),
        c"captures",
        libc::O_RDONLY | libc::O_DIRECTORY,
        0,
    )
    .ok_or_else(|| {
        format!(
            "{} is not a plain directory: {}",
            shown.display(),
            std::io::Error::last_os_error()
        )
    })?;
    let status = status_of(&directory).ok_or_else(|| last_error(&shown.display().to_string()))?;
    if status.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(format!("{} is not a directory", shown.display()));
    }
    if status.st_uid != uid {
        if !made || status.st_uid != job_sys::ids::euid() {
            return Err(format!("{} is not owned by the person", shown.display()));
        }
        // SAFETY: fchown takes numbers only and touches no memory.
        if unsafe { libc::fchown(directory.as_raw_fd(), uid, gid) } != 0 {
            return Err(last_error(&shown.display().to_string()));
        }
    }
    let path = shown.join(name);
    let file_name =
        std::ffi::CString::new(name).map_err(|_| format!("{}: not a file name", path.display()))?;
    let handle = opened_at(
        directory.as_raw_fd(),
        &file_name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o600,
    )
    .ok_or_else(|| last_error(&path.display().to_string()))?;
    // SAFETY: fchown takes numbers only and touches no memory.
    let written = if unsafe { libc::fchown(handle.as_raw_fd(), uid, gid) } != 0 {
        Err(last_error(&path.display().to_string()))
    } else {
        std::io::Write::write_all(&mut std::fs::File::from(handle), bytes)
            .map_err(|error| format!("{}: {error}", path.display()))
    };
    if let Err(error) = written {
        // SAFETY: file_name is a NUL-terminated string that lives until the call returns.
        unsafe { libc::unlinkat(directory.as_raw_fd(), file_name.as_ptr(), 0) };
        return Err(error);
    }
    Ok(path)
}

fn handed_file(
    management: Option<&super::Claimed>,
    file: &job_domain::HandedFile,
) -> Result<String, String> {
    let claimed = management.ok_or("a file is handed only to a login on the management channel")?;
    let name = &file.name;
    if name.is_empty()
        || name.starts_with('.')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(format!(
            "the domain named the file `{name}`, which is not a plain file name"
        ));
    }
    let bytes = base64_decode(&file.base64)?;
    let entry = crate::users::by_name(&claimed.person)
        .ok_or_else(|| format!("{} has no work account to receive the file", claimed.person))?;
    let path = save_handed(&entry.home, entry.uid, entry.gid, name, &bytes)?;
    Ok(format!("saved {} bytes as {}", bytes.len(), path.display()))
}

pub struct Opened {
    pub known: Known,
    pub token: String,
    pub snapshot: Value,
    pub area: String,
    pub action: String,
}

pub fn mandate_allows(
    shared: &Shared,
    mandate: Option<u64>,
    area: &str,
    action: &str,
) -> Result<(), String> {
    let Some(mandate) = mandate else {
        return Ok(());
    };
    let (found, current) = shared
        .mandate(mandate)
        .ok_or_else(|| format!("mandate {mandate} no longer exists"))?;
    mandate_covers(&found, current, area, action)
}

pub fn mandate_covers(
    found: &crate::management::mandate::Mandate,
    current: bool,
    area: &str,
    action: &str,
) -> Result<(), String> {
    let mandate = found.id;
    if !current {
        return Err(format!(
            "mandate {mandate} is revoked or has ended; a person grants a new one in the management portal"
        ));
    }
    if !found.covers(area, action) {
        return Err(format!("mandate {mandate} does not cover {area} {action}"));
    }
    Ok(())
}

pub fn watch_open(
    shared: &Shared,
    words: &[String],
    claimed: &super::Claimed,
    rows: Window,
    interest: Vec<String>,
    points: Option<Points>,
) -> Result<Opened, String> {
    let line = words.join(" ");
    let (known, area_words) =
        owner(shared, words).ok_or_else(|| format!("`{line}` is not a line of any domain"))?;
    let (_, routes) = grammar(&known, "en")?;
    let (kind, action) = kind_of(&routes, words, area_words).ok_or_else(|| {
        format!(
            "`{line}` is not a line of the domain {}; ? after the area lists its lines",
            known.name
        )
    })?;
    if kind != READS {
        return Err(format!("`{line}` is not a reading, so it has no view"));
    }
    let area = words[..area_words].join(" ");
    mandate_allows(shared, claimed.mandate, &area, &action)?;
    let arguments = read_arguments(shared, &known, words, claimed.uid, Some(claimed));
    match ask(
        &known,
        QUICK,
        Request::Watch {
            words: words.to_vec(),
            rows,
            interest,
            points,
            arguments,
        },
    )? {
        Answer::Watching { snapshot, watch } => {
            audit_named(&snapshot, claimed.uid, Some(claimed), words);
            Ok(Opened {
                known,
                token: watch,
                snapshot,
                area,
                action,
            })
        }
        other => Err(unexpected(&known, &other)),
    }
}

pub fn watch_next(
    known: &Known,
    token: &str,
    interest: Option<Vec<String>>,
    end: bool,
) -> Result<(Vec<Value>, Vec<String>), String> {
    match ask(
        known,
        QUICK,
        Request::WatchNext {
            watch: token.to_owned(),
            interest,
            end,
        },
    )? {
        Answer::Pushed { pushes, persons } => Ok((pushes.into_vec(), persons)),
        other => Err(unexpected(known, &other)),
    }
}

fn written(
    known: &Known,
    words: &[String],
    route: &str,
    uid: u32,
    management: Option<&super::Claimed>,
    carries: bool,
) -> Result<Carried, String> {
    let line = words.join(" ");
    if let Some(mandate) = management.and_then(|claimed| claimed.mandate) {
        return Err(format!(
            "`{line}` writes as the person at the login, so mandate {mandate} does not carry it; an agent writes through its own binding of the domain"
        ));
    }
    if carries {
        return Err(format!(
            "`{line}` writes as the person at the login and takes no file and no secret"
        ));
    }
    let answered = ask(
        known,
        SLOW,
        Request::Read {
            what: "write".to_owned(),
            arguments: login_arguments(words, uid, management),
        },
    );
    let (result, outcome) = match answered {
        Ok(Answer::Read(value)) => (
            "ok",
            Ok(Carried {
                lines: text_lines(&value),
                staged: false,
                submit: None,
            }),
        ),
        Ok(other) => ("refused", Err(unexpected(known, &other))),
        Err(error) => ("refused", Err(error)),
    };
    crate::durability::audit::domain_write(
        uid,
        management.map(|claimed| claimed.person.as_str()),
        management.map(|claimed| claimed.session.as_str()),
        &format!("{} {route}", known.name),
        result,
    );
    outcome
}

fn login_arguments(
    words: &[String],
    uid: u32,
    management: Option<&super::Claimed>,
) -> Map<String, Value> {
    let mut arguments = Map::new();
    arguments.insert("words".to_owned(), json!(words));
    arguments.insert("uid".to_owned(), json!(uid));
    if let Some(user) = crate::users::name_of(uid) {
        arguments.insert("user".to_owned(), json!(user));
    }
    let mut peer = json!({"uid": uid, "admin": management.is_some() || !matches!(crate::users::role(uid), crate::users::Role::User(_))});
    if let Some(claimed) = management {
        peer["person"] = json!(claimed.person);
        peer["session"] = json!(claimed.session);
    }
    arguments.insert("peer".to_owned(), peer);
    arguments
}

fn read_arguments(
    shared: &Shared,
    known: &Known,
    words: &[String],
    uid: u32,
    management: Option<&super::Claimed>,
) -> Map<String, Value> {
    let mut arguments = login_arguments(words, uid, management);
    if let Some(claimed) = management {
        let staged = shared.domain_staged(&claimed.label);
        let candidate = candidate_of(&staged, &known.name);
        if !candidate.is_empty() {
            arguments.insert("candidate".to_owned(), json!(candidate));
            if let Some(base) = staged
                .iter()
                .find(|one| one.domain == known.name)
                .map(|one| one.version.clone())
            {
                arguments.insert("base".to_owned(), json!(base));
            }
        }
    }
    arguments
}

fn audit_named(value: &Value, uid: u32, management: Option<&super::Claimed>, words: &[String]) {
    let Some(persons) = value.get("persons").and_then(Value::as_array) else {
        return;
    };
    if persons.is_empty() {
        return;
    }
    let named: Vec<String> = persons
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    crate::durability::audit::domain_read(
        uid,
        management.map(|claimed| claimed.person.as_str()),
        management.map(|claimed| claimed.session.as_str()),
        words,
        &named,
    );
}

fn text_lines(value: &Value) -> Vec<String> {
    match value {
        Value::Object(members) if members.contains_key("lines") => text_lines(&members["lines"]),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map_or_else(|| item.to_string(), str::to_owned)
            })
            .collect(),
        Value::String(text) => text.lines().map(str::to_owned).collect(),
        other => vec![other.to_string()],
    }
}

fn consequence_text(consequences: &[Consequence]) -> String {
    consequences
        .iter()
        .map(|consequence| {
            if consequence.sessions.is_empty() {
                consequence.reason.clone()
            } else {
                format!(
                    "{} (sessions {})",
                    consequence.reason,
                    consequence
                        .sessions
                        .iter()
                        .map(u64::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn candidate_of(staged: &[DomainStaged], domain: &str) -> Patch {
    staged
        .iter()
        .filter(|one| one.domain == domain)
        .flat_map(|one| one.patch.iter().cloned())
        .collect()
}

type Prepared = (Patch, String, Version, Vec<Vec<String>>);

fn prepared(known: &Known, words: &[String], candidate: Patch) -> Result<Prepared, String> {
    prepared_with(known, words, candidate, None)
}

fn prepared_with(
    known: &Known,
    words: &[String],
    candidate: Patch,
    file: Option<(usize, std::os::fd::OwnedFd)>,
) -> Result<Prepared, String> {
    let answered = match &file {
        Some((word, fd)) => ask_carrying(
            known,
            SLOW,
            Request::PrepareFile {
                words: words.to_vec(),
                candidate,
                word: *word,
            },
            Some(std::os::fd::AsFd::as_fd(fd)),
        ),
        None => ask(
            known,
            QUICK,
            Request::Prepare {
                words: words.to_vec(),
                candidate,
            },
        ),
    };
    match answered? {
        Answer::Prepared {
            patch,
            display,
            version,
            also,
        } => Ok((patch, display, version, also)),
        other => Err(unexpected(known, &other)),
    }
}

fn stale(earlier: &[DomainStaged], domain: &str, version: &Version) -> Result<(), String> {
    match earlier
        .iter()
        .find(|one| one.domain == domain && one.version != *version)
    {
        Some(older) => Err(format!(
            "{domain} changed since `{}` was staged; configuration discard, then stage again",
            older.line
        )),
        None => Ok(()),
    }
}

fn stage(
    shared: &Shared,
    known: &Known,
    digest: &str,
    words: &[String],
    claimed: &super::Claimed,
    file: Option<(usize, std::os::fd::OwnedFd)>,
) -> Result<Carried, String> {
    let earlier = shared.domain_staged(&claimed.label);
    let (patch, display, version, also) =
        prepared_with(known, words, candidate_of(&earlier, &known.name), file)?;
    stale(&earlier, &known.name, &version)?;
    let mut lines = Vec::new();
    let mut own = Vec::new();
    if !also.is_empty() {
        if earlier.iter().any(|one| one.domain == known.name) {
            return Err(format!(
                "`{}` stages lines of other domains before its own; commit or discard the earlier {} lines first",
                words.join(" "),
                known.name
            ));
        }
        let all = self::known(shared);
        for other in &also {
            let Some((domain, _)) = area_of(&all, other) else {
                own.push(own_line(known, other)?);
                if let Some(mandate) = claimed.mandate {
                    own_line_covered(shared, mandate, other)?;
                }
                continue;
            };
            if domain.name == known.name {
                return Err(format!(
                    "{} asked to stage `{}` of its own; a domain stages its own lines through its patch",
                    known.name,
                    other.join(" ")
                ));
            }
            let (other_digest, _) = grammar(&domain, "en")?;
            let so_far: Vec<DomainStaged> = earlier.iter().chain(&lines).cloned().collect();
            let (patch, display, version, nested) =
                prepared(&domain, other, candidate_of(&so_far, &domain.name))?;
            if !nested.is_empty() {
                return Err(format!(
                    "`{}` asked for further lines in turn; a line stages others only one level deep",
                    other.join(" ")
                ));
            }
            stale(&so_far, &domain.name, &version)?;
            lines.push(DomainStaged {
                domain: domain.name.clone(),
                line: display,
                patch,
                version,
                grammar: other_digest,
            });
        }
    }
    lines.push(DomainStaged {
        domain: known.name.clone(),
        line: display,
        patch,
        version,
        grammar: digest.to_owned(),
    });
    if claimed.mandate.is_some() {
        let mut answer = commit(
            shared,
            &claimed.label,
            &claimed.person,
            claimed.mandate,
            "",
            None,
            &[],
            Some((own, lines)),
        )?;
        answer.insert(
            0,
            "applied at once, as a line under a mandate is".to_owned(),
        );
        return Ok(Carried {
            lines: answer,
            staged: false,
            submit: None,
        });
    }
    let mut count = 0;
    let mut told = Vec::new();
    for one in own {
        let line = one.line.clone();
        count = shared.stage(&claimed.label, one).map_err(|error| {
            format!("{error}; the lines staged before it stay in the candidate, configuration discard removes them")
        })?;
        told.push(format!("service: {line} (staged before it)"));
    }
    for one in lines {
        if one.domain != known.name {
            told.push(format!("{}: {} (staged before it)", one.domain, one.line));
        }
        count = shared.stage_domain(&claimed.label, one);
    }
    told.push(format!(
        "staged in the candidate, which holds {count} change{}; configuration show diff shows it, configuration commit applies it",
        if count == 1 { "" } else { "s" }
    ));
    Ok(Carried {
        lines: told,
        staged: true,
        submit: None,
    })
}

fn own_line(known: &Known, words: &[String]) -> Result<history::Staged, String> {
    let refused = |why: &str| format!("{} asked to stage `{}`, {why}", known.name, words.join(" "));
    let staged = history::staged_of(words)?.ok_or_else(|| {
        refused("which no domain owns and which is no queue or group change of the service")
    })?;
    let queues = known
        .queues
        .as_deref()
        .ok_or_else(|| refused("but its declaration names no queues it may change"))?;
    let path =
        staged_path(&staged.operation).ok_or_else(|| refused("which names no queue or group"))?;
    let parent_inside = match &staged.operation {
        crate::objects::Operation::Move { parent, .. } => within(queues, parent),
        _ => true,
    };
    if !within(queues, path) || !parent_inside {
        return Err(refused(&format!(
            "outside the group {queues} its declaration names"
        )));
    }
    Ok(staged)
}

fn own_line_covered(shared: &Shared, mandate: u64, words: &[String]) -> Result<(), String> {
    let (found, _) = shared
        .mandate(mandate)
        .ok_or_else(|| format!("mandate {mandate} no longer exists"))?;
    let area = words.first().map(String::as_str).unwrap_or_default();
    let action = words.get(2).map(String::as_str).unwrap_or_default();
    if found.covers(area, action) {
        Ok(())
    } else {
        Err(format!("mandate {mandate} does not cover {area} {action}"))
    }
}

fn staged_path(operation: &crate::objects::Operation) -> Option<&str> {
    use crate::objects::Operation;
    match operation {
        Operation::List => None,
        Operation::Show { path }
        | Operation::Create { path, .. }
        | Operation::Set { path, .. }
        | Operation::Unset { path, .. }
        | Operation::Rename { path, .. }
        | Operation::Move { path, .. }
        | Operation::Pause { path, .. }
        | Operation::Close { path, .. }
        | Operation::Remove { path } => Some(path),
    }
}

fn grouped(staged: &[DomainStaged]) -> Vec<(String, Version, Patch, String, Vec<String>)> {
    let mut groups: Vec<(String, Version, Patch, String, Vec<String>)> = Vec::new();
    for one in staged {
        match groups.iter_mut().find(|group| group.0 == one.domain) {
            Some(group) => {
                group.2.extend(one.patch.iter().cloned());
                group.4.push(one.line.clone());
            }
            None => groups.push((
                one.domain.clone(),
                one.version.clone(),
                one.patch.clone(),
                one.grammar.clone(),
                vec![one.line.clone()],
            )),
        }
    }
    groups
}

fn domain_named(known: &[Known], name: &str) -> Result<Known, String> {
    known
        .iter()
        .find(|domain| domain.name == name)
        .cloned()
        .ok_or_else(|| format!("the domain {name} is no longer declared"))
}

fn checked(
    known: &Known,
    version: &Version,
    patch: &Patch,
    sessions: &[Session],
) -> Result<(Vec<String>, Vec<Consequence>), String> {
    match ask(
        known,
        QUICK,
        Request::Check {
            version: version.clone(),
            patch: patch.clone(),
            sessions: sessions.to_vec(),
        },
    )? {
        Answer::Checked {
            mut diff,
            consequences,
            findings,
        } => {
            diff.extend(findings.iter().map(|finding| {
                format!(
                    "{:<5} {:<12} {}: {}",
                    finding.severity, finding.topic, finding.object, finding.text
                )
            }));
            Ok((diff, consequences))
        }
        other => Err(unexpected(known, &other)),
    }
}

pub fn diff(shared: &Shared, label: &str) -> Result<Vec<String>, String> {
    let (mut lines, staged) = shared.candidate_with_domains(label)?;
    let known = known(shared);
    let sessions = shared.domain_sessions();
    for (name, version, patch, _, _) in grouped(&staged) {
        let domain = domain_named(&known, &name)?;
        let (diff, consequences) = checked(&domain, &version, &patch, &sessions)?;
        lines.extend(diff.iter().map(|line| format!("{name}: {line}")));
        for consequence in consequences {
            lines.push(format!(
                "{name}: {}; {}",
                consequence.reason,
                match &consequence.requires {
                    Requires::Confirmed => "commit it with confirmed MINUTES".to_owned(),
                    Requires::Keyword(word) => format!("commit it with accept {word}"),
                }
            ));
        }
    }
    Ok(lines)
}

fn undo_parts(applied: &[(Known, DomainPart)]) -> Vec<String> {
    let mut lines = Vec::new();
    for (domain, part) in applied.iter().rev() {
        let current = match ask(domain, QUICK, Request::Version) {
            Ok(Answer::Version(version)) => version,
            Ok(other) => {
                lines.push(unexpected(domain, &other));
                continue;
            }
            Err(error) => {
                lines.push(error);
                continue;
            }
        };
        match ask(
            domain,
            SLOW,
            Request::Apply {
                change: 0,
                version: current,
                patch: part.inverse.clone(),
            },
        ) {
            Ok(Answer::Applied { .. }) => {}
            Ok(other) => lines.push(unexpected(domain, &other)),
            Err(error) => lines.push(error),
        }
    }
    lines
}

#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a separate input of the call; no existing type groups them"
)]
pub fn commit(
    shared: &Shared,
    label: &str,
    person: &str,
    mandate: Option<u64>,
    comment: &str,
    confirm_minutes: Option<u64>,
    accept: &[String],
    now: Option<(Vec<history::Staged>, Vec<DomainStaged>)>,
) -> Result<Vec<String>, String> {
    let _serial = COMMITS.lock().unwrap_or_else(|p| p.into_inner());
    let (own, staged) = match now {
        Some(now) => now,
        None => shared.take_candidate(label)?,
    };
    let restore = |own: Vec<history::Staged>, staged: Vec<DomainStaged>| {
        shared.restore_candidate(label, own, staged);
    };
    let known = known(shared);
    let sessions = shared.domain_sessions();
    let mut confirm_minutes = confirm_minutes;
    let mut plan = Vec::new();
    for (name, version, patch, digest, lines) in grouped(&staged) {
        let prepared = domain_named(&known, &name).and_then(|domain| {
            let (current, _) = grammar(&domain, "en")?;
            if current != digest {
                return Err(format!(
                    "{name} restarted with another grammar since its lines were staged; configuration discard, then stage again"
                ));
            }
            Ok(domain)
        });
        match prepared {
            Ok(domain) => plan.push((domain, version, patch, lines)),
            Err(error) => {
                restore(own, staged);
                return Err(error);
            }
        }
    }
    let mut applied: Vec<(Known, DomainPart)> = Vec::new();
    let mut domain_lines = Vec::new();
    for (domain, version, patch, lines) in &plan {
        let checked = checked(domain, version, patch, &sessions).and_then(|(_, consequences)| {
            let missing = unmet(
                &domain.name,
                &consequences,
                "commit",
                &mut confirm_minutes,
                mandate,
                accept,
            );
            if missing.is_empty() {
                Ok(())
            } else {
                Err(missing.join("; "))
            }
        });
        let result = checked.and_then(|()| {
            match ask(
                domain,
                SLOW,
                Request::Apply {
                    change: shared.next_change_id(),
                    version: version.clone(),
                    patch: patch.clone(),
                },
            )? {
                Answer::Applied {
                    before,
                    after,
                    inverse,
                    diff,
                } => Ok(DomainPart {
                    domain: domain.name.clone(),
                    before,
                    after,
                    patch: patch.clone(),
                    inverse,
                    diff,
                }),
                other => Err(unexpected(domain, &other)),
            }
        });
        match result {
            Ok(part) => {
                domain_lines.extend(lines.iter().map(|line| format!("{}: {line}", domain.name)));
                applied.push((domain.clone(), part));
            }
            Err(error) => {
                let undone = undo_parts(&applied);
                restore(own, staged);
                return Err(rolled_back(error, &undone));
            }
        }
    }
    let parts: Vec<DomainPart> = applied.iter().map(|(_, part)| part.clone()).collect();
    match shared.commit_parts(
        label,
        &own,
        person,
        mandate,
        comment,
        confirm_minutes,
        parts,
        domain_lines,
    ) {
        Ok(lines) => Ok(lines),
        Err(error) => {
            let undone = undo_parts(&applied);
            restore(own, staged);
            Err(rolled_back(error, &undone))
        }
    }
}

fn unmet(
    domain: &str,
    consequences: &[Consequence],
    verb: &str,
    confirm_minutes: &mut Option<u64>,
    mandate: Option<u64>,
    accept: &[String],
) -> Vec<String> {
    let mut missing = Vec::new();
    for consequence in consequences {
        match &consequence.requires {
            Requires::Confirmed if confirm_minutes.is_none() && mandate.is_some() => {
                *confirm_minutes = Some(AGENT_CONFIRM_MINUTES);
            }
            Requires::Confirmed if confirm_minutes.is_none() => missing.push(format!(
                "{domain}: {}; {verb} it with confirmed MINUTES",
                consequence.reason
            )),
            Requires::Keyword(word) if !accept.contains(word) => missing.push(format!(
                "{domain}: {}; {verb} it with accept {word}",
                consequence.reason
            )),
            _ => {}
        }
    }
    missing
}

pub struct Asked<'a> {
    pub confirm_minutes: Option<u64>,
    pub accept: &'a [String],
    pub mandate: Option<u64>,
}

fn rolled_back(error: String, undone: &[String]) -> String {
    if undone.is_empty() {
        format!("{error}; nothing of this change was applied")
    } else {
        format!(
            "{error}; undoing what was applied did not succeed everywhere, and these domains are in a wrong state: {}",
            undone.join("; ")
        )
    }
}

pub fn undo(
    shared: &Shared,
    id: u64,
    person: &str,
    session: &str,
    comment: &str,
    asked: Option<Asked>,
) -> Result<Vec<String>, String> {
    undo_judged(shared, id, person, session, comment, asked).map_err(Failure::text)
}

fn asked_undo(
    shared: &Shared,
    change: &history::Change,
    session: &str,
    known: &[Known],
    asked: &Asked,
) -> Result<Option<u64>, String> {
    let id = change.id;
    let mut confirm_minutes = asked.confirm_minutes;
    let sessions = shared.domain_sessions();
    let mut missing = Vec::new();
    for part in change.domains.iter().rev() {
        let domain = domain_named(known, &part.domain)?;
        let current = match ask(&domain, QUICK, Request::Version)? {
            Answer::Version(version) => version,
            other => return Err(unexpected(&domain, &other)),
        };
        let (_, consequences) = checked(&domain, &current, &part.inverse, &sessions)?;
        missing.extend(unmet(
            &part.domain,
            &consequences,
            "undo",
            &mut confirm_minutes,
            asked.mandate,
            asked.accept,
        ));
    }
    if !missing.is_empty() {
        return Err(format!(
            "undoing change {id} would {}; nothing was undone",
            missing.join("; ")
        ));
    }
    if confirm_minutes.is_some()
        && let Some(refusal) = super::management_service::confirmed_undo_refused(change, session)
    {
        return Err(refusal);
    }
    Ok(confirm_minutes)
}

fn undone_part(
    shared: &Shared,
    (known, loaded): (&[Known], bool),
    part: &DomainPart,
) -> Result<(Known, DomainPart), Failure> {
    let domain = domain_named(known, &part.domain).map_err(|error| {
        if loaded {
            Failure::Lasting(error)
        } else {
            Failure::Passing(error)
        }
    })?;
    let current = match ask(&domain, QUICK, Request::Version).map_err(Failure::Passing)? {
        Answer::Version(version) => version,
        other => return Err(Failure::Lasting(unexpected(&domain, &other))),
    };
    let answer = asked(
        &domain,
        SLOW,
        Request::Apply {
            change: shared.next_change_id(),
            version: current,
            patch: part.inverse.clone(),
        },
        None,
    )
    .map_err(|unasked| match unasked {
        Unasked::NotSent(error) => Failure::Passing(error),
        Unasked::Unanswered(error) => Failure::Lasting(format!(
            "{error}; whether {} applied the rollback is not known, so it is not sent again",
            domain.name
        )),
    })?;
    match answer {
        Answer::Applied {
            before,
            after,
            inverse,
            diff,
        } => Ok((
            domain,
            DomainPart {
                domain: part.domain.clone(),
                before,
                after,
                patch: part.inverse.clone(),
                inverse,
                diff,
            },
        )),
        Answer::Stale { holds } => Err(Failure::Stale(format!(
            "{} changed while the rollback was applied (it now holds version {})",
            domain.name, holds.counter
        ))),
        other => Err(Failure::Lasting(unexpected(&domain, &other))),
    }
}

fn redone(failure: Failure, undone: &[(Known, DomainPart)]) -> Failure {
    let wrong = undo_parts(undone);
    let class = |text: String| match &failure {
        _ if !wrong.is_empty() => Failure::Lasting(text),
        Failure::Passing(_) => Failure::Passing(text),
        Failure::Stale(_) => Failure::Stale(text),
        Failure::Lasting(_) | Failure::Settled(_) => Failure::Lasting(text),
    };
    class(rolled_back(failure.clone().text(), &wrong))
}

pub fn undo_judged(
    shared: &Shared,
    id: u64,
    person: &str,
    session: &str,
    comment: &str,
    asked: Option<Asked>,
) -> Result<Vec<String>, Failure> {
    let _serial = COMMITS.lock().unwrap_or_else(|p| p.into_inner());
    let change = shared
        .change_of(id)
        .ok_or_else(|| Failure::Lasting(format!("there is no change {id}")))?;
    if asked.is_none()
        && let Some(why) = settled(&change)
    {
        return Err(Failure::Settled(why));
    }
    if let Some(by) = change.undone_by {
        return Err(Failure::Lasting(format!(
            "change {id} was undone by change {by}"
        )));
    }
    let (known, loaded) = shared.known_and_loaded();
    let confirm_minutes = match &asked {
        Some(asked) => {
            asked_undo(shared, &change, session, &known, asked).map_err(Failure::Lasting)?
        }
        None => None,
    };
    let rollback = asked.is_none() && !change.domains.is_empty();
    if rollback {
        shared
            .rollback_sending(id, true)
            .map_err(Failure::Passing)?;
    }
    let mut undone: Vec<(Known, DomainPart)> = Vec::new();
    for part in change.domains.iter().rev() {
        match undone_part(shared, (&known, loaded), part) {
            Ok(done) => undone.push(done),
            Err(failure) => {
                let failure = redone(failure, &undone);
                if rollback {
                    let _ = shared.rollback_sending(id, false);
                }
                return Err(failure);
            }
        }
    }
    let parts: Vec<DomainPart> = undone.iter().map(|(_, part)| part.clone()).collect();
    let recorded = match asked {
        Some(_) => shared.undo_asked_with_domains(id, person, session, confirm_minutes, parts),
        None => shared.undo_with_domains(id, person, session, comment, parts),
    };
    recorded.map_err(|error| {
        let failure = redone(Failure::Passing(error), &undone);
        if rollback {
            let _ = shared.rollback_sending(id, false);
        }
        failure
    })
}

pub fn drain(shared: &Shared) {
    let mut held: Vec<String> = Vec::new();
    for rollback in shared.take_domain_rollbacks(now_ms()) {
        let id = rollback.id;
        let names: Vec<String> = shared
            .change_of(id)
            .map(|change| change.domains.into_iter().map(|part| part.domain).collect())
            .unwrap_or_default();
        if names.iter().any(|name| held.contains(name)) {
            shared.put_back(rollback);
            continue;
        }
        match undo_judged(shared, id, "service", "", &rollback.reason, None) {
            Ok(lines) => {
                for line in lines {
                    crate::service::log::info(&format!("change {id} rolled back: {line}"));
                }
            }
            Err(failure) => {
                if matches!(failure, Failure::Passing(_) | Failure::Stale(_)) {
                    held.extend(names);
                }
                shared.rollback_failed(rollback, failure, now_ms());
            }
        }
    }
}

pub fn history_call(shared: &Shared, call: &history::Call) -> Option<Response> {
    use history::Call;
    let (person, label, mandate) = shared.history_caller();
    let told = |result: Result<Vec<String>, String>| match result {
        Ok(lines) => Response::Extended {
            answer: Box::new(crate::cli2::Answer::History { lines }),
        },
        Err(message) => Response::Error { message },
    };
    match call {
        Call::Diff => {
            let label = label?;
            shared
                .has_domain_candidate(&label)
                .then(|| told(diff(shared, &label)))
        }
        Call::Commit {
            comment,
            confirm_minutes,
            accept,
        } => {
            let label = label?;
            shared.has_domain_candidate(&label).then(|| {
                told(commit(
                    shared,
                    &label,
                    &person,
                    mandate,
                    comment,
                    *confirm_minutes,
                    accept,
                    None,
                ))
            })
        }
        Call::Undo {
            id,
            confirm_minutes,
            accept,
        } => shared.change_has_domains(*id).then(|| {
            told(undo(
                shared,
                *id,
                &person,
                label.as_deref().unwrap_or_default(),
                "",
                Some(Asked {
                    confirm_minutes: *confirm_minutes,
                    accept,
                    mandate,
                }),
            ))
        }),
        Call::Cancel => {
            let label = label?;
            let pending = shared.pending_changes(&label);
            pending
                .iter()
                .any(|id| shared.change_has_domains(*id))
                .then(|| {
                    let mut lines = Vec::new();
                    let mut held: Vec<String> = Vec::new();
                    for id in pending.into_iter().rev() {
                        let names: Vec<String> = shared
                            .change_of(id)
                            .map(|change| {
                                change.domains.into_iter().map(|part| part.domain).collect()
                            })
                            .unwrap_or_default();
                        if names.iter().any(|name| held.contains(name)) {
                            shared.queue_domain_rollback(id, "configuration cancel");
                            lines.push(format!(
                                "change {id} waits until the newer change of its domains is rolled back"
                            ));
                            continue;
                        }
                        match undo_judged(shared, id, "service", &label, "configuration cancel", None) {
                            Ok(_) => lines.push(format!("change {id} rolled back")),
                            Err(failure @ (Failure::Passing(_) | Failure::Stale(_))) => {
                                held.extend(names);
                                lines.push(format!(
                                    "change {id} could not be rolled back yet and is tried again: {}",
                                    failure.clone().text()
                                ));
                                shared.rollback_failed(
                                    Rollback::fresh(id, "configuration cancel"),
                                    failure,
                                    now_ms(),
                                );
                            }
                            Err(Failure::Lasting(error)) => {
                                lines.push(shared.not_rolled_back(id, &error))
                            }
                            Err(Failure::Settled(why)) => lines.push(why),
                        }
                    }
                    told(Ok(lines))
                })
        }
        _ => None,
    }
}

pub fn granted_act(
    shared: &Shared,
    service: &str,
    grants: &[crate::services::domain::Grant],
    domain: &str,
    words: &[String],
) -> Result<Vec<String>, String> {
    let known = known(shared);
    let target = domain_named(&known, domain)?;
    let (_, area_words) = area_of(std::slice::from_ref(&target), words)
        .ok_or_else(|| format!("`{}` is not a line of the domain {domain}", words.join(" ")))?;
    let (_, routes) = grammar(&target, "en")?;
    let (kind, action) = kind_of(&routes, words, area_words)
        .ok_or_else(|| format!("`{}` is not a line of the domain {domain}", words.join(" ")))?;
    let area = words[..area_words].join(" ");
    if kind != "acts" {
        return Err(format!(
            "`{}` is not an act; a service is granted acts only, never configuration",
            words.join(" ")
        ));
    }
    if !grants
        .iter()
        .any(|grant| grant.domain == domain && grant.area == area && grant.action == action)
    {
        return Err(format!(
            "the service {service} is not granted {domain} {area} {action}; its declaration's may_act names what it may do"
        ));
    }
    let peer = crate::durability::peer::current();
    let person = format!("service {service}");
    let session = format!("service:{service}");
    let answer = ask(
        &target,
        SLOW,
        Request::Act {
            words: words.to_vec(),
            sessions: shared.domain_sessions(),
            force: true,
        },
    );
    let (result, outcome) = match answer {
        Ok(Answer::Acted { lines, .. }) => ("exit 0", Ok(lines)),
        Ok(other) => ("refused", Err(unexpected(&target, &other))),
        Err(error) => ("refused", Err(error)),
    };
    crate::durability::audit::management(peer, &person, &session, words, result);
    crate::durability::audit::flush();
    outcome
}

pub fn grammar_routes(shared: &Shared, language: &str) -> (Vec<Value>, Vec<Value>) {
    let mut routes = Vec::new();
    let mut states = Vec::new();
    for domain in known(shared) {
        match grammar(&domain, language) {
            Ok((digest, found)) => {
                states.push(json!({"domain": domain.name, "areas": domain.areas, "state": "running", "digest": digest}));
                routes.extend(found.into_iter().map(|mut route| {
                    route["domain"] = json!(domain.name);
                    route
                }));
            }
            Err(error) => {
                states.push(json!({"domain": domain.name, "areas": domain.areas, "state": domain.phase, "error": error}));
            }
        }
    }
    (routes, states)
}

fn names_arguments(
    kind: &str,
    prefix: &str,
    name: Option<&str>,
    line: &[String],
    peer: &Value,
    candidate: Patch,
) -> Map<String, Value> {
    let mut arguments = Map::new();
    arguments.insert("kind".to_owned(), json!(kind));
    arguments.insert("prefix".to_owned(), json!(prefix));
    if let Some(name) = name {
        arguments.insert("name".to_owned(), json!(name));
    }
    if !line.is_empty() {
        arguments.insert("line".to_owned(), json!(line));
    }
    if !peer.is_null() {
        arguments.insert("peer".to_owned(), peer.clone());
    }
    if !candidate.is_empty() {
        arguments.insert("candidate".to_owned(), json!(candidate));
    }
    arguments
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Declared {
    Not,
    InValues,
    AsName,
}

fn declares(routes: &[Value], kind: &str) -> Declared {
    let valued = |list: &Value| {
        list.as_array()
            .is_some_and(|items| items.iter().any(|item| item["value"]["kind"] == kind))
    };
    if routes.iter().any(|route| route["name_kind"] == kind) {
        Declared::AsName
    } else if routes
        .iter()
        .any(|route| valued(&route["keywords"]) || valued(&route["operands"]))
    {
        Declared::InValues
    } else {
        Declared::Not
    }
}

pub fn names(
    shared: &Shared,
    kind: &str,
    prefix: &str,
    name: Option<&str>,
    line: &[String],
    peer: &Value,
    session: Option<&str>,
) -> Option<Result<Vec<(String, String)>, String>> {
    let known = known(shared);
    if known.is_empty() {
        return None;
    }
    let staged = session
        .map(|label| shared.domain_staged(label))
        .unwrap_or_default();
    let mut errors = Vec::new();
    let mut asked: Vec<(Declared, &Known)> = Vec::new();
    for domain in &known {
        match grammar(domain, "en") {
            Ok((_, routes)) => match declares(&routes, kind) {
                Declared::Not => {}
                declared => asked.push((declared, domain)),
            },
            Err(error) => errors.push(error),
        }
    }
    asked.sort_by_key(|left| std::cmp::Reverse(left.0));
    for (_, domain) in asked {
        let arguments = names_arguments(
            kind,
            prefix,
            name,
            line,
            peer,
            candidate_of(&staged, &domain.name),
        );
        match ask(
            domain,
            QUICK,
            Request::Read {
                what: "names".to_owned(),
                arguments,
            },
        ) {
            Ok(Answer::Read(Value::Array(items))) => {
                return Some(Ok(items
                    .iter()
                    .filter_map(|item| {
                        Some((
                            item[0].as_str()?.to_owned(),
                            item[1].as_str().unwrap_or_default().to_owned(),
                        ))
                    })
                    .collect()));
            }
            Ok(_) => {}
            Err(error) => errors.push(error),
        }
    }
    if errors.is_empty() {
        None
    } else {
        Some(Err(format!(
            "no running domain answers names of the kind {kind}: {}",
            errors.join("; ")
        )))
    }
}

impl super::Daemon {
    pub(crate) fn domains_known(&self) -> Vec<Known> {
        self.services
            .entries
            .iter()
            .filter_map(|(name, entry)| {
                let declaration = entry.declaration.as_ref().ok()?;
                let domain = declaration.domain.as_ref()?;
                let running = entry.phase == crate::services::Phase::Running;
                Some(Known {
                    name: name.clone(),
                    socket: domain.socket.clone(),
                    areas: domain.areas.clone(),
                    queues: domain.queues.clone(),
                    submits: domain.submits.clone(),
                    job: entry.job.filter(|_| running),
                    phase: entry.phase.word().to_owned(),
                })
            })
            .collect()
    }

    pub(crate) fn domain_areas(&self) -> Vec<String> {
        self.domains_known()
            .into_iter()
            .flat_map(|domain| domain.areas)
            .collect()
    }
}

impl Shared {
    fn locked(&self) -> std::sync::MutexGuard<'_, super::Daemon> {
        self.daemon.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn domain_staged(&self, label: &str) -> Vec<DomainStaged> {
        self.locked().domain_staged(label)
    }

    pub(crate) fn stage_domain(&self, label: &str, staged: DomainStaged) -> usize {
        let count = self.locked().stage_domain(label, staged);
        self.changed.notify_all();
        count
    }

    pub(crate) fn has_domain_candidate(&self, label: &str) -> bool {
        !self.locked().domain_staged(label).is_empty()
    }

    pub(crate) fn candidate_with_domains(
        &self,
        label: &str,
    ) -> Result<(Vec<String>, Vec<DomainStaged>), String> {
        let daemon = self.locked();
        Ok((daemon.candidate_diff(label)?, daemon.domain_staged(label)))
    }

    pub(crate) fn take_candidate(
        &self,
        label: &str,
    ) -> Result<(Vec<history::Staged>, Vec<DomainStaged>), String> {
        let mut daemon = self.locked();
        let (own, staged) = daemon.take_candidate(label);
        if let Err(error) = daemon.committable(label, &own) {
            daemon.restore_candidate(label, own, staged);
            return Err(error);
        }
        if own.is_empty() && staged.is_empty() {
            return Err("the candidate holds no change".to_owned());
        }
        Ok((own, staged))
    }

    pub(crate) fn restore_candidate(
        &self,
        label: &str,
        own: Vec<history::Staged>,
        staged: Vec<DomainStaged>,
    ) {
        self.locked().restore_candidate(label, own, staged);
    }

    pub(crate) fn domain_sessions(&self) -> Vec<Session> {
        self.locked().sessions()
    }

    pub(crate) fn next_change_id(&self) -> u64 {
        self.locked().next_change_id()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a separate input of the call; no existing type groups them"
    )]
    pub(crate) fn commit_parts(
        &self,
        label: &str,
        own: &[history::Staged],
        person: &str,
        mandate: Option<u64>,
        comment: &str,
        confirm_minutes: Option<u64>,
        parts: Vec<DomainPart>,
        domain_lines: Vec<String>,
    ) -> Result<Vec<String>, String> {
        let result = self.locked().commit_parts(
            label,
            own,
            person,
            mandate,
            comment,
            confirm_minutes,
            parts,
            domain_lines,
        );
        self.changed.notify_all();
        result
    }

    pub(crate) fn change_of(&self, id: u64) -> Option<history::Change> {
        self.locked().change_of(id)
    }

    pub(crate) fn change_has_domains(&self, id: u64) -> bool {
        self.locked().has_domains(id)
    }

    pub(crate) fn pending_changes(&self, label: &str) -> Vec<u64> {
        self.locked().pending_of(label)
    }

    pub(crate) fn undo_with_domains(
        &self,
        id: u64,
        person: &str,
        session: &str,
        comment: &str,
        parts: Vec<DomainPart>,
    ) -> Result<Vec<String>, String> {
        let result = self
            .locked()
            .undo_change(id, person, session, comment, None, parts)
            .map(|change| {
                let mut lines = vec![format!("change {id} undone as change {}", change.id)];
                lines.extend(history::diff_lines(&change.touched));
                lines.extend(history::domain_lines(&change.domains));
                lines
            });
        self.changed.notify_all();
        result
    }

    pub(crate) fn undo_asked_with_domains(
        &self,
        id: u64,
        person: &str,
        session: &str,
        confirm_minutes: Option<u64>,
        parts: Vec<DomainPart>,
    ) -> Result<Vec<String>, String> {
        let result = self
            .locked()
            .undo_asked(id, person, session, confirm_minutes, parts);
        self.changed.notify_all();
        result
    }

    pub(crate) fn take_domain_rollbacks(&self, now: u64) -> Vec<Rollback> {
        self.locked().take_domain_rollbacks(now)
    }

    pub(crate) fn known_and_loaded(&self) -> (Vec<Known>, bool) {
        let daemon = self.locked();
        (daemon.domains_known(), daemon.services.active())
    }

    pub(crate) fn rollback_sending(&self, id: u64, sending: bool) -> Result<(), String> {
        self.locked().rollback_sending(id, sending)
    }

    pub(crate) fn put_back(&self, rollback: Rollback) {
        self.locked().put_back(rollback);
    }

    pub(crate) fn rollback_failed(&self, rollback: Rollback, failure: Failure, now: u64) {
        self.locked().rollback_failed(rollback, failure, now);
        self.changed.notify_all();
    }

    pub(crate) fn not_rolled_back(&self, id: u64, reason: &str) -> String {
        let line = self.locked().not_rolled_back(id, reason);
        self.changed.notify_all();
        line
    }

    pub(crate) fn queue_domain_rollback(&self, id: u64, reason: &str) {
        self.locked().queue_domain_rollback(id, reason);
    }

    pub(crate) fn history_caller(&self) -> (String, Option<String>, Option<u64>) {
        self.locked().caller()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn consequence(requires: Requires) -> Consequence {
        Consequence {
            kind: "cut-off".to_owned(),
            reason: "session 68 may be cut off".to_owned(),
            sessions: vec![68],
            requires,
        }
    }

    #[test]
    fn an_undo_passes_the_consequences_by_the_words_a_commit_takes() {
        let both = [
            consequence(Requires::Confirmed),
            consequence(Requires::Keyword("cut-off".to_owned())),
        ];
        let mut minutes = None;
        let missing = unmet("network", &both, "undo", &mut minutes, None, &[]);
        assert_eq!(
            missing,
            [
                "network: session 68 may be cut off; undo it with confirmed MINUTES",
                "network: session 68 may be cut off; undo it with accept cut-off"
            ]
        );
        let mut minutes = Some(5);
        let accepted = ["cut-off".to_owned()];
        assert!(unmet("network", &both, "undo", &mut minutes, None, &accepted).is_empty());
        assert_eq!(minutes, Some(5));
        let mut minutes = None;
        assert!(unmet("network", &both, "undo", &mut minutes, Some(4), &accepted).is_empty());
        assert_eq!(minutes, Some(AGENT_CONFIRM_MINUTES));
        let mut minutes = None;
        let wrong = ["other".to_owned()];
        assert_eq!(
            unmet("network", &both[1..], "undo", &mut minutes, None, &wrong).len(),
            1
        );
    }

    fn words(text: &str) -> Vec<String> {
        text.split(' ').map(str::to_owned).collect()
    }

    #[test]
    fn names_are_asked_only_of_a_domain_whose_grammar_declares_the_kind() {
        let routes = vec![
            json!({"area": "printer", "name": "named", "name_kind": "printer",
                "keywords": [], "operands": []}),
            json!({"area": "print", "name": "named", "name_kind": "path",
                "keywords": [{"word": "printer", "value": {"kind": "printer"}}],
                "operands": [{"name": "KEYWORD", "value": {"kind": "words", "words": ["uri"]}}]}),
        ];
        assert!(declares(&routes, "printer") == Declared::AsName);
        assert!(declares(&routes, "path") == Declared::AsName);
        assert!(declares(&routes, "words") == Declared::InValues);
        assert!(declares(&routes, "interface") == Declared::Not);
        assert!(declares(&[], "printer") == Declared::Not);
        assert!(Declared::AsName > Declared::InValues && Declared::InValues > Declared::Not);
    }

    #[test]
    fn names_carry_the_candidate_only_when_lines_are_staged_and_the_name_line_and_peer_when_given()
    {
        let plain = names_arguments("link", "b", None, &[], &Value::Null, Vec::new());
        assert_eq!(plain.get("candidate"), None);
        assert_eq!(plain.get("name"), None);
        assert_eq!(plain.get("prefix"), Some(&json!("b")));
        let named = names_arguments(
            "printer-media",
            "",
            Some("eth0"),
            &[
                "print".to_owned(),
                "printer".to_owned(),
                "brother".to_owned(),
            ],
            &json!({"uid": 1000, "job": 42, "management": "session-7"}),
            Vec::new(),
        );
        assert_eq!(named.get("name"), Some(&json!("eth0")));
        assert_eq!(
            named.get("peer"),
            Some(&json!({"uid": 1000, "job": 42, "management": "session-7"}))
        );
        assert_eq!(plain.get("peer"), None);
        assert_eq!(
            named.get("line"),
            Some(&json!(["print", "printer", "brother"]))
        );
        assert_eq!(plain.get("line"), None);
        let Ok(path) = job_domain::Pointer::parse("/links/br0") else {
            panic!("a pointer");
        };
        let staged = vec![job_domain::Operation::Add {
            path,
            value: json!({"kind": "bridge"}),
        }];
        let carried = names_arguments("link", "b", None, &[], &Value::Null, staged.clone());
        assert_eq!(carried.get("candidate"), Some(&json!(staged)));
    }

    #[test]
    fn names_carry_only_the_asking_domains_staged_lines() {
        let Ok(path) = job_domain::Pointer::parse("/links/br0") else {
            panic!("a pointer");
        };
        let ours = job_domain::Operation::Remove { path };
        let staged_by = |domain: &str, patch: Patch| DomainStaged {
            domain: domain.to_owned(),
            line: String::new(),
            patch,
            version: Version {
                counter: 1,
                digest: String::new(),
            },
            grammar: String::new(),
        };
        let staged = vec![
            staged_by("network", vec![ours.clone()]),
            staged_by("mail", Vec::new()),
        ];
        assert_eq!(candidate_of(&staged, "network"), vec![ours]);
        assert!(candidate_of(&staged, "printing").is_empty());
    }

    fn known_domain(areas: &[&str]) -> Known {
        Known {
            name: "network".to_owned(),
            socket: PathBuf::from("/run/network/domain.sock"),
            areas: areas.iter().map(|area| (*area).to_owned()).collect(),
            queues: None,
            submits: Vec::new(),
            job: Some(7),
            phase: "running".to_owned(),
        }
    }

    fn fake_domain(name: &str, languages: &[&str]) -> Option<(Known, std::thread::JoinHandle<()>)> {
        let directory =
            std::env::temp_dir().join(format!("job-language-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&directory).ok()?;
        let socket = directory.join("domain.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = std::os::unix::net::UnixListener::bind(&socket).ok()?;
        let languages: Vec<String> = languages.iter().map(|tag| (*tag).to_owned()).collect();
        let serving = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                let mut handle =
                    |request: Request, _: Option<std::os::fd::OwnedFd>, language: &str| {
                        match request {
                            Request::Grammar => Answer::Grammar {
                                digest: "d".to_owned(),
                                routes: Vec::new(),
                                languages: languages.clone(),
                            },
                            _ => Answer::Acted {
                                lines: vec![language.to_owned()],
                                file: None,
                            },
                        }
                    };
                let _ = job_domain::serve_connection_in_language(stream, &mut handle);
            }
        });
        let mut known = known_domain(&["fake"]);
        known.name = name.to_owned();
        known.socket = socket;
        Some((known, serving))
    }

    fn heard(known: &Known, language: Option<&str>) -> Option<String> {
        let act = Request::Act {
            words: vec!["fake".to_owned(), "show".to_owned()],
            sessions: Vec::new(),
            force: false,
        };
        match crate::reader::within(language, || ask(known, QUICK, act)) {
            Ok(Answer::Acted { lines, .. }) => lines.first().cloned(),
            _ => None,
        }
    }

    #[test]
    fn only_a_domain_whose_grammar_names_languages_hears_the_reader_s_language() {
        let Some((declaring, first)) = fake_domain("declaring", &["en", "de"]) else {
            return;
        };
        assert_eq!(heard(&declaring, Some("de-DE")).as_deref(), Some("de-DE"));
        let Some((silent, second)) = fake_domain("silent", &[]) else {
            return;
        };
        assert_eq!(heard(&silent, Some("de-DE")).as_deref(), Some("en"));
        assert!(first.join().is_ok() && second.join().is_ok());
    }

    #[test]
    fn a_watch_ends_under_a_revoked_an_expired_or_a_narrower_mandate() {
        let mandate = crate::management::mandate::Mandate {
            id: 12,
            session: 7,
            person: "admin".to_owned(),
            person_uid: 1003,
            scope: vec!["firewall".to_owned()],
            actions: vec!["log".to_owned(), "show".to_owned()],
            confirm: Vec::new(),
            until_ms: Some(2_000),
            created_ms: 1_000,
            revoked_ms: None,
        };
        let now = 1_500;
        assert_eq!(
            mandate_covers(&mandate, mandate.current(now, true), "firewall", "log"),
            Ok(())
        );
        let revoked = crate::management::mandate::Mandate {
            revoked_ms: Some(1_200),
            ..mandate.clone()
        };
        assert!(
            mandate_covers(&revoked, revoked.current(now, true), "firewall", "log")
                .is_err_and(|reason| reason.contains("revoked or has ended"))
        );
        assert!(
            mandate_covers(&mandate, mandate.current(2_000, true), "firewall", "log")
                .is_err_and(|reason| reason.contains("revoked or has ended"))
        );
        assert!(
            mandate_covers(&mandate, mandate.current(now, true), "firewall", "live")
                .is_err_and(|reason| reason == "mandate 12 does not cover firewall live")
        );
        assert!(
            mandate_covers(&mandate, mandate.current(now, true), "net", "show")
                .is_err_and(|reason| reason.contains("does not cover net show"))
        );
    }

    #[test]
    fn a_watch_is_asked_for_its_pushes_on_a_connection_that_closes() {
        let directory = std::env::temp_dir().join(format!("job-watch-next-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&directory);
        let socket = directory.join("domain.sock");
        let _ = std::fs::remove_file(&socket);
        let Ok(listener) = std::os::unix::net::UnixListener::bind(&socket) else {
            return;
        };
        let served = std::thread::spawn(move || {
            let mut answered = Vec::new();
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept() else {
                    return answered;
                };
                let mut handle = |request: Request| {
                    answered.push(request.clone());
                    match request {
                        Request::WatchNext { end: true, .. } => Answer::Pushed {
                            pushes: job_domain::PushList::new(vec![
                                json!({"push": "ended", "reason": "the watch was ended"}),
                            ])
                            .unwrap_or_default(),
                            persons: Vec::new(),
                        },
                        Request::WatchNext { .. } => Answer::Pushed {
                            pushes: job_domain::PushList::new(vec![
                                json!({"push": "row", "seq": 1, "row": {"key": "a", "cells": {}}}),
                            ])
                            .unwrap_or_default(),
                            persons: vec!["ann".to_owned()],
                        },
                        _ => Answer::Failed {
                            reason: "only watch_next".to_owned(),
                        },
                    }
                };
                let _ = job_domain::serve_connection(stream, &mut handle);
            }
            answered
        });
        let mut known = known_domain(&["firewall"]);
        known.socket = socket.clone();
        let next = watch_next(&known, "w1", Some(vec!["a".to_owned()]), false);
        assert!(
            matches!(&next, Ok((pushes, persons)) if pushes[0]["push"] == "row" && persons == &vec!["ann".to_owned()]),
            "{next:?}"
        );
        let end = watch_next(&known, "w1", None, true);
        assert!(
            matches!(&end, Ok((pushes, _)) if pushes[0]["push"] == "ended"),
            "{end:?}"
        );
        let answered = served.join().unwrap_or_default();
        assert_eq!(answered.len(), 2);
        assert!(
            matches!(&answered[0], Request::WatchNext { watch, interest: Some(keys), end: false } if watch == "w1" && keys == &vec!["a".to_owned()])
        );
        let _ = std::fs::remove_file(&socket);
        known.job = None;
        assert!(watch_next(&known, "w1", None, false).is_err());
    }

    #[test]
    fn a_submission_runs_a_listed_program_in_a_queue_of_the_group() {
        let mut printing = known_domain(&["print"]);
        printing.queues = Some("printers".to_owned());
        printing.submits = vec![PathBuf::from("/usr/bin/print-job")];
        let value = json!({"queue": "printers/brother", "argv": ["/usr/bin/print-job", "--printer", "brother", "report.pdf"]});
        let submitted = submission(&printing, &value).unwrap();
        assert_eq!(submitted.queue, "printers/brother");
        assert_eq!(submitted.argv[3], "report.pdf");
        for refused in [
            json!({"queue": "services", "argv": ["/usr/bin/print-job"]}),
            json!({"queue": "printers", "argv": ["/usr/bin/print-job"]}),
            json!({"queue": "printers/brother", "argv": ["/usr/bin/sh", "-c", "id"]}),
            json!({"queue": "printers/brother", "argv": []}),
            json!({"argv": ["/usr/bin/print-job"]}),
        ] {
            assert!(submission(&printing, &refused).is_err(), "{refused}");
        }
        printing.queues = None;
        assert!(submission(&printing, &value).is_err());
    }

    #[test]
    fn a_domain_stages_xd_queue_lines_only_inside_its_group() {
        let mut printing = known_domain(&["printer"]);
        assert!(own_line(&printing, &words("queue printers/brother create")).is_err());
        printing.queues = Some("printers".to_owned());
        let staged = own_line(
            &printing,
            &words("queue printers/brother create --parallel 1"),
        )
        .unwrap();
        assert_eq!(staged.line, "queue printers/brother create --parallel 1");
        assert!(own_line(&printing, &words("queue services set --parallel 1")).is_err());
        assert!(
            own_line(
                &printing,
                &words("queue printers/brother move --group services")
            )
            .is_err()
        );
        assert!(own_line(&printing, &words("printer brother create")).is_err());
    }

    #[test]
    fn the_longest_area_and_action_decide_a_domain_line() {
        let domains = [known_domain(&["interface", "dhcp pool"])];
        let area = area_of(&domains, &words("dhcp pool lan configure range 192.0.2.10"))
            .map(|(_, area)| area);
        assert_eq!(area, Some(2));
        assert!(area_of(&domains, &words("queue list")).is_none());
        let routes = vec![
            json!({"area": "interface", "name": "named", "action": [], "kind": "reads"}),
            json!({"area": "interface", "name": "named", "action": ["configure"], "kind": "staged"}),
            json!({"area": "interface", "name": "named", "action": ["renew"], "kind": "acts"}),
        ];
        assert_eq!(
            kind_of(
                &routes,
                &words("interface eth0 configure address 192.0.2.5/24"),
                1
            ),
            Some(("staged".to_owned(), "configure".to_owned()))
        );
        assert_eq!(
            kind_of(&routes, &words("interface eth0"), 1).map(|(kind, _)| kind),
            Some("reads".to_owned())
        );
        assert_eq!(
            kind_of(&routes, &words("interface eth0 renew ipv4"), 1).map(|(kind, _)| kind),
            Some("acts".to_owned())
        );
    }

    fn writing_domain(tag: &str, answer: Answer) -> (Known, std::thread::JoinHandle<Vec<Request>>) {
        let root = std::env::temp_dir().join(format!("job-writes-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let socket = root.join("domain.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let served = std::thread::spawn(move || {
            let mut asked = Vec::new();
            if let Ok((stream, _)) = listener.accept() {
                let _ = job_domain::serve_connection(stream, &mut |request| {
                    asked.push(request);
                    answer.clone()
                });
            }
            asked
        });
        let mut domain = known_domain(&["message channel"]);
        domain.name = "messages".to_owned();
        domain.socket = socket;
        (domain, served)
    }

    fn claimed(mandate: Option<u64>) -> super::super::Claimed {
        super::super::Claimed {
            job: 1,
            person: "ann".into(),
            session: "s4".into(),
            uid: 0,
            label: "l".into(),
            mandate,
        }
    }

    #[test]
    fn a_writing_line_is_asked_as_a_write_with_the_facts_of_the_login() {
        let (domain, served) = writing_domain(
            "asked",
            Answer::Read(json!({"lines": ["entry 12 in general"]})),
        );
        let line = words("message channel general write hello all");
        let (uid, _) = me();
        let person = claimed(None);
        let carried = written(
            &domain,
            &line,
            "message channel write",
            uid,
            Some(&person),
            false,
        )
        .unwrap();
        assert_eq!(carried.lines, ["entry 12 in general"]);
        assert!(!carried.staged && carried.submit.is_none());
        let asked = served.join().unwrap();
        let [Request::Read { what, arguments }] = &asked[..] else {
            panic!("{asked:?}");
        };
        assert_eq!(what, "write");
        assert_eq!(arguments["words"], json!(line));
        assert_eq!(arguments["uid"], json!(uid));
        assert_eq!(arguments["peer"]["person"], json!("ann"));
        assert_eq!(arguments["peer"]["session"], json!("s4"));
        assert!(arguments.get("job").is_none() && arguments.get("management").is_none());
    }

    #[test]
    fn a_domain_refusing_a_write_is_shown_with_its_reason() {
        let (domain, served) = writing_domain(
            "refused",
            Answer::Refused(job_domain::Refusal {
                operation: None,
                reason: "general is closed".to_owned(),
                source: None,
            }),
        );
        let (uid, _) = me();
        let refused = written(
            &domain,
            &words("message channel general write hello"),
            "message channel write",
            uid,
            None,
            false,
        );
        assert!(
            refused
                .as_ref()
                .is_err_and(|reason| reason.contains("general is closed")),
            "{:?}",
            refused.map(|carried| carried.lines)
        );
        assert_eq!(served.join().unwrap().len(), 1);
    }

    #[test]
    fn a_write_under_a_mandate_or_carrying_a_file_is_refused_before_the_domain_is_asked() {
        let mut domain = known_domain(&["message channel"]);
        domain.socket =
            std::env::temp_dir().join(format!("job-writes-none-{}", std::process::id()));
        let line = words("message channel general write hello");
        let agent = claimed(Some(3));
        let mandated = written(
            &domain,
            &line,
            "message channel write",
            0,
            Some(&agent),
            false,
        );
        assert!(
            mandated
                .as_ref()
                .is_err_and(|reason| reason.contains("mandate 3 does not carry it")),
            "{:?}",
            mandated.map(|carried| carried.lines)
        );
        let carrying = written(&domain, &line, "message channel write", 0, None, true);
        assert!(
            carrying
                .as_ref()
                .is_err_and(|reason| reason.contains("no file and no secret")),
            "{:?}",
            carrying.map(|carried| carried.lines)
        );
    }

    #[test]
    fn a_read_answer_with_lines_prints_its_lines() {
        let value = json!({"lines": ["one", "two"], "persons": ["ann"]});
        assert_eq!(text_lines(&value), vec!["one".to_owned(), "two".to_owned()]);
    }

    #[test]
    fn a_handed_file_decodes_and_refuses_what_is_too_large_or_not_base64() {
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello".to_vec());
        assert!(base64_decode("a").is_err());
        assert!(base64_decode("@@@@").is_err());
        let large = "A".repeat((HANDED_FILE_LIMIT / 3 + 2) * 4);
        assert!(base64_decode(&large).is_err());
    }

    #[test]
    fn a_handed_file_needs_the_management_channel_and_a_plain_name() {
        let file = job_domain::HandedFile {
            name: "capture-3.pcapng".into(),
            base64: "aGVsbG8=".into(),
        };
        assert!(
            handed_file(None, &file)
                .unwrap_err()
                .contains("management channel")
        );
        let claimed = super::super::Claimed {
            job: 1,
            person: "nobody-at-all-here".into(),
            session: "s".into(),
            uid: 0,
            label: "l".into(),
            mandate: None,
        };
        let bad = job_domain::HandedFile {
            name: "../etc/passwd".into(),
            base64: String::new(),
        };
        assert!(
            handed_file(Some(&claimed), &bad)
                .unwrap_err()
                .contains("plain file name")
        );
        assert!(
            handed_file(Some(&claimed), &file)
                .unwrap_err()
                .contains("no work account")
        );
    }

    fn handed_home(tag: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("job-handed-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let target = root.join("target");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        (home, target)
    }

    fn me() -> (u32, u32) {
        (job_sys::ids::uid(), job_sys::ids::gid())
    }

    #[test]
    fn a_handed_file_lands_in_captures_readable_only_by_the_person() {
        use std::os::unix::fs::PermissionsExt;
        let (home, _) = handed_home("plain");
        let (uid, gid) = me();
        let path = save_handed(&home, uid, gid, "capture-1.pcapng", b"hello").unwrap();
        assert_eq!(path, home.join("captures").join("capture-1.pcapng"));
        assert_eq!(std::fs::read(&path).unwrap(), b"hello".to_vec());
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(save_handed(&home, uid, gid, "capture-1.pcapng", b"again").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"hello".to_vec());
    }

    #[test]
    fn a_symlinked_captures_directory_is_refused_and_nothing_lands_at_its_target() {
        let (home, target) = handed_home("dir");
        std::os::unix::fs::symlink(&target, home.join("captures")).unwrap();
        let (uid, gid) = me();
        let refused = save_handed(&home, uid, gid, "capture-2.pcapng", b"x").unwrap_err();
        assert!(refused.contains("not a plain directory"), "{refused}");
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
    }

    #[test]
    fn a_symlinked_file_name_is_refused_and_its_target_is_not_created() {
        let (home, target) = handed_home("file");
        std::fs::create_dir(home.join("captures")).unwrap();
        let aimed = target.join("aimed");
        std::os::unix::fs::symlink(&aimed, home.join("captures").join("capture-3.pcapng")).unwrap();
        let (uid, gid) = me();
        assert!(save_handed(&home, uid, gid, "capture-3.pcapng", b"x").is_err());
        assert!(!aimed.exists());
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
    }

    #[test]
    fn findings_of_a_check_ride_on_the_answer_and_may_be_left_out() {
        let answer = Answer::Checked {
            diff: vec!["~ policy #3 admin-ssh".into()],
            consequences: Vec::new(),
            findings: vec![job_domain::Finding {
                severity: "warn".into(),
                topic: "shadowed".into(),
                object: "#7 web".into(),
                text: "never applies".into(),
            }],
        };
        let text = crate::json::value(&answer);
        assert_eq!(text["checked"]["findings"][0]["severity"], "warn");
        let plain: Answer =
            serde_json::from_value(json!({"checked": {"diff": [], "consequences": []}})).unwrap();
        assert_eq!(
            plain,
            Answer::Checked {
                diff: Vec::new(),
                consequences: Vec::new(),
                findings: Vec::new()
            }
        );
    }
}
