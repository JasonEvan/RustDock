#!/bin/sh
# Run on Linux: sh scripts/test-install.sh
set -eu
LC_ALL=C
export LC_ALL
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/rustdock-installer-test.XXXXXXXX")
trap 'rm -rf -- "$tmp"' 0
trap 'exit 1' HUP INT TERM
mkdir -p "$tmp/bin" "$tmp/assets" "$tmp/payload" "$tmp/prefix"
cat > "$tmp/bin/uname" <<'EOF'
#!/bin/sh
case "$1" in -s) printf '%s\n' "${TEST_OS:-Linux}" ;; -m) printf '%s\n' "${TEST_ARCH:-x86_64}" ;; *) exit 1 ;; esac
EOF
chmod +x "$tmp/bin/uname"
PATH=$tmp/bin:$PATH
export PATH
TEST_OS=Linux TEST_ARCH=x86_64
export TEST_OS TEST_ARCH
archive() {
    arch=$1
    tar -czf "$tmp/assets/rustdock-linux-$arch.tar.gz" -C "$tmp/payload" rustdock
    (cd "$tmp/assets" && sha256sum "rustdock-linux-$arch.tar.gz" > SHA256SUMS)
}
binary() {
    printf '#!/bin/sh\nprintf "rustdock %%s\\n" "%s"\n' "$1" > "$tmp/payload/rustdock"
    chmod +x "$tmp/payload/rustdock"
}
run() {
    sh "$root/scripts/install.sh" --assets-dir "$tmp/assets" --prefix "$tmp/prefix" "$@" > "$tmp/out" 2>&1
}
fail() { printf 'FAIL: %s\n' "$*" >&2; cat "$tmp/out" >&2; exit 1; }
expect_failure() { if run "$@"; then fail "unexpected success: $*"; fi; }
expect_success() { if ! run "$@"; then fail "unexpected failure: $*"; fi; }

binary 1.2.3
archive x86_64
expect_success --version v1.2.3
[ "$("$tmp/prefix/bin/rustdock" --version)" = 'rustdock 1.2.3' ] || fail 'initial install'
for v in 1.2.3 v01.2.3 v1.02.3 v1.2.03 v1.2 v1.2.3-rc.1 v1.2.3+meta v1.2.3.4; do
    expect_failure --version "$v"
done
expect_failure --version 'v1.2.3
v1.2.3'
expect_failure --version v1.2.3 --prefix relative
TEST_OS=Darwin; export TEST_OS
expect_failure --version v1.2.3
TEST_OS=Linux TEST_ARCH=i686; export TEST_OS TEST_ARCH
expect_failure --version v1.2.3
TEST_ARCH=aarch64; export TEST_ARCH
binary 1.2.4; archive aarch64
expect_success --version v1.2.4
TEST_ARCH=x86_64; export TEST_ARCH
binary 1.2.5; archive x86_64
expect_success --version v1.2.5
binary 1.2.4; archive x86_64
expect_failure --version v1.2.4
[ "$("$tmp/prefix/bin/rustdock" --version)" = 'rustdock 1.2.5' ] || fail 'denied downgrade changed executable'
expect_success --version v1.2.4 --allow-downgrade
binary 999999999999999999999999999999.0.0; archive x86_64
expect_success --version v999999999999999999999999999999.0.0
binary 999999999999999999999999999998.0.0; archive x86_64
expect_failure --version v999999999999999999999999999998.0.0
# Keep an existing valid installation through all malformed upgrade attempts.
rm -f "$tmp/prefix/bin/rustdock"
binary 1.9.0; archive x86_64
expect_success --version v1.9.0
binary 2.0.0; archive x86_64
: > "$tmp/assets/SHA256SUMS"
expect_failure --version v2.0.0
printf '%064d  other.tar.gz\n' 0 > "$tmp/assets/SHA256SUMS"
expect_failure --version v2.0.0
archive x86_64
cat "$tmp/assets/SHA256SUMS" "$tmp/assets/SHA256SUMS" > "$tmp/assets/duplicate"
mv "$tmp/assets/duplicate" "$tmp/assets/SHA256SUMS"
expect_failure --version v2.0.0
archive x86_64
printf 'corruption' >> "$tmp/assets/rustdock-linux-x86_64.tar.gz"
expect_failure --version v2.0.0
binary 2.0.1; archive x86_64
expect_failure --version v2.0.0
printf 'not executable code\n' > "$tmp/payload/rustdock"; archive x86_64
expect_failure --version v2.0.0
rm -f "$tmp/payload/rustdock"
ln -s /etc/passwd "$tmp/payload/rustdock"
archive x86_64
expect_failure --version v2.0.0
rm -f "$tmp/payload/rustdock"
binary 2.0.0
printf 'extra\n' > "$tmp/payload/extra"
tar -czf "$tmp/assets/rustdock-linux-x86_64.tar.gz" -C "$tmp/payload" rustdock extra
(cd "$tmp/assets" && sha256sum rustdock-linux-x86_64.tar.gz > SHA256SUMS)
expect_failure --version v2.0.0
[ "$("$tmp/prefix/bin/rustdock" --version)" = 'rustdock 1.9.0' ] || fail 'failed verification changed executable'
printf 'not a RustDock executable\n' > "$tmp/prefix/bin/rustdock"
chmod +x "$tmp/prefix/bin/rustdock"
binary 2.0.0; archive x86_64
expect_failure --version v2.0.0

# Simulate release HTTP responses while testing arch/tag URL selection and
# failure propagation in the online installer path.
rm -f "$tmp/prefix/bin/rustdock"
cat > "$tmp/bin/curl" <<'EOF'
#!/bin/sh
set -eu
dest=
url=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --output) dest=$2; shift ;;
        https://*) url=$1 ;;
    esac
    shift
done
case "$url" in
    "https://github.com/$TEST_REPO/releases/download/v2.0.0/rustdock-linux-x86_64.tar.gz"|"https://github.com/$TEST_REPO/releases/download/v2.0.0/SHA256SUMS")
        cp "$TEST_ASSETS/${url##*/}" "$dest" ;;
    *) exit 22 ;;
esac
EOF
chmod +x "$tmp/bin/curl"
TEST_ASSETS=$tmp/assets
export TEST_ASSETS
TEST_REPO=JasonEvan/RustDock sh "$root/scripts/install.sh" --version v2.0.0 --prefix "$tmp/prefix" > "$tmp/out" 2>&1 || fail 'download from default repository'
rm -f "$tmp/prefix/bin/rustdock"
TEST_REPO=test/rustdock
export TEST_REPO
sh "$root/scripts/install.sh" --repo "$TEST_REPO" --version v2.0.0 --prefix "$tmp/prefix" > "$tmp/out" 2>&1 || fail 'download from tagged release'
if sh "$root/scripts/install.sh" --repo "$TEST_REPO" --version v2.0.1 --prefix "$tmp/prefix" > "$tmp/out" 2>&1; then
    fail 'missing download accepted'
fi
[ "$("$tmp/prefix/bin/rustdock" --version)" = 'rustdock 2.0.0' ] || fail 'failed download changed executable'
printf 'Installer tests passed.\n'
