use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub socket: String,
    pub areas: Vec<String>,
    #[serde(default)]
    pub queues: Option<String>,
    #[serde(default)]
    pub submits: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Domain {
    pub socket: PathBuf,
    pub areas: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queues: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub submits: Vec<PathBuf>,
}

pub fn within(queues: &str, path: &str) -> bool {
    let path = path.trim_start_matches('/');
    path == queues
        || path
            .strip_prefix(queues)
            .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
}

fn area_fits(area: &str) -> bool {
    !area.is_empty()
        && area.split(' ').all(|word| {
            word.chars().next().is_some_and(|c| c.is_ascii_lowercase())
                && word
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
}

pub fn declare(
    entry: Option<&Entry>,
    runtime_directory: Option<&str>,
    own_areas: &[String],
) -> Result<Option<Domain>, String> {
    let Some(entry) = entry else {
        return Ok(None);
    };
    let runtime = runtime_directory.ok_or_else(|| {
        "domain: a domain's socket lies in its runtime directory; declare runtime_directory"
            .to_owned()
    })?;
    let plain = !entry.socket.is_empty()
        && !entry.socket.contains('/')
        && entry.socket != "."
        && entry.socket != "..";
    if !plain {
        return Err(format!(
            "domain: socket {} is not a file name inside the runtime directory",
            entry.socket
        ));
    }
    if entry.areas.is_empty() {
        return Err("domain: a domain names the areas it owns".to_owned());
    }
    for area in &entry.areas {
        if !area_fits(area) {
            return Err(format!(
                "domain: {area} is not an area: words of lowercase letters, digits and -, starting with a letter"
            ));
        }
        if own_areas.contains(area) {
            return Err(format!("domain: {area} is an area of the service itself"));
        }
    }
    if let Some(queues) = &entry.queues {
        let fits = !queues.is_empty()
            && queues.split('/').all(|part| {
                !part.is_empty()
                    && part
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            });
        if !fits {
            return Err(format!(
                "domain: queues {queues} is not a group path, such as printers"
            ));
        }
    }
    if !entry.submits.is_empty() && entry.queues.is_none() {
        return Err(
            "domain: a domain that submits Jobs names the queues they go to under queues"
                .to_owned(),
        );
    }
    for program in &entry.submits {
        let plain = program.is_absolute()
            && program.starts_with("/usr")
            && program
                .components()
                .skip(1)
                .all(|component| matches!(component, std::path::Component::Normal(_)));
        if !plain {
            return Err(format!(
                "domain: submits {} is not a program under /usr",
                program.display()
            ));
        }
    }
    Ok(Some(Domain {
        socket: PathBuf::from(super::RUNTIME_ROOT)
            .join(runtime)
            .join(&entry.socket),
        areas: entry.areas.clone(),
        queues: entry.queues.clone(),
        submits: entry.submits.clone(),
    }))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub domain: String,
    pub area: String,
    pub action: String,
}

pub fn granted(grants: &[Grant]) -> Result<Vec<Grant>, String> {
    for grant in grants {
        super::check_name(&grant.domain).map_err(|message| format!("may_act: {message}"))?;
        if !area_fits(&grant.area) {
            return Err(format!("may_act: {} is not an area", grant.area));
        }
        if !area_fits(&grant.action) || grant.action.contains(' ') {
            return Err(format!("may_act: {} is not one action word", grant.action));
        }
    }
    Ok(grants.to_vec())
}

pub fn ready_file(
    ready: Option<&str>,
    runtime_directory: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    let Some(ready) = ready else {
        return Ok(None);
    };
    let runtime = runtime_directory.ok_or_else(|| {
        "ready: the file that says a service is ready lies in its runtime directory; declare runtime_directory".to_owned()
    })?;
    if ready.is_empty() || ready.contains('/') || ready == "." || ready == ".." {
        return Err(format!(
            "ready: {ready} is not a file name inside the runtime directory"
        ));
    }
    Ok(Some(
        PathBuf::from(super::RUNTIME_ROOT).join(runtime).join(ready),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(socket: &str, areas: &[&str]) -> Entry {
        Entry {
            socket: socket.to_owned(),
            areas: areas.iter().map(|area| (*area).to_owned()).collect(),
            queues: None,
            submits: Vec::new(),
        }
    }

    #[test]
    fn a_domain_submits_only_programs_under_usr_into_its_queues() {
        let own = vec!["queue".to_owned()];
        let mut printing = entry("domain.sock", &["printer", "print"]);
        printing.submits = vec![PathBuf::from("/usr/bin/print-job")];
        assert!(declare(Some(&printing), Some("printing"), &own).is_err());
        printing.queues = Some("printers".to_owned());
        assert!(declare(Some(&printing), Some("printing"), &own).is_ok());
        printing.submits = vec![PathBuf::from("/tmp/print-job")];
        assert!(declare(Some(&printing), Some("printing"), &own).is_err());
        printing.submits = vec![PathBuf::from("/usr/bin/../../tmp/x")];
        assert!(declare(Some(&printing), Some("printing"), &own).is_err());
    }

    #[test]
    fn a_domain_stages_queue_lines_only_within_its_group() {
        let own = vec!["queue".to_owned()];
        let mut printing = entry("domain.sock", &["printer"]);
        printing.queues = Some("printers".to_owned());
        let declared = declare(Some(&printing), Some("printing"), &own)
            .unwrap()
            .unwrap();
        assert_eq!(declared.queues.as_deref(), Some("printers"));
        assert!(within("printers", "printers/brother"));
        assert!(within("printers", "/printers/brother"));
        assert!(within("printers", "printers"));
        assert!(!within("printers", "printers-old/brother"));
        assert!(!within("printers", "services"));
        assert!(!within("printers", "printers/"));
        printing.queues = Some("../services".to_owned());
        assert!(declare(Some(&printing), Some("printing"), &own).is_err());
    }

    #[test]
    fn a_domain_names_a_socket_in_its_runtime_directory_and_areas_of_its_own() {
        let own = vec!["queue".to_owned()];
        let declared = declare(
            Some(&entry("domain.sock", &["interface", "dhcp pool"])),
            Some("network"),
            &own,
        );
        assert_eq!(
            declared,
            Ok(Some(Domain {
                socket: PathBuf::from("/run/network/domain.sock"),
                areas: vec!["interface".to_owned(), "dhcp pool".to_owned()],
                queues: None,
                submits: Vec::new(),
            }))
        );
        assert!(declare(Some(&entry("domain.sock", &["interface"])), None, &own).is_err());
        assert!(
            declare(
                Some(&entry("../x.sock", &["interface"])),
                Some("network"),
                &own
            )
            .is_err()
        );
        assert!(
            declare(
                Some(&entry("domain.sock", &["queue"])),
                Some("network"),
                &own
            )
            .is_err()
        );
        assert!(declare(Some(&entry("domain.sock", &["Bad"])), Some("network"), &own).is_err());
        assert!(declare(Some(&entry("domain.sock", &[])), Some("network"), &own).is_err());
    }
}
