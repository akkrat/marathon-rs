# x132 — Final incomplete copies (D109, U294)

## Cause and Kotlin comparison

In the debug log from a private CI farm running fast ANY_SUCCESS with probability copies and
an incomplete retry quota of zero, a test-output timeout returned one incomplete result.
The next queue messages exhausted its incomplete retry quota and recorded the incomplete.
The very next pool decision stopped a batch on another device in the same pool, naming the
same test. That device had been assigned work before the stop. Both the final and raw failure
summaries named the test. This trace does not contain a later pass for that test. The gated
non-fast witness reproduces that second symptom independently, letting the other copy pass
without D107 masking the absorbing Failed state.

Kotlin's `PoolProgressAccumulator.kt` at `e47352f2` handles a final `TestEvent.Incomplete` in Added and Failing
by moving straight to Failed and returning Complete, without incrementing done. In Passing it
moves to Passed for ANY_SUCCESS and Failed for ALL_SUCCESS, also without incrementing done.
Failed and Passed never reopen, and the tracker rewrites a final incomplete to Failure. Native
0.15.8 kept those rules. D107 made the premature verdict actionable across devices.

## Design and review

A final incomplete spends one attempt. It increments done and decrements running exactly once.
A non-final incomplete only decrements running because the queue can reuse the same attempt
slot. An ordinary failure retry adds a slot before the failed outcome is counted. None of the
quota or retry paths changed. With ANY_SUCCESS, done below total means another slot is still
outstanding, whether it is queued, already running, or being retried. No failure verdict is
possible until all those slots are spent, unless the test is already terminal. ALL_SUCCESS
retains its immediate failure on a final incomplete even with fast off.

For non-fast ANY_SUCCESS, a final incomplete in Passing preserves the known pass and lets the
remaining copies finish. The D77 shadow uses the same transition with fast on, so only the
first pass, or the last unsuccessful copy if none passes, is final in reports. D107 still reads
the actual pool verdicts and is disabled when fast is off.

D69 removes only slots that will not run for tests that already reached a terminal state in
these queue paths. It cannot move an undecided test past the completion threshold. A retry
granted to a result that finds the test decided is still refunded and removed. Equal copies
returned together all see the same pre-batch quota. On a mid-batch loss, `on_return_batch` feeds
each returned slot through the same transition, with the last exhausted slot deciding the
failure. The D107 seal still rejects late device publications, so they spend no slots and
create no events. Once all required outcomes are consumed there is no nonterminal state left
to trigger the run-end “Expected to run … more” check.

U294 puts only D107's per-batch and per-pool messages on `marathon_core::pool_decision`. Both
are INFO with debug off, and the target accepts DEBUG with debug on. The device-return wait
and arrival messages still describe availability rather than a test verdict. The queue's quota
diagnostic remains DEBUG because it can repeat for every exhausted copy. No extra wait-for-copies
message was added.

## Verification

- Gated scheduler cases cover a later pass and a later failure, a single final incomplete,
  a queued copy and its ordinary failure retry, D107 waiting for a pass before sealing a
  third running copy, ALL_SUCCESS with and without fast, non-fast ANY_SUCCESS, a non-final
  incomplete retry, and a mid-batch device loss that returns multiple copies. They check
  tracking flags and the absence of the nonterminal progress diagnostic.
- The progress replay applies D109 only to final-incomplete rows, using the ordinary failure
  rows for ANY_SUCCESS and adjusting done for ALL_SUCCESS. Two queue replay steps also pin
  the updated percentage and, for duplicate copies, the new deciding result. The committed
  JVM corpus is unchanged.
- The CLI witnesses use the real scheduler and stdout subscriber with a scripted vendor.
  A later pass exits zero. An ordinary deciding pass makes both stop lines visible with
  debug off. The logging inventory checks the target's threshold in every configurator
  and debug setting.
- On a detached scratch worktree at `28ddf1d4`, only the tests and the expected filter entry
  were copied. Six scheduler regression cases failed on the old verdict, premature stop, or
  wrong final flag. The single-copy, ALL_SUCCESS and non-final retry cases passed unchanged.
  Both CLI witnesses, the changed progress replay, and all eight filter inventories failed
  on the base. A second scratch replay of the amended queue expectations found both changed
  steps absent in the base. Both scratch worktrees were removed.

## Open questions

The fix has not been run on real devices or the private CI farm. The expected longer duration
when waiting for another copy is documented in the migration guide.
