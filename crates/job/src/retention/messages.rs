const CATALOGUE: &[(&str, &str)] = &[(
    "[retention] {name} must be a duration such as 24h, or never: {error}",
    "[retention] {name} muss eine Dauer wie 24h sein, oder never: {error}",
)];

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
