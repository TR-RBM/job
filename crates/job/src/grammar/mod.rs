use crate::commands::{self, Arity, Value};

pub mod complete;
pub mod data;
pub mod help;

pub fn program() -> &'static str {
    static NAME: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    NAME.get_or_init(|| program_for(std::env::args_os().next().as_deref()))
}

pub fn program_for(argv0: Option<&std::ffi::OsStr>) -> &'static str {
    match argv0
        .map(std::path::Path::new)
        .and_then(std::path::Path::file_name)
        .and_then(std::ffi::OsStr::to_str)
    {
        Some("x") => "x",
        _ => "job",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Name {
    Absent,
    Job,
    Named,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum At {
    After,
    Option(&'static str),
    Drop,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rest {
    Keywords,
    Operands,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Effect {
    Reads,
    Acts,
}

struct Route {
    area: &'static [&'static str],
    name: Name,
    action: &'static [&'static str],
    target: &'static [&'static str],
    at: At,
    lead: Option<&'static str>,
    fixed: &'static [&'static str],
    rest: Rest,
    aliases: &'static [(&'static str, &'static str)],
    effect: Effect,
    administrative: bool,
    asks: bool,
    declared: Option<&'static Declared>,
}

struct Declared {
    name_kind: Option<Value>,
    operands: &'static [(&'static str, Value, &'static str)],
    summary: &'static str,
}

const fn route(
    area: &'static [&'static str],
    name: Name,
    action: &'static [&'static str],
    target: &'static [&'static str],
) -> Route {
    Route {
        area,
        name,
        action,
        target,
        at: At::After,
        lead: None,
        fixed: &[],
        rest: Rest::Keywords,
        aliases: &[],
        effect: Effect::Reads,
        administrative: false,
        asks: false,
        declared: None,
    }
}

const fn declared(mut route: Route, declared: &'static Declared) -> Route {
    route.declared = Some(declared);
    route.rest = Rest::Operands;
    route
}

const fn acts(mut route: Route) -> Route {
    route.effect = Effect::Acts;
    route
}

const fn administrative(mut route: Route) -> Route {
    route.effect = Effect::Acts;
    route.administrative = true;
    route
}

const fn asks(mut route: Route) -> Route {
    route.asks = true;
    route
}

const fn at(mut route: Route, at: At) -> Route {
    route.at = at;
    route
}

const fn lead(mut route: Route, option: &'static str) -> Route {
    route.lead = Some(option);
    route
}

const fn fixed(mut route: Route, words: &'static [&'static str]) -> Route {
    route.fixed = words;
    route
}

const fn operands(mut route: Route) -> Route {
    route.rest = Rest::Operands;
    route
}

const fn aliases(mut route: Route, pairs: &'static [(&'static str, &'static str)]) -> Route {
    route.aliases = pairs;
    route
}

const ALIASES: &[(&str, &str)] = &[("memory", "--mem"), ("network", "--net")];

use Name::{Absent, Job, Named};

const JOB: &[&str] = &["job"];
const QUEUE: &[&str] = &["queue"];
const GROUP: &[&str] = &["group"];
const SERVICE: &[&str] = &["service"];
const SYSTEM: &[&str] = &["system"];
const SYSTEM_IMAGE: &[&str] = &["system", "image"];
const SYSTEM_PARTITION: &[&str] = &["system", "partition"];
const SLOT: &[&str] = &["system", "slot"];

const SYSTEM_SHOWN: Declared = Declared {
    name_kind: None,
    operands: &[],
    summary: "the running partition, the one selected for the next start, an image waiting for confirmation, the packages added to this system and its images",
};
const IMAGE_SHOWN: Declared = Declared {
    name_kind: Some(Value::SystemImage),
    operands: &[],
    summary: "an image of this system: the partition it was made from, its state and the packages it adds",
};
const IMAGE_CREATED: Declared = Declared {
    name_kind: Some(Value::SystemImage),
    operands: &[(
        "PARTITION",
        Value::Partition,
        "the partition whose added packages the image starts with",
    )],
    summary: "make a new image from a partition's system",
};
const PACKAGE_ADDED: Declared = Declared {
    name_kind: Some(Value::SystemImage),
    operands: &[("PACKAGE", Value::Package, "a package")],
    summary: "add a package to an image that is not built yet",
};
const PACKAGE_REMOVED: Declared = Declared {
    name_kind: Some(Value::SystemImage),
    operands: &[("PACKAGE", Value::ImagePackage, "a package the image adds")],
    summary: "remove a package the image adds, before it is built",
};
const IMAGE_BUILT: Declared = Declared {
    name_kind: Some(Value::SystemImage),
    operands: &[],
    summary: "have the build host build and sign the image for the partition that is not running",
};
const IMAGE_INSTALLED: Declared = Declared {
    name_kind: Some(Value::SystemImage),
    operands: &[],
    summary: "write the built image to the partition that is not running",
};
const IMAGE_ACTIVATED: Declared = Declared {
    name_kind: Some(Value::SystemImage),
    operands: &[(
        "MINUTES",
        Value::Free,
        "minutes from 1 to 9999 within which the image must be confirmed after its start",
    )],
    summary: "restart the machine into the installed image; unless it is confirmed in time, the machine starts the old partition again",
};
const IMAGE_CONFIRMED: Declared = Declared {
    name_kind: Some(Value::SystemImage),
    operands: &[],
    summary: "keep the activated image's partition for every start from now on",
};
const IMAGE_DELETED: Declared = Declared {
    name_kind: Some(Value::SystemImage),
    operands: &[],
    summary: "delete the image; a partition it was written to keeps it",
};
const PARTITION_USED: Declared = Declared {
    name_kind: Some(Value::Partition),
    operands: &[],
    summary: "start the machine from this partition from the next start on",
};
const MANAGER: &[&str] = &["manager"];
const IMAGE: &[&str] = &["image"];
const NETWORK: &[&str] = &["network"];
const HOST: &[&str] = &["host"];
const CONFIGURATION: &[&str] = &["configuration"];
const STATE: &[&str] = &["state"];
const INTEGRATION: &[&str] = &["integration"];
const KEY: &[&str] = &["key"];
const USER: &[&str] = &["user"];
const SESSION: &[&str] = &["session"];
const PROFILE: &[&str] = &["profile"];
const CLASS: &[&str] = &["class"];
const MANDATE: &[&str] = &["mandate"];
const CHANGE: &[&str] = &["change"];

