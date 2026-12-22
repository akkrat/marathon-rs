# x134 — A named board service for simulator readiness (D110)

## Cause

From runtime 18 on, a simulator is ready when `launchctl print user/foreground` shows
`com.apple.springboard.services` in state `A` (D46). A home screen that replaces SpringBoard serves apps through
`com.apple.frontboard.systemappservices` and registers no SpringBoard service, so every probe answered "still booting"
although `simctl bootstatus` had finished.

## Why the option does not simply replace the name

Two boots each of new stock iPhone 15 Pro simulators, polled without a pause, seconds from `simctl boot`:

| Runtime | Both registered (`D`) | FrontBoard `A` | SpringBoard `A` |
|---|---:|---:|---:|
| 18.6 | 1.2 / 0.7 | 2.2 / 1.3 | 14.1 / 17.9 |
| 27.0 | 2.9 / 0.8 | 9.4 / 4.8 | 27.3 / 18.0 |

On these simulators the FrontBoard service was active 12 to 18 s before SpringBoard, so accepting either name would
report ordinary simulators ready too early. Both names were in the same first answer in all four boots, so "SpringBoard's
service is not registered" told the two kinds apart. This is an observation, not a guarantee of launchd: a runtime that
registered SpringBoard's service later than the named one could be reported ready early. Only runs that pass the option
are exposed.

Both names are compared with the whole last column, and the named service must be in state `A`. Once SpringBoard's
service is registered, or without the option, D46's parser decides as before.
Runtimes 16 and 17 ask for the SpringBoard job itself and older ones for `print system`; neither was measured with a
replacement, so the option does not change them.

It is a command-line option because it describes how a host's simulators were prepared, not the test suite. A new
Marathonfile property would also make the file unreadable for older versions.

## Verification

- `a_named_board_service_decides_only_without_a_registered_springboard_d110` covers the stock and replaced outputs,
  longer names containing either service, an empty output and no option.
  `a_named_board_service_is_ignored_before_runtime_18_d110` covers the older probe.
  `simulator_board_service_reaches_the_ios_configuration_and_warns_on_other_vendors_d110` and
  `simulator_board_service_is_taken_by_run_and_parse_and_logged_only_when_given_d110` cover the command line.
- Real run, iOS 18.6 (22G86), Xcode 27.3: one pool with a stock simulator and one whose SpringBoard was replaced,
  both booted by marathon. 8 of 8 UI test attempts passed on the two devices, exit 0, 57 s.
- Control, the same replaced setup without the option: still booting until `bootWait` (25 s in this run), then taken
  out of the pool, no test ran, exit 1.
- Private CI runner, iOS 18.6, a pre-release build of the same code as 0.16.0-rc.1, four local simulators:
  - Replaced SpringBoard, with the option: all four simulators became ready in 12 to 14 s. In the first job 4 of 6
    tests passed. The two that download a file for offline use failed all three attempts; both passed on ordinary
    simulators the same day, so the gap is in the replacement setup, not in marathon's readiness. A second job without
    those two passed 16 of 16 attempts.
  - Ordinary simulators, without the option: 24 of 24 attempts passed, including the two download tests.
- Not run: runtimes 26 and 27 with a replacement, and SSH workers.

## Incidental bugs

- U295: `device_actor_rows_are_stable_over_repeated_runs` failed twice with `runnable work remains` and passed on every
  rerun. It is a test-executor assertion; the cause is not known.
