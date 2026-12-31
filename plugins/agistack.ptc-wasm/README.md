# run_code

The signed Schema 3.0 package advertises `run_code` on `tools.catalog` and serves
`GET /status`. It requires a Host that advertises `sandbox:script:execute`.
A direct invocation without a private callback can still transform input.

```json
{"source":"return input.rows.map(row => row.id)","input":{"rows":[{"id":"a"}]},"allowed_tools":[]}
```

## Execution and permissions

The Rust SDK exports `__agistack_script_v1` alongside the standard guest ABI.
The package validates the operation, prepares input and selects a subset of the
permitted tools. The Host runs the caller's original source in a fresh QuickJS
sandbox and passes the output back to the package for presentation. Neither
guest step holds a Wasm instance across the asynchronous sandbox call. The two
steps can run in different instances.

Nested calls require `event:request:ptc.callback.*` and the pipeline's private
callback for this execution. The Host pins its registration, caller and owner.
The guest receives tool names only. A missing callback gives the script no tool
access. The pipeline still enforces approvals, cancellation and tool budgets.
The Host records tool calls, fuel and truncation independently of guest output.

## Migration and rollback

Use a trusted package from the same publisher and review the permission change
from `event:request:host.service.ptc-wasm` to `sandbox:script:execute`.
The Host pauses new requests to the outgoing activation until active calls
finish. A timeout or failed mount reopens the original activation. Rolling back
to the retained service package requires reviewing its service grant again.

The Host feature `legacy-ptc` supplies the old service. Keep it enabled while
any installed package or retained rollback release still needs that service.
A build with `--no-default-features --features native-ports,legacy-plans` omits
this adapter while keeping the other distribution ports.
