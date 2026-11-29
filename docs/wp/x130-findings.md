# x130 — Analytics history integrity (D108, U292, U293)

## Cause and Kotlin comparison

- **D108.** On the A49 Apple path no run-end event is emitted. The Apple listener still returns a started,
  incomplete test with an unset end. The uncompleted-results accumulator took the maximum end, including zero,
  and used it to start every unstarted batch-mate. A returned batch instead assigned every test a one-millisecond
  interval. Progress converted these original Incomplete attempts to Failure once their D47 quota was exhausted.
  InfluxDB v1 and Graphite recorded those failures, and InfluxDB 2 could also record earlier incomplete attempts
  (C61, with no success field). A private CI farm returned three iOS p80 values of roughly 53–58 years.
  Each alone exceeded the affected jobs' batch duration target, so the tests sorted first and occupied solo batches.
- The frozen Kotlin source (`e47352f2`) follows the same path in `TestResultsListener.kt`,
  `TestRunResultsAccumulator.kt`, `QueueActor.kt` and `PoolProgressAccumulator.kt`. Its tracker implementations
  all send the subtracted timestamps, and `MetricsProviderImpl.kt` only rejects negative or non-Pass/Failure
  values in the run-local estimate. Kotlin defaulted to an effectively unbounded incomplete quota.
  Rust now also requires a real measurement, without changing what is considered a failure or a retry.
- **U292.** An absent, null or non-array `results` became an empty vector in the Rust v1 decoder.
  `map_result` treated that as an available history measurement. Kotlin's `InfluxDBDataSource.kt` uses
  influxdb-java 2.24. Its mapper bytecode calls list methods on `getResults()` without a null guard, but
  explicitly skips statements with no series. A compatible proxy on the farm returns a valid no-series
  statement on its own timeout. That reply remains available empty history, just as it was before.
- **U293.** Rust's shard and duration-coverage calls awaited the joined vendor bridge without using the signal
  it passed. The metrics context was never cancelled, and a v1 GET held the same gate the close path needed
  while it waited for HTTP. These are Rust lifecycle defects. Kotlin calls the synchronous JVM Influx
  API from the shard and coverage code and has no corresponding Rust bridge, D34 refresh or v1 mutex.

## Design and review

Only the two synthetic result producers mark timing as synthetic. The marker travels with the attempt before any
quota rewrite and is not serialized by the reports. The common duration rule also rejects unset or backwards
timestamps and differences that do not fit in an `i64`. It accepts a measured zero and a real end filled by a
run failure or timeout. The accumulator takes the latest nonzero end for an unstarted sibling, or its creation
time if there is no end. The v1 and v2 points keep their status-based success and ignored fields. Graphite keeps
the two corresponding metrics. The queue still observes only the same completed/failed collections, with the
provider applying the common timing rule. The retry state machine and D107's stopped-batch discard path are
unchanged.

V1 requires a `results` array for history replies. Malformed replies take the existing D34 retry and refresh
path, and D71's unavailable-history behavior. Setup and valid empty history replies keep their old handling.

Shard and coverage reads now race the bridge's gated cancellation, as queue preparation already did. The run's
finish cancels the shared history context, including the early signal path. History close still stops the refresh
before closing the source. A successful parse joins any refresh it started without closing its source (C26).
A v1 close cancels its reads and holds the close gate only for write-side ordering. The D52 finish order, and the
D86 FIFO admission, drain and deadline are unchanged. The separate writer context is not cancelled with history.

## Verification

`marathon-analytics/tests/history_integrity.rs` covers the following.

- The real Apple results listener with a fake device, quota zero and a loopback InfluxDB v1 writer,
  both with an unset end and with an end filled by run failure. The report start and wire fields are asserted.
- A lost device returning its batch through the real scheduler, progress and tracker path.
  The reported one-millisecond interval stays intact, but the duration field is gone.
- The same outcomes through InfluxDB 2 and Graphite, with positive-timestamp zero duration, backwards time,
  and valid status-specific ignored/success values. A run-local witness checks invalid samples and measured zero.
- Missing, null and non-array v1 envelopes and non-JSON through all three retries, unavailable publication and
  the first gated refresh. Valid empty arrays and statements keep the single successful query.
- Gated owner cancellation at shard and coverage reads, gated SIGINT and SIGTERM via the manual relay,
  v1 shutdown while the loopback server is held, and a successful parse with a refresh held in flight.

The existing analytics-client oracle exchanges check bytes and field order for ordinary passed and failed attempts.
No oracle fixture changed. Formatting, workspace Clippy and all 88 analytics tests passed.
The accumulator's existing zero-end assertion now expects its creation time. The JVM averaging oracle still
checks the same bits, calls and logs. Its Rust harness represents the extreme durations with non-wrapping
timestamps so it continues to exercise averaging precision, not the new invalid-timing rule.

All 12 new tests passed on the fix. The six cancellation witnesses passed 50/50 rounds (300/300 test runs)
and one further round (6/6) with 18 competing CPU workers. The network and source gates, not sleeps, order the
checks. A 60-second watchdog is only a hang guard.

On a detached scratch worktree at `9a2a994a`, only the new test file and its Apple dev-dependency were copied in.
All 12 tests failed without the fixes. The baseline emitted signed decades-long durations, made the unstarted
Apple sibling start at zero, wrote the returned batch's one-millisecond durations, admitted bad local timing, and
classified an invalid envelope as available. The six cancellation tests hit their hang guards with the queries
still held. The scratch worktree was removed.

## Open questions

Already-stored duration samples are not rewritten or clamped. They age out of the configured history window.
Alternative history reply shapes, Graphite and InfluxDB 2 aggregation, and Android parameterized-test aggregation
were not part of this change.
