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

On a stock simulator the FrontBoard service is active 12 to 18 s before SpringBoard. Accepting either name would
report every ordinary simulator ready too early. Both names appear in the same first answer, so "SpringBoard's service
is not registered" tells the two kinds apart, and one option value is safe in a pool that has both.

The named service must match the whole last column and be in state `A`. SpringBoard's own line keeps D46's parser.
Runtimes 16 and 17 ask for the SpringBoard job itself and older ones for `print system`; neither was measured with a
replacement, so the option does not change them.

It is a command-line option because it describes how a host's simulators were prepared, not the test suite. A new
Marathonfile property would also make the file unreadable for older versions.

## Verification

- `a_named_board_service_decides_only_without_a_registered_springboard_d110` covers the stock and replaced outputs,
  longer names containing the given one, an empty output and no option.
  `simulator_board_service_reaches_the_ios_configuration_and_warns_on_other_vendors_d110` and
  `simulator_board_service_is_taken_by_run_and_parse_and_logged_only_when_given_d110` cover the command line.
- Real run, iOS 18.6 (22G86), Xcode 27.3: one pool with a stock simulator and one whose SpringBoard was replaced,
  both booted by marathon. 8 of 8 UI test attempts passed on the two devices, exit 0, 57 s.
- Control, the same replaced setup without the option: still booting until `bootWait` (25 s in this run), then taken
  out of the pool, no test ran, exit 1.
- Not run: runtimes 26 and 27 with a replacement, and SSH workers.

## Incidental bugs

None.
