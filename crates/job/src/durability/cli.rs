use std::process::ExitCode;

use crate::store::Store;

use super::audit;

pub fn help() -> String {
    [
        "Reliability: --idempotency-key KEY on run, submit and create returns the Job already recorded for KEY instead of adding another; KEY is 1 to 128 characters of A-Z a-z 0-9 . _ : -",
        "job audit [--target ID|PATH] [--action NAME] [--since MS] [--json]  read the audit journal of mutating requests",
    ]
    .map(super::message)
    .join("\n")
}

fn usage() -> String {
    super::message(
        "usage: job audit [--target ID|PATH] [--action NAME] [--since MS] [--json] | job audit --verify [--journal DIR] [--head SEQ:HEX]... [--key HEAD:KEY]...",
    )
}

fn verify_command(args: &[String]) -> Result<ExitCode, String> {
    let mut wanted = Vec::new();
    let mut keys = Vec::new();
    let mut journal = None;
    let mut words = args.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--key" => {
                let given = words.next().ok_or_else(usage)?;
                keys.push(audit::key_text(given).ok_or_else(|| {
                    format!(
                        "--key takes HEAD:KEY, as the service prints them at its start, not {given}"
                    )
                })?);
            }
            "--journal" => {
                journal = Some(std::path::PathBuf::from(words.next().ok_or_else(usage)?));
            }
            "--head" => {
                let given = words.next().ok_or_else(usage)?;
                let (seq, head) = given
                    .split_once(':')
                    .and_then(|(seq, head)| Some((seq.parse::<u64>().ok()?, head.to_owned())))
                    .ok_or_else(|| {
                        format!("--head takes SEQ:HEX, as the service prints them, not {given}")
                    })?;
                wanted.push((seq, head));
            }
            _ => return Err(usage()),
        }
    }
    let checked = match journal {
        Some(directory) if directory.is_dir() => audit::verify_directory(&directory, &keys),
        Some(directory) => {
            return Err(format!(
                "--journal takes a directory holding a journal, and {} is not one",
                directory.display()
            ));
        }
        None => {
            Store::validate_default_selection().map_err(|error| error.to_string())?;
            audit::verify(
                &Store {
                    root: Store::default_root(),
                },
                &keys,
            )
        }
    };
    let verified = match checked {
        Ok(verified) => verified,
        Err(message) => {
            println!("broken: {message}");
            return Ok(ExitCode::from(1));
        }
    };
    for (seq, head) in &wanted {
        match verified.heads.get(seq) {
            Some(found) if found.contains(head) => {}
            Some(found) => {
                println!(
                    "broken: no record at seq {seq} has head {head} after it any more (now {}): the journal up to it was rewritten",
                    found.join(", ")
                );
                return Ok(ExitCode::from(1));
            }
            None => {
                println!(
                    "broken: there is no record at seq {seq} any more: the journal was cut or rewritten"
                );
                return Ok(ExitCode::from(1));
            }
        }
    }
    println!(
        "linked: {} entries from seq {} to seq {}, head {}",
        verified.chained,
        verified
            .first_seq
            .map_or("-".to_owned(), |seq| seq.to_string()),
        verified
            .last_seq
            .map_or("-".to_owned(), |seq| seq.to_string()),
        verified.head
    );
    if !keys.is_empty() || verified.authenticated > 0 {
        println!(
            "authenticated: {} entries carry the tag of a given key",
            verified.authenticated
        );
    }
    if verified.unauthenticated > 0 {
        println!(
            "without a key: {} tagged entries were written under a key that was not given",
            verified.unauthenticated
        );
    }
    if verified.before_chain > 0 {
        println!(
            "not covered: {} entries written before the journal was linked",
            verified.before_chain
        );
    }
    if verified.unreadable > 0 {
        println!(
            "skipped: {} lines that could not be read, such as a line cut short by a crash",
            verified.unreadable
        );
    }
    if wanted.is_empty() {
        println!(
            "this shows the journal is consistent with itself; whether it was rewritten shows only against a head kept elsewhere: --head SEQ:HEX"
        );
    } else {
        println!("matches the {} given heads", wanted.len());
    }
    Ok(ExitCode::SUCCESS)
}

pub fn audit_command(args: &[String]) -> Result<ExitCode, String> {
    if args == ["--help"] || args == ["-h"] {
        println!("{}", help());
        return Ok(ExitCode::SUCCESS);
    }
    let mut filter = audit::Filter {
        target: None,
        action: None,
        since_ms: None,
    };
    if args.first().is_some_and(|word| word == "--verify") {
        return verify_command(&args[1..]);
    }
    let mut json = false;
    let mut words = args.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--json" => json = true,
            "--target" => filter.target = Some(words.next().ok_or_else(usage)?.clone()),
            "--action" => filter.action = Some(words.next().ok_or_else(usage)?.clone()),
            "--since" => {
                filter.since_ms = Some(
                    words
                        .next()
                        .and_then(|text| text.parse().ok())
                        .ok_or_else(usage)?,
                )
            }
            _ => return Err(usage()),
        }
    }
    Store::validate_default_selection().map_err(|error| error.to_string())?;
    let store = Store {
        root: Store::default_root(),
    };
    let (entries, unreadable) = audit::read(&store, &filter).map_err(|error| error.to_string())?;
    if crate::commands::output::enveloped() {
        println!(
            "{}",
            serde_json::json!({"schema_version": audit::SCHEMA, "entries": entries, "unreadable": unreadable})
        );
        return Ok(ExitCode::SUCCESS);
    }
    if !json {
        println!("seq\tat_ms\taction\ttarget\tpeer_uid\tpeer_pid\tsession\tresult\toperation");
    }
    let text = |value: Option<String>| value.unwrap_or_else(|| "-".to_owned());
    for entry in entries {
        if json {
            let mut value = serde_json::to_value(&entry).map_err(|error| error.to_string())?;
            value["schema_version"] = serde_json::json!(audit::SCHEMA);
            println!("{value}");
        } else {
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                entry.seq,
                entry.at_ms,
                entry.action,
                text(entry.target),
                text(entry.peer_uid.map(|uid| uid.to_string())),
                text(entry.peer_pid.map(|pid| pid.to_string())),
                text(entry.session),
                entry.result,
                text(entry.operation)
            );
        }
    }
    if unreadable > 0 {
        eprintln!(
            "job: {}: {unreadable}",
            super::message(
                "audit lines that could not be read, such as a line cut short by a crash"
            )
        );
    }
    Ok(ExitCode::SUCCESS)
}

pub fn replay_note(job: &crate::model::Job) {
    let automatic = job
        .durability
        .idempotency_key
        .as_deref()
        .is_some_and(|key| key.starts_with(crate::client::AUTOMATIC_KEY));
    if job.durability.replayed && !automatic {
        eprintln!(
            "job: {}: {}",
            super::message("this idempotency key was already recorded; no new Job was added"),
            job.id
        );
    }
}
