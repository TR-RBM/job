# <img src="docs/logo.png" alt="The logo of job: a tree that grows upwards from one root, with running and ended Jobs on its branches" width="40" height="40" align="top"> job

[![CI](https://github.com/TR-RBM/job/actions/workflows/ci.yml/badge.svg)](https://github.com/TR-RBM/job/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/TR-RBM/job)](https://github.com/TR-RBM/job/releases/latest)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)
[![Platform: Linux](https://img.shields.io/badge/platform-Linux%20x86--64%20%7C%20ARM64-lightgrey)](docs/administration.md)

**job is a process and workload manager for Linux that keeps every process it starts in one tree.**

A Job is a command with every process it starts. Each Job has a starter, the limits you set and, once it has ended, an exit status. A service holds the Job, so the Job runs on when you close the terminal and when the service restarts. job shows what a Job printed, how it ended and who changed it, whether you started it a minute or a month ago.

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

The tree grows upwards. Groups and Queues are the branches you name. Jobs grow on the Queues, and the processes of a Job grow on the Job. An ended Job stays on its branch with its outcome for a day after a success and a week after anything else, unless you set other times.

Four rules follow from this:

- **Every process belongs to a Job.** A process that a Job starts is part of that Job, and a signal, a limit or a cancellation reaches all of them.
- **A Job keeps its history.** What a Job printed, how it ended, every new attempt and every change stay with the Job as long as it is kept, also after a crash of the service.
- **You decide, job adds nothing unasked.** `job run -- make` runs `make` with no limit, no sandbox and no reservation. Each control is an option on the Job or a setting on its Queue or Group.
- **One service for people and for programs.** A person at the terminal, a script, a desktop program and a language model use the same commands and get the same answers.

## The life of a Job

```mermaid
stateDiagram-v2
    direction LR
    [*] --> waiting: job run, job submit
    waiting --> running: admitted by its Queue
    running --> ended: exit, a limit, job cancel
    ended --> waiting: job retry
    ended --> [*]: job remove
```

A Job waits until its Queue admits it: in order, by priority, by a fair share, or when a disk it needs is free. `job explain 42` says why Job 42 waits. A running Job can be suspended and limited, and `job cancel` ends a waiting Job as well. An ended Job keeps its outcome and its output, and `job retry` starts a new attempt under the same Job. [Concepts](docs/concepts.md#states) describes the ten states behind these three and what moves a Job between them.

## Who talks to job

```mermaid
flowchart LR
    person["a person"] -->|"job run, job list"| jobd
    script["a script"] -->|"job wait, --format json"| jobd
    program["a program"] -->|"client interface"| jobd
    model["a language model"] -->|"job mcp"| jobd
    jobd["jobd, the service"] -->|"starts and keeps"| jobs["Jobs and their histories"]
```

`job` is the command, `jobd` the service. A desktop program follows every change through the [client interface](docs/client-interface.md). A program inside a Job reports how far it has come and asks a question with `job report`, and every client shows it.

## How job differs

Three kinds of program do part of what job does. Service managers keep services running and boot a machine: systemd, runit, s6 and Supervisor. Command queues run what one person submits on one machine: pueue and task spooler. Cluster schedulers hand the work of many people to many machines: Slurm, HTCondor and Nomad. tmux and screen keep a terminal alive. job covers most of what they do for running work on one host and adds the order and the memory of the tree. The table shows where each one stands.

| | job | systemd | runit | s6 | Supervisor | pueue | task spooler | Slurm | HTCondor | Nomad | tmux, screen |
|---|---|---|---|---|---|---|---|---|---|---|---|
| Runs on when the terminal closes | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| Queues with a limit on how many run at once | ✓ | – | – | – | – | ✓ | ✓ | ✓ | ✓ | partly | – |
| Order of waiting work by priority, aging or fair share | ✓ | – | – | – | – | partly | partly | ✓ | ✓ | ✓ | – |
| Hold work back, then release it | ✓ | – | – | – | – | ✓ | – | ✓ | ✓ | partly | – |
| Says why a Job waits | ✓ | – | – | – | – | – | – | ✓ | ✓ | ✓ | – |
| Starts a Job only after another has ended | ✓ | ✓ | partly | ✓ | partly | ✓ | ✓ | ✓ | ✓ | partly | – |
| Every attempt kept under the same Job, with its own output and outcome | ✓ | – | – | partly | – | – | – | partly | partly | partly | – |
| Limits on CPU, memory and I/O, changeable while it runs | ✓ | ✓ | – | – | – | – | – | partly | partly | partly | – |
| Namespaces, seccomp, read-only root | ✓ | ✓ | – | partly | – | – | – | partly | partly | ✓ | – |
| Network per Job: none, a proxy, a WireGuard tunnel, a bandwidth cap | ✓ | partly | – | – | – | – | – | – | partly | partly | – |
| A terminal to detach from and return to | ✓ | – | – | – | partly | – | – | – | – | – | ✓ |
| A program reports progress and asks a question, every client shows it | ✓ | – | – | – | partly | – | – | – | partly | – | – |
| Runs work on another host | ✓ | – | – | – | – | – | – | ✓ | ✓ | ✓ | – |
| Starts at a time of day | – | ✓ | – | – | – | ✓ | – | ✓ | ✓ | partly | – |
| Keeps a service running and starts it again when it ends | experimental | ✓ | ✓ | ✓ | ✓ | – | – | – | – | ✓ | – |
| Boots the machine as process 1 | experimental | ✓ | ✓ | ✓ | – | – | – | – | – | – | – |
| Runs on macOS | – | – | ✓ | partly | ✓ | ✓ | ✓ | – | ✓ | partly | ✓ |

✓ means offered, – means not offered as far as the documentation of each program shows, partly is explained below. The documentation was read on 2026-12-15 for systemd and pueue and on 2026-12-17 for the others:

- systemd: `systemd.exec(5)`, `systemd.resource-control(5)` and `systemd-run(1)`. It can cut a unit off the network or move it into a prepared network namespace, but has no proxy and no bandwidth cap per unit.
- runit: its [pages](https://smarden.org/runit/) for `runsv`, `sv` and `chpst`. A service names what it needs by starting it in its own `run` script. `chpst` sets the limits of a process before it starts; a control group is written by hand in the `run` script.
- s6 with s6-rc and s6-linux-init: their [pages](https://skarnet.org/software/). s6 keeps a list of the last ends of a service without their output, can give a service a process namespace of its own, and asks for a POSIX system without naming macOS.
- Supervisor: its [documentation](https://supervisord.org/). Programs start in the order of a number, `supervisorctl fg` connects to the output and input of one program, and a program can send messages to listener programs, not to a person.
- pueue: its [README](https://github.com/Nukesor/pueue#features) and [wiki](https://github.com/Nukesor/pueue/wiki/Get-started). The order of waiting tasks is changed by hand.
- task spooler: its [home page](https://viric.name/soft/ts/) and manual page. The order of waiting tasks is changed by hand.
- Slurm: the manual pages of [`sbatch`, `scontrol`, `squeue` and `sacct`](https://slurm.schedmd.com/man_index.html), `cgroup.conf` and `job_container.conf`. A requeued job keeps a record per run and writes one output file. Control groups bound cores, memory and devices, not I/O, and little of it changes on a running job. A job can get a private `/tmp`.
- HTCondor: its [manual](https://htcondor.readthedocs.io/en/latest/). It keeps a record per run of a job. Control groups bound memory and CPU share, and a change reaches a job when it starts again. A job can get process and mount namespaces, a network of its own only in a container, and `condor_chirp` lets it report progress, not ask.
- Nomad: its [documentation](https://developer.hashicorp.com/nomad/docs). Its batch queue is experimental and bounds placing, not running. A job is stopped and started, not held. Restarts are events of one allocation. CPU and memory are bounded, not I/O, and a change is a new version of the job. Network modes and a proxy exist, no tunnel and no bandwidth cap. Tasks are ordered within one group, not between jobs. Recurring times only. On macOS it runs without its isolating driver.

Slurm, HTCondor and Nomad reach another host through their own service on every machine and need a controller; job needs job and SSH on the other host. Slurm and HTCondor are built for a cluster and can be set up on one machine; Slurm then still needs its controller, its node service and an authentication service.

job keeps services running only on a machine it has booted, which is experimental. For work at a time of day, use a systemd timer or pueue, and for a cluster of machines, Slurm or HTCondor.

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

Every [release](https://github.com/TR-RBM/job/releases/latest) has packages for Debian and Ubuntu, Fedora, Arch Linux and an archive for any Linux on x86-64 and ARM64. From source, with Rust 1.100 or later:

```sh
make build
make install PREFIX=$HOME/.local
job doctor
```

`job doctor` checks the host and says what to change. [Administration and installation](docs/administration.md) covers the packages, the service manager and the cgroup that enforced limits need.

## Where job is heading

Today job runs and keeps the work of one user, or of a Unix group, on one host and on hosts reached over SSH. job is built to become the system manager of a Linux machine: the same tree then holds its services and its logins, and job starts and stops the machine. The service runs at one of four levels, and each level keeps what the level before it does.

| Level | Who starts the service | What the level adds |
|---|---|---|
| 1, on demand | the first `job` command | nothing to set up; the service ends when it is idle |
| 2, user service | a service manager, for one user | a service that stays between Jobs |
| 3, system service | the system's service manager | one service that the members of a Unix group share |
| 4, machine (experimental) | the kernel, as process 1 | the boot, services and logins as Jobs, an ordered shutdown |

At level 4 `job-init` is process 1. It mounts the file systems, runs the boot steps you declare, and starts the rest:

```mermaid
flowchart TB
    kernel["Linux kernel"] -->|"starts as process 1"| init["job-init"]
    init -->|"starts and restarts"| broker["job-broker<br/>the one privileged helper"]
    init -->|"starts and restarts"| console["console login"]
    broker -->|"starts without privileges"| jobd["jobd, the service"]
    broker -->|"starts for each password check"| auth["job-auth"]
    jobd -->|"starts as Jobs"| services(["services<br/>with restart and dependencies"])
    jobd -->|"starts as a Job"| sessions(["each SSH login session"])
    jobd -->|"starts as Jobs"| yours(["your Jobs"])
```

A box is a program, a rounded box a group of Jobs. A service of the machine and a login are Jobs like any other: they have a history, limits and a place in the tree. Level 4 has run in test virtual machines only, not on hardware.

`main` holds the development state between releases and may contain errors; the last release is [v0.1.0](https://github.com/TR-RBM/job/releases/latest). Running and keeping work as a service is the tested core and works without the parts below. These parts are experimental, largely untested and off until configured: level 4 with its programs `job-init`, `job-broker`, `job-auth` and `pam-job`, `job mcp` with the mandates a person grants a language model, the management channel with its portal and domains, root file system images and A/B system images. `make install` and the packages install none of the machine programs.

## Documentation

The [map of the documentation](docs/README.md) orders the pages by the questions a reader has. [Concepts](docs/concepts.md) defines every term, and the [user guide](docs/user-guide.md) leads through the pages in order. A program or a language model starts with the [page for programs](docs/for-programs.md).

[CONTRIBUTING.md](CONTRIBUTING.md) says how to build, test and submit changes, and [SECURITY.md](SECURITY.md) how to report a vulnerability. job is licensed under Apache-2.0, in [LICENSE](LICENSE).
