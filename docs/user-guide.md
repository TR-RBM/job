# User guide

This guide follows the path of a user through job: run something, wait for it, read its output, control it, organize it, and then add the optional policies. Most sections are short and point to the page that holds the details. The [syntax reference](reference/syntax.md) lists every command and option; `job COMMAND --help` prints the same for one command.

job needs its service, `jobd`. On a fresh installation without a configuration file, or with `level = "on-demand"` under `[service]`, the first `job` command that finds no service starts one, which ends when it has had nothing to do for 30 seconds; see [when no service runs](#when-no-service-runs). The [administration guide](administration.md) describes the other ways to run it. Everything below is typed as a user who is admitted to that service.

Examples use `42` as a Job ID. Use the ID that `submit` or `create` printed.

## Run and submit

```sh
job run -- make test
job submit -- make release
job submit -- sh -c 'producer | consumer'
job submit --shell bash -- 'make && make check'
job run --dir /srv/project --time 30min -- make
```

`run` starts a command and waits for it. It passes the command's stdout to stdout and its stderr to stderr while it runs, and returns the command's exit status. `submit` prints the Job ID and returns at once. Both take the same options.

Arguments after `--` are the program and its arguments, exactly as written. job does not interpret them again. For pipes, `&&` and other shell syntax, run a shell yourself or name one with `--shell`. A Job inherits the working directory and the environment of the command that submitted it; `--dir` names another directory. `--time` stops a Job that runs longer than the given duration.

A Job reads end of file on standard input. `job run --stdin` passes the standard input of the command to the Job, and a Job with a terminal reads from it; see [Terminals](#terminals).

```sh
printf 'one\ntwo\n' | job run --stdin -- sort -r
job run --on-interrupt detach -- make test
```

Ctrl-C on `job run` is passed on: the first SIGINT or SIGTERM is forwarded to the processes of the Job and `run` goes on waiting; a second one ends `run` with status 75 and leaves the Job running. `--on-interrupt detach` leaves the Job running at the first signal, and `--on-interrupt cancel` cancels it. A hangup or a closed output never ends the Job. `submit` leaves no client behind, so nothing that happens to your terminal reaches the Job.

Details: [commands, shells and waiting](cli-execution.md), with the table of [signals and disconnection](cli-execution.md#signals-disconnection-and-cancellation) and [standard input](cli-execution.md#standard-input).

### One Job after another

```sh
built=$(job submit -- make)
job submit --after "$built" -- make test
job submit --after-any "$built" -- ./notify
```

`--after ID` starts a Job only once the named Jobs succeeded; if one ends otherwise, or its record is removed first, the waiting Job ends as `failed` without starting and says why. `--after-any ID` waits for the named Jobs to end, however they ended. Both take several numbers separated by commas and may be repeated; `job explain` shows `waiting for Job N to end` meanwhile.

`--after-started ID` starts a Job only once the named Jobs run, for a program that needs another one beside it. It goes on waiting while one of them waits to be started again, and ends as `failed` without starting when one of them has ended for good. Once it runs, it is independent of them.

### One Job at a time on a disk

```sh
job submit --device fs:1a2b -- rsync -a ~/photos/ /mnt/backup/photos/
job submit --device fs:1a2b -- rsync -a ~/music/ /mnt/backup/music/
```

`--device NAME` gives a Job a hold that no other running Job shares. The second Job waits until the first ends, and `job status` says `waiting for fs:1a2b held by job N`. A Job with another name, or none, starts beside them. A name has 1 to 64 letters, digits, dots, colons, underscores and dashes, and exists from the first Job that uses it; nothing is configured beforehand. Choose the name after what must not be shared, such as `fs:` and a file system's UUID. Details: [holds](scheduling.md#holds).

## Report from inside a Job

```sh
job report --done 3 --total 10 --unit files --text "copying photos"
job report --question "Replace report.pdf?" --choice Replace --choice Skip
job report --clear-question
job report --paused
job report --resumed
job status 42
```

A program or a script inside a running Job says with `report` how far its Job has come and that it waits for an answer. `job status` shows both, and every program that follows the service sees them, such as a file manager or a desktop panel. The service finds the Job from the calling process, so a process reports only for the Job it runs in. Options left out keep what was reported before; `--clear-progress` and `--clear-question` take a part away. `--paused` says that the program stopped its own work between two steps, for example on a person's wish, and `--resumed` that it goes on; the Job keeps running and is not suspended. The service does not carry the answer: the program takes it in its own way and then runs `job report --clear-question`. The report lives in the service's memory and is gone after the service restarts. Programs use the request `report` of the [client interface](client-interface.md#report).

## Wait and exit statuses

```sh
job wait 42
job wait --timeout 30s 42
job wait --summary 42
job wait --json 42
```

`wait` prints nothing and returns the Job's outcome as its exit status. `--summary` prints a diagnostic summary with an excerpt of the output, and `--json` prints one result object. Waiting never cancels the Job, and ending the waiting command leaves the Job running.

The status is the command's own when it ended by itself, and one of job's own (1, 75 or 125) when it was stopped, a deadline passed or job failed. [Exit statuses](cli-execution.md#exit-statuses) lists every case.

## Look at Jobs

```sh
job list
job list --queue development/builds
job list --all
job list --state failed,cancelled --limit 20
job list --all --format tsv
job show 42
job show 42 --json
job explain 42
```

`list` prints held, queued and running Jobs. `--all` includes completed Jobs, and `--state` selects states by name. The most recent 200 matching Jobs are listed unless `--limit` says otherwise. `--format tsv` prints tab-separated columns under a header line, for scripts that do not want JSON; `queue list` and `group list` take it too. `show` prints one Job, and with `--json` its full record: the original submission, the resolved settings, where each setting came from, and the result. `status` is an earlier spelling of `show`. `explain` says why a Job waits and when it may start.

Details: [list and show](cli-execution.md#list-and-show).

## Labels

```sh
job submit --label team=build --label ticket=4711 -- make
job queue set development/builds --label owner=ci
job list --label team=build
job queue list --label owner=ci
```

A Job, a Queue and a Group can carry labels, pairs of a key and a value, and the three listings select by them. Labels classify. They never affect scheduling, limits or any other policy, and a Queue does not pass its labels on to its Jobs. Details: [labels](cli-execution.md#labels).

## Logs and output recording

```sh
job logs 42
job logs 42 --follow
job logs 42 --stream stderr
job logs 42 --raw
job logs 42 --grep error
job log 42 tail 50
```

The service records stdout and stderr separately, with the time each piece arrived. `logs` prints the retained output and `--follow` keeps printing until the Job ends. By default terminal control characters and non-ASCII bytes are shown escaped; `--raw` prints the bytes unchanged. `log` is the earlier query interface over the combined text: `errors`, `grep TEXT`, `lines A..B`, `tail N` or `full`.

Output is kept within bounds. `--output-head SIZE` and `--output-tail SIZE` say how much of the beginning and of the end of each stream is kept, and the service has a total budget. Where bytes were removed, `logs` says so at that place.

Details: [output recording](output-recording.md).

## Hold, edit and release

```sh
job create -- bash -c 'echo original'
job edit 42 -- bash -c 'echo updated'
job release 42
job wait 42
```

`create` records a Job and holds it. A held Job waits until it is released. `edit` replaces the complete command, its options and its environment before execution; the original submission stays visible in `job show 42 --json`. A running Job cannot be edited.

```sh
job move 42 --queue development/releases
```

`move` puts a held or queued Job into another Queue without touching its command. The Job keeps its number and the time it has waited; the settings of the new Queue are applied and checked as at submission. Details: [moving a waiting Job](cli-execution.md#moving-a-waiting-job).

## Retry and attempts

```sh
job retry 42
job wait 42
job attempts 42
job logs 42 --attempt 1
```

`retry` runs a completed Job again under the same ID. Each retry is a new attempt with its own number, admission time, output and outcome, and earlier attempts stay readable. A retry uses the saved environment and resolves its settings against the current defaults of its Queue, so an inherited setting may differ from the earlier attempt. `--current-env` takes the environment of your shell instead, `--queue PATH` chooses another Queue, and `--hold` creates the attempt held so that you can edit it first.

## Which process started which

```sh
job history 42
job history 42 --attempt 1
job history 42 --json
```

`history` shows the processes of a Job as a tree: each process below the one that started it, also when that one has ended since. The service records this only when you ask for it, on a host where the administrator ran `job-proctrace` for it; see [administration](administration.md#which-process-started-which-optional):

- `job run --history -- make` (also `job submit` and `job create`) records from the start, so that you can look at it after the Job has ended.
- `job history ID` of a running Job that has no record yet begins one. It shows the processes that live now, each below its parent, and from then on the service records every new process, every change of program and every end. What ended before is not in it, and `start not recorded` stands behind the first processes.

A Job that has ended without a record has none, and a retry gets one of its own only with `--history`.

```
1 sh, then sleep   pid 4127872   +0.000 s   ran 3.010 s, exit status 0   started by the supervisor
  2 sh   pid 4127876   +0.008 s   ran 0.001 s, exit status 0
    3 sleep   pid 4127877   +0.010 s   ran 2.000 s, exit status 0
```

A line has the number of the process in this record, the programs it ran in order, its process ID, when it started after the first process, how long it ran and how it ended: `exit status N` or `signal N`. `no end recorded` stands for a process that still runs or whose end was not reported. The kernel reuses process IDs; the number in the record belongs to one process only. The name of a program is what the kernel keeps for a task, at most 15 bytes. Arguments are not recorded.

What the record does not know it says. `start not recorded` marks a process that already ran when recording began or whose start was lost, and a last line counts the reports the kernel could not deliver. Threads are not processes and do not appear.

`--json` prints the entries as recorded: the first names the Job, the attempt and the start of the machine, and each further one is a step, `started`, `seen`, `runs`, `ended` or `gap`, with its sequence number `seq` and the time `at_ns` in nanoseconds since the start of the machine. The record of an attempt is kept with the Job and removed with it. It stops at 64 MiB, about 230 000 processes; its last entry is then `full`, and the tree ends with a line that says so.

A Job whose execution state is unknown is `lost`. job never reruns lost work, because the command may have run partly or completely. `job retry 42 --allow-lost` is your decision. What `lost` means, and what survives a crash of the service, is in [reliability](reliability.md).

`--bound-to ID` cancels the Job when Job ID ends. Inside a login session `$JOB_ID` is the session's number, so `job --system submit --bound-to "$JOB_ID" -- pipewire` starts a user service that ends with the session.

`job session start` submits every service declared in `~/.config/job/session/*.toml` (`run = ["/usr/bin/pipewire"]`, optionally `memory`, `cores`, `restart = "always"` or `"on-failure"`, and `requires = ["NAME"]` to start it only once another of these services runs) bound to the login session in `$JOB_ID`, so they end at logout.

`--deadline +2h` or `--deadline 2026-10-14T06:00:00Z` (UTC) stops a Job at that time however long it waited, and a Job still waiting then ends without starting; `--time` instead limits how long it runs once started. Where Jobs are ranked by priority, a deadline also orders Jobs of the same rank: the earlier one starts first.

`--retries N` on `run`, `submit` or `create` makes the service retry an attempt that failed, up to N times; a cancelled or lost attempt is not retried. Each retry is an attempt of its own, as with `job retry`.

`--restart always` starts a Job again as a new attempt whenever it has ended by itself, `--restart on-failure` whenever it failed. The first restart comes after 1 s, each next one after twice that, up to 60 s; a Job that ends 5 times within 60 s is not started again. A cancelled Job is not started again, and `job cancel ID` between two attempts ends the restarts. Use it for a program that should stay, such as a service of a login session; `--retries` is for work that should succeed once.

`--preemptible` lets the service stop a running Job to make room for a waiting Job of the same Queue that has a higher priority and cannot start for lack of cores, memory or processes. The stopped attempt ends as cancelled, the record `preempt` in the audit journal names it, its priority and the Job it made room for, and the service starts it again as a new attempt, which waits like any other. Jobs without the option are never stopped this way, and one preemption is finished before the next is chosen. A stopped attempt counts as an attempt in `job attempts`, but not toward `--retries`, which counts only the Job's own failures.

## Cancel, signal, suspend and continue

```sh
job cancel 42
job signal -s HUP 42
job suspend 42
job continue 42
```

`cancel` asks the service to end a Job: the processes receive TERM and, after a grace period, are killed. Cancellation is accepted first and completes asynchronously; use `wait` to see the end. `signal` sends one signal to the Job's processes and changes nothing else.

`suspend` freezes all processes of a running Job and `continue` lets them run again. Success means the kernel confirmed the state. A suspended Job keeps its memory and its place among running Jobs, and its time limit keeps running. Suspension needs a service that manages a delegated cgroup; without one, and for Jobs running on another host, the request is refused. A status of 75 means the confirmation is still pending.

These commands, and `release`, `retry`, `reprioritize`, `move`, `remove` and `wait`, also take a set of Jobs: a range, a list, or several operands.

```sh
job cancel 1-10
job cancel 1,4,7-9 --dry-run
job wait 1-10 --timeout 5m
```

A set answers one line per Job and exits with 1 when a Job was refused; IDs inside a range that do not exist are skipped. `--dry-run` shows what would happen and changes nothing. The rules are in [sets of Jobs](cli-execution.md#sets-of-jobs).

Details: [cancellation](cancellation.md), and the suspension section of the [administration guide](administration.md#suspend-and-continue-existing-work).

## Remove records

```sh
job remove 42 --dry-run
job remove 42
```

`remove` deletes the record of a completed Job with all its attempts, retained output and saved environments. It never cancels work: held, queued and running Jobs must be cancelled first. Files the Job wrote in its working directory stay. Details: [record removal](record-removal.md).

## Queues and Groups

```sh
job group create development
job group create development/releases
job queue create development/builds
job submit --queue development/builds -- make
job queue show development/builds
job queue list
job group list
```

A Queue collects Jobs and a Group collects Queues and other Groups. Paths name them, with `/` between the levels. Jobs submitted without `--queue` go to the `default` Queue. A new Queue has no settings: it does not serialize its Jobs and does not limit them.

### Set and unset

```sh
job group set --max-running 4 development
job queue set development/builds --priority 50
job queue unset development/builds priority
job group unset development max-running
```

`set` stores a setting on one Queue or Group. `unset` removes it, so that the value of the ancestors applies again; the key is the option name without its dashes.

`--max-running-per-user N` lets at most N Jobs of one user run at once inside the Queue or Group; the others of that user wait with the reason `max-running-per-user N at PATH`, while other users' Jobs still start. `--max-waiting-per-user N` refuses a submission when the user already has N held or queued Jobs inside it, and the refusal names the count and the limit. Both bind the whole subtree, as `--max-running` does, and count Jobs by their owner, the user who submitted them.

### Pause, resume, close and open

```sh
job group pause development
job group resume development
job queue close development/builds
job queue open development/builds
```

`pause` holds new starts: waiting Jobs stay queued and running Jobs go on. `close` refuses new submissions while existing work can finish. A Queue paused on its own stays paused when its parent Group is resumed.

### Rename, move and remove

```sh
job queue rename development/builds compile
job queue move --group development/releases development/compile
job queue remove development/releases/compile --dry-run
job group remove development --recursive
```

Renaming and moving keep the identity of the object and of its Jobs; both are refused while the subtree has running work. `remove` deletes an object and the records of its completed Jobs. It never cancels work, and a Group that still contains something needs `--recursive`.

### Act on everything below a path

```sh
job group cancel --recursive development --dry-run
job group cancel --recursive development
job group suspend --recursive development
job group continue --recursive development
```

These act on the Jobs that exist at that moment and report each result. They do not change later submissions; that is what `pause` and `close` are for.

## Inheritance and effective settings

A setting on a Group applies to everything below it. There are two kinds:

- A constraint, such as `--max-running` or a shared `--memory-max`, binds the whole subtree. A child cannot lift it.
- A default for Jobs, written with a `--job-` prefix such as `--job-memory-max` or `--job-seccomp-deny`, is taken by each Job that does not say otherwise. A nearer Queue or Group overrides a farther one, and the Job's own option overrides both.

```sh
job queue show development/builds --json
job show 42 --json
```

```sh
job explain development/builds
job explain development/builds memory-max
```

`queue show` and `group show` print the local settings of an object and, for each inherited one, where it comes from. `job explain PATH` goes through the settings of a Queue or Group and says for each what is configured, what is in effect, which object supplies it, and why a setting cannot take effect as written; `job explain PATH KEY` does that for one setting, named by its option without dashes. Details: [explaining settings](cli-execution.md#explaining-settings). A Job's record keeps the resolved values and their sources under `resource_sources`. Defaults are resolved when a Job is submitted, edited or retried; changing a default does not change Jobs that already run.

Versioned [execution profiles and scheduling classes](execution-profiles.md) bundle such defaults under a name and revision: `job submit --execution-profile build@1 -- make`. `job profile list` and `job class list` show what the service configuration defines.

## Priorities and fair share

Without configuration, waiting Jobs start as soon as nothing holds them. Ordering policies are opt-in.

```sh
job queue create builds --priority 50 --aging 30s --backfill conservative
job submit -q builds --priority 100 --cpu-request 2 --time 5min -- make
job reprioritize 42 --priority 200
job explain 42
```

Admission priority, from -1000 through 1000, sets which waiting Job starts first. It is not a CPU weight and does not affect running Jobs. `--aging` raises the effective priority of a Job the longer it waits. `--strict-fifo true` starts Jobs strictly in submission order. `--backfill conservative` lets a small Job start ahead when that delays no other.

```sh
job group create compute --fair-share cpu-request-time
job queue create compute/builds --share-weight 2
job queue create compute/batch --share-weight 1
job submit -q compute/builds --cpu-request 2 -- make
```

With fair share, a Group prefers the child that has received less service relative to its weight. Service is the requested CPU, or with `memory-request-time` the requested memory, multiplied by the time it was held. It is a relative target under contention, not a guaranteed percentage.

Details: [admission ordering](scheduling.md).

## Resource requests, limits and weights

These are three separate things:

```sh
job run --cpu-request 2 --memory-request 1G -- make
job run --cpu-limit 0.5 --cpu-weight 25 -- command
job run --memory-high 512M --memory-max 1G --memory-swap-max 0 -- command
job queue set development/builds --job-cpu-limit 2
job group create production --cpu-limit 4 --memory-max 8G
```

- A request is counted when the service checks whether a Job may start. It reserves no physical memory and guarantees no CPU.
- A limit is enforced by the kernel through cgroup v2 while the Job runs.
- A weight is a relative share under contention.

`--pids-max N` limits the number of processes and threads of a Job; it is a limit like `--memory-max` and reserves nothing. `--write-budget SIZE` stops a Job once it has written more than SIZE bytes. It counts what the Job writes and is not a file system quota. Details: [process count and write budget](cli-execution.md#process-count-and-write-budget).

On a Queue or Group, `--cpu-limit`, `--memory-max` and the other unprefixed controls are one ceiling shared by all Jobs below, while the `--job-` forms are defaults for each Job. Device I/O has `--io-max`, `--io-weight` and `--io-bfq-weight`.

Kernel controls need a service that manages a delegated cgroup with the controller in question. `job host` shows what this host offers; a control the host cannot apply is refused when the Job is submitted. A service without a delegated cgroup runs in monitoring mode and says `limits watched, not enforced` in every answer; see [monitoring mode](operations.md#monitoring-mode). An administrator can forbid that mode with `required = true` under `[cgroup]` in the service configuration; the service then refuses to start without a cgroup.

```sh
job update 42 --cpu-limit 2 --memory-high 1G --dry-run
job update 42 --cpu-limit 2 --memory-high 1G
job group update production --cpu-weight 200
```

`update` changes the controls of running work without restarting it. Lowering `--memory-max` can kill processes and therefore needs `--allow-oom`. A status of 75 means the change is still being applied; `job resource-update OPERATION` shows it.

The earlier options `--cores`, `--mem`, `--pids` and `--disk` keep their earlier combined meanings; `--disk` is the earlier spelling of `--write-budget`. In monitoring mode with the ordinary service profile, `--mem` and `--pids` are refused, because the limit they promise cannot be set. Details: [resource controls](resources.md).

## Pressure

```sh
job pressure
job pressure 42
job pressure status
job pressure events
```

`pressure` shows the kernel's CPU, memory and I/O pressure figures for the host or for one running Job. Observation changes nothing. Optional rules, in the service configuration or with `--pressure FILE` on a Queue or Group, can hold new starts while pressure stays high and restore concurrency step by step afterwards. No rule exists by default. Details: [pressure observation and admission](pressure.md).

## Placement and process limits

```sh
job run --cpu-affinity 0-3 -- command
job run --numa-policy bind:0 -- command
job run --rlimit nofile=1024:4096 -- command
job queue set builds --job-rlimit core=0
```

`--cpu-affinity` names the CPUs the processes may run on, `--numa-policy` sets the memory policy, and `--rlimit` sets one process resource limit, soft and hard. These are settings of the processes, not of a cgroup, and placement is not containment. `job host --json` lists the CPUs and memory nodes available. Details: [placement and process limits](process-controls.md).

## Security controls

```sh
job run --no-new-privs yes -- command
job run --cap-drop all -- command
job run --seccomp-deny ptrace,bpf -- command
job run --confine --allow-write /srv/out -- command
```

`--no-new-privs` forbids gaining privileges through exec. `--cap-drop` removes capabilities. `--seccomp-deny` makes the named system calls fail. `--confine` lets a Job write only in its own tree and a few standard places, plus each `--allow-write PATH`.

Each control removes exactly what it names. None of them is a sandbox, and none separates two Jobs of the same Unix user from each other. Read [security controls](security-controls.md) for the limits of each and the [security model](security.md) for what the service as a whole does and does not protect.

## Isolation

```sh
job run --namespaces user,uts,ipc -- command
job run --namespaces user,mount --root read-only --writable /srv/out -- command
job run --namespaces user,mount --private-tmp yes -- command
```

`--namespaces` starts the program in new namespaces of the named kinds: `user`, `mount`, `pid`, `ipc`, `uts`, `cgroup`. The list is the whole request and nothing is added. `--root read-only` makes every mount the Job sees read-only except the `--writable` paths, and `--private-tmp yes` gives it an empty temporary directory of its own. With `--namespaces user,mount,pid` the program sees only its own processes under a small init that is part of job, and they all end with the Job; that hides processes and is not a security boundary. Details: [isolation](isolation.md).

### Another uid

```sh
job run --as dynamic -- command
```

`--as dynamic` runs the program under a uid that belongs to no account and owns none of your files, chosen for the Job's lifetime and free again when it ends. Your own service takes it from your subordinate range in `/etc/subuid` and `/etc/subgid` and maps it into a user namespace of the Job as its root, through `newuidmap` and `newgidmap`; the system service takes it from 1879048192 to 1879113727 (0x70000000 to 0x7000FFFF), a range no other allocator gives out, and skips a uid the name service lists. Of the free uids, the one released longest ago comes first. The Job runs contained: in a mount namespace of its own whose `/tmp`, `/var/tmp` and `/dev/shm` are fresh tmpfs, with the rest of the file system read-only, in an IPC namespace of its own, and unable to give a file the set-uid or set-gid bit. What it writes to its `/tmp` ends with it, and it leaves nothing behind that a later Job with the same uid could find. Ordinary file permissions also keep the program out of your home directory: a file of mode 600 is not readable for it. A service's state directory stays writable to it: it lives under `/var/lib/private`, which only root may enter, and is bound to its place only inside the service's mount namespace, so another Job that later gets the same uid cannot reach it while the service is not running. It is handed to the current uid at every start; a directory left at the old place by an earlier start is moved there once. A working directory under `/tmp`, `/var/tmp` or `/dev/shm` is refused, since the Job's own would hide it. `--private-tmp` is accepted and already given. It is not offered yet together with `--namespaces`, `--root read-only` or `--writable` (the Job has its own), a network of the Job's own, a bandwidth limit, `--on` or a terminal device, which is refused with the reason. `--as NAME` runs a Job as the account NAME; it is for root and the members of `wheel` under the system service, and your own service refuses it. Someone else may use it with `--elevated` where a rule in `/etc/job/rules.toml` names the account, such as

```toml
[[allow]]
user = "bob"
as = "web"
proof = "password"
```

which lets bob run `job --system run --elevated --as web -- …` after typing his password. A rule with `as` grants only that account; a rule without it grants only root. A rule may also name `command`, the absolute path of the one program it allows. An elevated Job runs that path, found in `/usr/local/bin`, `/usr/bin`, `/usr/local/sbin`, `/usr/sbin`, `/bin` or `/sbin` when you type a bare name, with a clean environment: `DISPLAY`, `TERM`, `XAUTHORITY`, `WAYLAND_DISPLAY` and the locale variables (`LANG`, `LANGUAGE`, `LC_*`) are kept, and `HOME`, `SHELL`, `LOGNAME`, `USER`, `USERNAME` and `PATH` are those of the account it runs as. A rule for a program that starts other programs, such as `/usr/bin/env` or a shell, allows every program. An elevated Job runs on the host's own files, so `--image`, `--fs`, `--on`, `--send` and `--fetch` are refused with it, and unless you are in `wheel` you start it again with `--elevated` instead of `job retry`, since each run needs your proof.

### Images

```sh
job image import ./rootfs --name base
job run --image base -- /usr/bin/bash -c 'cat /etc/os-release'
job image list
job image remove base
```

`job image import` makes an image from a directory or a tar file: one EROFS file named by its fs-verity digest, `sha256:…`. A directory's files become root's in the image; a tar file keeps its owners. `--kernel-verity` also has the kernel check every block it reads, where the file system offers fs-verity; on btrfs that turns the file system's verity feature on for good. `job image show` checks that the file still has its digest. `job image sign IMAGE --key FILE` attaches a P-256 signature; once a public key lies in `image-keys` beside your configuration (or `/etc/job/image-keys`, `/usr/share/job/image-keys` for the system service), a Job starts only in an image signed by such a key.

`--image` runs the program with the image as its root. Your own service unpacks the image once, inside a user namespace mapped onto your subordinate range, and each Job gets an overlay of it with a layer of its own above: what one Job changes stays in that Job's layer and does not reach the image or the next Job. `/proc`, `/sys`, `/dev`, `/etc/resolv.conf` and a fresh `/tmp` come from the host. `--dir` names the working directory inside the image. `--fs HOST:INSIDE` shows a host path at INSIDE, read-only unless `:rw` is added; the Job is your own uid there, so read-only guards against mistakes and is not a boundary. `job image build -f RECIPE.toml --name NAME` builds an image from `from` (an image), `fetch` (`url`, `sha256`, `to`) and `run` (shell lines): each step is a Job in the image so far, committed and cached by its base and its words; `from = "packages"` with `packages = [...]` makes the first image with pacman instead. `job image commit JOB --name NAME` makes a new image from an ended Job's image and what that Job changed in it. Under the system service the supervisor mounts the image with the kernel instead of unpacking it; `job --system image import` is for root and `wheel` (a directory or tar file is built into an EROFS file on your side first), `list` and `show` are for everyone, and a `--fs` path is shown only if your uid can open it. `--image` is not offered yet together with `--as`, the namespace and root controls, `--confine`, a network of the Job's own or `--on`.

## Networking

```sh
job run --net none -- command
job run --net socks5://proxy.example:1080 --net-secret-file ~/.config/job/proxy.secret -- command
job run --net wireguard:/home/me/tunnel.conf -- command
job run --bandwidth 5Mbit -- command
```

A Job uses the host's network unless it or its Queue says otherwise. `--net none` leaves loopback only. A proxy or a WireGuard tunnel puts the Job in a network namespace from which nothing else is reachable; when the proxy or the tunnel fails, the Job has no network. `--bandwidth` holds the Job to a rate each way. A Queue can set a network for all its Jobs. Where the administrator set up [network traffic per Job](administration.md#network-traffic-per-job-optional), the live figures of every Job show what it received and sent, also in the host's network. Details, the table of what each mode carries, and the handling of proxy credentials: [networking](networking.md).

## Terminals

```sh
job run --pty -- bash
job submit --pty -- java -jar server.jar nogui
job attach 42
```

`--pty` gives a Job a persistent terminal. `run --pty` attaches at once; `submit --pty` starts it detached. `attach` joins the terminal of a running Job, also over SSH: `ssh -t user@host job attach 42`.

Several clients may be attached at the same time. All see the same screen and all may type; there is no owner of the input and no separate login. Ctrl-C and Ctrl-Z go to the shared program and so affect everyone. Every client admitted to the service may attach, also a member of a shared socket group who is another Unix user (see the [administration guide](administration.md#sharing-the-socket-with-a-unix-group)).

Detach with Ctrl-] followed by `d`. Press Ctrl-] twice to send it to the program. The program keeps running after you detach or lose the connection. The detach key can be changed, in this order of precedence: `job attach 42 --detach-key ctrl-a`, the environment variable `JOB_DETACH_KEY`, or `detach_key` in the `[terminal]` table of the service configuration. A key is `ctrl-` and a letter or one of `]`, `\`, `^`, `_`; the second key stays `d`. With `none` there is no detach key: you then detach only by closing your own terminal.

A new attachment receives the current screen. With `job attach 42 --history` it also receives the last 2000 lines that scrolled off the top, as far as they fit, and stays on the normal screen of your terminal, so that these lines and every line that scrolls away later can be scrolled back, searched and copied in your own terminal. Without it the client uses the alternate screen and your terminal keeps nothing. A terminal started by an earlier version of the service keeps no lines. The shared size is the smallest attached size. Earlier output is available through `job logs`, where stdout and stderr of a terminal are one combined stream. What you type is not recorded separately, though the terminal's echo can appear in the output.

The terminal belongs to the Job's supervisor, so restarting the service alone keeps it. A reboot, or a service manager that kills the whole process tree on stop, ends it. The terminal handles common text applications; it does not implement every xterm extension, clipboard access or graphics. `--pty` cannot be combined with `--on`: connect to the other host with SSH and use its service there.

## Other hosts

```sh
job host --on user@host
job run --on user@host -- make test
job run --on user@host --send ./input --fetch output -- ./process
job queue set remote-builds --on user@host
```

`--on USER@HOST` runs a Job through the job service of another host, reached with `ssh`. The other host needs job installed and its service running, in a release that speaks the same remote protocol; otherwise the request is refused and both versions are named. `--ssh-key` and `--ssh-option` configure the connection. `--send PATH` copies files there before the start and `--fetch PATH` copies results back after the end.

A remote Job holds no CPU or memory on the local host. Its limits, network, security and isolation settings are checked and applied on the other host; the local `ssh` process runs unrestricted on the local network. Suspension and live resource updates must be done on the host that executes the Job. A Queue with `--on` sends all its Jobs to that host.

## Structured output

```sh
job show 42 --json
job show 42 --format json
job logs 42 --json
```

Commands that print a result take `--json`. `--format json` wraps the same data in one versioned line with `schema_version`, `kind` and `data`, so that a script can tell documents apart. `logs --json` prints a stream of records, one per line. Field names and outcome identifiers are never translated. Details: [structured output](cli-execution.md#structured-output).

To make a submission safe to repeat from a script, give it a key: `job submit --idempotency-key nightly-1 -- make release`. The same key with the same command returns the Job already recorded instead of adding a second one. See [reliability](reliability.md#idempotency-keys).

## Events, queue depth and health

```sh
job events --job 42
job events --queue development --follow --format json
job queue show development/builds
job group show /
job host
job doctor
job metrics
```

The service writes one record for every state change of a Job and for every pause, close and pressure hold of a Queue or Group. `job events` reads that journal, selects by Job, by subtree or by time, and with `--follow` keeps printing new records. `queue show` and `group show` report the depth of the subtree: how many Jobs are held, queued, starting, running, suspended and stopping, how long the oldest queued Job has waited, and the median and longest wait of the Jobs started in the last hour. `job host` ends with a health section and with the limits a service manager or container set around the service, which the service cannot lift. `job doctor` checks the host and the service setup, works without a running service and says what to do about each finding. `job metrics` prints the same kind of figures in the Prometheus text format, and the service can serve them over HTTP for a Prometheus server.

Details: [operating the service](operations.md), [metrics](metrics.md).

## The audit journal

```sh
job audit
job audit --target 42
job audit --action cancel --since 1791230000000 --json
job audit --verify --head 257:9f2c…
job audit --verify --journal /srv/witness/copy --head 257:9f2c…
```

Every request that changes something is recorded with the user ID and process ID of the client that made it: an intent before the change and a result after it. The arguments of commands are not recorded, only the program name, their number and a digest. `job audit` and `job events` read files in the state directory and are for the service user; a member of a socket group cannot run them. Details: [the audit journal](reliability.md#the-audit-journal).

Each record carries the SHA-256 head of the record before it (`prev`), so a record that is changed or taken out breaks the link to the one after it. When the service starts it prints `job audit head seq N head HEX`, the head after the last record, on its standard error, and every 256 records it writes an `audit-checkpoint` record and prints `job audit checkpoint seq N head HEX`; a system service under job-init leaves both in the boot log. `job audit --verify` follows the links through every file that is kept and says where the first break is; with `--head SEQ:HEX`, a head kept somewhere else, it also shows a journal rewritten from end to end. Without such a head it can show only that the journal is consistent with itself: anyone who can write the files can also write a new consistent journal. At every start the service also chooses a new random key and prints `job audit key after head HEAD key KEY`; each record carries an HMAC-SHA256 tag (`mac`) under the current key, and the key is replaced by a hash of itself after every record, so the key in memory cannot make tags for earlier records. The first record after a start says `"epoch": true`. `--key HEAD:KEY` (from the log) lets `--verify` check the tags of the records from that start on; a journal rewritten by someone without the printed key fails there even when its links are consistent. Records written before the links began are counted apart, and rotation deletes old files beyond `keep_files` unless `keep_files = 0` is set in the `[audit]` section, which keeps them all. A request's intent and result share one seq, so `--head SEQ:HEX` holds when any record with that seq has that head after it. `--journal DIR` checks a copy of the journal directory, fetched from another machine, with this machine's `job`: that is how a witness compares a machine's journal with the head it kept last time, without trusting the machine's own program.

## When no service runs

```sh
job run -- make
job service stop
```

On a fresh account the first command starts the service and says so once on standard error: `[job] started the job service on demand (level 1): state ~/.local/state/job, it ends 30s after the last Job`. The service ends 30 seconds after the last Job has ended and the last client has disconnected; the next command starts it again and finds everything it recorded. Held Jobs and Jobs in a paused Queue do not keep it running; they wait in their records, and `job release` or `job queue resume` starts it again. `idle = "10m"` under `[service]` in the configuration changes the period.

`job service stop` ends it on purpose and names the Jobs that keep running; until a command starts the service again they run without time limits or watching. If the service crashes while Jobs run, their supervisors start it again.

A command run inside a Job never starts the service: a Job sees `JOB_ID`, and its own `job` commands wait for the service up to 15 seconds. A command that is PID 1 of a container refuses to start one, because the service would end with it; run the container with an init, or run `jobd` as its main process.

If a connection ends without an answer, `job` repeats requests that only read, and submissions, which it gives an automatic idempotency key; anything else that changes something is reported as possibly carried out and not repeated.

Not available while the service starts on demand: the metrics listener and a shared socket group. `job host` lists them. See the [administration guide](administration.md#3-the-service-and-its-delegated-cgroup) for the levels and how to choose one.

## A system service

```sh
job --system list
JOB_SYSTEM=1 job submit -- make
```

`--system`, written before the command, selects the system service of the host instead of your own user service for one invocation; `JOB_SYSTEM=1` does the same for everything in an environment. Your account must be admitted to that service. `--user`, written in the same place, is the opposite: it selects your own user service even where job would otherwise take the system service, and the two exclude each other. See the [administration guide](administration.md#3-the-service-and-its-delegated-cgroup).

Where `/usr/share/job/manifest.pub` exists, the system service uses a service declaration under `/etc/job/services` or `/etc/job/rules.toml` only when it is listed with its digest in `/etc/job/manifest` and that manifest carries a valid signature by the key. `job config sign --key FILE --sequence N` signs the current files, `job config verify` checks them, and a manifest older than the newest one the service has seen is refused.

## Help and completion

```sh
job help
job queue set --help
job completion bash > ~/.local/share/bash-completion/completions/job
job completion fish > ~/.config/fish/completions/job.fish
job completion zsh > ~/.zfunc/_job    # with fpath+=(~/.zfunc) before compinit in ~/.zshrc
```

`make install` installs the completion files already; the commands above are for a manual setup. Completion offers commands, options and listed values without the service, and asks the service briefly for what it holds: each command is offered only the Jobs it accepts, so `job release` offers held Jobs and `job attach` running Jobs with a terminal, and in fish and zsh each Job shows its state and the start of its command. Queues, Groups, execution profiles, scheduling classes, labels, hosts and attempts are offered the same way. Details are in [commands, shells and waiting](cli-execution.md#completion).

## Where to read on

- [Capability matrix](capabilities.md): what needs what, and what is not available.
- [Operating the service](operations.md), [metrics](metrics.md), [reliability](reliability.md) and [performance](performance.md).
- [Security model](security.md).
- [Administration guide](administration.md) and [migration guide](migration.md).
- [Release notes](release-notes.md).
- Manuals `job(1)`, `job.conf(5)`, `job(7)` and `jobd(8)`.