const FROM_TO: &[(&str, &str)] = &[("from", "--source"), ("to", "--destination")];

macro_rules! object_routes {
    ($area:expr, $kind:literal) => {
        [
            route($area, Absent, &[], &[$kind, "list"]),
            route($area, Named, &[], &[$kind, "show"]),
            route($area, Named, &["show"], &[$kind, "show"]),
            administrative(route($area, Named, &["create"], &[$kind, "create"])),
            administrative(route($area, Named, &["configure"], &[$kind, "set"])),
            administrative(route(
                $area,
                Named,
                &["configure", "running"],
                &[$kind, "update"],
            )),
            administrative(operands(route(
                $area,
                Named,
                &["unconfigure"],
                &[$kind, "unset"],
            ))),
            administrative(operands(route(
                $area,
                Named,
                &["rename", "to"],
                &[$kind, "rename"],
            ))),
            administrative(lead(
                route($area, Named, &["move", "to"], &[$kind, "move"]),
                "--group",
            )),
            administrative(route(
                $area,
                Named,
                &["disable", "submissions"],
                &[$kind, "close"],
            )),
            administrative(route(
                $area,
                Named,
                &["enable", "submissions"],
                &[$kind, "open"],
            )),
            administrative(route(
                $area,
                Named,
                &["disable", "starts"],
                &[$kind, "pause"],
            )),
            administrative(route(
                $area,
                Named,
                &["enable", "starts"],
                &[$kind, "resume"],
            )),
            administrative(route($area, Named, &["suspend"], &[$kind, "suspend"])),
            administrative(route($area, Named, &["resume"], &[$kind, "continue"])),
            asks(administrative(route(
                $area,
                Named,
                &["cancel"],
                &[$kind, "cancel"],
            ))),
            asks(administrative(route(
                $area,
                Named,
                &["delete"],
                &[$kind, "remove"],
            ))),
            operands(route($area, Named, &["explain"], &["explain"])),
        ]
    };
}

const QUEUE_ROUTES: [Route; 18] = object_routes!(QUEUE, "queue");
const GROUP_ROUTES: [Route; 18] = object_routes!(GROUP, "group");

