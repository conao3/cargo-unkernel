# CI execution time

One measured opportunity applies to the Clippy steps in ci.yml and ci-macos.yml. Cache Cargo dependency artifacts by OS, architecture, Rust toolchain, Cargo.lock and build flags. Keep local crate outputs out of the cache. Allow trusted default-branch jobs to populate it. Measure transfer and extraction before rollout.

On this Linux Cloud VM with Rust 1.100.1, four CPUs of quota and dependencies already downloaded, `cargo clippy --locked --all-targets -- -D warnings` took 42.647993803 s after the native test build. After `cargo clean -p cargo-unkernel --profile dev`, the identical command took 2.063918786 s with dependency checks retained. Both checked the local crate. The gross difference is 40.584075017 s for one Linux job. Net savings require cache overhead below that difference. This single comparison excludes runner queue time and provides no Windows or macOS estimate.

Both CI workflows lack Cargo caches. They have cancellation groups and 45 or 60 minute timeouts. PR concurrency uses the PR number. The release workflow has its own concurrency group and all five jobs have timeouts. Its target builds produce distinct archives. Keep release publishing separate from PR caches.

No workflow runs Nix, forces a single build job or installs CI tools from source. Tests and release builds use different profiles. Guest checks exercise both shared and isolated sessions. No duplicate build removal is justified. All existing action references use version tags. No workflow or actions.lock edits are required for this report.
