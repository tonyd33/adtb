//! Engine scripts: the scripts of a corpus run on the simulator.
//!
//! A script is read as a conformance script is, with these directives:
//!
//! - `seed N`, first: the simulator's seed, 0 without it.
//! - `use NAME`: the directives of `fixtures/NAME.fixture`, in place.
//! - `option query_memory_bytes N`, `option per_query_memory_bytes N`: the query memory budget
//!   and the per-query bound of each later open; `default` clears it.
//! - `option workers N`, `option morsel_rows N`, `option range_pages N`, `option spill_bytes N`,
//!   `option fix_rounds N`: the threads of each later open, and the rows of a morsel, the heap
//!   pages of one task of a parallel scan, the bytes of a statement's spill file and the rounds
//!   of a fixpoint of each statement in it; `default` restores 4 threads, or the engine's size.
//! - `option lock_tuples N`, `option lock_pages N`, `option lock_ranges N`, `option lock_total N`:
//!   for each later open, the read locks of one transaction on the versions of one page, on the
//!   pages of one heap and on the ranges of one index beyond which they promote to the coarser
//!   lock, and those of every transaction together beyond which the largest holders' promote a
//!   level; `default` restores the engine's.
//! - `option export_roots PATH...`: the directories a session confined to them may write in, for
//!   each later open; none, with no PATH.
//! - `option file_roots PATH...`: the directories, under the file root, a session confined to
//!   them may read in, for each later open; none, with no PATH.
//! - `option file_root PATH`: the directory each later open resolves a relative file path
//!   against, PATH resolved against the script's directory.
//! - `option archive PATH`: the log archive of each later open and restore, none with no PATH.
//! - `option segment_size N`: the bytes of each log segment of a file a later open creates.
//! - `option page_size N`: the page size each later open's create options state; `default`
//!   states none.
//! - `spoil FILE [at N]`, `remove PREFIX`, `mkdir DIR`: with no database open, the byte at offset N
//!   of the file FILE, or of the one whose path starts with FILE, its middle one without N, inverted, every file whose path starts with PREFIX removed, or the directory DIR created, on
//!   the device. A spoil or remove that meets no file differs.
//! - `migrate [at V] [refused VALUE]`: the body's migrations, each starting at a `module` line,
//!   appended to the log, after its first V - 1 when `at V`, and the file reopened with it;
//!   `at V` with no body reopens the file with the first V - 1.
//! - `migrate stored [refused VALUE]`: as `migrate`, the open applying the body's migrations as a restore
//!   replays a dump's log: whether this build admits its constraints is not judged, and a grant to
//!   a role that does not exist is dormant.
//! - `reopen [reading] [refused VALUE]`: the file reopened with the same log, with `reading` as
//!   `adtb verify` and `adtb dump` open it, over a constraint this build does not admit too.
//! - `close [REFUSAL]`: the database closed, failing with REFUSAL as a `commit`'s, or
//!   succeeding with none. Each later step up to the next open differs as one with no database
//!   open; without a `close`, the next open or the script's end closes the database, and a close
//!   that fails differs.
//! - `schema [use NAME] [refused VALUE]`: the log becomes one migration per module file the body
//!   declares, after the text of `fixtures/NAME.schema` with `use NAME`, as a conformance
//!   script's `schema` makes it, and every later open opens a new file of this step. VALUE is
//!   the open refusal in textual syntax, or `Invalid { detail: D }` for a schema that does not
//!   parse or check, D a text of its messages one per line, a position in it counted from the
//!   body's first line when the body continues the fixture's last module; then the log is
//!   unchanged and nothing opens. A schema that checks must also normalise, or the step
//!   differs. The step opens the file at once, creating it, unless it has no `refused` and every
//!   step up to the next open is a `probe type`, `probe kernel` or `probe normal`: then nothing
//!   opens, those steps read the schema the front end builds of the module files, and the next
//!   open creates the file.
//! - `log`: the body's migrations appended to the log the next open applies.
//! - `bundle HEADER [use NAME] [refused VALUE]`: the bundle file of `HEADER` and the body, or
//!   of `fixtures/NAME.bundle`, registered at the next open; with no HEADER the file
//!   has none. With `refused`, the file is refused with VALUE and not registered. A script opens
//!   the file after each bundle.
//! - `call NAME [ORDINAL [committed] [rowsort]] [REFUSAL]`: bind NAME and call ORDINAL with
//!   the value of each body line, a query, as an argument. The rows after `----` are the
//!   elements of a set result, or the one value of another. They compare in the order the call
//!   delivers them when the engine states the result is in the order of an `order by`, and
//!   otherwise, or under `rowsort`, as a multiset. `committed` states that the call is of a transaction and commits, its
//!   rows the transaction's value. With no ORDINAL, the call takes no body and no rows, and the
//!   handle bound is kept: later calls of NAME in the same open go through it.
//! - `advance N(ms|s|m|h|d)`: the simulated clock advanced.
//! - `role NAME`: the role created.
//! - `host NAME...`: host functions supplied at each later open and restore, each of version
//!   `1.0`, or `V` when written `NAME@V`, deterministic, answering its own name as text. A name
//!   written `NAME:sleeps` is instead volatile, of one `I64` parameter, and waits that many
//!   milliseconds of simulated time for each row before it answers. `host none` supplies none
//!   from then on.
//! - `grant [error VALUE]`, `revoke [error VALUE]`: each line of the body, one grant or revoke
//!   statement, given in order; only the last may be refused, with VALUE.
//! - `register HEADER [use NAME] [REFUSAL]`: the bundle file `bundle` states, registered now.
//! - `run`, `query [rowsort]`: as in a conformance script, a `run` stating no rows.
//! - `command [rowsort]`: the body, a command or other text, one call in process, its one result
//!   compared with the rows as a `query`'s.
//! - `plan`: the body, one explain sent as a `command` is, its plan document compared with the
//!   JSON object after `----`, which states `format`, and `change` and `constraints` with the
//!   members of the explain's row of those names, in JSON: a set an array, a record an object and
//!   a constructor without fields its name. The document holding either fails. Each member the
//!   object states is compared, and only these: `format` and `constraints` as equal, `change` as
//!   a set; a node's `kind` and `estimate` as equal, its `arms` and `pruned` as sets, each entry
//!   naming its constructor once by `name`, an arm's `child` as a node; `rows` and `loops` of
//!   `actual`; each of a node's `children` against any node below it in preorder, through
//!   children and arms, the first after the one the child before matched. An empty `children` or
//!   `actual` differs. Each node of the plan holds `kind`, `estimate` and the array `children`,
//!   and each arm, pruned constructor and `actual` its members; when the root holds `actual`,
//!   every node does. A member stated as `null` matches one the plan or the row omits.
//! - `probe plan`: the body, one explain sent as a `command` is; the rows after `----` are the
//!   lines of its `text`, in order. An explain that runs its statement differs.
//! - `probe wire`: the body, one ad hoc query run in process; the rows after `----` are `ordered
//!   1` or `ordered 0`, the ordered flag of the ResultType describing its result, then its element
//!   type, read back from the ResultType's bytes, on one line.
//! - `probe arrow`: the body, one ad hoc query run in process; the rows after `----` are the
//!   columns of its result as the wire's Arrow format maps its type, one line each: `NAME: TYPE`,
//!   then `nullable` for a nullable field and its metadata in braces, each struct, list and dense
//!   union listing its children so in angle brackets, a union child after its type id.
//! - `probe checks NAME`: the rows are, for each incremental check of constraint or check NAME, by
//!   its qualified name, a row `on insert into REL`, `on delete from REL`, `on change to REL` or
//!   `on any change`, REL the constructor relation whose change runs it, then the lines of its
//!   plan's text.
//! - `error VALUE`: as in a conformance script, the last statement refused with exactly the
//!   reason VALUE in textual syntax.
//! - `adhoc error VALUE`: the body, one ad hoc call in process committing on its own, refused
//!   with exactly VALUE.
//! - `as ROLE` before `run`, `query`, `error`, `call`, `grant`, `revoke` or `register`: the step
//!   acts through a session of ROLE, a server's own path. A `run`, `query` or `error` body is
//!   then one ad hoc call, refused as a whole, and a `call` binds through the session. Without
//!   it, `grant`, `revoke` and `register` act as `owner` and the others in process.
//! - `failed VALUE`, after `as ROLE`: the body is admitted and fails at completion with VALUE;
//!   `error` takes only a refusal at the submit.
//! - `drop role NAME [error VALUE]`: the role dropped.
//! - `submit TASK [call NAME ORDINAL] [REFUSAL]`: submitted through a session of `owner` and
//!   kept as task TASK, or refused at the submit with REFUSAL: the body, ad hoc text, as one
//!   call, or with `call`, ORDINAL of NAME bound with the value of each body line as an argument,
//!   as `call` binds and calls it.
//!   A second task TASK in one open differs.
//! - `supply TASK N`, `supply TASK drained`: N bytes of result capacity given to task TASK, or
//!   the drain of its result acknowledged.
//! - `observe TASK STOP`, `observe TASK REFUSAL`: the task's observations taken, waiting while
//!   none is ready, up to the first that STOP names: `batch`, a batch; `end`, the end of its
//!   batches; `read`, `committed` or `incomplete`, its completion as a read, a commit,
//!   or a commit whose output was abandoned before every batch was delivered; or its completion
//!   failing with REFUSAL. A task stopping at another differs. Except at `batch`, the rows after
//!   `----` are the elements of the batches the step took of the task's last result, as a
//!   `call`'s rows.
//! - `cancel TASK`, `cancel TASK idle N(s|m|h|d)`, `cancel TASK drop`: task TASK cancelled, its
//!   output expired idle past the limit stated, or its handle dropped.
//! - `loose NAME`: the body, registration NAME with no bundle file, registered at the next open.
//! - `begin [read only] [deferrable] NAME [id I] [REFUSAL]`, `commit NAME [position P]
//!   [REFUSAL]`, `rollback NAME [REFUSAL]`: interactive transaction NAME; one open at the next
//!   open differs.
//!   A REFUSAL of `call`, `register`, `begin`, `commit`, `rollback`, `submit` and `observe` is `error VALUE`,
//!   `retry VALUE` or `fatal VALUE`: the step fails with exactly `Rejected { reason: VALUE }`, `Retry { reason:
//!   VALUE }` or `Fatal { reason: VALUE }`. `$P` in a later body or compared value stands
//!   for the position the commit took and `$I` for the transaction's id, each a value of its
//!   prelude type in textual syntax, `Position { epoch: E, lsn: N, history: H }` and `TxnId(N)`; a second
//!   binding of P or I differs.
//! - `in NAME` before `run`, `query`, `error`, `fatal`, `retry`, `plan`, `probe plan` or a `call`
//!   with an ordinal:
//!   one call of transaction NAME; `committed` states a registered transaction committing with
//!   it. `in NAME cancelled` before `error` or a `call` with an ordinal and a refusal makes the
//!   call with a cancel token already cancelled.
//! - `assert VALUE` before `run`, `query`, `error`, `call` or `begin`, after any `as`: the call
//!   or transaction runs for principal VALUE. With `in` or `assert` a body is one call.
//! - `request N` after `as ROLE` before `run`, `query`, `error`, `failed` or a `call` with an
//!   ordinal, or before `submit`: the call carries request number N of the client every script
//!   and the connections of its wire run are.
//! - `fatal VALUE`, `retry VALUE`: the body, one ad hoc call in process, failing with exactly
//!   `Fatal { reason: VALUE }` or `Retry { reason: VALUE }`.
//! - `restore SOURCE to FILE [at POINT] [error VALUE | fatal VALUE]`: the dump or backup at
//!   SOURCE restored to the new file FILE, refused with `Rejected { reason: VALUE }` or `Fatal {
//!   reason: VALUE }` when stated. POINT is `version N` or `$P`; with none, the latest. With no
//!   refusal, the rows after `----` are the grants the restore reports dormant, in its order,
//!   each `dormant { id: N, grantee: G, privilege: P, target: T }`. Once a restore succeeds,
//!   every later open opens FILE; before one, a step but `adhoc` that runs on the database still
//!   open fails the script. A restore with no database open runs as a process of its own.
//! - `prove SOURCE [error VALUE | fatal VALUE]`: a test restore of the backup at SOURCE, given no
//!   migrations, refused as `restore` states. With no refusal, the rows after `----` are the proof
//!   it returns and the proof then read from the backup, each as `Proven`, `Unproven { function:
//!   None }`, `Unproven { function: Some("F") }` or `Failed([...])`. A proof with no database
//!   open runs as a process of its own.
//!
//! These name a page by the structure holding it, as PAGE: `heap RELATION CTOR`, the first data
//! page of the heap of constructor CTOR; `directory RELATION CTOR`, the root of that heap's
//! directory; `large RELATION CTOR`, the first page of the store of that heap's large values;
//! `history RELATION CTOR`, the first data page of CTOR's history heap; `history large RELATION
//! CTOR`, the first page of the store of that history heap's large values; `history index
//! RELATION`, the root of the relation's history key index; `index RELATION CLAUSE`, the root of the index of clause CLAUSE as the schema writes it;
//! `catalog`, the catalog's root; `catalog rows`, the first data page of the heap of the catalog's
//! own rows; `commit log`, the commit log's root; `commit log directory`, the first page of the
//! commit log's directory; `status`, the commit log's status page of the newest transaction ids. A page is found in the open database when the step runs.
//! A step naming a page that another name already names in the file the opens open differs.
//!
//! - `name PAGE`: page PAGE named, as a step that names a page names it, and nothing changed.
//! - `mark OBJECT`: the mark of OBJECT set, durably: `database`, `heap RELATION CTOR` or `index
//!   RELATION CLAUSE`.
//! - `restamp migration V HASH`: the hash the row of version V of `catalog::migrations` holds
//!   replaced by HASH, 64 hex digits, or the row deleted when HASH is `none`, as one committed
//!   catalog transaction.
//! - `raw RELATION CTOR`, `raw catalog rows`: each line of the body a row of stored values,
//!   committed into the heap of constructor CTOR of RELATION, or into the heap of the catalog's
//!   own rows, as one transaction, with no index entry and no check. A row is its field values
//!   in stored order, separated by `, `, each `I8(N)`, `I16(N)`, `I32(N)`, `I64(N)`,
//!   `Decimal(N)`, `Instant(N)`, `Date(N)`, `Time(N)`, `DateTime(N)`, `Duration(N)` or `F64(X)`
//!   of its number as the store holds it, `Bytes(H)` of the hex digits H, two per byte,
//!   `Text("T")` with escapes `\"` and `\\`, `Record([V, ...])` or `Sum(C, [V, ...])` of
//!   constructor position C. A line that does not read, or a row the heap does not encode,
//!   differs.
//! - `unseed SETTING`: the row of setting SETTING of `catalog::settings` deleted, as one committed
//!   catalog transaction.
//! - `damage PAGE`: every later read of the page in this open refused as failing its checksum,
//!   and the damage recorded.
//! - `unreadable PAGE`: as `damage`, each read refused as the device failing to read the page.
//! - `arm damage PAGE`: the page refused as `damage` refuses it once the open of the next step,
//!   a `migrate`, has mapped what it read and begins applying its migrations. The next open differs
//!   when it is no `migrate`.
//! - `flip PAGE`: a byte of the page's body inverted on the device once this process closes the
//!   database, so that the next open reads it failing its checksum. No `lose`, `tear` or crash
//!   meets the device ops that invert it.
//! - `lose PAGE`: every later write of this process covering the page completes and changes
//!   nothing.
//! - `tear PAGE`: of the next write covering the page, a crash before its force lands only the
//!   first atomic unit.
//!
//!   A `damage` or `unreadable` that no read or latch of its page meets before the close
//!   differs, as does a `flip` that no read of its page meets by the end of the script, and a
//!   `lose` or `tear` whose process ends with no write it acts on. A `damage`, `unreadable` or
//!   `flip` of a process that crashes differs, and the flip is not done.
//! - `scribble PAGE`: the page edited as the body's one line states, as one logged change that
//!   keeps its checksum valid: `kind KIND`, its header relabelled to page kind KIND, by name as
//!   `HeapFixed`; `format N`, its format byte set to N; `entry N names PAGE`, entry N of a directory page naming that page, its count
//!   raised to hold it; `no map`, a directory root naming no visibility map; `slot N broken`, slot
//!   N of a slotted page in a state no slot holds; `slot N deleter unreserved`, the version in slot
//!   N deleted by the first transaction id past the commit log's reservation; `slot N inserter
//!   unreserved`, the version inserted by that id, keeping its deleter; `slot N writer
//!   unreserved`, the large value's chunk in slot N written by that id; `slot N count C`,
//!   the large value's head in slot N counting C versions. On an index, `entry N again at slot S`:
//!   the index's entry N added again, naming slot S of the page its own names; `leftmost leaf
//!   ends its level`, the right link and high key of the index's leftmost leaf cleared, so the
//!   leaves right of it are reached only by their downlinks.
//! - `leak PAGE`: a page of the kind and owner of PAGE allocated, zero, that no structure names.
//! - `free PAGE`: the page freed in the allocation bitmap, whatever still names it.
//! - `crash at KIND PATH`: the process crashes at the first device op of KIND on PATH, before
//!   the op completes; the path of a `rename` is its new name. KIND is one of
//!   `open`, `create_new`, `write`, `allocate`, `sync`, `sync_dir`, `remove`, `remove_dir`,
//!   `rename` and `create_dir`.
//! - `crash after N`: the process crashes at the device op after the next N, before it
//!   completes; a timer is no device op.
//!
//!   A crash fires in the steps after it or the close, and a process that ends without it
//!   differs. Steps after the one it fires in, up to the next `migrate`, `reopen` or `probe
//!   files`, do not run, and differ.
//! - `fail KIND PATH [full]`: each device op of KIND on PATH failing, as the device refusing it, or
//!   with `full` as the device full, from this step on: in the process running, its close
//!   included, and in each later one. KIND is a kind `crash at` names or `read`. PATH is a path,
//!   or with one `*` each path starting with the text before it and ending with the text after
//!   it.
//! - `fail page PAGE`: as `fail`, each read of the database file covering the page.
//! - `heal`: no op fails as a `fail` states from this step on. A `fail` that no op meets before
//!   its `heal` or the script's end differs, as does a `heal` in a process with a `lose`, `tear`
//!   or crash planted.
//! - `probe marks`: the rows after `----` are the name of each mark set, in memory or in the
//!   file, or held for this open only, as `Quarantined` names it, sorted.
//! - `probe damage`: the rows are each damage recorded and not cleared: each page as `PAGE:
//!   DAMAGE` by the page a fault named, `a page leaked beside PAGE` for a `leak`, `the page
//!   entry N of PAGE names` for an index's `scribble`, or `a page no fault names: DAMAGE`,
//!   sorted; then each finding of the log as `log: PROBLEM`; then `the damage list is full` when
//!   it is. DAMAGE is the variant of the engine's damage, its shape named: `Checksum`,
//!   `Unreadable`, `Shape(Blank)` and the other shapes, `Stale`, `LogUnproven` or `Settled`.
//!   PROBLEM is the variant of the log's problem, `Unlogged PAGE` naming its page. Neither names
//!   a log position.
//! - `probe holding verify`: the rows are those of the run of `verify` that holds the database,
//!   as `adtb verify FILE` runs it, printed, named as below and sorted.
//! - `probe heap RELATION CTOR [pages]`: the rows are, for each position of the directory of the
//!   heap of CTOR in order, `P: hole`, or `P: KIND format F, N slots` with `, flagged all
//!   visible` when the page header says so and `, mapped all visible` when the visibility map
//!   does; then, without `pages`, a row `P.S: SLOT` for each of its slots: `Unused`, `Dead`,
//!   `Redirect P.S`, or `Normal FLAGS, xI[ to xD][, next P.S]` with the version's flags joined
//!   by `|` or `NONE`, its inserter and deleter, and its successor, `elsewhere` off the heap's
//!   pages. A transaction id `xN` is ranked among the ids the probe names, in id order.
//! - `probe large RELATION CTOR`: one row, `N chunks`, the chunks the large-value store of the
//!   heap of CTOR holds on pages that pass their own check.
//! - `probe catalog [engine]`: the rows are the structures the catalog names for the relations of
//!   every module the engine does not declare, or with `engine` of those it does, by name:
//!   `change C`, the change in progress the catalog's root records, `None`, `Schema`,
//!   `NamingSequences` or `Reindexing`; `next heap N`, the id the next heap takes; then for each
//!   module in name order and each of its relations in name order, a row `RELATION.CTOR heap N`
//!   for each constructor in declaration order, each followed by `RELATION.CTOR history heap N`
//!   when the constructor has a history heap, then `RELATION history key index N`, the owner of
//!   the pages of its history key index, when it has one, then `RELATION CLAUSE over CTOR | ...`
//!   for each of its indexes, sorted, its clause as the catalog writes it; then `TYPE order CTOR
//!   < ...` for each sum of several constructors the module declares, its constructors in the
//!   order the catalog stores them. A heap id or owner counts from 0 at one past the highest id a
//!   structure of a relation the engine declares holds, its history included, and is negative
//!   below it; the structures of those relations show no id.
//! - `probe type [with NAME: TYPE; ...]`: the body, ad hoc text, checked against the schema of
//!   the open database, or of the `schema` step before it when that opened nothing, each NAME a
//!   parameter of type TYPE; the rows are the type of each of its items as a signature writes
//!   it, or one row `Invalid { detail: D }` when it does not parse or check, D a text of its
//!   messages one per line. A text that checks must also normalise, or the step differs.
//! - `probe kernel [with NAME: TYPE; ...]`, `probe kernel fn NAME`, `probe kernel index NAME`:
//!   the rows are the kernel term of each item of the body checked as `probe type` checks it, of
//!   function NAME, or, for each index field of relation NAME, a row `index I field J path P`,
//!   then the term of its value. A term is one row per node in preorder, each `. ` once per depth
//!   below the root, then the node's kind as its debug form without the site of a call, each
//!   child as `Tm(I)` for the Ith node one deeper below it, each variable as its name and the
//!   order of its first occurrence in the term, each relation and function by its name; then `: `
//!   and the node's type as a signature writes it, `NonEmpty` in place of `Set` for a nonempty
//!   set.
//! - `probe normal [with NAME: TYPE; ...]`: the rows are the normal form of each item of the body
//!   checked as `probe type` checks it, printed as `probe kernel` prints a term.
//! - `probe locks NAME`: the rows are the read locks transaction NAME holds, sorted, each `tuple
//!   REL.CTOR`, `page REL.CTOR`, `heap REL.CTOR` or `scan REL.CTOR` for a lock on a version, a
//!   page or the whole of the heap of CTOR, or `range REL CLAUSE over CTOR | ...` or `index REL
//!   CLAUSE over CTOR | ...` for a lock on a key range or the whole of the index of CLAUSE, over
//!   the constructors it covers. A heap or index the catalog does not name is `another heap` or
//!   `another index`.
//! - `probe names N`: the rows are, for each name of the text of logged migration N that resolves
//!   to an object, in text order, `NAME at START: SPACE ID, ...`, START its offset in the text and
//!   each object by the space of its catalog id and the id; or one row stating why it has none.
//! - `probe aborts`: one row, `N unwritten`, N the abort records this open has not written since
//!   it began: each that failed or that a panicking thread skipped, of a transaction dropped, of
//!   a commit that failed, or of a transaction a failing or released call abandons.
//! - `probe transactions`: the rows are `running N`, the transactions begun and neither recorded
//!   ended nor kept unresolved; `waits N`, those a waiter may wait on, begun and not ended;
//!   `serializer N`, those the serializer tracks, running or kept for a running one's conflicts;
//!   `readers N`, the read-only transactions keeping a snapshot for their safe snapshot marker;
//!   and `dropped N`, those ended by being dropped since the last `probe transactions` of this
//!   open, which the probe counts again from 0.
//! - `probe metrics RELATION`: for each constructor the database's metrics count of relation
//!   RELATION, by its qualified name, in their order, a row `CTOR: live L, dead D, failures F,
//!   quarantined Q, last vacuum V`: its live rows, dead versions and serialization failures,
//!   `True` or `False`, and `None` or `Some { value: INSTANT }`, each in textual syntax. A
//!   relation the metrics count no constructor of differs.
//! - `probe files [PREFIX]`: the database closes first, as before an open, and the rows are the
//!   path of each file on the device beginning with PREFIX, sorted, the checksum an archive's
//!   file name ends with written `SUM`, as in the refusal of a `restore`.
//!
//! In each row of `probe holding verify` and of `command` that is a value of `sys::Finding`, each
//! text field but `witness` has the numbers after these phrases, each phrase starting a word and
//! the number whole, written by name: after `page ` and `Pid(`, the page as `probe damage` names
//! it; after `unreserved deleter `, `unreserved inserter `, `unreserved writer `, `running ` and
//! `ids from `, the transaction id a `scribble` wrote, `the first id past the reservation`.
//! `page ` is replaced with the name, the others kept before it. ` of width N` and ` and tuples
//! from N` are dropped. A number after one of these phrases with no name differs, as does every
//! number after `heap `, `large-value store `, `store `, `index ` and `tree `, a structure's
//! storage id, which a finding names by what it stores. Every other value is compared as it is.
//!
//! In the refusal a step compares, `page NAME`, NAME a page a fault in this file named as
//! PAGE, stands for `page N`, N the number of that page. A name stands only whole, and of two
//! that match the longer.
//!
//! An instant is compared by rank, not value: `tN` in a row or an expected error, outside a text
//! literal or after `at: ` in one, stands for the instant of rank N, in time order, among the
//! distinct instants the run produces where the script's tokens stand. A script with a token
//! refuses one in a body. In a difference of such a script each instant produced appears as its
//! token. An instant a step compares is written as a token when it lies in the half year after the
//! clock's start, and is refused written otherwise.
//!
//! `pins N` with no hash in a header or body gains the hash of the first N migrations of the log:
//! of that open's in a bundle file, else of the script's, each `log` step's included.
//!
//! An open refused with VALUE, the open refusal in textual syntax, leaves the file closed. An open
//! that fails on the device is refused as `Io { kind: K, detail: D }`, K the name of the kind of
//! its I/O error. A
//! refusal `MigrationRefused` of version V leaves the log at its first V - 1 migrations. Any
//! other refusal leaves the log as before the step, the migrations of each `log` step since
//! the last open included. Each open is a new simulated process. No open runs the background
//! vacuum. A script holds a directive besides `seed` and `use`; an area holds only scripts and
//! directories.
//!