const ROUTES: &[Route] = &[
    route(QUEUE, Absent, &[], &["queue"]),
    route(QUEUE, Named, &[], &["queue"]),
    route(JOB, Absent, &[], &["list"]),
    acts(route(JOB, Absent, &["run"], &["run"])),
    acts(route(JOB, Absent, &["create"], &["submit"])),
    acts(route(JOB, Absent, &["create", "held"], &["create"])),
    route(JOB, Job, &[], &["show"]),
    route(JOB, Job, &["show"], &["show"]),
    route(JOB, Job, &["show", "attempts"], &["attempts"]),
    route(JOB, Job, &["show", "history"], &["history"]),
    operands(at(
        route(JOB, Job, &["show", "update"], &["resource-update"]),
        At::Drop,
    )),
    acts(operands(fixed(
        at(
            route(JOB, Job, &["cancel", "update"], &["resource-update"]),
            At::Drop,
        ),
        &["--abandon"],
    ))),
    acts(route(JOB, Job, &["configure"], &["update"])),
    acts(route(JOB, Job, &["configure", "command"], &["edit"])),
    acts(lead(
        route(JOB, Job, &["configure", "priority"], &["reprioritize"]),
        "--priority",
    )),
    acts(route(JOB, Job, &["release"], &["release"])),
    acts(route(JOB, Job, &["retry"], &["retry"])),
    route(JOB, Job, &["wait"], &["wait"]),
    acts(route(JOB, Job, &["cancel"], &["cancel"])),
    acts(route(JOB, Job, &["suspend"], &["suspend"])),
    acts(route(JOB, Job, &["resume"], &["continue"])),
    acts(lead(route(JOB, Job, &["signal"], &["signal"]), "--signal")),
    acts(route(JOB, Job, &["move"], &["move"])),
    asks(acts(route(JOB, Job, &["delete"], &["remove"]))),
    acts(route(JOB, Job, &["attach"], &["attach"])),
    operands(route(JOB, Job, &["explain"], &["explain"])),
    route(JOB, Job, &["output"], &["logs"]),
    operands(route(JOB, Job, &["log"], &["log"])),
    administrative(lead(
        route(JOB, Job, &["commit", "image"], &["image", "commit"]),
        "--name",
    )),
    acts(operands(at(
        route(JOB, Job, &["screenshot"], &["screenshot"]),
        At::Option("--job"),
    ))),
    route(SERVICE, Absent, &[], &["system", "list"]),
    route(SERVICE, Named, &[], &["system", "status"]),
    route(SERVICE, Named, &["show"], &["system", "status"]),
    administrative(route(SERVICE, Named, &["start"], &["system", "start"])),
    asks(administrative(route(
        SERVICE,
        Named,
        &["terminate"],
        &["system", "stop"],
    ))),
    asks(administrative(route(
        SERVICE,
        Named,
        &["terminate", "graceful"],
        &["system", "stop"],
    ))),
    administrative(route(SERVICE, Named, &["restart"], &["system", "restart"])),
    administrative(route(SERVICE, Named, &["enable"], &["system", "enable"])),
    administrative(route(SERVICE, Named, &["disable"], &["system", "disable"])),
    administrative(route(SERVICE, Named, &["reset"], &["system", "reset"])),
    route(SERVICE, Named, &["output"], &["system", "logs"]),
    asks(administrative(route(
        SYSTEM,
        Absent,
        &["reboot"],
        &["system", "reboot"],
    ))),
    asks(administrative(route(
        SYSTEM,
        Absent,
        &["poweroff"],
        &["system", "poweroff"],
    ))),
    asks(administrative(route(
        SYSTEM,
        Absent,
        &["halt"],
        &["system", "halt"],
    ))),
    declared(route(SYSTEM, Absent, &["show"], SLOT), &SYSTEM_SHOWN),
    fixed(
        declared(route(SYSTEM_IMAGE, Absent, &[], SLOT), &SYSTEM_SHOWN),
        &["show"],
    ),
    fixed(
        declared(route(SYSTEM_IMAGE, Named, &[], SLOT), &IMAGE_SHOWN),
        &["show"],
    ),
    declared(route(SYSTEM_IMAGE, Named, &["show"], SLOT), &IMAGE_SHOWN),
    declared(
        administrative(route(
            SYSTEM_IMAGE,
            Named,
            &["create", "from", "partition"],
            SLOT,
        )),
        &IMAGE_CREATED,
    ),
    declared(
        administrative(route(
            SYSTEM_IMAGE,
            Named,
            &["configure", "add", "package"],
            SLOT,
        )),
        &PACKAGE_ADDED,
    ),
    declared(
        administrative(route(
            SYSTEM_IMAGE,
            Named,
            &["configure", "remove", "package"],
            SLOT,
        )),
        &PACKAGE_REMOVED,
    ),
    declared(
        administrative(route(SYSTEM_IMAGE, Named, &["build"], SLOT)),
        &IMAGE_BUILT,
    ),
    declared(
        administrative(route(SYSTEM_IMAGE, Named, &["install", "inactive"], SLOT)),
        &IMAGE_INSTALLED,
    ),
    declared(
        asks(administrative(route(
            SYSTEM_IMAGE,
            Named,
            &["activate", "confirm"],
            SLOT,
        ))),
        &IMAGE_ACTIVATED,
    ),
    declared(
        administrative(route(SYSTEM_IMAGE, Named, &["confirm"], SLOT)),
        &IMAGE_CONFIRMED,
    ),
    declared(
        asks(administrative(route(
            SYSTEM_IMAGE,
            Named,
            &["delete"],
            SLOT,
        ))),
        &IMAGE_DELETED,
    ),
    fixed(
        declared(route(SYSTEM_PARTITION, Absent, &[], SLOT), &SYSTEM_SHOWN),
        &["show"],
    ),
    declared(
        asks(administrative(route(
            SYSTEM_PARTITION,
            Named,
            &["use"],
            SLOT,
        ))),
        &PARTITION_USED,
    ),
    asks(administrative(route(
        MANAGER,
        Absent,
        &["terminate"],
        &["service", "stop"],
    ))),
    route(IMAGE, Absent, &[], &["image", "list"]),
    route(IMAGE, Named, &[], &["image", "show"]),
    route(IMAGE, Named, &["show"], &["image", "show"]),
    administrative(operands(at(
        route(IMAGE, Named, &["import"], &["image", "import"]),
        At::Option("--name"),
    ))),
    administrative(at(
        route(IMAGE, Named, &["build"], &["image", "build"]),
        At::Option("--name"),
    )),
    administrative(route(IMAGE, Named, &["sign"], &["image", "sign"])),
    asks(administrative(route(
        IMAGE,
        Named,
        &["delete"],
        &["image", "remove"],
    ))),
    route(NETWORK, Absent, &[], &["net", "list"]),
    route(NETWORK, Named, &[], &["net", "show"]),
    route(NETWORK, Named, &["show"], &["net", "show"]),
    route(HOST, Absent, &[], &["host"]),
    route(HOST, Absent, &["show"], &["host"]),
    route(HOST, Absent, &["metrics"], &["metrics"]),
    operands(route(HOST, Absent, &["pressure"], &["pressure"])),
    route(
        HOST,
        Absent,
        &["pressure", "events"],
        &["pressure", "events"],
    ),
    operands(route(
        HOST,
        Absent,
        &["pressure", "replay"],
        &["pressure", "replay"],
    )),
    operands(route(
        HOST,
        Absent,
        &["pressure", "parse"],
        &["pressure", "parse"],
    )),
    administrative(operands(route(
        HOST,
        Absent,
        &["screenshot"],
        &["screenshot"],
    ))),
    route(CONFIGURATION, Absent, &[], &["config", "show"]),
    route(CONFIGURATION, Absent, &["show"], &["config", "show"]),
    route(
        CONFIGURATION,
        Absent,
        &["show", "candidate"],
        &["config", "candidate"],
    ),
    route(
        CONFIGURATION,
        Absent,
        &["show", "diff"],
        &["config", "diff"],
    ),
    administrative(route(
        CONFIGURATION,
        Absent,
        &["commit"],
        &["config", "commit"],
    )),
    administrative(route(
        CONFIGURATION,
        Absent,
        &["discard"],
        &["config", "discard"],
    )),
    administrative(route(
        CONFIGURATION,
        Absent,
        &["confirm"],
        &["config", "keep"],
    )),
    administrative(route(
        CONFIGURATION,
        Absent,
        &["cancel"],
        &["config", "cancel"],
    )),
    route(CHANGE, Absent, &[], &["change", "list"]),
    route(CHANGE, Named, &[], &["change", "show"]),
    route(CHANGE, Named, &["show"], &["change", "show"]),
    asks(administrative(route(
        CHANGE,
        Named,
        &["undo"],
        &["change", "undo"],
    ))),
    operands(route(
        CONFIGURATION,
        Absent,
        &["check"],
        &["config", "check"],
    )),
    administrative(operands(route(
        CONFIGURATION,
        Absent,
        &["init"],
        &["config", "init"],
    ))),
    administrative(route(
        CONFIGURATION,
        Absent,
        &["reload"],
        &["config", "reload"],
    )),
    administrative(route(CONFIGURATION, Absent, &["sign"], &["config", "sign"])),
    route(CONFIGURATION, Absent, &["verify"], &["config", "verify"]),
    administrative(route(
        CONFIGURATION,
        Absent,
        &["manifest", "confirm"],
        &["config", "confirm"],
    )),
    aliases(
        route(STATE, Absent, &["validate"], &["state", "validate"]),
        FROM_TO,
    ),
    administrative(aliases(
        route(STATE, Absent, &["backup"], &["state", "backup"]),
        FROM_TO,
    )),
    administrative(aliases(
        route(STATE, Absent, &["migrate"], &["state", "migrate"]),
        FROM_TO,
    )),
    administrative(aliases(
        route(STATE, Absent, &["restore"], &["state", "restore"]),
        FROM_TO,
    )),
    route(INTEGRATION, Absent, &[], &["integration", "list"]),
    route(INTEGRATION, Named, &[], &["integration", "show"]),
    route(INTEGRATION, Named, &["show"], &["integration", "show"]),
    administrative(route(
        INTEGRATION,
        Named,
        &["create"],
        &["integration", "create"],
    )),
    administrative(route(
        INTEGRATION,
        Named,
        &["credential"],
        &["integration", "credential"],
    )),
    administrative(route(
        INTEGRATION,
        Named,
        &["enable"],
        &["integration", "enable"],
    )),
    administrative(route(
        INTEGRATION,
        Named,
        &["disable"],
        &["integration", "disable"],
    )),
    asks(administrative(route(
        INTEGRATION,
        Named,
        &["delete"],
        &["integration", "remove"],
    ))),
    administrative(route(
        INTEGRATION,
        Named,
        &["bind"],
        &["integration", "bind"],
    )),
    administrative(operands(route(
        INTEGRATION,
        Named,
        &["unbind"],
        &["integration", "unbind"],
    ))),
    route(KEY, Absent, &[], &["key", "list"]),
    administrative(route(KEY, Absent, &["create"], &["key", "enroll"])),
    asks(administrative(route(
        KEY,
        Named,
        &["delete"],
        &["key", "remove"],
    ))),
    route(USER, Named, &["verify"], &["auth"]),
    administrative(route(USER, Named, &["configure", "password"], &["passwd"])),
    acts(route(SESSION, Absent, &["start"], &["session", "start"])),
    route(PROFILE, Absent, &[], &["profile", "list"]),
    route(PROFILE, Named, &[], &["profile", "show"]),
    route(PROFILE, Named, &["show"], &["profile", "show"]),
    route(CLASS, Absent, &[], &["class", "list"]),
    route(CLASS, Named, &[], &["class", "show"]),
    route(CLASS, Named, &["show"], &["class", "show"]),
    route(MANDATE, Absent, &[], &["mandate", "list"]),
    administrative(route(MANDATE, Absent, &["create"], &["mandate", "create"])),
    route(MANDATE, Named, &[], &["mandate", "show"]),
    route(MANDATE, Named, &["show"], &["mandate", "show"]),
    asks(administrative(route(
        MANDATE,
        Named,
        &["delete"],
        &["mandate", "delete"],
    ))),
];

