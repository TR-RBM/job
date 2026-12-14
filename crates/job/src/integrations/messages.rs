const CATALOGUE: &[(&str, &str)] = &[
    (
        "there is no right `{right}`",
        "es gibt kein Recht `{right}`",
    ),
    (
        "there is no preset `{preset}`; the presets are observer, guard and controller",
        "es gibt keine Vorgabe `{preset}`; die Vorgaben sind observer, guard und controller",
    ),
    (
        "a binding needs at least one right: --read, --act or --preset",
        "eine Bindung braucht mindestens ein Recht: --read, --act oder --preset",
    ),
    (
        "the right `{right}` is not available in this version of job",
        "das Recht `{right}` gibt es in dieser Version von job noch nicht",
    ),
    (
        "the integration registry has a schema this job does not know",
        "das Register der Integrationen hat ein Schema, das dieses job nicht kennt",
    ),
    (
        "the integration registry is damaged",
        "das Register der Integrationen ist beschädigt",
    ),
    (
        "there is no integration `{name}`",
        "es gibt keine Integration `{name}`",
    ),
    (
        "an integration named `{name}` exists already",
        "eine Integration namens `{name}` gibt es schon",
    ),
    (
        "the integration registry is full",
        "das Register der Integrationen ist voll",
    ),
    (
        "the integration `{name}` still has bindings; unbind them first",
        "die Integration `{name}` hat noch Bindungen; löse sie zuerst mit unbind",
    ),
    (
        "the integration `{name}` has the most bindings it may have",
        "die Integration `{name}` hat schon so viele Bindungen, wie sie haben darf",
    ),
    (
        "the integration `{name}` has no binding `{binding}`",
        "die Integration `{name}` hat keine Bindung `{binding}`",
    ),
    (
        "`{name}` is not an integration name: a lowercase letter, then lowercase letters, digits and hyphens, at most 64",
        "`{name}` ist kein Name für eine Integration: ein Kleinbuchstabe, dann Kleinbuchstaben, Ziffern und Bindestriche, höchstens 64",
    ),
    (
        "a scope is group:PATH, queue:PATH or root, not `{scope}`",
        "ein Geltungsbereich ist group:PFAD, queue:PFAD oder root, nicht `{scope}`",
    ),
    (
        "`{scope}` names an object of another kind",
        "`{scope}` nennt ein Objekt anderer Art",
    ),
    (
        "integrations need a service that keeps running; at level 1 the service ends when it is idle and an integration would find no socket between Jobs. Run the service at level 2 or 3.",
        "Integrationen brauchen einen Dienst, der weiterläuft; auf Stufe 1 endet der Dienst, wenn er untätig ist, und eine Integration fände zwischen Jobs keinen Socket. Lass den Dienst auf Stufe 2 oder 3 laufen.",
    ),
    (
        "an integration is bound to this object; unbind it first",
        "eine Integration ist an dieses Objekt gebunden; löse die Bindung zuerst mit unbind",
    ),
    (
        "a credential digest is 64 lowercase hexadecimal digits",
        "ein Digest eines Berechtigungsnachweises hat 64 hexadezimale Kleinbuchstaben und Ziffern",
    ),
    ("{option} needs a value", "{option} braucht einen Wert"),
    ("unknown option {option}", "unbekannte Option {option}"),
    ("name the integration", "nenne die Integration"),
    (
        "bind needs --scope group:PATH, queue:PATH or root",
        "bind braucht --scope group:PFAD, queue:PFAD oder root",
    ),
    (
        "name the binding, such as scan/1",
        "nenne die Bindung, etwa scan/1",
    ),
    (
        "job integration has no command `{verb}`; see job integration --help",
        "job integration kennt keinen Befehl `{verb}`; siehe job integration --help",
    ),
    (
        "name the file for the credential with --credential-file PATH",
        "nenne die Datei für den Berechtigungsnachweis mit --credential-file PFAD",
    ),
    (
        "--credential-file needs an absolute path",
        "--credential-file braucht einen absoluten Pfad",
    ),
    (
        "there is no user `{user}`",
        "es gibt keinen Benutzer `{user}`",
    ),
    (
        "--mode is 400 or 600: readable by the owner and by nobody else",
        "--mode ist 400 oder 600: lesbar für den Eigentümer und für niemanden sonst",
    ),
    (
        "this version of job creates external integrations only; give --external",
        "diese Version von job legt nur externe Integrationen an; gib --external an",
    ),
    (
        "name the Unix user the integration runs as with --user USER",
        "nenne mit --user BENUTZER den Unix-Benutzer, unter dem die Integration läuft",
    ),
    (
        "job integration credential NAME --rotate --credential-file PATH",
        "job integration credential NAME --rotate --credential-file PFAD",
    ),
    (
        "the service holds the new credential, but it could not be put into {path}: {error}; it is in {staged}, move it there",
        "der Dienst hat den neuen Berechtigungsnachweis, aber er konnte nicht nach {path} geschrieben werden: {error}; er liegt in {staged}, verschiebe ihn dorthin",
    ),
    (
        "cannot write the credential file {path}: {error}",
        "die Datei für den Berechtigungsnachweis {path} kann nicht geschrieben werden: {error}",
    ),
    (
        "no integration is registered",
        "keine Integration ist registriert",
    ),
    ("created integration {name}", "Integration {name} angelegt"),
    (
        "the credential of {name} was replaced; the old one no longer admits it (digest {digest}…)",
        "der Berechtigungsnachweis von {name} wurde ersetzt; der alte lässt sie nicht mehr zu (Digest {digest}…)",
    ),
    (
        "integration {name} enabled",
        "Integration {name} eingeschaltet",
    ),
    (
        "integration {name} disabled",
        "Integration {name} ausgeschaltet",
    ),
    (
        "integration {name} was enabled already",
        "Integration {name} war schon eingeschaltet",
    ),
    (
        "integration {name} was disabled already",
        "Integration {name} war schon ausgeschaltet",
    ),
    ("integration {name} removed", "Integration {name} entfernt"),
    ("bound {binding}", "{binding} gebunden"),
    ("unbound {binding}", "Bindung {binding} gelöst"),
    (
        "{name}  {kind}  user {user}  {state}  {bindings} bindings",
        "{name}  {kind}  Benutzer {user}  {state}  {bindings} Bindungen",
    ),
    ("enabled", "eingeschaltet"),
    ("disabled", "ausgeschaltet"),
    (
        "credential digest {digest}…, set {age} ago",
        "Digest des Berechtigungsnachweises {digest}…, gesetzt vor {age}",
    ),
    (
        "not bounded by identity: it runs as the service's user or may use the main socket, so its bindings guard against mistakes and restrict nothing",
        "nicht durch ihre Identität begrenzt: sie läuft unter dem Benutzer des Dienstes oder darf den Haupt-Socket benutzen, ihre Bindungen schützen also vor Versehen und beschränken nichts",
    ),
    (
        "cannot listen on {path}: {error}",
        "kann nicht auf {path} lauschen: {error}",
    ),
    (
        "another service listens on this socket",
        "ein anderer Dienst lauscht schon auf diesem Socket",
    ),
    ("not admitted", "nicht zugelassen"),
    (
        "the greeting is not readable",
        "die Begrüßung ist nicht lesbar",
    ),
    (
        "this service speaks version 1 of the integration interface only",
        "dieser Dienst spricht nur Version 1 der Schnittstelle für Integrationen",
    ),
    ("the only role is guard", "die einzige Rolle ist guard"),
    (
        "this integration has as many connections open as it may",
        "diese Integration hat schon so viele Verbindungen offen, wie sie darf",
    ),
    (
        "another connection of this integration holds the role guard",
        "eine andere Verbindung dieser Integration hat die Rolle guard",
    ),
    (
        "the request is not readable",
        "die Anfrage ist nicht lesbar",
    ),
    (
        "a request needs an id that is a number",
        "eine Anfrage braucht eine id, die eine Zahl ist",
    ),
    (
        "this integration is disabled or removed",
        "diese Integration ist ausgeschaltet oder entfernt",
    ),
    (
        "there is no request `{op}` in this version of the integration interface",
        "in dieser Version der Schnittstelle für Integrationen gibt es keine Anfrage `{op}`",
    ),
    ("a request needs an op", "eine Anfrage braucht ein op"),
    ("args is not an object", "args ist kein Objekt"),
    (
        "guard before start: timeout {timeout}, on failure {rule}, at most {outstanding} unanswered",
        "Wächter vor dem Start: Zeitlimit {timeout}, bei Ausfall {rule}, höchstens {outstanding} unbeantwortet",
    ),
    ("Job {id} is not waiting", "Job {id} wartet nicht"),
    (
        "guard {guard} holds no attempt of Job {id}",
        "Wächter {guard} hält keinen Versuch von Job {id} zurück",
    ),
    (
        "guard {guard} holds Job {id} through several bindings: {names}; name the one to override",
        "Wächter {guard} hält Job {id} über mehrere Bindungen zurück: {names}; nenne die, die du übergehen willst",
    ),
    (
        "the hold of guard {binding} on Job {job} is overridden; the guard's later answers to it are stale",
        "das Zurückhalten durch Wächter {binding} für Job {job} ist aufgehoben; spätere Antworten des Wächters dazu sind veraltet",
    ),
    (
        "the failure rule is hold, allow-degraded or refuse, not `{rule}`",
        "die Ausfallregel ist hold, allow-degraded oder refuse, nicht `{rule}`",
    ),
    (
        "--timeout, --on-failure and --outstanding belong to a binding with the right guard:pre-start",
        "--timeout, --on-failure und --outstanding gehören zu einer Bindung mit dem Recht guard:pre-start",
    ),
    (
        "a guard binding names its timeout and its failure rule: --timeout DURATION --on-failure hold|allow-degraded|refuse; there is no default",
        "eine Wächter-Bindung nennt ihr Zeitlimit und ihre Ausfallregel: --timeout DAUER --on-failure hold|allow-degraded|refuse; eine Vorgabe gibt es nicht",
    ),
    (
        "the timeout of a guard lies between 1 second and 1 hour",
        "das Zeitlimit eines Wächters liegt zwischen 1 Sekunde und 1 Stunde",
    ),
    (
        "--outstanding lies between 1 and 256",
        "--outstanding liegt zwischen 1 und 256",
    ),
    (
        "the only guard point is pre-start, not `{point}`",
        "der einzige Wächterpunkt ist pre-start, nicht `{point}`",
    ),
    (
        "no answer from guard {name} within {timeout}",
        "keine Antwort von Wächter {name} innerhalb von {timeout}",
    ),
    (
        "guard {name} overdue: {reason} (on failure: hold)",
        "Wächter {name} überfällig: {reason} (bei Ausfall: hold)",
    ),
    ("waiting for guard {name}", "wartet auf Wächter {name}"),
    (
        "{path} lies in the private state directory, which only the service's user can enter; an integration under another user reaches it only with a runtime directory apart from it (JOB_RUNTIME_DIR, XDG_RUNTIME_DIR or the system service)",
        "{path} liegt im privaten Zustandsverzeichnis, das nur der Benutzer des Dienstes betreten kann; eine Integration unter einem anderen Benutzer erreicht ihn nur mit einem eigenen Laufzeitverzeichnis (JOB_RUNTIME_DIR, XDG_RUNTIME_DIR oder dem Systemdienst)",
    ),
    (
        "waiting for guard {name}: its decision is not yet in the audit journal",
        "wartet auf Wächter {name}: seine Entscheidung steht noch nicht im Prüfprotokoll",
    ),
    (
        "waiting for guard {name}, not yet asked: its binding has as many requests outstanding as it allows",
        "wartet auf Wächter {name}, noch nicht gefragt: seine Bindung hat so viele offene Anfragen, wie sie zulässt",
    ),
    ("held by guard {name}", "von Wächter {name} zurückgehalten"),
    ("refused by guard {name}", "von Wächter {name} abgelehnt"),
    (
        "refused by guard {name}: {summary}",
        "von Wächter {name} abgelehnt: {summary}",
    ),
    (
        "started without guard {name}: {reason} (on failure: allow-degraded)",
        "ohne Wächter {name} gestartet: {reason} (bei Ausfall: allow-degraded)",
    ),
    (
        "a finding's summary is text of at most 512 bytes and its evidence text of at most 256",
        "die Zusammenfassung eines Befunds ist Text von höchstens 512 Bytes, sein Beleg Text von höchstens 256",
    ),
    ("decide needs `request`", "decide braucht `request`"),
    (
        "decide answers allow, or deny with on_deny refuse or hold",
        "decide antwortet allow, oder deny mit on_deny refuse oder hold",
    ),
    (
        "finding is an object with summary and evidence",
        "finding ist ein Objekt mit summary und evidence",
    ),
    (
        "decide is answered only on the connection with the role guard",
        "decide wird nur auf der Verbindung mit der Rolle guard beantwortet",
    ),
    (
        "integrations: {registered} registered, {connected} connected",
        "Integrationen: {registered} registriert, {connected} verbunden",
    ),
    ("connected", "verbunden"),
    ("not connected", "nicht verbunden"),
    (
        "this kernel cannot name the process at the other end of a socket by a pidfd (SO_PEERPIDFD, Linux 6.5), so an external integration could not be told apart from a process that reuses its number",
        "dieser Kernel kann den Prozess am anderen Ende eines Sockets nicht durch einen pidfd benennen (SO_PEERPIDFD, Linux 6.5), also ließe sich eine externe Integration nicht von einem Prozess unterscheiden, der ihre Nummer wiederverwendet",
    ),
    (
        "an integration subscribes without after and interest; it receives a snapshot and then every change in its scope",
        "eine Integration abonniert ohne after und interest; sie bekommt eine Momentaufnahme und dann jede Änderung in ihrem Geltungsbereich",
    ),
    (
        "this connection has a subscription already; a connection carries one",
        "diese Verbindung hat schon ein Abonnement; eine Verbindung trägt eines",
    ),
    (
        "the bindings of this integration cover several parts of the tree; name one with filter.subtree",
        "die Bindungen dieser Integration decken mehrere Teile des Baums ab; nenne einen mit filter.subtree",
    ),
    (
        "filtering by labels, session, actor or text needs the right read:spec",
        "nach Labels, Sitzung, Auftraggeber oder Text zu filtern braucht das Recht read:spec",
    ),
    (
        "the orders memory and cpu need the right read:metrics",
        "die Reihenfolgen memory und cpu brauchen das Recht read:metrics",
    ),
    (
        "that part of the tree is outside the scope of this integration",
        "dieser Teil des Baums liegt außerhalb des Geltungsbereichs dieser Integration",
    ),
    (
        "reading the processes of a Job needs the right read:processes",
        "die Prozesse eines Jobs zu lesen braucht das Recht read:processes",
    ),
];

pub fn message(english: &str) -> String {
    with(english, &[])
}

pub fn with(english: &str, values: &[(&str, String)]) -> String {
    let template = if crate::reader::german() {
        CATALOGUE
            .iter()
            .find(|(key, _)| *key == english)
            .map_or(english, |(_, value)| *value)
    } else {
        english
    };
    values
        .iter()
        .fold(template.to_owned(), |text, (key, value)| {
            text.replace(&format!("{{{key}}}"), value)
        })
}
