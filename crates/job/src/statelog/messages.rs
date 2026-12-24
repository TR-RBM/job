const CATALOGUE: &[(&str, &str)] = &[
    (
        "the disk of the state directory {state} is full; the {size} kept for this case are used now, and no new Job is taken or started until {needed} are free",
        "die Platte des Zustandsverzeichnisses {state} ist voll; die dafür zurückgehaltenen {size} werden jetzt verwendet, und bis {needed} frei sind, wird kein neuer Job angenommen oder gestartet",
    ),
    (
        "the disk of the state directory {state} is full: {free} are free, and no new Job is taken or started until {needed} are",
        "die Platte des Zustandsverzeichnisses {state} ist voll: {free} sind frei, und bis es {needed} sind, wird kein neuer Job angenommen oder gestartet",
    ),
    (
        "the state directory {state} takes no more data, perhaps because of a quota; no new Job is taken or started until it does",
        "das Zustandsverzeichnis {state} nimmt keine Daten mehr an, vielleicht wegen eines Kontingents; bis es das wieder tut, wird kein neuer Job angenommen oder gestartet",
    ),
    (
        "no space can be kept for a full disk in {state}: {error}",
        "in {state} lässt sich kein Platz für eine volle Platte zurückhalten: {error}",
    ),
    (
        "the state log cannot be written, because the disk is full; it is tried again until there is space: {reason}",
        "das Zustandslog lässt sich nicht schreiben, weil die Platte voll ist; es wird erneut versucht, bis Platz da ist: {reason}",
    ),
    (
        "the state log can be written again",
        "das Zustandslog lässt sich wieder schreiben",
    ),
];

pub fn message(key: &str, values: &[(&str, String)]) -> String {
    let text = if crate::reader::german() {
        CATALOGUE
            .iter()
            .find(|(english, _)| *english == key)
            .map_or(key, |(_, german)| *german)
    } else {
        key
    };
    values.iter().fold(text.to_owned(), |text, (name, value)| {
        text.replace(&format!("{{{name}}}"), value)
    })
}
