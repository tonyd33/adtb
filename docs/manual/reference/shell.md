# The shell

`adtb` is the command-line shell. It opens one database file, applies
the migrations you give it, and runs ad hoc text against the database:
queries, writes, `transact` blocks and the commands listed at the end
of this page.

```text
Usage: adtb [OPTIONS] <FILE>
       adtb <COMMAND>
```

The examples on this page use this schema, saved as `shelter.adt`:

```adt shelter.adt
module shelter

type Pet { name: Text } = Cat { lives: I64 } | Dog { good: Bool }
relation pets : Pet key name
```

## Flags

| Flag | Meaning |
| --- | --- |
| `FILE` | The database file to open, or a server's address, `adt:///PATH` or `adt://HOST:PORT`, to connect to (see [Serving a database](#serving-a-database)). Exactly one is required. |
| `--create` | Create `FILE` when it does not exist. Without it, a missing file is an error. |
| `--schema FILE` | The next migration of the database's log. Repeat it once per migration, in order. The first may be a schema file instead of a migration file. |
| `-c TEXT` | Run `TEXT` and exit. Without it the shell reads texts from standard input. |
| `--role ROLE` | The role to connect to a server as; required with an address, refused with a file. |
| `--tls-ca FILE` | The PEM certificates of the authorities trusted to issue a server's certificate; required with a TCP address, refused with a file. |
| `--password-file PATH` | Prove the role's password, the one the file `PATH` holds, or standard input when `PATH` is `-`, less one trailing line feed; refused with a file. Without it the shell reads the password from the environment variable `ADTB_PASSWORD`. |
| `-h`, `--help` | Print the usage and the flags, and exit. |

Flags may come before or after `FILE`. An unknown flag, a missing
`FILE` or a second `FILE` prints the reason and the usage line and
exits with status 2.

## Creating and opening a database

`--create` makes a new database: the file itself and a directory beside
it named after the file with `-log` appended, here `shelter.db-log`.
Keep the two together; the database is both. When the file already
exists, `--create` opens it as if the flag were absent.

<!-- exit 0 1 -->
```console
$ adtb --create --schema shelter.adt shelter.db -c 'insert pets.Cat { name: "tom", lives: 9 }'
$ adtb missing.db -c 'from p in pets select p'
missing.db: the file does not exist
```

When creating fails, for example because the schema is refused, the
shell says why and removes the files it made, so you can fix the
schema and run the same command again.

Without `-c`, `--create` reads texts from standard input like any other
run: at a terminal it shows the prompt and waits. Type `\q` to leave.

