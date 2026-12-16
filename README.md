# job

![The logo of job: a tree that grows upwards from one root, with running and ended Jobs on its branches](docs/logo.png)

[![CI](https://github.com/TR-RBM/job/actions/workflows/ci.yml/badge.svg)](https://github.com/TR-RBM/job/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/TR-RBM/job)](https://github.com/TR-RBM/job/releases/latest)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)
[![Platform: Linux](https://img.shields.io/badge/platform-Linux%20x86--64%20%7C%20ARM64-lightgrey)](docs/administration.md)

**job runs every program you start as a Job, keeps a record of it, and keeps it in one tree.**

A Job is a command with every process it starts. A service holds the Job, so the Job runs on when you close the terminal and when the service restarts. The record says what the Job printed, how it ended and who changed it. You find every Job again, whether you started it a minute or a month ago.

## The idea

Processes on Linux grow in a tree: every process has a parent. The tree tells you who started whom, but not why, for whom, with which limits, or what came of it. job gives that tree an order you choose and a memory.

```mermaid
flowchart BT
    root(["root Group"])
    root --> dev["Group development"]
    root --> ops["Group operations"]
    dev --> builds["Queue builds"]
    ops --> backups["Queue backups"]
    builds --> j41["Job 41: make test<br/>succeeded"]
    builds --> j42["Job 42: make release<br/>running"]
    backups --> j43["Job 43: rsync<br/>waits for the disk"]
    j42 --> p1(["cc"])
    j42 --> p2(["cc"])
    j42 --> p3(["ld"])
```

The tree grows upwards. Groups and Queues are the branches you name. Jobs grow on the Queues, and the processes of a Job grow on the Job. An ended Job stays on its branch with its outcome until you remove it.

Four rules follow from this:

- **Every process belongs to a Job.** A process that a Job starts is part of that Job, and a signal, a limit or a cancellation reaches all of them.
- **Nothing gets lost.** What a Job printed, how it ended, every new attempt and every change stay in the record, also after a crash of the service.
- **You decide, job adds nothing unasked.** `job run -- make` runs `make` with no limit, no sandbox and no reservation. Each control is an option on the Job or a setting on its Queue or Group.
- **One service for people and for programs.** A person at the terminal, a script, a desktop program and a language model use the same commands and get the same answers.

## The life of a Job

```mermaid
flowchart LR
    given["given<br/>job run, job submit"] --> waits["waits<br/>until its Queue admits it"]
    waits --> runs["runs<br/>can be suspended, limited, cancelled"]
    runs --> ended["ended<br/>outcome and output kept"]
    ended -->|job retry| waits
```

A Job waits until its Queue admits it: in order, by priority, by a fair share, or when a disk it needs is free. `job explain 42` says why Job 42 waits. [Concepts](docs/concepts.md#states) describes the ten states and what moves a Job between them.

## Who talks to job

```mermaid
flowchart LR
    person["a person<br/>job run, job list"] --> jobd
    script["a script<br/>job wait, --format json"] --> jobd
    program["a program<br/>client interface"] --> jobd
    model["a language model<br/>job mcp"] --> jobd
    jobd["jobd, the service"] --> jobs["Jobs and their records"]
```

`job` is the command, `jobd` the service. A desktop program follows every change through the [client interface](docs/client-interface.md). A program inside a Job reports how far it has come and asks a question with `job report`, and every client shows it.

## How job differs

systemd runs services and boots a machine. pueue keeps a queue of shell commands. tmux and screen keep a terminal alive. job covers most of what they do for running work and adds the order and the memory of the tree. The table shows where each one stands.

| | job | systemd | pueue | tmux, screen |
|---|---|---|---|---|
| Runs on when the terminal closes | ✓ | ✓ | ✓ | ✓ |
| Queues with a limit on how many run at once | ✓ | – | ✓ | – |
| Order of waiting work by priority, aging or fair share | ✓ | – | partly | – |
| Hold work back, then release it | ✓ | – | ✓ | – |
| Says why a Job waits | ✓ | – | – | – |
| Every attempt kept under the same Job, with its own output and outcome | ✓ | – | – | – |
| Limits on CPU, memory and I/O, changeable while it runs | ✓ | ✓ | – | – |
| Namespaces, seccomp, read-only root | ✓ | ✓ | – | – |
| Network per Job: none, a proxy, a WireGuard tunnel, a bandwidth cap | ✓ | partly | – | – |
| A terminal to detach from and return to | ✓ | – | – | ✓ |
| A program reports progress and asks a question, every client shows it | ✓ | – | – | – |
| Runs work on another host over SSH | ✓ | – | – | – |
| Starts at a time of day | – | ✓ | ✓ | – |
| Boots the machine as process 1 | experimental | ✓ | – | – |
| Runs on macOS and Windows | – | – | ✓ | ✓ |

✓ means offered, – means not offered as far as the documentation of each program shows: for systemd `systemd.exec(5)`, `systemd.resource-control(5)` and `systemd-run(1)`, for pueue its [README](https://github.com/Nukesor/pueue#features) and [wiki](https://github.com/Nukesor/pueue/wiki/Get-started), read on 2026-12-15. systemd can cut a unit off the network or move it into a prepared network namespace, but has no proxy and no bandwidth cap per unit. pueue changes the order of waiting tasks by hand.

For work at a time of day, use a systemd timer or pueue, and for a cluster of machines, a cluster scheduler such as Slurm.

## Try it

```sh
job run -- make test          # run and wait, with the output and exit status of make
job submit -- make release    # start and return; prints the Job ID, here 42
job list                      # what runs and what waits
job logs --follow 42          # read the output while it is written
job wait 42                   # wait, then return the exit status of Job 42
```

On a fresh installation the first `job` command starts the service when none runs. [What you can do](docs/tasks.md) lists every task with an example and its page.

## Install

Every [release](https://github.com/TR-RBM/job/releases/latest) has packages for Debian and Ubuntu, Fedora, Arch Linux and an archive for any Linux on x86-64 and ARM64. From source, with Rust 1.98 or later:

```sh
make build
make install PREFIX=$HOME/.local
job doctor
```

`job doctor` checks the host and says what to change. [Administration and installation](docs/administration.md) covers the packages, the service manager and the cgroup that enforced limits need.

## Where job is heading

Today job runs and keeps the work of one user, or of a Unix group, on one host and on hosts reached over SSH. The aim is a whole machine whose every process grows on one tree.

```mermaid
flowchart LR
    now["today<br/>a service for your work"] --> next["next<br/>services and logins as Jobs"]
    next --> aim["aim<br/>job as process 1:<br/>the whole machine is one tree"]
    aim -.- models["language models act<br/>within a mandate a person grants"]
```

`main` holds the development state between releases and may contain errors; the last release is [v0.1.0](https://github.com/TR-RBM/job/releases/latest). Running and keeping work as a service is the tested core and works without the parts below. These parts are experimental, largely untested and off until configured: `job mcp` and mandates for language models, the management channel with its portal and domains, root file system images, A/B system images, and a machine that runs job as process 1 (`job-init`, `job-broker`, `job-auth`, `pam-job`). `make install` and the packages install none of the machine programs.

## Documentation

The [map of the documentation](docs/README.md) orders the pages by the questions a reader has. [Concepts](docs/concepts.md) defines every term, and the [user guide](docs/user-guide.md) leads through the pages in order. A program or a language model starts with the [page for programs](docs/for-programs.md).

[CONTRIBUTING.md](CONTRIBUTING.md) says how to build, test and submit changes, and [SECURITY.md](SECURITY.md) how to report a vulnerability. job is licensed under Apache-2.0, in [LICENSE](LICENSE).
