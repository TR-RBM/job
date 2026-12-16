# What you can do

Each line names a task, shows how it looks, and links to the page that explains it in full. Everything after the first two rows is optional and off until asked for.

## Running and following work

| Task | For example | Described in |
|---|---|---|
| Run a command and wait, or submit it and leave | `job run -- make`, `job submit -- make` | [Commands, shells and waiting](cli-execution.md) |
| Wait for one Job or several, with a time limit | `job wait 42`, `job wait 42-45 --timeout 10m` | [Commands, shells and waiting](cli-execution.md) |
| Read output while it is written, stdout and stderr apart | `job logs --follow 42`, `job logs 42 --stream stderr` | [Output recording and live clients](output-recording.md) |
| Limit how much output is kept | `job run --output-tail 4M -- make` | [Output recording and live clients](output-recording.md) |
| Work in a program that keeps its terminal | `job run --pty -- bash`, `job attach 42` | [User guide](user-guide.md) |
| Hold a Job, change it, release it, retry it | `job create -- make`, `job edit 42 -- make all`, `job release 42`, `job retry 42` | [User guide](user-guide.md) |
| Cancel, signal, suspend and continue | `job cancel 42`, `job signal -s HUP 42`, `job suspend 42` | [Cancel Jobs and collections](cancellation.md) |
| Act on many Jobs at once | `job cancel 1-10`, `job release 1,4,7-9`, `job cancel --dry-run 1-10` | [Commands, shells and waiting](cli-execution.md) |
| Delete records that are no longer needed | `job remove 1-10` | [Removing execution records](record-removal.md) |
| Run on another host over SSH | `job run --on user@host -- make` | [User guide](user-guide.md) |
| Say from inside a Job how far it has come, or that it waits for an answer | `job report --done 3 --total 10 --unit files`, `job report --question "Replace?" --choice yes --choice no` | [User guide](user-guide.md#report-from-inside-a-job) |

## Finding out what happens and why

| Task | For example | Described in |
|---|---|---|
| List Jobs, including ended ones, by state or label | `job list --all --state failed`, `job list --label team=build` | [Commands, shells and waiting](cli-execution.md) |
| See one Job with its attempts | `job show 42`, `job attempts 42` | [User guide](user-guide.md) |
| See which process of a Job started which, also after the starter ended | `job history 42` | [User guide](user-guide.md#which-process-started-which) |
| Ask why a Job waits, or where a setting comes from | `job explain 42`, `job explain development/builds` | [Admission ordering](scheduling.md) |
| Follow state changes as they happen | `job events --follow` | [Operating the service](operations.md) |
| See who changed what | `job audit` | [Reliability](reliability.md) |
| Check the host and the service | `job doctor`, `job host` | [Operating the service](operations.md) |
| Read answers from a script | `job list --format json`, `job list --format tsv` | [Commands, shells and waiting](cli-execution.md) |

## Organizing and ordering work

| Task | For example | Described in |
|---|---|---|
| Build a tree of Queues and Groups, with labels | `job group create development`, `job queue create development/builds` | [User guide](user-guide.md) |
| Stop new starts or new submissions for a subtree | `job queue pause development/builds`, `job group close development` | [User guide](user-guide.md) |
| Limit how many Jobs run at once | `job queue set development/builds --max-running 4` | [User guide](user-guide.md) |
| Move a waiting Job to another Queue | `job move 42 --queue development/tests` | [Commands, shells and waiting](cli-execution.md) |
| Order waiting work by priority, aging, strict order or fair share | `job submit --priority 100 -- make` | [Admission ordering](scheduling.md) |
| Let Jobs that use the same disk run one after another | `job submit --device fs:1a2b -- rsync -a src/ /mnt/backup/` | [Admission ordering](scheduling.md#holds) |
| Name a set of settings once and reuse it | `job submit --execution-profile build@2 -- make` | [Execution profiles and scheduling classes](execution-profiles.md) |

## Resources

| Task | For example | Described in |
|---|---|---|
| Reserve, limit and weight CPU, memory and device I/O | `job run --memory-max 4G --cpu-limit 2 -- make` | [Resource requests and controls](resources.md) |
| Give a Queue or Group a shared ceiling, or defaults for its Jobs | `job queue set development/builds --job-memory-max 4G` | [Resource requests and controls](resources.md) |
| Change limits while work runs | `job update 42 --memory-max 8G` | [Resource requests and controls](resources.md) |
| Hold new starts while the host is under pressure | rules in the service configuration | [Pressure observation and admission](pressure.md) |
| Choose CPUs, a NUMA policy and process limits | `job run --cpu-affinity 0-3 --rlimit nofile=1024 -- make` | [CPU placement, NUMA and process limits](process-controls.md) |

## Containment

| Task | For example | Described in |
|---|---|---|
| Forbid gaining privileges, drop capabilities, refuse system calls | `job run --no-new-privs yes --cap-drop all --seccomp-deny ptrace -- cmd` | [no_new_privs, capabilities and seccomp](security-controls.md) |
| Limit where a Job may write | `job run --confine -- cmd` | [Security model](security.md) |
| Give a Job its own namespaces, a read-only root, a private tmp | `job run --namespaces user,mount,pid --root read-only --private-tmp yes -- cmd` | [Namespaces, read-only root and private tmp](isolation.md) |
| Cut a Job off from the network, or send it through a proxy or a tunnel | `job run --net none -- cmd` | [Networks, their boundaries and proxy credentials](networking.md) |
| Send everything a Job sends through Tor, and nothing any other way | `job run --net socks5://127.0.0.1:9050 -- curl https://check.torproject.org/api/ip` | [Example: a Job whose traffic goes through Tor](networking.md#example-a-job-whose-traffic-goes-through-tor) |
| Use a network the administrator prepared and named | `job run --net profile:updates -- cmd`, `job net list` | [Networks, their boundaries and proxy credentials](networking.md) |
| Cap bandwidth for a Job or a Queue | `job run --bandwidth 10Mbit -- cmd` | [Networks, their boundaries and proxy credentials](networking.md) |

What these controls protect against, and what they do not, is in the [security model](security.md). In short: every client admitted to the service has equal control, and two Jobs of the same Unix user are not protected from each other by default.

## Running the service

| Task | For example | Described in |
|---|---|---|
| Install, start under a service manager, delegate a cgroup | `make install`, `jobd` | [Administration and installation](administration.md) |
| Configure the service | `job config check FILE`, `job config show` | `job.conf(5)`, [Administration and installation](administration.md) |
| Share one service with a Unix group | `[socket] group` in the configuration | [Administration and installation](administration.md) |
| Back up and restore the state, or convert it from an earlier version | `job state backup --source DIR --destination DIR` | [State migration and restoration](migration.md) |
| Know what survives a crash or a restart | | [Reliability](reliability.md) |
| Know how fast it is and what bounds it | | [Performance](performance.md) |
| Feed Prometheus or node_exporter | `job metrics`, `[metrics] listen` in the configuration | [Metrics](metrics.md) |
| Count what each Job sends and receives over the network | `job-netcount attach /sys/fs/cgroup/job "$(id -u USER)"`, as root, with USER the user the service runs as | [Administration and installation](administration.md#network-traffic-per-job-optional) |
| Submit safely from a script that may repeat itself | `job submit --idempotency-key build-1234 -- make` | [Reliability](reliability.md) |
| Use job from another program | a diagnostic summary, a command policy file, a hook | [Automation](integrations.md) |
| Write a program that shows and steers the service while it runs | one connection: a snapshot, then every change as it happens, listings, output, and job's commands as words | [Client interface](client-interface.md) |

The [capability matrix](capabilities.md) says for each capability how to request it, what it needs from the host, what happens when the host lacks it, and where it is tested. It also lists what is not available. The [release notes](release-notes.md) say what is new, what changed incompatibly, and the [known limits](release-notes.md#known-limits) of this release.
