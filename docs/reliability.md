# Reliability

This page says what job guarantees when the service, a supervisor or the client connection fails, and where the guarantees end.

## What survives a crash of the service

A submission the service answered is on disk before the answer is sent. After a crash and restart the Job is there with its ID, its command and its environment, and runs if it had not run.

These sync calls stand between a submission and its answer, and each is needed:

| Call | What it makes durable |
|---|---|
| `fdatasync` of `audit/current.jsonl` | the intent line, before anything changes |
| `fsync` of a new environment in `blobs/` and of `blobs/` | the environment that runs and the environment as submitted; an environment already stored for the same owner is not written again |
| `fsync` of the stage directory | the Job's directory for its output and its private files |
| `fsync` of `jobs/`, after the stage directory was renamed to `jobs/ID` | the directory's name |
| `fsync` of the state log's active segment | the Job's record; from here on it survives a crash |

The state log writes the records of every change that waits at the same moment as one group with one sync, so that last call is shared. The count of sync calls an action spent, in the audit journal, counts the calls of this service on files and directories, and the state log's group sync once when the action waited for it, whole, whatever else the group held; it leaves out the syncs of a new environment. A submission whose environment is already stored spends four. The service keeps the next ID in memory: it takes the largest of the counter kept in the state log, the highest Job directory and the highest removed ID once when it starts, and a submission takes the next one and appends the counter to the log without waiting for a sync, which the submission's own record then covers. So no ID that was answered or recorded is used again, also after a crash. An ID that was reserved for a submission that was never recorded can be. After a loss of power the counter can lie below a Job directory that was synced; the service then starts anyway, takes the next free ID above every Job and removed ID, and says so in its log. `job state validate` still reports such a counter, since an offline check repairs nothing.

A submission whose answer never arrived may or may not be recorded. Repeat it with the same idempotency key (below) and you get the recorded Job or a new one, never two.

Running Jobs keep running. Each has its own supervisor process, which the service finds again by pid, start time and boot identity.

## A clean stop and the next start

`SIGTERM` or `SIGINT` stops the service without ending any Job: it stops accepting, answers within 5 seconds every request it has read, flushes the audit and event journals, writes the index of unfinished Jobs into the snapshot of its state log (`log/snap-….json`), with the IDs of the Jobs that have not ended and of every Job whose record could not be saved during the run, and exits with 0. It takes the service's own lock for that last step, so no record changes after the list was taken. A request still unanswered after 5 seconds ends without an answer, as after a crash; a client that waits asks the next start again.

The next start reads only the records that index names, answers, and then reads the records of ended Jobs in the background; a record among them that has not ended is adopted and, if it waits, started. Before it changes anything it writes an entry after the snapshot and syncs the log, so a crash after that point leaves an index that is no longer the last thing in the log, and the start after it reads every record. The index is trusted only when the audit and event journals and `next-id` are as the clean stop left them, which is what any other service writing to the state between the two starts changes; then every record is read. The start line says which way it went.

A start that reads every record reads them one at a time and keeps only the Jobs that have not ended, so the memory it needs does not grow with the number of ended Jobs; `job state validate` reads them the same way. A record of an unfinished Job is always held whole in the state log, so only the archived record of an ended attempt can be unreadable. Such a record stops no start, after a crash either: the service names the Job in its log, leaves it out wherever it reads it, lists it under the unreadable records of `job host`, and never trims its output. `job state validate` reads every archived record and fails, naming the Jobs, when one cannot be read.

## No command runs unrecorded

The service writes the Job record as `Starting`, starts a supervisor, writes the supervisor's identity into the Job record, and only then tells the supervisor to go. The `Starting` record is written with an `fsync` of the file; the identity record with an `fsync` of the file and one of the Job's directory, which covers both, before the supervisor is told to go. If the service dies before that, the supervisor exits without starting the command. After a restart such a Job is queued again, keeps its place and its waiting credit, and runs once.

## Start time

Under the system service a supervisor runs as a uid of its own and writes its files (`started.json`, `confirmed.json`, `exit.json`, `result.json`, the output) into `jobs/ID/run/`, readable and writable by the group of the service's user and by no one else, beside the record that only the service can read; a supervisor started before that change wrote them into `jobs/ID/`, where the service still reads them.

