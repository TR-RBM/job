use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::model::{Request, Response};
use crate::store::Store;

const LONGEST_DELAY_SECONDS: u64 = 32;
const SECRET_LIMIT: usize = 4096;
const SESSION_POLL: Duration = Duration::from_millis(500);

static FAILURES: Mutex<()> = Mutex::new(());

#[derive(Default, Serialize, Deserialize)]
struct Failures {
    users: BTreeMap<String, u32>,
}

fn failures_path(store: &Store) -> PathBuf {
    store.root.join("auth-failures.json")
}

fn load(store: &Store) -> Failures {
    std::fs::read(failures_path(store))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save(store: &Store, failures: &Failures) {
    let path = failures_path(store);
    let next = path.with_extension("json.next");
    let written = serde_json::to_vec(failures).ok().is_some_and(|bytes| {
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&next)
            .and_then(|mut file| file.write_all(&bytes))
            .is_ok()
    });
    if written {
        let _ = std::fs::rename(&next, &path);
    }
}

pub fn delay(consecutive: u32) -> Duration {
    if consecutive == 0 {
        return Duration::ZERO;
    }
    let seconds = 1u64
        .checked_shl(consecutive - 1)
        .unwrap_or(LONGEST_DELAY_SECONDS);
    Duration::from_secs(seconds.min(LONGEST_DELAY_SECONDS))
}

fn counted(store: &Store, user: &str, success: bool) -> u32 {
    let _held = FAILURES.lock().unwrap_or_else(|p| p.into_inner());
    let mut failures = load(store);
    let count = if success {
        failures.users.remove(user);
        0
    } else {
        let count = failures.users.entry(user.to_owned()).or_insert(0);
        *count = count.saturating_add(1);
        *count
    };
    save(store, &failures);
    count
}

fn unwrapped(request: Request) -> Request {
    match request {
        Request::Versioned { request, .. } => unwrapped(*request),
        other => other,
    }
}

pub fn wanted(request: &Request) -> bool {
    matches!(
        unwrapped(request.clone()),
        Request::Authenticate { .. }
            | Request::Session { .. }
            | Request::SshSession { .. }
            | Request::KeyEnroll
            | Request::Passwd { .. }
            | Request::Elevate { .. }
    )
}

pub trait Sessions {
    fn store(&self) -> Store;
    fn login_console(&self, pid: i32) -> Result<PathBuf, String>;
    fn open(&self, user: &str, console: &Path) -> Result<u64, String>;
    fn open_ssh(
        &self,
        user: &str,
        pid: i32,
        peer: Option<&str>,
        local: Option<&str>,
    ) -> Result<u64, String>;
    fn running(&self, id: u64) -> bool;
    fn elevated(&self, spec: crate::model::Spec, env: crate::model::Env) -> Response;
}

pub fn tpm_high_water(seen: u64) -> Result<u64, String> {
    let _held = TPM_COUNTER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (ours, theirs) = UnixStream::pair().map_err(|error| error.to_string())?;
    drop(theirs);
    let answer = verifier("counter", "root", &[format!("{seen:x}")], &ours)?;
    u64::from_str_radix(answer.trim(), 16).map_err(|_| format!("the TPM counter answered {answer}"))
}

static TPM_COUNTER: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn may_ask(actor: u32, user: &str) -> bool {
    match crate::users::role(actor) {
        crate::users::Role::System | crate::users::Role::Admin => true,
        crate::users::Role::User(uid) => crate::users::describe(uid) == user,
    }
}

fn line(out: &mut UnixStream, response: &Response) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(response)?;
    bytes.push(b'\n');
    out.write_all(&bytes)
}

