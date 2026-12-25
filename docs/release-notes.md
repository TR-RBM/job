# Release notes

## Since 0.1.0

- `JOB_ANSWER_WITHIN` bounds how long a `job` command waits for each answer of the service; past it a submission whose bytes were sent exits with 76 and names its key, a request that could not be sent whole exits with 125 and nothing changed, any other command exits with 125 and says whether the request may have been carried out, and commands that wait for a Job ask again as after a lost connection and end with 75 after 60 seconds. An invalid value is refused by every command. `job doctor` waits at most 15 s for the service's report, also on a full backlog, and then fails the check `daemon` instead of waiting, also without a configuration file, where it used to report a silent service as not running. `job config reload` says that the service did not answer instead of that it is not running. The Rust client gains `Client::connect_within` and `Client::within` for the same bound, including the connect. The service logs a client's connects to the client interface once an hour with their count instead of once each.
- **An audit entry stays whole under a large environment**: when the names of the submitting environment pass the 4096 bytes an entry's parameters may take, the names are kept while they fit, `more` counts the rest and the record has `truncated`. Before, the whole parameters were cut to a text prefix and the program, the argument count and the redacted proxy were lost.
- `job signal` sends the signal to every process of the Job it may signal before it reports one that refused; before, the first refusal stopped it and the processes after it got nothing.
- `job signal` and the service's stops also reach processes in cgroups a Job made below its own, and processes forked while the signal is sent; `job signal -s KILL` goes through `cgroup.kill` and also ends processes that refused other signals.
- Cancelling or stopping a Job that holds a process of another user completes; that process ends at the termination deadline and the service log names it once. Before, the cancellation failed with "Operation not permitted" and was retried.
- A Job is not started when its supervisor cannot be moved into the service's `shims/` cgroup; before, that error was ignored and the supervisor ran in the Job's cgroup.
- A process that a Job's command moved into a cgroup below the Job's own is killed and named with the other leftovers when the command ends. Before, it was missed and kept running after its Job had ended.
- `job queue` begins the bracket of each Job with `reserved:` and says `0 processes (not requested)` where no processes were reserved, as it does for cores and memory.
- `pam_job.so` gives `job ssh-session` 30 s; past that, or when the module meets a fault, the SSH login fails with a session error instead of waiting for ever for a jobd that does not answer.
- An elevated Job (`--elevated`) runs the program its rule in `/etc/job/rules.toml` was matched against, named by an absolute path or found in `/usr/local/bin`, `/usr/bin`, `/usr/local/sbin`, `/usr/sbin`, `/bin` or `/sbin`, with a reset environment: only `DISPLAY`, `TERM`, `XAUTHORITY`, `WAYLAND_DISPLAY` and the locale variables are kept, and `HOME`, `SHELL`, `LOGNAME`, `USER`, `USERNAME` and `PATH` are set for the account it runs as. Before, the client's `PATH` and every other variable reached the elevated program, so a rule limited to one command did not limit it. A relative command is refused, and a rule with a bare `command` name makes the rules fail to load; write the path. Other variables an elevated program needed, such as `XDG_RUNTIME_DIR`, are no longer passed.
- An elevated Job is refused together with `--image`, `--fs`, `--on`, `--send` or `--fetch`, which could put another file at the path the rule names.
- A person outside `wheel` can no longer `job retry` a Job they ran as another account with `--elevated`; each run asks for the proof again. Before, one proof allowed any number of retries, also with `--current-env`.
- **Which process started which is recorded only on request**: from the start with `--history`, or from the first `job history ID` while the Job runs, beginning with the processes that live then. Before, it was recorded for every Job on a host where `job-proctrace` reports. See [which process started which](user-guide.md#which-process-started-which).
- **Ended Jobs are removed by themselves**, with their output: 24 hours after a success, 168 hours after any other end, and beyond 10 000 the oldest first. The first start of this version removes what is older, for good. To keep more, stop the service, install this version, set `[retention]` and start the service; an older version refuses a configuration with `[retention]`. See [how long ended Jobs are kept](operations.md#how-long-ended-jobs-are-kept).
- A full disk no longer ends the service. It keeps 192 MiB for this case and a part of its log ready, records how the running Jobs end, and carries out `job cancel`. New Jobs are refused and queued ones wait until there is space again; before, they were started and failed. A stop of the service does not wait for space. See [reliability](reliability.md#when-the-disk-is-full).
- A journal whose rotation failed once, for example on a full disk, is written again afterwards.
- An ended Job is no longer forgotten when the archive cannot take it, for example on a full disk. It stays known, is archived once that is possible again, and no snapshot is written without it. Other requests no longer fail because of it.
- In the `legacy` profile a file system below its floor no longer costs a running Job four times a second, whoever filled it. Only a Job that is seen to fill it since the shortage began is stopped, one at a time, with a TERM signal and ten seconds, and never a Job started with `--lasting`. See [pressure](pressure.md#which-job-is-stopped).
- After a start, a request that needs the ended Jobs (`job host`, `job queue show`, `job group show`, `job metrics`, and `subscribe`, `jobs`, `tree` and `totals` of the client and integration interfaces) waits at most half a second for the records of ended Jobs that the service reads in the background, and then answers with those read so far. Before, it waited until every record was read; `job run` asks `job host` first, so with about 277 000 stored Jobs no Job could be started for more than 17 minutes after a start. `job host` says while the reading goes on, `health.ended_pending` and the metric `job_ended_records_pending` show it, and a subscription that began during it gets `resync` with reason `caught_up` when it ends.
- A damaged or unreadable file beside the state log no longer keeps the service from starting. A stored environment, `store.secret`, `objects.json`, `scheduling.json` and the other side files are set aside, never deleted, and named in the service's log; only the Jobs that need a damaged environment are affected and end with a start error that names `job retry ID --current-env`. The service keeps copies of `objects.json`, `presets.json` and `integrations.json` as `….good`. A file left by a failed write no longer blocks the next one until a restart. A few files, such as `schema.json`, still end the start when they are damaged. See [a damaged file in the state directory](reliability.md#a-damaged-file-in-the-state-directory).
- The outcome of a Job that ends while the disk is full is no longer lost. Its supervisor keeps the result and tries to write it after 0.5 s, 1 s, 2 s and so on up to 30 s until it succeeds; meanwhile the Job is shown as running and keeps its reservation. A time limit or another stop of the service that comes after the command has ended does not turn a success into a failure. A Job that you cancel while the service is already stopping it is not started again by `--retries`, `--restart` or `--preemptible`. A service that has no free file descriptor at the moment no longer records a Job as lost whose result it cannot read. The result has the new field `held_ms` when it had to wait. A Job whose result can never be written no longer ends by itself with a note. See [exit status](reliability.md#exit-status).
- `job submit`, `job run` and `job create` do not run twice when the service ends before it answers, also under a service manager: every submission carries an idempotency key, and the client asks again with it for up to 15 seconds. When it stays unknown whether the submission was carried out, the command ends with the new exit status 76 and outcome `unknown` and names the key to repeat it with. A script that starts a program itself after a failed `job submit` may do so after 125, but not after 76. After a crash these commands wait up to 5 seconds for the service to come back instead of failing at once. See [a service that ends while you ask](reliability.md#a-service-that-ends-while-you-ask).
- After a start the service reads the records of the newest 50 000 ended Jobs and counts the others from the index of its archive. Before, it read every record, and the time for that grew with the square of the number of stored Jobs. A damaged record of an older ended Job is therefore no longer named at the start; `job state validate` reads every record. `job host` no longer walks through every known Job for its counts.
- `job run` and `job submit` no longer ask for `job host` before they submit. The question only compared the version of the live output, which the version of the request protocol, checked with every request, already settles.
- A Job is no longer stopped with "reached N processes, its limit" when only a cgroup further inside it, such as a Job of a job service that it runs itself, refused a fork at its own smaller limit. `pids.events` counts those too, and the service now reads `pids.events.local` where the kernel has it.

- `make build` writes the commit it builds into the version, so `job host`, `job doctor`, `job metrics` and the client interface's greeting say which commit runs, with `-dirty` when the tree had changes not committed. Before, the variable that carries it was never set and every build said only `0.1.0`.
- `job metrics` and the metrics listener report the service's own process: open files against its soft limit (`process_open_fds`, `process_max_fds`), CPU time, start time, resident and virtual memory and threads, under the names Prometheus client libraries use. See [metrics](metrics.md#the-service-process).
- The client interface answers `history`: the record of which process of a Job started which, for one attempt, from a position, so that a program can show the processes of a Job and follow them while it runs. See [history](client-interface.md#history).
- `job history ID` shows the processes of a Job as a tree, each below the process that started it, with the programs it ran, when it started and how it ended, also after the starting process has ended. The service records this for every attempt on a host where `job-proctrace`, run once as root, has the kernel report every new process, change of program and ended process of the Jobs. Nothing privileged keeps running. The kernel programs of `job-proctrace` declare the licence "Dual MIT/GPL", which the kernel requires for reading its task data; everything else stays under Apache-2.0. See [which process started which](user-guide.md#which-process-started-which).
- The management channel and the system's images no longer assume one particular system. `portal` under `[management]` names the program that may claim the management channel; without it every claim is refused as `not_portal`, which replaces the condition `not_xsh`. `[system]` names the program behind `system slot` (`program`), the images directory (`images`), the package list (`packages`) and the kernel parameter of the running partition (`slot_parameter`); each left out turns its part off. The crates of the domain protocol and the Rust client are now `job-domain` and `job-client`, the client reads `JOB_SOCKET`, and the service runs only when called `jobd` or `job daemon`. A configuration that used the management channel or `system slot` before needs these settings; `job config check` names a key it does not know.
- `job report` lets a program inside a running Job say how far it has come (done, total, unit, one line of text) and that it waits for an answer (a question and up to eight choices), and with `--paused` and `--resumed` that it paused its own work between two steps without being suspended. `job status` shows it, and every client of the service sees it in the Job's row and live figures through the request `report`, announced by the capability `report`. The report lives in the service's memory. See [report from inside a Job](user-guide.md#report-from-inside-a-job).
- `--device NAME` works: a name of 1 to 64 letters, digits, dots, colons, underscores and dashes is a hold made on first use, and two running Jobs never share one. Until now every `--device` was refused, because the service's list of devices was never filled. See [holds](scheduling.md#holds).
- The live figures of a Job with a cgroup carry `devices`, the bytes read and written per block device from its `io.stat`, announced by the capability `io_devices`. On btrfs the kernel charges much of a Job's writing to other cgroups, so these figures can be far below what the Job wrote.
- `job-netcount`, run once as root, has the kernel count every IP packet each Job sends and receives, also in the host's network; the live figures then carry `received` and `sent`. Nothing privileged keeps running. See [network traffic per Job](administration.md#network-traffic-per-job-optional).
- The supervisor of a Job collects processes of the Job whose parent ended while the command still runs. Before, they stayed as zombies until the Job ended; on a desktop whose programs run as lasting Jobs, one supervisor held more than 3000.
- After a stop that was not clean, the service reads only the Jobs its state log names as unfinished before it answers: on a copy of a store of 6556 Jobs, the start after a kill that followed work took 2.3 to 3.1 s and now takes 0.17 s.
- `job remove` of many Jobs writes their removal to the state log in one step: removing 1000 Jobs took 24 to 29 s and now takes 1.7 to 1.9 s. The syncs of the state log are counted in `job host --json`, which therefore shows more syncs per change than before.
- `job state migrate` of a store of 20000 or more ended Jobs failed with `Archive(Long ...)`; the archive now writes many records in groups of a bounded size.
- A process is matched to its Job by the Job's recorded cgroup at every `jobs/N` of its path, so a service that runs inside a Job of another service finds its own Jobs.
- `job attach --history` shows the last 2000 lines that scrolled off a shared terminal and keeps every line that scrolls away later in the scrollback of your own terminal, where it can be scrolled back, searched and copied; without the option nothing changes. The terminal protocol is now version 2; a client of this release still attaches to terminals of Jobs started by an earlier service, but not with `--history`. See [terminals](user-guide.md#terminals).
- When a smaller client attaches to a shared terminal, the rows above the cursor now scroll away instead of the rows at the bottom being cut off, so the prompt and the latest output stay visible.
- With priorities, aging or fair share switched on, `job wait`, `job status`, `job explain` and `job queue` no longer write the scheduling ledger, and the scheduling pass writes it at most once a second. Waiting clients had kept the service in `fsync` most of the time.
- The service no longer reads its whole state directory while it works. A submission takes the next Job ID from memory instead of listing every Job; the output budget keeps its total in memory and decides at each end of a Job without reading every record, which made submissions wait seconds with 50 000 ended Jobs and about a minute with 500 000; `job host` counts the Jobs per state from memory; a removal syncs each changed directory of output templates once instead of once per removed Job, so `job remove` of a thousand Jobs makes about fifteen sync calls instead of a thousand and thirteen. A start after a crash and `job state validate` read one record at a time, so their memory no longer grows with ended Jobs. Every answer is the same as before, except where it said when something was measured: `recorded_bytes` of the client interface and `job_output_recorded_bytes` give the total at the last end of a Job, where they gave it at the last scan, at most ten seconds earlier; after a start the output budget trims nothing until every Job directory has been measured once in the background; and a record put into the state directory by hand is counted in `job host` once the service has read it. See [reliability](reliability.md#output-budget).
- The service starts on demand. When there is no configuration file, as on a fresh installation, or the configuration says `level = "on-demand"` under `[service]`, the first `job` command that finds no service starts `jobd --on-demand` in a session of its own, says so once on standard error, and the service ends after 30 s with nothing to do (`idle` under `[service]`). Two commands at once start one service: every start of `jobd`, by hand, by a service manager or by a client, now takes `start.lock` in the state directory before it touches a socket, binds its socket and writes `service.json` before it reads the store, and a client that cannot reach its own socket tries the one `service.json` names. While Jobs run, their supervisors start a crashed service again, outside their own process trees and from the program installed at the recorded path; `job service stop` stops it on purpose and names the Jobs that go on unwatched. A command inside a Job never starts the service and sees `JOB_ID`; a command that is PID 1 of a container refuses to. At this level the metrics listener and a shared socket group are refused. `job host`, `job doctor`, the client interface's greeting and the metric `job_service_level_info` name the level. The shipped units and runit script pass `--level`, and `jobd-on-demand.socket` with its service is installed for systemd's user manager and not enabled. See `jobd(8)` and the [administration guide](administration.md#3-the-service-and-its-delegated-cgroup).
- Changes that come with it: an existing configuration file without `level` keeps the service managed, and its clients never start one; name the level (`level = "user"` or `"system"`, or `"on-demand"` to switch to level 1), and `job doctor` says which applies; a `jobd` that finds the state held by another service exits with 125 instead of 75, and one started while `job state` works waits for it; a level 1 submission without `--idempotency-key` gets an automatic key beginning with `auto:`, which costs two more synchronous writes, and is repeated with it if the connection ends without an answer; any other changing request that ends that way is reported as possibly carried out and not repeated; `job config check` refuses `listen` under `[metrics]` and `group` under `[socket]` with exit status 2 when the file says `level = "on-demand"`; a Job's environment has `JOB_ID` and `JOB_STORE`; a failed start removes the socket it bound.

- Listings by use: `job list --order memory` and `job list --order cpu` put the running Jobs that use the most memory or CPU first, and the client interface's `jobs` takes the same two orders, announced by the capability `jobs_use_orders`. The figures are read when the listing is asked: memory from the Job's cgroup (`memory.current`), or without one as the resident memory of its processes summed; CPU as cores over 250 ms. Every answer says when each figure was read and from where, a pass over the Jobs is bounded to 200 ms, and pages after the first keep the order of the first page's reading. See [ordered by memory or CPU](cli-execution.md#ordered-by-memory-or-cpu) and [orders by use](client-interface.md#orders-by-use).
- `jobd` stops cleanly on `SIGTERM` and `SIGINT`: it answers what it has read, flushes its journals, removes the socket it bound and exits with 0, and never touches a Job. `SIGHUP` reloads the configuration as `job config reload` does. Readiness is announced on a descriptor (`--ready-fd N`) and to `NOTIFY_SOCKET`, a listening socket is taken from `LISTEN_FDS` or `--listen-fd N` and kept across a restart, and these variables and descriptors are not passed on to Jobs. Exit statuses now say whether starting again helps: 2, 75 and 78 do not, 70 and 125 do; a failed start used to exit with 125 in every case, and `jobd --bogus` now exits with 2. A panic in any thread of the service ends it with 70 instead of leaving it without that thread. Every log line begins with the time and a level. See `jobd(8)`.
- After a clean stop or a migration the service starts without reading the records of ended Jobs: the first answer came 1.4 s after the start with about 5000 records and now comes in about the time it takes with none. Those records are read in the background right after the start. After a crash every record is read, as before, and a record that cannot be read now names its Job and file.
- Short names for the words that are hard to type or to spell: `q` for `queue`, `g` for `group`, `ls` for every `list` (`job ls`, `job q ls`, `job g ls`, `job net ls`, `job profile ls`, `job class ls`), `prio` for `reprioritize`, and the options `-n` for `--dry-run`, `-a` for `--all` and `-r` for `--recursive`. They are declared once in the command table, so help (`queue (q)`, `Short form: job q ls`), the manual, the syntax reference, completion in Bash, fish and zsh, and the client interface's command table, which gains `short` for each command, all show them, and the client interface's `command` accepts them. A short name is input only: errors, the audit record and structured output name the long one. Beginnings of names are not accepted. One meaning changes: `job queue ls` used to show a Queue named `ls` and now lists the Queues; `job queue show ls` shows it. See [short names](cli-execution.md#short-names).
- Completion offers every value job can know. Each command is offered only the Jobs it accepts (`release` held ones, `attach` running ones with a terminal, `continue` suspended ones, `retry` and `remove` ended ones), and in fish and zsh each Job shows its state and the start of its command and each Queue or Group its kind. Execution profiles, scheduling classes, network names, labels, sessions, hosts for `--on` (also from `~/.ssh/config`), devices, attempts, pending resource updates and monitors are offered, comma lists are completed after each comma without the words already named, and a value that cannot be listed is described by its form (in zsh at the value, in fish beside the option's name). After `--` of `run`, `submit`, `create` and `edit` the command line is completed as a command in all three shells. Bash completes values that contain `:`, `=` or `@` as one word, and no longer falls back to file names where a value is not a file: an empty answer for a Job ID used to insert a file name. A newer client asks a service of an earlier release in the way that release understands, so Job IDs, Queues and Groups are still offered. The hidden query `job __complete` now prints a tab and a description after a candidate that has one; it is internal and not a stable interface. In the command table of the client interface, values that were `free` are now `host`, `label`, `session`, `device`, `io_device`, `attempt`, `monitor`, `operation`, `network_name` or `job_id_or_path` where they are one of those; values that were `words` but also take free text, such as `unlimited` beside a size, are now `free` with `words`; the operand of `explain` is `job_id_or_path`, `events --job` is `any_job_id` and `events --queue` is `object_path`.
- zsh completion, generated from the same command table as the Bash and fish completion and installed as `share/zsh/site-functions/_job`; `job completion zsh` prints it. It was driven in zsh with the completion system's functions replaced by stand-ins that print what they are given, not in an interactive zsh session.
- Metrics in the Prometheus text format: `job metrics` prints them, and with `listen` under `[metrics]` in the configuration the service serves them over HTTP at `/metrics`. Nothing listens unless that is configured. See [metrics](metrics.md).
- `--on` refuses a target that begins with a dash or holds spaces or control characters, which ssh would otherwise have read as an option, and job ends ssh's options with `--` before the target.

## First redesigned release

These notes compare this release with the earlier tool, which was developed under the name `exec` and kept its state in `~/.local/state/exec`. The comparison point in the source history is commit `862c8f9`. This release has state schema 18 and protocol 20.

The earlier tool reserved cores and memory for every command, estimated what an unknown command would need, ran each Queue one Job at a time, and answered with a filtered summary of the output. This release is a general execution and scheduling service: nothing is reserved, limited or summarized unless you ask, and the earlier behaviour is available as an explicit profile.

Read [What changed incompatibly](#what-changed-incompatibly) before you upgrade.

## What is new

**For programs that show the service**

- A client interface on the service's socket, with a version number of its own: a greeting that names what the service answers, a subscription that gives a snapshot and then every change of a Job, Queue or Group in order, listings of Jobs by cursor in four orders, one Job in full with what the kernel confirmed at its start, the tree with its use, processes, output from a position, live use of the Jobs a client names, the command table as data, and `command`, which carries out a job command given as its words. It is described field by field in [the client interface](client-interface.md). job's own command does not use it and is unchanged.

**Objects and lifecycle**

- Groups that contain Queues and other Groups, with rename and move that keep identities. A new Queue has no settings and does not serialize its Jobs.
- Held work: `job create`, `job edit`, `job release`.
- Retries as numbered attempts of the same Job, each with its own output: `job retry`, `job attempts`.
- Confirmed suspension: `job suspend`, `job continue`, for one Job or a subtree.
- Cancellation of a subtree with a preview, and removal of completed records: `job queue cancel`, `job group cancel`, `job remove`.
- `job signal` for any signal. Process control uses Linux process handles (pidfds).
- `pause` and `resume`, `close` and `open` on Queues and Groups.
- `job list` with `--all`, `--state`, `--limit` and a tab-separated format, and `job show`: [list and show](cli-execution.md#list-and-show).
- `job move` puts a held or queued Job into another Queue: [moving a waiting Job](cli-execution.md#moving-a-waiting-job).
- Labels on Jobs, Queues and Groups, and listings selected by label: [labels](cli-execution.md#labels).
- Sets of Jobs: `job cancel 1-10`, `job cancel 1,4,7-9`, and the same for `remove`, `release`, `retry`, `suspend`, `continue`, `signal`, `reprioritize`, `move` and `wait`, with one answer line per Job, `--dry-run`, and `job list --id SET`: [sets of Jobs](cli-execution.md#sets-of-jobs).
- `job run --stdin` passes standard input, and `--on-interrupt` chooses what an interrupt of `job run` does: [signals and disconnection](cli-execution.md#signals-disconnection-and-cancellation), [standard input](cli-execution.md#standard-input).

**Scheduling**

- Opt-in admission priority with bounds, aging, strict order and conservative backfill, and `job explain` and `job reprioritize`.
- Opt-in fair share between the children of a Group.
- Versioned execution profiles and scheduling classes.
- `job explain PATH [KEY]` says which Queue or Group supplies or blocks a setting: [explaining settings](cli-execution.md#explaining-settings).

**Resources**

- Separate requests, limits and weights for CPU and memory, in place of one combined reservation.
- Ceilings shared by a Queue or Group.
- Device I/O limits and weights.
- Changes to the controls of running work: `job update`.
- `--pids-max` as a limit on processes and threads, and `--write-budget` as the name of the count of bytes written: [process count and write budget](cli-execution.md#process-count-and-write-budget).
- Pressure observation, and opt-in pressure rules that hold new starts: `job pressure`.

**Process, security and isolation controls**

- CPU affinity, NUMA policy and process resource limits.
- `no_new_privs`, capability reduction and system call deny lists: [security controls](security-controls.md).
- User, mount, IPC, UTS and cgroup namespaces, a read-only root with writable paths, and a private temporary directory: [isolation](isolation.md).
- PID namespaces: `--namespaces user,mount,pid` runs the program under a small init that is part of job, with a `/proc` of its own; the Job sees only its own processes and they all end with it: [PID namespace](isolation.md#pid-namespace).
- Documented network boundaries for `--net none`, proxies, WireGuard tunnels and bandwidth ceilings; Jobs of one Queue that share a network cannot reach each other; proxy credentials in a private file with `--net-secret-file`: [networking](networking.md#proxy-credentials).

**Output and terminals**

- stdout and stderr recorded separately with times; `job logs` with `--follow`, `--stream`, `--raw` and `--json`.
- Output quotas per stream, `--output-head` and `--output-tail`, and a total budget for the service: [output recording](output-recording.md#output-quotas).
- Persistent terminals shared by several clients: `--pty`, `job attach`, a configurable detach key: [terminals](user-guide.md#terminals).
- Output and terminals for members of a socket group, served by the service while the state directory stays private: [operating the service](operations.md#output-and-terminals-for-a-socket-group).

**Reliability**

- A documented durability contract: an acknowledged submission survives a crash of the service, no command runs before its supervisor is recorded, and a known exit status is not lost.
- Idempotency keys for submissions, `--idempotency-key`: [idempotency keys](reliability.md#idempotency-keys).
- An audit journal of every request that changes something, with an intent before the change and a result after it, and without the arguments of commands: `job audit`, [the audit journal](reliability.md#the-audit-journal).
- Version negotiation between the command and the service.

**Operation**

- A journal of lifecycle events: `job events`.
- Queue depth and wait statistics in `job queue show` and `job group show`.
- Health and the limits set around the service in `job host` and `job doctor`.
- Monitoring mode is announced wherever it applies, and `required = true` under `[cgroup]` forbids it.

All four are described in [operating the service](operations.md).

**Networks**

- `--net ns:NAME` starts a Job in an existing network namespace that the service configuration names under `[network.namespaces]`. A client selects a name, never a path.
- `--net profile:NAME` applies a routing profile from `[network.profiles]`: one exit (the host, none, a proxy, a WireGuard tunnel or a configured namespace) with destination rules, resolvers and bandwidth, per Job, per Queue or shared by all its Jobs.
- `job net list` and `job net show NAME` print both, with the filter rules and whether this host can enforce them.

They are described in [networking](networking.md).

**Installation and administration**

- `jobd` as the service entry point, with systemd units and a runit example.
- Conventional file locations for a user service and a system service.
- Discovery of the delegated cgroup instead of one fixed path.
- A socket that can be shared with one Unix group.
- `job doctor`, `job config`, and `job state` for validation, backup, restore and migration: [administration](administration.md), [migration](migration.md).
- `--system` before the command selects the system service for one invocation.
- A staged `make install` with `PREFIX` and `DESTDIR`, four manual pages, and Bash and fish completion generated from the same command table as the help.
- `--format json` with a versioned envelope, and documented exit statuses.

The [capability matrix](capabilities.md) lists each of these with what it needs from the host.

## What changed incompatibly

### Arguments are executed literally

Earlier, a single argument after `--` was handed to Bash: `job run -- 'make && make check'` ran a shell line. Now the arguments after `--` are the program and its arguments, also when there is only one.

Rewrite such commands as `job run -- sh -c 'make && make check'` or `job run --shell bash -- 'make && make check'`. To keep the earlier rule for one command, add `--legacy-shell`. To keep it for everything a script or session runs, set `JOB_CLI_COMPAT=legacy` in its environment. Jobs submitted before the upgrade keep the interpretation they were stored with. See [commands, shells and waiting](cli-execution.md#existing-scripts).

### `wait` is quiet

Earlier, `job wait ID` printed a summary of the result. Now it prints nothing and returns the outcome as its exit status. Use `job wait --summary ID` for the summary or `job wait --json ID` for a result object. `JOB_CLI_COMPAT=legacy` restores the earlier output, including the earlier shape of the JSON.

### `run` passes output through, on two streams

Earlier, `job run` printed one filtered summary when the command ended. Now it passes the command's stdout to stdout and its stderr to stderr while the command runs. `--summary` selects the earlier summary. Recorded output is separate per stream; recordings made before the upgrade stay merged.

### Interrupting `job run`

Earlier, Ctrl-C on `job run` ended the client and the Job went on without a word. Now the first SIGINT or SIGTERM is forwarded to the processes of the Job and `run` goes on waiting; a second one returns 75 and leaves the Job running, with one line on standard error that names the Job. A script or harness that interrupts `job run` to stop waiting must pass `--on-interrupt detach`; `--on-interrupt cancel` cancels the Job instead. A closed output now returns 75 instead of 125. Under `JOB_CLI_COMPAT=legacy` and without `--on-interrupt`, `run` behaves as before. See [signals and disconnection](cli-execution.md#signals-disconnection-and-cancellation).

### The service is `jobd`

The service is started as `jobd`. `job daemon` still works as an earlier spelling. Service definitions should be changed to `jobd`, or `jobd --system` for a system service.

### Where the socket is

Earlier, the socket was always `daemon.sock` in the state directory. Now it is `job.sock` in a runtime directory where one exists: `$XDG_RUNTIME_DIR/job/` for a user service and `/run/job/` for a system service. A service that has no runtime directory, such as one started by runit without a login session, still binds `daemon.sock` in its state directory, and clients look there too. The service and its clients must agree; the rules are in the [administration guide](administration.md#3-the-service-and-its-delegated-cgroup).

### State is not converted automatically

State schema 18 is not read from an `exec` state directory in place. While an `exec` store is present, the program refuses to pick a state directory by itself, and it never converts on its own. Conversion is an explicit, offline step that first makes a verified backup: see [How to upgrade](#how-to-upgrade). Running Jobs cannot be carried across; drain them under the earlier version first.

The command and the service must come from the same release. A command of another protocol version is refused with both version ranges and exit status 125. Between two hosts, `--on` is likewise refused when their remote protocols differ, and the message names both.

### Nothing is reserved or limited by default

In the ordinary service profile, which every fresh installation uses, a Job without options has no estimated reservation, no process limit, no swap restriction and no emergency stop, and a Queue runs its Jobs side by side.

The `legacy` service profile keeps the earlier behaviour. You choose it explicitly when you convert existing state or create a configuration with `job config init --profile legacy FILE`. It preserves:

- automatic estimates of what a command needs, from its earlier runs;
- conservative backfill;
- a default limit of 4096 processes and threads per Job, and no swap for Jobs;
- floors of 12 % of the host's memory and 5 % of each file system that admission keeps free;
- the emergency stop of the largest Job under memory or disk shortage, described in [pressure](pressure.md#emergency-stop-in-the-legacy-profile).

`job config show --json` reports which of these are in effect. Converted Queues that ran one Job at a time keep that as an explicit `max-running` of one.

### Resource options

`--cores`, `--mem`, `--pids` and `--disk` keep their earlier combined meanings: `--cores` is a request and a CPU weight and never a CPU quota, and `--mem` is a request and a memory ceiling. New work should use the separate options `--cpu-request`, `--cpu-limit`, `--cpu-weight`, `--memory-request`, `--memory-high`, `--memory-max`, `--memory-swap-max`, `--pids-max` and `--write-budget`. See [resource controls](resources.md#compatibility-and-recovery).

One case changed: on a service without a delegated cgroup and with the ordinary profile, `--mem` and `--pids` are refused with a capability error when the Job would become runnable, because the limit they promise cannot be set there. The `legacy` profile keeps watching them. See [monitoring mode](operations.md#monitoring-mode).

### The command hook and the command policy

`job hook` no longer reads and writes the format of one calling product. It reads one JSON object with `command` and optionally `cwd`, `caller`, `caller_name` and `detached`, and writes one with `decision`, which is `allow`, `deny` or `rewrite`; see [automation](integrations.md). A caller that sent its own format needs an adapter, which is a separate project. Input in another format ends with status 125.

No command rules are compiled in any more. The command policy is empty until you install a file, `policy.json`, in the configuration directory; until then `job hook` and `job policy` forbid nothing. `job policy --show` prints the file in use.

The session label of a Job is `--session`, otherwise `JOB_SESSION`, otherwise `unnamed`. No other environment variable is read for it.

### Queue commands

`job queue create`, `set`, `unset`, `remove` and `--max-running` replace `job queue add`, `job queue rm` and `--parallel`. The earlier spellings still work, with one difference: a Queue made without `--parallel` used to run one Job at a time and now has no ceiling, whichever spelling creates it. Write `--parallel 1` or `--max-running 1` where a new Queue must run its Jobs one after another. Queues that existed before the conversion keep one at a time as an explicit setting.

### Earlier spellings that remain

These keep working throughout the first major version.

| Earlier | Now |
|---|---|
| `--legacy-shell`, `JOB_CLI_COMPAT=legacy` | `sh -c`, `--shell`, `--summary` |
| `job queue add`, `job queue rm` | `job queue create`, `job queue remove` |
| `job queue clear`, which cancels the waiting Jobs of a Queue | no equal replacement; `job queue cancel` also cancels running Jobs |
| `--parallel` | `--max-running` |
| `--cores`, `--mem`, `--pids` | the separate request, limit and weight options, and `--pids-max` |
| `--disk` | `--write-budget` |
| `job status` | `job show` |
| `job daemon` | `jobd` |
| `daemon.sock` in the state directory | `job.sock` in the runtime directory |
| the cgroup `/sys/fs/cgroup/exec` | discovery, `JOB_CGROUP_ROOT` or `[cgroup] root` |

## How to upgrade

Follow the [migration guide](migration.md). In outline:

1. Let running and waiting Jobs finish or cancel them, and stop the earlier service and its network helpers.
2. Install this release.
3. Check the old state: `job state validate --source ~/.local/state/exec`.
4. Preview the conversion with `job state migrate` and `--dry-run`, choosing `--profile legacy` or `--profile ordinary`.
5. Run the same command without `--dry-run`. It writes a verified backup first and never changes the source.
6. Point the service at the converted directory and its configuration, change the service definition to `jobd`, start it, and run `job doctor`.
7. Change scripts as described above, or set `JOB_CLI_COMPAT=legacy` for them for the time being.

To go back, stop the new service, restore the backup into an unused directory with `job state restore`, and start the earlier program on it. Work done after the conversion is not merged back.

## Known limits

This section collects what is open, what was measured and what was never tested or verified. All tests and measurements ran on one host: a virtual machine, x86_64, Linux 7.2, Artix Linux with runit, btrfs, as an ordinary user.

**Open before release**

- systemd was never run. The units, delegation, the placement of a restarted service beside surviving Jobs, the runtime and state directories and `systemctl restart` are written from systemd's documentation. On systemd older than 254 a restart with surviving Jobs is expected to fail.
- Nothing was run as root: no system service under `/etc/job`, `/var/lib/job` and `/run/job`, no dedicated service account, no privileged service. The shipped runit script needs root and was checked for shell syntax only.
- aarch64 was never built or run. The system call filter is written for it.
- A real reboot and a loss of power were not exercised. A test changes the recorded boot identity and ends the processes instead.
- A real SSH host was not used. Remote execution is tested against a stand-in on the same machine.
- The packages and archives of a release come with checksums and without a signature.
- A conversion of the state of a real installed service was not performed. The migration tests use constructed stores.
- No security review of the whole release is recorded.

**Performance, as measured**

One run on the host above, where one `fsync` takes about 11 ms; the figures and how to repeat them are in [performance](performance.md).

- The service starts and ends Jobs one at a time, about eight short Jobs per second on the measured machine, because each start and end is made durable with synchronous writes. Other requests are answered between two starts: while 500 Jobs were being started, another client's `job queue show` took 80 ms at the median and 0.4 s at most.
- A submission takes about 60 ms (six synchronous writes); the service accepts 17 to 19 submissions per second.
- With priorities, aging or fair share switched on, a Job costs about 25 synchronous writes of the service, most of them the scheduling ledger, so such a Queue runs about two short Jobs per second.
- `job queue cancel --recursive` and `job queue remove --recursive` hold the service for their whole run: about 1.3 s and 0.7 s for 1 000 held Jobs, 11 s and 5 s for 10 000.
- Recorded output passes through the supervisor at about 170 MiB per second; the same writer into a pipe is about eight times faster.
- With the default retention a Job's directory can hold 131 MB of output for a 64 MiB cap, because the merged log and the stream journal each keep a copy.
- In a burst of starts, `started_ms` is the time of the scheduling pass, not of the command.
- `job list` took 43 ms with 1 000 waiting Jobs and 377 ms with 10 000; the service used 23 MiB and 155 MiB of memory; a restart took 0.2 and 2.1 seconds.

The service is for tens of submissions per minute and for Queues of hundreds of waiting Jobs. With thousands waiting, `pause`, `resume`, recursive cancellation and a burst of starts each stop it from answering for minutes. No target is set for the time to answer one client while the service works for another. The cgroup backend was measured for the idle round trip only, and each group ran once.

**Platforms and service managers**

- The check for lingering was seen only on a host without systemd.
- The second user in the socket-group tests was a subordinate user ID inside a user namespace, not a second login account. Admission through a supplementary group of another user was not exercised.
- A restart of the service with running Jobs was run under a private `runsv`, without a cgroup. An upgrade of a real installation was not run.
- No other distribution, kernel, file system or C library was run.
- The manuals were checked with groff only; mandoc was not available. No test compares `job(1)` with the command table.
- `[cgroup] required = true` was run without a cgroup, where it refuses the start, and not with one.

**Durability**

- The crash tests end the service or a supervisor with the kernel alive.
- The crash tests for the exit record run without a cgroup; that path with a cgroup, where the service kills what is left, was not exercised.
- A command older than the protocol negotiation cannot read the service's refusal.
- `job state backup` refuses a store with held, queued, running or suspended Jobs, so waiting work cannot be backed up.

**Resources and placement**

- The host has one NUMA memory node. Placement across several nodes was not tested.
- No host with an active I/O weight backend was available; applied I/O weights were never observed.
- The legacy profile's emergency stop has no test of its selection and stop.
- Pressure rules were tried with bounded test workloads. No threshold is calibrated for production, and I/O pressure and host-wide pressure from outside job were not tested.
- The limits around the service are checked to be reported; no test sets a quota or a CPU set above the service.

**Security and isolation**

- No combination of controls was tested as a sandbox against a hostile program; see the [security model](security.md).
- A program of another ABI under a system call filter (32-bit on x86_64) was not run.
- Capability reduction and namespaces were combined with `--net none` only, not with a proxy, a tunnel or a bandwidth ceiling.
- Hosts without unprivileged user namespaces or without `mount_setattr` were not available; their refusals were not provoked.
- A refusal by the kernel in the middle of a launch was never provoked, so the start error that names the step was never seen.
- `--confine` on another host has no test of its own, and whether it keeps a Job from the control socket was not examined.
- A private temporary directory that cannot be removed is moved to `private-tmp-leftovers/` in the state directory and nothing deletes it.

**Networking**

- HTTP and HTTPS proxies were not run; SOCKS5 was. UDP, ICMP and name resolution through a WireGuard tunnel were not tested.
- A Job behind a proxy, a tunnel or a bandwidth ceiling has no IPv6.
- An `ip` program too old for isolated bridge ports was not tried.
- A proxy password typed inside `--net` is visible in the arguments of the submitting command while it runs.

**Output and terminals**

- A terminal Job with an output quota was not tested.
- Quota sizes near the upper bound, and following a recording of thousands of segments, were not measured.
- The terminal handles common text applications, not every xterm extension, clipboard access or graphics. No test shows the screen of a full-screen program restored for a client that attaches later.
- `job attach` to a Job on another host is not built. Attaching over an SSH login to the host of the service has no test with a real SSH server.
- `job audit` and `job events` are not available to a member of the socket group who is not the service user.

**Interfaces**

- The fish completion was checked for syntax, not driven in a fish session.
- `--format json` was exercised for a part of the commands; the others use the same wrapping and were not run one by one.
- `job run --on-interrupt` was not run against a Job on another host, and `job run --pty` and `job attach` were not run under signals.
- A listing over more than 50000 completed records was not run.
- The German texts were written and not reviewed by a second person.
- One test, `fair_share_balances_weighted_service_under_a_bounded_continuous_backlog`, depends on disk speed and fails when other work loads the disk.

What is not in this release at all is listed under [Not available](capabilities.md#not-available).
