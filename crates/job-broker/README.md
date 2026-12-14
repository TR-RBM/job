# job-broker

## What it does

The one privileged process between job-init and jobd. Started by job-init as root in place of jobd, it hands jobd its state directory (made 0700) and runtime directory, changing the owner of those two directories only, through descriptors opened without following links, and its delegated cgroup tree, starts jobd as the user `jobd` with no capabilities and `no_new_privs`, and then carries out a closed set of acts that jobd asks for over a private socket: starting a Job's supervisor as root, signalling a process that belongs to a Job's cgroup or is a supervisor, and removing `/run/user/UID` after a uid's last session: emptied by a child running as that uid, the empty directory removed as root. It checks every request itself (paths under the state directory and the delegated tree, the target's cgroup and start time) and never takes jobd's word for them. When jobd ends, it ends with jobd's status, so job-init's supervision, readiness and watchdog apply as before.

## How to test

Unit tests: `cargo test -p job-broker`. As part of a machine only in a test virtual machine whose process 1 is job-init, never on a host in use.
