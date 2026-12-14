use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

const COMMAND_LINE: &str = "/proc/cmdline";
const PARTITIONS: [&str; 2] = ["a", "b"];

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packages: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_parameter: Option<String>,
}

impl Settings {
    pub fn unset(&self) -> bool {
        *self == Settings::default()
    }
}

static SETTINGS: RwLock<Settings> = RwLock::new(Settings {
    program: None,
    images: None,
    packages: None,
    slot_parameter: None,
});

fn settings() -> Settings {
    SETTINGS
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

pub fn configure(given: &Settings) {
    *SETTINGS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = given.clone();
}

pub fn program() -> Option<PathBuf> {
    settings().program
}

struct Places<'a> {
    images: Option<&'a Path>,
    packages: Option<&'a Path>,
    command_line: &'a Path,
    slot_parameter: Option<&'a str>,
}

pub fn named(kind: &str, prefix: &str, name: Option<&str>) -> Vec<(String, String)> {
    let set = settings();
    let machine = Places {
        images: set.images.as_deref(),
        packages: set.packages.as_deref(),
        command_line: Path::new(COMMAND_LINE),
        slot_parameter: set.slot_parameter.as_deref(),
    };
    named_in(&machine, kind, prefix, name)
}

fn named_in(
    places: &Places,
    kind: &str,
    prefix: &str,
    name: Option<&str>,
) -> Vec<(String, String)> {
    let found = match kind {
        "system_image" => places.images.map(images).unwrap_or_default(),
        "image_package" => name
            .filter(|name| image_name(name))
            .zip(places.images)
            .map(|(name, images)| added(&images.join(name)))
            .unwrap_or_default(),
        "partition" => partitions(places.command_line, places.slot_parameter),
        "package" => {
            return places
                .packages
                .map(|file| packages(file, prefix))
                .unwrap_or_default();
        }
        _ => Vec::new(),
    };
    found
        .into_iter()
        .filter(|(name, _)| name.starts_with(prefix))
        .collect()
}

fn image_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 32
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_owned())
}

fn state(dir: &Path) -> String {
    if let Some(partition) = read(&dir.join("activated")) {
        format!("activated on partition {partition}")
    } else if let Some(partition) = read(&dir.join("installed")) {
        format!("installed on partition {partition}")
    } else if dir.join("out/usr.payload").exists() {
        let partition = read(&dir.join("out/slot")).unwrap_or_default();
        format!("built for partition {partition}")
    } else {
        "configured, not built".to_owned()
    }
}

fn images(root: &Path) -> Vec<(String, String)> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut found: Vec<(String, String)> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| image_name(name))
        .map(|name| {
            let described = state(&root.join(&name));
            (name, described)
        })
        .collect();
    found.sort();
    found
}

fn added(dir: &Path) -> Vec<(String, String)> {
    read(&dir.join("packages"))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|package| !package.is_empty())
        .map(|package| (package.to_owned(), "added to this image".to_owned()))
        .collect()
}

fn partitions(command_line: &Path, parameter: Option<&str>) -> Vec<(String, String)> {
    let running = parameter.and_then(|parameter| {
        read(command_line).and_then(|line| {
            line.split_whitespace()
                .find_map(|word| word.strip_prefix(parameter)?.strip_prefix('='))
                .map(str::to_owned)
        })
    });
    PARTITIONS
        .iter()
        .map(|partition| {
            let described = if running.as_deref() == Some(*partition) {
                "the running system"
            } else {
                "the other partition"
            };
            ((*partition).to_owned(), described.to_owned())
        })
        .collect()
}

fn packages(file: &Path, prefix: &str) -> Vec<(String, String)> {
    let Ok(opened) = std::fs::File::open(file) else {
        return Vec::new();
    };
    BufReader::new(opened)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let name = words.next()?.to_owned();
            let repository = words.next().unwrap_or_default().to_owned();
            name.starts_with(prefix).then_some((name, repository))
        })
        .take(crate::cli2::candidates::LIMIT)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Machine {
        root: std::path::PathBuf,
    }

    impl Machine {
        fn new(test: &str) -> Machine {
            let root =
                std::env::temp_dir().join(format!("job-slots-{}-{test}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("images/next/out")).unwrap();
            std::fs::create_dir_all(root.join("images/old")).unwrap();
            std::fs::write(root.join("images/next/packages"), "nano\nhtop\n").unwrap();
            std::fs::write(root.join("images/old/packages"), "").unwrap();
            std::fs::write(root.join("images/old/installed"), "b\n").unwrap();
            std::fs::write(
                root.join("package-names"),
                "nano extra\nnano-syntax-highlighting world\nneovim extra\n",
            )
            .unwrap();
            std::fs::write(root.join("cmdline"), "root=/dev/sda2 sys.slot=a quiet\n").unwrap();
            Machine { root }
        }

        fn named(&self, kind: &str, prefix: &str, name: Option<&str>) -> Vec<(String, String)> {
            let images = self.root.join("images");
            let packages = self.root.join("package-names");
            let command_line = self.root.join("cmdline");
            let places = Places {
                images: Some(&images),
                packages: Some(&packages),
                command_line: &command_line,
                slot_parameter: Some("sys.slot"),
            };
            named_in(&places, kind, prefix, name)
        }
    }

    impl Drop for Machine {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(name, description)| ((*name).to_owned(), (*description).to_owned()))
            .collect()
    }

    #[test]
    fn images_are_named_with_their_state() {
        let machine = Machine::new("images");
        assert_eq!(
            machine.named("system_image", "", None),
            pairs(&[
                ("next", "configured, not built"),
                ("old", "installed on partition b")
            ])
        );
        assert_eq!(machine.named("system_image", "n", None).len(), 1);
    }

    #[test]
    fn an_images_packages_are_those_it_adds_and_need_its_name() {
        let machine = Machine::new("added");
        let added = machine.named("image_package", "", Some("next"));
        assert_eq!(
            added
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["nano", "htop"]
        );
        assert!(machine.named("image_package", "", None).is_empty());
        assert!(
            machine
                .named("image_package", "", Some("../next"))
                .is_empty()
        );
        assert!(
            machine
                .named("image_package", "", Some("absent"))
                .is_empty()
        );
    }

    #[test]
    fn package_names_come_from_the_list_with_their_repository() {
        let machine = Machine::new("packages");
        assert_eq!(
            machine.named("package", "nano", None),
            pairs(&[("nano", "extra"), ("nano-syntax-highlighting", "world")])
        );
        assert_eq!(machine.named("package", "", None).len(), 3);
        std::fs::remove_file(machine.root.join("package-names")).unwrap();
        assert!(machine.named("package", "", None).is_empty());
    }

    #[test]
    fn the_partitions_are_a_and_b_and_the_running_one_is_said() {
        let machine = Machine::new("partitions");
        assert_eq!(
            machine.named("partition", "", None),
            pairs(&[("a", "the running system"), ("b", "the other partition")])
        );
    }
}
