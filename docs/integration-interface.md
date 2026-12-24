# The integration interface

This document describes how an integration talks to a job service: a monitor, a scanner or a policy program that an administrator registered with job and gave rights on part of the tree of Queues and Groups. An integration and a stand-in service can be written from it together with `docs/client-interface.md`, to which it refers for everything the two share.

## Scope

In this version:

- a greeting that authenticates the integration and tells it its bindings, rights and limits;
- reading Jobs, Queues and Groups within the scope and rights of its bindings: a subscription, listings, one Job, the tree, the processes of a running Job;
- a heartbeat in both directions.

Never part of it:

- anything that grants, changes or widens a binding, its own included;
- submitting, editing, retrying, releasing or cancelling a Job;
- changing a Queue, Group, profile or configuration;
- the main socket's `command` and `native`, the audit journal, a terminal;
- any read outside the scope of the integration's bindings.

## Registering an integration

An administrator registers an integration through the main socket:

    job integration create scan --external --user jobscan \
        --credential-file /etc/job-scan/credential --owner jobscan
    job integration bind scan --scope group:development --read lifecycle,spec

The `job` command draws a credential of 256 bits from the kernel's random source, writes it as 64 lowercase hexadecimal digits and a line feed to the file, with the owner given by `--owner` (only root can give a file to another user) and the mode given by `--mode`, 400 unless named, and sends the service only its SHA-256. The credential itself never passes through the main socket. `job integration credential scan --rotate --credential-file PATH` replaces it the same way.

A binding joins the integration to one scope, a Queue (`queue:PATH`), a Group (`group:PATH`) or the whole tree (`root`), with rights named one by one. The rights of this version are:

| Right | Grants, for the Jobs in scope |
|---|---|
| `read:lifecycle` | IDs, states, Queues, times, exit status and stop kind; the Queues and Groups in scope |
| `read:spec` | the command, labels, session, the submitting user, priority, reservation and network; the full record of a Job |
| `read:metrics` | usage, the cgroup and what the kernel confirmed; live figures |
| `read:processes` | the processes of a running Job |

`--preset observer` stands for `read:lifecycle` and `read:metrics`. A binding is never edited: another scope or other rights is another binding, and `job integration unbind` removes one. A right is read from the bindings at every request, so a new binding takes effect on connections that are open, and an unbind on the next request.

`job integration disable` closes every connection of the integration and refuses new ones until `enable`. `job integration remove` removes an integration that has no bindings. A Queue or Group that is the scope of a binding cannot be removed.

The service refuses to register an external integration on a kernel without `SO_PEERPIDFD` (Linux 6.5), and while it runs at level 1, where it ends when idle. `job host` lists the registered integrations and whether each is connected; `job doctor` checks what they need.

## Finding the socket

An integration connects to `integrations.sock` in the directory of the main socket (`docs/client-interface.md`, Finding the socket). The socket exists only while at least one external integration is registered. It is open to every user; the service admits a peer by its credentials. An integration that runs as another user than the service can reach the socket only when the directory lets that user pass, which the runtime directory of the system service does and that of a user service does not; `job doctor` says so.

## Framing, times, absent values, errors

As in `docs/client-interface.md`: Framing, Times, durations and sizes, Values that are absent, Enumerated values and sources, Errors. Requests carry `id`, `op` and `args`; answers carry `re` and one of `ok` and `error`; pushed lines carry `push`. Answers on one connection come in the order of the requests, with one exception: on the connection with the role `guard`, a `decide` that arrives while other requests wait is served before them.

## The greeting

The integration sends, within ten seconds of connecting:

```json
{"hello":{"versions":{"min":1,"max":1},"client":"job-scan 0.1.0","integration":{"name":"scan","credential":"<64 hexadecimal digits>"}}}
```

| Field | Type | Meaning |
|---|---|---|
| `versions` | object | the range of versions the integration speaks; this service speaks 1 |
| `client` | string, optional | name and version, at most 128 bytes, for the service's log |
| `integration.name` | string | the registered name |
| `integration.credential` | string | the contents of the credential file without the line feed |
| `role` | `"guard"`, optional | asks for the one connection of the integration that carries guard requests and may answer them with `decide` |

The service admits the connection when the integration exists and is enabled, the connecting process runs as the Unix user of the registration, and the credential's SHA-256 is the stored one, compared in constant time. Otherwise it sends one line, `{"error":{"message":"not admitted"}}`, which does not say which of these failed, and closes the connection. Refusals are written to the service's log at a bounded rate.

