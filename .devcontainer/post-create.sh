#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Runs once inside the container after it is created (postCreateCommand).
set -euo pipefail

# Named volumes are created root-owned on first use.
sudo chown -R vscode:vscode /home/vscode/.gradle /home/vscode/.config/gh \
    /home/vscode/.android
sudo chown -R vscode:devtools /usr/local/cargo/registry /usr/local/cargo/git /opt/android-sdk-extra
sudo chmod g+rwxs /opt/android-sdk-extra

# KVM for the emulator. The device node inside the container is a private copy, so
# relaxing it here does not change the host's /dev/kvm. Needed when the host node is
# root:kvm 0660 (most distros); a no-op when it is already 0666.
if [ -c /dev/kvm ]; then
    if ! [ -r /dev/kvm ] || ! [ -w /dev/kvm ]; then sudo chmod 666 /dev/kvm; fi
    echo "KVM: $(ls -l /dev/kvm)"
else
    echo "KVM: /dev/kvm not present; emulator unavailable (see .devcontainer/README.md)"
fi

git config --global core.editor "codium --wait"
# Repo-local hooks (fmt/lint guards), unless this clone has its own.
[ -e "$(git rev-parse --git-common-dir)/hooks/pre-commit" ] || git config core.hooksPath .githooks

# Fetch the toolchain pinned in rust-toolchain.toml, if it differs from the image's.
if [ -f rust-toolchain.toml ]; then
    rustup show active-toolchain || rustup toolchain install
fi

echo "--- toolchain ---"
rustc --version
cargo --version
java -version 2>&1 | head -1
echo "NDK: ${ANDROID_NDK_HOME}"
protoc --version
