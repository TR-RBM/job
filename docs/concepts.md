# Concepts

Every page of this documentation uses the terms below in the sense given here, and defines none of them again. Each entry names the broader kind, what sets the term apart within it, and where it matters an example and a case it does not cover. `job(7)` says the same in the form of a manual page.

## Objects

**Job.** One execution of one command, with its arguments, environment and working directory, that the service keeps a record of. Its number is never used again, also after the Job is removed. A command started with `job run` or `job submit` is a Job; a process that the command starts is part of the Job, not a Job of its own.

**Attempt.** One run of a Job. `job retry` and an automatic retry run the same Job again as a new attempt under the same number; each attempt keeps its own specification, result and output. A Job that never ran has one attempt that has not started.

**Queue.** A collection of Jobs. Every Job belongs to exactly one Queue; a Job submitted without one belongs to the Queue `default`. A Queue without settings organizes and does nothing else.

**Group.** A collection of Queues and Groups. Groups form a tree whose root is the root Group. A Group of job is not a Unix group, a process group or a kernel cgroup.

**Collection.** A Queue or a Group, where a statement holds for both.

**Path.** The name of a Queue or Group in the tree, such as `development/builds`. Renaming or moving an object keeps its identity.

**Label.** A key and a value on a Job, Queue or Group, such as `team=build`. A label classifies; scheduling and every other policy ignore it, and it is not inherited.

```mermaid
flowchart TD
    root["root Group"] --> default["Queue default"]
    root --> dev["Group development"]
    dev --> builds["Queue development/builds"]
    builds --> j42["Job 42"]
    j42 --> a1["attempt 1"]
    j42 --> a2["attempt 2, after job retry"]
```

## States

A Job is in one of ten states. The first six are passages, the last four are outcomes; an outcome does not change, and a new attempt starts again at `queued`.

| State | The Job | Next |
|---|---|---|
| `held` | waits for `job release` and can still be edited | `queued`, `cancelled` |
| `queued` | waits for admission | `starting`, `cancelled` |
| `starting` | is being started by its supervisor | `running` |
| `running` | runs | `suspended`, `stopping`, an outcome |
| `suspended` | is frozen through its cgroup and keeps its memory and its place | `running`, `stopping` |
| `stopping` | has been asked to end and is ending | an outcome |
| `succeeded` | ended with exit status 0 and was not stopped | |
| `failed` | ended otherwise, or could not start | |
| `cancelled` | was cancelled, before or while it ran | |
| `lost` | had a confirmed start, and then neither a result nor an exit status was found, for example after a reboot | |

```mermaid
stateDiagram-v2
    direction LR
    [*] --> held: job create
    [*] --> queued: job submit, job run
    held --> queued: job release
    held --> cancelled: job cancel
    queued --> cancelled: job cancel
    queued --> starting: admitted
    starting --> running
    running --> suspended: job suspend
    suspended --> running: job continue
    running --> stopping: job cancel
    suspended --> stopping: job cancel
    running --> succeeded: exit status 0
    running --> failed: other exit or signal
    stopping --> cancelled
    running --> lost: supervisor gone, no result
```

A time limit, a deadline and a write budget stop a Job too; how, and with which outcome, is in [commands, shells and waiting](cli-execution.md). A Job with `--preemptible` that the service stops for a waiting Job of higher priority ends as `cancelled` and is started again as a new attempt.

## Processes

**Service.** The program `jobd`, which accepts requests on a Unix socket, keeps the records and starts supervisors. One service belongs to one user, or to the members of a Unix group, or runs for the whole system.

**Supervisor.** The process that the service starts for each running attempt and that runs the command. The supervisor, not the service, holds the command, its output and its terminal, so a Job keeps running while the service restarts. It also collects the Job's processes whose parent ended.

**Workload.** The processes of one attempt: the command and everything it starts, kept in the cgroup of the Job.

**State directory.** The directory where the service keeps its records: the state log with the Jobs, their output, the receipts and the journals. Its place is in [administration](administration.md).

## Scheduling

**Admission.** The step in which the service lets a waiting Job start. Without settings, Jobs start in the order they arrived, and a Job that cannot start yet does not hold back one that can. The optional rules are in [admission ordering](scheduling.md).

**Priority.** A number from -1000 to 1000 that orders waiting Jobs. It does not change how the kernel divides CPU or I/O between running Jobs.

**Hold.** A name that two running Jobs never share, given with `--device NAME`, such as `fs:1a2b` for a disk. A hold orders Jobs and nothing else: it does not lock the disk it is named after. See [holds](scheduling.md#holds).

**Scheduling class.** A named priority with a revision. **Execution profile.** A named set of defaults, such as requests, limits and a class, with a revision. A Job records the revision it used. See [execution profiles and scheduling classes](execution-profiles.md).

## Resources

Four ideas are kept apart; [resource requests and controls](resources.md) has the options.

**Request.** An amount that admission counts, such as `--memory-request 1G`. It reserves nothing in the kernel and guarantees nothing.

**Limit.** A ceiling the kernel enforces through the Job's cgroup, such as `--memory-max 1G` or an I/O rate per device. A Job with a finite memory limit is ended as a whole when its memory runs out.

**Weight.** A share relative to the siblings under contention, such as `--cpu-weight 200`. It is not a percentage of the host.

**Measurement.** What a Job used, as its live figures while it runs and in its result at the end.

**Domain.** The cgroup of a Queue or Group whose own limit or weight covers its whole subtree. A collection without such a setting has none; a `--job-` setting gives each Job its own limit instead.

**Pressure.** The share of time the host or a Job was stalled waiting for CPU, memory or I/O, as Linux reports it. It says that work was delayed, not why. See [pressure](pressure.md).

**Monitoring mode.** A service without a delegated cgroup: it runs Jobs and measures them, enforces no limit, and says so in every answer. See [operations](operations.md#monitoring-mode).

## What a Job reports and what is kept

**Output.** What the workload writes to standard output and standard error, recorded by the supervisor as two streams, or one for a terminal, with the time of capture. A long stream keeps its beginning and its latest part.

**Report.** What a process inside a running Job says about the Job with `job report`: how far it has come, and a question it waits for an answer to. It lives in the service's memory. See [report from inside a Job](user-guide.md#report-from-inside-a-job).

**Event journal.** The record of every state change of every Job and of pauses and holds of collections, read with `job events`.

**Audit journal.** The record of every request that changed something, with the caller, read with `job audit`. It is the watcher beside the service's power over every process it starts.

**Receipt.** The record a removal or a cancellation leaves after the Jobs it touched are gone: which ones, by whom and when, without command, environment or output.
