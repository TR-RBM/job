# services

## What it does

The services of a machine whose process 1 is job-init: declarations read from the directory job-init names, the order of their starts by `requires`, `after` and `wait_for`, each start as a Job in the queue `services`, restart with a growing delay and a start limit, the user and capabilities a service runs with (`user = "dynamic"` gives it a uid from the dynamic pool, chosen at each start, with no capabilities; `state_directory = "NAME"` gives it `/var/lib/NAME`, owned by the uid it runs as at each start; `listen` gives it UDP, TCP and unix sockets bound before it drops its privileges and passed as `LISTEN_FDS`); `x service NAME show` names the main process's account, its permitted capabilities (the effective set beside them when it differs, and ambient ones when there are any), no_new_privs and seccomp from its /proc status), the state file job-init's boot screen reads, and the answers of `job system list|status|start|stop|restart|enable|disable|reset`. `job system start NAME` and `job system restart NAME` read `NAME.toml` again, so a file written or changed after jobd started is used without a reboot; a running service keeps its declaration until it is restarted.

## How to test

Unit tests: `cargo test -p job services`. As the services of a machine only in a test virtual machine whose process 1 is job-init, never on a host in use.
