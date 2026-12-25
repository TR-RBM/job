# Reliability

This page says what job guarantees when the service, a supervisor or the client connection fails, and where the guarantees end.

## What survives a crash of the service

A submission the service answered is on disk before the answer is sent. After a crash and restart the Job is there with its ID, its command and its environment, and runs if it had not run.

These sync calls stand between a submission and its answer, and each is needed:

| Call | What it makes durable |
|---|---|
| `fdatasync` of `audit/current.jsonl` | the intent line, before anything changes |
| `fsync` of a new environment in `blobs/` and of `blobs/` | the environment that runs and the environment as submitted; an environment already stored for the same owner is not written again, unless its file turns out damaged or missing |
| `fsync` of the stage directory | the Job's directory for its output and its private files |
| `fsync` of `jobs/`, after the stage directory was renamed to `jobs/ID` | the directory's name |
| `fsync` of the state log's active segment | the Job's record; from here on it survives a crash |

The state log writes the records of every change that waits at the same moment as one group with one sync, so that last call is shared. The count of sync calls an action spent, in the audit journal, counts the calls of this service on files and directories, and the state log's group sync once when the action waited for it, whole, whatever else the group held; it leaves out the syncs of a new environment. A submission whose environment is already stored spends four. The service keeps the next ID in memory: it takes the largest of the counter kept in the state log, the highest Job directory and the highest removed ID once when it starts, and a submission takes the next one and appends the counter to the log without waiting for a sync, which the submission's own record then covers. So no ID that was answered or recorded is used again, also after a crash. An ID that was reserved for a submission that was never recorded can be. After a loss of power the counter can lie below a Job directory that was synced; the service then starts anyway, takes the next free ID above every Job and removed ID, and says so in its log. `job state validate` still reports such a counter, since an offline check repairs nothing.

