# Process record

## What it does

Records which process of a Job started which, for the attempts somebody asked about: those of a Job given with `--history`, from the start, and a running one from the first request for its record. The recorder begins such a record with the processes that live in the cgroup of the Job, each as `seen` with its parent, taken from `/proc`; it does so in its own thread, the only one that writes, while the request waits. The service reads the reports that the kernel programs of `job-proctrace` send for the Jobs below its cgroup tree: a new process, a change of program, an ended process. It finds the attempt a report belongs to by the cgroup of the process and appends one entry for each step to `processes.jsonl` in the directory the service keeps for the Job; a retry moves the file to the archive of the attempt. Only the service writes there, and it opens the file as a regular file only.

An entry is one line of JSON with a sequence number and the kernel's time since the start of the machine. `started` names the process and the process that started it, by its number in this record; `seen` stands for a process whose start was not reported; `runs` names the program; `ended` carries the exit status or the signal; `gap` says how many reports the kernel could not send, also those lost while the service did not run; `full` ends a record that reached 64 MiB. The first line names the Job, the attempt and the start of the machine. Entries are appended and never changed.

A process is identified by its PID together with its kernel start time, so a PID the kernel uses again is a new process. The first process of a Job is started by its supervisor, outside the Job's cgroup; the kernel reports that start for the cgroup tree, and the record joins it when the process first appears in the Job. After a restart the service reads the file of a running attempt again and goes on with the same numbers.

On a host where `job-proctrace` was not run for the service's tree nothing is recorded. The service looks for the reports again every five seconds, also after `job-proctrace` was detached and attached again. Every five seconds it also forgets the processes of an attempt that no longer runs and sent no report since; such a process stays without an end in the record.

`piece` gives the entries of an attempt from a byte position, at most a given number of bytes and only whole lines, with the position to go on from; it accepts a position only where a line begins. The client interface's `history` answers with it.

## How to test

Run tools/check through job. The unit tests of `entries` cover the entries a sequence of reports gives: a starter that ended before its child, a process whose start was not reported, a record that begins while processes live, a PID used again, a record read again after a restart, lines that could not be written, and a full record. Reading the kernel's reports needs `job-proctrace attach` as root and is run in a test virtual machine.
