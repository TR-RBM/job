# Planner tests

## What it does

Exercises the admission planner's search for the earliest start against the previous search, kept here as the reference, on seeded slot sets and on one case for each convention the search keeps. It also compares the strict-FIFO predecessors with the previous per-Job scan and checks that a Job larger than the pool blocks nobody.

## How to test

Run `cargo test admission::planner::` through job.
