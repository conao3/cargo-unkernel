# Stage 1 source and test audit

Ten findings await independent verification. No source or test changes.

All 15 tracked Rust files (7,655 lines) are in baseline.json. The root suite passes 49 tests per run. Nine guest example tests require separate execution. No test qualifies for deletion.

No confirmed unfailable test, dead legacy path or slow fixed test sleep. Session accept polling uses 5 and 20 ms backoffs (src/session.rs:473-478). Connection retry is deadline-limited (src/kwtty_client.rs:147-165). The epoll timeout is a readiness bound. Victim child waits are excluded.

Snapshot reads on either side of lock acquisition guard against concurrent creation (src/snapshot.rs:385-401). Preserve both checks.

## S01  Quoted target table breaks init

`src/cargo_wrap.rs:212-225,893-916` (bug)

The header check compares the first key literally to target. In a temporary project with ["target".aarch64-unknown-linux-musl] and linker = "my-ld", init --write exits 0 and appends the same table. Python tomllib accepts the input and rejects the result at line 4. Verify refusal with exit 125 and unchanged bytes. The linker scan uses the same predicate.

## S02  Workspace exclusions miss literal strings

`src/paths.rs:216-257` (bug)

The exclusion scanner splits only on double quotes. With [workspace] and exclude = ['demo'], discovery from a nested demo crate selects the enclosing workspace. A standalone probe of find_workspace_root returns the parent for single quotes and demo for double quotes. Both should select demo.

## S03  Pipe round trip can block

`examples/linux-e2e/src/lib.rs:30-101` (bug)

The only reader starts after a blocking write. A payload larger than pipe capacity can stall before epoll_wait starts. A zero-length write leaves the pipe unreadable for the two-second timeout. Check both cases in a bounded subprocess. The current small fixture avoids them.

## S04  Mount setup repeats across runner and exec

`src/paths.rs:461-484,640-661,701-724,732-749` (duplicate)

Both plans choose mirror or fallback, register aliases, check extra guest names and canonicalize extra hosts. Compare mappings, ordering and distinct collision messages before sharing helpers.

## S05  Four identical GCC configurations

`src/cargo_wrap.rs:396-406,437-445,459-467,477-485` (duplicate)

Explicit GCC and three auto branches construct the same linker and CC paths, Zig flags and description. Keep selection order and check each branch independently.

## S06  Guard repeats shutdown

`src/runner.rs:37-51` (duplicate)

Both shutdown_now and Drop take the VM, pause it and shut it down. Taking the Option prevents a second shutdown. Check explicit and error exits before consolidating cleanup.

## S07  Consuming shutdown repeats cleanup

`src/session.rs:496-525` (redundant_wrapper)

shutdown calls stop_inner and then Drop calls it again. The second pass reacquires both locks even when the thread and VMs are gone. Keep the public method and verify active connection teardown before relying on Drop alone.

## S08  Wrapper flag specification is built twice

`src/cli.rs:766-775,1078-1099` (duplicate)

parse_wrapper_slice builds the wrapper specification and extract_forwarded_runner_args rebuilds it for the same slice. Check attached short values and the Cargo boundary when passing the existing specification through.

## S09  ELF fixtures repeat header construction

`src/elf.rs:222-231,257-268,274-282` (duplicate)

Three tests build the same magic, class, endianness and machine fields. A shared header builder can take the machine value. Keep the corrupt table mutation and all assertions local.

## S10  Section comments repeat local names

`src/paths.rs:460,640` (comment)

The workspace and explicit mount labels restate the following setup and loop. Preserve the adjacent rationale for read-only mounts and writable temporary directories.
