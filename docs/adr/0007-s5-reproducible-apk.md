# 0007. S5: reproducible unsigned APK with Rust (F-Droid)

- Status: proposed (provisional go; accepted once "Pending verification" passes)
- Date: 2026-12-11
- Related: M0.8, R6; M5.5; ADR 0002 (the app that is built)

## Context

F-Droid builds from source. If its unsigned APK is bit-identical to the one we sign and publish,
F-Droid ships **our** signature, so F-Droid and GitHub Releases installs update each other.
Otherwise F-Droid signs with its own key and the two channels cannot update each other (R6).
The risky parts are the Rust `.so` files (aws-lc-sys builds C with cmake and the NDK, absolute
paths end up in panic strings and debug info) and the usual AGP nondeterminism. Pass criterion:
bit-identical unsigned APK from two builds in different paths and containers.

## Options considered

| Option | Pros | Cons |
|---|---|---|
| **A. Reproducible build, our signature on F-Droid** (this ADR) | One signing key, cross-channel updates, users can verify F-Droid's build | Pins and a recipe to maintain; F-Droid must be able to run it (pending) |
| B. F-Droid signs (fallback) | Nothing to maintain | No cross-channel updates; two identities |
| Path remapping via `[profile] trim-paths` instead of `RUSTFLAGS` | Cargo-native | Not used: explicit `--remap-path-prefix` is stable, visible, and also covers `CARGO_HOME`/`RUSTUP_HOME` on the C side of the crate graph; revisit if it becomes stable and equal |

## Evidence

**Setup.** Dev image (Debian 13): rustc 1.100.1, cargo-ndk 4.1.2, NDK r27d (27.3.13750724),
JDK 21, build-tools 37.0.0, Gradle 9.9.4, AGP 9.5.3. App: S3 spike, flavor `rust`, build type
`release`, unsigned, one APK per ABI (arm64-v8a 7,886,775 B, x86_64 8,934,217 B; `minified`
(R8): 4,773,544 B and 5,820,986 B). `cargo ndk ... build --release --locked`, `codegen-units = 1`,
fat LTO, `strip = false` (AGP strips the copies in `jniLibs`).

