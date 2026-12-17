use super::{Absent, At, Job, Name, Rest, Route, areas, chosen, filled, program, routes};
use crate::commands::{self, Arity, message, table};

fn placeholder(area: &[&str], name: Name) -> Option<&'static str> {
    match name {
        Absent => None,
        Job => Some("ID"),
        Name::Named if area == ["queue"] || area == ["group"] => Some("PATH"),
        Name::Named => Some("NAME"),
    }
}

pub(super) fn target(route: &Route) -> Option<&'static commands::Command> {
    let words: Vec<String> = route.target.iter().map(|word| (*word).to_owned()).collect();
    commands::resolve(&words).filter(|command| command.path == route.target)
}

fn keywords(route: &Route) -> Vec<(String, String)> {
    let Some(command) = target(route) else {
        return Vec::new();
    };
    let mut seen: Vec<&str> = Vec::new();
    let mut rows = Vec::new();
    for option in command.groups.iter().flat_map(|group| group.options.iter()) {
        let at_name = matches!(route.at, At::Option(taken) if taken == option.long);
        if at_name
            || route.lead == Some(option.long)
            || route.fixed.contains(&option.long)
            || option.long == "--help"
            || seen.contains(&option.long)
        {
            continue;
        }
        seen.push(option.long);
        let alias = route
            .aliases
            .iter()
            .chain(super::ALIASES)
            .find(|(_, long)| *long == option.long)
            .map(|(keyword, _)| *keyword);
        let mut label = alias
            .unwrap_or_else(|| option.long.trim_start_matches('-'))
            .to_owned();
        if option.arity != Arity::Flag {
            label.push(' ');
            label.push_str(option.meta);
        }
        rows.push((label, message(option.help)));
    }
    rows
}

pub(super) fn syntax_of(route: &Route) -> String {
    let mut words: Vec<String> = vec![program().to_owned()];
    words.extend(route.area.iter().map(|word| (*word).to_owned()));
    if let Some(name) = placeholder(route.area, route.name) {
        words.push(name.to_owned());
    }
    words.extend(route.action.iter().map(|word| (*word).to_owned()));
    if let Some(declared) = route.declared {
        words.extend(
            declared
                .operands
                .iter()
                .map(|(name, _, _)| (*name).to_owned()),
        );
        return words.join(" ");
    }
    if let (Some(lead), Some(command)) = (route.lead, target(route)) {
        let meta = command
            .groups
            .iter()
            .flat_map(|group| group.options.iter())
            .find(|option| option.long == lead)
            .map_or("VALUE", |option| option.meta);
        words.push(meta.to_owned());
    }
    if let Some(command) = target(route) {
        if route.rest == Rest::Operands {
            for operand in command.operands.iter().skip(match route.at {
                At::After => 1,
                _ => 0,
            }) {
                words.push(if operand.required {
                    operand.name.to_owned()
                } else {
                    format!("{{{}}}", operand.name)
                });
            }
        }
        if !keywords(route).is_empty() {
            words.push("{KEYWORD VALUE ...}".to_owned());
        }
        if command.trailing_command {
            words.push("-- PROGRAM {ARGUMENT ...}".to_owned());
        }
    }
    words.join(" ")
}

pub(super) fn summary_of(route: &Route) -> String {
    summary(route)
}

fn summary(route: &Route) -> String {
    if let Some(declared) = route.declared {
        return message(declared.summary);
    }
    target(route).map_or_else(String::new, |command| message(command.summary))
}

pub fn overview() -> String {
    let names: Vec<String> = areas().into_iter().map(|area| area.join(" ")).collect();
    let mut lines = vec![
        message("job - a process and workload manager for Linux"),
        String::new(),
        format!(
            "{} {program} AREA {{NAME}} ACTION {{KEYWORD VALUE ...}} {{-- PROGRAM ...}}",
            message("Usage:"),
            program = program()
        ),
        format!(
            "{} {program} run {{KEYWORD VALUE ...}} -- PROGRAM {{ARGUMENT ...}}",
            " ".repeat(message("Usage:").chars().count()),
            program = program()
        ),
        String::new(),
        format!("{}:", message("Areas")),
    ];
    let mut line = String::from(" ");
    for (index, name) in names.iter().enumerate() {
        let word = if index + 1 == names.len() {
            name.clone()
        } else {
            format!("{name},")
        };
        if line.chars().count() + 1 + word.chars().count() > 78 {
            lines.push(line);
            line = String::from(" ");
        }
        line.push(' ');
        line.push_str(&word);
    }
    lines.push(line);
    lines.push(format!(
        "{}: run, login, doctor, audit, events, completion, help",
        message("Without an area")
    ));
    lines.push(String::new());
    lines.push(message(
        "An area alone lists what it holds; a name alone shows it.",
    ));
    lines.push(message(
        "Every word may be shortened while it stays unambiguous.",
    ));
    lines.push(String::new());
    lines.push(format!("{}:", message(commands::global_options().heading)));
    for option in commands::global_options().options {
        lines.push(format!("  {}  {}", option.long, message(option.help)));
    }
    lines.push(String::new());
    lines.push(
        message("See '{program} help AREA' or '{program} AREA --help'.")
            .replace("{program}", program()),
    );
    lines.join("\n")
}

