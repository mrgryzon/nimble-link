# 0006. S2: READ_LOGS auto mode (ClipboardService log line, SAW flash) stays "experimental per device"

- Status: accepted
- Date: 2026-12-11
- Related: M0.4 (spike S2), R2, M3.8

## Context

Risk R2: Android→PC clipboard sync has no supported background read. The "auto mode" watches `logcat`
for the line `ClipboardService` writes when it refuses clipboard access to a background app, then flashes a
translucent activity (allowed to start from the background through the `SYSTEM_ALERT_WINDOW` exemption) to
get window focus and read the clip. It needs `READ_LOGS` and SAW, both granted once over adb, and is
the only fully automatic path without Shizuku, root, IME or accessibility (excluded on purpose).
Open questions: exact log wording per Android version, the Android 13+ log-access consent
dialog (lifetime), OEM log filtering, process-death behaviour, and whether the focus flash is acceptable.
Pass criterion: works on Pixel and on the One UI test device. Fallback: "experimental per device" with a
runtime self-test; one-tap methods stay the baseline.

Constraint from the user: stock Android is covered by emulators only, and the real-device check is a
Samsung phone with One UI (not available yet). So this ADR contains emulator evidence for API 30, 33
and 37 and a procedure for that phone.

## Options considered

| Option | Pros | Cons |
|---|---|---|
| Auto mode as a normal feature | Fully automatic copy detection | Needs adb setup, a consent tap after every logcat restart, ROM-dependent, wording is not an API |
| **Auto mode as "experimental per device" behind a runtime self-test (chosen)** | Honest: enabled only where it proved itself; costs nothing when it does not work | Self-test and watchdog to build and maintain (M3.8) |
| Drop auto mode | Less code | Loses the only automatic path inside the fixed decisions |

## Evidence

Setup: throwaway spike app (minSdk 30, targetSdk 37; foreground service of type
`specialUse` with one `logcat -v epoch -T 1 ClipboardService:* *:S` child; translucent `ReadActivity`;
`OnPrimaryClipChangedListener` in the service and in the activity) and a second helper app that copies
synthetic text (`am start -n ...s2h/.CopyActivity`) to play "another app". Emulators (x86_64 `google_apis`,
headless, driven by a matrix script):

| API | Image |
|---|---|
| 30 (Android 11) | `google/sdk_gphone_x86_64/...:11/RSR1.240422.006` |
| 33 (Android 13) | `google/sdk_gphone64_x86_64/...:13/TE1A.240213.009` |
| 37 (Android 17) | `google/sdk_gphone64_x86_64/...:17/CE2A.260420.051.A3` |

API 35 and 36 were not run (cost; 33 and 37 bracket the behaviour, the changes between them are not
documented to touch this path). `READ_LOGS` via `pm grant`, SAW via `appops set ... allow`.
Clipboard content is never logged or stored: the app records only length and a 4-byte SHA-256 prefix.
The recorded `ClipboardService` lines contain package names and user ids only.

### Log lines (same text on 30, 33 and 37)

All come from tag `ClipboardService` (`logcat -s ClipboardService` is enough, so the filter can be applied
in `logcat` itself and the stream stays almost empty):

| When | Level | Message |
|---|---|---|
| Another app set the clip and our registered listener is not allowed to hear about it | E | `Denying clipboard access to <our.package>, application is not in focus nor is it a system service for user 0` |
| Our focused window read the clip (API 31+ only, toast text) | I | `<app label> pasted from your clipboard` |

There is no separate "another app set the clip" line; the denial line is the trigger. Observed quirks:

- The denial line comes **2 to 4 times per copy** (different threads/pids, same millisecond window), so the
  launch must be debounced (spike: 400 ms) or one copy launches several flashes.
- It appears only if the app has registered a listener (`addPrimaryClipChangedListener`) before the copy.
  Without a registered listener there is nothing to deny.
- The `Denying ... <package>` group must be compared with our own package: denial lines for other apps'
  listeners (e.g. the keyboard) appear too.
- Provisional regexes (package in group 1): `Denying clipboard access to ([\w.]+)` (trigger);
  `([\w.]+) pasted from your clipboard` (confirmation, 31+).

