# Stage 2 independent review

Reviewed `450875ae2d3ebb6530048f9402a4530cb394dd6a`.

**5 survived, 4 disproved, 1 vetoed.** Counts cover the ten audit.json findings. Supplemental leads are separate. cargo test --locked passed 45 library and 4 integration tests. All public declarations, CLI boundaries and tests remain intact. No timeout or cancellation victim sleep may be shortened. Session accept backoffs, connection retries and epoll readiness bounds are preserved.

## S01 Quoted target table breaks init (survived)

`src/cargo_wrap.rs:212-225,893-916`

With Rust 1.100.1 on Linux, init --write on a valid config containing a linker and either quoted spelling of the first key ("target" or 'target') returned 0 for both musl and --glibc. Python tomllib rejected the appended duplicate table at line 4. Bare target returned 125 with unchanged bytes. The predicate strips quotes only from the triple. The same miss affects config_defines_linker and Auto. tests/cli.rs and the linker unit tests cover quoted triples only. Require refusal and byte preservation without --force.

## S02 Workspace exclusions miss literal strings (survived)

`src/paths.rs:216-257`

In a temporary workspace with members=[] and a nested demo package, cargo locate-project --workspace selected demo for both exclude=['demo'] and exclude=["demo"]. A probe linked to the pinned library called find_workspace_root from demo and got the parent for single quotes only. The scanner splits on double quotes. The existing test uses double quotes. This affects exec and binary planning without a workspace hint, potentially mounting the parent.

## S03 Pipe round trip can block (survived)

`examples/linux-e2e/src/lib.rs:30-101`

The public example helper attempts a blocking write before its only read. Its unit test supplies a small message. Native x86_64 compilation failed with E0793 at lib.rs:88 (packed field reference), so I checked the syscall sequence in separate Python processes with four-second limits. With a 65536-byte Linux pipe, 8 bytes produced EPOLLIN, zero bytes produced no event in two seconds, and 8 MiB never returned from write before termination. The epoll bound cannot protect that write. Preserve the readiness timeout and public signature. No guest execution claimed.

## S04 Mount setup repeats across runner and exec (disproved)

`src/paths.rs:461-484,640-661,701-724,732-749`

The public plans serve run_binary and run_exec (runner.rs:307,335). Both canonicalize extras and compare guest names after stripping trailing slashes. Only the binary path inserts target and temporary mounts between workspace and extras. Its mirror warning names CARGO_MANIFEST_DIR and its collision error mentions automatic mounts. The paths tests exercise binary ordering and conflicts, not equivalence with exec. Sharing the blocks would require preserving separate diagnostics and mapping order. No incorrect result identified.

## S05 Four identical GCC configurations (survived)

`src/cargo_wrap.rs:396-406,437-445,459-467,477-485`

Four copies of the same five-field ResolvedLinker literal use the same gcc and cross_gcc_name bindings. Explicit GCC errors if missing. Auto GNU checks native first, auto with C dependencies prefers Zig first, and the final fallback follows the musl LLD check. Only the literal is redundant. Keep these branches, errors and ordering intact. The wrapper consumes both paths for linker and CC injection. Existing config tests do not cover this selection matrix.

## S06 Guard repeats shutdown (survived)

`src/runner.rs:37-51`

FastShutdownGuard is private. On execution error and normal completion (runner.rs:553,587) shutdown_now consumes the guard, takes its Option, pauses and shuts down. Drop repeats exactly that implementation, seeing None after explicit shutdown. A failed COW commit can instead exit through Drop alone. One private cleanup implementation suffices. Preserve both explicit shutdown points, Drop and the separate pause before COW inspection. This is duplicated code, not two shutdowns.

## S07 Consuming shutdown repeats cleanup (vetoed)

`src/session.rs:496-525`

Keep public SessionServerHandle::shutdown and Drop. The wrapper calls shutdown at cargo_wrap.rs:864. Only the listener is joined. Detached connection threads (session.rs:461-471) can restore a shared VM at 634-642 or push an isolated VM at 693-697 after the first drain. A second pass can observe new state. Existing tests do not establish quiescence. Removing a pass is not proven equivalent.

## S08 Wrapper flag specification is built twice (disproved)

`src/cli.rs:766-775,1078-1099`

The sole extraction caller rebuilds the same private wrapper spec on successful parses. Splitting at --cargo-args precedes forwarding. Attached short values consume one token and separate values two. RunOnlyCli still determines membership and clap still validates. The split, separator and dynamic spec tests check behavior. Reuse would save one construction per invocation with no verified 1.5x gain or parsing defect.

## S09 ELF fixtures repeat header construction (disproved)

`src/elf.rs:222-231,257-268,274-282`

The fixtures feed public inspect_binary, also used by run_binary. Static AArch64 checks distro selection, truncated AArch64 sets three program header fields and expects failure, and x86_64 checks diagnostic text. The short common prefix keeps field offsets visible. Factoring it out would be cosmetic. Keep all assertions.

## S10 Section comments repeat local names (disproved)

`src/paths.rs:460,640`

These are numbered steps 1 and 5 in plan_mounts, marking the workspace and user mounts around intervening automatic mounts. They document ordering relevant to collisions. Removing two labels is low-signal churn.

## Supplemental leads

### 10wh.md (vetoed)

Cargo 1.100.1 metadata --format-version 1 --offline --locked versus adding --no-deps, timed through stdout capture with JSON parsing excluded. After two warmup pairs, 12 alternating-order pairs at repository root had identical workspace and target paths and median full/short ratio 5.36x (minimum 3.14x). Only Auto uses the dependency scan. But for a temporary package with a missing path dependency the same commands exited 101 and 0 respectively. Even explicit linkers use metadata success to gate session startup and export workspace and target paths (cargo_wrap.rs:695-758,831-835). Reject an unconditional switch. The subprocess speedup does not establish equivalent behavior.

### ci-wins.md (disproved)

Both CI workflows run Clippy before tests. The reported Linux comparison starts after a test build and retains local dependency artifacts. It measures neither downloading and extracting a cache nor invalidation and hit rates on the matrix. No verified 1.5x CI improvement. Keep workflows and actions.lock unchanged.
