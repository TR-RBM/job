# Retention

## What it does

Decides which ended Jobs the service removes by itself. A Job that succeeded goes a day after its end, every other one after a week, and beyond 10 000 ended Jobs the ones that ended first go, except those that ended in the last ten minutes. `[retention]` in the configuration changes the three limits. `over` chooses among what the index of the archive tells, without reading a record.

The service looks every minute, in a thread of its own, and removes at most 32 Jobs while it holds its lock, through the journal of `removal/`. After each step it pauses as long as the step took, and then deletes the directories. It keeps what an unfinished Job names in `--after` and what is due to be started again. At the end of a pass it writes the segments of the archive anew that hold mostly removed records. The samples from which `--profile legacy` estimates resources stay; `store.rs` bounds them.

## How to test

`cargo test -p job --bin job -- retention` covers the choice. `cargo test -p job --test store retention` lets a service remove Jobs, starts it again and looks at what is left on the disk.
