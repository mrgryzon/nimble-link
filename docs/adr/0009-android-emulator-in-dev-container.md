# 0009. Android emulator in the dev container (KVM), on by default

- Status: accepted
- Date: 2026-12-11
- Related: M0.4, M0.5, M0.10 (emulator runs of S2, S3, S7); `.devcontainer/`

## Context

Most Android testing runs on x86_64 emulators (API 30, 33, 35, 36, 37), because there was no
dedicated test phone yet and other phones are off limits. Before this change the dev
container had no `/dev/kvm` and no emulator package, so the S2, S3 and S7 spikes had no device at all.
The emulator must not make the rule for devices (CONTRIBUTING.md, "Android devices") easier to break.

## Options considered

| Option | Pros | Cons |
|---|---|---|
| Emulator inside the dev container, `--device=/dev/kvm`, API 37 image baked in, other levels on demand into a volume | One command, same adb server, fixed serials; image rebuilds keep the downloaded levels | Image ~+7 GB (~20–24 GB unpacked in total); needs a host `/dev/kvm`; the `emulator` package cannot be version-pinned by `sdkmanager` |
| All five system images baked in | No downloads | ~+10 GB more, most levels rarely used |
| Emulator only in CI (Gradle Managed Devices) | Small local image | No interactive spikes; slow feedback |
| Sidecar container only | Works in an old container without KVM | Extra moving part; needs the host Docker socket |

## Evidence

Host `/dev/kvm` is `crw-rw-rw-` (checked with `docker run --device /dev/kvm`). API 37 booted
headless (`-gpu swiftshader_indirect`) and was used by S3 (20/20 dials), S7 (Doze runs) and S2. API 30 and 33 were
installed on demand by S2. The device guard (`android-emulator.sh guard <serial>`) returns 0 for
`emulator-5554` and 1 for a non-emulator serial.

## Decision

- The emulator is **enabled by default**: `runArgs` has `--device=/dev/kvm`, the Dockerfile ARG `ANDROID_EMULATOR=true`
  installs the emulator and the API 37 x86_64 `google_apis` image; API 30/33/35/36 are installed on
  demand into the `nibble-emulator-sdk` volume; AVDs live in the `nibble-avd` volume.
- Hosts without `/dev/kvm`: remove the `runArgs` entry and set `ANDROID_EMULATOR=false`.
- `.devcontainer/android-emulator.sh` (`install|create|start|wait|stop|guard`) is the only supported way to run it:
  headless, 2 cores / 2048 MB by default, **cold boot by default** (`NIBBLE_EMU_SNAPSHOT=1` for quickboot),
  fixed serials per level (37 `emulator-5554`, 36 `-5556`, 35 `-5558`, 33 `-5560`, 30 `-5562`), and it only
  talks to `emulator-*` serials with `ro.kernel.qemu=1`.
- Interim path for containers created before this change: `android-emulator.sh sidecar start|wait|stop <api>`
  runs the emulator in a sibling container (`nibble-emulator-<api>`, host network) from the same image.
- CI built the image **with** the emulator layer and smoke-checked `emulator -version` (that workflow has since been removed).

## Fallback

If the CI runner runs out of disk (the image is ~20–24 GB unpacked) or the build gets too slow: build the CI image with
`ANDROID_EMULATOR=false` and keep the emulator layer local only. If a host lacks KVM: the opt-out above.

## Consequences

- Existing dev containers must be **rebuilt** to get the emulator. The sidecar was removed from the script later.
- The emulator package version floats (latest from `sdkmanager`); a breaking emulator release shows up as a failed `android-emulator.sh start`.
- `.devcontainer/README.md` documents the commands.