mod checked;
mod clock;
mod fail;
mod fault;
mod pages;
mod parity;
mod plan;
mod raw;
mod read;
mod role;
mod session;
mod task;
mod txn;
mod wire;

use std::time::Duration;

use crate::runner::shown;
use adtb_testkit::script::{Block, Unread};

/// Returns the text of the prelude's `Position` of these parts.
fn shown_position(epoch: u64, lsn: u64, history: u64) -> String {
    format!("Position {{ epoch: {epoch}, lsn: {lsn}, history: {history} }}")
}

/// A size of an open that `option` sets.
#[derive(Clone, Copy, Debug)]
enum Knob {
    Workers,
    PerQueryMemory,
    MorselRows,
    RangePages,
    SpillBytes,
    SegmentSize,
    PageSize,
    FixRounds,
    LockTuples,
    LockPages,
    LockRanges,
    LockTotal,
}

/// A constructor by its relation and its own name.
#[derive(Clone, Debug)]
pub(super) struct CtorName {
    pub(super) relation: String,
    pub(super) ctor: String,
}

#[derive(Clone, Debug)]
enum Head {
    Seed(u64),
    Use(String),
    QueryMemory(Option<u64>),
    ExportRoots(Vec<String>),
    FileRoots(Vec<String>),
    /// The file root, resolved against the script's directory once the script is read.
    FileRoot(String),
    Archive(Option<String>),
    Files(fault::FileEdit),
    Knob(Knob, Option<usize>),
    Migrate {
        at: Option<usize>,
        refused: Option<String>,
        stored: bool,
    },
    Reopen {
        reading: bool,
        refused: Option<String>,
    },
    /// `error` is how the close fails, in textual syntax.
    Close {
        error: Option<String>,
    },
    /// `fixture` is the text of the fixture once read.
    Schema {
        fixture: Option<String>,
        refused: Option<String>,
    },
    Role(String),
    DropRole {
        name: String,
        error: Option<String>,
    },
    Log,
    Bundle {
        header: String,
        fixture: Option<String>,
        refused: Option<String>,
    },
    Call {
        name: String,
        ordinal: Option<u32>,
        committed: bool,
        rowsort: bool,
        error: Option<String>,
    },
    Advance(Duration),
    Grant {
        revoke: bool,
        error: Option<String>,
    },
    Register {
        header: String,
        fixture: Option<String>,
        error: Option<String>,
    },
    Host(Vec<String>),
    Loose(String),
    Begin {
        name: String,
        read_only: bool,
        deferrable: bool,
        id: Option<String>,
        error: Option<String>,
    },
    Commit {
        name: String,
        position: Option<String>,
        error: Option<String>,
    },
    Rollback {
        name: String,
        error: Option<String>,
    },
    Run,
    Query {
        rowsort: bool,
    },
    Command {
        rowsort: bool,
    },
    Plan,
    ProbePlan,
    ProbeChecks(String),
    ProbeWire,
    ProbeArrow,
    ProbeLocks(String),
    ProbeChecked(checked::Checked),
    Error(String),
    Adhoc(String),
    Failed(String),
    Fatal(String),
    Retry(String),
    Mark(fault::Marked),
    Plant(adtb::testing::Plant),
    /// Rows written into the heap of a constructor, by relation and constructor name, or into
    /// the catalog's rows heap with none.
    Raw(Option<CtorName>),
    Fault {
        fault: fault::Fault,
        page: fault::Page,
    },
    Edit {
        edit: fault::Edit,
        page: fault::Page,
    },
    Crash(fault::CrashAt),
    Name(fault::Page),
    Fail(fail::Fail),
    Heal,
    Restore(fault::Restore),
    Prove {
        source: String,
        /// The error the proof is refused with, in textual syntax.
        want: Option<String>,
    },
    Probe(fault::Probed),
    Task {
        name: String,
        act: Act,
    },
}

