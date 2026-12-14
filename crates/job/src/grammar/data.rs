use super::help::{syntax_of, target};
use super::{ALIASES, Absent, At, Effect, Job, Name, Rest, Route, routes};
use crate::commands::{Arity, Value};

pub struct Keyword {
    pub word: &'static str,
    pub value: Value,
    pub meta: &'static str,
    pub repeat: bool,
    pub help: &'static str,
}

pub struct Switch {
    pub word: &'static str,
    pub help: &'static str,
}

pub struct Operand {
    pub name: &'static str,
    pub value: Value,
    pub required: bool,
    pub repeat: bool,
    pub help: &'static str,
}

pub struct Described {
    pub area: &'static [&'static str],
    pub name: &'static str,
    pub name_kind: Option<Value>,
    pub action: &'static [&'static str],
    pub command: &'static [&'static str],
    pub keywords: Vec<Keyword>,
    pub switches: Vec<Switch>,
    pub operands: Vec<Operand>,
    pub trailing_command: bool,
    pub attach: bool,
    pub administrative: bool,
    pub effect: Effect,
    pub asks: bool,
    pub summary: &'static str,
    pub syntax: String,
}

fn name_word(name: Name) -> &'static str {
    match name {
        Absent => "absent",
        Job => "job",
        Name::Named => "named",
    }
}

fn declared(route: &Route, declared: &super::Declared) -> Described {
    let mut switches = Vec::new();
    if route.asks {
        switches.push(Switch {
            word: super::FORCE,
            help: "act without asking",
        });
    }
    Described {
        area: route.area,
        name: name_word(route.name),
        name_kind: declared.name_kind,
        action: route.action,
        command: route.target,
        keywords: Vec::new(),
        switches,
        operands: declared
            .operands
            .iter()
            .map(|(name, value, help)| Operand {
                name,
                value: *value,
                required: true,
                repeat: false,
                help,
            })
            .collect(),
        trailing_command: false,
        attach: false,
        administrative: route.administrative,
        effect: route.effect,
        asks: route.asks,
        summary: declared.summary,
        syntax: syntax_of(route),
    }
}

fn describe(route: &Route) -> Described {
    if let Some(found) = route.declared {
        return declared(route, found);
    }
    let command = target(route);
    let options: Vec<&'static crate::commands::Opt> = command
        .map(|command| {
            command
                .groups
                .iter()
                .filter(|group| !group.legacy)
                .flat_map(|group| group.options.iter())
                .collect()
        })
        .unwrap_or_default();
    let name_kind = match (route.name, route.at) {
        (Absent, _) | (_, At::Drop) => None,
        (_, At::After) => command.and_then(|command| command.operands.first().map(|o| o.value)),
        (_, At::Option(long)) => options.iter().find(|o| o.long == long).map(|o| o.value),
    };
    let mut operands = Vec::new();
    if let Some(lead) = route.lead
        && let Some(option) = options.iter().find(|o| o.long == lead)
    {
        operands.push(Operand {
            name: option.meta,
            value: option.value,
            required: true,
            repeat: false,
            help: option.help,
        });
    }
    if let Some(command) = command {
        let skip = usize::from(route.name != Absent && route.at == At::After);
        for operand in command.operands.iter().skip(skip) {
            operands.push(Operand {
                name: operand.name,
                value: operand.value,
                required: operand.required,
                repeat: operand.repeat,
                help: operand.help,
            });
        }
    }
    let mut keywords = Vec::new();
    let mut switches = Vec::new();
    if route.rest == Rest::Keywords {
        let mut seen: Vec<&str> = Vec::new();
        for option in &options {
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
            let word = route
                .aliases
                .iter()
                .chain(ALIASES)
                .find(|(_, long)| *long == option.long)
                .map_or_else(
                    || option.long.trim_start_matches('-'),
                    |(keyword, _)| keyword,
                );
            match option.arity {
                Arity::Flag => switches.push(Switch {
                    word,
                    help: option.help,
                }),
                arity => keywords.push(Keyword {
                    word,
                    value: option.value,
                    meta: option.meta,
                    repeat: arity == Arity::Many,
                    help: option.help,
                }),
            }
        }
    }
    if route.asks {
        switches.push(Switch {
            word: super::FORCE,
            help: "act without asking",
        });
    }
    Described {
        area: route.area,
        name: name_word(route.name),
        name_kind,
        action: route.action,
        command: route.target,
        keywords,
        switches,
        operands,
        trailing_command: command.is_some_and(|command| command.trailing_command),
        attach: route.target == ["attach"],
        administrative: route.administrative,
        effect: route.effect,
        asks: route.asks,
        summary: command.map_or("", |command| command.summary),
        syntax: syntax_of(route),
    }
}

pub fn described() -> Vec<Described> {
    let mut seen: Vec<(&[&str], Name, &[&str])> = Vec::new();
    let mut all = Vec::new();
    for route in routes() {
        let key = (route.area, route.name, route.action);
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        all.push(describe(route));
    }
    all
}