fn routes() -> impl Iterator<Item = &'static Route> {
    ROUTES
        .iter()
        .chain(QUEUE_ROUTES.iter())
        .chain(GROUP_ROUTES.iter())
}

pub fn area_names() -> Vec<String> {
    areas().iter().map(|area| area.join(" ")).collect()
}

fn areas() -> Vec<&'static [&'static str]> {
    let mut found: Vec<&'static [&'static str]> = Vec::new();
    for route in routes() {
        if !found.contains(&route.area) {
            found.push(route.area);
        }
    }
    found
}

fn chosen<'a>(word: &str, candidates: &[&'a str]) -> Result<Option<&'a str>, Vec<&'a str>> {
    if let Some(exact) = candidates.iter().find(|candidate| **candidate == word) {
        return Ok(Some(exact));
    }
    let mut prefixed: Vec<&'a str> = candidates
        .iter()
        .copied()
        .filter(|candidate| candidate.starts_with(word))
        .collect();
    prefixed.sort_unstable();
    prefixed.dedup();
    match prefixed.len() {
        0 => Ok(None),
        1 => Ok(Some(prefixed[0])),
        _ => Err(prefixed),
    }
}

fn filled(key: &str, values: &[(&str, &str)]) -> String {
    let mut text = commands::message(key);
    for (name, value) in values {
        text = text.replace(&format!("{{{name}}}"), value);
    }
    text
}

fn ambiguous(word: &str, meanings: &[&str]) -> String {
    filled(
        "{word} is ambiguous: it may mean {meanings}",
        &[("word", word), ("meanings", &meanings.join(", "))],
    )
}

