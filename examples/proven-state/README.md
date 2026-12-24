# A proof at work

`demo.mjs` runs one engine, the real `state` worker of `iii-hq/workers`, and callers of the Node SDK. One
caller accepts only functions that are `proven`, one accepts `declared`.

1. State runs on its own. It works, and only its word says what it runs, so it is not proven.
2. The same binary runs sealed, and Compose knows its build: it is proven, and the strict caller gets it.
3. Eight sites claim 60 items at once. Each item has one winner.
4. An engine that never saw the proof: State is live at once, and proven when two checkers are done.
5. A build whose Rust changed and whose proof did not. It registers and runs, and is not proven. In the
   same race it gives every item more than one winner.

```sh
iii call fx::prove path=<workers>/state
cd sdk/packages/node/iii && pnpm build && cd -
node examples/proven-state/demo.mjs --iii <iii> --sdk sdk/packages/node/iii \
  --state <the binary> --broken <a binary of another decide.rs> \
  --interface <workers>/state/interface.json \
  --programs ~/.iii/compose/fx-programs --checkers <folder with con-ron and nanoda_bin>
```

The script takes the place of Compose and of the sandbox: it holds the control secret, says that the run
is sealed, and vouches for the binary from the record that `fx::prove` made.
