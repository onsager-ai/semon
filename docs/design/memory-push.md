# Claude Markdown memory push

**Status: Proposed protocol contract; gate recorded on merge.**

## Problem and network path

Claude Markdown memory is a useful fleet-search source, but it must cross the
push boundary as a separately admitted source. Native transcript push remains
limited to the inputs in `semon_sessions::inputs`; memory does not become a
session log or a new native input root.

Send memory over the existing public HTTPS receiver URL, paced by `--max-rate`.
Use the existing per-machine Bearer credential and `POST /v1/push/append`.
Do not introduce a route, port, peer tunnel or receiver service. HTTPS protects
transport in transit; the receiver can read the redacted content.

## Scope and transport

The sender reconciles unchanged saved memory files and an unchanged saved `memory/manifest.json` with a read-only zero-byte `POST /v1/push/append` probe (`replace: false`, empty `bytes`, `offset` set to the expected length, `head_sha256` set to the expected head, and `redactor_version: 1`). Newly discovered or locally changed files are sent directly as `replace: true` uploads. The receiver returns 200 when length and head match, or 409 when the file is missing or differs. A probe never mutates or archives receiver data.

The append `root` gains the dedicated value `memory`, with a memory-specific
path allowlist. It admits only `claude/<project-slug>/<file>.md` and the
per-machine `memory/manifest.json`. The receiver stores these beneath
`machines/<machine-id>/memory/`.

A Markdown file is sent as a whole file using `replace: true`, offset zero,
and `redactor_version: 1` from `semon_push::redact`. The ordinary append limit
of 4 MiB of file bytes and 6 MiB JSON body limit still apply. The existing
receiver `archive/` preservation runs before replacing a non-empty file. A
failed archive or write must leave the old copy intact.

`memories_1.sqlite` is explicitly outside this contract. Do not upload raw
Codex memory databases; Codex memory remains deferred in BU3 v1.

## Strict path allowlist and native isolation

Keep `memory` out of `semon_sessions::InputRoot` and `is_input_path` in
`crates/semon-sessions/src/inputs.rs`. Those APIs continue to describe only
`claude`, `codex` and `copilot` native session inputs. Native discovery,
cataloging and the `.jsonl` archive-source rules remain unchanged.

The append receiver dispatches `root = "memory"` to a dedicated validator;
it must not broaden or bypass the native validator. Accept exactly the
manifest path or the three-component Markdown form above. The slug and file
stem must be non-empty safe components. Reject absolute paths, empty
components, `.` and `..`, backslashes, control characters, symlinks, `.seal`
components, `.seal` files, and every `*.key` path. Reject any other extension
or extra directory depth. Validation is lexical and filesystem admission must
not follow symlinks.

Derive the machine directory only from the authenticated Bearer token. Never
accept a machine identifier in the request body or path. Memory admission is
not a grant of owner scope: receiver source selection and privilege validation
remain separate gates described in [Fleet search](fleet-search.md#service-and-custody).

## Sender project admission

`--push-memory` requires an explicit sender-side project-slug allowlist. Use a
repeatable option such as `--push-memory-project <slug>`; the allowlist is empty
by default, including when `--push-memory` is enabled. The sender reads memory
files from disk only for allowlisted project slugs, pushes only those projects,
and includes only those projects in `memory/manifest.json`. This keeps privileged
or owner-only memory on the origin during Phase 1, before the full custody
boundary is in place. Receiver-side source selection and privilege validation
remain the second defense-in-depth check.

Removing a project slug from the sender allowlist drops its paths from the next
complete manifest. The materializer tombstones those paths in the derived search
index; prior receiver files and archives remain retained.

## Atomic manifest and tombstones

`/v1/push/append` never deletes retained receiver files. After the sender has
completed a full pass of changed Markdown files, it publishes
`memory/manifest.json` using one `replace: true` append request. Keep the
serialized manifest at or below 1 MiB, so it is written and renamed atomically
within one request; reject larger manifests before replacing the previous one.
A partial or failed file pass must not publish a manifest for that pass.

Use a strict typed schema with `deny_unknown_fields`:

```json
{
  "version": 1,
  "generated_at": "2026-12-08T12:00:00Z",
  "redactor_version": 1,
  "entries": [
    {"path":"claude/project-a/MEMORY.md","sha256":"<lowercase hex>","bytes":123,"mtime_ms":1796731200000}
  ]
}
```

`path` is a validated memory-relative Markdown path. `sha256` is the digest of
the redacted bytes stored by the receiver; `bytes` is their length, and
`mtime_ms` is the source modification time in Unix milliseconds. Require unique
paths and validate digest length/encoding, nonnegative sizes and timestamps,
version 1, and redactor version 1 before commit. The receiver atomically
replaces the manifest after validating all entries.

The search materializer uses the latest committed complete manifest as the
live set. A previously indexed path missing from that manifest becomes a
tombstone in the derived search index. Preserve its raw receiver file and every
`archive/` version. Key indexed documents by origin, harness and normalized
relative path; retain the redacted digest and redactor version as source
identity. A later manifest may restore a path without changing raw custody.

## Quota and receiver behavior

Update `measure()` in `crates/semon-push/src/receiver.rs` to include
`machines/<machine-id>/memory/` in per-machine `--max-bytes` accounting. Count
Markdown files, the manifest, and memory archive chains created by `replace: true`
under `machines/<machine-id>/archive/` toward the per-machine quota. This bounds
disk growth from frequently rewritten files such as `MEMORY.md`. The existing
`507 machine_storage_full` response applies when a memory append would exceed
that cap.

Reuse append authentication, length checks, offset/head reconciliation,
rollback and raw archive replacement behavior. Return the existing append
success shape. Oversized bodies receive 413; malformed paths or manifests
receive 400; quota refusal is 507 with the stable `machine_storage_full` code.
Do not log request bodies, memory paths or content.

## Rollout and custody

Roll out receiver support before enabling any sender:

1. **PR A, receiver:** add the memory-only append allowlist, strict manifest
   validation, atomic manifest replacement, quota accounting and focused tests
   for allowed/rejected paths, symlinks, replacement archive preservation,
   manifest atomicity and 507 accounting.
2. Deploy the receiver change and validate source and privilege selection per
   [Fleet search](fleet-search.md#service-and-custody). In Phase 1, admit only
   explicitly designated non-privileged memory sources. Sender labels and file
   contents cannot grant scope.
3. **PR B, sender:** add opt-in `--push-memory`, disabled by default until the
   receiver-side source and privilege selection has been validated. Require the
   explicit project-slug allowlist described above, empty by default. The sender
   redacts before upload, reads and sends only allowlisted changed whole files,
   then publishes a manifest containing only allowlisted projects after a
   complete pass. Preserve the local source and cursor on refusal.

Before privileged memory is enabled, satisfy the Fleet search custody boundary:
agent lanes must have no direct OS or administrative access to the receiver
index or privileged-memory origins. Reconcile affected search scopes before
serving queries after any source-selection rule change.
