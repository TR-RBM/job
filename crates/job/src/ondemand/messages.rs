const CATALOGUE: &[(&str, &str)] = &[
    (
        "the system service is not running; it is started by the system's service manager (level 3)",
        "der Systemdienst läuft nicht; ihn startet der Dienstverwalter des Systems (Stufe 3)",
    ),
    (
        "the configuration names the level of the service under [service], so this client does not start it; start it through its service manager, or run jobd",
        "die Konfiguration nennt die Stufe des Dienstes unter [service], also startet dieser Client ihn nicht; starte ihn über seinen Dienstverwalter, oder starte jobd",
    ),
    (
        "the configuration cannot be read, so no service is started: {error}",
        "die Konfiguration lässt sich nicht lesen, also wird kein Dienst gestartet: {error}",
    ),
    (
        "the daemon does not answer at {socket} ({error}); run the command directly, or start the daemon with `jobd`; `job doctor` checks the setup",
        "der Daemon antwortet nicht unter {socket} ({error}); führe den Befehl direkt aus, oder starte den Daemon mit `jobd`; `job doctor` prüft die Einrichtung",
    ),
    (
        "this client is PID 1 of its PID namespace, so a service it started would end with it; run the container with an init (for example `docker run --init`) or start `jobd` as the container's main process",
        "dieser Client ist PID 1 seines PID-Namensraums, also endete ein Dienst, den er startet, mit ihm; starte den Container mit einem Init (zum Beispiel `docker run --init`), oder starte `jobd` als Hauptprozess des Containers",
    ),
    (
        "the service holds the state directory but answers at no socket this client can reach; `job doctor` checks the setup",
        "der Dienst hält das Zustandsverzeichnis, antwortet aber an keinem Socket, den dieser Client erreicht; `job doctor` prüft die Einrichtung",
    ),
    (
        "waiting for the start lock, which {holder} holds",
        "warte auf die Startsperre, die {holder} hält",
    ),
    (
        "the start lock of {state} stayed held for {seconds} s, by {holder}; try again when it is free",
        "die Startsperre von {state} blieb {seconds} s lang gehalten, von {holder}; versuch es wieder, wenn sie frei ist",
    ),
    ("an unnamed process", "ein unbenannter Prozess"),
    (
        "the service is gone: this client runs inside a Job ({reason}), where it never starts the service, and none answered within {seconds} s; the Job's supervisor restarts a service that crashed, and a service stopped on purpose stays stopped until a client outside a Job starts it",
        "der Dienst ist weg: dieser Client läuft in einem Job ({reason}), wo er den Dienst nie startet, und binnen {seconds} s hat keiner geantwortet; der Supervisor des Jobs startet einen abgestürzten Dienst neu, und ein absichtlich beendeter Dienst bleibt beendet, bis ein Client außerhalb eines Jobs ihn startet",
    ),
    (
        "cannot start the service on demand: {error}",
        "kann den Dienst nicht bei Bedarf starten: {error}",
    ),
    (
        "started the job service on demand (level 1): state {state}, it ends {idle} after the last Job",
        "den job-Dienst bei Bedarf gestartet (Stufe 1): Zustand {state}, er endet {idle} nach dem letzten Job",
    ),
    (
        "the service started on demand did not start: {reason} (its log is {log})",
        "der bei Bedarf gestartete Dienst ist nicht angelaufen: {reason} (sein Protokoll ist {log})",
    ),
    ("it gave no reason", "er nannte keinen Grund"),
    (
        "the service started on demand did not report readiness within {seconds} s; its log is {log}",
        "der bei Bedarf gestartete Dienst hat binnen {seconds} s keine Bereitschaft gemeldet; sein Protokoll ist {log}",
    ),
    (
        "JOB_ID names the running Job {id} of this state directory",
        "JOB_ID nennt den laufenden Job {id} dieses Zustandsverzeichnisses",
    ),
    (
        "the process {pid} above it is a supervisor of this state directory",
        "der Prozess {pid} über ihm ist ein Supervisor dieses Zustandsverzeichnisses",
    ),
    (
        "PID 1 here is the init of a Job",
        "PID 1 ist hier der Init eines Jobs",
    ),
    (
        "its cgroup {own} belongs to the running Job {id} of this state directory",
        "seine cgroup {own} gehört zum laufenden Job {id} dieses Zustandsverzeichnisses",
    ),
    (
        "cannot open the start lock",
        "kann die Startsperre nicht öffnen",
    ),
    (
        "cannot take the start lock",
        "kann die Startsperre nicht nehmen",
    ),
    (
        "the program {path} that service.json names does not exist, so nothing is started",
        "das Programm {path}, das service.json nennt, gibt es nicht, also wird nichts gestartet",
    ),
    (
        "it did not report readiness within {seconds} s",
        "er hat binnen {seconds} s keine Bereitschaft gemeldet",
    ),
    (
        "{time}: the supervisor of Job {id} could not restart the service that crashed: {reason}",
        "{time}: der Supervisor von Job {id} konnte den abgestürzten Dienst nicht neu starten: {reason}",
    ),
    (
        "the service ended before it answered; the request may have been carried out, so it is not repeated; look at the state before asking again",
        "der Dienst endete, bevor er antwortete; die Anfrage ist vielleicht ausgeführt worden, darum wird sie nicht wiederholt; sieh dir den Zustand an, bevor du noch einmal fragst",
    ),
    (
        "the service closed {count} connections in a row without an answer; nothing was repeated beyond that",
        "der Dienst hat {count} Verbindungen nacheinander ohne Antwort geschlossen; darüber hinaus wurde nichts wiederholt",
    ),
    (
        "the service closed the connection before it had read the request, so nothing was carried out; give the command again",
        "der Dienst hat die Verbindung geschlossen, bevor er die Anfrage gelesen hatte, also wurde nichts ausgeführt; gib den Befehl noch einmal",
    ),
    (
        "the submission may have been carried out: the service read it, but no answer arrived ({reason}); do not submit it again as it is: the same command with --idempotency-key {key}, given within {minutes} minutes from now, never runs twice",
        "die Einreichung wurde vielleicht ausgeführt: der Dienst hat sie gelesen, aber es kam keine Antwort an ({reason}); reiche nicht unverändert noch einmal ein: derselbe Befehl mit --idempotency-key {key}, ab jetzt binnen {minutes} Minuten gegeben, läuft nie zweimal",
    ),
    (
        "the submission may have been carried out: the service read it, but no answer arrived ({reason}); it was sent more than {minutes} minutes ago, so the service may soon forget its key {key}: look with `job list --all` whether the Job is there before you submit it again",
        "die Einreichung wurde vielleicht ausgeführt: der Dienst hat sie gelesen, aber es kam keine Antwort an ({reason}); sie wurde vor mehr als {minutes} Minuten gesendet, also vergisst der Dienst ihren Schlüssel {key} vielleicht bald: sieh mit `job list --all` nach, ob der Job da ist, bevor du sie noch einmal einreichst",
    ),
    (
        "too much time has passed to ask again",
        "es ist zu viel Zeit vergangen, um noch einmal zu fragen",
    ),
    (
        "it ended {count} times after it had read the submission",
        "er endete {count} Mal, nachdem er die Einreichung gelesen hatte",
    ),
    (
        "Job {id} belongs to this idempotency key and its record cannot be read; nothing was added",
        "Job {id} gehört zu diesem Idempotenz-Schlüssel, und sein Datensatz lässt sich nicht lesen; es wurde nichts angelegt",
    ),
    (
        "the submission may have been carried out: the service read it, but no answer arrived ({reason}); do not submit it again under another key: the same command with --idempotency-key {key} never runs twice",
        "die Einreichung wurde vielleicht ausgeführt: der Dienst hat sie gelesen, aber es kam keine Antwort an ({reason}); reiche nicht unter einem anderen Schlüssel noch einmal ein: derselbe Befehl mit --idempotency-key {key} läuft nie zweimal",
    ),
    (
        "none came within {seconds} s",
        "binnen {seconds} s kam keine",
    ),
    (
        "asked again, it refused: {error}",
        "noch einmal gefragt, lehnte er ab: {error}",
    ),
    (
        "{variable} must be a duration above 0, such as 5s: {reason}",
        "{variable} muss eine Dauer über 0 sein, etwa 5s: {reason}",
    ),
    (
        "the service did not answer within {limit}",
        "der Dienst hat nicht binnen {limit} geantwortet",
    ),
    (
        "the service did not take the request within {limit} ({variable}); it was not sent whole, so nothing was changed",
        "der Dienst hat die Anfrage nicht binnen {limit} angenommen ({variable}); sie wurde nicht ganz gesendet, also wurde nichts geändert",
    ),
    (
        "the service did not answer: {error}; it may be busy or hung, `job doctor` checks it",
        "der Dienst hat nicht geantwortet: {error}; er ist vielleicht beschäftigt oder hängt, `job doctor` prüft das",
    ),
    (
        "the service did not answer within {limit} ({variable})",
        "der Dienst hat nicht binnen {limit} geantwortet ({variable})",
    ),
    (
        "the service did not answer within {limit} ({variable}); the request only reads, so nothing was changed",
        "der Dienst hat nicht binnen {limit} geantwortet ({variable}); die Anfrage liest nur, also wurde nichts geändert",
    ),
    (
        "the service did not answer within {limit} ({variable}); the request may have been carried out; look at the state before asking again",
        "der Dienst hat nicht binnen {limit} geantwortet ({variable}); die Anfrage ist vielleicht ausgeführt worden; sieh dir den Zustand an, bevor du noch einmal fragst",
    ),
    ("usage: job service stop", "Aufruf: job service stop"),
    (
        "no service runs on {state}; there is nothing to stop",
        "auf {state} läuft kein Dienst; es gibt nichts zu beenden",
    ),
    (
        "the service that service.json names (pid {pid}) has already ended without stopping on purpose; the next client starts it again, and a supervisor of a running Job restarts it",
        "der Dienst, den service.json nennt (PID {pid}), hat schon geendet, ohne absichtlich beendet worden zu sein; der nächste Client startet ihn wieder, und ein Supervisor eines laufenden Jobs startet ihn neu",
    ),
    (
        "stopping the service (pid {pid}); no Job runs",
        "der Dienst wird beendet (PID {pid}); kein Job läuft",
    ),
    (
        "stopping the service (pid {pid}); these Jobs go on running, without time limits or watching, until a client starts the service again: {jobs}",
        "der Dienst wird beendet (PID {pid}); diese Jobs laufen weiter, ohne Zeitgrenzen und ohne Überwachung, bis ein Client den Dienst wieder startet: {jobs}",
    ),
    (
        "cannot stop the service (pid {pid}): {error}; stop it through the service manager that started it",
        "kann den Dienst (PID {pid}) nicht beenden: {error}; beende ihn über den Dienstverwalter, der ihn gestartet hat",
    ),
    (
        "the service (pid {pid}) did not end within {seconds} s after SIGTERM; its log says why",
        "der Dienst (PID {pid}) hat binnen {seconds} s nach SIGTERM nicht geendet; sein Protokoll sagt, warum",
    ),
    ("the service stopped", "der Dienst ist beendet"),
    (
        "the service is not running; it reads the configuration when it starts",
        "der Dienst läuft nicht; er liest die Konfiguration, wenn er startet",
    ),
    (
        "the configuration {path} names no level under [service], so a service manager is taken to start the service and this client does not; add level = \"on-demand\" under [service] to let clients start it",
        "die Konfiguration {path} nennt keine Stufe unter [service], also wird angenommen, dass ein Dienstverwalter den Dienst startet, und dieser Client startet ihn nicht; füge level = \"on-demand\" unter [service] ein, damit Clients ihn starten",
    ),
    ("Job {id} of {store}", "Job {id} von {store}"),
    (
        "a Job of {store}, whose supervisor is the process {pid}",
        "einem Job von {store}, dessen Supervisor der Prozess {pid} ist",
    ),
    (
        "note: this command runs inside {place}, so the service it starts lives in that Job's process tree and cgroup and ends when that Job ends",
        "Hinweis: dieser Befehl läuft in {place}, also lebt der Dienst, den er startet, im Prozessbaum und in der cgroup dieses Jobs und endet, wenn dieser Job endet",
    ),
    (
        "the service (pid {pid}) runs at {level} and was started by a service manager, which would start it again; stop it there, for example with systemctl --user stop jobd, systemctl stop jobd or sv down job",
        "der Dienst (PID {pid}) läuft auf {level} und wurde von einem Dienstverwalter gestartet, der ihn wieder starten würde; halte ihn dort an, zum Beispiel mit systemctl --user stop jobd, systemctl stop jobd oder sv down job",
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