### Measurements

| | API 30 | API 33 | API 37 |
|---|---|---|---|
| Denial line appears at copy time | yes (lag 13-42 ms from logd to our reader) | yes (13-20 ms) | yes (0-40 ms) |
| Copy to clip read (helper timestamp to `read_done`), warm session | 50-185 ms from the log line (helper timestamps were not captured) | 88-145 ms | 102-168 ms (300-860 ms in early runs under heavy host load) |
| Flash: `ReadActivity` created to window focus | 26-59 ms | 46-59 ms | 61-126 ms |
| Flash: window alive until focus lost | 80 ms (one sample) | 93-130 ms | 89-166 ms (up to ~590 ms under heavy host load) |
| Clipboard read result in the flash | `ok`, length correct | `ok` | `ok` |
| Toast "<app> pasted from your clipboard" | none (toast is API 31+) | yes (log line present) | yes (screenshot 0.9 s after copy shows the toast bottom-left, next to the system clipboard preview) |
| Visual flicker | not measured (no screen recording); the window is transparent, no animation, 30-170 ms | same | same, plus the toast above |
| Log-access consent dialog | **none** | **yes** ("Allow s2-read-logs to access all device logs?", button "Allow one-time access" and "Don't allow") | **yes**, same, hosted by `com.android.systemui` (`LogAccessDialogActivity`) |
| `OnPrimaryClipChangedListener` while backgrounded | not delivered | not delivered | not delivered (listener-only run H: no event at all) |
| Flash granted focus although the app was in the background | yes | yes | yes (targetSdk 37, SAW via appops) |

`OnPrimaryClipChangedListener` fires only while the app is focused, as documented; once the flash window has
focus it is also called (seen on 33 and 37), so it cannot replace the log trigger.
The SAW exemption was not compared against a run without SAW (not measured).

### Consent dialog (API 33 and 37)

- Shown when the app spawns `logcat` while it is on screen. **Spawn only after the activity has window
  focus**: starting the service from `onCreate` raced with the foreground check and the dialog never
  appeared (the child then streams nothing). The dialog was accepted by tapping "Allow one-time access".
- Approval covers **that logcat process**: the same process streamed correctly after 90 s and after 600 s
  (API 37, helper copies read each time), with the app in the background.
- A `logcat` spawned **from the background** (watchdog restart, sticky service restart after process death)
  is silently denied: the child stays alive, prints **nothing**, no dialog, no error (exit code only when
  we kill it: 143). A watchdog based on "process exited" therefore cannot see this state.
- Re-asking: a new logcat started while the UI is visible right after an approval needs no new dialog
  (API 33: 33 s after approval, no dialog, stream works); after roughly 100 s or more the dialog is shown again
  (API 33: shown 110-160 s after the previous approval). A background spawn that was denied makes a
  focused spawn 7-30 s later also show **no** dialog (API 33, 37), while one about 115 s later shows it.
  So there is a cool-down of somewhere between ~33 s and ~100 s that applies to approvals and to denials;
  the field reports say 60 s. I did not narrow it further (emulator was heavily loaded). Consequence for the UI:
  "Re-enable auto mode" must be a visible button that waits and retries instead of failing silently.
- Process death (`kill -9`, `am crash`): the sticky service restarted within 1 s (API 37), after about 6 s (33) or not
  within 5 s (30, via `am crash`), and on 33/37 its logcat was silent as described. The user has to open the
  app to get a working session again, as expected. (Note: the first spike builds crashed the
  whole app with an uncaught `InterruptedIOException` when the child was killed; the reader must catch it.)

## Decision

1. Auto mode is kept as **experimental, per device, off by default**, enabled only after a passing
   runtime self-test (below) on that device. The baseline for every device stays the one-tap methods.
2. Trigger: `ClipboardService` tag only, regex `Denying clipboard access to <own package>`, debounce about
   500 ms, a clip hash to ignore echoes of our own writes. The regex set is data (`AutoModeProfile`), not code,
   so a new wording can be added without a new feature.
3. Android 13+ consent flow lives in the visible UI: start the `logcat` child only after window focus, keep
   exactly one child for the lifetime of the foreground service, never spawn from the background, and show
   "auto mode paused: open the app and tap Allow" when the session is lost. API 30-32 need no dialog.