fn earlier_action(area: &str, word: &str) -> bool {
    let kinds: &[&str] = match area {
        "queue" | "group" => &["queue", "group"],
        _ => &[],
    };
    let area_matches = |name: &str| name == area || kinds.contains(&name);
    commands::all().any(|command| {
        command.path.len() == 2
            && area_matches(command.path[0])
            && (command.path[1] == word || command.short == Some(word))
    })
}

fn an_id_set(word: &str) -> bool {
    !word.is_empty()
        && word.starts_with(|c: char| c.is_ascii_digit())
        && word
            .chars()
            .all(|c| c.is_ascii_digit() || c == '-' || c == ',')
}

fn area_of(words: &[String]) -> Option<(&'static [&'static str], usize)> {
    let written = words.first()?;
    let first = commands::all()
        .find(|command| command.path.len() == 1 && command.short == Some(written.as_str()))
        .map_or(written.as_str(), |command| command.path[0]);
    if commands::all().any(|command| command.path.first() == Some(&first)) && first != "job" {
        let area = areas()
            .into_iter()
            .find(|area| area.len() == 1 && area[0] == first)?;
        let second = words.get(1).map(String::as_str);
        let unnamed_here = |word: &str| {
            routes().any(|route| {
                route.area == area && route.name == Absent && route.action.first() == Some(&word)
            })
        };
        if let Some(second) = second
            && earlier_action(first, second)
            && !unnamed_here(second)
        {
            return None;
        }
        return Some(longer(area, words));
    }
    let names: Vec<&'static str> = areas()
        .into_iter()
        .filter(|area| area.len() == 1)
        .map(|area| area[0])
        .collect();
    match chosen(first, &names) {
        Ok(Some(name)) => areas()
            .into_iter()
            .find(|area| area.len() == 1 && area[0] == name)
            .map(|area| longer(area, words)),
        _ => None,
    }
}

fn continuations(area: &[&str]) -> Vec<&'static str> {
    areas()
        .into_iter()
        .filter(|longer| longer.len() == 2 && longer[0] == area[0])
        .map(|longer| longer[1])
        .collect()
}

fn second_words(area: &'static [&'static str]) -> Vec<&'static str> {
    let mut words = continuations(area);
    words.extend(
        routes()
            .filter(|route| route.area == area && route.name == Absent)
            .filter_map(|route| route.action.first().copied()),
    );
    words.sort_unstable();
    words.dedup();
    words
}

fn longer(area: &'static [&'static str], words: &[String]) -> (&'static [&'static str], usize) {
    let Some(second) = words.get(1) else {
        return (area, 1);
    };
    let Ok(Some(word)) = chosen(second, &second_words(area)) else {
        return (area, 1);
    };
    areas()
        .into_iter()
        .find(|longer| longer.len() == 2 && longer[0] == area[0] && longer[1] == word)
        .map_or((area, 1), |longer| (longer, 2))
}

fn ambiguous_area(area: &'static [&'static str], words: &[String]) -> Result<(), String> {
    let continued = continuations(area);
    match words
        .get(1)
        .map(|second| (second, chosen(second, &second_words(area))))
    {
        Some((second, Err(meanings)))
            if meanings.iter().any(|meaning| continued.contains(meaning)) =>
        {
            Err(ambiguous(second, &meanings))
        }
        _ => Ok(()),
    }
}

