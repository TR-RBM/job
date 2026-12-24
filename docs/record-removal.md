# Removing execution records

```sh
job remove 42 --dry-run --json
job remove 42 --json
job queue remove builds --recursive --dry-run --json
job queue remove builds --recursive
job group remove projects --recursive --dry-run --json
```

`job remove` deletes the records of Jobs that have ended. The service also removes ended Jobs by itself after some time, see [how long ended Jobs are kept](operations.md#how-long-ended-jobs-are-kept). It stops nothing: a process keeps running when its record is chosen for removal, and a held or queued Job has to be cancelled first, with `job cancel` or `job queue cancel --recursive PATH` ([cancellation](cancellation.md)). What a cancellation recorded stays after the Jobs are removed: the Jobs and attempts, their states, the caller, the time and errors, without command, environment or output.

## What is removed

- A Queue or Group without `--recursive` can be removed only when it holds no other Queue or Group and no Job record.
- With `--recursive` the service takes everything below the path: its Queues and Groups and every Job they hold now. A Job in another Queue is not taken because an earlier attempt of it ran in this one.
- The root Group and the `default` Queue cannot be removed.

`--dry-run` shows what would be removed: the IDs and paths of the Queues and Groups, the Job IDs with their current attempts and outcomes, the network helpers, and for each item whether it can be removed now and if not, why. Exit status 0 of a dry run means only that the list was made; look at `ready`. The removal itself then takes the same list. A retry, a move or a new submission that changes the list in between makes the service refuse. While other clients submit work, close the Queue or Group first to keep the list as it is.

Every Job of the list must have ended. For each attempt the service checks that no supervisor of it is still known to run and that its cgroup holds no process. An attempt that ended `lost` needs `--allow-lost`, also when a later retry of it succeeded: a lost attempt may have left processes the service no longer knows. `--allow-lost` says that you accept this. It never removes a Job whose processes the service knows to run, and it stops no process that escaped.

## What is deleted and what stays

The service deletes the whole directory of each removed Job, with its archived attempts, output and saved environments, and the output-template files and estimator samples that carry the Job's ID. Estimator samples written before they carried an ID stay, with their command keys and figures, because nothing tells which Job wrote them; the dry run reports them as `unattributed_history_samples_retained`.

What stays:

- Files the Job wrote in its working directory: removal does not touch them.
- A receipt in `removals/job-ID.json` or `removals/object-ID.json`: the Unix user ID of the caller, the time, the removed IDs, attempts, outcomes and paths, without command, environment or output. The receipts also keep removed IDs from being used again. Of the Jobs the service removed by itself only one receipt is kept, the one with the highest ID, and it is named after that.
- The names and settings that removed Queues and Groups had, where other records still refer to them.

Removing a Queue or Group also ends the network helpers it kept, after checking that each process is still the one it started.

Removal deletes records; it does not erase them securely. Backups and files that a process already has open keep their contents.

## When something fails

If a check fails, or the service cannot write its intent, no record is touched. Once the service has written its removal journal to disk, it carries the removal to the end:

1. It moves the directories of the removed Jobs out of `jobs/`, and then removes them from the state log in one step.
2. It updates the tree of Queues and Groups and the history of the Jobs.
3. It deletes the output templates and the files of the Jobs.
4. It writes the receipt.

```mermaid
flowchart LR
    check["checks"] -->|fail| untouched["nothing deleted"]
    check -->|pass| journal["journal written"]
    journal --> move["1 move directories,<br>remove from state log"]
    move --> tree["2 update tree and history"]
    tree --> files["3 delete templates and files"]
    files --> receipt["4 write receipt"]
    journal -.->|crash, restart| move
```

Each step may run again without harm, and the same request after the end returns the same receipt.

The service waits up to five seconds for a supervisor to confirm that it has ended. Exit status 75 before step 1 means a supervisor is still ending and nothing was deleted. Exit 75 with `committed: true` and `cleanup_pending: true` means the journal is written and the steps are not all done. Fix the problem in the file system or with a helper that the answer names; the running service tries again by itself, and a service that restarts finishes the journal before it accepts work. Until then it refuses changes that conflict with the removal. It still watches running Jobs, and inspecting, signalling, cancelling and suspending work as before.

Validation, backup and migration of the state refuse while a removal journal is unfinished; let the service that owns it finish first. Do not delete the journal or the moved directories by hand to make an error go away: the journal is what lets the service finish an interrupted removal without bringing records back or overwriting changes made to other Queues and Groups.

The service checks the directories it removes from and its removal data for symbolic links and unexpected files, and refuses when the state directory is damaged. A loss of power during a removal, and a removal under a service manager, were not tested.

## A set of Jobs

`job remove 1-10` removes every ended Job of the set in one transaction with one receipt, named after the lowest removed ID. A Job that has not ended, or a lost one without `--allow-lost`, is reported by its ID and stays; the others are removed. `--dry-run` shows what would be removed. The grammar and the answer are in [sets of Jobs](cli-execution.md#sets-of-jobs).