4. Flash: translucent, no animation, `singleInstance`, `excludeFromRecents`, read in `onWindowFocusChanged`
   (never in `onCreate`/`onResume`), finish immediately. Expect the toast on API 31+; nothing we can do.
5. Never log clipboard content; the watcher keeps only the matched package and timing.

### Runtime self-test design

Per device, stored with the build fingerprint and `Build.VERSION.SDK_INT`; re-run on app update, after
an OS update (fingerprint change) and from a "Test auto mode" button; failures disable auto mode and say why.

1. **Static**: `READ_LOGS` granted (`checkSelfPermission`), `Settings.canDrawOverlays`, notification permission,
   foreground service running. Missing items show the exact adb commands (adb instructions screen, M3.8).
2. **Log visibility** (while the UI is focused, right after spawning the child): the child must be able to see
   lines of other uids. Spawn `logcat -d -v uid -t 200` and require at least one line whose uid is not ours.
   Without consent (or on an OEM that filters system logs) only our own lines appear. This also proves the
   consent was granted for this session. (Not tested in the spike; first thing to verify in M3.8.)
3. **End-to-end probe** (user-assisted, one time per device and after OS updates): the screen asks "copy any
   text in another app now". Pass = denial line matched for our package, flash gets focus and the clip hash
   is non-empty, within 3 s. Records the matched regex and latency. This is what the One UI table below measures.
4. **Silent-session watchdog** (continuous): a session that produced no lines is indistinguishable from a
   denied one, so use canaries. Candidate: when the service itself writes a PC clip with `setPrimaryClip`, its own
   registered listener should be denied once and the denial line should show up within 2 s; no line means the session is dead
   or the format changed, so mark "degraded" and prompt the user. (Hypothesis, not tested.) A second watchdog is
   process-exit/EOF of the child (tested: exit code 143 on kill, `IOException` on read).
5. **Disable rules**: self-test 2 or 3 fails, three silent-session detections in a row, or a regex mismatch
   after an OS update. Auto mode then shows "not available on this device" and everything else keeps working.

## Fallback

If a device (also the One UI phone) fails the self-test, auto mode stays off there and the one-tap set remains:
Quick Settings tile, notification action, share target, `PROCESS_TEXT`, on-app-open read, plus the PC→phone
direction which is unaffected. If the consent dialog cannot be made reliable on API 13+ even on stock
emulators, demote auto mode to "advanced, documented but unsupported". If One UI filters the lines entirely,
mark Samsung as unsupported for auto mode in the docs; no other mechanism is added (a fixed decision).

## Consequences

- M3.8 implements: profile-driven regexes, focus-first logcat spawn, single-session service,
  self-test (steps 1-5), watchdog with canary, the adb instructions screen, a visible "Allow log access" flow.
  M3.8 must mind the focus-first spawn, the silent-denial state and the ~60 s cool-down.
- R2: the emulator part passed on API 30/33/37; the real-device part is pending the One UI phone.
- No new dependency, permission beyond `READ_LOGS` and `SYSTEM_ALERT_WINDOW` (both only in the "advanced" flavour,
  because of the Play policy).
- Security note for the next security review checkpoint: `READ_LOGS` exposes all device logs to
  the app; the watcher must only parse the `ClipboardService` tag (enforced by the `logcat` filter and by
  code), keep nothing else, and never persist lines.

## What the build showed (M3.8)

API 37 emulator only (`google_apis`, userdebug). Built as decided, with these differences and answers:

- **Log visibility** (self-test step 2): a second, short `logcat -d` for the system's tags `ActivityTaskManager` and
  `ActivityManager` works and reads less than `-v uid -t 200`: a reader that was not allowed prints nothing. It runs at
  every start of the watcher, so a denied session is seen at once ("Try again").
- While the system's dialog is up, that dumping reader ends empty after about 5 s. The app then stops both readers and
  starts them again once its window has the focus back; after "Allow" no second dialog appears.
- **Canary** (step 4): holds. Our own background `setPrimaryClip` produces the denial line. No window is opened for
  it, and two misses in a row mean the session is dead.
