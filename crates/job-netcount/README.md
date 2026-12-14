# job-netcount

## What it does

Counts the network traffic of every Job of a service that has no privileges of its own. Run once as root, `job-netcount attach TREE UID` loads two small programs into the kernel, one for packets a socket receives and one for packets it sends, attaches them to `TREE/jobs`, and keeps one BPF map, a table in the kernel, in which the kernel adds up bytes and packets for each Job. The service's cgroup tree is `TREE`; a Job is a cgroup directly below `TREE/jobs`, and the traffic of cgroups below a Job counts for that Job. The program then ends: the kernel keeps counting, and nothing privileged stays running.

What is counted is every IP packet, IPv4 and IPv6, TCP, UDP and anything else, with the length of the packet from its IP header on. Packets on the loopback interface are left out. The map holds 16384 Jobs; when it is full the Job whose counts changed least recently gives its place to a new one and would start again at zero.

The programs and the map are kept by three files under `/sys/fs/bpf/job-netcount/NAME`, where `NAME` is the path of `TREE` with every character that is not a letter or digit replaced by `_`: `received` and `sent` hold the programs attached, `counts` is the map. `counts` belongs to user `UID`, whose processes may look a Job up in it and change nothing; this needs Linux 5.19 or later where `kernel.unprivileged_bpf_disabled` is not 0. If no BPF file system is mounted at `/sys/fs/bpf`, `attach` mounts one. The counts last until the machine restarts or `job-netcount detach TREE` removes the three files, which also ends the counting.

`job-netcount show TREE` prints the counts of every Job below `TREE` and needs no privileges beyond those of user `UID`.

The job service reads `counts` when it is asked for the live figures of a Job and reports them as `received` and `sent`; without the map both are `not_measured`.

It must run in the initial cgroup namespace, because the kernel finds a Job by how many levels its cgroup lies below the root of the hierarchy, and `attach` counts those levels from the mount point of the cgroup file system.

The library half of the crate is what the service uses: where the map lies, and how to look a cgroup up in it.

## How to test

`cargo test -p job-netcount` checks the programs as data: where each jump lands, which fields each direction adds to, and the name of the directory. Attaching needs root and changes the machine, so it is run only in a test virtual machine: `job-netcount attach` on a tree with two Jobs, traffic of a known size from one of them, and `job-netcount show` as the service's user.
