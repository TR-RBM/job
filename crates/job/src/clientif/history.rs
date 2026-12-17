use serde_json::json;

use crate::auth::Sessions;
use crate::daemon::Shared;
use crate::daemon::client_service::{self, Found};
use crate::process_record::{self, Absent};

use super::args::{self, Args};
use super::message;
use super::record::missing;

const OP: &str = "history";

pub fn answer(shared: &Shared, args: &Args) -> Result<String, String> {
    let id = args::needed(args, OP, "id")?;
    let attempt = args::number(args, OP, "attempt")?;
    let position = args::number(args, OP, "position")?.unwrap_or(0);
    if position > 0 && attempt.is_none() {
        return Err(message(
            "history takes `position` only together with `attempt`, the attempt of the answer that gave it",
        ));
    }
    let (current, active) = match client_service::found(shared, id) {
        Found::Missing => return Ok(missing("job")),
        Found::Unreadable => return Ok(missing("record")),
        Found::Job(loaded) => (loaded.job.attempt, loaded.job.state.active()),
    };
    let store = shared.store();
    match process_record::piece(&store, id, attempt, position, super::output::PIECE) {
        Ok(piece) => Ok(json!({
            "attempt": piece.attempt,
            "active": active && piece.attempt == current,
            "position": piece.position,
            "more": piece.more,
            "entries": piece.entries,
        })
        .to_string()),
        Err(Absent::Job) => Ok(missing("job")),
        Err(Absent::Record) => Ok(missing("history")),
        Err(Absent::Position) => Err(message(
            "`position` in the arguments of history is not where an entry of this attempt begins",
        )),
        Err(Absent::Damaged) => Err(message(
            "the record of the processes holds an entry longer than one answer carries and cannot be read past it",
        )),
    }
}
