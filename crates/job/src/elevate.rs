use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use p256::ecdsa::signature::hazmat::PrehashVerifier;
use p256::ecdsa::{Signature, VerifyingKey};
use p256::pkcs8::DecodePublicKey;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store::Store;

pub const RULES: &str = "/etc/job/rules.toml";
const CHALLENGE_CONTEXT: &[u8] = b"job elevate v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Key {
    pub public: String,
    pub private: String,
    pub pem: String,
    pub enrolled_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Proof {
    Key,
    Password,
    KeyOrPassword,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default, rename = "as")]
    pub target: Option<String>,
    pub proof: Proof,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rules {
    #[serde(default)]
    allow: Vec<Rule>,
}

fn default_rules() -> Vec<Rule> {
    vec![Rule {
        user: None,
        group: Some(crate::users::ADMIN_GROUP.to_owned()),
        command: None,
        target: None,
        proof: Proof::KeyOrPassword,
    }]
}

pub fn parse_rules(text: &str) -> Result<Vec<Rule>, String> {
    let rules: Rules = toml::from_str(text).map_err(|error| error.message().to_owned())?;
    for rule in &rules.allow {
        if rule.user.is_none() && rule.group.is_none() {
            return Err("every rule names a user or a group".to_owned());
        }
        if let Some(command) = rule
            .command
            .as_deref()
            .filter(|c| !Path::new(c).is_absolute())
        {
            return Err(format!(
                "command = \"{command}\" is not an absolute path; a rule names the program by its path"
            ));
        }
    }
    Ok(rules.allow)
}

pub fn rules() -> Result<Vec<Rule>, String> {
    let integrity = crate::manifest::integrity(Path::new("/"), None);
    if Path::new(RULES).exists() {
        crate::manifest::check(&integrity, Path::new("/"), RULES)?;
    } else if crate::manifest::missing(&integrity, Path::new("/"))
        .iter()
        .any(|path| path == RULES)
    {
        return Err(format!(
            "{RULES} is in the signed configuration manifest but missing"
        ));
    }
    match std::fs::read_to_string(RULES) {
        Ok(text) => parse_rules(&text).map_err(|error| format!("{RULES}: {error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(default_rules()),
        Err(error) => Err(format!("{RULES}: {error}")),
    }
}

pub fn proof_for(
    rules: &[Rule],
    uid: u32,
    name: &str,
    program: &str,
    target: Option<&str>,
) -> Option<Proof> {
    rules
        .iter()
        .find(|rule| {
            let person = rule.user.as_deref().is_none_or(|user| user == name);
            let member = rule
                .group
                .as_deref()
                .is_none_or(|group| crate::users::in_group(uid, group));
            let command = rule
                .command
                .as_deref()
                .is_none_or(|command| command == program);
            person && member && command && rule.target.as_deref() == target
        })
        .map(|rule| rule.proof)
}

fn keys(store: &Store) -> PathBuf {
    store.root.join("keys")
}

fn key_path(store: &Store, user: &str) -> PathBuf {
    keys(store).join(format!("{user}.json"))
}

pub fn load(store: &Store, user: &str) -> Option<Key> {
    let bytes = std::fs::read(key_path(store, user)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

static SAVING: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn save(store: &Store, user: &str, key: &Key) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let directory = keys(store);
    let path = key_path(store, user);
    let next = path.with_extension("json.next");
    let bytes = serde_json::to_vec_pretty(key).map_err(|error| error.to_string())?;
    let _one = SAVING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let written = (|| -> std::io::Result<()> {
        match std::fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => std::fs::File::open(&store.root)?.sync_all()?,
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error),
            Err(_) => {}
        }
        let held = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&directory)?;
        held.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        match std::fs::remove_file(&next) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&next)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&next, &path)?;
        held.sync_all()
    })();
    written.map_err(|error| format!("{}: {error}", path.display()))
}

