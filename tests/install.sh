#!/bin/sh
# Exercise the real installer with a local archive and no network or user files.
set -eu
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
export BATCHBOX_INSTALL_DIR="$root/custom bin"
export BATCHBOX_VERSION=0.2.0
dest="$BATCHBOX_INSTALL_DIR/batchbox"

package() {
  printf '#!/bin/sh\n%s\n' "$1" > "$root/batchbox"
  tar -czf "$root/archive" -C "$root" batchbox
}

curl() {
  case "$2" in
    */download/v"$BATCHBOX_VERSION"/batchbox-*.tar.gz)
      cp "$root/archive" "$4"
      (cd "$(dirname "$4")" && shasum -a 256 "$(basename "$4")") > "$root/checksums"
      if [ -f "$root/corrupt" ]; then printf 'bad' >> "$4"; fi
      ;;
    */SHA256SUMS) cp "$root/checksums" "$4" ;;
    *) exit 1 ;;
  esac
}

run_install() ( . ./install.sh )
package 'echo "batchbox 0.2.0"'
run_install
test "$("$dest" --version)" = "batchbox 0.2.0"
run_install

expect_failure() {
  # A conditional around the installer would suppress set -e inside install.sh.
  set +e
  (set -e; . ./install.sh)
  status=$?
  set -e
  test "$status" -ne 0
  test "$("$dest" --version)" = "batchbox 0.2.0"
}

touch "$root/corrupt"
expect_failure
rm "$root/corrupt"
BATCHBOX_VERSION=0.1.0
expect_failure
package 'exit 1'
expect_failure
package 'echo "batchbox 0.1.0"'
run_install
test "$("$dest" --version)" = "batchbox 0.1.0"
BATCHBOX_VERSION=0.2.0
package 'echo "batchbox 0.2.0"'
run_install
test "$("$dest" --version)" = "batchbox 0.2.0"
test "$(ls -A "$BATCHBOX_INSTALL_DIR")" = batchbox