fn matching<'r>(
    candidates: &[&'r Route],
    words: &[String],
) -> Result<(Option<&'r Route>, usize), String> {
    let mut alive: Vec<&'r Route> = candidates.to_vec();
    let mut best: Option<(&'r Route, usize)> = alive
        .iter()
        .find(|route| route.action.is_empty())
        .map(|route| (*route, 0));
    let mut depth = 0;
    while let Some(word) = words.get(depth) {
        let offered: Vec<&'static str> = alive
            .iter()
            .filter_map(|route| route.action.get(depth).copied())
            .collect();
        let taken = match chosen(word, &offered) {
            Ok(Some(taken)) => taken,
            Ok(None) => break,
            Err(meanings) => return Err(ambiguous(word, &meanings)),
        };
        alive.retain(|route| route.action.get(depth) == Some(&taken));
        depth += 1;
        if let Some(whole) = alive.iter().find(|route| route.action.len() == depth) {
            best = Some((whole, depth));
        }
    }
    Ok(match best {
        Some((route, used)) => (Some(route), used),
        None => (None, depth),
    })
}

fn option_of(
    target: &[&str],
    word: &str,
    route: &Route,
) -> Result<Option<(String, Arity)>, String> {
    let words: Vec<String> = target.iter().map(|word| (*word).to_owned()).collect();
    let command = commands::resolve(&words);
    let options: Vec<&'static commands::Opt> = command
        .map(|command| {
            command
                .groups
                .iter()
                .flat_map(|group| group.options.iter())
                .collect()
        })
        .unwrap_or_default();
    let arity = |long: &str| {
        options
            .iter()
            .find(|option| option.long == long)
            .map(|option| option.arity)
    };
    for (keyword, long) in route.aliases.iter().chain(ALIASES) {
        if *keyword == word
            && let Some(arity) = arity(long)
        {
            return Ok(Some(((*long).to_owned(), arity)));
        }
    }
    let names: Vec<&'static str> = options
        .iter()
        .map(|option| option.long.trim_start_matches('-'))
        .collect();
    let found = if route.rest == Rest::Operands {
        names.iter().copied().find(|name| *name == word)
    } else {
        chosen(word, &names).map_err(|meanings| ambiguous(word, &meanings))?
    };
    Ok(found.and_then(|name| {
        let long = format!("--{name}");
        arity(&long).map(|arity| (long, arity))
    }))
}

fn rest_of(route: &Route, words: &[String], out: &mut Vec<String>) -> Result<(), String> {
    let mut index = 0;
    if let Some(option) = route.lead
        && let Some(value) = words.first()
    {
        out.push(option.to_owned());
        out.push(value.clone());
        index = 1;
    }
    while let Some(word) = words.get(index) {
        index += 1;
        if word == "--" {
            out.extend(words[index - 1..].iter().cloned());
            return Ok(());
        }
        if word.starts_with('-') {
            out.push(word.clone());
            let takes_value = !word.contains('=')
                && option_of(route.target, word.trim_start_matches('-'), route)?
                    .is_some_and(|(long, arity)| long == *word && arity != Arity::Flag);
            if takes_value && let Some(value) = words.get(index) {
                out.push(value.clone());
                index += 1;
            }
            continue;
        }
        match option_of(route.target, word, route)? {
            Some((long, Arity::Flag)) => out.push(long),
            Some((long, _)) => {
                let value = words
                    .get(index)
                    .ok_or_else(|| filled("{word} needs a value", &[("word", word.as_str())]))?;
                out.push(long);
                out.push(value.clone());
                index += 1;
            }
            None => out.push(word.clone()),
        }
    }
    Ok(())
}

pub fn new_form(words: &[String]) -> bool {
    area_of(words).is_some()
}

pub fn help_request(words: &[String]) -> Option<Result<String, String>> {
    let end = words
        .iter()
        .position(|word| word == "--")
        .unwrap_or(words.len());
    let asked = words[..end]
        .iter()
        .any(|word| word == "--help" || word == "-h");
    if !asked {
        return None;
    }
    let stripped: Vec<String> = words[..end]
        .iter()
        .filter(|word| *word != "--help" && *word != "-h")
        .cloned()
        .collect();
    if stripped.is_empty() || area_of(&stripped).is_none() {
        return None;
    }
    let spoken: Vec<String> = stripped
        .iter()
        .filter(|word| !word.starts_with('-'))
        .cloned()
        .collect();
    help::asked(&spoken).transpose()
}

struct Located {
    area: &'static [&'static str],
    route: &'static Route,
    name: Option<String>,
    rest: Vec<String>,
}

fn locate(words: &[String]) -> Result<Option<Located>, String> {
    let Some((area, used)) = area_of(words) else {
        return Ok(None);
    };
    if used == 1 {
        ambiguous_area(area, words)?;
    }
    let words = &words[used..];
    let here: Vec<&Route> = routes().filter(|route| route.area == area).collect();
    let needs_name = |first: &str| {
        let unnamed: Vec<&'static str> = here
            .iter()
            .filter(|route| route.name == Absent)
            .filter_map(|route| route.action.first().copied())
            .collect();
        let named_job = here.iter().any(|route| route.name == Job);
        if named_job {
            return an_id_set(first);
        }
        here.iter().any(|route| route.name == Named)
            && !matches!(chosen(first, &unnamed), Ok(Some(_)))
    };
    let (name, words) = match words.first() {
        Some(first) if first != "--" && !first.starts_with('-') && needs_name(first) => {
            (Some(first.clone()), &words[1..])
        }
        _ => (None, words),
    };
    let kind = match (&name, here.iter().any(|route| route.name == Job)) {
        (None, _) => Absent,
        (Some(_), true) => Job,
        (Some(_), false) => Named,
    };
    let candidates: Vec<&Route> = here
        .iter()
        .copied()
        .filter(|route| route.name == kind)
        .collect();
    let (route, depth) = matching(&candidates, words)?;
    let stray = |route: &Route| -> Result<bool, String> {
        Ok(match words.get(depth) {
            Some(word) if route.action.is_empty() && word != "--" && !word.starts_with('-') => {
                option_of(route.target, word, route)?.is_none()
            }
            _ => false,
        })
    };
    let route = match route {
        Some(route) if stray(route)? => None,
        other => other,
    };
    let Some(route) = route else {
        let offered: Vec<&str> = candidates
            .iter()
            .filter_map(|route| route.action.first().copied())
            .collect();
        let mut offered = offered;
        offered.sort_unstable();
        offered.dedup();
        let shown = std::iter::once(program())
            .chain(area.iter().copied())
            .chain(name.as_deref())
            .collect::<Vec<_>>()
            .join(" ");
        return Err(match words.first() {
            Some(word) => filled(
                "{command} does not take {word}; it takes {actions}",
                &[
                    ("command", &shown),
                    ("word", word),
                    ("actions", &offered.join(", ")),
                ],
            ),
            None => filled(
                "{command} needs one of {actions}",
                &[("command", &shown), ("actions", &offered.join(", "))],
            ),
        });
    };
    let rest: Vec<String> = words[depth..].to_vec();
    Ok(Some(Located {
        area,
        route,
        name,
        rest,
    }))
}

fn forced(located: &Located) -> bool {
    located
        .rest
        .iter()
        .take_while(|word| *word != "--")
        .any(|word| word == FORCE)
}

pub const FORCE: &str = "force";

pub fn question(words: &[String]) -> Option<String> {
    let located = locate(words).ok()??;
    if !located.route.asks || forced(&located) {
        return None;
    }
    let shown = std::iter::once(program())
        .chain(located.area.iter().copied())
        .chain(located.name.as_deref())
        .chain(located.route.action.iter().copied())
        .collect::<Vec<_>>()
        .join(" ");
    Some(shown)
}