An integration may hold up to `limits.connections` connections at once, of which one may have the role `guard`.

The service answers:

```json
{"hello":{"version":1,"versions":{"min":1,"max":1},"job_version":"…","capabilities":["alive","subscribe","jobs","job","tree","processes","decide","open","files","environment","act"],"now_ms":1790000000000,"started_ms":1789990000000,"integration":{"id":3,"name":"scan","kind":"external","bounded_by_identity":true},"bindings":[{"id":"scan/1","scope":{"id":17,"kind":"group","path":"development"},"rights":["read:lifecycle","read:spec"]}],"peer":{"uid":991,"pid":4412,"pidfd_inode":3569596},"limits":{"line_bytes_in":4194304,"line_bytes_out":16777216,"connections":4,"heartbeat_ms":5000}}}
```

| Field | Type | Meaning |
|---|---|---|
| `capabilities` | array of strings | the requests this service answers on this connection |
| `integration.bounded_by_identity` | boolean | false when the integration runs as the service's user or may use the main socket: then its bindings guard against mistakes and restrict nothing, because the main socket gives complete control to everyone it admits |
| `bindings` | array | every binding of the integration with its stored rights; `scope.id` stays the same when the object is renamed or moved, `scope.path` is the path at this moment |
| `peer.pidfd_inode` | number or null | the inode of the pidfd the service holds for the connecting process; the service names the connection by it in its log |
| `role` | `"guard"` or absent | the role this connection was given |

The service holds a pidfd of the connecting process for as long as the connection lasts and ends the connection when that process has ended, even if another process still holds the socket.

## Heartbeat

When the service has sent nothing on a connection for `limits.heartbeat_ms`, it sends `{"push":"heartbeat","now_ms":…}`. An integration may send `{"id":N,"op":"alive"}` at any time and is answered `{"re":N,"ok":{}}`.

## Reading

Every read is checked when it is served against the bindings as they are at that moment.

### jobs

The arguments and the answer of the client interface's `jobs`, with these differences:

- The listing covers one subtree. `filter.subtree` names it; it must lie within the scope of a binding with `read:lifecycle`. When it is left out and the integration has exactly one such binding, the scope of that binding is taken; with several, the request is refused and names the remedy.
- `matching.ended_not_searched` and `reading` are not sent: they count Jobs of the whole host.
- `filter.labels`, `filter.session`, `filter.actor_uid` and `filter.text` need `read:spec`, and the orders `memory` and `cpu` need `read:metrics`, so that no answer tells what the rights do not show.
- Each row holds only the fields the rights for its Queue cover: with `read:lifecycle` `id`, `revision`, `attempt`, `state`, `queue`, `queue_id`, `submitted_ms`, `waiting_since_ms`, `admitted_ms`, `started_ms`, `finished_ms`, `suspended`, `wall_limit_ms`, `termination_deadline_ms`, `predicted_start_ms`, `waited_for`, `stop_kind`, `exit_code`, `signal`, `start_error` and `on`; `read:spec` adds `actor_uid`, `session`, `labels`, `argv`, `argv_truncated`, `priority`, `priority_source`, `reserved`, `memory_max`, `network` and `terminal`; `read:metrics` adds `usage`, `cgroup` and `confirmed`. A field not named here is not sent.

### job

The arguments of the client interface's `job`. A Job outside every scope with `read:lifecycle` is answered `{"missing":"job"}`, as one that never existed. The answer holds `seq`, `now_ms` and `row` as filtered for `jobs`; with `read:spec` also `job`, the full record, and `predicted_start_ms`; with `read:metrics` also `confirmed` and `live`.

### tree

No arguments. The nodes of the client interface's `tree` whose object lies within a scope with `read:lifecycle`. In a node's `use`, a limit's `count` and a budget's `reserved` are sent only when the object that set the limit lies within such a scope, since they count every Job below that object; a domain's `counters` only when that holds and the node's scope also grants `read:metrics`.

### processes

The arguments and answer of the client interface's `processes`, for a Job in a scope with `read:processes`; a Job out of scope is `{"missing":"job"}`.

### open

`{"id":N,"op":"open","args":{"job":812,"path":"src/main.c"}}` or `{"id":N,"op":"open","args":{"job":812,"program":true}}`, for a Job in a scope with `read:files`. The service opens the file itself, read-only, and passes the open descriptor with `SCM_RIGHTS` attached to the answer's first byte, so the integration reads what the service's user may read, whatever the integration's own user may.

