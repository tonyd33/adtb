# Client SDKs

Clients of the wire protocol in other languages, one directory each. The contract is
[docs/design/sdk.md](../docs/design/sdk.md) and the protocol [docs/spec/wire.md](../docs/spec/wire.md).

- An SDK uses its language's standard library alone. No manifest declares a dependency, no lock file
  is tracked, and the type checker comes from `devenv.nix`. The repository stage fails on a
  `package.json` with a key it does not know, on every file whose name ends in `.lock` or `.lockb`, on
  each other manifest and lock file `managed` in `xtask/src/repo/sdk.rs` knows by its name, on an
  installed package, on the metadata block of a Python script, on an em dash and on a source past 1500
  lines. It knows no other manifest.
- The comment rules of the root `AGENTS.md` hold here by review: no lint reads these sources.
- No source names a constructor id of a prelude sum. Each comes from the edition descriptors under
  `editions`, which every SDK reads, each written by the `describe` command of the `adtb` binary; the `sdk` stage fails when
  one differs from what the command writes.
- Decode by the type alone. A tag, kind, key, code or flag no table lists ends the connection as
  malformed. Check a length, count or depth read from the wire before allocating for it.
- `malformed.json` states what a client does with each input of a server, in each phase of a
  connection. The tests of every client, the Rust one included, run each of its rows. A new row
  takes its expected values from the section of the protocol it names, never from what a client does.
- An error names the parameter, field or option it is about and the reason. It never holds the value,
  nor a message or cause of the runtime that quotes it.
- Every error class states `unsettled`: whether a request carrying a number may have committed.
- A test that starts a server owns it through `Home`, which stops and reaps it on every path. Sockets
  are Unix paths in its directory or port 0 of `127.0.0.1`. Passwords are made at test time.
- Expected values in unit tests come from the specification's text and tables, never from the codec.

## TypeScript

Node runs the sources unbuilt, stripping their types, so they hold no syntax that needs a transform.
`typescript/types/node.d.ts` declares the parts of Node's API the SDK uses, since no package of Node's
types is installed: declare there what a change starts to use, as Node's documentation gives it.

In `sdk/typescript`, in the dev shell, check the types, run the unit tests, and run the end-to-end tests,
which need `ADTB_BIN` naming the `adtb` binary and `ADTB_TLS` the directory `tls` that a parity run of
`cargo conformance` with an export directory writes there:

    tsc -p .
    node --test 'test/unit/*.test.ts'
    node --test 'test/e2e/*.test.ts'

`typescript/gen` is the generator. It writes the code of the bundle whose descriptor the `describe` command
of the `adtb` binary wrote:

    node gen/main.ts DESCRIPTOR --out FILE

- The code names what `typescript/src/host.ts` gives it. A host type is stated there and in
  `typescript/gen/generate.ts`: `tsc` over generated code fails when the two differ.
- Which host values a sum has is `form` of `Codec` alone, and whether `null` is one of a type is its
  `nullable`. The codec and the generator both ask them.
- A type the generator does not know is an error of `tsc` in its `switch` or a refusal, never `unknown` or
  `any` in what it writes.
- `typescript/test/unit/generate.test.ts` holds the text of one bundle's code. Read its difference as you
  would any change of the code of a user.

`typescript/test/corpus/replay.ts` replays traces of the conformance corpus through the client and writes what each
observed for the comparison. From the workspace root, with the traces of `cargo conformance --parity
--export DIR` and SERVER an `adtb` built with the `testing` feature of `adtb-shell`:

    node sdk/typescript/test/corpus/replay.ts --traces DIR --adtb SERVER
    tsc -p DIR
    cargo conformance --parity --compare DIR --observed typescript

Each runner prints each operation that took over 60 s, and fails on one
`crates/adtb-conformance/replay-slow.txt` does not list with why it may; `--slow-ms` sets another
bound. `tsc` checks the code the runner generated of every descriptor. A line that differs for this client alone
is a defect of it, never a new entry of `serve-differs.txt`. The runner serves copies of the setups in the system's temporary
directory: the servers flush their files about 26 times a trace, and on a disk that slows every test
that writes one.

## Python

`python/adtb` is the client, synchronous, without a manifest. In `sdk/python`, in the dev shell, with
`ADTB_BIN` and `ADTB_TLS` as above for the last:

    mypy --strict --cache-dir ../../target/mypy adtb tests
    PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s tests/unit -t .
    PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s tests/e2e -t .

`python/adtb/gen` is the generator, which writes the code of the bundle a descriptor states:

    python3 -m adtb.gen DESCRIPTOR --out FILE

- The code names what `python/adtb/host.py` gives it. `mypy` over generated code fails when the host
  type of a field and its host differ, and the stage runs it with `--disallow-any-expr`.
- Which host values a sum has is `form` of `Codec` alone, and whether `None` is one of a type is its
  `nullable`. The codec, the hosts and the generator ask them.
- A name that generated code begins to use goes in `USED` of `python/adtb/gen/names.py`. What the code
  names for itself begins with an underscore, as no name of a schema does.
- `python/tests/unit/test_generate.py` holds the text of one bundle's code. Read its difference as you
  would any change of the code of a user.

`python/tests/corpus/replay.py` replays the traces as the TypeScript runner does. In `sdk/python`:

    python3 -m tests.corpus.replay --traces DIR --adtb SERVER
    mypy --strict --disallow-any-expr --follow-imports=silent DIR/generated-python
    cargo conformance --parity --compare DIR --observed python

It replays in threads of one process: most of the work is the servers', and sharing it among processes
took longer.

- `Protocol` does no I/O and reads no clock. What waits or locks goes in `python/adtb/connection.py`.
- Take a lock with a `with` of the lock itself, never through a function, a condition or a bare call:
  an interrupt between the two would leave it held. A flag another thread waits on is such a lock.
  `python/tests/unit/test_interrupt.py` interrupts a wait at each point Python can.
- Raise an error that stands for one of the runtime's after the `except` block, never in it: the
  runtime's would be its `__context__`, and can quote the value. `python/tests/held.py` checks an error
  for this.
- The text of an error holds nothing read from the server, a count or a name included.
- What reads or writes a type takes one frame of the interpreter for each level the type nests. A
  helper between it and its own recursion takes a second, and a type of 256 levels then has too few.