pub fn translated(words: &[String]) -> Result<Option<Vec<String>>, String> {
    let Some(located) = locate(words)? else {
        return Ok(None);
    };
    let route = located.route;
    let name = located.name;
    let rest: Vec<String> = located
        .rest
        .into_iter()
        .filter(|word| !(route.asks && word == FORCE))
        .collect();
    let mut out: Vec<String> = route.target.iter().map(|word| (*word).to_owned()).collect();
    if route.declared.is_some() {
        if let Some(name) = name {
            out.extend(route.area[1..].iter().map(|word| (*word).to_owned()));
            out.push(name);
        }
        out.extend(route.action.iter().map(|word| (*word).to_owned()));
        out.extend(route.fixed.iter().map(|word| (*word).to_owned()));
        out.extend(rest);
        return Ok(Some(out));
    }
    match (route.at, &name) {
        (At::After, Some(name)) => out.push(name.clone()),
        (At::Option(option), Some(name)) => {
            out.push(option.to_owned());
            out.push(name.clone());
        }
        _ => {}
    }
    out.extend(route.fixed.iter().map(|word| (*word).to_owned()));
    rest_of(route, &rest, &mut out)?;
    Ok(Some(out))
}

pub struct Carried {
    pub administrative: bool,
    pub terminal: bool,
    pub area: String,
    pub action: String,
}

fn action_of(route: &Route) -> String {
    match (route.action.is_empty(), route.name) {
        (false, _) => route.action.join(" "),
        (true, Absent) => "list".to_owned(),
        (true, _) => "show".to_owned(),
    }
}

