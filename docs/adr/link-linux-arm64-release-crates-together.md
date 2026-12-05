---
date: 2026-12-05
status: proposed
---

# Link Linux ARM64 release crates together

## Context

Storage changes pushed the Linux ARM64 server over its idle memory budget.

## Decision

Use [fat link-time optimization](https://doc.rust-lang.org/cargo/reference/profiles.html#lto) with the [existing compiler settings](optimize-the-linux-arm64-server-and-sqlite-for-size.md).
Build with two Cargo jobs, 4 GiB, and no swap.

## Alternatives

Thin link-time optimization exceeded the idle memory budget.
Optimizing the server crate for size exceeded the CPU limit at 64 connections.
One Cargo job exhausted 2 GiB during linking.

## Consequences

Linking dependencies together takes longer.
Revisit the settings if compilation or runtime exceeds its budget.

## Confirmation

On CPUs 0 and 1, `42cb75b` met all limits in [five alternating trials per build](../reference-comparisons.md#compare-server-load) at 0, 2, 16, and 64 connections.
At 16 connections, `v0.2.0` first-audio medians were 22.387/22.394 ms and maxima were 23.916/23.925 ms, in left/right order.
Candidate medians were 23.364/23.480 ms and maxima were 24.065/24.069 ms.
A separate run with the previous candidate first exceeded the 16-connection limit by 0.727 ms.
Another run exceeded the 64-connection first-audio limit by 16.504 ms.
At 64 connections, median resident memory fell from 17,008 to 15,676 KiB during calls and from 17,200 to 15,880 KiB after hangup.
The package built in 293 seconds.