fn area_text(area: &'static [&'static str]) -> String {
    let rows: Vec<(String, String)> = routes()
        .filter(|route| route.area == area && target(route).is_some())
        .map(|route| (syntax_of(route), summary(route)))
        .collect();
    let mut lines = vec![format!("{}:", message("Usage"))];
    lines.extend(table(&rows));
    lines.push(String::new());
    lines.push(
        message("See '{program} help AREA ACTION' for the keywords of one action.")
            .replace("{program}", program()),
    );
    lines.join("\n")
}

fn route_text(route: &Route) -> String {
    let mut lines = vec![
        format!("{} - {}", syntax_of(route), summary(route)),
        String::new(),
        format!("{} {}", message("Usage:"), syntax_of(route)),
    ];
    if let Some(declared) = route.declared {
        if !declared.operands.is_empty() {
            lines.push(String::new());
            lines.push(message("Operands:"));
            let rows: Vec<(String, String)> = declared
                .operands
                .iter()
                .map(|(name, _, help)| ((*name).to_owned(), message(help)))
                .collect();
            lines.extend(table(&rows));
        }
        return lines.join("\n");
    }
    let rows = keywords(route);
    if !rows.is_empty() {
        lines.push(String::new());
        lines.push(format!("{}:", message("Keywords")));
        lines.extend(table(&rows));
    }
    if let Some(command) = target(route) {
        if route.rest == Rest::Operands && !command.operands.is_empty() {
            lines.push(String::new());
            lines.push(message("Operands:"));
            let rows: Vec<(String, String)> = command
                .operands
                .iter()
                .map(|operand| (operand.name.to_owned(), message(operand.help)))
                .collect();
            lines.extend(table(&rows));
        }
        lines.push(String::new());
        lines.push(message("Exit status:"));
        let rows: Vec<(String, String)> = command
            .exits
            .iter()
            .map(|(status, meaning)| ((*status).to_owned(), message(meaning)))
            .collect();
        lines.extend(table(&rows));
    }
    lines.join("\n")
}

pub fn asked(words: &[String]) -> Result<Option<String>, String> {
    let names: Vec<&'static str> = areas()
        .into_iter()
        .filter(|area| area.len() == 1)
        .map(|area| area[0])
        .collect();
    let Some(first) = words.first() else {
        return Ok(Some(overview()));
    };
    let Some(area_name) =
        chosen(first, &names).map_err(|meanings| super::ambiguous(first, &meanings))?
    else {
        return Ok(None);
    };
    let Some(area) = areas()
        .into_iter()
        .find(|area| area.len() == 1 && area[0] == area_name)
    else {
        return Ok(None);
    };
    let (area, used) = super::longer(area, words);
    let here: Vec<&Route> = routes().filter(|route| route.area == area).collect();
    let mut rest = &words[used..];
    let actions: Vec<&'static str> = here
        .iter()
        .filter_map(|route| route.action.first().copied())
        .collect();
    if let Some(word) = rest.first()
        && !matches!(chosen(word, &actions), Ok(Some(_)))
    {
        rest = &rest[1..];
    }
    if rest.is_empty() {
        return Ok(Some(area_text(area)));
    }
    let (route, _) = super::matching(&here, rest)?;
    match route {
        Some(route) if !route.action.is_empty() => Ok(Some(route_text(route))),
        _ => Err(filled(
            "{command} does not take {word}",
            &[
                ("command", &format!("{} {}", program(), area.join(" "))),
                ("word", rest[0].as_str()),
            ],
        )),
    }
}
