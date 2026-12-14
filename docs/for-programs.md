# For programs

This page is for a program or a language model that uses job. It is written as facts and rules, one per line.

## Where the facts are

```
job help --syntax prints every command, option and exit status as Markdown; docs/reference/syntax.md is the same text
job COMMAND --help prints one command with its options and exit statuses
job --format json on a command prints one envelope with schema_version, kind and data
job list --format tsv prints tab-separated rows for line-based tools
docs/client-interface.md describes the socket protocol: one JSON object per line, a greeting, then requests and pushed changes
job mcp serves the reading commands as tools over standard input and output for a language model
docs/concepts.md defines every term
```

## Rules

```
do read the capabilities of the greeting before using a request; a missing word means the service does not offer it
do pass arguments after -- as separate words; job does not interpret them again
if shell syntax is needed do run sh -c 'LINE' as the command
do read a Job's outcome from its state and exit status, not from its output
if job wait exits 75 do treat the Job as still running, not as failed
if a submission may be repeated do give it --idempotency-key KEY
if a process runs inside a Job and has progress to show do use job report, not lines on its output
dont parse the text answers of job rather use --format json or the client interface
dont read files of the state directory rather ask the service
if a request is refused do read the message; it names the condition that failed
```

## Facts

```
a Job has a number that is never used again
a Job is in one of ten states: held, queued, starting, running, suspended, stopping, succeeded, failed, cancelled, lost
succeeded, failed, cancelled and lost do not change; job retry starts a new attempt under the same number
every admitted client of a service has the same control over every Job of that service
the service starts nothing on its own; every Job comes from a request
removal deletes records only on job remove; cancelling keeps them
the report of a Job lives in the service's memory and is gone after a restart
```
