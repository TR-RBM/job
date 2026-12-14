# pam-job

## What it does

`pam_job.so`, a PAM session module. At the start of an SSH session it sets `no_new_privs`, runs `/usr/bin/job ssh-session USER PID`, and installs the seccomp filter of a login session that the helper prints. jobd then starts a session Job of the user that holds sshd's session process in its cgroup until that process ends.

## How to test

`cargo test -p pam-job` checks which user names reach the helper and how the helper's filter line is read. The module itself is shown on a machine whose sshd names it in `/etc/pam.d/sshd`.
