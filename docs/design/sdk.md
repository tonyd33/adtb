# Client SDKs

The TypeScript and Python SDKs are clients of
[../spec/wire.md](../spec/wire.md) written in their own languages. This
file states what the engine side gives them and what each SDK must
provide: the descriptor a generator reads in place of `adtb-lang`
(§1), the client and generator each SDK holds (§2), the conformance
corpus run through each SDK (§3), their toolchains (§4), where they live
and how the checks treat them (§5), and how their tests own the servers
they start (§6). Feeds, Append, Arrow results and compression are
outside milestone 10 and outside this file; an SDK neither offers nor
accepts them. A push is checked and dropped (§2.1).

The descriptor format is a contract between `adtb` and the SDKs of this
repository. It is no promise to generators written elsewhere.

## 1. The descriptor

### 1.1 The tool

```text
adtb describe --log DIR BUNDLE_FILE [--out FILE]
adtb describe --edition EDITION [--out FILE]
```

The first form replays the migration log `DIR` holds (each `.adt` file
in file name order, as `adtb-codegen --log` reads it), checks the bundle
file at the version it pins, and writes the bundle's descriptor. The
second writes the descriptor of an edition alone, which a client of an
ad hoc session reads.

Postconditions:

- Each ordinal, constructor id, relation name and type in the
  descriptor is the one a server holding a database built from the same
  log sends and expects for that bundle: the tool takes the callables
  from `adtb_lang::signature::bundle`
  ([kernel.md §8](kernel.md#8-code-generators)) and each type's wire
  form from the function the server encodes results with, which `adtb`
  exports, never from a second mapping. The tool is a subcommand of the
  `adtb` binary. It writes the JSON by hand, with no new dependency.
- The pinned version's hash is `adtb::version_hash` of the replayed
  log at the pinned position.
- The tool refuses, exiting with 2 and naming the cause, where
  `signature::bundle` refuses, where a parameter or result has no wire
  type or nests more than 256 levels with its type arguments, where the
  bundle file states a hash other than the one the log gives, where the
  bundle pins a catalog version without a hash, and where the bundle
  names an edition the tool does not implement. It writes nothing on a
  refusal.
- Its output is a function of its inputs: the same log and bundle give
  the same bytes.

### 1.2 Format

A descriptor is one JSON object (RFC 8259) in UTF-8:

| Key | Value |
| --- | --- |
| `format` | The string `adtb-descriptor` |
| `version` | The descriptor format version, an integer (§1.4) |
| `edition` | The edition whose prelude sums the bundle's connections receive |
| `prelude` | An object: `error`, the type of the prelude sum `Error` at the edition; `notice`, the type of the prelude sum `Notice` at the edition; `principal`, the type of the schema's `Principal` (the prelude's default for an edition descriptor); `bool` and `option`, each an object from constructor name to constructor id |
| `bundle` | `null` for an edition descriptor; otherwise an object: `name` (`FAMILY-VERSION`), `pins` (a version), `catalog` (a version or `null`), `calls` (an array) |

A version is an object of `position`, the log position as a decimal
string, and `hash`, 64 lowercase hexadecimal digits. Every integer that
can exceed 2^53 is a decimal string. A call is an object of `ordinal`
(an integer), `name`, `kind` (`query`, `txn` or `fn`), `params` (an
array of objects of `name` and `type`, in declared order) and `result`
(a type). Calls appear in ordinal order.

### 1.3 Types

A type in a descriptor is the JSON form of the type descriptor of
[../spec/wire.md §7.2](../spec/wire.md#72-resulttype), one object per
descriptor, with a key `kind`:

| `kind` | Other keys | §7.2 first byte |
| --- | --- | --- |
| `I8`, `I16`, `I32`, `I64`, `F32`, `F64`, `Text`, `Bytes`, `Instant`, `Date`, `Time`, `DateTime`, `ZonedDateTime`, `Duration`, `Period`, `SortKey` | none | 0x01 to 0x11 |
| `Decimal` | `scale` | 0x07 |
| `Uuid` | none | 0x12 |
| `record` | `name` (empty when anonymous), `args`, `fields`: array of `name` and `type` | 0x20 |
| `sum` | `name`, `args`, `ctors`: array of `tag` (a decimal string), `name` and `fields` | 0x21 |
| `set` | `element` | 0x22 |
| `key` | `relation`, `ctors` (array of decimal strings), `value` | 0x23 |
| `newtype` | `name`, `args`, `inner` | 0x24 |

Invariant: for every type the tool writes, its JSON form and its §7.2
bytes describe one tree, field for field and tag for tag. An SDK
therefore decodes a ResultType and reads a descriptor into one
representation, and its generated codecs and its ad hoc decoder agree.

`args` holds the type arguments of a declared type, in the order of its
parameters, wherever the type is reached: empty for a type that takes
none and for an anonymous one. The bytes of §7.2 state none, so a type a
server sent has none, and no reader compares a type's arguments with a
server's. An argument says which type it is and not what it holds, which
the fields of the type that takes it state where they hold it. It is an
object with a key `kind`:

| `kind` | Other keys |
| --- | --- |
| The base types and `Decimal` | As above |
| `declared` | `name`; `args`, its own arguments; `ctors`, the names of the constructors its values are of, or `null` for every one |
| `key` | `relation`; `ctors`, the names of the constructors it names, or `null` for every one |
| `tag` | `of`, the argument whose tags are the values |
| `set` | `element`, an argument |
| `record` | `fields`: array of `name` and `type`, an argument; an anonymous record in the order written, `()` with none |
| `sum` | `ctors`: array of `tag`, `name` and `fields`; an anonymous sum |

An argument nests one level below the type that takes it. A type nests at
most 256 levels, its arguments included and the set a call's result is
left out: the tool refuses a deeper one and so does each reader.

### 1.4 Versions

The format version is one integer. Any change to the format, a key
added included, takes the next integer. The one format is 3: the tool
writes it alone, and both SDKs and the corpus tools read it alone. No
release wrote 1 or 2. A change that takes 4 comes with every reader
here, with what the tool writes and with each file of `sdk/editions`; it
keeps the code that writes 3 only when a release has.

A generator and a client accept exactly the format versions they list.
On a descriptor whose `format` is not `adtb-descriptor`, whose
`version` is not listed, that lacks a key its version requires, or that
holds a key or a `kind` its version does not define, they refuse,
naming the version found and the versions they accept, and write
nothing. No reader maps an unknown version, key or kind to a known one.

### 1.5 Editions in an SDK

`sdk/editions` holds the descriptor of each edition the SDKs implement,
as written by `adtb describe --edition`, one tracked copy that each SDK
reads (§5). The client asks for one of them in an ad hoc Hello's `edition`
option and decodes every Error by the edition Ready names. A Ready
naming an edition the SDK holds no descriptor for ends the connection
with an error naming the edition. No SDK names a constructor id of a
prelude sum in its source; each comes from a descriptor.

## 2. What each SDK provides

### 2.1 Client

Each SDK's client implements, for protocol 3.0:

- Unix socket and TCP with TLS 1.3 and ALPN `adt`, the preface, Hello,
  the one round of AuthChallenge and Ready, refusing a Ready whose version is
  outside its offered range.
- Mechanisms `peer`, `certificate`, `SCRAM-SHA-256` and
  `SCRAM-SHA-256-PLUS` with `tls-server-end-point` channel binding,
  computed from the server certificate's DER by the table of
  `adtb_wire::cert::end_point`. Under `SCRAM-SHA-256-PLUS`, a server
  certificate whose signature algorithm that table lacks refuses
  before Hello. SCRAM over TCP
  without TLS refuses before connecting. A server-final message that
  does not verify ends the connection.
- Call, CallText with typed parameters, Begin, Call and CallText with
  `txn`, Commit, Rollback, Cancel sent in the same write as its request
  or later, Credit granting back each data frame's bytes, Ping and
  Goodbye.
- The retry contract of [../spec/wire.md §6](../spec/wire.md#6-transactions)
  as `adtb-client` states it: a `transact` that reruns its function in
  a fresh transaction on `Retry { Serialization }` up to a stated
  number of attempts, rolls back on any other refusal and never wraps
  a single call in a retry loop, which the server owns
  ([server.md §2](server.md#2-retry)).
- Request numbers under a nonzero client id: numbers drawn above a
  stated last one, and a write or Commit carrying one held as a request
  the caller sends again unchanged while its failure leaves its outcome
  unknown, as `adtb_client::Request` and `Error::is_unsettled` are. Of
  the Errors on the request's own stream only `Fatal { Storage }` leaves
  it so; `Rejected { RequestCommitted }` says that the request committed
  ([../spec/wire.md §11.2](../spec/wire.md#112-errors-of-the-protocol)).
  An error does not know what it answers: one of a request that cannot
  commit, a call inside a transaction, a Begin or a Rollback, may say
  that a commit is in doubt, and there is none.
- An Error on stream 0 after Ready ends the connection: each request
  open then fails with an outcome unknown, the Error its cause.
- A Push after Ready is dropped, whatever requests and transactions are
  open. Its body must be one value of the edition's `Notice`
  ([../spec/wire.md §10](../spec/wire.md#10-pushes)); any other closes
  the connection as malformed.
- Errors as typed values: the class (`Retry`, `Rejected`, `Fatal`),
  the reason's constructor name and its fields read by the edition
  descriptor, and the value's bytes. A refusal before Ready maps its
  code by the table of
  [../spec/wire.md §3.1](../spec/wire.md#31-sequence), which the
  protocol fixes; an unknown code is an error naming the code.
- Ad hoc results as dynamic values: each item's ResultType decoded by
  §1.3 and its rows by that type.

An error a request or a connection is refused with before it is sent
names the parameter, field or option it is about and the reason, and
holds nothing of the value the caller passed, which may be a password.

`sdk/malformed.json` states what a server may send in each phase of a
connection, a request of each kind open and a Goodbye sent among them,
and for each row whether the bytes break the protocol, whether the
client closes the connection and whether the outcome of the request open
is then known. Its values come from the section of
[../spec/wire.md](../spec/wire.md) each row names. Each SDK's unit
tests, and those of `adtb-client`, send every row to their client and
fail on one they cannot send. A row marked `typed` holds elements that
do not read at their type, their count as it should be: `adtb-client`
leaves them to its caller, who gives the type, and goes on. A count
needs no type, so every client closes the connection on one that does
not read or that is more than one and more than the bytes after it.

The client fails closed: an unknown message kind, a message on the
wrong stream, a tag outside a value's static type
([../spec/wire.md §4.3](../spec/wire.md#43-records-and-sums)), an
Error whose class or reason tag the edition lacks and a non-canonical
encoding each close the connection as malformed.

The TypeScript client is asynchronous, as Node's sockets are. The Python
client is synchronous: a call blocks its thread and returns the reply.
Generated functions then read as any other Python function, and one
client serves a program with threads, one without and, through
`asyncio.to_thread`, one on an event loop; an asynchronous twin would
double the interface and the code the generator writes. So:

- Any thread may use a client. Requests of several threads run at once,
  each on its stream, and `start_call` and `start_text` start several
  from one thread. A thread may cancel a request another waits for.
- The client starts no thread. It reads while some thread waits, so a
  request started and never waited for holds its call once its credit is
  spent. A write waits for the socket, reading meanwhile, so a server
  that writes first cannot block it. Before a request it takes what has
  arrived, so one made after the client could read that the server closed
  an idle connection is known not to have been sent.
- An exception raised in a thread that waits, such as a KeyboardInterrupt,
  stops no other thread, at whatever point it comes. It ends the
  connection when it may have cut short the moving of bytes or a change of
  the protocol's state, and only then. No reply that has not come is given
  as a value.
- `Protocol` in `protocol.py` holds the state of one connection, takes
  and gives bytes, and does no I/O: `Connection` carries it over a
  socket, and an asynchronous client would carry the same one.
- SCRAM binds the channel exactly when there is one: a password over TLS
  is `SCRAM-SHA-256-PLUS`, over a Unix socket `SCRAM-SHA-256`. No option
  asks for the other, which no listener accepts.
- The text of an error holds nothing the server sent. A refusal's text is
  its `detail`, and the reason's fields and the value of an Error are
  attributes.
- A type of 256 levels reads and writes within the interpreter's default
  limit of 1000 frames, one frame for each level.

### 2.2 Generator

Each SDK's generator reads one descriptor (§1) and writes one source
file in its language holding the bundle's binding (name, pinned
version, catalog pin and edition, for Hello), a host type per declared
and anonymous type the calls reach, an encoder and a decoder for each,
and one typed function per call taking the host values of its
parameters and returning the host value of its result. It never reads
a bundle or log file.

Host types:

| Wire type | TypeScript | Python |
| --- | --- | --- |
| `I8`, `I16`, `I32` | `number` | `int` |
| `I64` | `bigint` | `int` |
| `F32`, `F64` | `number` | `float` |
| `Decimal s` | the SDK's `Decimal`, a `bigint` unscaled value and its scale | `decimal.Decimal` |
| `Text` | `string` | `str` |
| `Bytes`, `SortKey`, `Uuid` | `Uint8Array` | `bytes` |
| `Instant`, `Date`, `Time`, `DateTime`, `Duration`, `Period`, `ZonedDateTime` | an SDK class holding the wire fields | an SDK class holding the wire fields, with conversions to `datetime` types that fail on a value outside their range |
| `Bool` | `boolean` | `bool` |
| `Option T`, `T` no `Option` | `T` or `null` | `T` or `None` |
| `Option T`, `T` an `Option` | the SDK's `Some<T>` or `null` | the SDK's `Some[T]` or `None` |
| `Set T` | `readonly T[]` | `list[T]` |
| `()` | `null` | `None` |
| A record | a readonly interface | a frozen dataclass |
| A sum of nullary constructors only | a union of string literals | an `enum.Enum`, each member's value its id |
| Any other sum | a union of readonly interfaces, each with `$ctor` naming its constructor | a union of frozen dataclasses, one per constructor, named for the sum and then the constructor |
| `Key r.S` | a branded type over the key value's host type | a generated class per relation holding the key value |
| A newtype | a branded type over the wrapped type's host type | `typing.NewType` of the wrapped type's host type, or an alias of one that is no class |

`Bool` and `Option` are the sums with a name whose constructor ids are
all among the descriptor's `prelude.bool` or `prelude.option`: an
anonymous sum numbers its constructors from 1, as the prelude does, and
the type of ad hoc text's result may list one constructor of them alone,
as that of `True` does. `T or null` holds for a `T` that `null` is no
value of: an `Option` of `()`, as of an `Option`, is `Some<T>` or `null`,
through any newtype or key. A set's encoder writes its elements in
ascending order of their encodings, each once. The dynamic values of
ad hoc results (§2.1) are the host values of this table.

No Python source names the classes of a dynamic value, so the SDK gives
them:

- `Record` is the frozen dataclass of every record and every constructor:
  `fields` by name and `ctor`, the constructor's name or `None`. A class
  made for each type could not hold a field named by a keyword of Python.
- `Choice` is the `enum.Enum` of a sum of nullary constructors, one made
  for each result. Two of its members are equal when the names of their
  sums, their names and their ids are. A sum of nullary constructors one
  of whose names is no constructor name of the language is malformed. A
  parameter takes a member of any `Enum` by its name.
- `Key` holds a key's value and the name of its relation, and a parameter
  takes one of its type's relation alone.

A `Decimal` parameter takes any number its scale holds exactly, and a
float parameter an `int` it holds exactly. The classes of dates and times
convert to `datetime`, `date`, `time` and `timedelta` and from them;
`ZonedDateTime` converts to a `datetime` of its `ZoneInfo`, which fails
too when the host's rules of the zone give another offset, and `Period`
converts to none, since `datetime` has no type of months.

The generator refuses, writing nothing, a descriptor it does not
accept (§1.4), one of an edition the SDK does not implement or whose
`Bool` or `Option` has other constructor ids than that edition's, a
bundle whose name is no `FAMILY-VERSION`, a name with a character no name
of a schema has, an item whose name the target language reserves or generated code uses, two
items that take one name in the target language, and a type outside §1.3.
The refusal names the item, and both of two. It renames none.

Each generator names an instance of a parametric type by one rule: the
declared name without its module, then the name of each argument in
order, with nothing between, so `Page Pet` is `PagePet` and
`These Text (Option I64)` is `TheseTextOptionI64`. The name of a field or
a relation is put in upper camel case, each part between underscores
capitalised. The name of an argument is:

| Argument | Name |
| --- | --- |
| A base type | Its kind, `I64`; `Decimal s` is `Decimal` and the scale, `Decimal2` |
| A declared type | Its name by this rule, then the names of its constructors when it is of some of them alone, `PetCatDog` |
| `Key r.S` | The relation's name and `Key`, then the names of the constructors when it names some alone, `PetsKeyCat` |
| `Tag T`, `Set T` | `Tag` or `Set`, then the name of `T` |
| `()` | `Unit` |
| An anonymous record, which has no name of its own | The names of its fields in the order written, `IdFullName` |
| An anonymous sum, which has none either | The names of its constructors in the order written |

Two instances are one item when their names and every argument are the
same, whatever the arguments' names here. Two that differ and yet take
one name, as `Box ({ a: I64 })` and `Box ({ a: Text })` do, or an instance
and a declared type of its name, are two items of one name, which refuse,
naming both with their arguments.

The TypeScript generator is run so, in `sdk/typescript`:

```text
node gen/main.ts DESCRIPTOR [--sdk SPECIFIER] [--out FILE]
```

It writes to `FILE`, else to standard output, code that imports the SDK
by `SPECIFIER`, by default `adtb`, and exits with 2 on a refusal. The
file holds the binding, then each call in ordinal order, each after the
types it is the first to reach and each type after those it names. The
same descriptor gives the same bytes. `src/host.ts` holds what the code
is made of:

- Each type has one name for its host type and for its host, the value
  whose `encode` and `decode` are its encoder and decoder. `tsc` checks
  that the two agree.
- A declared type takes its name without its module, and the key of a
  relation `pets` the name `PetsKey`. An instance of a parametric type
  takes the name of the type and then the name of each argument (below).
  An anonymous record or sum takes the name of where it is written:
  `Row` after the call's name for an element of a result, `Value` for
  any other result, the parameter's name and `Arg`, and a field's name
  after the name of the type that holds it.
- A declared sum reached with some of its constructors in one place and
  others in another has one type, of every constructor reached. A place
  that takes fewer takes the part of it they make, `Extract` of a union
  or `PetsKey<1030n>` of a key. The names alone of the constructors of a
  type whose fields are reached too are a union of literals without a name.
- A key and a newtype carry their type, a newtype its arguments too, and
  `of` makes one of a value of the wrapped type. A `null` carries none,
  so a newtype over an `Option` takes a bare `null`.
- A call is a function of a client and the call's arguments, an object by
  parameter name, `null` for none. It returns the result's host value
  and the End. On a connection that does not bind the code's bundle at its
  version it refuses before sending. It throws an `IncompleteError`, which
  states the End and the elements that came, when the call took effect but
  its result was cut off. `Client.start` and `Client.request` make the same
  call with a Cancel and under a request number.

The Python generator is run so, where `adtb` is importable:

```text
python3 -m adtb.gen DESCRIPTOR [--out FILE]
```

It writes a module that imports `adtb`, in the order of the TypeScript
one and under the same two promises: an exit with 2 that writes nothing,
and the same bytes for the same descriptor. `adtb/host.py` holds what the
code is made of:

- A type `Pet` has its host type under its name and its host, whose
  `encode` and `decode` are its encoder and decoder, under `_Pet`, which
  no code but the module's own needs. A record's host is made of an
  instance of its class that holds the host of each field in the field's
  place, so `mypy` checks that the two agree.
- The names are those of the TypeScript generator, but a constructor with
  its own class, `PetCat`, takes a name too, and so does the sum of the
  tags of a type whose values are reached also, `TagPet`. A place that
  takes fewer constructors than the type has takes a union of their
  classes, or a `Literal` of the members of an `Enum`.
- A key's class is its relation's, whatever constructors a place names:
  the checker does not tell a key of a cat from one of a dog.
- `NewType` wraps a class alone, so a newtype over `()`, an `Option`, or a
  sum of which a constructor has fields is an alias of the host type.
- A name is refused that is a keyword of Python, whatever has it. So is
  one that generated code uses: of a call or a field `adtb`, `builtins`,
  `dataclass` or `enum`, of a call also a builtin type of the table, as
  `list`, and of a type `BINDING`, `Decimal`, `Literal` or `NewType`. A
  parameter may have any of them, and a field that of a builtin type: a
  class with a field `list` names each builtin type by its module,
  `builtins.list`. A type whose code nests more brackets than Python
  reads, about 200 sets of sets, is refused too.
- A call is a function of a client and the call's arguments by keyword,
  `adopt(client, pet=pet)`. It returns the result's host value and the
  End, and refuses and raises as the TypeScript one does. `adopt.of(pet=pet)`
  is the call not yet made, which `Client.run` makes with options, a
  transaction among them, `Client.start` with a Cancel and
  `Client.request` under a request number. The options are apart from the
  arguments, so a parameter may have the name of any of them.

## 3. The corpus through the SDKs

The SDKs run the cases `cargo conformance --parity` runs
([../spec/wire.md §14](../spec/wire.md#14-parity-with-the-in-process-api)),
against `adtb serve`, without interpreting the script language. Rust
exports each case as a trace, each SDK replays the trace and writes
what it observed, and Rust compares.

### 3.1 Export

```text
cargo conformance --parity --export DIR [selection]
```

For each selected case the parity runs as it does without `--export`,
and that one run gives both the case's verdict and its trace. Each case
that has an operation with a wire form gets a directory under `DIR`
named by its path, holding:

- `trace.json`: the operations of the wire run, each as the Rust
  client made it, paired with the outcome the run in process observed;
- `setup/`: the files the operations start from, the database's among
  them (§3.2);
- `deploy/NN.adb`: the text of each bundle the server deploys as it
  opens the database, numbered in the order given;
- `bundles/NAME.json`: the descriptor of each bundle an operation binds
  to, written by the function of §1.1 in the newest format, as
  `adtb::NEWEST_DESCRIPTOR` names it. The export reads each back by that
  format alone, and the runner of each SDK generates code from each one
  exported.

`DIR/tls/` holds a certificate authority, a server certificate and key
for `127.0.0.1`, and a client certificate and key, as PEM files, for
the end-to-end tests (§3.6). The export prints, for the selection, the
cases exported, the operations exported, and the cases not exported
and the cases cut short, each by the kind of step that stopped them. A
case passes only while the export leaves it out as
`crates/adtb-conformance/export-unexported.txt` lists it, with the kind
of step, so a case newly left out fails it.

A case's directory is written under `DIR/.partial` and renamed to its
place once the case passed, and the export removes what an earlier one
left of a case before it runs it. So a trace in place is whole, and is
of a case that passed in the last export that selected it.

The parity tests of the suite are such an export when
`ADTB_PARITY_TRACES` names a directory by an absolute path; unset, they
write no trace. `cargo xtask check` alone sets it, when it replays the corpus (§5).
They export every conformance file and each engine script, but one of an area
spread over several tests (`authority`, `bundles`, `catalog`, `oplog`,
`registration` and `roles`) that shows in process nothing that no script
before it in its test does: a form of step with its prefixes, a type a
parameter or a result names, an operation with its outcome or its refusal's
reason, the order of two operations or a nesting of a result's type. A script left out has a file of its name under `DIR/.left`, and a
replay and a comparison ask no trace of it. With `ADTB_PARITY_EVERY` set, as
`cargo xtask check --all` sets it, and under the nextest profile `deep`,
they export every script.

The cases a selection exports are known without running them: each case
of the corpora but those `export-unexported.txt` lists and those
`crates/adtb-conformance/parity-reach.txt` lists as run in process only,
two lists the parity holds exact. A replay and a comparison take the
same selection, by default every case, and require the trace of each of
those cases by name.

### 3.2 Setup and cut

A case's steps up to its first operation with a wire form are its setup.
The export runs the setup in process on a simulator whose wall clock
starts a minute before the export, closes the database and writes the
files it leaves under `setup/`, a block of zeros as a hole. In simulated
time no limit passes that the case does not let pass, so before the
close the export lifts each file setting whose default a replay could
outlast, `TransactionLimit` and `StreamIdleLimit`, by `set setting`. A
case one of whose steps sets one of them, or reads `catalog::settings`,
keeps it as the case leaves it, so no step observes that the export
lifted it. The simulated clock can run ahead of the host's, so a case
whose setup ends past the host's clock fails: a server started on a
setup in place reads a time after each one it holds. A setup step of a
kind outside a listed set (schema, roles, grants, registrations, reopens
and seeds) leaves the case unexported, counted by that kind: a knob, a
host function, a planted fault or a clock step changes what the server
does in ways `adtb serve` cannot reproduce.

After the setup, a step with no wire form ends the trace, as a step
acting on the database's pages, I/O or processes ends the parity's
comparison: the trace holds the operations before it and names the
step's line and kind. Steps the export lists as changing nothing a
later operation observes are left out and counted by kind instead.
An unlisted kind cuts.

A case with no operation with a wire form is not exported; the parity
already counts it by kind as in process only, and no SDK runs it.
A case `crates/adtb-conformance/parity-differs.txt` lists is exported
and carries its listed differences, which the comparison (§3.4)
expects of each SDK as it does of the Rust client.

### 3.3 Trace and replay

No timing of the host decides an answer of a replay. A replay serves
with `adtb serve --only-asked`, a switch of `adtb-shell`'s `testing`
feature, which no shipped binary has. The engine then starts no
thread that works of its own, as the clock passes or once what the calls
before left makes it due: no background vacuum with its statistics,
scrub, query window, ledger seal, wait sample or log archiving. A file
its last process did not close owes a mend pass, work of the engine's
own, so the open fails, naming the file. `Role::work` in `adtb-store`
states when each thread the engine starts works, so a new one states it
too. The runs in process that a replay or the parity compares hold the
background vacuum by the same table; the others work there as the
simulated clock passes, which an `advance` step moves, and that step ends
the trace. `cargo conformance` without `--parity` runs the conformance
files beside the background vacuum. The switch also puts no limit a
replay can reach on a connection's handshake and close. Work a statement
starts runs as ever.
A wait of the runner's own, for a server to listen or for a reply, ends
in a problem of the replay, never in an answer: the replay of that trace
stops at the operation, reports the trace and the line, and leaves no
observed file. An operation the runner could not make, for a lost
connection as for a transaction that is not open, ends so too, never in an
outcome. A request the client refuses before it sends any of it is
observed as `unsent`, which states no reason of the client's and so is
one outcome in every language, compared whole.

A replay also ends so when the server broke the protocol on a connection
of it, whenever that shows: in what an operation returns, in why the
connection ended though the operation succeeded, and in what comes before
the Goodbye or after it. The run over the simulated network that `--parity`
compares, and so an export, fails alike.

Each operation that takes over 60 s is printed by its trace and line. The
bound finds a call that waits for nothing, and is far past what the
slowest operation takes on a slow machine that runs every replay at once,
about 11 s. One that `crates/adtb-conformance/replay-slow.txt` does not list, with why it
may, is a problem of the replay, which goes on. The export writes what the
list states into the trace, so every runner reads it there, and fails on a
line listed where the trace has no operation. Each runner prints the
longest any other operation took.

A trace is one JSON object. Its version is read as §1.4 reads a
descriptor's.

| Key | Value |
| --- | --- |
| `format`, `version` | `adtb-trace` and 6 |
| `case` | The case's path |
| `client_id` | The client id each Hello states, in hexadecimal |
| `passwords` | An object from each role of the setup and of an operation to its password (below) |
| `setup_roles` | The roles whose password the setup holds |
| `deploy` | The path of each file of `deploy/`, which the server takes as `--bundle` in that order |
| `database` | The database's file under `setup/` |
| `settings` | Each open setting of the setup's last open that `adtb serve --option` takes, `NAME=VALUE` |
| `cut` | The `line` and `kind` of the step that ends the trace, or `null` |
| `left_out` | The steps left out, by kind |
| `typed` | How many calls of the wire run had their result type checked against their bundle's descriptor (§1.1) |
| `slow` | An object from the line of each operation that may take over 60 s to why |
| `ops` | The operations |

An operation names its line, its connection (role, and bundle or `null` for an ad hoc
session), and one of:

| Operation | Fields | SDK call |
| --- | --- | --- |
| `connect` | none | the client's connect, with the generated binding when bound |
| `call` | call name, ordinal, `args` as wire bytes and as value JSON, `txn` name or `null`, `request` or `null`, `cancel` | the generated function of the call |
| `text` | text, params (name, type, value JSON), `txn`, `request`, `cancel` | the client's ad hoc call |
| `begin` | its options, `txn` name | the client's Begin |
| `commit` | `txn` name, `request`, durability | the client's Commit |
| `rollback` | `txn` name | the client's Rollback |
| `close` | none | Goodbye |

Each operation carries `expected`, the in-process outcome in the form
the parity notes it: result items (ResultType bytes, ordered flag, row
bytes and row value JSON), completion and attempts; or the Error value's
bytes with its class and reason name; or a refusal before Ready by reason; or bound,
opened or `unsent`. A value JSON is the rendering of a wire value by its
type: integers of at most 32 bits and `Date` as JSON numbers; `I64`,
decimal unscaled values and the microsecond counts as decimal strings;
floats as the hexadecimal of their bits; `Bytes`, `SortKey` and `Uuid`
as lowercase hexadecimal; records as objects by field name; a sum's
value as an object of `ctor` and `fields`; sets as arrays in wire order;
keys and newtypes as their inner values.

Every role authenticates by `SCRAM-SHA-256` over the Unix socket. The
export sets in `setup/` the password of the owner and of each role the
setup holds that an operation connects as; before its first connection
as another role, the runner sets that role's password as the schema
owner with `alter role`, whose commit no operation reports and so moves
no rank (§3.4).

Each SDK's runner, for each trace: copies `setup/`, starts `adtb
serve --only-asked` on the copy (§6), generates the code of each descriptor
under `bundles/` with its own generator, makes each operation through
its client and the generated functions, and writes `observed-LANG.json`
holding, for each operation, its outcome in the form of `expected`, with
each row's value JSON rendered from the value its decoder returned (the
generated decoder for a call, the dynamic one for text), and the
messages its client sent. Before a call, it decodes `args` with the
generated decoders, checks their rendering against the value JSON and
passes the decoded values to the generated function. A runner that
cannot make an operation records why and goes on to the next trace.

The runners are:

```text
cargo conformance --parity --replay DIR [--until FILE] [--adtb FILE] [--jobs N] [selection]
node test/corpus/replay.ts --traces DIR --adtb FILE [--until FILE] [--jobs N] [--reply-ms N] [--slow-ms N]
python3 -m tests.corpus.replay --traces DIR --adtb FILE [--until FILE] [--jobs N] [--reply-ms N] [--slow-ms N]
```

The first replays through the Rust client, the second, run in
`sdk/typescript`, through the TypeScript one, the third, run in
`sdk/python`, through the Python one. Each replays `N` traces at
once, by default one for each core, and with `--until` takes each trace
as it is put in place until that file exists. `--adtb` names an `adtb`
binary built with the `testing` feature. The first requires the trace of
each case selected by name; the others take each trace in place, and the
comparison requires them by name.

The runner of an SDK writes the code of each trace's descriptors, the
TypeScript one into `generated-typescript/` beside its `bundles/` and the
Python one into `DIR/generated-python/`, each file named for its trace, as
`mypy` takes no two modules of one name. It connects with the binding that
code holds, and makes each `call` by the function it holds. The value
JSON of the arguments and rows is rendered by the types of the descriptor,
never by those of the generated code. An ordinal the descriptor lacks, which
the server is to refuse, has no function and is sent as it is, as is a bind of a bundle
with no descriptor. At its end the TypeScript runner writes a `tsconfig.json`
naming every file it generated under `DIR`, and `tsc -p DIR` checks them
all under the SDK's own settings. `mypy --strict --disallow-any-expr` checks
the directory of the Python one, and so that no expression there has a type
that holds `Any`. A runner refuses a trace holding a key or a kind of operation it does not know,
and an operation stating what it does not send: a parameter of a text, a
request number with a Cancel, and a request number or a durability of a
Commit. No trace states one.

### 3.4 Comparison

```text
cargo conformance --parity --compare DIR --observed LANG [selection]
```

reads each trace and its `observed-LANG.json` and compares them with
the function `--parity` compares its two runs with: rows by value, as
a multiset unless ordered; refusals by their value's bytes; completion
positions and positions in refusals by rank among the commit positions
the operations reported; generated keys, instants and transaction ids
by rank, as the parity's canonical form states; attempts where the
in-process run states them. The traces in place must be those of the
cases selected (§3.1): it fails naming each one missing and each one
that is of no such case. It also compares each row's value JSON and
each error's class and reason name with the trace's, and each call's
argument bytes as the client sent them with the trace's. A trace with
no observed file fails it. An observed file of
another format, version or language, or one naming a message the table
lacks, fails it. A case passes when its differences are
those its listed entry states, or none. A difference between
`adtb serve` and the simulated server the parity runs on goes in a
list of its own beside `parity-differs.txt`, under the same rules: an
entry names its cause, a defect or a ruling, and passes only while the
case differs as listed, its message compared whole. An entry of that
list may instead state each form a line varies among, agreement
included, or that a line the parity lists agrees. A line only
`parity-differs.txt` lists differs with the messages it lists. What each
states in process is the same whole, since the run in process is
deterministic; what it states over the wire has the same form, a
refusal whole, or how many results or rows came, since keys, clocks and
hashes differ from one server to another. A message prints a log
position, a transaction id and each line of a manifest that moves with
the format or the log by its kind, and names each kind both runs hold
with other values. A text that is a command only the program runs is no
difference where the server refuses it as `Invalid`, naming the command and
that it runs in process. A section of that
list awaiting a ruling fails the comparison, and one that lists no
difference does not read. A Cancel sent with its request is compared
exactly; a case whose Cancel loses the race to its call's end against
`adtb serve` goes in that list.

The SDKs share this one comparison, so the canonical forms and the
list of cases known to differ have one implementation.

### 3.5 Floor

The floor is the parity's: each message of the milestone 10 parity
table (Hello binding, Call, CallText, Begin, Call with `txn`, Commit,
Rollback, Begin in an ad hoc session, CallText with `txn`, Cancel)
occurs in a case. Each runner counts the messages its client sent, one
once the server answers it, so none that was not written, and prints each
count with the traces replayed, the operations made and the servers it
started and reaped, and fails when these differ. The Rust runner also
fails on a message it did not send. The comparison prints which messages
the observed files sent, with the operations compared, and fails on one
none sent. It also fails, with every case selected, when the traces'
`typed` counts sum to under 233.

### 3.6 End-to-end tests

Each SDK also runs, against an `adtb serve` it starts with a TCP
listener on `127.0.0.1:0` and the certificates of `DIR/tls/`, and a
Unix listener: `SCRAM-SHA-256-PLUS` over TLS, `certificate` with a
peer mapping of the client certificate's subject, `SCRAM-SHA-256` and
`peer` over the Unix socket, and a wrong password, an unmapped
certificate and an unknown role each refused with code 2,
`AuthFailed`, and nothing else to tell them apart. Expected values come
from the specification: the refusal codes of
[../spec/wire.md §3.1](../spec/wire.md#31-sequence), the byte examples
of §4.3, §4.4 and §5.3, and the exchange of RFC 7677 §3 that
`adtb-wire`'s tests hold. Each SDK states them in tests of its own: the
encoding of a value is shared but its host value is not, and what would
make host values of a shared table is about as long as the table.

## 4. Toolchains and dependencies

Node.js and Python come from the nixpkgs that `devenv.lock` pins, added
to `packages` in `devenv.nix`; CI loads the same dev shell through
`.github/actions/setup`, so it runs the same versions with no other
step. The attributes are `nodejs_24` and `python313`.

Each SDK's library and generator use the language's standard library
alone:

| Need | Node.js | Python |
| --- | --- | --- |
| Sockets | `node:net` (Unix socket path) | `socket` (`AF_UNIX`, `AF_INET`) |
| TLS 1.3, ALPN, client certificates, the server certificate's DER | `node:tls` | `ssl` |
| SHA-256, SHA-384, SHA-512, HMAC, PBKDF2, random bytes | `node:crypto` | `hashlib`, `hmac`, `secrets` |
| NFC and NFKC | `String.prototype.normalize` | `unicodedata.normalize` |
| JSON | `JSON` | `json` |
| Exact decimals, 64-bit integers | `BigInt` | `int`, `decimal` |
| Tests | `node:test` | `unittest` |
| Running TypeScript | Node's type stripping of erasable syntax | n/a |

The third-party packages are the type checkers, used only by the
checks, fetched through nix like every other tool and pinned by
`devenv.lock`, never by `npm install` or `pip install`:

| Package | Why | Licence |
| --- | --- | --- |
| `typescript` (`tsc`) | Type-check the SDK and the code generated for the corpus' bundles; Node runs TypeScript without checking its types | Apache-2.0 |
| `mypy` | Type-check the Python SDK and generated code; Python does not check annotations | MIT |

No `package.json` or Python project file declares a dependency, and
the repository stage fails on one that does (§5).

Node.js's types are no part of `typescript`, and nixpkgs has no package
of them, so the TypeScript SDK declares the parts of Node's API it uses
in `types/node.d.ts`, by hand from Node's documentation.

What the dev shell holds, verified on 2026-12-23:

| Package | Version | Licence, from its nixpkgs `meta.license` |
| --- | --- | --- |
| `nodejs_24` | 24.21.0, ICU 78.3, Unicode 17 | MIT |
| `python313` | 3.13.15, Unicode 15.1 | Python-2.0 (PSF) |
| `typescript` | 7.0.2 | Apache-2.0 |
| `python313Packages.mypy` | 2.1.0 | MIT |

- Node runs TypeScript with its types stripped, without a flag and
  without a warning, and `tsc` has `erasableSyntaxOnly`, which refuses
  the syntax that needs a transform.
- `String.prototype.normalize` and `unicodedata.normalize` give NFKC.
  Each normalizes by its own Unicode version, and the server by
  another, so a password holding a code point one of them does not
  assign may normalize apart, and the server then answers `AuthFailed`.
- `node:tls` gives the server certificate's DER, the ALPN protocol
  chosen and a TLS 1.3 minimum, and Python's `ssl` the same. Neither
  gives `tls-server-end-point` data (`ssl` names `tls-unique` alone), so
  each SDK reads the signature algorithm from the DER as
  `adtb_wire::cert` does.

## 5. Layout and checks

```text
sdk/AGENTS.md, sdk/CLAUDE.md      working rules for both SDKs
sdk/malformed.json                what a server sends and what a client then does (§2.1)
sdk/editions/EDITION.json         edition descriptors (§1.5)
sdk/typescript/                   package.json (no dependencies), tsconfig.json
  src/                            client, codec, SCRAM, TLS, errors
  gen/                            the generator
  test/                           unit, end-to-end and the corpus runner
sdk/python/                       no manifest
  adtb/                           client, codec, SCRAM, TLS, errors
  adtb/gen/                       the generator
  tests/                          unit, end-to-end and the corpus runner
```

`cargo xtask check` gains a stage `sdk`. It builds nothing: the build
stage builds the `adtb` binary with its `testing` feature and
`adtb-conformance` with the `scripts` feature in one graph with the test
binaries, and the stage starts once the build has passed, beside the suite. It exports nothing
itself: when the check replays the corpus, the suite's parity tests write the traces into
`target/sdk/traces` (§3.1), so one run of a case gives its verdict and
its trace. The tests of the runner run the few cases they name once
more, and write no trace the stage reads. The check replays the corpus unless a replay
passed on the same inputs in the same target directory, and always with
`--all`, which CI passes. The engine's sources but those of `adtb` that
decide the form a client is sent, the simulator's, those of the crates no replay links, the test targets of the
crates it links, the documentation and the lint rules are no input of it,
but for the tests that write the traces. When it does not replay, the suite writes no trace, the stage
runs each SDK's type check, unit and end-to-end tests and compares the
edition descriptors, and both the check's output and the stage's log say
that the replay was left out and why. An engine change that alters what
a TypeScript or Python client sees, but not what the Rust one does, is
then found by CI alone.

The stage runs
the TypeScript SDK's type check, its unit and its end-to-end tests, then
its corpus runner, which takes each trace as it is put in place and ends
once the suite passed, never before, and `tsc`
over the code it generated. Beside it run the same of the Python SDK:
its type check by `mypy --strict`, whose cache is `target/mypy`, its unit
and its end-to-end tests, its corpus runner, and `mypy` once over the code
it generated of the whole corpus. The comparison for each language follows
its replay, and fails on each case whose trace is not there: one the
suite skipped, filtered out or never ran included. The Rust replayer and
its comparison run beside both with `--all`; without the flag the stage's log says it left them out, and the
suite's parity sends each case through the Rust client over the simulated
network.

Each runner serves its copies of the setups in the system's
temporary directory, at most about 310 MB at once. The Rust replay
of 1581 traces, 16 at once, took 41 s there and 181 s on a disk, where
the servers flushed about 26 times a trace, 41000 times in all. Those flushes
slow the tests of the suite that write files. In a whole check of 543 s on
2026-12-23 the stage took 537 s, most of it waiting for traces, and ended
5 s after the suite.
 
The stage fails when any fails, and when an edition
descriptor of `sdk/editions` differs from `adtb describe --edition`. The
check removes all of `target/sdk` but the record of the last whole replay
that passed before any stage starts, so no trace an earlier check left
satisfies this one, and when the suite does not pass
it kills the stage, or does not start it, and reports so. On fewer than
8 cores, and in CI, the stage runs after the damage profile.

The other stages read SDK sources so:

- repo: the stage reads every tracked file and so `sdk/AGENTS.md`. It
  fails on a `package.json` under `sdk/` with a key other than those it
  lists, none of which names a package, on a file whose name ends in
  `.lock` or `.lockb`, on another manifest or lock file by the names it
  lists, Python's `pyproject.toml`, `setup.py` and requirements among
  them, on the block a Python script declares dependencies in, on an
  installed package and on a file there holding an em dash.
- size: counts Rust only. A source under `sdk/` past 1500 lines fails
  the repo stage, as a production source under `crates/` past it fails
  its own; an edition descriptor is no source.
- lint: the TQL rules read Rust; the comment rules of the SDKs are
  held by review under `sdk/AGENTS.md`.
- deny, shear and layers: Rust only; §4 replaces the dependency policy.

Generated code goes under `target/` and is never checked in. Publishing
to npm or PyPI, a built JavaScript bundle, a wheel and a versioned
package release are outside milestone 10.

## 6. Process safety

Each test that starts `adtb serve` owns it:

- It starts it as its child, in a fresh directory of its own, on a Unix
  socket in that directory, or on `127.0.0.1:0` with the certificates
  of `DIR/tls/`, and reads the address from the line the server prints,
  waiting a bounded time and failing past it.
- It stops it on every path, a failure, an exception and an interrupt
  included: SIGTERM, a bounded wait for its exit, then SIGKILL and a
  wait, so the child is reaped before the test returns. In Node a
  `finally` per server and a process `exit` handler kill what remains;
  in Python a `finally`, `atexit` and a SIGTERM handler that raises.
- It removes its directory once the child is reaped.

The `sdk` stage starts each runner in a process group of its own and
kills that group when the runner exits, so a server a killed runner
left is not left running. `cargo xtask check` starts each stage in a
process group of its own and, on SIGINT or SIGTERM, kills every stage
running with every process under it, the runner's group included,
starts no other and fails. The Rust replayer removes its directories on
every path, a panic included, and removes a directory another replay
left only once that replay's process is gone. Each runner counts the servers it started
and reaped and fails when they differ (§3.5).

## 7. Notes for the implementation

Non-binding.

### 7.1 Rounds

| Round | Contents | Exit test |
| --- | --- | --- |
| Descriptor and traces | `adtb describe` over a function `adtb` exports for the server's wire types; the export, the setup file and the comparison of §3; a Rust replayer that runs the traces through `adtb-client` against `adtb serve`; the `sdk` stage; the Node and Python packages in `devenv.nix` | The Rust replayer's observations pass the comparison over the whole corpus with the floor; for every bundle of the corpus, each call's descriptor result type is the one the server's ResultType gives for the same query |
| TypeScript client | §2.1 in TypeScript; the edition descriptor; unit tests on the specification's examples | §3.6 passes, and every trace with no `call` operation passes the comparison |
| TypeScript generator and runner | §2.2 and §3.3 in TypeScript; `tsc` over the SDK and the corpus' generated code | Every trace passes the comparison with the floor |
| Python client | As the TypeScript client | §3.6 passes with calls no generator wrote |
| Python generator and runner | As the TypeScript generator | As the TypeScript generator |

Each round is about 1500 lines. The two Python rounds may run beside
the TypeScript rounds once the first round lands. The Rust replayer
separates a difference between `adtb serve` and the simulated server
from a defect of an SDK: an SDK round starts from a corpus the Rust
client already passes against the same server.
