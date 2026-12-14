const CATALOGUE: &[(&str, &str)] = &[
    ("user", "Benutzer"),
    ("system", "System"),
    ("JOB_RUNTIME_DIR", "JOB_RUNTIME_DIR"),
    (
        "system runtime directory",
        "Laufzeitverzeichnis des Systems",
    ),
    (
        "JOB_STATE_DIR without JOB_RUNTIME_DIR",
        "JOB_STATE_DIR ohne JOB_RUNTIME_DIR",
    ),
    ("XDG_RUNTIME_DIR", "XDG_RUNTIME_DIR"),
    (
        "state directory, XDG_RUNTIME_DIR is not set",
        "Zustandsverzeichnis, XDG_RUNTIME_DIR ist nicht gesetzt",
    ),
    ("JOB_CGROUP_ROOT", "JOB_CGROUP_ROOT"),
    ("[cgroup] root", "[cgroup] root"),
    ("delegated own cgroup", "delegierte eigene cgroup"),
    (
        "legacy /sys/fs/cgroup/exec",
        "alter Pfad /sys/fs/cgroup/exec",
    ),
    (
        "changing the socket group or the cgroup root requires a daemon restart",
        "starte den Daemon neu, um die Socket-Gruppe oder die cgroup-Wurzel zu ändern",
    ),
    (
        "Runs the job service in the foreground and logs to standard error. See jobd(8).",
        "Startet den job-Dienst im Vordergrund und schreibt sein Protokoll auf die Standardfehlerausgabe. Siehe jobd(8).",
    ),
    (
        "jobd: unknown option {option}",
        "jobd: unbekannte Option {option}",
    ),
    (
        "another job service already serves the runtime directory {path}; its state directory is {state}; stop it first, or give this one its own JOB_RUNTIME_DIR",
        "ein anderer job-Dienst bedient das Laufzeitverzeichnis {path} schon; sein Zustandsverzeichnis ist {state}; halte ihn zuerst an oder gib diesem ein eigenes JOB_RUNTIME_DIR",
    ),
    (
        "the runtime directory {path} belongs to user {owner}, not to this service",
        "das Laufzeitverzeichnis {path} gehört Benutzer {owner}, nicht diesem Dienst",
    ),
    (
        "a group-shared socket needs a runtime directory apart from the private state directory; set JOB_RUNTIME_DIR or XDG_RUNTIME_DIR, or run with --system",
        "ein mit einer Gruppe geteilter Socket braucht ein Laufzeitverzeichnis außerhalb des privaten Zustandsverzeichnisses; setze JOB_RUNTIME_DIR oder XDG_RUNTIME_DIR, oder starte mit --system",
    ),
    (
        "{mode} service, state {state}, socket {socket}, chosen by {rule}",
        "{mode}-Dienst, Zustand {state}, Socket {socket}, gewählt durch {rule}",
    ),
    ("shared with group {group}", "geteilt mit Gruppe {group}"),
    (
        "the socket group {group} does not exist; create it or correct [socket] group in the configuration",
        "die Socket-Gruppe {group} gibt es nicht; lege sie an oder berichtige [socket] group in der Konfiguration",
    ),
    (
        "refused: the caller runs as a different user",
        "abgelehnt: der Aufrufer läuft als anderer Benutzer",
    ),
    (
        "refused: the caller is neither the service user nor a member of group {group}",
        "abgelehnt: der Aufrufer ist weder der Dienstbenutzer noch Mitglied der Gruppe {group}",
    ),
    (
        "cannot give {path} to the socket group {group}: {error}; the service user must be a member of that group",
        "{path} lässt sich der Socket-Gruppe {group} nicht übergeben: {error}; der Dienstbenutzer muss Mitglied dieser Gruppe sein",
    ),
    (
        "cgroup root {root}, chosen by {rule}",
        "cgroup-Wurzel {root}, gewählt durch {rule}",
    ),
    (
        "no cgroup root, processes are watched instead",
        "keine cgroup-Wurzel, Prozesse werden stattdessen beobachtet",
    ),
    (
        "{root} holds {count} other processes (first: {pid}); a cgroup root must hold only the service",
        "{root} enthält {count} andere Prozesse (der erste: {pid}); eine cgroup-Wurzel darf nur den Dienst enthalten",
    ),
    (
        "{rule} names {root}, which is not a writable cgroup holding this service",
        "{rule} nennt {root}; das ist keine beschreibbare cgroup, in der dieser Dienst läuft",
    ),
    (
        "usage: jobd [--system] [--foreground] [--level user|system | --on-demand [--start-lock-fd N]] [--ready-fd N] [--listen-fd N]",
        "Aufruf: jobd [--system] [--foreground] [--level user|system | --on-demand [--start-lock-fd N]] [--ready-fd N] [--listen-fd N]",
    ),
    (
        "jobd: {option} needs a descriptor number",
        "jobd: {option} braucht die Nummer eines Deskriptors",
    ),
    (
        "cannot open the state directory: {error}",
        "das Zustandsverzeichnis lässt sich nicht öffnen: {error}",
    ),
    (
        "the service ends because its thread {thread} panicked: {panic}",
        "der Dienst endet, weil sein Thread {thread} abgebrochen ist: {panic}",
    ),
    (
        "--ready-fd needs the number of an open descriptor above 2, not {value}",
        "--ready-fd braucht die Nummer eines offenen Deskriptors über 2, nicht {value}",
    ),
    (
        "--ready-fd {fd} is not an open descriptor: {error}",
        "--ready-fd {fd} ist kein offener Deskriptor: {error}",
    ),
    (
        "NOTIFY_SOCKET names {value}, which is neither a path nor an abstract socket; the service manager is not told when the service is ready",
        "NOTIFY_SOCKET nennt {value}; das ist weder ein Pfad noch ein abstrakter Socket, also erfährt der Dienstverwalter nicht, wann der Dienst bereit ist",
    ),
    (
        "cannot tell the service manager {text}: {error}",
        "dem Dienstverwalter lässt sich {text} nicht mitteilen: {error}",
    ),
    (
        "cannot write to the readiness descriptor: {error}",
        "auf den Bereitschaftsdeskriptor lässt sich nicht schreiben: {error}",
    ),
    (
        "--listen-fd needs the number of an open descriptor above 2, not {value}",
        "--listen-fd braucht die Nummer eines offenen Deskriptors über 2, nicht {value}",
    ),
    (
        "LISTEN_FDS passes descriptor {fd}, which is not open: {error}",
        "LISTEN_FDS übergibt den Deskriptor {fd}, der nicht offen ist: {error}",
    ),
    (
        "LISTEN_FDS passes {count} descriptors and none is named {name} in LISTEN_FDNAMES; pass one socket, or name the job socket with FileDescriptorName={name}",
        "LISTEN_FDS übergibt {count} Deskriptoren, und keiner heißt in LISTEN_FDNAMES {name}; übergib einen Socket oder benenne den job-Socket mit FileDescriptorName={name}",
    ),
    (
        "the descriptor {fd} from {source} is not {what}",
        "der Deskriptor {fd} aus {source} ist {what}",
    ),
    ("an open descriptor", "kein offener Deskriptor"),
    ("a socket", "kein Socket"),
    ("a Unix stream socket", "kein Unix-Stream-Socket"),
    ("a listening socket", "kein lauschender Socket"),
    (
        "bound to a path in the file system",
        "nicht an einen Pfad im Dateisystem gebunden",
    ),
    (
        "a socket was passed both by LISTEN_FDS and by --listen-fd; pass it one way",
        "ein Socket kam sowohl über LISTEN_FDS als auch über --listen-fd; übergib ihn auf einem Weg",
    ),
    ("reading every Job record", "liest jeden Job-Datensatz"),
    (
        "reading {count} unfinished Jobs",
        "liest {count} unbeendete Jobs",
    ),
    (
        "read every Job record because {reason}; {count} Jobs are unfinished",
        "hat jeden Job-Datensatz gelesen, weil {reason}; {count} Jobs sind unbeendet",
    ),
    (
        "read the {count} unfinished Jobs named in the index that the last clean stop or migration wrote; records of ended Jobs are read in the background now",
        "hat die {count} unbeendeten Jobs gelesen, die das Verzeichnis des letzten sauberen Beendens oder der Migration nennt; Datensätze beendeter Jobs werden jetzt im Hintergrund gelesen",
    ),
    (
        "read the {count} unfinished Jobs that the state log names after a stop that was not clean; records of ended Jobs are read in the background now",
        "hat die {count} unbeendeten Jobs gelesen, die das Zustands-Log nach einem nicht sauberen Ende nennt; Datensätze beendeter Jobs werden jetzt im Hintergrund gelesen",
    ),
    (
        "the service did not stop cleanly last time",
        "der Dienst beim letzten Mal nicht sauber beendet wurde",
    ),
    (
        "the state changed after the last clean stop",
        "sich der Zustand nach dem letzten sauberen Beenden geändert hat",
    ),
    (
        "the index of unfinished Jobs could not be read",
        "sich das Verzeichnis der unbeendeten Jobs nicht lesen ließ",
    ),
    (
        "no configuration file names the service profile",
        "keine Konfigurationsdatei das Dienstprofil nennt",
    ),
    (
        "SIGHUP: the configuration was not reloaded",
        "SIGHUP: die Konfiguration wurde nicht neu geladen",
    ),
    (
        "SIGHUP: the configuration was reloaded",
        "SIGHUP: die Konfiguration wurde neu geladen",
    ),
    (
        "{signal}: the service stops accepting, answers what it has read and leaves every Job running",
        "{signal}: der Dienst nimmt nichts mehr an, beantwortet, was er gelesen hat, und lässt jeden Job weiterlaufen",
    ),
    (
        "{count} requests were still being answered after {seconds} s; they end without an answer",
        "{count} Anfragen wurden nach {seconds} s noch beantwortet; sie enden ohne Antwort",
    ),
    (
        "the service ends without its index of unfinished Jobs; the next start reads every Job record",
        "der Dienst endet ohne sein Verzeichnis der unbeendeten Jobs; der nächste Start liest jeden Job-Datensatz",
    ),
    (
        "cannot shorten the estimate history",
        "die Schätzhistorie lässt sich nicht kürzen",
    ),
    (
        "stopped; {count} unfinished Jobs are recorded for the next start, and running Jobs go on",
        "beendet; {count} unbeendete Jobs sind für den nächsten Start vermerkt, und laufende Jobs laufen weiter",
    ),
    (
        "stopped without its index of unfinished Jobs; the next start reads every Job record",
        "ohne Verzeichnis der unbeendeten Jobs beendet; der nächste Start liest jeden Job-Datensatz",
    ),
    (
        "Job {id} is not ended but was missing from the index of unfinished Jobs; it is adopted now",
        "Job {id} ist nicht beendet, fehlte aber im Verzeichnis der unbeendeten Jobs; er wird jetzt übernommen",
    ),
    (
        "Job {id} could not be adopted: {error}",
        "Job {id} ließ sich nicht übernehmen: {error}",
    ),
    (
        "the record of Job {id} at {path} cannot be read; the service leaves it out until it is repaired",
        "der Datensatz von Job {id} unter {path} lässt sich nicht lesen; der Dienst lässt ihn aus, bis er repariert ist",
    ),
    (
        "a second signal ended the service at once; nothing was flushed and no index of unfinished Jobs was written, so the next start reads every Job record",
        "ein zweites Signal hat den Dienst sofort beendet; nichts wurde geschrieben und kein Verzeichnis der unbeendeten Jobs angelegt, also liest der nächste Start jeden Job-Datensatz",
    ),
    ("level 1 (on demand)", "Stufe 1 (bei Bedarf)"),
    ("level 2 (user service)", "Stufe 2 (Benutzerdienst)"),
    ("level 3 (system service)", "Stufe 3 (Systemdienst)"),
    (
        "started directly, without --level",
        "direkt gestartet, ohne --level",
    ),
    (
        "level 1, ends when idle and unsubscribed",
        "Stufe 1, endet, wenn er untätig ist und nichts abonniert ist",
    ),
    (
        "[service] idle must be a duration such as 30s: {error}",
        "[service] idle muss eine Dauer wie 30s sein: {error}",
    ),
    ("time schedules", "Zeitpläne"),
    ("integrations", "Integrationen"),
    ("the metrics listener", "der Metrik-Endpunkt"),
    ("a shared socket", "ein geteilter Socket"),
    (
        "[metrics] listen needs a service that keeps running; at level 1 a scraper would find no endpoint between Jobs and could not tell that from an outage. Remove listen, or run the service at level 2 or 3.",
        "[metrics] listen braucht einen Dienst, der weiterläuft; auf Stufe 1 fände ein Abrufer zwischen den Jobs keinen Endpunkt und könnte das nicht von einem Ausfall unterscheiden. Entferne listen, oder lass den Dienst auf Stufe 2 oder 3 laufen.",
    ),
    (
        "a shared socket needs a service that runs under one account for everyone; at level 1 the service runs as whoever started it. Run a system service (level 3).",
        "ein geteilter Socket braucht einen Dienst, der unter einem Konto für alle läuft; auf Stufe 1 läuft der Dienst als der, der ihn gestartet hat. Lass einen Systemdienst laufen (Stufe 3).",
    ),
    (
        "waiting for the start lock, which {holder} holds",
        "warte auf die Startsperre, die {holder} hält",
    ),
    ("an unnamed process", "ein unbenannter Prozess"),
    (
        "{signal} before the service started; it ends without touching the state directory",
        "{signal}, bevor der Dienst gestartet war; er endet, ohne das Zustandsverzeichnis anzurühren",
    ),
    (
        "it ends when it has been idle for {idle}",
        "er endet, wenn er {idle} lang untätig war",
    ),
    (
        "it does not end when idle",
        "er endet nicht, wenn er untätig ist",
    ),
    (
        "service: {level}, pid {pid}, running for {uptime}; {ending}",
        "Dienst: {level}, PID {pid}, läuft seit {uptime}; {ending}",
    ),
    (
        "  not available at this level: {features}",
        "  auf dieser Stufe nicht verfügbar: {features}",
    ),
    (
        "jobd: --level needs user or system",
        "jobd: --level braucht user oder system",
    ),
    (
        "jobd: --level takes user or system, not {value}; a service started on demand is given --on-demand by its starter",
        "jobd: --level nimmt user oder system, nicht {value}; einem bei Bedarf gestarteten Dienst gibt sein Starter --on-demand",
    ),
    (
        "jobd: --on-demand and --level exclude each other",
        "jobd: --on-demand und --level schließen einander aus",
    ),
    (
        "jobd: --start-lock-fd goes with --on-demand",
        "jobd: --start-lock-fd gehört zu --on-demand",
    ),
    (
        "--start-lock-fd needs the number of an open descriptor above 2, not {value}",
        "--start-lock-fd braucht die Nummer eines offenen Deskriptors über 2, nicht {value}",
    ),
    (
        "--start-lock-fd {fd} is not an open descriptor: {error}",
        "--start-lock-fd {fd} ist kein offener Deskriptor: {error}",
    ),
    (
        "jobd does not start inside a Job of its own state directory ({reason}): it would live in the Job's process tree, cgroup and confinement and end with it; the Job's supervisor restarts a service that crashed",
        "jobd startet nicht in einem Job seines eigenen Zustandsverzeichnisses ({reason}): er lebte im Prozessbaum, in der cgroup und in der Eingrenzung des Jobs und endete mit ihm; der Supervisor des Jobs startet einen abgestürzten Dienst neu",
    ),
    (
        "another service holds the state directory {state} ({error}); it may be a service started on demand, which ends when it is idle, so a later start can succeed",
        "ein anderer Dienst hält das Zustandsverzeichnis {state} ({error}); vielleicht ist es ein bei Bedarf gestarteter Dienst, der endet, wenn er untätig ist, also kann ein späterer Start gelingen",
    ),
    (
        "cannot listen again after the drain",
        "nimmt nach dem Abarbeiten der Warteschlange keine Verbindungen mehr an",
    ),
    (
        "idle for {period}: nothing waits, runs or is connected; the service started on demand ends, and the next client starts it again",
        "{period} untätig: nichts wartet, läuft oder ist verbunden; der bei Bedarf gestartete Dienst endet, und der nächste Client startet ihn wieder",
    ),
    (
        "started on demand in the cgroup {cgroup}, which it shares with the process that started it unless [cgroup] root names one prepared for it",
        "bei Bedarf gestartet in der cgroup {cgroup}, die er mit dem Prozess teilt, der ihn gestartet hat, sofern [cgroup] root keine für ihn vorbereitete nennt",
    ),
];

pub fn message(english: &str, values: &[(&str, String)]) -> String {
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
