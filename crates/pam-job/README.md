# pam-job

## What it does

`pam_job.so`, a PAM session module. At the start of an SSH session it sets `no_new_privs`, runs `/usr/bin/job ssh-session USER PID` for at most 30 s, and installs the seccomp filter of a login session that the helper prints. jobd then starts a session Job of the user that holds sshd's session process in its cgroup until that process ends.

## How to test

`cargo test -p pam-job` checks which user names reach the helper, how the helper's filter line is read, that a helper past its bound is killed and that a panic is a session error. The module itself is shown on a machine whose sshd names it in `/etc/pam.d/sshd`.