fn verifier(
    mode: &str,
    user: &str,
    values: &[String],
    socket: &impl std::os::fd::AsFd,
) -> Result<String, String> {
    let (reading, writing) = std::io::pipe().map_err(|error| error.to_string())?;
    crate::broker::authenticate(mode, user, values, socket, &writing)
        .map_err(|error| error.to_string())?;
    drop(writing);
    let mut text = String::new();
    BufReader::new(reading)
        .take(16384)
        .read_line(&mut text)
        .map_err(|error| error.to_string())?;
    let text = text.trim_end();
    if let Some(reason) = text.strip_prefix(&format!("denied {user} ")) {
        return Err(reason.to_owned());
    }
    let word = match mode {
        "enroll" => "key",
        "sign" => "signature",
        "counter" => "counter",
        _ => "ok",
    };
    if text == format!("{word} {user}") {
        return Ok(String::new());
    }
    text.strip_prefix(&format!("{word} {user} "))
        .map(str::to_owned)
        .ok_or_else(|| "the verifier gave no answer".to_owned())
}

fn verdict(user: &str, socket: &impl std::os::fd::AsFd) -> Result<(), String> {
    verifier("user", user, &[], socket).map(|_| ())
}

pub fn checked_for_service(
    store: &Store,
    peer: Option<crate::durability::peer::Peer>,
    user: &str,
    service: &str,
    secret: &impl std::os::fd::AsFd,
) -> bool {
    let what = format!("password, asked by the service {service}");
    match verdict(user, secret) {
        Ok(()) => {
            counted(store, user, true);
            crate::durability::audit::authentication(peer, user, "accepted", &what);
            crate::durability::audit::flush();
            true
        }
        Err(reason) => {
            let _ = refused(store, peer, user, &reason, &what);
            false
        }
    }
}

fn ask(out: &mut UnixStream, prompt: String) -> io::Result<()> {
    line(out, &Response::Secret { prompt })
}

fn refused(
    store: &Store,
    peer: Option<crate::durability::peer::Peer>,
    user: &str,
    reason: &str,
    what: &str,
) -> Response {
    let consecutive = counted(store, user, false);
    crate::durability::audit::authentication(peer, user, "denied", &format!("{what}: {reason}"));
    crate::durability::audit::flush();
    std::thread::sleep(delay(consecutive));
    Response::Error {
        message: refusal(what, user, consecutive),
    }
}

pub fn verifiable() -> bool {
    crate::broker::active()
}

pub fn unlock(
    store: &Store,
    peer: Option<crate::durability::peer::Peer>,
    user: &str,
    socket: &UnixStream,
) -> Result<(), String> {
    if !verifiable() {
        return Err(
            "passwords are verified only on a machine whose jobd runs under job-broker".to_owned(),
        );
    }
    match verdict(user, socket) {
        Ok(()) => {
            counted(store, user, true);
            crate::durability::audit::authentication(peer, user, "ok", "console unlocked");
            Ok(())
        }
        Err(reason) => match refused(store, peer, user, &reason, "password") {
            Response::Error { message } => Err(message),
            _ => Err(reason),
        },
    }
}

fn refusal(what: &str, user: &str, consecutive: u32) -> String {
    format!(
        "the {what} of {user} was not accepted ({consecutive} in a row); the answer to another wrong one waits {} s",
        delay(consecutive.saturating_add(1)).as_secs()
    )
}

