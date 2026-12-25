# Leftovers of a test service

## What it does

Finds the test service and every process whose environment names its state directory as JOB_STATE_DIR, together with all their descendants, stops them so none can start another, and kills them, each through a pidfd opened while its start time still matched. Supervisors, network holders and relays outlive a killed service by design; without this they outlive the test too, also when it fails half way. Used by the cleanup of the durability and network profile tests.

## How to test

Run `cargo test --test durability` and `cargo test --test network_profiles` through job; afterwards no process has a JOB_STATE_DIR below `job-durable-<pid>-` or `job-net-<pid>-` of that run in its environment (`grep -l JOB_STATE_DIR=/tmp/job- /proc/*/environ`).
