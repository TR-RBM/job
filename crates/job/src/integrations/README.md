# Integrations

## What it does

Keeps the registry of integrations: programs other than the `job` command that watch Jobs under rights an administrator gave them. An external integration runs as a Unix user of its own and proves itself with a credential. The `job` command draws the credential from the kernel's random source, writes it to a file with the owner and mode it was given, and sends the service only its SHA-256; the audit journal keeps the first eight hexadecimal digits of that.

A binding gives one integration named rights on one Queue or Group, or on the root. Rights are named one by one and a preset is expanded when the binding is made, so a right added to job later is held by nobody until a new binding names it. A binding is never edited; another scope or other rights is a new binding. A Queue or Group that is the scope of a binding cannot be removed, and an integration with bindings cannot be removed.

The registry is the file `integrations.json` in the state directory, written atomically, with a copy `integrations.json.good` beside it. The copy is removed before each change and written after it, so it never grants more than the file. A damaged registry is set aside at a start and written again from the copy, or empty without one. Without the file there are no integrations and nothing about the service differs. A service started on demand refuses to register an integration, because it ends when it is idle.

`job integration list|show|create|credential|enable|disable|remove|bind|unbind` reach it through the main socket.

A binding with `--guard pre-start` makes every attempt in its scope wait for that integration's answer before admission considers it. The binding names its timeout, between one second and one hour, and its failure rule, `hold`, `allow-degraded` or `refuse`; there is no default. Each attempt's record holds one entry per guard that covers it, with the request ID (a SHA-256 over the Job, the attempt, the digest of its specification and the binding), the deadline on the monotonic clock of the boot it was asked in, the outcome and the finding. An answer is applied only to the request it names while that request is open, written to the record and to the audit journal, and only then acknowledged. A refusal, or silence under `refuse`, ends the attempt unstarted with the stop kind `GuardRefused` or `GuardUnavailable`; silence under `allow-degraded` lets it start and the entry says so; silence under `hold` keeps it waiting, marked overdue. `job release --guard NAME ID` overrides one guard's hold on one Job and is audited; the guard's later answers to that request are stale.

The connection with the role `guard` receives every open request of the integration's guard bindings, unanswered ones up to the binding's bound, and is told when a request is withdrawn.

With `read:files` an integration may have the service open a file of a Job for it: a path beneath the Job's working directory, resolved with `openat2` beneath that directory and through no link, or the program the start will execute, found as the start finds it. The answer carries the open descriptor, and every open and every listing of the working directory is journalled. With `read:environment` it reads the environment saved with a Job. Neither works for a Job on another host.

With the `act:` rights an integration acts on one attempt it names: it holds a waiting attempt until it or a person lifts the hold, cancels, suspends or continues through the same handlers as `job cancel`, `job suspend` and `job resume`, or leaves a labelled report. An action whose request ID was seen within seven days gets its first answer again and is not carried out twice, and every action is journalled with the binding that grants it.

## How to test

Run the `integrations` cases of the service test target through the host job service. They register an integration, write its credential file, bind and unbind it, refuse unknown and not yet available rights, refuse to remove a bound Queue, and check that the audit journal holds no credential and only a digest prefix.