fn enroll(
    store: &Store,
    peer: Option<crate::durability::peer::Peer>,
    name: &str,
    out: &mut UnixStream,
    socket: &UnixStream,
) -> io::Result<Response> {
    ask(out, format!("password for {name}: "))?;
    if let Err(reason) = verdict(name, socket) {
        return Ok(refused(store, peer, name, &reason, "password"));
    }
    counted(store, name, true);
    ask(out, "new PIN: ".to_owned())?;
    let answer = match verifier("enroll", name, &[], socket) {
        Ok(answer) => answer,
        Err(reason) => {
            return Ok(Response::Error {
                message: format!("the TPM made no key for {name}: {reason}"),
            });
        }
    };
    let saved = crate::elevate::enrolled(&answer, crate::shim::now_ms())
        .and_then(|key| crate::elevate::save(store, name, &key));
    Ok(match saved {
        Ok(()) => {
            crate::durability::audit::authentication(peer, name, "ok", "key enrolled");
            Response::Done {
                line: format!(
                    "a key in the TPM is enrolled for {name}; job run --elevated asks for its PIN"
                ),
            }
        }
        Err(message) => Response::Error { message },
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a separate input of the call; no existing type groups them"
)]
fn elevate(
    sessions: &impl Sessions,
    store: &Store,
    peer: Option<crate::durability::peer::Peer>,
    actor: u32,
    name: &str,
    spec: crate::model::Spec,
    env: crate::model::Env,
    out: &mut UnixStream,
    socket: &UnixStream,
) -> io::Result<Response> {
    let target = spec.declared.as_user.clone();
    let account = target.clone().unwrap_or_else(|| "root".to_owned());
    let resolved = crate::elevate::program(&spec.argv).and_then(|program| {
        crate::users::account(&account)
            .map(|found| (program, found))
            .ok_or_else(|| format!("there is no user {account}"))
    });
    let prepared = resolved.and_then(|(program, found)| {
        crate::elevate::prepared(spec, &env, &program, &account, &found)
            .map(|(spec, env)| (program, spec, env))
    });
    let (program, spec, env) = match prepared {
        Ok(prepared) => prepared,
        Err(message) => {
            crate::durability::audit::authentication(peer, name, "refused", &message);
            return Ok(Response::Error { message });
        }
    };
    let rules = match crate::elevate::rules() {
        Ok(rules) => rules,
        Err(message) => return Ok(Response::Error { message }),
    };
    let Some(proof) = crate::elevate::proof_for(&rules, actor, name, &program, target.as_deref())
    else {
        let message = format!(
            "no rule in {} lets {name} run {program} as {account}",
            crate::elevate::RULES
        );
        crate::durability::audit::authentication(peer, name, "refused", &message);
        return Ok(Response::Error { message });
    };
    let key = crate::elevate::load(store, name);
    let key = match (proof, key) {
        (crate::elevate::Proof::Password, _) => None,
        (crate::elevate::Proof::Key, None) => {
            return Ok(Response::Error {
                message: format!(
                    "running {program} as {account} needs {name}'s key in the TPM; enroll one with job key enroll"
                ),
            });
        }
        (_, key) => key,
    };
    let request = serde_json::to_vec(&(&spec, &env)).map_err(io::Error::other)?;
    let nonce = match crate::elevate::nonce() {
        Ok(nonce) => nonce,
        Err(message) => return Ok(Response::Error { message }),
    };
    let digest = crate::elevate::challenge(&request, &nonce);
    let proven = match &key {
        Some(key) => {
            ask(out, format!("PIN for {name}'s key in the TPM: "))?;
            let values = [
                key.public.clone(),
                key.private.clone(),
                crate::elevate::hex(&digest),
            ];
            verifier("sign", name, &values, socket).and_then(|signature| {
                if crate::elevate::signed(key, &digest, &signature) {
                    Ok("key")
                } else {
                    Err("the signature does not match the enrolled key".to_owned())
                }
            })
        }
        None => {
            ask(out, format!("password for {name}: "))?;
            verdict(name, socket).map(|()| "password")
        }
    };
    let by = match proven {
        Ok(by) => by,
        Err(reason) => {
            let what = if key.is_some() { "PIN" } else { "password" };
            return Ok(refused(store, peer, name, &reason, what));
        }
    };
    counted(store, name, true);
    let response = sessions.elevated(spec, env);
    let result = match &response {
        Response::Submitted { job } => {
            format!("Job {} runs {program} as {account}, proven by {by}", job.id)
        }
        Response::Error { message } => format!("not submitted: {message}"),
        _ => "not submitted".to_owned(),
    };
    crate::durability::audit::authentication(peer, name, "elevated", &result);
    Ok(response)
}

pub fn serve(
    sessions: &impl Sessions,
    request: Request,
    reader: BufReader<UnixStream>,
    mut out: UnixStream,
) -> io::Result<()> {
    let actor = crate::service::access::actor_uid();
    let peer = crate::durability::peer::current();
    let name = crate::users::describe(actor);
    let request = unwrapped(request);
    let refusal = match &request {
        Request::KeyEnroll if matches!(crate::users::role(actor), crate::users::Role::User(_)) => {
            Some(format!(
                "{name} is not a member of {}; only root and its members enroll keys",
                crate::users::ADMIN_GROUP
            ))
        }
        Request::Authenticate { user } if !may_ask(actor, user) => Some(format!(
            "{name} may verify only their own password; root and the members of {} may verify any",
            crate::users::ADMIN_GROUP
        )),
        Request::Passwd { user } if !may_ask(actor, user) => Some(format!(
            "{name} may change only their own password; root and the members of {} may change any, with its current password",
            crate::users::ADMIN_GROUP
        )),
        _ => None,
    };
    if let Some(message) = refusal {
        crate::durability::audit::authentication(peer, &name, "refused", &message);
        return line(&mut out, &Response::Error { message });
    }
    if let Request::SshSession {
        user,
        pid,
        peer: address,
        local,
    } = &request
    {
        if actor != 0 {
            let message = "only root opens a session for an SSH login".to_owned();
            crate::durability::audit::authentication(peer, user, "refused", &message);
            return line(&mut out, &Response::Error { message });
        }
        let response = match sessions.open_ssh(user, *pid, address.as_deref(), local.as_deref()) {
            Ok(id) => {
                crate::durability::audit::authentication(peer, user, "ok", "ssh session");
                Response::Done {
                    line: format!("session Job {id} of {user} holds the SSH login of pid {pid}"),
                }
            }
            Err(message) => {
                crate::durability::audit::authentication(peer, user, "refused", &message);
                Response::Error { message }
            }
        };
        return line(&mut out, &response);
    }
    let console = if let Request::Session { user } = &request {
        let found = peer
            .ok_or_else(|| "the caller of a session cannot be identified".to_owned())
            .and_then(|peer| {
                let bound = crate::durability::peer::bind(&out, peer.pid)?;
                let console = sessions.login_console(peer.pid)?;
                bound.still(peer.pid).map(|()| console)
            });
        match found {
            Ok(console) => Some(console),
            Err(message) => {
                crate::durability::audit::authentication(peer, user, "refused", &message);
                return line(&mut out, &Response::Error { message });
            }
        }
    } else {
        None
    };
    if !crate::broker::active() {
        let message =
            "passwords and keys are verified only on a machine whose jobd runs under job-broker"
                .to_owned();
        return line(&mut out, &Response::Error { message });
    }
    if !reader.buffer().is_empty() {
        let message = "the secret came before it was asked for; it was not read".to_owned();
        return line(&mut out, &Response::Error { message });
    }
    let socket = reader.into_inner();
    let store = sessions.store();
    let response = match request {
        Request::KeyEnroll => enroll(&store, peer, &name, &mut out, &socket)?,
        Request::Passwd { user } => {
            ask(&mut out, format!("current password for {user}: "))?;
            ask(&mut out, NEW_PASSWORD.to_owned())?;
            match verifier("passwd", &user, &[], &socket) {
                Ok(_) => {
                    counted(&store, &user, true);
                    crate::durability::audit::authentication(peer, &user, "ok", "password changed");
                    Response::Done {
                        line: format!("the password of {user} is changed"),
                    }
                }
                Err(reason) if reason == "wrong" || reason == "unknown" || reason == "locked" => {
                    refused(&store, peer, &user, &reason, "password")
                }
                Err(reason) => {
                    crate::durability::audit::authentication(peer, &user, "denied", &reason);
                    Response::Error {
                        message: match reason.as_str() {
                            "short" => {
                                "the new password needs at least 8 characters; nothing was changed"
                                    .to_owned()
                            }
                            "unchanged" => {
                                "the new password is the current one; nothing was changed"
                                    .to_owned()
                            }
                            "long" => {
                                "a password has at most 511 bytes; nothing was changed".to_owned()
                            }
                            "legacy" => format!(
                                "the password of {user} is stored in an old form that is no longer checked; an administrator sets a new one"
                            ),
                            _ => format!("the password of {user} was not changed: {reason}"),
                        },
                    }
                }
            }
        }
        Request::Elevate { spec, env } => elevate(
            sessions, &store, peer, actor, &name, *spec, env, &mut out, &socket,
        )?,
        Request::Authenticate { user } | Request::Session { user } => {
            ask(&mut out, "password: ".to_owned())?;
            match verdict(&user, &socket) {
                Err(reason) => refused(&store, peer, &user, &reason, "password"),
                Ok(()) => {
                    counted(&store, &user, true);
                    match &console {
                        None => {
                            crate::durability::audit::authentication(peer, &user, "ok", "");
                            Response::Done {
                                line: format!("the password of {user} is right"),
                            }
                        }
                        Some(console) => {
                            crate::durability::audit::authentication(peer, &user, "ok", "session");
                            match sessions.open(&user, console) {
                                Ok(id) => {
                                    line(
                                        &mut out,
                                        &Response::Done {
                                            line: format!(
                                                "session Job {id} of {user} on {}",
                                                console.display()
                                            ),
                                        },
                                    )?;
                                    crate::durability::audit::flush();
                                    while sessions.running(id) {
                                        std::thread::sleep(SESSION_POLL);
                                    }
                                    Response::Done {
                                        line: format!("session Job {id} of {user} ended"),
                                    }
                                }
                                Err(message) => Response::Error { message },
                            }
                        }
                    }
                }
            }
        }
        _ => return Ok(()),
    };
    crate::durability::audit::flush();
    line(&mut out, &response)
}

fn echo(fd: i32, on: bool) -> Option<libc::termios> {
    // SAFETY: termios is plain integers and arrays, for which all zero bytes are a valid value.
    let mut settings: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: settings is a termios that lives until the call returns, which the call fills.
    if unsafe { libc::tcgetattr(fd, &mut settings) } != 0 {
        return None;
    }
    let before = settings;
    if on {
        settings.c_lflag |= libc::ECHO;
    } else {
        settings.c_lflag &= !libc::ECHO;
    }
    // SAFETY: settings is a termios read by tcgetattr that lives until the call returns.
    unsafe { libc::tcsetattr(fd, libc::TCSANOW, &settings) };
    Some(before)
}

pub(crate) fn read_secret(prompt: &str) -> Result<Vec<u8>, String> {
    let terminal = std::io::IsTerminal::is_terminal(&std::io::stdin());
    let before = if terminal {
        eprint!("{prompt}");
        echo(0, false)
    } else {
        None
    };
    let mut secret = Vec::new();
    let read = std::io::stdin()
        .lock()
        .take(SECRET_LIMIT as u64 + 1)
        .read_until(b'\n', &mut secret);
    if let Some(settings) = before {
        // SAFETY: settings is a termios read by tcgetattr that lives until the call returns.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &settings) };
        eprintln!();
    }
    read.map_err(|error| error.to_string())?;
    if secret.len() > SECRET_LIMIT {
        return Err("the password is longer than 4096 bytes".to_owned());
    }
    if secret.last() != Some(&b'\n') {
        secret.push(b'\n');
    }
    Ok(secret)
}

fn wipe(bytes: &mut [u8]) {
    job_sys::memory::wipe(bytes);
}

fn answer(stream: &mut BufReader<UnixStream>) -> Result<Response, String> {
    let mut text = String::new();
    stream
        .read_line(&mut text)
        .map_err(|error| error.to_string())?;
    serde_json::from_str::<Response>(&text)
        .map(crate::durability::negotiation::understood)
        .map_err(|_| "the service does not verify passwords; restart it from the same release as this command".to_owned())
}

fn connected(request: &Request) -> Result<(UnixStream, BufReader<UnixStream>), String> {
    let socket = crate::socket();
    let mut stream = UnixStream::connect(&socket).map_err(|error| {
        format!(
            "the service does not answer at {}: {error}",
            socket.display()
        )
    })?;
    let mut bytes = serde_json::to_vec(&crate::durability::negotiation::envelope(request))
        .map_err(|error| error.to_string())?;
    bytes.push(b'\n');
    stream
        .write_all(&bytes)
        .map_err(|error| error.to_string())?;
    let writer = stream.try_clone().map_err(|error| error.to_string())?;
    Ok((writer, BufReader::new(stream)))
}

fn asked(request: &Request, prompt: &str) -> Result<BufReader<UnixStream>, String> {
    let (mut writer, mut reader) = connected(request)?;
    match answer(&mut reader)? {
        Response::Secret { .. } => {}
        Response::Error { message } => return Err(message),
        other => return Err(format!("unexpected answer {other:?}")),
    }
    let mut secret = read_secret(prompt)?;
    let sent = writer.write_all(&secret);
    wipe(&mut secret);
    delivered(sent, &mut reader)?;
    Ok(reader)
}

fn delivered(sent: io::Result<()>, reader: &mut BufReader<UnixStream>) -> Result<(), String> {
    match sent {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => match answer(reader) {
            Ok(Response::Error { message }) => Err(message),
            _ => Err(error.to_string()),
        },
        Err(error) => Err(error.to_string()),
    }
}

const NEW_PIN: &str = "new PIN: ";
const NEW_PASSWORD: &str = "new password: ";

pub fn converse(request: &Request) -> Result<Response, String> {
    let (mut writer, mut reader) = connected(request)?;
    loop {
        let prompt = match answer(&mut reader)? {
            Response::Secret { prompt } => prompt,
            other => return Ok(other),
        };
        let mut secret = read_secret(&prompt)?;
        if prompt == NEW_PIN || prompt == NEW_PASSWORD {
            let what = if prompt == NEW_PIN { "PIN" } else { "password" };
            let mut again = read_secret(&format!("the same {what} again: "))?;
            let same = again == secret;
            wipe(&mut again);
            if !same {
                wipe(&mut secret);
                return Err(format!("the two {what}s differ; nothing was changed"));
            }
        }
        let sent = writer.write_all(&secret);
        wipe(&mut secret);
        delivered(sent, &mut reader)?;
    }
}

pub fn passwd_command(rest: &[String]) -> Result<ExitCode, String> {
    let user = match rest {
        [] => crate::users::describe(job_sys::ids::uid()),
        [user] => user.clone(),
        _ => return Err("usage: job passwd [USER]".to_owned()),
    };
    match converse(&Request::Passwd { user })? {
        Response::Done { line } => {
            println!("{line}");
            Ok(ExitCode::SUCCESS)
        }
        Response::Error { message } => Err(message),
        other => Err(format!("unexpected answer {other:?}")),
    }
}

pub fn key_command(rest: &[String]) -> Result<ExitCode, String> {
    let words: Vec<&str> = rest.iter().map(String::as_str).collect();
    let response = match words.as_slice() {
        ["enroll"] => converse(&Request::KeyEnroll)?,
        ["list"] => crate::call(Request::KeyList)?,
        ["remove", user] => crate::call(Request::KeyRemove {
            user: (*user).to_owned(),
        })?,
        _ => return Err("usage: job key enroll | job key list | job key remove USER".to_owned()),
    };
    match response {
        Response::Done { line } => {
            println!("{line}");
            Ok(ExitCode::SUCCESS)
        }
        Response::Error { message } => Err(message),
        other => Err(format!("unexpected answer {other:?}")),
    }
}

pub fn command(rest: &[String]) -> Result<ExitCode, String> {
    let [user] = rest else {
        return Err("usage: job auth USER".to_owned());
    };
    let mut reader = asked(
        &Request::Authenticate { user: user.clone() },
        &format!("password for {user}: "),
    )?;
    match answer(&mut reader)? {
        Response::Done { line } => {
            println!("{line}");
            Ok(ExitCode::SUCCESS)
        }
        Response::Error { message } => {
            eprintln!("job: {message}");
            Ok(ExitCode::from(1))
        }
        other => Err(format!("unexpected answer {other:?}")),
    }
}

fn host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_owned())
        .unwrap_or_default()
}

