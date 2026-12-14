# job-client

## What it does

A small client of the job service's client interface for programs written in Rust, such as a desktop: it connects to the socket (`/run/job/job.sock`, or `JOB_SOCKET`), greets, and asks `jobs`, `job`, `tree`, `totals`, `processes`, `job_of`, `grammar`, `names` and `route` (with each line of output handed to a callback and the exit status at the end), and turns a connection into a `subscribe` stream of pushed changes and live figures. Answers are `serde_json::Value` as `docs/client-interface.md` describes them. `in_language` sets the reader's language, which then rides on each request. `x` sets it from the first of `LC_ALL`, `LC_MESSAGES` and `LANG` that is set. It depends on nothing of job but serde_json.

## How to test

Run `cargo test -p job-client` through job for its unit test; `cargo test -p job --test client_interface job_client` drives it against a private service.
