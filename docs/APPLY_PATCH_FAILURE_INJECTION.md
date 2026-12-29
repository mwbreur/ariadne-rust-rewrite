# apply_patch failure-injection test plan

This document records the failure modes that must be covered before the multi-file
`apply_patch` implementation can claim transactional, all-or-nothing filesystem
semantics. It complements issue #11; it does not claim that rollback is implemented.

## Current gap

`crates/ariadne-tools/src/patch_apply.rs` validates and stages all patch operations
in memory, but its commit phase applies each staged write with
`write_file_atomic()` and then removes files one by one. Atomic replacement of an
individual file does not make the complete multi-file operation atomic.

If a later write or delete fails, earlier operations may already have changed the
filesystem. The current `leaves_disk_untouched_when_any_hunk_fails` test only injects
a planning/hunk-match failure, before the commit phase. It does not exercise I/O
failures after a partial commit.

## Required deterministic failure-injection cases

Add an internal filesystem/commit abstraction (or an equivalent test-only seam) so
tests can force each operation to fail at a chosen point without relying on flaky
permissions, disk-full conditions, or platform-specific file locking.

1. **First write fails:** no target file is created or modified; original files remain
   byte-for-byte identical.
2. **Later write fails:** after at least one successful staged write, force the next
   write to fail. All earlier writes must be rolled back and every original file
   restored.
3. **Delete fails after writes:** allow staged writes to complete, then fail a delete.
   Newly created files must be removed, modified files restored, and deleted targets
   remain present with their original bytes.
4. **Later delete fails:** allow one delete to succeed, fail a subsequent delete,
   and verify the earlier deletion is restored as well as all writes rolled back.
5. **Rollback itself fails:** inject a rollback/restore failure. The operation must
   return an explicit partial-rollback error that identifies every path that could
   not be restored; it must not report ordinary success or imply full atomicity.
6. **Temporary/staging-file failure:** fail temporary-file creation, flush/sync, or
   rename before commit. No destination should be changed and temporary artifacts
   must be cleaned up where possible.
7. **Pre-existing destination race:** simulate a destination appearing between
   validation and commit for an Add operation. The implementation must not silently
   overwrite that file.

## Assertions for every test

- Compare exact bytes, not just decoded text, so CRLF and trailing-newline behavior
  are covered.
- Include a mixed patch containing Add, Update, and Delete operations.
- Assert the returned error identifies the failed phase and path.
- Assert no temporary or backup artifacts remain after successful rollback.
- Verify that a successful patch still applies all operations exactly once.
- Run the suite on Windows and Linux because rename, open-handle, and deletion
  behavior differs across platforms.

## Implementation constraints

- Keep the existing in-memory parse/validation phase.
- Stage replacement content and preserve original file contents/metadata needed for
  restoration before mutating destinations.
- Do not describe a sequence of per-file atomic writes as a transaction.
- Make rollback best-effort but explicit: if restoration cannot complete, report
  the incomplete rollback with affected paths and preserve recovery material where
  feasible.
- Avoid a global test failpoint that can interfere with parallel tests; inject a
  per-operation test dependency/context instead.

## Acceptance criteria

Issue #11 should not be closed until the failure-injection cases above pass in CI
on Windows and Linux, including the rollback-failure reporting case. The tests must
demonstrate both the successful rollback path and the explicit degraded outcome when
rollback itself is impossible.