- **Cool-down:** a start about 48 s after an unanswered or refused request showed no dialog and was denied; after 125 s
  the dialog came again. A start 20 s after an approval, in a new process, needed none.
- **Keyboard:** the reading window hid the other app's keyboard and showed it again. With
  `FLAG_ALT_FOCUSABLE_IM` there was no input method event at all. Selection and cursor survived both ways.
- Under instrumentation the system asks nothing, so the tests do not cover the dialog; it was tried by hand.
- Loop limit: at most 10 reads in 60 s, lines within 500 ms of a read belong to it.
- Wordings are a list in `AutoRules.kt`; the pass is stored with `Build.FINGERPRINT` only.

### For the next security review

- `READ_LOGS`: the app may read every app's log. The watcher reads `ClipboardService` only, lines are cut at 512
  characters, compared with our own package and dropped; the probe only counts that a line exists.
- `SYSTEM_ALERT_WINDOW`: used only to start `AutoReadActivity` (not exported) from the background.
- The reader: who can write a matching log line (only `ClipboardService` uses that tag and our name, but any app
  may log under any tag, and could make the app read the clipboard, which then sends what is there if it is new and
  allowed); sensitive, excluded and received clips; the 10 per minute limit.
- Sending without a tap: whatever is copied goes to every device with the send grant.

## Pending verification: a Samsung phone with One UI

Not run: there is no such test phone yet. Pixel/stock real-device results do not exist by the user's choice;
stock Android is represented by the emulators above. Run on a designated test phone only; follow the rules
in CONTRIBUTING.md, "Android devices", first (`adb devices -l`, `adb -s`).

Procedure (uses the spike apps; their run script refuses non-emulators, so run the steps by hand):

1. Install the spike's `app-debug.apk` and `helper-debug.apk`. Record One UI / Android version and build.
2. `pm grant io.github.mrgryzon.nibble.s2 android.permission.READ_LOGS` (on Xiaomi-like ROMs this needs the extra
   "USB debugging (security settings)" switch; Samsung should not), `appops set <pkg> SYSTEM_ALERT_WINDOW allow`,
   allow notifications; disable battery optimisation for the app in a second pass (see 7).
3. Open the app (watcher starts after focus). Record: consent dialog shown? button labels? Is anything different from AOSP?
4. Copy synthetic text with the helper (`am start -n io.github.mrgryzon.nibble.s2h/.CopyActivity --es text probe`) and
   with real apps (Samsung Keyboard, Chrome, Samsung Internet): which lines appear? Switch to wide mode
   (`--ez wide true`) once to dump every line mentioning "clipboard" and check whether the Samsung clipboard
   (`SemClipboard...`) logs a different line or the standard one is filtered.
5. Latency, toast, flicker (use a screen recording and count frames), whether Edge panel / Samsung clipboard UI interferes.
6. Consent lifetime: same logcat process after 60 s, 10 min, 1 h with screen off; new spawn from the background; process death
   (`am crash`) and then sticky restart; reboot.
7. Battery/FGS interaction: one hour and one overnight run with the watcher running, with and without the battery exemption; note
   FGS-killing by "Sleeping apps"/"Deep sleeping apps"; `dumpsys deviceidle force-idle` then a copy, then wake: does the
   stream resume?
8. Fill the table.

| Item | Result (One UI x.y, Android 1x) |
|---|---|
| Denial line wording identical to AOSP? Regex that matched | |
| Logcat filtering by tag works / lines missing? | |
| Consent dialog shown? Text/buttons | |
| Consent lifetime (same process: 1 min / 10 min / 1 h / screen off) | |
| New spawn from background (silent?) | |
| Re-ask cool-down | |
| Sticky restart / process death behaviour | |
| Copy to read latency (ms) | |
| Toast / flicker | |
| `-v uid` self-test probe works? | |
| Samsung Keyboard / Samsung clipboard copies detected? | |
| Doze / deep sleep survival | |
| Battery cost per hour (percent) | |
| Verdict: pass / fail / pass with caveats | |

Pass criterion: auto mode works on the One UI phone in addition to the emulators. If not, the ADR is
updated to "unsupported on One UI" and the fallback above applies.
