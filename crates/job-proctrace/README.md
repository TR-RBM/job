# job-proctrace

## What it does

Reports to a service that has no privileges of its own every new process, every change of program and every ended process of its Jobs, so that the service can record which process started which. Run once as root, `job-proctrace attach TREE UID` loads three small programs into the kernel, one for each of the kernel's tracepoints `task_newtask`, `sched_process_exec` and `sched_process_exit`, and a ring buffer of 1 MiB that the programs write their reports to. The program then ends: the kernel keeps reporting, and nothing privileged stays running.

A report is 64 bytes: the time since the start of the machine, the cgroup of the process, the kind of step, the process ID and the kernel's start time of the process, the 16 bytes the kernel keeps as the name of the task, and, for a new process, the ID and start time of the process that started it, or, for an ended one, its exit status. A step is reported only for a process in a cgroup below `TREE/jobs`. A new process is also reported when the process that starts it is below `TREE` outside the Jobs, which is how the first process of a Job, started by its supervisor, gets its start. A new thread is not a new process and is not reported. The end of a process is reported when its last thread ends; on a kernel whose tracepoint does not say that, the end of the first thread of a process is reported as its end.

The kernel counts each report it sent and each one it could not put into the buffer because the reader was behind. `job-proctrace show TREE` prints both counts.

The programs, the buffer and the counts are kept by five files under `/sys/fs/bpf/job-proctrace/NAME`, where `NAME` is the path of `TREE` with every character that is not a letter or digit replaced by `_`. `reports` and `counts` belong to user `UID`, whose processes may read them; this needs Linux 5.19 or later where `kernel.unprivileged_bpf_disabled` is not 0. Only one process reads the buffer, and that is the service: a second reader would take reports away from it. If no BPF file system is mounted at `/sys/fs/bpf`, `attach` mounts one. `job-proctrace detach TREE` removes the five files, which ends the reporting.

The programs read fields of the kernel's `task_struct`. Where they lie is taken from the type data the running kernel publishes in `/sys/kernel/btf/vmlinux`, so `attach` fails on a kernel built without it. The kernel lets a program read that structure only when the program declares a licence compatible with the GPL; the three programs declare "Dual MIT/GPL", and the rest of job stays under Apache-2.0.

It must run in the initial cgroup namespace, because the kernel finds the Jobs by how many levels their cgroups lie below the root of the hierarchy.

The library half of the crate is what the service uses: opening the buffer, waiting for reports and reading them.

## How to test

`cargo test -p job-proctrace` checks the programs as data: that every jump lands ahead and inside the program, that only a new task is also reported from the tree outside the Jobs, that the cleared stack is as long as a report, and that a report is read back field by field. Attaching needs root and changes the machine, so it is run only in a test virtual machine: `job-proctrace attach` on the tree of a service, a Job whose processes are known, and `job history` of that Job.
