use super::{ALIASES, Absent, Job, Name, Route, area_of, chosen, routes};
use crate::commands::{self, Arity, Value};

pub struct Offer {
    pub words: Vec<(String, String)>,
    pub values: Vec<Value>,
}

fn name_value(area: &[&str], name: Name) -> Option<Value> {
    match (name, area) {
        (Job, _) => Some(Value::JobId(commands::Jobs::Any)),
        (Name::Named, ["queue"]) => Some(Value::QueuePath),
        (Name::Named, ["group"]) => Some(Value::GroupPath),
        (Name::Named, ["network"]) => Some(Value::NetworkName),
        (Name::Named, ["profile"]) => Some(Value::Profile),
        (Name::Named, ["class"]) => Some(Value::Class),
        (Name::Named, ["service"]) => Some(Value::Service),
        (Name::Named, ["image"]) => Some(Value::Image),
        (Name::Named, ["integration"]) => Some(Value::Integration),
        (Name::Named, ["key"]) => Some(Value::Key),
        (Name::Named, ["user"]) => Some(Value::User),
        (Name::Named, ["system", "image"]) => Some(Value::SystemImage),
        (Name::Named, ["system", "partition"]) => Some(Value::Partition),
        _ => None,
    }
}

fn options(route: &Route) -> Vec<&'static commands::Opt> {
    let words: Vec<String> = route.target.iter().map(|word| (*word).to_owned()).collect();
    commands::resolve(&words)
        .filter(|command| command.path == route.target)
        .map(|command| {
            command
                .groups
                .iter()
                .flat_map(|group| group.options.iter())
                .filter(|option| option.long != "--help")
                .collect()
        })
        .unwrap_or_default()
}

fn keyword_of(route: &Route, option: &commands::Opt) -> String {
    route
        .aliases
        .iter()
        .chain(ALIASES)
        .find(|(_, long)| *long == option.long)
        .map_or_else(
            || option.long.trim_start_matches('-').to_owned(),
            |(keyword, _)| (*keyword).to_owned(),
        )
}

fn first_words(routes: &[&Route], depth: usize) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    for route in routes {
        if let Some(word) = route.action.get(depth)
            && !found.iter().any(|(known, _)| known == word)
        {
            let help = if route.action.len() == depth + 1 {
                super::help::summary_of(route)
            } else {
                String::new()
            };
            found.push(((*word).to_owned(), help));
        }
    }
    found.sort_by(|left, right| left.0.cmp(&right.0));
    found
}

fn after_action(route: &Route, typed: &[String]) -> Offer {
    if let Some(declared) = route.declared {
        return Offer {
            words: Vec::new(),
            values: declared
                .operands
                .get(typed.len())
                .map(|(_, value, _)| *value)
                .into_iter()
                .collect(),
        };
    }
    let all = options(route);
    let mut used: Vec<&str> = Vec::new();
    let mut index = 0;
    let mut pending: Option<&'static commands::Opt> = None;
    while let Some(word) = typed.get(index) {
        index += 1;
        pending = None;
        let Some(option) = all.iter().find(|option| keyword_of(route, option) == *word) else {
            continue;
        };
        used.push(option.long);
        if option.arity != Arity::Flag {
            if index == typed.len() {
                pending = Some(option);
            } else {
                index += 1;
            }
        }
    }
    if let Some(option) = pending {
        return Offer {
            words: Vec::new(),
            values: vec![option.value],
        };
    }
    let mut words: Vec<(String, String)> = all
        .iter()
        .filter(|option| option.arity == Arity::Many || !used.contains(&option.long))
        .map(|option| {
            (
                keyword_of(route, option),
                crate::commands::message(option.help),
            )
        })
        .collect();
    if route.asks && !typed.iter().any(|word| word == super::FORCE) {
        words.push((
            super::FORCE.to_owned(),
            crate::commands::message("act without asking"),
        ));
    }
    Offer {
        words,
        values: Vec::new(),
    }
}

