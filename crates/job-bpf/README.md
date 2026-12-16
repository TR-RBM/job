# job-bpf

## What it does

Holds what the programs of job that load code into the kernel have in common. `code` has the instructions of the kernel's virtual machine as Rust values, so a program is written as a list of instructions and the build needs no further compiler. `sys` wraps the `bpf` system call: making a table or a ring buffer, loading a program, attaching it to a cgroup or a tracepoint, and keeping it as a file in the BPF file system. `tree` finds how many levels a cgroup lies below the root of the hierarchy and names the directory under `/sys/fs/bpf` where the files of one cgroup tree are kept. `ring` reads a ring buffer that kernel programs write to, and waits on it. `btf` reads the type data the running kernel publishes in `/sys/kernel/btf/vmlinux` and finds where a field lies in a kernel structure and the number of a tracepoint's type, so one build serves kernels whose structures differ.

`job-netcount` and `job-proctrace` are built on it.

## How to test

`cargo test -p job-bpf` checks how a wide value is split into two instructions, which instructions are jumps, the name of the pin directory and the level of a path outside a cgroup file system. Loading a program needs root and is tested through the two programs built on this crate, in a test virtual machine.
