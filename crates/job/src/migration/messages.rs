const CATALOGUE: &[(&str, &str)] = &[
    (
        "state schema requires an explicit offline migration",
        "diese Zustandsversion benötigt eine explizite Offline-Migration",
    ),
    (
        "network link file and record names differ",
        "Datei und Datensatz einer Netzwerkverbindung haben unterschiedliche Namen",
    ),
    (
        "finish or cancel Jobs and stop network helpers under the previous service before migration",
        "beende die Jobs oder brich sie ab und stoppe Netzwerk-Hilfsprozesse über den bisherigen Dienst vor der Migration",
    ),
    (
        "network helpers of this state are still running; stop them before a backup",
        "Netzwerk-Hilfsprozesse dieses Zustands laufen noch; stoppe sie vor einer Sicherung",
    ),
    (
        "Jobs recorded as starting, running, suspended or stopping: {ids}; let the service finish or cancel them, or pass --interrupted to copy these records as they are",
        "Jobs, die als startend, laufend, angehalten oder endend eingetragen sind: {ids}; lass den Dienst sie beenden oder brich sie ab, oder gib --interrupted an, um diese Einträge unverändert zu kopieren",
    ),
    (
        "the supervisors of these Jobs are still running: {ids}; --interrupted copies only records whose processes have ended",
        "die Supervisoren dieser Jobs laufen noch: {ids}; --interrupted kopiert nur Einträge, deren Prozesse beendet sind",
    ),
    ("--backup is required", "gib --backup an"),
    ("--destination is required", "gib --destination an"),
    (
        "--profile must be ordinary or legacy",
        "wähle für --profile ordinary oder legacy",
    ),
    ("--source is required", "gib --source an"),
    (
        "Job directory and record identities differ",
        "Job-Verzeichnis und Datensatz haben unterschiedliche Kennungen",
    ),
    (
        "Job references a missing Queue identity",
        "Job verweist auf eine fehlende Queue-Kennung",
    ),
    (
        "backup changed while being copied",
        "die Sicherung wurde während des Kopierens verändert",
    ),
    (
        "backup data must be a directory, not a symlink",
        "Sicherungsdaten müssen in einem Verzeichnis liegen, nicht in einem symbolischen Link",
    ),
    (
        "backup entry is not a regular file",
        "Sicherungseintrag ist keine reguläre Datei",
    ),
    (
        "backup integrity check failed",
        "Integritätsprüfung der Sicherung fehlgeschlagen",
    ),
    ("destination already exists", "das Ziel existiert bereits"),
    (
        "destination requires a directory name",
        "gib einen Verzeichnisnamen als Ziel an",
    ),
    (
        "finish or cancel all active and queued Jobs before migration or backup",
        "beende alle aktiven und wartenden Jobs oder brich sie ab, vor Migration oder Sicherung",
    ),
    (
        "invalid Job directory name",
        "ungültiger Name eines Job-Verzeichnisses",
    ),
    (
        "invalid relative backup path",
        "ungültiger relativer Sicherungspfad",
    ),
    (
        "invalid state command or options",
        "ungültiger Zustandsbefehl oder ungültige Optionen",
    ),
    (
        "legacy exec state exists; migrate explicitly or select JOB_STATE_DIR",
        "alter exec-Zustand existiert; migriere ihn explizit oder wähle JOB_STATE_DIR",
    ),
    (
        "migration requires an explicit --profile ordinary or --profile legacy",
        "wähle zur Migration explizit --profile ordinary oder --profile legacy",
    ),
    (
        "next Job identity does not exceed all persisted identities",
        "die nächste Job-Kennung liegt nicht über allen gespeicherten Kennungen",
    ),
    (
        "next-id said {next}, below the highest Job {highest} or removed identity {removed} on disk, as a loss of power can leave it; the next Job gets {repaired}",
        "next-id nannte {next}, weniger als der höchste Job {highest} oder die höchste entfernte Kennung {removed} auf der Platte, wie es ein Stromausfall hinterlassen kann; der nächste Job bekommt {repaired}",
    ),
    (
        "restore accepts --source and --destination only",
        "restore akzeptiert nur --source und --destination",
    ),
    (
        "source changed during backup",
        "die Quelle wurde während der Sicherung verändert",
    ),
    (
        "source, backup and destination must be separate directories",
        "Quelle, Sicherung und Ziel müssen getrennte Verzeichnisse sein",
    ),
    (
        "state contains a symlink or unsupported special file",
        "der Zustand enthält einen symbolischen Link oder eine nicht unterstützte Spezialdatei",
    ),
    (
        "state must be owned by the current service user",
        "der Zustand muss dem aktuellen Dienstbenutzer gehören",
    ),
    (
        "state paths must be UTF-8",
        "Zustandspfade müssen UTF-8 verwenden",
    ),
    (
        "unexpected entry in the Jobs directory",
        "unerwarteter Eintrag im Job-Verzeichnis",
    ),
    (
        "unknown state command option",
        "unbekannte Option für den Zustandsbefehl",
    ),
    (
        "unsupported backup manifest version",
        "nicht unterstützte Version des Sicherungsmanifests",
    ),
    (
        "unsupported state schema or resource vocabulary",
        "nicht unterstützte Zustandsversion oder Ressourcenbezeichnungen",
    ),
    (
        "unversioned state requires an explicit offline migration",
        "Zustand ohne Versionsangabe benötigt eine explizite Offline-Migration",
    ),
    (
        "usage: job state validate|backup|migrate|restore|dump --source PATH [--destination PATH] [--backup PATH] [--dry-run] [--interrupted]",
        "Aufruf: job state validate|backup|migrate|restore|dump --source PFAD [--destination PFAD] [--backup PFAD] [--dry-run]",
    ),
    (
        "versioned Job is missing its Queue identity",
        "versionierter Job hat keine Queue-Kennung",
    ),
    (
        "the record of Job {id} at {path} cannot be read: {error}; repair it, or restore the state from a backup",
        "der Datensatz von Job {id} unter {path} lässt sich nicht lesen: {error}; repariere ihn oder stelle den Zustand aus einer Sicherung wieder her",
    ),
    (
        "network link record names no process",
        "der Datensatz der Netzverbindung nennt keinen Prozess",
    ),
    (
        "{path} was moved to {aside}; nothing in it was changed",
        "{path} wurde nach {aside} verschoben; am Inhalt wurde nichts geändert",
    ),
    (
        "{path} is damaged or cannot be read: {error}. {meaning}",
        "{path} ist beschädigt oder nicht lesbar: {error}. {meaning}",
    ),
    (
        "the copy {copy} could not be written: {error}; {path} itself is saved",
        "die Kopie {copy} ließ sich nicht schreiben: {error}; {path} selbst ist gespeichert",
    ),
    (
        "It was the copy of the file beside it.",
        "Es war die Kopie der Datei daneben.",
    ),
    (
        "It is written again from the copy beside it, which may lack the last change.",
        "Sie wird aus der Kopie daneben neu geschrieben; darin kann die letzte Änderung fehlen.",
    ),
    (
        "It is written anew without a copy; what only it held is gone from the service.",
        "Sie wird ohne Kopie neu geschrieben; was nur in ihr stand, kennt der Dienst nicht mehr.",
    ),
    (
        "{path} is missing and is written again from {copy}",
        "{path} fehlt und wird aus {copy} neu geschrieben",
    ),
    (
        "{path} is missing and is written anew without a copy",
        "{path} fehlt und wird ohne Kopie neu geschrieben",
    ),
    (
        "The waiting times and shares of the scheduling begin anew.",
        "Die Wartezeiten und Anteile der Planung beginnen neu.",
    ),
    (
        "The pressure rules begin anew without a hold.",
        "Die Druckregeln beginnen neu und halten nichts zurück.",
    ),
    ("Nothing was open in it.", "Darin war nichts offen."),
    (
        "The cancellation it records may not have been finished; look at the Jobs it was meant for and cancel them again where needed.",
        "Der Abbruch darin war vielleicht noch nicht fertig; sieh nach den Jobs, die er betraf, und brich sie wenn nötig noch einmal ab.",
    ),
    (
        "It is the receipt of a finished removal; what was removed stays removed.",
        "Es ist der Beleg einer fertigen Entfernung; was entfernt wurde, bleibt entfernt.",
    ),
    (
        "The network link it records may still be open and its helper processes may still run; a Job that needs the link makes a new one.",
        "Die Netzverbindung darin ist vielleicht noch offen und ihre Hilfsprozesse laufen vielleicht noch; ein Job, der die Verbindung braucht, baut eine neue auf.",
    ),
    (
        "several resource updates are unfinished, and only one can be",
        "mehrere Änderungen der Grenzen sind offen, und es kann nur eine offen sein",
    ),
    (
        "the Queue or Group it changes has other settings now",
        "die Queue oder Gruppe, die sie ändert, hat jetzt andere Einstellungen",
    ),
    (
        "The resource update it records may not have been finished; the limits in force stay as they are. Look at them and update them again where needed.",
        "Die Änderung der Grenzen darin war vielleicht noch nicht fertig; die geltenden Grenzen bleiben, wie sie sind. Sieh sie dir an und ändere sie wenn nötig noch einmal.",
    ),
    (
        "How the Job ended is taken from its record, its supervisor or its exit record.",
        "Wie der Job endete, sagen sein Datensatz, sein Aufseher oder sein Endevermerk.",
    ),
    (
        "{path} does not belong to the journal beside it; the service leaves it where it is and does not read it",
        "{path} gehört nicht zum Protokoll daneben; der Dienst lässt es liegen und liest es nicht",
    ),
    ("The estimates begin anew.", "Die Schätzungen beginnen neu."),
    (
        "Its readable lines are written again in their order.",
        "Ihre lesbaren Zeilen werden in ihrer Reihenfolge neu geschrieben.",
    ),
    (
        "the settings of Queue {id}, last named {before}, are lost; it is back as {now}, paused and closed. Set it up again, then use job queue resume and job queue open",
        "die Einstellungen der Queue {id}, zuletzt {before}, sind verloren; sie ist als {now} wieder da, angehalten und geschlossen. Richte sie neu ein und nutze dann job queue resume und job queue open",
    ),
    (
        "the environment stored for this Job is damaged or missing, so the command was not started; job retry {id} --current-env starts it with the environment you run that command in",
        "die gespeicherte Umgebung (environment) dieses Jobs ist beschädigt oder fehlt, darum wurde der Befehl nicht gestartet; job retry {id} --current-env startet ihn mit der Umgebung, in der du diesen Befehl ausführst",
    ),
    (
        "the environment stored for this Job cannot be read: {error}; job retry {id} --current-env starts it with the environment you run that command in",
        "die gespeicherte Umgebung (environment) dieses Jobs lässt sich nicht lesen: {error}; job retry {id} --current-env startet ihn mit der Umgebung, in der du diesen Befehl ausführst",
    ),
    (
        "the settings and limits of the default Queue and of the root Group are lost. Jobs wait in the default Queue, so it is paused: set both up again, then use job queue resume default",
        "die Einstellungen und Grenzen der Queue default und der obersten Gruppe sind verloren. In der Queue default warten Jobs, darum ist sie angehalten: richte beide neu ein und nutze dann job queue resume default",
    ),
    (
        "the settings and limits of the default Queue and of the root Group are lost; set them up again where there were any",
        "die Einstellungen und Grenzen der Queue default und der obersten Gruppe sind verloren; richte sie neu ein, wo es welche gab",
    ),
    (
        "the integrations come from the copy: one that was removed, a right that was taken away or a credential that was replaced since may be in force again. Look at them with job integration list and job integration show",
        "die Integrationen stammen aus der Kopie: Eine seither entfernte, ein entzogenes Recht oder ein ersetzter Zugangsschlüssel kann wieder gelten. Sieh sie dir mit job integration list und job integration show an",
    ),
    (
        "{path} cannot be used: {error}. It was set aside as {aside}, and a new key takes its place",
        "{path} ist nicht brauchbar: {error}. Die Datei liegt jetzt als {aside} daneben, und ein neuer Schlüssel tritt an ihre Stelle",
    ),
    (
        "{path} is missing though environments are stored, and a new key takes its place",
        "{path} fehlt, obwohl Umgebungen gespeichert sind, und ein neuer Schlüssel tritt an ihre Stelle",
    ),
    (
        "{count} stored environments are set aside as blobs/damaged-…, and {path} was replaced at this start or before. If you have the old key, stop the service, leave {path} as it is, put the old key beside it as damaged-store.secret.old and start the service again; the environments that belong to it are then used again",
        "{count} gespeicherte Umgebungen liegen als blobs/damaged-…, und {path} wurde bei diesem oder einem früheren Start ersetzt. Hast du den alten Schlüssel, halte den Dienst an, lass {path}, wie es ist, lege den alten Schlüssel als damaged-store.secret.old daneben und starte den Dienst wieder; die Umgebungen, die zu ihm gehören, werden dann wieder benutzt",
    ),
    (
        "blobs/{name} is gone. A Job that needs this environment does not start; submit it again, or start it with job retry ID --current-env",
        "blobs/{name} ist weg. Ein Job, der diese Umgebung braucht, startet nicht; reiche ihn neu ein oder starte ihn mit job retry ID --current-env",
    ),
    (
        "blobs/{from} is whole and is used again as blobs/{name}",
        "blobs/{from} ist unbeschädigt und wird wieder als blobs/{name} benutzt",
    ),
    (
        "blobs/{name} cannot be used and was set aside as blobs/{aside}: {error}. A Job that needs this environment does not start; submit it again, or start it with job retry ID --current-env",
        "blobs/{name} ist nicht brauchbar und liegt jetzt als blobs/{aside}: {error}. Ein Job, der diese Umgebung braucht, startet nicht; reiche ihn neu ein oder starte ihn mit job retry ID --current-env",
    ),
    (
        "blobs/{name} cannot be used and could not be renamed: {error}; {refused}. A Job that needs this environment does not start; submit it again, or start it with job retry ID --current-env",
        "blobs/{name} ist nicht brauchbar und ließ sich nicht umbenennen: {error}; {refused}. Ein Job, der diese Umgebung braucht, startet nicht; reiche ihn neu ein oder starte ihn mit job retry ID --current-env",
    ),
];

pub fn message(english: &str) -> String {
    if crate::reader::german() {
        CATALOGUE
            .iter()
            .find(|(key, _)| *key == english)
            .map_or(english, |(_, value)| *value)
            .to_owned()
    } else {
        english.to_owned()
    }
}