`admitted_ms` in the record is when the service admitted the Job. `started_ms` is when its command started: the time the supervisor wrote into `started.json` just before it ran the command. It has one value for the life of the record. The service reads it from that file, at the latest a quarter of a second after the start, and until then the field is absent; a Job whose command never started never has one. Run time, active time, suspended time and the limit of `--time` count from `started_ms`. The waiting time in the event journal and in `job queue show` ends at `admitted_ms`, and so does the time a Job is counted as occupying its reservation. In a burst of starts the two differ by the time the Job waited for its turn to be started; `job status` shows such a Job as queued, waiting for `its turn to start`.

## Exit status

The supervisor writes the exit status the moment the command ends, before it cleans up. If the supervisor is killed during cleanup, or cannot write the full result, the Job still ends with its real exit status and a note that cleanup did not complete: leftover processes, usage and the end of the output were not recorded.

## What lost means

`lost` means one thing: the supervisor confirmed the launch, then ended, and neither a result nor an exit status was found. The command may have run partly or completely. A reboot of the host while a Job runs ends that way. job does not rerun lost work; `job retry ID --allow-lost` is your decision.

A Job that never started is not lost. It is queued again, or ends with a start error that says it never started.

## A service that ends while you ask

A connection the service closes without an answer means it did not act on the request, except after a crash: the service answers every request it has read before it ends on purpose, and a service started on demand that ends when idle drains its backlog first, giving each connection 2 seconds to send its request. Only a crash between reading a request and answering it leaves the client unable to tell.

So when the service starts on demand (level 1), the client gives every `submit`, `run` and `create` that names no key an automatic idempotency key, `auto:` and 32 hexadecimal digits, and repeats a request whose connection ended without an answer, at most five times, when the request only reads or carries a key. A repeated submission returns the Job the first one recorded, never a second. Any other request that changes something is not repeated: the client says that the service ended before it answered and that the request may have been carried out. An automatic key is shown in the record like any other and freed by `job remove`; the note that a key was already recorded is not printed for it.

## What job does not promise

No exactly-once effects. A command can send mail, write a file or call a service before a failure is seen, and a retry does it again. Make the command safe to repeat, or check before retrying.

No protection against losing power between a rename and the directory's fsync on a file system that does not order metadata. job fsyncs the file and the directory; what the disk does after that is outside it.

The estimator's history file is appended without fsync. It holds samples for estimates, not outcomes; a lost last line costs one sample.

The lifecycle event of an ended Job is written when the Job's record has been synced and is itself synced right after the request that ended the Job has been answered, or after the tick that found it ended. A loss of power in between leaves the record, which is what counts, and no event.

The reason a Job waits (`waited_for`) is kept in memory and written with the record only when the record is written for another cause. The service computes it again when it starts.

## Many Jobs at once

Recursive cancellation of eight or more waiting Jobs writes every new record beside the old one as `job.cancelling`, syncs each of those files, renames each into place and syncs each Job directory, sixty-four at a time; nothing else on the file system is synced. The cancellation operation is recorded before and marked complete after, when every record and every `cancelled` event is on disk. A crash in between leaves each record whole, cancelled or not; when the service starts it removes leftover `job.cancelling` files, finishes the operation and writes the `cancelled` event of every member that has none. If a batch cannot be written the Jobs stay as they were, the operation's answer and `persistence_error` or its results say why, and the service tries again after 0.5 s, 1 s, 2 s and so on up to 30 s, or at once when the same cancellation is asked for again; `job host` counts such operations as `cancellations_failing`. Recursive removal syncs `jobs/` once after all selected Job directories were moved away, under its removal journal as before. Every removal, of one Job, of a set or of a Queue, then removes the output templates of the removed Jobs and syncs each template directory it removed a file from once, all of them at once; before, it synced a template directory once per removed attempt, so removing a thousand Jobs of one command made a thousand and thirteen sync calls. The journal is removed only after those syncs. A crash before that leaves the journal, and the next start finishes the removal from it and syncs every template directory the removal names, since it cannot tell which removals of files reached the disk.

