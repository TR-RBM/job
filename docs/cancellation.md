# Cancel Jobs and collections

```sh
job cancel 42
job queue cancel --recursive builds --dry-run --json
job queue cancel --recursive builds --json
job group cancel --recursive production --json
job wait 42
```

Cancelling stops work and keeps its records; `job remove` deletes records, and so does the service some time after the end ([how long ended Jobs are kept](operations.md#how-long-ended-jobs-are-kept)). To cancel everything in a Queue or a Group, name it with `--recursive`, also for a single Queue; the service then takes every Queue and Group below the path. It cancels each Job there that has not ended: held, queued, starting, running, suspended or stopping. The `default` Queue and the root Group can be cancelled this way too.

## What happens, step by step

1. `job` asks the service which Jobs the path holds now and fixes that list, each Job with its current attempt. Jobs submitted after this step are not in it.
2. The service checks the list again. If a Job got a new attempt or moved to another Queue in between, the request fails and nothing is cancelled. A Job that ended on its own in between keeps its outcome and is reported as ended.
3. The service writes the operation to disk before it acts on any Job.
4. A held or queued Job is cancelled without starting. A running Job is stopped as `job cancel` stops one Job: a suspended Job is let run again first, then it gets SIGTERM, and SIGKILL when the termination deadline passes.
5. The Queues and Groups themselves stay as they were: their settings, whether they are paused or closed, and what they admit later. To stop later starts as well, pause the collection with its own command.

Sending the same request again returns the first operation. It neither extends the time a running Job has to end nor cancels a later attempt. The earlier command `job queue clear` cancels waiting Jobs only, through the same steps.

## Results and recovery

With `--json` an operation shows its schema version, its ID, the user ID of the caller, the time of the request, the list fixed in step 1, the result of each Job, and an error if the operation could not be written. Each result names the Job, its attempt, the state the service saw, whether it is still pending, and an error if there was one. A complete operation means that the service has applied the cancellation to every Job; the processes may still be ending. `job wait` or `job status` shows when they have ended. The results describe the moment the operation was applied and are not updated afterwards.

| Exit status | Meaning |
|---|---|
| 0 | every Job of the list was handled |
| 75 | the operation is still pending; the service tries again by itself |
| 1 | the operation is complete and at least one Job has an error, such as an attempt that a newer one replaced during recovery |

An error before step 3 gives the usual exit status of a refused request. A waiting Job of the list cannot start even when writing one of the records fails. A client that lost its connection may not know whether its request was applied; it sends the same request again and receives the first operation.

The service keeps a record of each operation in `cancellations/` of its state directory: the Jobs and attempts, their states, errors, the caller and the time. These records hold no command, environment or output, and they stay when the Jobs themselves are removed. How long they are kept cannot be configured yet. A backup or a migration waits until every operation has finished; at its start the service checks the pending ones and finishes them. Cancellation operations exist since state schema 6; the [migration guide](migration.md) describes the current format and the offline conversion.

When the service finishes an operation after a restart, it skips the Jobs whose cancellation it had already recorded, also when others of the same operation are still pending. If the service ended between sending a signal and recording that it did, it sends the signal again: sending a signal and writing a file cannot be done as one step. The termination deadline it recorded stays, so the second signal gives the Job no extra time.

## A set of Jobs

`job cancel 1-10`, `job cancel 1,4,7-9` and `job cancel 1-3 8` cancel several Jobs in one request and record one operation with those Jobs and the set as written, as `--recursive` does. A Job that has already ended is reported by its ID and does not stop the others; `--dry-run` shows the list and changes nothing. The grammar and the answer are in [sets of Jobs](cli-execution.md#sets-of-jobs).
