# Terminal pairs for tests

## What it does

Opens a pseudo-terminal pair for a test, makes the terminal the controlling terminal of a child before it runs, and tells whether a descriptor has bytes to read within a time limit. Used by the tests that drive `job attach` and `job run --pty` through a real terminal.

## How to test

Run `cargo test --test terminal_sessions` and `cargo test --test operations` through job; both open their terminals through this module.