fn session(user: &str) -> Result<(), String> {
    let mut reader = asked(
        &Request::Session {
            user: user.to_owned(),
        },
        "password: ",
    )?;
    match answer(&mut reader)? {
        Response::Done { .. } => {}
        Response::Error { message } => return Err(message),
        other => return Err(format!("unexpected answer {other:?}")),
    }
    // SAFETY: SIG_IGN installs no handler, so no code runs on the signal.
    unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    let _ = answer(&mut reader);
    Ok(())
}

pub fn ssh_session(rest: &[String]) -> Result<ExitCode, String> {
    let (user, pid, peer) = match rest {
        [user, pid] => (user, pid, None),
        [user, pid, peer] => (user, pid, Some(peer.clone())),
        _ => return Err("usage: job ssh-session USER PID [PEER]".to_owned()),
    };
    let pid: i32 = pid
        .parse()
        .map_err(|_| format!("ssh-session: {pid} is not a pid"))?;
    let (_writer, mut reader) = connected(&Request::SshSession {
        user: user.clone(),
        pid,
        peer,
        local: crate::management::local_of(pid),
    })?;
    match answer(&mut reader)? {
        Response::Done { line } => {
            eprintln!("job: {line}");
            println!("seccomp {}", session_filter()?);
            Ok(ExitCode::SUCCESS)
        }
        Response::Error { message } => Err(message),
        other => Err(format!("unexpected answer {other:?}")),
    }
}

