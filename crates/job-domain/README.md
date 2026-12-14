# job-domain

## What it does

The protocol between the job service and a domain: a service that owns a part of the system's configuration and applies it, such as the network or the mail configuration. The service keeps the one candidate and history of every management session; a domain checks and applies the part that is its own. The crate holds:

- JSON Pointers (RFC 6901) and the subset of JSON Patch (RFC 6902) that changes are written in: `add`, `remove`, `replace` and `test`, never `move` or `copy`. An `add` with a `test` of the same path just before it replaces; an `add` without one creates and is refused where the member exists. A pointer into an array is refused, since an array is written as one value.
- `apply`, which applies a patch to a JSON document as a whole or not at all, and `inverse`, which computes the undo from the `test` values: a later change to the same member makes the undo's `test` fail.
- The requests `version`, `check`, `apply`, `act` and `read` and their answers, one JSON object per line with `id` and `re`, as the service's own sockets carry them.
- A blocking client for the service and a server loop for a domain that answers only one account, checked by SO_PEERCRED on each connection.
- The reader's language beside each request (`Asked::language`), which `Client::in_language` sets.
  - `serve_in_language` hands it to the domain's handler, `en` when the request has none.
  - A domain names the languages it renders in its grammar answer (`languages`).
  - The service sends the field only to a domain that names some, and always on `grammar`.
- Watches: `watch` answered with a snapshot and a token, and `watch_next` answered with the pushes since the last one; both are plain requests, so a watch holds no connection.

## How to test

`cargo test -p job-domain`.