/// What a task step does to the task it names.
#[derive(Clone, Debug)]
enum Act {
    /// `call` names the registered call submitted, by bundle and ordinal, none for ad hoc text;
    /// `error` is the refusal of the submit in textual syntax.
    Submit {
        call: Option<(String, u32)>,
        error: Option<String>,
    },
    Supply(usize),
    Drained,
    Observe(Until),
    Cancel,
    Idle(Duration),
    Drop,
}

/// Where an `observe` step expects the task to stop.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Until {
    Batch,
    End,
    Read,
    Committed,
    Incomplete,
    /// The failure of its completion, in textual syntax.
    Failed(String),
}

/// One directive, with the file and line it was read from.
#[derive(Clone, Debug)]
struct Step {
    at: String,
    line: usize,
    /// The fixture file and line the step comes from, when a `use` brought it in.
    via: Option<(String, usize)>,
    /// The role an `as` prefix names, the step then running through a session of it.
    role: Option<String>,
    /// The transaction an `in` prefix names, the step then one call of it.
    txn: Option<String>,
    /// Whether the `in` prefix states `cancelled`, the call then made already cancelled.
    cancelled: bool,
    /// The request number a `request` prefix states.
    request: Option<u64>,
    /// The principal an `assert` prefix states, in textual syntax.
    assert: Option<String>,
    head: Head,
    body: String,
    rows: Vec<String>,
}

/// Returns the blocks of the engine script `text`.
pub(crate) fn blocks(text: &str) -> Result<Vec<Block>, Unread> {
    adtb_testkit::script::blocks(text, &read::starts, &read::takes_rows)
}

pub use read::directive_words;
pub use session::{checked_file, run_file};