pub fn session_filter() -> Result<String, String> {
    let deny = crate::users::session_security()
        .seccomp_deny
        .ok_or_else(|| "the session deny list does not parse".to_owned())?;
    let program = crate::security::seccomp::compile(&deny)?;
    Ok(program
        .iter()
        .map(|op| format!("{:04x}{:02x}{:02x}{:08x}", op.code, op.jt, op.jf, op.k))
        .collect())
}

pub fn hold(rest: &[String]) -> Result<ExitCode, String> {
    let [pid] = rest else {
        return Err("usage: job hold PID".to_owned());
    };
    let pid: i32 = pid
        .parse()
        .map_err(|_| format!("hold: {pid} is not a pid"))?;
    let Ok(fd) = job_sys::process::pidfd(pid) else {
        return Ok(ExitCode::SUCCESS);
    };
    let mut poll = [libc::pollfd {
        fd: std::os::fd::AsRawFd::as_raw_fd(&fd),
        events: libc::POLLIN,
        revents: 0,
    }];
    while job_sys::process::poll(&mut poll, -1)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::Interrupted)
    {}
    Ok(ExitCode::SUCCESS)
}

pub fn login(rest: &[String]) -> Result<ExitCode, String> {
    if !rest.is_empty() {
        return Err("usage: job login".to_owned());
    }
    let host = host_name();
    loop {
        print!("\n{host} login: ");
        let _ = std::io::stdout().flush();
        let mut name = String::new();
        let read = std::io::stdin().lock().take(256).read_line(&mut name);
        match read {
            Ok(0) | Err(_) => return Ok(ExitCode::SUCCESS),
            Ok(_) => {}
        }
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        match session(name) {
            Ok(()) => return Ok(ExitCode::SUCCESS),
            Err(message) => println!("\nLogin refused: {message}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_sent_before_the_secret_is_shown_instead_of_a_broken_pipe() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let refusal = Response::Error {
            message: "the password of x y was not accepted".to_owned(),
        };
        line(&mut server, &refusal).unwrap();
        drop(server);
        let mut writer = client.try_clone().unwrap();
        let mut reader = BufReader::new(client);
        let sent = writer.write_all(b"secret\n");
        assert!(
            sent.as_ref()
                .is_err_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
        );
        assert_eq!(
            delivered(sent, &mut reader),
            Err("the password of x y was not accepted".to_owned())
        );
        let (client, server) = UnixStream::pair().unwrap();
        drop(server);
        let mut writer = client.try_clone().unwrap();
        let mut reader = BufReader::new(client);
        let sent = writer.write_all(b"secret\n");
        assert!(delivered(sent, &mut reader).is_err_and(|text| text.contains("Broken pipe")));
    }

    #[test]
    fn a_refusal_names_the_count_and_the_wait_but_no_reason() {
        assert_eq!(
            refusal("password", "bob", 2),
            "the password of bob was not accepted (2 in a row); the answer to another wrong one waits 4 s"
        );
        for reason in ["unknown", "locked", "wrong", "legacy"] {
            assert!(!refusal("password", "bob", 2).contains(&format!("({reason}")));
        }
    }

    #[test]
    fn delays_grow_by_doubling_up_to_their_ceiling() {
        assert_eq!(delay(0), Duration::ZERO);
        assert_eq!(delay(1), Duration::from_secs(1));
        assert_eq!(delay(3), Duration::from_secs(4));
        assert_eq!(delay(6), Duration::from_secs(32));
        assert_eq!(delay(200), Duration::from_secs(32));
    }

    struct NoSessions;

    impl Sessions for NoSessions {
        fn store(&self) -> Store {
            Store {
                root: std::env::temp_dir(),
            }
        }
        fn login_console(&self, _pid: i32) -> Result<PathBuf, String> {
            Err("no console".to_owned())
        }
        fn open(&self, _user: &str, _console: &Path) -> Result<u64, String> {
            Err("opened".to_owned())
        }
        fn open_ssh(
            &self,
            _user: &str,
            _pid: i32,
            _peer: Option<&str>,
            _local: Option<&str>,
        ) -> Result<u64, String> {
            Err("opened".to_owned())
        }
        fn elevated(&self, _spec: crate::model::Spec, _env: crate::model::Env) -> Response {
            Response::Error {
                message: "elevated".to_owned(),
            }
        }
        fn running(&self, _id: u64) -> bool {
            false
        }
    }

    #[test]
    fn only_root_opens_a_session_for_an_ssh_login() -> io::Result<()> {
        if job_sys::ids::euid() == 0 {
            return Ok(());
        }
        let (server, mut client) = UnixStream::pair()?;
        let reader = BufReader::new(server.try_clone()?);
        let request = Request::SshSession {
            user: "alice".to_owned(),
            pid: 4242,
            peer: None,
            local: None,
        };
        serve(&NoSessions, request, reader, server)?;
        client.shutdown(std::net::Shutdown::Write)?;
        let mut text = String::new();
        std::io::Read::read_to_string(&mut client, &mut text)?;
        assert!(
            text.contains("only root opens a session for an SSH login"),
            "{text}"
        );
        Ok(())
    }

    #[test]
    fn the_session_filter_is_written_as_sixteen_hex_digits_per_instruction() -> Result<(), String> {
        let text = session_filter()?;
        assert!(!text.is_empty());
        assert_eq!(text.len() % 16, 0);
        assert!(text.chars().all(|c| c.is_ascii_hexdigit()));
        Ok(())
    }

    #[test]
    fn requests_inside_an_envelope_are_recognised() {
        let inner = Request::Authenticate {
            user: "alice".to_owned(),
        };
        assert!(wanted(&crate::durability::negotiation::envelope(&inner)));
        assert!(!wanted(&Request::Ping));
    }
}
