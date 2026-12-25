const CATALOGUE: &[(&str, &str)] = &[
    (
        "running legacy Jobs have no boot identity; drain them with the previous version before upgrading",
        "laufende Legacy-Jobs haben keine Boot-Identität; beende sie mit der vorherigen Version vor dem Upgrade",
    ),
    ("invalid signal", "ungültiges Signal"),
    ("job {id} is not running", "Job {id} läuft nicht"),
    (
        "usage: job signal [-s SIGNAL] ID",
        "Aufruf: job signal [-s SIGNAL] ID",
    ),
    (
        "unexpected signal response: {response}",
        "unerwartete Signalantwort: {response}",
    ),
    (
        "{count} processes refused the signal (first: {pid}); the Job's cgroup ends them at the termination deadline",
        "{count} Prozesse haben das Signal abgelehnt (zuerst: {pid}); die cgroup des Jobs beendet sie zur Abbruchfrist",
    ),
    (
        "signal delivery failed: {error}; some processes may already have received it",
        "Signalzustellung fehlgeschlagen: {error}; einige Prozesse haben das Signal möglicherweise bereits erhalten",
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