pub fn remove(store: &Store, user: &str) -> Result<bool, String> {
    match std::fs::remove_file(key_path(store, user)) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

pub fn list(store: &Store) -> Vec<(String, Key)> {
    let mut found: Vec<(String, Key)> = std::fs::read_dir(keys(store))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let user = name.strip_suffix(".json")?.to_owned();
            load(store, &user).map(|key| (user, key))
        })
        .collect();
    found.sort_by(|left, right| left.0.cmp(&right.0));
    found
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(text.get(index..index + 2)?, 16).ok())
        .collect()
}

pub fn enrolled(line: &str, now_ms: u64) -> Result<Key, String> {
    let [public, private, pem] = line.split(' ').collect::<Vec<_>>()[..] else {
        return Err("the verifier answered no key".to_owned());
    };
    let pem = unhex(pem)
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(|| "the verifier answered an unreadable key".to_owned())?;
    VerifyingKey::from_public_key_pem(&pem)
        .map_err(|_| "the TPM key is not a P-256 public key".to_owned())?;
    Ok(Key {
        public: public.to_owned(),
        private: private.to_owned(),
        pem,
        enrolled_ms: now_ms,
    })
}

pub fn nonce() -> Result<[u8; 32], String> {
    let mut bytes = [0u8; 32];
    job_sys::memory::random(&mut bytes)
        .map_err(|error| format!("the system gave no random bytes for the challenge: {error}"))?;
    Ok(bytes)
}

pub fn challenge(request: &[u8], nonce: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for part in [CHALLENGE_CONTEXT, request, nonce] {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    hasher.finalize().into()
}

pub fn signed(key: &Key, digest: &[u8; 32], signature: &str) -> bool {
    let Ok(verifying) = VerifyingKey::from_public_key_pem(&key.pem) else {
        return false;
    };
    let Some(bytes) = unhex(signature) else {
        return false;
    };
    let parsed = Signature::from_der(&bytes).or_else(|_| Signature::from_slice(&bytes));
    parsed.is_ok_and(|signature| verifying.verify_prehash(digest, &signature).is_ok())
}

const SEARCHED: [&str; 6] = [
    "/usr/local/bin",
    "/usr/bin",
    "/usr/local/sbin",
    "/usr/sbin",
    "/bin",
    "/sbin",
];
const KEPT: [&str; 4] = ["DISPLAY", "TERM", "XAUTHORITY", "WAYLAND_DISPLAY"];
const LOCALE: [&str; 2] = ["LANG", "LANGUAGE"];

pub fn program(argv: &[String]) -> Result<String, String> {
    let word = argv
        .first()
        .ok_or_else(|| "the command is empty".to_owned())?;
    if Path::new(word).is_absolute() {
        return Ok(word.clone());
    }
    if word.contains('/') {
        return Err(format!(
            "{word} is a relative path; an elevated command is named by its absolute path or by a name found in {}",
            SEARCHED.join(", ")
        ));
    }
    SEARCHED
        .iter()
        .map(|directory| Path::new(directory).join(word))
        .find(|candidate| candidate.is_file())
        .map(|found| found.display().to_string())
        .ok_or_else(|| {
            format!(
                "{word} is in none of {}; name an elevated command by its absolute path",
                SEARCHED.join(", ")
            )
        })
}

pub fn environment(
    given: &crate::model::Env,
    name: &str,
    account: &crate::users::Account,
) -> crate::model::Env {
    let runtime = given
        .vars
        .iter()
        .find(|(key, _)| key == "XDG_RUNTIME_DIR")
        .map(|(_, value)| Path::new(value))
        .filter(|path| path.is_absolute());
    let mut vars: Vec<(String, String)> = given
        .vars
        .iter()
        .filter_map(|(key, value)| kept(key, value, runtime).map(|value| (key.clone(), value)))
        .collect();
    vars.extend(
        [
            ("HOME", account.home.display().to_string()),
            ("LOGNAME", name.to_owned()),
            ("PATH", SEARCHED.join(":")),
            ("SHELL", account.shell.clone()),
            ("USER", name.to_owned()),
            ("USERNAME", name.to_owned()),
        ]
        .map(|(key, value)| (key.to_owned(), value)),
    );
    crate::model::Env { vars }
}

fn kept(key: &str, value: &str, runtime: Option<&Path>) -> Option<String> {
    let locale = LOCALE.contains(&key) || key.starts_with("LC_");
    if locale {
        return (!value.contains('/') && !value.starts_with('.')).then(|| value.to_owned());
    }
    if !KEPT.contains(&key) {
        return None;
    }
    match key {
        "XAUTHORITY" => Path::new(value).is_absolute().then(|| value.to_owned()),
        "WAYLAND_DISPLAY" if !Path::new(value).is_absolute() => {
            if value.contains('/') {
                return None;
            }
            runtime.map(|directory| directory.join(value).display().to_string())
        }
        _ => Some(value.to_owned()),
    }
}

pub fn place_refusal(declared: &crate::model::Declared) -> Option<&'static str> {
    if declared.image.is_some() || !declared.views.is_empty() {
        return Some(
            "an elevated Job runs on the host's own files; --image and --fs could put another file at the path the rule names",
        );
    }
    if declared.run_as.is_some() {
        return Some("an elevated Job is not combined with --as dynamic or a subordinate range");
    }
    if declared.on.is_some() {
        return Some("an elevated Job runs on this host; a rule here grants nothing on another");
    }
    if !declared.send.is_empty() || !declared.fetch.is_empty() {
        return Some("an elevated Job does not copy files with --send or --fetch");
    }
    None
}

