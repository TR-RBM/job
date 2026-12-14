# The service on demand

## What it does

`mod.rs` is the client's side of a service started on demand. It derives the client's level from the configuration (`level` under `[service]`, and `--system`), connects to its own socket and to the one `service.json` names, and when neither answers and the level allows it, takes `start.lock`, tries `daemon.lock`, binds its socket, connects to it, starts `jobd --on-demand` detached with the socket, a readiness pipe and the lock, and waits for readiness after writing its request. A start that fails is reported with the error lines the service wrote to `service.log`. A client inside a Job of the same state directory waits for a service instead, and a client that is PID 1 of its PID namespace refuses.

`inside` finds whether a process runs inside a running Job of a given state directory: by `JOB_ID` and that Job's record, by a supervisor of that directory among its ancestors, by a PID 1 that is a Job's init, and by a cgroup that belongs to such a Job.

`spawn` starts the service with everything prepared before the fork: detached by a double fork for a client, or by `clone(CLONE_PARENT)` for a supervisor, so that the service is not the supervisor's descendant; the child only makes async-signal-safe calls until it executes the program.

`restart` is the supervisor's side: a thread that watches the process `service.json` names and the state directory, and, when that process has ended and `service.json` is still there, starts the service again under `start.lock` from the binary recorded there, with a growing delay after a failure; and the attempt a supervisor makes when its Job ends and its `Done` finds no service.

`stop` is `job service stop`: it names the running Jobs and sends `SIGTERM` to the service `service.json` names.

## How to test

`cargo test --test on_demand` through job. Each case runs private services in a fresh state and runtime directory and starts them through the client: races of 2, 8 and 64 clients, the first-start line, the session and `service.json`, the idle exit and what keeps a service, a client at each step of the exit, a silent connection, `kill -9` with Jobs running and the restart by a supervisor, a client and `jobd` inside a Job, `JOB_ID`, a client that is PID 1 (skipped where `unshare` cannot make a user and PID namespace), clients with and without `XDG_RUNTIME_DIR`, a direct `jobd` during a start, a crash after a supervisor started and before listening, a deliberate stop, the binary path after a replacement and a removal, `job state migrate` against a starting client, repeated and unrepeated requests after a crash, the refusals, a managed `jobd`, the hook and `job remote`, a failed start, and German. The failpoints `after-service-record`, `recovery-hold`, `await-launch`, `spawn-before-listen`, `idle-before-unlink`, `idle-after-unlink`, `idle-after-drain`, `state-hold` and `request-crash` hold or end the service at the named step; a held step goes on when the test creates `failpoint-NAME` in the state directory. No unit tests.
