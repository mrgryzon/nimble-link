<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Making a release

A tag `vX.Y.Z` on `master` makes GitHub build the packages and draft the release
(`.github/workflows/release.yml`). Nothing is public until you publish the draft.

| File of the release | Built by |
|---|---|
| `nibble-link-X.Y.Z-1-x86_64.pkg.tar.zst` (Arch) | the workflow |
| `nibble-link_X.Y.Z-1_amd64.deb` (Debian 13, Ubuntu 26.04 and later) | the workflow |
| `nibble-link-X.Y.Z-1.fc44.x86_64.rpm`, `….fc45.x86_64.rpm`, `….tumbleweed.x86_64.rpm` | the workflow |
| `SHA256SUMS` | the workflow; you add the line of the APK |
| `nibble-link-X.Y.Z.apk` | you, from the unsigned APK of the workflow |

## Steps

1. **Version.** Set it in three places, all `X.Y.Z` (no pre-releases): `version` in `Cargo.toml`, and
   `versionName` and a higher `versionCode` in `android/app/build.gradle.kts`. Then
   `cargo update --workspace`, and the same with `--manifest-path fuzz/Cargo.toml`, for the lock
   files. Run the checks of [CONTRIBUTING.md](../CONTRIBUTING.md) and get the commit onto `master`.
2. **Dry run** (optional): start the workflow "release" by hand on `master`. It builds everything and
   keeps the files as artifacts, without a release.
3. **Tag** and push it: `git tag vX.Y.Z master && git push github vX.Y.Z`.
4. **Draft.** When the workflow is done, open the draft under Releases. Edit the notes, and install the
   packages on a real system.
5. **APK.** The key stays on your computer ([android/README.md](../android/README.md#release-signing)).
   Take the artifact `apk-unsigned` of that workflow run, sign it and add it to the draft, with
   `apksigner` of the Android build tools:

   ```sh
   gh run download <run id> -n apk-unsigned
   apksigner sign --ks nibble-release.jks --ks-key-alias nibble --out nibble-link-X.Y.Z.apk app-release-unsigned.apk
   apksigner verify --print-certs nibble-link-X.Y.Z.apk   # the same certificate as in earlier releases
   gh release download vX.Y.Z -p SHA256SUMS
   sha256sum nibble-link-X.Y.Z.apk >> SHA256SUMS
   gh release upload vX.Y.Z nibble-link-X.Y.Z.apk SHA256SUMS --clobber
   ```

6. **Publish** the draft.

## Licences of other software

The build writes them itself, with `cargo xtask notices`: the packages install
`/usr/share/doc/nibble-link/THIRD-PARTY.txt`, and the app shows its own under About. Nothing to
update by hand. The build fails on a crate with no licence file and no text in `xtask/licenses/`,
and on a new Android library of an unknown group (`xtask/src/notices.rs`): look at its licence first.

## Distributions of the rpms

The images are named in `.github/workflows/release.yml` and `packaging/release/docker.sh`. When Fedora
releases or drops a version, change both and the tables of the two READMEs.

## Trying the packages without GitHub

```sh
packaging/release/docker.sh deb     # -> dist/deb/
packaging/release/docker.sh arch    # -> dist/arch/
packaging/release/docker.sh fedora44   # -> dist/fedora44/; also fedora45 and tumbleweed
```

Each runs the script of the workflow in a new container of the same image and builds what is committed.
On a commit with the tag of its version, the Arch package gets the plain version; otherwise the number of
commits is part of it. The APK needs no script: see [android/README.md](../android/README.md).
