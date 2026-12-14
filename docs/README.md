# Documentation of job

job connects a command with the process that runs it and the record of what it did, and keeps that connection when you leave, when the service restarts and after the command ends. The pages below are ordered by the questions a reader asks, one after another; [concepts](concepts.md) defines every term they use.

```mermaid
flowchart LR
    arrive["Arrive"] --> use["Use"] --> understand["Understand"] --> lookup["Look up"]
    lookup --> operate["Operate"]
    lookup --> connect["Connect"]
    operate --> reference["Reference"]
    connect --> reference
```

## Arrive

- [README](../README.md): what job is, the idea behind it, and where it is heading.
- [What you can do](tasks.md): every task with an example and the page that describes it.
- [Administration and installation](administration.md): the host, the service and its cgroup.

## Use

- [User guide](user-guide.md): one path through everything a person does with job, with links to the topic pages.
- [Commands, shells and waiting](cli-execution.md): `run`, `submit`, `wait`, exit statuses, sets of Jobs, completion.

## Understand

- [Concepts](concepts.md): Job, attempt, Queue, Group, the ten states, supervisor, request, limit, weight, hold, report.
- [Security model](security.md): who is trusted, what the service protects and what it does not.

## Look up

| Topic | Page |
|---|---|
| Output, its limits and live readers | [output recording](output-recording.md) |
| Cancelling and removing | [cancellation](cancellation.md), [record removal](record-removal.md) |
| Order of waiting work, holds | [admission ordering](scheduling.md), [execution profiles and scheduling classes](execution-profiles.md) |
| CPU, memory, I/O | [resource requests and controls](resources.md), [CPU placement, NUMA and process limits](process-controls.md) |
| Pressure | [pressure observation and admission](pressure.md), [comparing pressure policies](pressure-benchmark.md) |
| Containment | [no_new_privs, capabilities and seccomp](security-controls.md), [namespaces, read-only root and private tmp](isolation.md) |
| Network | [networks, their boundaries and proxy credentials](networking.md) |
| What each capability needs and where it is tested | [capability matrix](capabilities.md) |

## Operate

- [Operating the service](operations.md): events, queue depth, health, monitoring mode.
- [Reliability](reliability.md): what survives a crash, idempotency keys, the audit journal.
- [State migration and restoration](migration.md): backup, restore, conversion between versions.
- [Performance](performance.md) and [metrics](metrics.md).

## Connect

- [For programs](for-programs.md): where a program or a language model finds the grammar, the protocol and the answers of job.
- [Client interface](client-interface.md): the protocol for programs that show and steer the service while it runs.
- [Automation](integrations.md): the diagnostic summary, the command policy, the hook.
- [Integration interface](integration-interface.md): external integrations of the service.

## Reference

- [Syntax reference](reference/syntax.md): every command and option, generated from the program.
- Manual pages: `job(1)`, `job.conf(5)`, `job(7)`, `jobd(8)`.
- [Release notes](release-notes.md).

## The questions these pages answer

Each question has its answer in one place. A question without a place here is a gap in the documentation; a page that answers none of them has no reason to exist.

| Question | Answered in |
|---|---|
| What is job, and what does it not do? | [README](../README.md) |
| How do I install it and start the service? | [administration and installation](administration.md) |
| How do I run a command so that it goes on when I leave? | [user guide, run and submit](user-guide.md#run-and-submit) |
| How do I wait for a Job from a script, and what does its exit status mean? | [commands, shells and waiting](cli-execution.md#wait-without-replaying-output), [exit statuses](cli-execution.md#exit-statuses) |
| Where do I read what a Job printed? | [output recording](output-recording.md#execution-and-reading) |
| Why does my Job wait? | [admission ordering, explain decisions](scheduling.md#explain-decisions) |
| How do I keep two Jobs off the same disk at the same time? | [admission ordering, holds](scheduling.md#holds) |
| How do I hold a Job to a CPU or memory limit, also while it runs? | [resource requests and controls](resources.md) |
| How do I stop, suspend or cancel work, and what stays afterwards? | [cancellation](cancellation.md), [record removal](record-removal.md) |
| How does a program inside a Job show how far it has come? | [user guide, report from inside a Job](user-guide.md#report-from-inside-a-job) |
| How do I keep a Job off the network, or send it through a proxy? | [networking](networking.md#what-each-setting-gives-a-job) |
| What do the containment options protect against, and what not? | [security model](security.md#what-it-does-not-protect), [isolation](isolation.md#what-they-do-not-do) |
| What happens to running Jobs when the service crashes or restarts? | [reliability](reliability.md#what-survives-a-crash-of-the-service) |
| What does `lost` mean? | [reliability](reliability.md#what-lost-means) |
| Who may use a service, and who changed what? | [administration, sharing the socket](administration.md#sharing-the-socket-with-a-unix-group), [reliability, the audit journal](reliability.md#the-audit-journal) |
| How do I back up the state or move it to a new version? | [migration](migration.md#back-up-and-restore) |
| How does a program follow and steer the service? | [client interface](client-interface.md) |
| Where does a language model find what job accepts? | [for programs](for-programs.md) |
| What does this host offer, and what is missing? | [capability matrix](capabilities.md), `job doctor` |
