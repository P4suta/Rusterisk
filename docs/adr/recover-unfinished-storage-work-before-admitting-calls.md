---
date: 2026-12-05
status: proposed
---

# Recover unfinished storage work before admitting calls

## Context

With 4,097 unrelated files, the server refuses its first call.

## Decision

Keep history and operations in SQLite and publish audio as `.wav` files.
Apply named SQL migrations in release order within one transaction using [rusqlite_migration](https://docs.rs/rusqlite_migration/2.9.0/rusqlite_migration/struct.Migrations.html).
Import existing stages once, then recover indexed active calls and journal entries before admission.
Reconcile files in bounded turns after admission.
Sort Asterisk REST Interface recording listings on disk and stream the JSON array.
Require a matching publication generation to release archived audio using [If-Match](https://www.rfc-editor.org/rfc/rfc9110.html#section-13.1.1).
Match SQLite recording names to the recording directory's case sensitivity so each file has one generation.
Exclude startup recovery while a recorder or copy still owns a journal entry.

## Alternatives

Startup scans detect external changes immediately but delay calls.
A key-value store would require both a file journal and a migration from SQLite.

## Consequences

External changes reach the catalog after startup.
Reconsider disk scheduling if scans cause missed audio deadlines.

## Confirmation

Restart with 10,000 recordings, list them during a call, and compare received audio in both directions.
Interrupt publication and archiving, restart twice, and compare the recorded bytes and generation.