A submission whose answer never arrived may or may not be recorded. `job submit`, `job run` and `job create` ask again by themselves with the same idempotency key, and end with exit status 76 when that does not settle it; repeat the command with the key the message names and you get the recorded Job or a new one, never two. See [a service that ends while you ask](#a-service-that-ends-while-you-ask).

Running Jobs keep running. Each has its own supervisor process, which the service finds again by pid, start time and boot identity.

## A clean stop and the next start

`SIGTERM` or `SIGINT` stops the service without ending any Job: it stops accepting, answers within 5 seconds every request it has read, flushes the audit and event journals, writes the index of unfinished Jobs into the snapshot of its state log (`log/snap-….json`), with the IDs of the Jobs that have not ended and of every Job whose record could not be saved during the run, and exits with 0. It takes the service's own lock for that last step, so no record changes after the list was taken. A request still unanswered after 5 seconds ends without an answer, as after a crash; a client that waits asks the next start again.

The next start reads only the records that index names, answers, and then reads the records of ended Jobs in the background; a record among them that has not ended is adopted and, if it waits, started. Before it changes anything it writes an entry after the snapshot and syncs the log, so a crash after that point leaves an index that is no longer the last thing in the log, and the start after it reads every record. The index is trusted only when the audit and event journals and `next-id` are as the clean stop left them, which is what any other service writing to the state between the two starts changes; then every record is read. The start line says which way it went.

A start that reads every record reads them one at a time and keeps only the Jobs that have not ended, so the memory it needs does not grow with the number of ended Jobs; `job state validate` reads them the same way. A record of an unfinished Job is always held whole in the state log, so only the archived record of an ended attempt can be unreadable. Such a record stops no start, after a crash either: the service names the Job in its log, leaves it out wherever it reads it, lists it under the unreadable records of `job host`, and never trims its output. `job state validate` reads every archived record and fails, naming the Jobs, when one cannot be read.

## A damaged file in the state directory

Beside the state log and the archive the state directory holds many small files: the stored environments, the Queues, the presets, the ledgers and the receipts of cancellations and removals. One that is cut off, damaged or cannot be read does not keep the service from starting, apart from those named at the end of this section. The service sets it aside, names it in its log with the old path, the new path and what its loss means, and starts. It never deletes such a file.

| File | Where it goes | What the service does without it |
|---|---|---|
| an environment in `blobs/` | `blobs/damaged-blob-….env` | only the Jobs that need it are affected, see below |
| `store.secret` | `damaged-store.secret` beside it | makes a new one; the environments stored under the old one stay usable as long as the old one is whole and lies there |
| `scheduling.json`, `pressure.json` | `damaged/` | begins with an empty one |
| a file in `cancellations/`, `resource-updates/`, `removals/` or `links/` | `damaged/` | keeps the others; the log says when the operation may still have been open, and nothing is repeated or rolled back |
| `objects.json` (Queues and Groups) | `damaged/` | takes the copy `objects.json.good`; without one, the root Group and the default Queue without settings, and `recovered-<ID>`, paused and closed, for each other Queue in which a Job waits or runs |
| `presets.json`, `integrations.json` | `damaged/` | takes the copy `….good`; without one, begins empty, with the presets that the records of Jobs hold |
| the `result.json` of a Job the start reads | `damaged/` | goes by the record, by `exit.json` or by the living supervisor |
| `history.jsonl` | `damaged/` | keeps the lines that can be read |

`damaged/` is a directory in the state directory that only the service user can enter. A file in it is named after its old path, with `-` for `/`, and the time in milliseconds. A copy can lack the last change. How to put a file back is in [migration](migration.md).

A Job whose environment is gone is never started with another one. It ends with a start error that names the damage and `job retry ID --current-env`, which runs it with the environment of the caller. The service also finds this out while it runs. When a new submission brings the same environment, the service writes it anew, and every Job that still waits for it can use it again. An environment that is whole again at a start, because the disk could be read again, gets its name back.

## When the disk is full

The service holds 192 MiB of the state directory's file system for this case, in the directory `reserve` (at most a twentieth of a small file system), and the next segment of its log in `log/spare`. When the disk is full it uses them, so that it goes on, records how the running Jobs end and carries out `job cancel`. As soon as less than the reserve is free beside it, it takes no new Job and starts none; once it had to use a part, until twice as much is free: `job submit` is refused with the figures, and a queued Job stays queued and names the reason. Then the queued Jobs start by themselves. Do not remove them; the service makes them again while there is space. On btrfs `reserve` is a subvolume of its own, so that snapshots of the file system do not hold its space.

This has limits:

- The space is enough for the Jobs that already run in all but extreme cases. When all of it is used and the disk is still full, the service waits and answers no request until there is space.
- A stop of the service, by `job service stop` or a signal, does not wait for space. When the last state cannot be written, the next start reads the log as after a crash.
- A service that is started while nothing is free and nothing is left of the reserve ends with an error. Your service manager starts it again, and it runs once there is space.
- Under the system service a supervisor cannot use the reserve. Its result waits as described under [exit status](#exit-status).
- The reserve is tested on btrfs and tmpfs. On a file system such as ZFS, which writes changed data to a new place and gives no space in advance, it may not help, nor on a btrfs that has no space for metadata.

A file that could not be written, on a full disk for example, leaves nothing behind that blocks the next attempt: once there is space again, the same submission is accepted without a restart of the service.

Running out of open files or of memory, or an interrupted call, says nothing about the file. Nothing is set aside then, and the start ends with an error, as it does for damage in the state log, in the archive, in `schema.json`, in `removals/pending.json`, in the current file of a journal, in the queue files of earlier versions and in the configuration. `job state validate` stays strict and fails for every damaged file named here.

## No command runs unrecorded

The service writes the Job record as `Starting`, starts a supervisor, writes the supervisor's identity into the Job record, and only then tells the supervisor to go. The `Starting` record is written with an `fsync` of the file; the identity record with an `fsync` of the file and one of the Job's directory, which covers both, before the supervisor is told to go. If the service dies before that, the supervisor exits without starting the command. After a restart such a Job is queued again, keeps its place and its waiting credit, and runs once.

## Start time

Under the system service a supervisor runs as a uid of its own and writes its files (`started.json`, `confirmed.json`, `exit.json`, `result.json`, the output) into `jobs/ID/run/`, readable and writable by the group of the service's user and by no one else, beside the record that only the service can read; a supervisor started before that change wrote them into `jobs/ID/`, where the service still reads them.

`admitted_ms` in the record is when the service admitted the Job. `started_ms` is when its command started: the time the supervisor wrote into `started.json` just before it ran the command. It has one value for the life of the record. The service reads it from that file, at the latest a quarter of a second after the start, and until then the field is absent; a Job whose command never started never has one. Run time, active time, suspended time and the limit of `--time` count from `started_ms`. The waiting time in the event journal and in `job queue show` ends at `admitted_ms`, and so does the time a Job is counted as occupying its reservation. In a burst of starts the two differ by the time the Job waited for its turn to be started; `job status` shows such a Job as queued, waiting for `its turn to start`.

## Exit status

The supervisor writes the exit status the moment the command ends, before it cleans up, and the full result after it. If the supervisor is killed in between, the Job still ends with its real exit status and a note that cleanup did not complete: leftover processes, usage and the end of the output were not recorded.

If the result cannot be written, because the disk is full or for any other reason, the supervisor keeps it and tries again after 0.5 s, 1 s, 2 s and so on up to 30 s, until it is written or the directory of the Job is gone. A state directory that you copy to a larger disk meanwhile gets the result too, if it has the old path afterwards. Each time it writes the exit status first if that is still missing. So the outcome is not lost while the supervisor lives, also across a restart of the service, and once there is space again the Job ends after at most the current pause.

Until then:

- `job status` shows the Job as running, or that its command has ended and its recording is being finished. `job wait` and Jobs that start after it go on waiting.
- The Job keeps its place, its reservation and its devices.
- The reason is in `jobs/ID/shim.err` in the state directory. The record of the ended Job then holds `held_ms`, how long its result waited.
- A stop that the service orders after the command has ended is taken back when the Job ends, so a success stays a success: for its time limit, its deadline or a floor of the host, at a shutdown of the machine, because the `--bound-to` Job has ended, or to make room for a more important Job. A cancellation that you ask for stays, also after such a stop, and the Job is not started again.
- Under the legacy profile the next Job can be stopped for memory as soon as no process of this one is left.

`job cancel` does not end this waiting. To give up the result, for example because the state directory never becomes writable again, end the supervisor yourself: its process ID is `shim_pid` in `job status ID --json`. The Job then ends with the exit status, if that could be written, and is lost otherwise.

## What lost means

`lost` means one thing: the supervisor confirmed the launch, then ended, and neither a result nor an exit status was found. The command may have run partly or completely. A reboot of the host while a Job runs ends that way, and so can a reboot or a killed supervisor while the result waits to be written. A full disk alone does not: the supervisor keeps the result. job does not rerun lost work; `job retry ID --allow-lost` is your decision.

A Job that never started is not lost. It is queued again, or ends with a start error that says it never started. A damaged result file makes no Job lost as long as its exit status or its supervisor is there. Neither does a moment in which the service cannot read these files because it has no free file descriptor or no memory: it leaves the Job as it is, says so once in its log and looks again.

## A service that ends while you ask

A connection the service closes without an answer means it did not act on the request, except after a crash: the service answers every request it has read before it ends on purpose, and a service started on demand that ends when idle drains its backlog first, giving each connection 2 seconds to send its request. Only a crash between reading a request and answering it leaves the client unable to tell.

So the client gives every `submit`, `run` and `create` that names no key an automatic idempotency key, `auto:` and 32 hexadecimal digits, under a service manager as well as on demand. A repeated submission returns the Job the first one recorded, never a second. What the client does when a connection ends without an answer depends on what the kernel says about the request:

| The request | `submit`, `run`, `create` | Reads | Other changes |
|---|---|---|---|
| was read and not answered | asked again with the same key for up to 15 s, until three were read and not answered | asked again, at most five times | not repeated; 125, and the message says that it may have been carried out |
| was surely not read, the connection was closed | asked again, at most five times | asked again, at most five times | not repeated; 125 |
| found no service | 125 at once | an error at once | 125 at once |

When `service.json` names a service that crashed, a submission that was not read or found no service is instead tried again for up to 5 s, because a service manager usually starts the service again.

When the service starts on demand (level 1), the client starts it itself instead of waiting, with at most five attempts.

If a submission that was read gets no answer in that time, or the service refuses the repeated request, the command ends with exit status 76 and outcome `unknown`, and its message names the key. The Job may be recorded and run: do not submit it again as it is, but repeat the command with `--idempotency-key` and that key, within 5 minutes of the message. 125 from `submit` and `create`, and from `run` before its Job exists, means that the submission was refused or surely not carried out. If a command that repeats a key ends with 125, only the repetition was refused. See [a submission without an answer](cli-execution.md#a-submission-without-an-answer).

The service forgets an automatic key 10 minutes after it recorded it; the client sends one for at most 5 minutes. The key stays in the record of the Job. The note that a key was already recorded is not printed for it.

This does not cover `job run --elevated`, whose request carries no key, and an `ssh` connection of `--on` that breaks after the other host has answered. Other users of a system service cannot see that it crashed, so their commands do not wait for it.

## A service that does not answer

A service that accepts a connection and never answers keeps a client waiting as long as it takes, unless `JOB_ANSWER_WITHIN` names a duration such as `5s`. Then a client waits at most that long for each answer, counted from the moment it is connected, and for a `job wait` that long beyond the time it waits for. Past it a submission whose bytes were sent ends with 76 and its key, as a lost answer does; a request that could not be sent whole ends with 125 and nothing changed; a request that only reads ends with 125 and says that nothing changed; any other request ends with 125 and says it may have been carried out; none of them is asked again. Commands that wait for a Job (`job wait`, `job run` while its Job runs, output that follows a Job) ask again as after a lost connection and end with 75 when the service stayed unavailable for 60 seconds. A value that is not a duration above 0 is refused by every command before anything is sent. The connect itself is not bounded for commands. `job doctor` connects and waits at most 15 s for the service's report. A desktop does not set the variable for its whole session; its programs set a limit per call through the Rust client.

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

The key is 1 to 128 characters of `A-Z a-z 0-9 . _ : -`. The same key with the same command, directory, Queue and options returns the Job already recorded; `submit` prints its ID and says on standard error that nothing was added, `run` waits for it, and `--json` shows `"replayed": true`. The same key with a different specification is refused. Removing the Job record with `job remove ID` frees the key. While the record of the Job a key belongs to cannot be read, a submission with that key is refused, because the service cannot tell whether it would be the second.

A submission without a key gets an automatic one that begins with `auto:`. The service forgets every key with that beginning 10 minutes after it recorded it, also one you typed; name your own keys differently.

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

Every string a client supplies is bounded: `session` at 128 bytes, `target` at 256, `params` at 4 KiB, and the whole line at 8 KiB. When `params` would pass 4 KiB because the submitting environment has many variables, the names are kept in their order while they fit and `params.env.more` counts the names left out; if that is not enough, `params` holds only `truncated`, `bytes` and the first part of the text as `prefix`. Either way the record has `truncated`.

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