This matters only for a database that a Rust program also opens. A
program registers bundles, its compiled queries, when it opens a file,
and each open marks every bundle it is not given as superseded: no
longer in use. The shell opens a file with no bundles, so after you
open a program's database in the shell, its bundles stay superseded
until the program opens the file again, which it does at its next
start. The data is unchanged. [The Rust API](rust-api.md#supersede-and-retire)
explains bundles and supersession.

## The migration list

The database keeps every migration ever applied to it, in order: its
log. `--schema` gives the shell that list from the start. The shell
compares the list with the database's log, applies the migrations the
database has not seen yet, each as one schema change, and then runs
your text. A list shorter than the log is fine, and so is no list at
all: once a migration is applied, later runs need no `--schema`.

The first file may be a schema file, a module header followed by
declarations, which the shell turns into the first migration. Every
later file must be a migration file: a module header followed by schema
operators such as `add field`.

```adt age.adt
module shelter
add field Pet.Cat.age: I64 fill 0
```

<!-- exit 0 1 -->
```console
$ adtb --schema shelter.adt --schema age.adt shelter.db -c 'from c in pets.Cat select c'
Cat { name: "tom", lives: 9, age: 0 }
$ adtb --schema age.adt shelter.db -c 'from c in pets.Cat select c'
shelter.db: the file's migration 1 differs from the log's
```

The second run lists `age.adt` first, where the log has the schema, so
the shell refuses to open the database. A migration the engine refuses
is reported by its position in the log, `migration 3 is refused:`,
followed by the reasons, and nothing of it is applied. A migration that
is applied stays applied even when the text after it fails.

The rules for applying migrations are in
[the specification](../../spec/evolution.md#2-versions).

## Running text

A text is one or more items: queries, writes, `transact` blocks and
commands. With `-c`, the shell runs one text as one transaction and
exits. The items run in order; the first one that fails ends the text,
and nothing it did commits.

<!-- exit 1 0 -->
```console
$ adtb shelter.db -c 'insert pets.Dog { name: "rex", good: true }
insert pets.Dog { name: "tom", good: false }'
`shelter::pets` would hold two rows with key `pets.key("tom")`
$ adtb shelter.db -c 'from p in pets select p.name'
"tom"
```

The second insert collides with the cat `tom`, so the first insert,
`rex`, does not commit either.

Without `-c`, the shell reads texts from standard input. Each text runs
as a transaction of its own, unless a `\begin` has opened one.

### Scripts

When standard input is a file or a pipe, as in
`adtb shelter.db < script.adt`, the shell reads it as a script:

- a blank line ends a text;
- a line starting with `--` is a comment;
- a line indented with a space or a tab continues the text before it;
- any other line continues the text before it only while that text is
  unfinished, and otherwise starts a new text.

So in this script the `order by` line is indented, because
`from p in pets select p.name` is already a whole query:

```adt report.adt
-- every pet, by name
from p in pets
  select p.name
  order by p.name

count(p for p in pets)
```

```console
$ adtb shelter.db < report.adt
"tom"
1
```

A text that fails prints its error and the script goes on with the
next text.

### The prompt

When standard input is a terminal, the shell prompts with `adtb> `. A
text runs as soon as the lines typed so far parse as a whole text. While
they do not, the shell prompts with `  ... ` for more:

```console
$ adtb shelter.db
adtb> from p in pets
  ... select p.name
"tom"
adtb> \q
```

Two consequences follow. A `match` runs as soon as its first arm is
typed, since one arm already parses, so type a `match` on one line. A
`transact` block runs at the next blank line, since its items could
otherwise go on. A blank line also runs whatever has been typed so far.

### Backslash commands

A line holding one of these is a command to the shell itself, at the
prompt and in scripts:

| Command | Meaning |
| --- | --- |
| `\begin` | Open a transaction. The texts after it run in it until `\commit` or `\rollback`. |
| `\commit` | Commit the open transaction. |
| `\rollback` | Roll back the open transaction. |
| `\help`, `\?` | List the commands. |
| `\q` | Quit. |

A text that fails inside a transaction prints its error and leaves the
transaction open. When the input ends, or `\q` quits, with a
transaction still open, the shell rolls it back and says so:

<!-- exit 1 -->
```console
$ adtb shelter.db
adtb> \begin
adtb> insert pets.Dog { name: "rex", good: true }
adtb> from p in pets select p.name order by p.name
"rex"
"tom"
adtb> \commit
adtb> \commit
no transaction is open
adtb> \begin
adtb> insert pets.Dog { name: "fido", good: false }
adtb> \q
the open transaction is rolled back
```

## What the shell prints

A query prints each element of its result on a line of its own, in the
textual value syntax: the syntax you write values in. A value of a
type with no literal, such as `Date` or `Instant`, prints in the form
`T.parse` reads ([the prelude](prelude.md#values-with-no-literal)). Type it back as
`Date.parse("2026-10-25")`, not as `2026-10-25`, which is integer
subtraction. A write prints
nothing, and a `transact` block prints its `return` value, if any. A
query that is not a set, such as a count, prints its one value.

```console
$ adtb shelter.db
adtb> from p in pets select p order by p.name
Dog { name: "rex", good: True }
Cat { name: "tom", lives: 9, age: 0 }
adtb> from p in pets select { name: p.name, kind: tag(p) } order by p.name
{ name: "rex", kind: Dog }
{ name: "tom", kind: Cat }
adtb> count(p for p in pets)
2
adtb> max(c.lives for c in pets.Cat)
Some { value: 9 }
adtb> \q
```

A constructor value prints its fields in declaration order; an
anonymous record prints them in name order. Without `order by` the
order rows print in is not promised.

Errors print on standard error, one per failed text. In the examples on
these pages they appear where they happen.

## Paths the shell refuses

`adtb backup`, `adtb dump`, `adtb migrate`, `adtb register` and `adtb audit
archive` pass the path you name to the engine as a text of the language, which
is UTF-8 in Unicode normal form NFC. A path that is not, an `e` followed by a
combining accent among them, is refused by name with exit status 2 before any
file is opened or made. The whole path counts, the working directory a relative
one starts from included. Rename the file or directory, or name it through a
link.

## Backup and restore

`adtb backup FILE TARGET` copies the database to the empty directory `TARGET`
and `adtb restore TARGET PATH` writes a new database file from it, recovered
to the end of the copy. A restored file starts a new epoch. A restore prints each page the backup copied damaged, one line per page, and still exits 0. With `--archive DIR` it prints first the position the restored log ends at and the instant of its last commit. Neither overwrites
anything: a target that holds files and a path that exists are refused.

A database is its file and its log directory, `FILE-log`, together. To put a
copy back, remove both, then write both. Never write a copy over the standing
files or put back one of the two: the open then refuses the file as of another
history, or serves only one of the two copies.

A run builds beside its destination under a name ending `.partial-` and a random
tail, and takes the final name last. A crash can leave such a file or directory.
Nothing reads it, and you may delete it. A crash during a restore can also leave
the log directory `PATH-log` with no file at `PATH`: delete it to retry, since a
restore refuses a log directory that holds files. An open that would create `PATH`
refuses it too, leaves it whole and makes no file at `PATH`.

`adtb dump FILE TARGET` writes a logical dump of the database to the empty
directory `TARGET`, read at one snapshot: its migrations, its rows as Arrow
streams and as text, and its deployment state: roles, credentials, grants,
registered bundles, settings and the audit relation. `adtb restore TARGET PATH`
reads a dump as well as a backup, and writes a new database file holding the
dumped rows and deployment state, with the same keys and catalog ids, from the
Arrow form of the rows. A dump does not carry the history of old row versions or
the stored plans of registered queries: a restore plans each query again. A
restore of a dump whose schema has host functions refuses, naming the
function: `adtb restore` supplies none.

A target that is a mount point fails: the run builds on the parent's device, copies
there first, and the rename across devices answers a storage failure. Name a directory
inside the mount.

A failed force after the final name is taken answers the storage failure with the
result in place, and a retry is refused. Run `adtb verify` on it to resolve it.

`adtb verify TARGET` proves a backup: it rebuilds the database in a private
scratch directory inside the backup, runs every check on it and records the result in
a proof file beside the manifest. `adtb backup --verify` does the same at once.
Pass the database's migrations with `--schema` when its checks need them.

| Exit status | `adtb verify TARGET` | `adtb backup`, `adtb dump`, `adtb restore` |
| --- | --- | --- |
| 0 | proven | done |
| 1 | a finding, printed, or unproven for want of a host function | with `--verify`, not proven |
| 2 | could not run, a damaged part among the reasons | refused or could not run |

## Compaction

The database file grows as rows are written and does not shrink when
they are deleted: the engine reuses the space it frees. `adtb compact
FILE --into PATH` writes the database into a new file `PATH`, with its
log directory `PATH-log`, holding only the rows `FILE` holds now. The
new file has the same relations and rows, the same key values, its
generators resume where `FILE`'s do, and it keeps the catalog: the
migration log, constructor ids, roles, grants, settings and registered
bundles, the time each migration was applied and the stored plans. It
holds only the latest version of each row, so it is a new database with a
history of its own.

```console
$ adtb compact shelter.db --into shelter.compact.db
$ adtb shelter.compact.db -c 'from p in pets select p.name order by p.name'
"rex"
"tom"
```

`FILE` is left as it was, and the run holds it as the one process using
it, so it refuses a file another process has open. `PATH` must not
exist and must be on the same file system as `FILE`. Use the new file
by moving it and its log directory into the place of the old ones once
you no longer need them.

<!-- exit 2 -->
```console
$ adtb compact shelter.db --into shelter.compact.db
shelter.db: the compaction target `shelter.compact.db` exists
```

The new file is built under a private name and takes the name `PATH`
last, so a crash leaves `FILE` usable and `PATH` absent or whole, as
for a restore above. Compaction needs room for the new file and, while
it runs, holds a copy of every row of the database in memory, so the
memory it needs grows with the data.

A database that is open compacts with the `compact into "PATH"`
command, which needs the `maintain` capability, and `write_files`
through a server. `PATH` must not exist and its directory must. It
returns the key of its job in `sys::jobs` at once, and the database
keeps serving calls while the job copies it into `PATH`, catches the
copy up with the commits made since, and waits for a moment when no
transaction is open and few changes are left to copy, which it copies
while calls wait. The job holds every row of the database in memory, as
`adtb compact` does, and at most 64 MiB of the rows the commits change
while it runs. When writes outpace the copy, past that memory or after 8
catch-up passes, the job stops and leaves the old file, with a finding
saying so; retry when the write load is lower.
Then the new file takes the database file's name and its log takes the
database's log directory: the calls after it read and write the new
file, and the old one is gone. A crash before that moment leaves the old
file the database, and its next open removes what the job built; a
crash after it opens the new file. A job that fails, or that the
database's close stops, leaves the database as it was, removes what it
built and records why as a finding of `sys::verify_findings`. A
compaction is refused while a reindex runs, and a reindex while a
compaction runs. The shell
closes the database when `-c` ends, so compact a database that a
program or a session keeps open.

```console
$ adtb shelter.db -c 'compact into "shelter.next.db"'
{ job: jobs.key(1) }
```

An incremental backup continues a chain only of the file it started
on: after a compaction, start a new chain with a full backup. A restore through
the log archive needs that backup too: one of a backup taken before the compaction
reaches at most the end of the old file's log.

## Serving a database

`adtb serve FILE` opens `FILE` as the one process that holds it and
serves it to clients until it receives SIGTERM or SIGINT. Each
`--unix PATH` listens on a Unix socket at `PATH`, as the listener named
`local`, and each `--tcp ADDRESS` on TCP with TLS at `ADDRESS`, as the
listener named `tcp`; at least one is required. A TCP listener serves
the PEM certificate chain `--tls-cert FILE` with the PEM key
`--tls-key FILE`, and trusts the client certificates the PEM
authorities `--tls-client-ca FILE` issue. `--pool SIZE` sets the buffer
pool's size, such as `512MiB` or `8GiB`. Each `--bundle FILE` deploys
the bundle file `FILE` at the open, as a program gives its bundles when
it opens the file; the open marks every other bundle deployed at an
open as superseded. Each `--option NAME=VALUE` gives the open setting
`NAME` the value `VALUE`, both as `sys::process_options` shows them:
`pool_bytes`, `query_memory_bytes` and `per_query_memory_bytes` take a
whole number of bytes, `workers` a number above 0, `file_root` and
`log_archive` a path, and `file_roots` and `export_roots` paths
separated by `, `. A name it does not take, `fix_rounds` and `host_fns`
among them, a name given twice, `--pool` with `pool_bytes`, a value that
does not parse and an empty path of `file_root`, `file_roots` or
`export_roots` stop it before it serves. Once every listener
listens, it prints a line for each:

```text
$ adtb serve shelter.db --unix /run/shelter/db.sock --tcp 127.0.0.1:0 \
    --tls-cert db.pem --tls-key db.key --tls-client-ca clients.pem
listening on adt:///run/shelter/db.sock
listening on adt://127.0.0.1:41853
```

A client on a Unix socket authenticates by its OS user, the mechanism
`peer`, or by its role's password, `SCRAM-SHA-256`. A client over TLS
authenticates by its role's password bound to the TLS session,
`SCRAM-SHA-256-PLUS`, or by its certificate, `certificate`. The
listener's peer mapping, the rows of `catalog::peer_mappings` for the
listener `local` or `tcp`, names the role an OS user or a certificate's
subject connects as.

On SIGTERM or SIGINT the server stops listening, answers each request
that arrives with `Retry { Shutdown }`, sends the replies of calls
still running for up to 5 seconds, closes each connection and then the
file, and exits with 0.

Give the shell a server's address, `adt:///PATH`, in place of `FILE`
and `--role ROLE` to run texts through the server as `ROLE`. The
prompt, scripts and backslash commands work as on a file; an
interactive transaction is the server's, and a failure prints as its
value of the prelude sum `Error`:

```text
$ adtb adt:///run/shelter/db.sock --role owner -c 'insert pets.Cat { name: 1, lives: 9 }'
Rejected { reason: Invalid { detail: "expected Text, found I64" } }
```

A TCP address, `adt://HOST:PORT`, connects over TLS: the server's
certificate must be issued for `HOST` by an authority of `--tls-ca`,
and the shell proves the role's password bound to the TLS session,
`SCRAM-SHA-256-PLUS`. The password comes from `--password-file` or,
without it, from `ADTB_PASSWORD`; the shell never prints it, and over
TCP it needs one. With a password, a Unix socket address proves it
too, by `SCRAM-SHA-256`, in place of the OS user. `HOST` is a DNS name
or an IP address, an IPv6 one in brackets, a missing `:PORT` is
7433, and a path after it, `/NAME`, names the database the server must
serve:

```text
$ ADTB_PASSWORD=pencil adtb adt://127.0.0.1:41853 --role owner \
    --tls-ca ca.pem -c 'from p in pets select p.name'
"tom"
```

An address takes no `--create` or `--schema`, and without `--role` the
shell exits with 2:

<!-- exit 2 -->
```console
$ adtb adt:///run/shelter/db.sock -c 'from p in pets select p'
a server's address needs --role, the role to connect as
```

`adtb serve` exits with 2, saying why, when it does not start serving:
when an argument is wrong, when `FILE` does not open, as when it is
missing or another process holds it, and when a listener does not
listen, as when another server listens at its address:

<!-- exit 2 2 2 -->
```console
$ adtb serve shelter.db
serve needs a listener: --unix PATH or --tcp ADDRESS
$ adtb serve missing.db --unix app.sock
missing.db: the file does not exist
$ adtb serve shelter.db --tcp 0.0.0.0:7433
--tcp needs TLS: --tls-cert not given
```

```text
$ adtb serve other.db --unix /run/shelter/db.sock
--unix /run/shelter/db.sock: the address is in use
$ adtb serve shelter.db --unix /run/shelter/second.sock
shelter.db: the file is locked by another process
```

## The audit ledger

The engine records logins, grants, registrations, calls and commits as rows
of `catalog::audit`, and hashes them into a chain of ledger blocks
([the specification](../../spec/security.md#83-ledger)). A block is sealed
within a second of its first entry and when the database closes.

`adtb ledger digest FILE` runs the command `ledger digest`: it exports the
head digest of the last sealed block and records the export as an `Export`
row of `catalog::audit`. It prints one line, the block number, the block's
last commit position as `EPOCH/LSN` and the block hash in hex. Keep the line
outside the database.

```sh
$ adtb ledger digest app.adt
block 12  position 1/280415  4f0c9e...
```

`adtb audit archive FILE --through N --to PATH` runs the command `archive
audit through N to "PATH"`: it writes the rows of `catalog::audit` numbered
up to `N`, with the ledger blocks they empty, to the new file `PATH`, removes
them, and prints the command's row, `through` and the head digest of the last
block that left. It is refused unless each of those rows lies in a sealed
block at or before the block of the last exported digest, and when `N` splits
the rows one commit wrote, naming the greatest number below `N` that splits
none.

```sh
$ adtb audit archive app.adt --through 4000 --to audit-2026-10.txt
{ digest: 0x0b00..., through: 4000 }
```

`adtb ledger verify FILE --digest DIGEST` recomputes the ledger of `FILE`
and compares it with the head digest the file `DIGEST` holds, the line
`adtb ledger digest` printed. It checks the rows present of each entry
against the hash of them its block's seal keeps, rehashes the entry from
that hash and the numbers of its rows, whether the rows are present or
archived, and checks it against the seal, recomputes each block's root and
hash, follows the chain from block to block and compares the block the
digest names with the digest. With no `--archive`, the chain starts at the
block the latest archive removed last, and what an archive removed after
the digest was exported is a finding: give the archives, or a digest
exported after the archive. With `--archive PATH`, repeated for
every archive `adtb audit archive` wrote, it starts at block 0 and checks
the archived rows and blocks too. It prints one line for each finding,
naming the block or the row it is about, and exits with 1 when there is one.
An edit of a block sealed after the digest's block, or of an entry no block
holds yet, can go unfound. When such entries hold rows, a last line says how
many, and the exit status does not depend on it: the digest does not vouch
for those rows, however old the `seq` and `at` they hold look. `ledger
digest` itself writes one after the block it exports. Archived rows written
back unchanged go unfound too when you give no `--archive`
([the specification](../../spec/security.md#83-ledger)).

It only reads `FILE`: it changes no byte of the file or its log, and it
runs on a file you may read and not write. A file whose last use ended
without a clean close may need recovery, which writes it. `adtb ledger
verify` then prints so and exits with 2; run `adtb FILE -c 1`, which
recovers the file and closes it, and verify again.

```sh
$ adtb ledger digest app.adt > digest.txt
$ adtb ledger verify app.adt --digest digest.txt --archive audit-2026-10.txt
1 row lies in an entry past block 15, the digest's: the digest does not vouch for what it states
$ adtb ledger verify app.adt --digest digest.txt
block 14: the entry of the commit at 1/281022 differs from its hash in the seal
row 4012: no entry names it
1 row lies in an entry past block 15, the digest's: the digest does not vouch for what it states
```

## Other tools

`adtb explain FILE TEXT` prints the plan of a query, a write or a
registered call, as `explain` does at a prompt (see Commands below).

`adtb register FILE BUNDLE` runs the command `register bundle` on the
database, registering the bundle file `BUNDLE` as the database's owner,
and prints the bundle's row of `catalog::bundles`. Its queries can then
be explained with `adtb explain FILE 'B::q(args)'`.

`adtb upgrade FILE --finalize` finalizes an upgrade to this release's
file format, which cannot be undone, and prints the row of `sys::format`.

```console
$ adtb upgrade shelter.db --finalize
Format { id: format.key(1), file: "shelter.db", page_size: 8192, format: 13, readable_by: "0.1.0", finalized: True, release: "0.1.0" }
```

`adtb migrate FILE MIGRATION...` runs the command `apply migrations`
on the database with the migration files `MIGRATION`, each named by its
number, such as `0003-age.adt`, and prints a row of
`catalog::migrations` for each version it produced.

`adtb describe --log DIR BUNDLE` writes the descriptor a client SDK's
generator reads in place of the schema language: the bundle file
`BUNDLE` checked at the version it pins of the migration log in `DIR`
(each `.adt` file, in file name order), with each callable's ordinal
and the wire form of each type it takes and returns, as JSON.
`adtb describe --edition EDITION` writes the descriptor of an edition
alone. `--out FILE` writes to `FILE` in place of standard output. It
writes nothing and exits with 2 when the log does not replay, the
bundle does not check, a type has no wire form, the bundle's pinned
hash is not the log's, or the edition is not one it writes.

## Exit status

| Status | When |
| --- | --- |
| 0 | Every text and command succeeded, or the shell ran at a prompt. |
| 1 | A text or command failed, or the database could not be opened or migrated. |
| 1 | `adtb verify FILE` found something. |
| 2 | `adtb verify FILE` could not run: the file refuses to open, or another process holds it. |
| 1 | `adtb explain`, `adtb upgrade` or `adtb migrate` ran a text that failed. |
| 2 | `adtb compact`, `adtb describe`, `adtb register` or `adtb serve` was refused or could not run. |
| 1 | `adtb ledger digest` or `adtb audit archive` was refused. |
| 2 | `adtb ledger digest` or `adtb audit archive` could not open the file. |
| 1 | `adtb ledger verify` found something. |
| 2 | `adtb ledger verify` could not read the digest or an archive, the digest file holds no digest line, or the file could not be opened or needs recovery. |
| 0 | `adtb serve` stopped on SIGTERM or SIGINT. |
| 1 | The shell could not connect to a server, or the server refused the connection. |
| 2 | The arguments were wrong. |

`adtb verify FILE` opens `FILE` as the one process holding it and checks
it whole, the allocation bitmap and the heaps included, which `verify`
at a prompt cannot do while writers may run. It prints a row per finding
and nothing for a sound file. `--schema` works as above. A file holding a
constraint this build does not admit is checked too: a row names the
constraint, by which no row is judged. `adtb dump FILE` reads such a file
as well and names the constraint on standard error.

The file keeps two copies of its header, pages 0 and 1, and opens from
either. `adtb verify` names a copy that fails its checksum, but cannot tell
one damaged on the disk from one a crash left half written. Every open that
writes, its own included, writes both copies anew, so it names such a copy
only when no open came between.

At a prompt the shell exits with 0 even when a text failed, since you
saw the error.

## Parameters

In ad hoc text a free lowercase name is a parameter. The shell supplies
no parameters, so a text that uses one is refused:

<!-- exit 1 -->
```console
$ adtb shelter.db -c 'from p in pets where p.name == who select p'
`who` is a parameter of this text, but the call supplies no value for it
```

Write the value into the text instead.

## Commands

These commands run in the shell as ad hoc text:

| Command | Effect |
| --- | --- |
| `explain Q` | Prints the plan of query or write `Q` without running it. |
| `explain analyze Q` | Runs `Q` inside the statement, discards its effects, and prints the plan with the rows and time each part took. |
| `verify`, `verify R` | Checks the whole database, or relation `R`, while it serves calls, and prints a row of `sys::verify_findings` per finding. The rows stay after a reopen; a run replaces only those of the last run over its scope. It does not run inside a transaction or in text that writes. |
| `reindex R` | Starts a job rebuilding every index of relation `R`, and prints its key in `sys::jobs`. `reindex R index (f)` rebuilds one, `in S` naming it among several with those fields; `offline` makes writes to its constructors wait. |
| `vacuum R` | Removes old row versions of relation `R` that no transaction can still see, and prints, per constructor, how many it removed. |
| `set setting S = V` | Changes setting `S` and prints its new value. |

`explain` prints one record with two fields: `document`, the plan as a
JSON text for programs, and `text`, the same plan indented for people.
`explain analyze` of a write adds `change`, how many rows its change
set deletes and inserts per constructor relation, or `Withheld` for a
role without `monitor`, and `constraints`
([the specification](../../spec/catalog.md#72-explain-analyze)).

```console
$ adtb shelter.db
adtb> explain from c in pets.Cat select c.name
{ document: "{\"format\": 1, \"release\": \"0.1.0\", \"root\": {\"kind\": \"Set\", \"detail\": \"total\", \"estimate\": null, \"children\": [{\"kind\": \"Pipeline\", \"detail\": \"\", \"estimate\": null, \"children\": [{\"kind\": \"Scan\", \"detail\": \"pets.Cat\", \"estimate\": null, \"children\": [], \"pruned\": []}, {\"kind\": \"Emit\", \"detail\": \"\", \"estimate\": null, \"children\": [], \"pruned\": []}], \"pruned\": []}], \"pruned\": [], \"reads\": [\"pets.Cat\"]}}", text: "Set total\n  reads pets.Cat\n  Pipeline\n    Scan pets.Cat\n    Emit\n" }
adtb> set setting VacuumBudget = { io: 0.2, cpu: 0.5 }
VacuumBudget { id: settings.key(207), io: 0.2, cpu: 0.5 }
adtb> \q
```

`register bundle "PATH"` registers the bundle file at `PATH`, a relative
path read from the working directory, and prints its row of
`catalog::bundles`, as `adtb register` does. `apply migrations "PATH"
...` applies migration files read likewise, as `adtb migrate` does,
while other calls wait. `retire bundle B` runs
too, on a registered bundle
([the Rust API](rust-api.md#supersede-and-retire)), and `supersede
bundle B by B2` supersedes it by another live bundle of its family. The
specification lists more commands, among them `pin plan` and `export`
to anything but CSV. The engine does not run
them yet and answers, for example, `` `pin plan` does not run in this
engine yet ``. The commands and
their privileges are in
[the specification](../../spec/catalog.md#9-operational-commands).
