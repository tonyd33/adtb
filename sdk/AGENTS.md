# Client SDKs

Clients of the wire protocol in other languages, one directory each. The contract is
[docs/design/sdk.md](../docs/design/sdk.md) and the protocol [docs/spec/wire.md](../docs/spec/wire.md).

- An SDK uses its language's standard library alone. No manifest declares a dependency, no lock file
  is tracked, and the type checker comes from `devenv.nix`. The repository stage fails on a
  `package.json` with a key it does not know, on a manifest or lock file whose name `MANAGED` in
  `xtask/src/repo/sdk.rs` lists or that starts with `requirements`, on an installed package, on an em
  dash and on a source past 1500 lines. It knows no other manifest or lock file by its name.
- The comment rules of the root `AGENTS.md` hold here by review: no lint reads these sources.
- No source names a constructor id of a prelude sum. Each comes from the edition descriptors under
  `typescript/editions`, each written by the `describe` command of the `adtb` binary; the `sdk` stage fails when
  one differs from what the command writes.
- Decode by the type alone. A tag, kind, key, code or flag no table lists ends the connection as
  malformed. Check a length, count or depth read from the wire before allocating for it.
- `malformed.json` states what a client does with each input of a server, in each phase of a
  connection. The tests of every client, the Rust one included, run each of its rows. A new row takes its expected values
  from the section of the protocol it names, never from what a client does.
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