## Idempotency keys

    job submit --idempotency-key nightly-2026-10-05 -- make release
    job run --idempotency-key deploy:42 -- ./deploy
    job create --idempotency-key batch.7 -- ./prepare

The key is 1 to 128 characters of `A-Z a-z 0-9 . _ : -`. The same key with the same command, directory, Queue and options returns the Job already recorded; `submit` prints its ID and says on standard error that nothing was added, `run` waits for it, and `--json` shows `"replayed": true`. The same key with a different specification is refused. Removing the Job record with `job remove ID` frees the key.

What is compared is a digest of what you asked for, version 2, stored in the record as `spec_digest` with `spec_digest_version`:

- the command as the service receives it, argument by argument (`--shell` is part of it, because the client turns it into the command);
- the working directory and the Queue;
- whether the Job was asked for held (`create`) or to run (`submit`, `run`);
- whether `--pty` was given, not the size of the terminal;
- every option you gave, by its name in the record and its value. An option you did not give is left out, so a later version of job that has more options computes the same digest for the same request.

Not compared: the terminal size, the session label, the values of the environment, and the user and password inside a proxy address. The first submission's environment is the one that runs.

`job edit ID` on a held or queued Job that has a key computes the digest again from the edited specification. The key keeps naming that Job: a repeat with the edited specification returns it, a repeat with the original one is refused. After an edit a held Job matches `create` and a queued one matches `submit` and `run`. A retry keeps the key and the digest the Job had.

A record written before digest version 2 is compared the old way, over the whole set of declarations including the terminal size, until the Job is edited or removed.

A file left in `idempotency/` by an interrupted write, named `<hash>.tmp<pid>`, is ignored by the service, removed when the service starts, and listed by `job state validate` as `leftover_temporary_files`. It never stops a removal or a submission.

## The audit journal

Every request that changes something leaves two lines in `audit/current.jsonl` below the state directory: an intent line (`"phase": "begin"`) fsynced before anything changes, and a result line (`"phase": "end"`, same `seq`) written before the client is answered and synced right after the answer has been sent. Requests that arrive together share one sync of their intent lines. `job audit` shows the pair as one record. An intent without a result, which is what a crash between the change and its result line leaves, or a loss of power before the result line was synced, is shown with the result `outcome unknown`: the change may or may not have happened, and the Job or object record says which.

If the intent line cannot be written, the request is refused and nothing changes: a service that cannot record does not change state. Reads, the supervisors' own messages and `attach` are never held back by the journal.

    job audit
    job audit --target 42
    job audit --action cancel --since 1791230000000 --json

A record has `seq`, `at_ms`, `action`, `target`, `peer_uid`, `peer_pid`, `session`, `params`, `result` and `operation`, and `truncated` when something was cut. `peer_uid` and `peer_pid` come from the socket, not from the request. `--json` prints one object per line with `schema_version`.

What is kept out of the journal:

- The arguments of a command. They often carry secrets (a token after `--header`, a password in a connection string), so `params.spec.argv` holds the program name, the number of arguments and the SHA-256 of the whole argument list as a JSON array, which is enough to tell whether two submissions ran the same command.
- The values of the environment; only the names are kept.
- User and password in any address of the form `scheme://user:password@host`, wherever it occurs inside a string, in `params`, `session`, `target` and an error text.

Every string a client supplies is bounded: `session` at 128 bytes, `target` at 256, `params` at 4 KiB, and the whole line at 8 KiB.

Actions: `submit`, `create`, `edit`, `release`, `retry`, `move`, `cancel`, `remove`, `signal`, `suspend`, `continue`, `reprioritize`, `update`, `update-abandon`, `config-reload`, `object-create`, `object-set`, `object-unset`, `object-rename`, `object-move`, `object-pause`, `object-resume`, `object-close`, `object-open`, `object-remove`, `queue-add`, `queue-set`, `queue-remove`, `queue-clear`, and `audit-rotation`. Previews (`--dry-run`) are not recorded.

