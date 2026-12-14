# job-auth

## What it does

Verifies one secret for one user and ends. The broker starts it per attempt as the user `job-auth` with the group `shadow`; it reads the user's hash from `/etc/shadow`, reads the secret as one line of at most 511 bytes, libxcrypt's limit, from its standard input (the client's own socket, so jobd never holds it), one byte at a time into a fixed array, so nothing beyond the line is read, verifies it with libxcrypt's `crypt_r`, and writes one line to standard output: `ok USER` or `denied USER REASON`. A locked or empty hash, and a hash of a method `crypt_checksalt` calls legacy, is refused before any hashing; an unknown user costs the same work as a known one of libxcrypt's default yescrypt cost; the comparison takes constant time, and every copy of the secret job-auth makes is overwritten in memory before the program ends. Before the secret is read the process is made undumpable and its core limit 0, so no crash writes it to a file.

## How to test

Unit tests: `cargo test -p job-auth`. On a machine with a known password: `printf 'secret\n' | job-auth --user NAME` as a user that can read `/etc/shadow`.