- `path` is relative to the Job's working directory and is resolved beneath it with `openat2` and `RESOLVE_BENEATH`, `RESOLVE_NO_SYMLINKS` and `RESOLVE_NO_MAGICLINKS`: no `..`, no absolute path, no symbolic link on the way or at the end.
- `program: true` opens the program the Job's start will execute: its first argument looked up as the start looks it up, in the `PATH` of the Job's saved environment (the service's own when none was saved, `/bin:/usr/bin` when neither has one), a name with a slash taken relative to the working directory. Here links are followed, as execution follows them, and `path` in the answer is where they led.
- Only a regular file is opened. A Job that runs on another host is refused.

```json
{"re":4,"ok":{"job":812,"path":"/home/person/project/src/main.c","program":false,"size":2048,"inode":3412,"device":66306,"changed_ms":1790000000000}}
```

Every open is written to the audit journal as `integration-open` with the integration, the Job, the path, size and inode. The file can change after it was read; the service does not keep a copy, and nothing says the Job will read what the integration read.

### files

`{"id":N,"op":"files","args":{"job":812,"path":"src","limit":1000,"depth":16}}`, for a Job in a scope with `read:files`: names, types (`file`, `directory`, `link`, `other`), sizes and change times beneath the working directory, or beneath `path` within it, resolved as for `open`. Links are named and never followed. `limit` is 1000 unless given and at most 10000, `depth` 16 at most; the answer says `truncated` when the limit ended it, `beyond_depth` how many directories were not entered, and `unread` how many entries could not be read. Each listing is journalled as `integration-list`.

### environment

`{"id":N,"op":"environment","args":{"job":812}}`, for a Job in a scope with `read:environment`: `{"job":812,"saved":true,"variables":[{"name":"PATH","value":"…"}]}`, the environment saved with the Job when it was submitted, or `"saved":false` and no variables when none was saved and the Job starts with the service's own.

### subscribe

`{"id":N,"op":"subscribe","args":{"rows":{…}}}`, with `rows` as in `jobs`. `after` and `interest` are not taken. The answer is a snapshot:

```json
{"re":1,"ok":{"snapshot":{"seq":4410,"started_ms":1789990000000,"now_ms":1790000001200,"tree":{"nodes":[…]},"page":{…}}}}
```

with the tree and a first page as `tree` and `jobs` give them. After it the service pushes the client interface's change lines `job`, `job_removed`, `object` and `object_removed` for what lies in scope, with the fields the rights cover. When a Job or an object leaves the scope, a `job_removed` or `object_removed` line with `"reason":"out_of_scope"` says so once. Totals, health, use and live lines are not sent. Sequence numbers are those of the service and skip what is out of scope, so a gap in them is not a loss; a subscriber that falls too far behind gets `{"push":"resync","reason":"slow"}`, which ends the subscription, and subscribes again. After a start the service answers `subscribe`, `jobs` and `tree` within half a second, also while it still reads the records of ended Jobs, with the ended Jobs read so far; a subscription that began during that reading gets `{"push":"resync","reason":"caught_up"}` when the reading ends, and subscribes again.

## Guarding

A binding with the right `guard:pre-start` asks its integration before an attempt of a Job in its scope starts. The binding names its timeout (1 second to 1 hour), its failure rule (`hold`, `allow-degraded` or `refuse`) and the number of unanswered requests it may have outstanding (16 unless set, at most 256).

At most that many requests of a binding are asked and unanswered at once; a further attempt waits "not yet asked", and its deadline has not begun. A request is asked whether or not the guard is connected: a guard that is away is silent, and silence is what the failure rule is for. A held request is answered and does not count.

On the connection with the role `guard` the service pushes every asked request that is still open, in the order they were made, also again after the guard reconnects:

```json
{"push":"guard_request","request":"<64 hexadecimal digits>","binding":"scan/1","job":812,"attempt":1,"queue":"development/builds","asked_ms":1790000003000,"deadline_ms":1790000033000,"remote":null,"spec":{"argv":["make"],"cwd":"/home/person/project"}}
```

| Field | Type | Meaning |
|---|---|---|
| `request` | string | names this attempt, this specification and this binding; an edit or a retry makes a new request |
| `asked_ms`, `deadline_ms` | number | when the request was asked and when the failure rule applies, on the service's clock; the deadline is `asked_ms` plus the timeout and is kept on `CLOCK_MONOTONIC`, so it does not count time the host spent suspended, and after a reboot the request is asked anew with a full timeout |
| `held` | `true` or absent | the guard answered `deny` with `hold` earlier |
| `spec` | object or absent | `argv`, `cwd` and `writable`, with `read:spec` only; `writable` lists the paths a confined Job may write to (its tree, its working directory and the rest of the defaults, and what it allowed with `--allow-write`), or is null when the Job is not confined and may write wherever its user may |

When a request is no longer open the service pushes `{"push":"guard_withdrawn","request":…,"binding":…,"job":…,"reason":…}` with the reason `started`, `ended`, `decided`, `released` (a person overrode the hold), `edited`, `moved_out_of_scope` or `unbound`.

The guard answers:

```json
{"id":7,"op":"decide","args":{"request":"<64 hexadecimal digits>","answer":"deny","on_deny":"refuse","finding":{"summary":"input matched rule EICAR_Test_File","evidence":"scan:7f3a"}}}
```

`answer` is `allow`, or `deny` with `on_deny` `refuse` (the attempt ends unstarted, stop kind `GuardRefused`, the summary in its line) or `hold` (it waits until the guard allows it or a person overrides the hold with `job release --guard NAME ID`). `finding.summary` is text of at most 512 bytes and `finding.evidence` of at most 256. The answer is `{"outcome":"accepted"}` once the decision is saved with the Job and written to the audit journal, which happens before the attempt starts or ends, or `{"outcome":"stale"}` when the request is not open, belongs to another integration or its binding no longer guards; a stale answer changes nothing.

Without an answer by the deadline the failure rule applies: `hold` keeps the attempt waiting and says it is overdue, `allow-degraded` lets it start and records that it started without the guard, `refuse` ends it unstarted with stop kind `GuardUnavailable`. Each of these is saved and journalled as a `guard-decision` before it takes effect. Disabling or removing the integration withdraws nothing it has already decided.

## Actions

`{"id":N,"op":"act","args":{"request":"scan-7f3a-hold","action":"hold","job":812,"attempt":1,"finding":{"summary":"…","evidence":"scan:7f3a91c2"}}}`

| Action | Right | Applies to | Effect |
|---|---|---|---|
| `hold` | `act:hold` | a waiting attempt (queued or held) | the attempt does not start while the hold stands; `job release` does not lift it, `job release --guard NAME ID` does, audited, and so does the action `lift` of the same integration |
| `lift` | `act:hold` | a waiting attempt this integration holds | lifts its own holds of that attempt |
| `cancel` | `act:cancel` | an attempt that has not ended | the same as `job cancel` |
| `suspend`, `continue` | `act:suspend` | a running, or a suspended, attempt | the same as `job suspend` and `job resume` for that Job; refused where the service cannot freeze it |
| `report` | `act:report` | any attempt | a note in the attempt's record, labelled with the integration's binding, at most 1024 bytes of `text` and the finding; it changes no state |

`request` is the integration's own ID for the action, at most 128 bytes. A request ID seen in the last seven days is answered with the answer it got the first time, and nothing is done again. `attempt` names the attempt the action concerns; a Job that has moved on to another attempt refuses it. The answer is `{"outcome":"accepted","action":…,"job":…,"attempt":…,"binding":"scan/1"}` or `{"outcome":"refused","reason":…,"message":…}`, the reason one of `out_of_scope`, `not_granted`, `stale_attempt`, `wrong_state` and `unsupported`. `network-off`, `block-output`, `move-file` and `signal` are `unsupported` in this version. Each action is written to the audit journal as `integration-action` with the integration, the binding that grants it, the request ID, the attempt, the finding and the outcome; `cancel`, `suspend` and `continue` also with a line before they are carried out.

## Limits

| Name | Value | When exceeded |
|---|---|---|
| `line_bytes_in` | 4194304 bytes per request line | the service sends an error line and closes the connection |
| `line_bytes_out` | 16777216 bytes per line | an answer is replaced by an error that asks for a narrower request; a pushed line by `{"push":"resync","reason":"too_large"}` |
| writing | 10 seconds per line | an integration that does not read for that long is disconnected |
| `connections` | 4 per integration | a further connection gets an error line and is closed |
| `heartbeat_ms` | 5000 | |

## What an integration must not assume

- That the version of job says what the service can do. The capabilities do.
- That a field it is not granted is empty. It is absent.
- That its bindings restrict it when `bounded_by_identity` is false.
- That a scope's `path` stays the same: its `id` does.
- That a gap in sequence numbers is a lost change.
- That the PID in the greeting names the same process later.
- That its own clock agrees with the service's.
- That a request it was not pushed has a deadline running, or that one it answered late was still open.