pub fn offer(before: &[String]) -> Option<Offer> {
    if before.iter().any(|word| word.starts_with('-')) {
        return None;
    }
    let (area, used) = area_of(before)?;
    let first = before.first().map(String::as_str);
    let earlier_command = commands::all()
        .any(|command| command.path.first().copied() == first || command.short == first);
    if before.len() == 1 && earlier_command {
        return None;
    }
    let here: Vec<&Route> = routes().filter(|route| route.area == area).collect();
    let rest = &before[used..];
    let unnamed: Vec<&Route> = here
        .iter()
        .copied()
        .filter(|route| route.name == Absent)
        .collect();
    let named_kind = here
        .iter()
        .find(|route| route.name != Absent)
        .map(|route| route.name);
    let Some(first) = rest.first() else {
        let mut words = first_words(&unnamed, 0);
        words.retain(|(word, _)| !word.is_empty());
        let values = named_kind
            .and_then(|kind| name_value(area, kind))
            .into_iter()
            .collect();
        return Some(Offer { words, values });
    };
    let unnamed_first: Vec<&'static str> = unnamed
        .iter()
        .filter_map(|route| route.action.first().copied())
        .collect();
    let is_action = matches!(chosen(first, &unnamed_first), Ok(Some(_)));
    let (alive, typed): (Vec<&Route>, &[String]) = match named_kind {
        Some(kind) if !is_action => (
            here.iter()
                .copied()
                .filter(|route| route.name == kind)
                .collect(),
            &rest[1..],
        ),
        _ => (unnamed, rest),
    };
    let mut alive = alive;
    let mut depth = 0;
    let mut complete: Option<&Route> = alive.iter().copied().find(|route| route.action.is_empty());
    while let Some(word) = typed.get(depth) {
        let offered: Vec<&'static str> = alive
            .iter()
            .filter_map(|route| route.action.get(depth).copied())
            .collect();
        let Ok(Some(taken)) = chosen(word, &offered) else {
            break;
        };
        alive.retain(|route| route.action.get(depth) == Some(&taken));
        depth += 1;
        if let Some(whole) = alive
            .iter()
            .copied()
            .find(|route| route.action.len() == depth)
        {
            complete = Some(whole);
        }
    }
    if depth == typed.len() {
        let mut offer = complete.map_or(
            Offer {
                words: Vec::new(),
                values: Vec::new(),
            },
            |route| after_action(route, &[]),
        );
        let mut words = first_words(&alive, depth);
        words.append(&mut offer.words);
        offer.words = words;
        return Some(offer);
    }
    Some(match complete {
        Some(route) if route.action.len() == depth => after_action(route, &typed[depth..]),
        _ => Offer {
            words: Vec::new(),
            values: Vec::new(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        let before: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        offer(&before)
            .map(|offer| offer.words.into_iter().map(|(word, _)| word).collect())
            .unwrap_or_default()
    }

    #[test]
    fn each_position_offers_what_may_stand_there() {
        assert!(words("service sshd").contains(&"restart".to_owned()));
        assert!(words("queue builds").contains(&"configure".to_owned()));
        assert!(words("queue builds disable").contains(&"starts".to_owned()));
        assert!(words("queue builds configure").contains(&"max-running".to_owned()));
        assert!(words("job create").contains(&"memory".to_owned()));
        assert!(words("job").contains(&"create".to_owned()));
    }

    #[test]
    fn a_keyword_that_takes_a_value_offers_the_value_and_an_earlier_form_nothing() {
        let before: Vec<String> = ["queue", "builds", "configure", "max-running"]
            .map(str::to_owned)
            .to_vec();
        assert!(
            offer(&before).is_some_and(|offer| offer.words.is_empty() && offer.values.len() == 1)
        );
        assert!(offer(&["queue".to_owned(), "set".to_owned()]).is_none());
        assert!(offer(&["run".to_owned()]).is_none());
        assert!(offer(&["queue".to_owned()]).is_none());
        assert!(offer(&["host".to_owned(), "--on".to_owned()]).is_none());
    }
}