**Two builds, two containers** (the spike's `run-containers.sh`): different checkout
path (`/build/a/checkout` vs `/srv/other-place/nimble`), user (uid 1000 vs 4321), `HOME` and
`CARGO_HOME`, umask (022 vs 077), `TZ` (UTC vs Asia/Tokyo), locale, wall-clock time (the runs
overlap by minutes, not seconds), empty Gradle/Cargo caches in both, and in one run also
`SOURCE_DATE_EPOCH` (+1 day for B).

| Run | Result |
|---|---|
| Recipe, release, both ABIs | **Identical** (`ea3cbfca…` arm64-v8a, `510ba877…` x86_64) |
| Same, B with `SOURCE_DATE_EPOCH` + 86400 | **Identical**, same hashes |
| Same, third build in the dev container itself (`/workspaces/...`, shared `CARGO_HOME`) | **Identical**, same hashes |
| `minified` (release + R8) | **Identical** (`881f8f82…`, `016ea7d5…`); R8 output is deterministic too |
| Without the remapping (naive) | **Different**: diffoscope shows only `lib/<abi>/libs3_ffi.so` (and the zip CRC of that entry) |
| Remapping for Rust only, no `-ffile-prefix-map` for C | Identical to the full recipe (same `.so` hash) |

Two builds in the *same* place with the naive recipe were already identical to each other, so no
wall-clock or random input exists in this toolchain: the only nondeterminism is where and as
whom it is built.

**Non-determinism sources found**

| Source | Effect | Fix |
|---|---|---|
| Absolute `CARGO_HOME` (`~/.cargo/registry/src/...`), and checkout/rustup paths, in `panic!`/`assert!`/`file!()` strings of every dependency crate in `libs3_ffi.so` (159 strings) | `.rodata` differs, which shifts offsets and so relocations and the CRC; the only differing entry in the APK | `RUSTFLAGS=--remap-path-prefix=<checkout>=/build --remap-path-prefix=<CARGO_HOME>=/cargo --remap-path-prefix=<RUSTUP_HOME>=/rustup`, set by `CargoNdkTask` (so plain Gradle gets it, no wrapper script) |
| `META-INF/version-control-info.textproto` (AGP `vcsInfo`) holds the commit and repository when built from a git checkout; the containers had no `.git`, so it only said `NO_SUPPORTED_VCS_FOUND` | Not a difference in these runs, but would tie the APK to checkout state, and F-Droid requires it off | `vcsInfo.include = false` on `release` |
| Google dependency-metadata blob (`dependenciesInfo`) | Lives in the signing block; F-Droid rejects it; not in the unsigned APK | `dependenciesInfo { includeInApk = false; includeInBundle = false }` |
| AGP's default build-tools (36.0.0) not installed in the image, so Gradle downloads a version that differs from the documented 37.0.0 and needs a writable SDK | Build fails as non-owner; the toolchain differs from the pinned one | `buildToolsVersion = "37.0.0"` |
| aws-lc-sys (cmake, NDK clang) | **No problem found**: its `__FILE__` strings are relative to its own source tree; the same `.so` results with or without `-ffile-prefix-map` for C | none needed |
| ELF build-id, timestamps, zip entry order/timestamps (fixed to 1981-01-01 by AGP), uniffi-bindgen output order, baseline profile, R8 mapping | **No problem found** | none needed |

Checked on the way: `fdroidserver` 2.4.6 sets `SOURCE_DATE_EPOCH` itself, and **deletes
`gradlew`/`gradlew.bat`**, building with its own `gradlew-fdroid`, so the buildserver needs
the Gradle version of `gradle-wrapper.properties` (9.9.4).

## Decision

**Go, option A:** the first release publishes reproducible unsigned APKs and F-Droid ships the
APK signed with our key (metadata `Binaries:` + `AllowedAPKSigningKeys:`). The recipe is
the spike's `build-apk.sh` (the same Gradle build as CI), the S3 build settings above
move into the real `android/` build in M3.1/M5.5, and `fdroid-metadata.yml` is the draft of the
fdroiddata build block. Recipe, in order:

1. JDK 21; Android SDK platform 37, **build-tools 37.0.0**, **NDK r27d** (`ndk: r27d` in metadata);
   `cmake`, `ninja-build`, a C toolchain; Gradle 9.9.4 (F-Droid's `gradlew-fdroid`).
2. Rust **1.100.1** with targets `aarch64-linux-android` and `x86_64-linux-android` through
   `rustup` (version from `rust-toolchain.toml`); `cargo install cargo-ndk --version =4.1.2 --locked`.
3. `cargo ... --locked` everywhere; `[profile.release]` with `codegen-units = 1`, fat LTO,
   `debug = false`; `SOURCE_DATE_EPOCH` = commit time.
4. Gradle `assemble<Flavor>Release` with the remap `RUSTFLAGS`, `buildToolsVersion` pinned,
   `vcsInfo` and `dependenciesInfo` off.
5. Per-ABI APKs (`splits.abi`, universal off) as here. If the real app uses ABI-specific
   `versionCode` offsets (F-Droid's usual scheme), keep them deterministic in Gradle (no clock).

Build environment changes (toolchain, NDK, AGP, Gradle, cargo-ndk, dependency lock) change the
output: bump pins together and re-run `run-containers.sh`. M5.5 should run the same two-container
comparison in CI on release tags.

## Fallback

Option B: accept F-Droid signing for 0.1.0 (the R6 fallback), publish nothing under our key to
F-Droid, and keep GitHub Releases separate. Trigger: the F-Droid buildserver build of the signed
release is not bit-identical and the difference cannot be fixed (e.g. a buildserver package or
Gradle/NDK version we cannot pin), or the fdroiddata MR is not accepted with `Binaries:`.

## Consequences

- Real app (M3.1, M5.5): copy the `RUSTFLAGS` remap, `buildToolsVersion`, `vcsInfo` and
  `dependenciesInfo` settings into `android/app`/`android/core` Gradle; keep `--locked`.
- CI (M5.5): add a reproducibility job (two containers, `diffoscope`, fail on difference).
- Release process: sign the unsigned CI artifact with `apksigner`; publish it under the same name
  `Binaries:` expects; sign only after reproducing.
- Any native dependency added later (C build scripts) must be re-checked with this script
  (`__FILE__` paths, build-ids).
- Does not apply to the Linux packages (`.deb`/AUR); they are separate (M5).

## Pending verification

- An actual F-Droid buildserver / `fdroid build` run. `fdroidserver` 2.4.6 was installed from
  PyPI and `fdroid build -l -t` ran against a local clone: it checked out the tag, prepared the
  source and set `SOURCE_DATE_EPOCH`, then stopped because it deleted the Gradle wrapper (the spike
  layout has no usable root `gradlew`; see above). Not completed: Gradle 9.9.4 on the buildserver,
  `ndk: r27d` availability, Rust/cargo-ndk install in `sudo`/`prebuild` (network allowed there),
  and `cargo`/`cargo-ndk` on `PATH` for the Gradle process. `fdroid-metadata.yml` is a draft built
  from this.
- Same result with the real signed release workflow (apksigner over the unsigned APK; compare
  `apksigcopier` output with F-Droid's APK).
- Build on a different host CPU (everything here ran on one x86_64 machine; the dependencies have
  no `-march=native` or runtime CPU detection at build time, but it was not tested).
- `trim-paths` as an alternative to `RUSTFLAGS` remapping.