Four more actions record what did not change anything. `attach` says who asked to attach to which Job; what is typed in the terminal is not recorded, and neither is the connection to the terminal itself. `connection-refused` records a peer the service turned away, with its user ID, process ID and the reason. `unreadable-request` records a request that is not readable, with its length and its first 64 bytes in hexadecimal. `unknown-request` records a request by a name this service does not know. The last three together are limited to 30 records a minute; the first one over the limit writes `audit-suppressed` with `"state": "started"`, and the next record after the minute writes `audit-suppressed` with the number left out.

The journal rotates at 8 MiB to `audit/<first seq>.jsonl` and keeps eight files, the current one included. `keep_files = 0` keeps every file, so rotation deletes nothing; the journal then grows by `rotate_bytes` per file without end, and making room is left to whoever reads it off the machine. The first record of a new file is `audit-rotation` and names the files and sequence numbers that were dropped. In the configuration file:

    [audit]
    keep_files = 8
    rotate_bytes = 8388608
    heartbeat_s = 0

`heartbeat_s` above 0 (at least 10) writes an `audit-heartbeat` record whenever nothing was written for that many seconds, so the newest record is never older than that while the service runs. An older newest record found by a witness means that the service stopped or that the end of the journal was cut away. Each heartbeat is a few hundred bytes: at 300 seconds an idle service writes about 288 a day. The default 0 writes none.

A line cut short by a crash or by a failed write is skipped by the reader wherever it stands in a file, and the reader says how many lines it could not read. After a failed write the service ends the fragment with a newline before the next record, so the next record is whole. Cancellations, removals, resource updates and reprioritizations also carry the actor in their own records.

With a private socket every client runs as the service user, so `peer_uid` is that user and `peer_pid` tells clients apart. With a socket group, `peer_uid` is the user ID of the member who made the request. The journal is a file in the private state directory: `job audit` reads it directly and works only for the service user.

## Protocol versions

The client sends the range of request protocols it speaks with every request; the service answers a request outside its own range, or a changing request without a version, with the range and version it speaks. The client then prints both and exits 125. The service reads this from the envelope alone, before it reads the request inside, so a newer client whose request this service cannot read still gets the range. A request inside the range by a name the service does not know is answered with `this service does not know request NAME` and the range and version the service speaks. A request the service can read but that carries a field it does not know, set to anything but an empty value, is refused with `this service does not know the field PATH of request NAME and would ignore it` and the same range and version, so that a restriction a newer client asks for is never dropped in silence; an unknown field left empty (null, false, 0, an empty text, list or table) is accepted, because ignoring it changes nothing. Restart the service from the release the client comes from. Supervisors of an older service may still report their end, and `Ping` and `Host` are answered without a version.

## Two services, one socket directory

A service takes a lock on `job.lock` in its runtime directory before it touches the socket there, holds it while it runs, and writes its state directory into the file. A second service pointed at the same runtime directory with another state directory stops with a message naming the first one's state directory, and the first stays reachable. The lock on `daemon.lock` in the state directory still keeps two services off one state.

`job doctor` reads who holds `daemon.lock` from `/proc/locks`. It never takes the lock, so it cannot make a starting service fail.

## Supervisors whose state is unknown

If the service cannot tell whether a supervisor is alive, it leaves the Job as it is and looks again a quarter of a second later. Only a supervisor that is certainly gone, with no `started.json`, puts a Job back in the Queue.

## Output budget

The output budget only removes the output of Jobs whose record says they ended. A Job directory whose record cannot be read is counted in the total with everything recorded in it, is never trimmed, and is named once in the service's log and in `job host` (`unreadable_records` in `job host --json`). After a start this holds for the newest ended Jobs and for every Job with recorded output; `job state validate` reads the records of all.

The service keeps the total in memory, per Job, and does not read the state directory to decide: it measures a Job's recordings when the Job ends, takes a removed Job off the sum, measures each Job again before it trims it, and measures the recordings of the running Jobs at most once a second. Every Job directory is measured once after each start, in the background after readiness; until that is done an end does not trim, and the trim follows when it is. Outside its lock the service also lists `jobs/` at the first end after a start and at an end ten seconds or more after the previous listing, and measures what it finds that it does not know, a directory put there by hand, a record that could not be read before or a directory that went away, and the Jobs that have not ended. A file changed by hand in the directory of a Job the service has recorded is counted as it was until that Job is measured again or the service starts again.