pub fn prepared(
    mut spec: crate::model::Spec,
    given: &crate::model::Env,
    program: &str,
    name: &str,
    account: &crate::users::Account,
) -> Result<(crate::model::Spec, crate::model::Env), String> {
    if let Some(message) = place_refusal(&spec.declared) {
        return Err(message.to_owned());
    }
    spec.declared.identity = None;
    spec.declared.console = None;
    if let Some(first) = spec.argv.first_mut() {
        program.clone_into(first);
    }
    Ok((spec, environment(given, name, account)))
}

pub fn retry_refusal(
    role: crate::users::Role,
    id: u64,
    spec: &crate::model::Spec,
) -> Option<String> {
    let crate::users::Role::User(_) = role else {
        return None;
    };
    spec.declared.as_user.as_deref().map(|account| {
        format!(
            "Job {id} ran as {account} through --elevated; each run as {account} needs its own proof, so start it again with job run --elevated"
        )
    })
}

pub fn asked_retry_refusal(job: &crate::model::Job) -> Option<String> {
    retry_refusal(
        crate::users::role(crate::service::access::actor_uid()),
        job.id,
        job.requested_spec.as_ref().unwrap_or(&job.spec),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::SigningKey;
    use p256::ecdsa::signature::hazmat::PrehashSigner;
    use p256::pkcs8::EncodePublicKey;

    fn pair() -> (SigningKey, Key) {
        let signing = SigningKey::from_slice(&[7u8; 32]).unwrap();
        let pem = signing
            .verifying_key()
            .to_public_key_pem(p256::pkcs8::LineEnding::LF)
            .unwrap();
        (
            signing,
            Key {
                public: String::new(),
                private: String::new(),
                pem,
                enrolled_ms: 0,
            },
        )
    }

    #[test]
    fn a_signature_over_the_challenge_verifies_and_one_over_another_does_not() {
        let (signing, key) = pair();
        let digest = challenge(b"request", b"nonce");
        let signature: Signature = signing.sign_prehash(&digest).unwrap();
        assert!(signed(&key, &digest, &hex(signature.to_der().as_bytes())));
        assert!(signed(&key, &digest, &hex(&signature.to_bytes())));
        let other = challenge(b"request", b"other nonce");
        assert!(!signed(&key, &other, &hex(signature.to_der().as_bytes())));
        assert!(!signed(&key, &digest, "zz"));
    }

    #[test]
    fn the_challenge_separates_its_parts_by_length() {
        assert_ne!(challenge(b"ab", b"c"), challenge(b"a", b"bc"));
    }

    #[test]
    fn rules_need_a_user_or_a_group_and_a_known_proof() {
        assert!(parse_rules("[[allow]]\ngroup = \"wheel\"\nproof = \"key\"\n").is_ok());
        assert!(parse_rules("[[allow]]\nproof = \"key\"\n").is_err());
        assert!(parse_rules("[[allow]]\nuser = \"a\"\nproof = \"touch\"\n").is_err());
        assert!(parse_rules("[[allow]]\nuser = \"a\"\nproof = \"key\"\nwindow = 5\n").is_err());
        assert!(
            parse_rules("[[allow]]\nuser = \"a\"\ncommand = \"id\"\nproof = \"key\"\n").is_err()
        );
    }

    #[test]
    fn the_first_rule_that_matches_decides_the_proof() {
        let rules = parse_rules(
            "[[allow]]\nuser = \"alice\"\ncommand = \"/usr/bin/id\"\nproof = \"password\"\n[[allow]]\nuser = \"alice\"\nproof = \"key\"\n",
        )
        .unwrap();
        assert_eq!(
            proof_for(&rules, 4242, "alice", "/usr/bin/id", None),
            Some(Proof::Password)
        );
        assert_eq!(
            proof_for(&rules, 4242, "alice", "/usr/bin/sh", None),
            Some(Proof::Key)
        );
        assert_eq!(proof_for(&rules, 4243, "bob", "/usr/bin/id", None), None);
    }

    #[test]
    fn a_saved_key_follows_no_link_and_leaves_a_private_directory() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("job-elevate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store { root: root.clone() };
        std::fs::create_dir_all(root.join("keys")).unwrap();
        std::fs::set_permissions(root.join("keys"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let outside = root.join("outside");
        std::fs::write(&outside, b"kept").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("keys/bob.json.next")).unwrap();
        let (_, key) = pair();
        let saved = save(&store, "bob", &key);
        let mode = std::fs::metadata(root.join("keys"))
            .unwrap()
            .permissions()
            .mode();
        let kept = std::fs::read(&outside).unwrap();
        let loaded = load(&store, "bob");
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(saved, Ok(()));
        assert_eq!(kept, b"kept");
        assert_eq!(mode & 0o777, 0o700);
        assert_eq!(loaded, Some(key));
    }

    #[test]
    fn an_elevated_command_is_the_program_the_rule_named_with_a_reset_environment() {
        let argv = |word: &str| vec![word.to_owned()];
        assert_eq!(program(&argv("/opt/x")).as_deref(), Ok("/opt/x"));
        let sh = SEARCHED
            .iter()
            .map(|directory| format!("{directory}/sh"))
            .find(|path| Path::new(path).is_file());
        assert_eq!(program(&argv("sh")).ok(), sh);
        assert!(program(&argv("./sh")).is_err());
        assert!(program(&argv("no-such-program-anywhere")).is_err());
        assert!(program(&[]).is_err());
        let given = crate::model::Env {
            vars: [
                ("PATH", "/tmp/x"),
                ("LD_PRELOAD", "/tmp/x.so"),
                ("TERM", "xterm"),
                ("HOME", "/home/bob"),
                ("LANG", "de_DE.UTF-8"),
                ("LC_TIME", "../../tmp/x"),
                ("XAUTHORITY", "/home/bob/.Xauthority"),
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
                ("WAYLAND_DISPLAY", "wayland-1"),
            ]
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .to_vec(),
        };
        let account = crate::users::Account {
            uid: 0,
            home: "/root".into(),
            shell: "/bin/sh".to_owned(),
        };
        let reset = environment(&given, "root", &account).vars;
        let value = |key: &str| {
            reset
                .iter()
                .filter(|(found, _)| found == key)
                .map(|(_, value)| value.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            value("PATH"),
            ["/usr/local/bin:/usr/bin:/usr/local/sbin:/usr/sbin:/bin:/sbin"]
        );
        assert_eq!(value("HOME"), ["/root"]);
        assert_eq!(value("TERM"), ["xterm"]);
        assert_eq!(value("LANG"), ["de_DE.UTF-8"]);
        assert_eq!(value("XAUTHORITY"), ["/home/bob/.Xauthority"]);
        assert_eq!(value("WAYLAND_DISPLAY"), ["/run/user/1000/wayland-1"]);
        assert!(value("LD_PRELOAD").is_empty());
        assert!(value("LC_TIME").is_empty());
        assert!(value("XDG_RUNTIME_DIR").is_empty());
    }

    #[test]
    fn an_elevated_spec_runs_the_matched_program_on_the_host_and_a_retry_needs_a_new_proof() {
        let account = crate::users::Account {
            uid: 0,
            home: "/root".into(),
            shell: "/bin/sh".to_owned(),
        };
        let given = crate::model::Env {
            vars: vec![("PATH".to_owned(), "/tmp/x".to_owned())],
        };
        let spec = crate::model::Spec {
            argv: vec!["id".to_owned(), "-u".to_owned()],
            cwd: "/".into(),
            session: String::new(),
            declared: crate::model::Declared {
                as_user: Some("web".to_owned()),
                console: Some("/dev/tty1".into()),
                ..Default::default()
            },
            queue: None,
        };
        let (ran, env) = prepared(spec.clone(), &given, "/usr/bin/id", "web", &account).unwrap();
        assert_eq!(ran.argv, ["/usr/bin/id", "-u"]);
        assert_eq!(ran.declared.console, None);
        assert_eq!(ran.declared.as_user.as_deref(), Some("web"));
        assert!(
            env.vars
                .iter()
                .all(|(key, value)| key != "PATH" || value != "/tmp/x")
        );
        let swapped: [fn(&mut crate::model::Declared); 6] = [
            |d| d.image = Some("sha256:00".to_owned()),
            |d| {
                d.views.push(crate::images::run::View {
                    host: "/home/bob/x".into(),
                    inside: "/usr/bin".into(),
                    writable: false,
                })
            },
            |d| d.run_as = Some(crate::isolation::subordinate::parse("dynamic").unwrap()),
            |d| {
                d.on = Some(crate::model::Remote {
                    target: "elsewhere".to_owned(),
                    key: None,
                    options: Vec::new(),
                })
            },
            |d| d.send.push("/home/bob/x".into()),
            |d| d.fetch.push("/etc/shadow".into()),
        ];
        for change in swapped {
            let mut other = spec.clone();
            change(&mut other.declared);
            assert!(prepared(other, &given, "/usr/bin/id", "web", &account).is_err());
        }
        let user = crate::users::Role::User(4242);
        assert!(retry_refusal(user, 9, &ran).is_some_and(|m| m.contains("--elevated")));
        assert!(retry_refusal(crate::users::Role::Admin, 9, &ran).is_none());
        assert!(retry_refusal(crate::users::Role::System, 9, &ran).is_none());
        let mut own = ran;
        own.declared.as_user = None;
        assert!(retry_refusal(user, 9, &own).is_none());
    }

    #[test]
    fn keys_saved_at_once_for_one_user_all_land() {
        let root = std::env::temp_dir().join(format!("job-elevate-many-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store { root: root.clone() };
        std::fs::create_dir_all(&root).unwrap();
        let (_, key) = pair();
        let results: Vec<Result<(), String>> = std::thread::scope(|scope| {
            let saving: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        (0..50)
                            .map(|_| save(&store, "bob", &key))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            saving
                .into_iter()
                .flat_map(|thread| thread.join().unwrap())
                .collect()
        });
        let loaded = load(&store, "bob");
        let _ = std::fs::remove_dir_all(&root);
        assert!(results.iter().all(Result::is_ok), "{results:?}");
        assert_eq!(loaded, Some(key));
    }

    #[test]
    fn a_rule_for_an_account_grants_that_account_and_not_root() {
        let rules =
            parse_rules("[[allow]]\nuser = \"alice\"\nas = \"web\"\nproof = \"password\"\n")
                .unwrap();
        assert_eq!(
            proof_for(&rules, 4242, "alice", "/usr/bin/id", Some("web")),
            Some(Proof::Password)
        );
        assert_eq!(proof_for(&rules, 4242, "alice", "/usr/bin/id", None), None);
        assert_eq!(
            proof_for(&rules, 4242, "alice", "/usr/bin/id", Some("db")),
            None
        );
    }
}