pub fn carried(words: &[String]) -> Result<Option<Carried>, String> {
    if let Some(located) = locate(words)?
        && located.route.declared.is_some()
    {
        let route = located.route;
        return Ok(Some(Carried {
            administrative: route.administrative,
            terminal: false,
            area: route.area.join(" "),
            action: action_of(route),
        }));
    }
    let Some(out) = translated(words)? else {
        return Ok(None);
    };
    let reaches = |route: &&Route| {
        route.target.len() <= out.len()
            && route
                .target
                .iter()
                .zip(&out)
                .all(|(target, word)| target == word)
    };
    let longest = routes()
        .filter(reaches)
        .map(|route| route.target.len())
        .max()
        .unwrap_or(0);
    let reached: Vec<&Route> = routes()
        .filter(reaches)
        .filter(|route| route.target.len() == longest)
        .collect();
    let target: Vec<String> = out[..longest].to_vec();
    let (area, action) = reached.first().map_or_else(Default::default, |route| {
        (route.area.join(" "), action_of(route))
    });
    Ok(Some(Carried {
        area,
        action,
        administrative: reached.iter().any(|route| route.administrative),
        terminal: target == ["attach"]
            || commands::resolve(&target).is_some_and(|command| command.trailing_command),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(line: &str) -> Result<Option<Vec<String>>, String> {
        let words: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        translated(&words)
    }

    fn becomes(line: &str, earlier: &str) {
        let expected: Vec<String> = earlier.split_whitespace().map(str::to_owned).collect();
        assert_eq!(said(line), Ok(Some(expected)), "{line}");
    }

    #[test]
    fn the_program_names_itself_by_how_it_was_called() {
        let called = |name: &str| program_for(Some(std::ffi::OsStr::new(name)));
        assert_eq!(called("/usr/bin/x"), "x");
        assert_eq!(called("/usr/local/bin/job"), "job");
        assert_eq!(called("jobd"), "job");
        assert_eq!(program_for(None), "job");
    }

    #[test]
    fn a_commit_accepts_each_consequence_the_check_named() {
        becomes(
            "configuration commit accept insecure accept trust",
            "config commit --accept insecure --accept trust",
        );
        becomes(
            "configuration commit confirmed 5 accept connections",
            "config commit --confirmed 5 --accept connections",
        );
    }

    #[test]
    fn area_name_action_reaches_the_earlier_command() {
        becomes("service sshd restart", "system restart sshd");
        becomes("system show", "system slot show");
        becomes(
            "system image next configure add package nano",
            "system slot image next configure add package nano",
        );
        becomes("system partition b use", "system slot partition b use");
        becomes(
            "queue builds configure max-running 2",
            "queue set builds --max-running 2",
        );
        becomes("job 42 cancel", "cancel 42");
        becomes(
            "job 42 configure priority 5",
            "reprioritize 42 --priority 5",
        );
        becomes("job 42 log errors", "log 42 errors");
        becomes(
            "job create queue builds memory 8G -- make -j",
            "submit --queue builds --mem 8G -- make -j",
        );
        becomes(
            "state migrate from a to b",
            "state migrate --source a --destination b",
        );
        becomes(
            "state backup --source source --destination saved",
            "state backup --source source --destination saved",
        );
    }

    #[test]
    fn an_area_alone_lists_and_a_name_alone_shows() {
        becomes("queue", "queue");
        becomes("queue builds", "queue builds");
        becomes("group", "group list");
        becomes("job", "list");
        becomes("job 7", "show 7");
    }

    #[test]
    fn words_may_be_shortened_while_they_stay_unambiguous() {
        becomes("que builds dis star", "queue pause builds");
        becomes("serv sshd resta", "system restart sshd");
        assert!(
            said("queue builds re")
                .is_err_and(|text| text.contains("rename") && text.contains("resume"))
        );
    }

    #[test]
    fn an_undo_takes_confirmed_minutes_and_accept_words_and_force_still_answers() {
        let words =
            |line: &str| -> Vec<String> { line.split_whitespace().map(str::to_owned).collect() };
        assert_eq!(
            said("change 3 undo confirmed 10 accept cut-off").unwrap(),
            Some(
                [
                    "change",
                    "undo",
                    "3",
                    "--confirmed",
                    "10",
                    "--accept",
                    "cut-off"
                ]
                .map(str::to_owned)
                .to_vec()
            )
        );
        assert_eq!(
            said("change 3 undo force").unwrap(),
            Some(["change", "undo", "3"].map(str::to_owned).to_vec())
        );
        assert!(question(&words("change 3 undo confirmed 10")).is_some());
        assert_eq!(question(&words("change 3 undo confirmed 10 force")), None);
    }

    #[test]
    fn an_asking_route_has_a_question_until_force_is_given() {
        let words =
            |line: &str| -> Vec<String> { line.split_whitespace().map(str::to_owned).collect() };
        assert_eq!(
            question(&words("queue builds delete")),
            Some("job queue builds delete".to_owned())
        );
        assert_eq!(question(&words("queue builds delete force")), None);
        assert_eq!(question(&words("queue builds show")), None);
        assert_eq!(question(&words("queue remove builds")), None);
        becomes("queue builds delete force", "queue remove builds");
    }

    #[test]
    fn earlier_forms_are_left_to_the_earlier_parser() {
        assert_eq!(said("queue create builds"), Ok(None));
        assert_eq!(said("system start sshd"), Ok(None));
        assert_eq!(said("run -- make"), Ok(None));
        assert_eq!(said("cancel 42"), Ok(None));
        assert_eq!(said("group rm spare"), Ok(None));
    }

    #[test]
    fn every_route_with_a_changing_action_says_that_it_acts() {
        const READING: &[&str] = &[
            "show", "wait", "explain", "output", "log", "metrics", "pressure", "check", "verify",
            "validate",
        ];
        for route in routes() {
            let changes = route
                .action
                .first()
                .is_some_and(|word| !READING.contains(word));
            assert_eq!(
                route.effect == Effect::Acts,
                changes,
                "{:?} {:?}",
                route.area,
                route.action
            );
            assert!(
                !route.administrative || route.effect == Effect::Acts,
                "{:?} {:?}",
                route.area,
                route.action
            );
        }
    }

    #[test]
    fn an_unknown_action_is_refused_with_what_the_area_takes() {
        assert!(
            said("service sshd fly")
                .is_err_and(|text| text.contains("restart") && text.contains("fly"))
        );
    }

    #[test]
    fn the_system_lines_are_declared_and_still_run_as_system_slot() {
        becomes("system show", "system slot show");
        becomes("system image", "system slot show");
        becomes("system partition", "system slot show");
        becomes("system image next", "system slot image next show");
        becomes("system image next show", "system slot image next show");
        becomes(
            "system image next create from partition a",
            "system slot image next create from partition a",
        );
        becomes(
            "system image next configure remove package nano",
            "system slot image next configure remove package nano",
        );
        becomes(
            "system image next install inactive",
            "system slot image next install inactive",
        );
        becomes(
            "system image next activate confirm 10 force",
            "system slot image next activate confirm 10",
        );
        becomes(
            "system partition b use force",
            "system slot partition b use",
        );
        becomes("sys im next b", "system slot image next build");
    }

    #[test]
    fn a_second_word_that_may_begin_an_area_or_an_action_is_ambiguous() {
        let error = said("system p").unwrap_err();
        assert!(
            error.contains("partition") && error.contains("poweroff"),
            "{error}"
        );
        becomes("system pa b use force", "system slot partition b use");
    }

    #[test]
    fn the_system_lines_that_change_the_start_ask_and_reading_needs_no_channel() {
        let words = |line: &str| {
            line.split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert!(question(&words("system image next activate confirm 10")).is_some());
        assert!(question(&words("system image next delete")).is_some());
        assert!(question(&words("system partition b use")).is_some());
        assert_eq!(question(&words("system image next build")), None);
        for (line, administrative, area, action) in [
            ("system show", false, "system", "show"),
            ("system image next", false, "system image", "show"),
            ("system image next show", false, "system image", "show"),
            ("system image next build", true, "system image", "build"),
            ("system partition a use", true, "system partition", "use"),
        ] {
            let carried = carried(&words(line)).unwrap().unwrap();
            assert_eq!(carried.administrative, administrative, "{line}");
            assert_eq!(
                (carried.area.as_str(), carried.action.as_str()),
                (area, action)
            );
        }
    }

    #[test]
    fn the_system_lines_name_their_values_for_completion() {
        let words = |line: &str| {
            line.split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let found = data::described();
        let route = |area: &[&str], action: &[&str]| {
            found
                .iter()
                .find(|route| route.area == area && route.action == action && route.name == "named")
                .unwrap()
        };
        let added = route(SYSTEM_IMAGE, &["configure", "add", "package"]);
        assert_eq!(added.name_kind, Some(Value::SystemImage));
        assert_eq!(added.operands[0].value, Value::Package);
        let removed = route(SYSTEM_IMAGE, &["configure", "remove", "package"]);
        assert_eq!(removed.operands[0].value, Value::ImagePackage);
        let created = route(SYSTEM_IMAGE, &["create", "from", "partition"]);
        assert_eq!(created.operands[0].value, Value::Partition);
        assert_eq!(
            route(SYSTEM_PARTITION, &["use"]).name_kind,
            Some(Value::Partition)
        );
        assert!(route(SYSTEM_IMAGE, &["activate", "confirm"]).asks);
        let offered = complete::offer(&words("system image next configure add package")).unwrap();
        assert_eq!(offered.values, vec![Value::Package]);
        let offered = complete::offer(&words("system partition")).unwrap();
        assert_eq!(offered.values, vec![Value::Partition]);
    }
}
