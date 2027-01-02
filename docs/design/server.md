# Server

`adtb-server` implements the wire protocol of
[../spec/wire.md](../spec/wire.md) as a client of the `adtb` library.

## 1. Calls as tasks

Calls from the server become tasks on the engine's worker scheduler
([execution.md §7.1](execution.md#71-adaptive-compilation-and-morsels)),
the same scheduler that runs the engine's own pipelines.

`RoleBinding::submit`, `RoleSession::submit_text` and the owned `Task`
they return implement §1.1, §1.2, §3.1 and §3.2, and the cancellation,
completion and notification of §1.3 for calls outside an interactive
transaction. The interactive transaction registry of §3.3 and the parts
of §1.3 that name it exist as §5.1 states; `adtb-server` implements the
connection side of §1.3 and the connections of §1.4. This boundary is
separate from the synchronous embedded-owner entry points of §4; those
remain usable with their existing meaning. The names in the operation tables describe
ownership, not public Rust methods.

### 1.1 Submission and ownership

Precondition: the server supplies an engine-issued role session and
call options. A registered call also supplies a binding (§3) and
arguments decoded using its immutable layout. Unbound ad hoc text is
submitted for the engine's schema and grant checks under the role
session. Wire decoding does not confer authority.

| Operation | Engine contract |
| --- | --- |
| Submit | Take ownership of arguments and options and return one owned task, or refuse without executing the call. Reserve a bounded queue entry before accepting queued work. |
| Observe | Return available metadata, a result batch, completion, or pending; never run a statement on the observing I/O thread. A pending observation registers a wake notification without a lost-wakeup window. |
| Supply capacity | Allow bounded result production under the call's memory grant. Capacity is a memory reservation, not wire credit. |
| Release batch | Release its reservation once the transport has consumed or discarded it. Holding a batch keeps its reservation charged. |
| Acknowledge drain | Mark the result delivered only after its last encoded bytes have been sent. Releasing an engine batch after encoding is not this acknowledgement. |
| Cancel or drop task | Request cancellation without waiting for a worker; resolve effects and release resources as §1.3 states. |

The task owns its admitted call, retry state, result buffers and
completion record. It owns a self-contained call's snapshot or an
operation claim on a registry transaction (§3.3). Sessions and bindings
are owned handles; a task retains what it needs without borrowing a
socket, connection callback stack or mutable embedded transaction.
None of these handles keeps a closed database usable.

### 1.2 States and result capacity

| State | Resources and progress |
| --- | --- |
| Queued | A bounded admission entry and owned request; no execution worker. Cancellation or deadline removes the entry. |
| Running | Engine workers execute finite units under the call's grant and bundle quota. |
| Waiting on a dependency | Retain the call's transaction state, release its worker, and resume when the dependency or a stop condition is ready. |
| Waiting on output | Retain the call and read snapshot, with bounded buffered output and reservations; resume production when capacity is available. After production ends, wait for drain acknowledgement or abandonment. |
| Committed with output remaining | Preserve the write's commit position and attempts while draining bounded result storage. No later cancellation changes the commit. |
| Finished | Retain completion metadata while the task handle exists; release execution, snapshot, admission and unused buffer resources. Outstanding handed-out batches retain their own reservations until released. |

Admission and grant accounting follow
[../spec/catalog.md §8](../spec/catalog.md#8-resource-control).
A task waiting for its memory grant, a transaction, a safe snapshot,
the earlier requests of its interactive transaction or capacity holds no
worker; one waiting for I/O or for its commit to be durable keeps its
worker, which neither needs and which hands on the completions it
receives meanwhile ([runtime.md §2.2](runtime.md#22-the-worker-loop)).
Such waits retain no page latch. Queue limits and deadlines apply while a
call is queued, as well as while executing where applicable. Owned
queued arguments and task metadata count against admission bounds;
a queue entry limit alone does not bound their storage.

The server owns frame splitting, wire credit and its encoding buffers.
It supplies a stream's task at most 64 KiB of capacity at a time, no
more than the stream's credit, and only while the stream holds no result
data it has not framed. A batch stays charged to the call's grant until the
server releases it, which it does once the encoded rows it has taken of
the call are framed, so what it holds of a result is bounded by the
grant of its call, the batches taken by that one supply and the batch
that passes it. The engine forms batches while capacity
remains and stops at the first that uses it up, so a batch may pass the
capacity left by its own size. It evaluates one set-valued query a unit
at a time as capacity comes where it can, and forms every other result
whole before its first batch, charged to the call's grant (§5.1). A read
snapshot stays held until its result is drained or abandoned, including
while wire credit is exhausted.

No result of a self-contained write reaches the server before commit.
Attempt-local output is charged to the grant and refused past it; a
failed retry publishes none of it.
Committed output can then drain without holding the write transaction
open. Completion identifies the pinned result layout and distinguishes
a self-contained read's snapshot position, a committed write's position
and attempt count, and an interactive call's provisional result. The
server counts elements actually sent for wire End.

### 1.3 Cancellation, completion and notification

Postconditions:

- Cancellation before a self-contained write commits discards the
  attempt and its output. Cancellation after commit preserves the
  committed completion; it never reports an uncommitted cancellation.
- A query can yield rows before a later failure; that failure is the
  completion. Cancelling or abandoning it releases its snapshot and
  unconsumed output. No success completion is invented for partial
  failed output.
- Cancelling an interactive call rolls back that call's effects and
  releases its active-operation claim, leaving its transaction open.
  A serialization failure instead aborts the transaction (§3.3).
- On disconnect the server drops its call handles, not its database's
  transaction registry. Begin, Commit and Rollback run to their own
  engine outcomes: wire Cancel is ignored, and losing their reply
  observer does not cancel the operation. A disconnect cannot reverse
  a completed commit.
- For stream idle expiry the server requests abandonment of remaining
  output. An uncommitted call fails with StreamIdle; a committed call
  retains its commit completion and marks its output incomplete, as
  [../spec/wire.md §5.8](../spec/wire.md#58-stream-idle-limit) states.
- Cancellation, idle expiry or a drop after the drain acknowledgement
  changes nothing: a read still commits and settles as read, and a
  write keeps its complete commit completion.
- Once an outcome is settled, status observations return the same
  outcome. Delivering batches consumes them once; observing completion
  does not replay them. Dropping the handle releases its completion
  record; durable request replay, when requested, is separate (§3).

A request has one ending, decided once by the engine and not by the
transport. It holds four facts that agree: the reply, what a call leaves
its interactive transaction, the outcome of the request number, and the
row of the audit.

- It is decided under the lock a cancel, a drop, an idle expiry and a
  terminate take. One of them recorded before is the ending of a call
  that has not ended; one recorded after changes none of the four, except
  that a request other than a cancel, and a cancel of a call of an
  interactive transaction, abandon the output, and so does a deadline
  that passes before the output is drained. The completion of a call that
  has no result is never incomplete.
- A call has ended once it committed, once its statements ended in an
  interactive transaction, and, for one that replays a committed
  request, once its result is formed, whatever of its output is still to
  be sent. A read, a command that writes nothing among them, ends when
  its output is drained.
- Once the commit record may be in the log, the ending is the outcome of
  the commit, or the storage failure that stopped the database.
- The end of the call's transaction by the engine, for a conflict, a
  limit or a failure to take its statements back, and the failure of an
  abort record are the ending whatever was asked before. These, a
  Rollback and the abort of an attempt that is rerun end the transaction
  where they are met, before the ending is decided.
- A row of the audit commits before the reply can be observed, and a
  failure of the row is the reply. A call stopped before it started, and
  not being checked, answers at once, whether or not a worker is free,
  and so does any call stopped while a compaction or `apply migrations`
  waits to switch or switches and keeps its row from being written;
  its row, which holds that answer, follows, and is lost when the
  database closes or stops first.
- A request that finishes, fails, is stopped, is handed back by the
  admission queue or is cut short by a fatal I/O failure ends this way,
  a Begin, Commit or Rollback too. One its submit refuses has its row
  written before the submit returns the refusal, a call naming a
  transaction it may not use included, except one refused
  `TransactionBusy` or `Overloaded`; a resend that joined it gets the same
  refusal.

Final delivery needs no result capacity, so an exhausted stream
cannot prevent error or commit metadata from becoming observable.

A fatal I/O failure of the log or the data file, on whatever thread it is
met, wakes every call of the scheduler once, where the database stops,
whatever each waits for: its next step finds the database stopped and ends
it with that failure. The wake takes no lock. A thread of the program's
that waits within a call looks for the failure at each poll and raises it.
An engine's thread that waits for the bundle writer lock waits until its
holder, which the failure ends, lets go.

Notifications signal that an observation may make progress; they
carry no execution ownership and may be coalesced or spurious. The
consumer rechecks state after registering interest. Notifications must
not invoke transport code while an engine latch or state lock is held.
The boundary accepts no socket-runtime executor or runtime-specific
future; adapters may connect its readiness to their own event loop.

Rulings: net/server/async, net/task-boundary/owned,
net/task-resumption-cost/implement, net/flow/held/idle-limit

### 1.4 Connections on the workers

A connection is work on the scheduler's workers, not a thread, over the
socket ops and worker loop of
[runtime.md §2.1 and §2.2](runtime.md#21-sockets). An open connection
with no running call holds its socket, its buffers and one `Recv` in
flight, as [../spec/wire.md §1.4](../spec/wire.md#14-server-scheduling)
requires. Built: a connection's buffers, bounds, `Recv`, `Send` and
end, the listener, the reaper's handshake limit and stream idle wakes,
the shutdown order, TLS on a TCP listener, and over them the wire
protocol's preface, Hello with peer, certificate and SCRAM-SHA-256
authentication and binding, AuthChallenge and AuthResponse, Ready, Call and CallText with
their ResultType, Rows, End and Error, Begin with its TxnOpened, Commit,
Rollback and a Call or CallText naming a transaction over the registry
of §3.3, Credit, Cancel, Ping, Goodbye,
the stream idle limit and `Retry { Shutdown }`. Not built: Append,
AppendData and AppendEnd,
answered `Fatal { Malformed }` as the feature `arrow` not granted,
Subscribe and FeedAck, answered `Fatal { Malformed }` as the feature
`feeds` not granted,
assertions, compression and the admission byte bound on a request's bytes
([runtime.md §7.8](runtime.md#78-sockets-slices-and-open-questions)).
The stream idle limit is the file's `StreamIdleLimit` as Ready is
built, and as each stream opens for that stream.

Postconditions of a connection:

- A step of a connection decodes the frames received, submits requests
  as tasks (§1.1), encodes what its tasks have produced, and submits at
  most one `Recv` and one `Send`. It runs no statement, and it waits on
  no socket and no task on its worker. Connection steps run ahead of
  call steps and outside the admission bounds; a connection woken
  several times before it runs takes one step.
- It keeps a `Recv` in flight while its received and unconsumed bytes
  are under its read bound. It consumes each Credit, Cancel, Ping and
  Goodbye as it arrives, so a client's Credit and Cancel reach their
  tasks while its requests wait. A request whose bytes pass half the
  admission byte bound is refused as
  [../spec/wire.md §8](../spec/wire.md#8-admission-and-overload)
  states, and its later frames are discarded unbuffered. Reading
  pauses only while the messages it holds of no stream's result, such as
  a Pong or the error of a refused request, pass the bound of its
  outbound buffer, which a client that does not read reaches.
- What it makes the server hold is one count: the partial messages, the
  requests the engine has not let in or that wait for room to decode
  in, those queued messages and, apart
  from them, the result data and final messages not yet framed, which
  the grants of their calls bound. A call that violated a constraint
  keeps its grant until its Error is framed, or until its client has kept the
  stream waiting for the idle limit, from when on the Error is in the
  count. What keeps the grant keeps the call's row of `sys::calls`. A request is refused `Overloaded` when the
  requests waiting and it pass the bound on one message, and a connection
  whose count outside the grants passes four times that bound is closed
  without a reply. Bytes that wait for credit pause no reading, since the
  Credit is read.
- It encodes frames into a bounded outbound buffer, one frame per ready
  stream in turn. It encodes a stream's result data only within the
  stream's wire credit, splitting a message larger than it and taking
  the credit as it encodes each frame, and supplies the stream's task
  capacity as §1.2 states, only once the data it holds is framed, which
  needs that credit and the buffer's room, so a stream without credit or a peer that does not read stops production at
  the engine's bounded handoff (§1.2). It acknowledges a result's drain
  once the `Send` of its last bytes has completed. A stream that ends
  inside a message drops the rest of it.
- A `Recv` of zero or a `Reset` on its socket is a disconnect, as §1.3
  and §3.3 state.
- It ends by sending its final frames, shutting its socket's sending
  side, then both sides, waiting for every op in flight on the socket
  and closing it. No socket is closed with an op in flight.
- No phase of it waits for its peer without an end. Before Ready the
  handshake limit ends it. While it serves, its streams have their idle
  limits, each over as soon as its client has taken nothing of the
  connection for the limit, or a tenth of it, 1 second at least, for a
  stream without credit after another ended so, until the client grants to
  those that wait, and it stays open for as long as its client keeps it or
  until its session serves no more: once `terminate session`
  ended it, which wakes the connection, or a fatal I/O failure stopped the
  database. It then reads nothing more, stops its streams, and has the linger
  limit from that turn as its drain deadline. A client that has ended its
  sending side has closed the connection: once what was framed is sent, the
  connection closes and cancels the calls still open. It closes at once, as
  it does where nothing more is served and replies are still to be framed,
  when the client has taken nothing for the idle limit. Once its
  service ends it has one drain deadline: that of the server's shutdown,
  at once for a connection past its bound, else the listener's linger
  limit from then. It sends its last frames until the deadline, then
  reads and drops what its peer still sends until the peer ends, the
  linger limit or the deadline passes. At the deadline it shuts both
  sides, which completes every `Send` and `Recv` in flight without the
  peer, and closes.
- Once one of its steps raises the fatal I/O failure that stopped its
  database, it enters the engine no more: it stops each open stream's
  call and answers the stream, through the stream's final message, with
  `Fatal { Storage }` naming the failure, unless the call had settled
  first, answers the request it was opening and each that waits
  with the same error, reads no other, and ends once no stream is open. Before
  Ready it ends unanswered.

A connection relies on nothing of the runtime but the order, short
counts, end of stream, credentials and errors of runtime.md §2.1, the
routing of its completions in §2.2 and, under test, the network of
runtime.md §5.1. TLS is a transform of the connection's bytes between
its frames and its socket ops, and changes no op. A server listens on
TCP only with a TLS configuration, and every connection of a TCP
listener begins with its TLS. No byte reaches the protocol before the
TLS handshake completes. A client certificate is
taken in the handshake whatever its issuer, its possession of the key
checked; whether a trusted authority issued it, and that it is valid
at the moment the handshake completed, is judged only when a Hello
names `certificate`, so an untrusted or expired certificate answers
`AuthFailed` as every other failure does.

A server's connections attach to the scheduler it was made with. A
scheduler that a compaction's switch or `apply migrations` shuts down
names the scheduler of the engine opened after it its successor first, and
a connection accepted later attaches to the last successor. It closes its
connections before calls go again, so none of theirs begins on that
engine.

Each listener is a daemon of the store's daemon primitive that latches
no page and that a process may end without. It keeps one `Accept` in
flight and hands each accepted socket, with its peer's address and
credentials, to the server, which makes it a connection. On `Full` it
sleeps before it accepts again. Its stop wakes it; it cancels its
`Accept`, waits for both completions and closes the listening socket.
The listeners of a server that state no bound share one, and a listener
bounds its open connections as
[../spec/wire.md §8](../spec/wire.md#8-admission-and-overload) states:
a connection takes one of its places once its role is authenticated and
gives it back once closed. As it accepts one past the bound on those
without a place, it has the oldest of them shut its socket.

One reaper daemon wakes at the earliest deadline of the server's
connections: a stream its client has kept waiting past the stream idle
limit, without credit or with bytes of it untaken, added up since the
client last took 16,384 bytes of it, or whose client has taken nothing of
the connection for the limit, whose abandonment the connection requests
(§1.3) where what it then frames leaves the stream waiting, and a
connection neither ready
nor refused within its listener's handshake limit
([../spec/wire.md §3.1](../spec/wire.md#31-sequence)), which the
connection then closes without a reply. It wakes the connection and
never writes to a socket. Setting a deadline pokes the reaper unless it
looks at the deadlines by then in any case, so it misses none that moves
later once it has woken the connection. Where a connection's turn comes
over 100 ms past its deadline, as when the process stood still, it ends
no wait of its client's for 100 ms more, in which what the client did
meanwhile arrives.

A server shuts down in this order:

1. It stops each listener, so no connection starts.
2. Each connection answers a request that arrives with
   `Retry { Shutdown }`, and sends the final frames of its tasks as the
   engine stops them, until a drain deadline.
3. Each connection shuts its socket, waits for the ops in flight on it
   and closes it.
4. It stops the reaper.
5. It shuts its scheduler down, whose workers return, each with no op in
   flight on its queue. No connection step runs after the workers have
   stopped, since each connection closed in step 3. The database stays
   open, and whoever opened it closes it after: `adtb serve` does.

Dropping a server runs this shutdown. A database that closes while
connections are attached to its workers ends each of them as steps 2
and 3 do ([runtime.md §2.2](runtime.md#22-the-worker-loop)).

Rulings: net/server/async, net/pool/none-needed, net/flow/credit,
net/cancel/in-band, net/admission/connections

## 2. Retry

The server delegates a self-contained registered transaction's retry
to the engine task. The engine reruns the whole unit at a fresh
snapshot on serialization failure, up to the effective retry limit;
the server must not wrap it in a second retry loop. Completion reports
the attempts made. The same applies to self-contained writing ad hoc
text as [../spec/wire.md §6.4](../spec/wire.md#64-server-retry) states.
An interactive transaction is never rerun by the engine.

Rulings: engine/retry/retry-block

## 3. Request ids and binding

Idempotent write calls are deduplicated as
[../spec/transactions.md §9](../spec/transactions.md#9-idempotent-write-calls)
states. Postconditions the engine provides to the server:

- When a transaction carrying a request id commits, the engine records
  the id and the reply, its result rows with the ResultType of each as
  the client is sent them, in the same commit. A resend is answered from
  the record alone: no row is decoded by a type inferred again. Only
  committed outcomes are recorded: an error, including a constraint
  violation or a serialization failure, leaves no record.
- Every attempt the server makes for one call carries the call's
  request id, and only the attempt that commits is recorded.
- A client's low-water mark is one above the highest number of that
  client whose record the purge has removed, past `RequestWindow`.
- The recorded ids and low-water marks are rows of `catalog::requests`,
  which no role but the schema owner reads; `sys::request_marks` derives
  each client's marks from them at each read.
- One gate admits a request id: the server's call submit for a call
  and the commit of an interactive transaction both pass it before
  anything runs. It refuses a request id on a call that cannot carry
  one, then answers the order of the specification.
- The gate reads the client's records by the key `(client, number)`, once
  for a call: the call's own record, if any, and the first above its
  number, which is the row without a reply when the number lies below the
  mark. The answer of a record waits until its commit is durable.
- Where a record that holds a reply may lie below its client's mark, the
  engine knows the mark in memory: one entry a client purged in the last
  period or with such a record, with no cap on their number. It holds none
  at an open or after a switch, so until the first purge has ended a late
  number reads each record above its own up to the mark, or to the last
  where no mark lies above. A range that
  holds entries of removed records no vacuum could free yet, as a snapshot
  still sees them, is read with them.
- No call purges. The thread that closes the windows of query statistics
  does, which also deletes those past their retention. It begins a pass
  over all clients as it starts, after an open and after a switch, and then
  every 24th part of `RequestWindow`, but no more often than a second and
  no more rarely than a day. So a record is read about 24 times before it
  goes and stays past its window at most that long and a pass more. A
  shortened window counts within a minute.
- A pass reads and removes 64 records a transaction, a client's lowest
  numbers first but those of 2^63 and above before all, as the key orders
  them signed, and leaves one row without a reply at the highest number
  removed. It holds the engine open for one transaction at a time, waits
  while a switch or an offline rebuild holds back a step of a call, and
  after 50 ms looks at what else its thread owes. After such a slice that
  removed nothing it rests until a second after the slice began, so a pass
  over records that all stay takes a twentieth of a core at most: 100000
  records take about 20 s of 1000 clients, and two minutes of one each. It
  writes nothing when nothing has expired.
- A client whose records fail to be read or removed is left to the next
  pass, and a row that does not decode, the first of its client, ends the
  pass there: the clients after it keep their expired records. The first
  purge since an open has ended only with a pass that read every record,
  so until then late numbers read on as above. `verify` names a row that
  does not decode.
- A call of a running id it joins holds no transaction and runs
  nothing; the attempt that commits inserts its record in its own write
  transaction, the record's position stamped at the commit as the audit
  `Commit` row's is.
- An in-process caller states a request id through the server's task
  options; `CallOptions` carry none.

### 3.1 Role sessions

Precondition: trusted server code establishes transport credentials
using a listener's accepted source and mapping. A Hello role name or
an asserted principal alone is not authentication. The embedded owner
handle authorizes the trusted server integration; it is not the
identity of an incoming network call.

The engine issues an opaque role session scoped to one database and
its authenticated role. It verifies role existence and state, derives
Service from that role, checks assertion authorization, and owns grant
enforcement and audit recording. The server supplies authentication
and connection context for successful and failed attempts; it does
not substitute an asserted Service for a role session. Registered
relation access uses the bundle owner's rights; the authenticated role
needs the call grant, not those relation grants. Authentication failure
disclosure follows
[../spec/security.md §2.2](../spec/security.md#22-sources).

Dropping a role session releases connection-local authority, not open
interactive transactions. Role and binding identity are checked by
the engine on every later submitted operation; cached handles do not
bypass lifecycle or grant changes.

Embedded open initializes the permanent owner when the roles relation is
empty. Owner initialization preserves an existing owner's identity without
a deployment write. A nonempty roles relation without the owner is refused
as malformed.

`Database::role_authority()` returns the trusted embedded owner's
administration provider. Its `create_role`, `drop_role`,
`grant_capability` and `revoke_capability` operations use the canonical
catalog roles and deployment grants. A successful mutation and its
`Grant` audit event commit together. A refused mutation leaves those
rows unchanged. Deployment identities are never reused after deletion
or reopening; failed operations may consume identities.

`RoleAuthority::session` issues an opaque session after the trusted
caller authenticates the supplied role. Sessions hold an immutable
role identity scoped to their database. `require` checks current role
existence, identity, capability and any requested grant option from
one serializable observation; dormant, log and targeted grants do not
authorize capabilities. Dropping and recreating a role does not
revive its sessions. A grant revocation affects later checks through
an existing session.

`RoleAuthority::grant_capability_as(session, role, capability, option)`
gives a capability as the session's role, the row's grantor. It requires
`schema`, or the capability with grant option.
`RoleAuthority::revoke(session, text)` runs one deployment revoke
statement as the session's role. `revoke_capability` is the same revoke
as the schema owner. Family and signature targets are compared with the
row by tokens; comparing a signature by the ids its names have at its
version belongs to the family grant provider.

`RoleAuthority::register(session, registration)` registers a bundle
file and returns its row of `catalog::bundles`. A bundle with no
successful registration comes to run as the session's role; one
registered before keeps its owner, and only that owner or the schema
owner registers it again: any other role is refused with `Denied`
naming the owner. It runs the checks of open's
registration, refuses with `Denied` listing each grant the role the
bundle runs as lacks with grant option for what its queries and
transactions run, unless that role is the schema owner, and with
`Denied` when another role owns the family, unless the session's role
is the schema owner. Roles are identified by id; names are read from
`catalog::roles`. The bundle's row, its
calls, its successful registration and, for the first one of its
family, the family's owner commit together; a refusal changes nothing.
Registrations, retirement, supersession and role drops are
serialized. `drop_role` refuses a role that owns a family or a bundle
that is not retired. Each migration refuses, naming every blocking
bundle, when a live bundle's owner other than the schema owner would
lack with grant option a grant its translation uses.

`RoleAuthority::peer_role` returns the role the first rule of a
listener in `catalog::peer_mappings`, in ordinal order, maps what the
peer presents to, an OS user name or a certificate's parsed subject,
each matched as [../spec/security.md §2.2](../spec/security.md#22-sources)
states, or `None` when no rule matches; `map_peer` appends a rule
with the listener's next ordinal as the embedded owner, and
`unmap_peer` removes one, refusing an ordinal the listener has no
rule of. The server
compares the mapped role with the Hello's and issues the session; any
mismatch, a missing rule or role, an unknown user and a subject that
does not parse answer one `AuthFailed`.

`RoleAuthority::set_password(role, password)` replaces the role's
credential with the SCRAM-SHA-256 verifier of the password under a
fresh salt, as the embedded owner, refusing a role that does not exist.
`RoleAuthority::verifier(role)` returns the role's stored verifier, or,
for a role that does not exist or has none, a decoy that no password
matches, derived from the role's name under the key `catalog::decoy`
holds, so the same for every attempt as that role in the file. It
reads the key for every role, and fails as malformed when the relation
does not hold exactly one row. The server runs the exchange against
either alike and answers a decoy's with `AuthFailed` after the client's
proof, as a wrong password's. The open that creates a file draws the
key and writes its row.

`Database::query_text` runs text that is one statement of roles or
peer mappings through `RoleAuthority` as the embedded owner and
returns its commit position; `RoleAuthority::manage` returns that
position when an item was one. `RoleSession::submit_text` runs such
text, outside an interactive transaction, as a call of the session's
role: it needs `adhoc` and `schema`, judged at submit and after
it holds the writer of the deployed bundles, each refusal a `Denied` row; the statement's
rows, its `Grant` row naming the role and the call's `Call` row commit
together, and the call completes committed with no result.

`RoleAuthority::principal` derives Service from the authenticated role
when no assertion is supplied. An assertion requires the current
`assert` capability, must have the schema's Principal type, and cannot
be Service. These providers check authority and derive identities;
they do not execute queries or authorize an operation performed later
under another handle.

### 3.2 Checked binding

Binding takes a role session, bundle name, expected schema position
and hash, and expected catalog position when supplied; the server drops
the catalog hash a Hello states, since the catalog has none. The
engine returns an opaque binding and immutable descriptors for the
bundle's edition, callable ordinals, argument/result types and stable
constructor identifiers. The server uses those descriptors for wire
conversion, never the later current Database::schema().

Postconditions:

- Validation checks bundle existence, both pinned version identities,
  lifecycle and role call grants as one binding decision. A mismatch
  returns the corresponding existing wire error and no binding.
- Only a successful decision makes renewal eligible. An invalid or
  denied bind writes no renewal. Renewal retains §4's throttling,
  concurrency and failure behavior; renewal eligibility and returned
  descriptors refer to the same validated bundle identity.
- Binding metadata includes the effective edition and lease expiry;
  Ready takes the idle and transaction limits from
  `RoleAuthority::txn_limits`. Protocol,
  transport limits and authentication-final bytes belong to the
  server. Values cross the wire through the codec of `adtb-wire`, which
  the engine shares: `Error::encoded` returns an Error body's bytes,
  and a `Violated` report already holds its descriptor and Rows body.
  Metadata is an immutable observation, not a promise that a
  future call cannot expire or be refused.
- Before execution the engine checks the binding's lifecycle and the
  role's authority for that operation. Queue acceptance is no promise
  of future authorization. Arguments and assertions are validated
  before a refused call can renew a lease or execute.
- An ad hoc role session has no bundle binding. Ad hoc operations
  still undergo the engine's schema, grant and principal checks.

`Pins::catalog_exact` makes a bind expect exactly the catalog pin given,
so a bundle pinning a catalog version is refused `CatalogMismatch` to a
Hello naming none. `RoleBinding::arguments` decodes a Call's `args`
against the callable's parameter types at the pinned version, refusing
`Malformed` naming the first argument that is no value of its type or
the bytes past the last, and `UnknownQuery` past the callables.
`RoleSession::text_params` decodes a CallText's parameters into the ones
`submit_text` takes. Both decode within a `Decoding`, the room of one
message in the bound of
[catalog.md §8.1](../spec/catalog.md#81-admission), and ask it for the
memory of the wire's values, of the engine's and of their types, each
before it is taken. The first 64 KiB of a message ask for no room: a
message is decoded within one step of its connection, so what all
messages take past the bound is at most 64 KiB for each worker.
`Decoding::decoded` runs the decoder, and the judgement of the role,
`RoleSession::may_send` or `RoleBinding::may_call`, before a message
takes more than that and before its failure is told. A judgement that
admits writes nothing. It lets on a refused role whose request number
runs, has a record or has expired, as only the values tell whether the
request matches its record. Where the message finds no room, `decoded`
returns none: the request stays with those of its connection that the
engine has not let in, holding its bytes as received and no worker,
until the connection is woken for its turn or its soonest deadline. A
step of a connection decodes at most one message past the 64 KiB, and the
next step looks for a stop, a cut and its other messages before another.
While a request naming a transaction waits so, or behind another, the
server holds what `RoleSession::coming` returns, which keeps the
transaction's idle limit from running and starts it anew when dropped.
The server drops the `Decoding` once the call is submitted or refused, or the connection
ends, which gives up the room or the place in line.
`text_params` takes base types, sets and anonymous records of
them and refuses any other with `Invalid`. `Layout::rows` returns each
element of a rows batch in the wire encoding, which the server packs
into Rows messages within the stream's credit. `RoleAuthority::txn_limits`
and `edition` give Ready the file's transaction limits and the newest
edition, `RoleSession::id` its connection id, and `Database::scheduler`
the workers the server's connections share with its calls.

This boundary preserves the earlier-pin refusal in §4 until version
translation is implemented; a development listener does not replace
an older pin with current metadata to make it run.

### 3.3 Owned interactive transactions

The engine owns a registry of transactions, independent of sockets.
Its lookup key includes the database, authenticated role and canonical
binding identity (the same bundle and pins, or unbound), not the
particular role-session or connection handle. Begin stores the
asserted principal and effective limits with the transaction.

| Operation | Registry contract |
| --- | --- |
| Begin | Admit work and return an opaque transaction id after creation; no result borrows a connection stack. |
| Call, Commit or Rollback | Check role/binding identity, acquire the transaction's active-operation claim, and retain the claim while queued, running or draining that operation's result. |
| Same-connection continuation | Serialize requests in receive order without starting a second operation on that transaction. |
| Other-connection continuation | Refuse with TransactionBusy while another connection owns queued, running or result-draining work; otherwise permit the same role and binding to continue. |
| Connection loss | Cancel ordinary calls and release their claims after call rollback; control operations finish as §1.3 states. Retain the registry transaction until its own end or expiry. |
| Time or idle expiry | Abort using engine time and retain the expired outcome needed to answer later calls and the Commit with TransactionExpired. |

Unknown, ended and wrong-role/binding lookups are indistinguishable
as UnknownTransaction. Check role and binding before disclosing an
expired transaction as TransactionExpired. A failed ordinary call
removes only its own effects, whereas a serialization failure ends the
whole transaction. Commit and rollback
release the transaction's resources at their engine decision. A
client-side transaction id grants no authority by itself.

The registry must admit transaction completion work without depending
on a worker parked by another call waiting for that transaction. Its
expiry and cancellation paths also progress while result capacity is
zero. Registry retention and durable request deduplication are
separate lifetimes; a lost non-idempotent commit reply is not proof
that the transaction did not commit.

## 4. Registrations

`adtb` registers queries, transactions and imported schema functions in
units called registrations. A bundle carries one registration: its file,
header included. The bundle layer and the server call through these
entry points:

| Entry point | Meaning |
| --- | --- |
| `Registration::bundle(text)` | the registration of the bundle file `text`, named by its header; `Invalid` when the file does not parse or its header states a clause the engine does not run |
| `Registration::new(name, text)` | a registration named `name` that is no bundle; `text` holds the imports and items of a bundle file with no header |
| `OpenOptions::registrations` | the registrations open records, checks and registers once its migrations apply |
| `Database::registered(name)` | the handle of registration `name`, bound to it; else `Retired`, `BundleSuperseded`, `BundleExpired` or `UnknownBundle` |
| `Registered::call(ordinal, args, opts)` | runs callable `ordinal` with `args` as a transaction of its own: `Called::Rows`, its rows with the position of the snapshot it read, for a query or function, `Committed` for a transaction |
| `Registered::call_arrow(ordinal, args, opts)` | runs it as `call` does and returns its result as an `ArrowStream` of `RecordBatch`es of one `ArrowSchema` |
| `AdHocTransaction::call(reg, ordinal, args, opts)` | runs callable `ordinal` of `reg` as one call of the transaction: rows with the position of the transaction's snapshot, or `Pending` for a transaction; `MixedVersions` when the transaction's first statement was ad hoc text or ran at another pinned version |
| `retire bundle B`, `supersede bundle B by B2` | commands of ad hoc text, returning the bundle's row of `catalog::bundles` |

Preconditions:

- `args` holds one value per declared parameter, in order, each a value
  of its parameter's type at the version the registration is checked
  at.
- `opts.assert`, and `TxnOptions::assert`, is a value of the schema's
  `Principal`.

Postconditions:

- Open records every given bundle in `catalog::bundles` and marks every
  other active bundle an open registered superseded, as one durable
  commit before its first migration. A live bundle a role registered
  through `RoleAuthority::register` stays live: open rebuilds it from
  its stored file as a reader, rechecks it and serves it, and writes
  neither its lease nor its calls. It then registers every given registration or none.
  A refused one fails open with `RegistrationRefused` naming it.
- A bundle's queries, transactions and functions are checked and
  normalised at the version its header pins, and one that is no
  bundle's at the version open leaves the file at. A call never parses
  or type checks.
- A bundle pinned at the version the database is at runs its calls. One
  pinned earlier is translated to that version at registration, and its
  calls run through the translation, their arguments carried forward
  and their results encoded at the pin. A registration with a query or
  transaction that has no translation is refused `Untranslatable`,
  naming `bundle::query`, or `BundleExpired` for a bundle whose lease
  ran out.
- Ordinals are declaration order from 1: each `import fn` in import
  order, then each query and transaction in item order. A bundle
  function takes no ordinal and is visible only to its registration.
- Binding a bundle and every call on it refuse a retired, superseded or
  expired bundle, and renew its lease when an eighth of the lease has
  passed since the renewal `catalog::bundles` records. A refused bind or
  call writes no renewal. A renewal is its own transaction, written
  while no other write of a bundle's row runs and skipped while one
  does; one that fails leaves the lease as it was and does not fail the
  bind or call.
- A call runs for `opts.assert`, else for `Service { name: "owner" }`,
  the schema-owner role the handle acts as. Asserting a `Service` value
  is refused with `Denied`. A schema function a call reaches sees the
  call's `caller`.
- A bundle's registration, its calls in `catalog::registered` and its
  lease survive the handle; a registration that is no bundle's lives as
  long as the database that opened with it.
- A `Registered` does not keep its database open. `Database::close`
  closes the database whatever `Registered` handles and `Database`
  clones remain, once every running call has returned; every later call
  through any of them, `begin` included, is refused with `Invalid`
  naming the database closed. An interactive transaction open at close
  ends uncommitted; its later calls and its commit are refused alike.

A code generator emits, for each bundle, its file's text and the
ordinals it computes from that file; the embedded open of
[../spec/embedding.md](../spec/embedding.md#21-open) passes each
generated bundle to open as `Registration::bundle` of that text, so
its ordinals are those `Registered::ordinal` returns.

### 4.1 Opening

`Database::open(path, log, options)` opens the file of the host's
runtime; `Database::open_in(rt, name, log, options)` opens file `name`
of runtime `rt`.

Postconditions:

- `Database::open` runs on the runtime `OsRuntime::on_host` returns:
  `Backend::Uring` where `OsRuntime::try_new` admits it, else `Backend::Pool`
  ([runtime.md §2](runtime.md#2-io-interface)).
- An open with `options.create` builds a new database in a reserved
  directory beside it and publishes it under its name once it is open.
  One that fails before then removes what it made; an open of a file
  that existed removes nothing of it.
- Open checks `options.host_fns` against the schema before its first
  migration, and again once its migrations apply: a supplied function
  the schema declares with a host body at another determinism, at a
  type no batch column holds, or at another version fails open with
  `HostFnMismatch`, unless a migration open applies redefines it at the
  supplied version; a declared host function with no body that a
  constraint, check, domain, default, computed field, retag, index,
  stored view or aggregate reaches fails open with `HostFnMissing`.
- `sys::process_options` holds one row per open-time setting, fixed
  until the database closes.

### 4.2 Calls

| Entry point | Meaning |
| --- | --- |
| `CancelToken::new()`, `cancel()`, `is_cancelled()` | a token shared by its clones, cancelled once and for good |
| `CallOptions { cancel, deadline, limit, .. }` | the token, wall-clock deadline and statement time limit of one call |
| `TxnOptions { deadline, limit, .. }` | the deadline and statement limit of every call of an interactive transaction |
| `TxnCallOptions { cancel, deadline, limit, .. }` | those of one call inside it |

Postconditions:

- A call whose token is cancelled, or whose deadline has passed, when
  it starts or before it commits fails with `Cancelled` or
  `DeadlineExceeded` and has no effect. One running a query stops at
  its next stop check, before each morsel an operator takes and each
  read or write of its spill file, failing alike, or with
  `StatementLimit { Time }` once a statement runs past `limit`. A call that commits
  returns its commit whatever the token does after.
- A failed call inside an interactive transaction leaves the
  transaction open without its effects.
- A result's `DynRows::ordered()`, and a task's result `Layout::ordered()`,
  is true exactly when the root of the ad hoc item or registered body is
  `Present` ([kernel.md §3](kernel.md#3-kinds-and-their-typing-invariants)): its elements come in the
  order of its `order by`. Otherwise they come in no stated order.

### 4.3 Arrow batches and loads

A `RecordBatch` is a `batch::Batch` under an `ArrowSchema`, a list of
named `Field`s each holding the `batch::Type` of its column; a sum's
type lists its constructors with their constructor ids.

| Entry point | Meaning |
| --- | --- |
| `Database::load(opts)` | a `Load`: a write transaction whose snapshot is taken now |
| `Load::appender(target)` | the `Appender` of constructor relation `target`, a `CtorRelation`: `r.C`, or `r` of a record type, as ad hoc text names it; a `&str` is one |
| `Appender::schema()` | the `ArrowSchema` of a batch holding every field of the relation's row |
| `Appender::push(batch)` | stages the batch's rows |
| `Load::commit()` | inserts every staged row as one change set and commits: a `LoadReport` of the rows and the position |

Postconditions:

- A result's columns are those of the wire's Arrow format: one per
  field of a record element, in declared order, one `row` column of a
  sum of two or more constructors, else one `value` column.
- `push` refuses a batch with `SchemaMismatch`, staging nothing, unless
  its fields are those of `schema()`, in order and at their types, less
  fields a key generator or a default fills, and each value lies in the
  domain of its field's type.
- `commit` fails, inserting nothing, as an insert of the staged rows
  fails, and is not rerun. Dropping a `Load` discards what it staged.

### 4.4 Host functions

`HostFns::register(name, version, det, body)` supplies the body of the
host function declared as `host "name" version "version"`. A body takes
a `Batch` of one column per parameter and returns a `Batch` of one
column of the result type with as many rows; it may run on several
threads at once.

Postconditions:

- A statement calls a body once per batch of the rows it evaluates the
  call at. A body that returns an error, panics, or returns a batch of
  another type or length faults each of those rows with
  `FunctionFailed`.
- A call that reaches a host function with no body fails with `Fatal {
  MissingFunction }`.

### 4.5 Typed bundles

`adtb::typed` is the API generated code calls. It runs every call
through the entry points of §4.2 and §4.3.

| Entry point | Meaning |
| --- | --- |
| `HostValue` | a host type of a language type: `to_value(&self) -> Value`, `from_value(&Value) -> Option<Self>` |
| `BundleDef { Error, NAME, TEXT, PINS }` | a generated bundle: its error type, name, file and pinned version; `registration()` is `Registration::bundle(TEXT)` |
| `Callable { Bundle, Args, Output, InTxn, ORDINAL }` | a generated callable; `output(Called)` and `in_txn(InTxn)` convert what `Registered::call` and `AdHocTransaction::call` return |
| `Relation { KeyValue, NAME, ID }`, `Key<R>` | a generated relation variable and a key of it, holding its key value |
| `CtorRelation` | a generated constructor relation, by the name `Load::appender` takes |
| `Database::bundle(def)` | a `Bundle<B>`: `Database::registered(B::NAME)`, refused `VersionMismatch` when it pins another version than `B::PINS` |
| `Bundle::call`, `call_arrow`, `begin`, `transact` | `Registered::call` and `call_arrow` by `C::ORDINAL`; an interactive `Transaction<B>` whose `call` is `AdHocTransaction::call` |
| `rows`, `value`, `committed`, `rows_in_txn`, `value_in_txn`, `pending` | a set-valued result as `Rows<T, E>` with its `snapshot()`, a result that is no set as `Evaluated<T>` outside a transaction and `T` inside one, a registered transaction's as `Committed<T>` or `Pending<T>` |
| `ctor_parts`, `ctor_fields`, `record_fields`, `next`, `of_ctor`, `of_record` | a value's parts and a value from parts, through `Textual` ([kernel.md §9](kernel.md#9-textual-syntax)) |

Host types: an integer type is `i8` to `i64`, a float `f32` or `f64`,
`Text` is `String`,
`Bool` is `bool`, `Option a` is `Option<A>`, `Set a` is `Vec<A>`, a
record with no fields is `()`, `Uuid`, `Bytes`, `SortKey`, `Decimal<S>`
and the time types are `adtb::typed`'s. A declared type is a generated struct
or enum, a `Tag` of a declared sum an enum of its constructors in name
order, and an anonymous record or sum one named after the callable
and field it occurs in.

Preconditions:

- A generated type's constructor `i` is constructor index `i` of the
  type at the version its module was generated at; its fields are the
  header fields then the constructor's own, each in declaration order,
  and an anonymous record's fields are sorted by name.

Postconditions:

- `from_value(&x.to_value()) == Some(x)` for every host value `x`
  whose every `Vec` holds distinct elements in ascending order; any
  other `Vec` comes back so.
- A call whose result is no value of the host type fails `Fatal {
  Malformed }`.
- `Rows` yields the result's elements in the order the call returns
  them.

## 5. Notes for the implementation

Non-binding.

### 5.1 Implementation status

The embedded facade already binds and renews registered calls, runs
transaction retries, and propagates stop options. It currently
materializes DynRows and ArrowStream and uses owner authority. The
role administration, capability checks and principal derivation of
§3.1 are implemented, as are call and family grants, checked binding,
and role-backed ad hoc reads and writes checked against the role's
grants on constructor sets and fields, authentication by peer,
certificate and SCRAM-SHA-256 in `adtb-server`, and the audit rows
below.
Checked registration through a role session, durable family ownership
the definer recheck at migration and the `register bundle` command are
implemented; `BlockingMigration` notices are not.
The implemented authority provider is not an execution authorization
boundary for the existing owner facade.

`RoleAuthority::bind` returns a `RoleBinding` whose `submit` returns an
owned `Task` running for the session's role. The schema owner and a
bundle's owner hold every call; any other role holds a call by a `call`
row: on the bundle, the query, or the family with ids equal to the
pinned entry's, and a Log `call fn` row for an imported function. A bind
decides authority before anything else about the bundle, and a refused
bind's `Denied` row names the bundle with query 0. A binding describes
only the callables the role may call when it binds; a later grant is
callable by ordinal with no rebind. A submit answers `UnknownQuery` for
an ordinal past the bundle's callables before authority, and every
refused call of a binding has one `Denied` detail. The task
checks authority and lifecycle again after each wait until its first
effect, and at each attempt. A bind compares a catalog pin by position,
since the catalog has no version hashes. A descriptor's types name schema ids; the
wire types of a call's arguments and results, which hold the constructor
ids, are derived from them at the binding's schema by the conversion of
`crates/adtb/src/api/wire.rs`.
`RoleSession::submit_text` runs the text of a role holding `adhoc` when
the role's grants cover what its queries and writes read and write and
it holds what each command requires: a capability, bundle ownership,
or for `register bundle`, which registers as the submitting role,
registration's checks. Text whose reads or writes the grants do not
cover is refused with `Denied` ``role `NAME` may not run this text``,
and a command whose requirement the role lacks with `Denied` naming
the requirement. The embedded owner's role runs any text. The engine decides a command from the parsed text at
submit, before checking it against the schema, and decides the same
again each time the task takes a memory grant until the call has asked
for its first effect, and so after every wait before it. `Leave::admitted`
takes that judgement and returns the one value a call's statements run with,
which the first effect spends: a write, past the wait for a rebuild; a vacuum
asked for; a command that does not only read, as it ends; a result handed
out. A rerun after a serialization failure is judged again, since nothing of
the attempt before it stands. A statement of roles or peer mappings is judged
once it holds the writer of the deployed bundles. Text of an
interactive transaction it judges in its turn (below) and then. A revoke or role
drop while the task waits stops it with `Denied`, and a retirement or
supersession of its bundle with that refusal. A revoke or drop after
the first effect does not stop it. A refusal for a lack of privilege, also
of `verify` rows holding a `Violation` witness, writes a `Denied` row of
`catalog::audit` in a system transaction. On a database quarantined
whole nothing writes an audit row, and a refusal that would write one
answers `Quarantined`, except that of a `verify` witness
([storage.md §8](storage.md#8-quarantine)).

While a constructor or an index of `catalog::audit` is quarantined, a
call that changed data, at its commit, or whose command would, before it
runs, fails `Quarantined` and leaves nothing visible; a `Grant` or `Retire`
row fails with its transaction. A call that changed nothing answers and
writes no `Call` row: a read, a refusal, `verify`, `explain`, `vacuum`,
`reindex`, and a write statement whose change set is empty.

Every `RoleSession::submit_text` and `RoleBinding::submit` that checks or runs
writes one `Call` row, except a call refused with `Denied`, which has its
`Denied` row, and a call the queue refuses. A parameter that does not print as
its type, and a registered argument of another type, refuses the call before it
checks, with no row; the privilege to make a registered call is judged
first. A write's row commits with it; any other call's row commits in a
system transaction before the call settles. A task stopped while the engine
closes writes none. A registered call's `args` hashes its arguments' wire
encoding, ad hoc text's the canonical text of its parameters. Retiring a
bundle writes its `Retire` row in the transaction that retires it, and each
registration through `RoleAuthority::register` or `register bundle` its
`Register` row, naming the registering role and the version the bundle pins,
in the transaction that registers it. A bundle an open registers writes none.
Each migration an open or `apply migrations` appends to the log writes one
`SchemaOp` row per operator, naming the schema owner and the version it
produces, in the migration's transaction; a restore replaying the log writes
none. `Grant` rows name the role that issued the change. Calls through the
synchronous facade write no `Call` row. Each commit that stores a row of a
user relation, the facade's and a migration's included, writes one `Commit`
row in its transaction ([audit.md §2.5](audit.md#25-contract)).

`RoleAuthority::login` writes the `Login` row of one authentication attempt
in a system transaction of its own: the role the Hello names, its mechanism
as the source, the listener's name and the outcome, the principal `Service`
of the role when it succeeded and `Anonymous` when it failed. The server
calls it once per Hello it authenticates, when it answers `Ready` or
`AuthFailed`, and not for a connection that ends before that answer. A
failure to write the row refuses the attempt.

The engine starts its task
scheduler on the first submit. A
read holds its snapshot until the drain is acknowledged, dropped or
cancelled. A task that is one read-only query of set type is produced a
unit at a time under supplied capacity when the query reads no temp,
volatile or file rows, generates no values, and compiles to a root
query forming a set. Every other result is formed whole, bounded only
by the call's grant, a write's after its commit, and handed out in
batches as capacity allows. An ad hoc command but `vacuum` does its work
within one step and may occupy its worker.
The statement limit of a produced read counts only the time its units
run, not its waits for capacity; a slow reader meets the stream idle
limit instead.
The registry of §3.3 exists. `RoleSession::begin` and
`RoleBinding::begin` return a task whose completion, `Begun`, names
the transaction; `submit_text_in`, `RoleBinding::submit_in`, `commit`
and `rollback` submit its requests, each a task. Its key is the role's
id and, for a binding, the registration's name with the versions the
binding observed. A role session stands for one connection: while
requests of one session are queued, running or draining, a request of
another is refused `TransactionBusy` at the submit, and requests of one
session run in the order submitted, each waiting without a worker for
the one before it to let go of the transaction. A request lets go when
its task ends: once drained, cancelled or dropped. `submit_text_in`
decides at the submit only the caller, the transaction, the options and
the admission: text is parsed, judged and checked in its turn, against
the temp relations the requests before it left, and what refuses it
there is its task's completion. A client so has the refusal of an ill-
formed text no sooner than the answers to the requests of the
transaction it sent before it. The check runs in one step on a worker
and is part of the call: a deadline or a transaction limit that has
passed when the turn comes refuses the text unchecked, one that passes
during the check refuses a text the check admits, as the call then
starts, and nothing cuts the check short but the budget of compiling the
text. The statement limit counts from the first statement, after the
check. A text not yet checked counts against the admission queue's
bounds and its session's share of them, one entry with the bytes of its
text and its parameters, from its submit until its turn comes, however
long the transaction is busy,
so it is refused `Overloaded` at the submit as any call is; one whose
checked form passes half the byte bound is refused in its turn. The
first Commit and the first Rollback of a transaction are admitted past
the bounds, at most two requests for each transaction of the registry,
and count for their session. Its row
of `sys::calls` is `Queued` with a fingerprint of eight zero bytes. A
call settles `Provisional`, with the position of the transaction's
snapshot, once its statements have ended, its results are formed and its
`Call` row is written; a failure of any of the three takes back its
effects. A later cancel, drop or idle expiry abandons its
remaining output, marks the completion incomplete and leaves its
effects. Cancelling or dropping a
Begin, Commit or Rollback does not stop it, and none of them takes a
memory grant. A failed call takes back its statements; a failure whose
class ends the transaction, a serialization failure or the transaction
limit, aborts it. The engine ends a transaction past its transaction or
idle limit, the file's limits when it began, while no call runs its
statements, a call waiting for capacity included; later calls and a
Commit are answered `TransactionExpired`. A transaction the engine
ended stays in the registry until its Rollback: a Commit fails as its
later calls do, and a Rollback succeeds, before or after the refused
Commit, failing only when the record of the engine's abort failed. Of
those whose Commit was refused or failed, the registry keeps the last
1024 of each role, a Commit sent again counting once; every later request
of an older one, its Rollback too, is answered `UnknownTransaction`. A
call refused at its submit names in its row the principal its
transaction's Begin asserted. A call states no
assertion, position to read after or rerun count: each is refused with
`Invalid`. Text runs at the snapshot's version and a registered call at
its pinned version, and a transaction refuses the second with
`MixedVersions`. A temp relation a text call that ended without failing
declares is known to the transaction's later text calls. A call answered
`Cancelled` leaves its transaction as it was for the later calls: no
version fixed, no temp relation, no file read and no time counted
against the idle limit. A commit is
`local` whatever durability it names. The scheduler
admits resumable calls within bounded queue entries and bytes, of which
each call's caller, a role session, the program in process or the engine
itself, has a share
([catalog.md §8.1](../spec/catalog.md#81-admission)); the queue of the
query memory budget keeps the same rule over its own bounds, except that
a call that ran and gave its grant back meets only the whole of them. A
stopped call whose audit row is still to be written is queued past the
bounds and counts for the engine. The scheduler orders
calls by priority class, then the call's priority within the class,
then transaction start, and hands a refused call
back to its caller, refusing a call larger than half the byte bound as
never admissible. It stops a queued, ready or
waiting call on cancellation, deadline or shutdown, and never starts or
resumes a call past its deadline. A submit refused, or a task stopped,
because the database closes fails with `Retry { Shutdown }`, never with
`Closed`. A transaction wait, and the wait
of a deferrable read, a deferrable Begin or a `verify` for a safe
snapshot, suspends its call, which holds no worker and no memory grant
meanwhile; the synchronous facade parks its thread. Cancel, a
disconnect and a shutdown stop a waiting call; a shutdown stops a
waiting Begin too, which the others leave to run (§1.3). A call waiting with a statement limit is
woken when the limit runs out: a statement's wait counts toward its
limit, and a deferrable read, which waits before its statement starts,
waits at most the limit and then has the whole of it. A `verify` keeps
the safe snapshot it waited for when it then waits for the vacuum lock.
A call that waits runs its text again from the start once the wait ends:
a write in its transaction, and a read in a new one until a command of
its text has run. A command that has run does not run again and answers
the rows it answered. Every item reads the clock of the first run, and
an item of a text with a command draws the generated keys its first run
drew, which the call holds outside its memory grant. A command runs every statement it needs
under the call's memory grant and asks for no other.
A `vacuum` through a session runs on one engine thread, which runs the
vacuums asked for in turn, and its call waits for it as for a
transaction. Calls that ask for a vacuum of one relation before it
begins share it. A vacuum stops once no call waits for it, and at a
close or a compaction's switch, where the call that waits for it is
answered `Retry { Shutdown }`; a fatal I/O failure on any thread wakes
each call that waits for one, begun or not, to meet it. In process,
`vacuum` runs on the program's thread.
I/O waits, commit's wait for durability among them, block their worker,
which hands on the completions it receives.

A step of a call runs, and a connection's step enters the engine, only
under one hold of the engine, which it does not get while a compaction or
`apply migrations` that waits to switch holds it back ([storage.md
§10.5](storage.md#105-compaction)) or switches, nor while an offline
rebuild holds writes to `catalog::audit` or `catalog::requests`; it looks
again every 5 ms, holding no worker. A call runs only on the engine that
admitted it: one the switch leaves behind is stopped as by a shutdown, but
as the database stays open its row of the audit is written, by the engine
the switch opened.
While a step holds it no switch starts, and a rebuild of either relation
waits for the step's end before it holds writes, so no audit row a step
writes waits for one. During such a rebuild every step of a served call
waits, a read's too, since its `Call` row commits before it settles. A
call stopped meanwhile settles once its row commits, or before it where §1.3
says so. The shutdown of a close writes no row for a call that waits so,
that of a switch writes each.

A login's `Login` row commits before its `Ready` or `AuthFailed`, and one
step writes the row and queues the answer: a login answered has its one
row, and one the handshake limit closes unanswered has none. A request the
engine does not let in waits in its connection, within the stream bound
and with the credit that arrives for it. A Cancel answers a call that
waits so `Cancelled` with no audit row, since it never started, as its
deadline answers a call and a Begin `DeadlineExceeded`, and is ignored on
a Begin, a Commit or a Rollback; the requests that name a transaction wait
in order, and one that waits to begin a transaction holds back none of an
open one; the connection's other frames are consumed meanwhile. A Goodbye
or a disconnect drops each request that waits so, a Commit too, as one
that never arrived.

One lock excludes each other the writes that replace rows of the deployed
bundles, their plans, the settings, roles, grants, credentials and peer
mappings. A served command or statement that finds it held, or finds an
offline rebuild holding writes, takes no effect and looks again every
5 ms; a statement limit stops a command's wait as any other. Whoever
takes the lock has its memory grant already, and asks the query memory
budget for none while it holds the lock. The engine's own rows take their
memory from the call's grant, else from one outside the query memory
budget bounded by the per-query bound.

`adtb_sys::worker::HeldWait` lists the waits that may hold a worker.
`PrivateDatabase` is the only one: a database an open, a restore or a
proof holds alone may be waited for on any thread, since no other call
holds anything of it. A `verify` checks its pages and rows within one step.

The memory grant does not yet decide when the queue's head runs. The synchronous facade must retain
its public behavior while the providers are added.

### 5.2 Provider-first slices

The listed paths name ownership for future briefs, not concurrent
writers. Each provider lands before its consumers; one writer owns
shared api exports and scheduler signatures at a time.

| Slice | Ownership and acceptance |
| --- | --- |
| Authority and binding | `crates/adtb/src/api/server/{mod,session,binding}.rs`, `api/mod.rs` exports, catalog role/grant providers and simulator API tests. Verify authenticated role vs assertion, immutable pinned layouts, version/hash refusal, revoke/retire/expiry after bind, and no renewal on rejected arguments or denied operations. |
| Resumable engine work | `crates/adtb-exec/src/exec/sched.rs`, executor handoff modules, `crates/adtb-store/src/mvcc/wait.rs`, runtime readiness providers and simulator/real-thread tests. Verify bounded admission/priority, queued cancellation/deadline, lost-wakeup races and a queued commit making progress when every other call awaits a transaction. |
| Result/task ownership | `crates/adtb/src/api/server/{task,result}.rs` and executor batch handoff, preserving `api/{text,arrow,typed}.rs` facades. Verify slow readers stop actual production within grants, snapshots remain held through encoded-but-unsent data until drain/drop, transferred batches stay charged, no failed-attempt rows escape, and cancel/commit/idle races retain the correct outcome. |
| Interactive registry | `crates/adtb/src/api/server/transaction.rs`, `api/txn.rs` integration and simulator tests after task and authority APIs land. Verify same-role/binding reconnection, wrong-authority hiding, busy/FIFO behavior, call rollback vs serialization abort, limits and disconnect. |
| Transport consumer | `crates/adtb-server/src/conn/`, `link.rs`, `server.rs` and `tls.rs`. Verify actual peer authentication, wire credit/compression accounting and disconnect/cancel parity against provider tests. |

Every slice exists, and with them request replay (§3), the comparison of
each conformance case over the wire with the one in process, and TLS
with SCRAM and certificate authentication on TCP. What the transport
does not serve yet is the list of §1.4.
