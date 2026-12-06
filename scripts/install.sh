#!/bin/sh
# Install only the RustDock CLI; Docker, Caddy and services are not managed here.
set -eu
LC_ALL=C
export LC_ALL

usage() {
    cat <<'EOF'
Usage: sh install.sh --version vX.Y.Z [--repo OWNER/REPO] [--prefix PATH] [--allow-downgrade] [--assets-dir PATH]

Install the Linux RustDock CLI from a GitHub release or a local assets directory.
The default GitHub repository is JasonEvan/RustDock.
The prefix must be absolute (default: /usr/local); the executable goes in PREFIX/bin.
This installer does not install or start Docker, Caddy, or any daemon/service.
EOF
}
die() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }
valid_version() {
    case "$1" in *'
'*) return 1 ;; esac
    printf '%s\n' "$1" | grep -Eq '^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'
}
# Prefixing components forces awk to compare strings, not floating-point numbers.
version_less() {
    awk -v a="${1#v}" -v b="${2#v}" 'BEGIN {
        split(a, x, "."); split(b, y, ".");
        for (i = 1; i <= 3; i++) {
            if (length(x[i]) != length(y[i])) exit !(length(x[i]) < length(y[i]));
            if ("x" x[i] != "x" y[i]) exit !("x" x[i] < "x" y[i]);
        }
        exit 1
    }'
}

version=
repo=JasonEvan/RustDock
prefix=/usr/local
assets_dir=
allow_downgrade=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --version|--repo|--prefix|--assets-dir)
            option=$1
            [ "$#" -ge 2 ] || die "$option requires a value"
            case "$option" in
                --version) version=$2 ;;
                --repo) repo=$2 ;;
                --prefix) prefix=$2 ;;
                --assets-dir) assets_dir=$2; [ -n "$assets_dir" ] || die "--assets-dir requires a non-empty path" ;;
            esac
            shift 2 ;;
        --allow-downgrade) allow_downgrade=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) die "unknown option: $1" ;;
    esac
done
valid_version "$version" || die "--version must be a stable tag in the form vX.Y.Z (no leading zeroes)"
case "$prefix" in /*) ;; *) die "--prefix must be an absolute path" ;; esac
case "$prefix" in *'
'*) die "--prefix must not contain a newline" ;; esac
[ "$(uname -s)" = Linux ] || die "only Linux is supported"
case "$(uname -m)" in
    x86_64) arch=x86_64 ;;
    aarch64) arch=aarch64 ;;
    *) die "unsupported Linux architecture: $(uname -m)" ;;
esac
archive=rustdock-linux-$arch.tar.gz
bindir=${prefix%/}/bin
destination=$bindir/rustdock

if [ -e "$destination" ] || [ -L "$destination" ]; then
    [ ! -L "$destination" ] || die "refusing to replace symbolic link $destination"
    [ -f "$destination" ] && [ -x "$destination" ] || die "existing $destination is not an executable regular file"
    old_output=$("$destination" --version) || die "cannot determine installed RustDock version at $destination"
    case "$old_output" in 'rustdock '*) old_version=v${old_output#rustdock } ;; *) die "unexpected installed RustDock version: $old_output" ;; esac
    valid_version "$old_version" || die "invalid installed RustDock version: $old_output"
    if version_less "$version" "$old_version" && [ "$allow_downgrade" -ne 1 ]; then
        die "refusing downgrade from $old_version to $version (use --allow-downgrade)"
    fi
    printf 'Installed version: %s\n' "$old_version"
else
    printf 'Installed version: none\n'
fi
printf 'Requested version: %s\n' "$version"

if [ -z "$assets_dir" ]; then
    case "$repo" in *'
'*) die "invalid --repo: expected OWNER/REPO" ;; esac
    printf '%s\n' "$repo" | grep -Eq '^[A-Za-z0-9][A-Za-z0-9-]*/[A-Za-z0-9_.-]+$' || die "invalid --repo: expected OWNER/REPO"
    case "${repo#*/}" in .|..) die "invalid --repo: expected OWNER/REPO" ;; esac
    command -v curl >/dev/null 2>&1 || die "curl is required for downloads"
fi
for cmd in tar gzip sha256sum awk grep mktemp; do
    command -v "$cmd" >/dev/null 2>&1 || die "$cmd is required"
done
work=$(mktemp -d "${TMPDIR:-/tmp}/rustdock-install.XXXXXXXX") || die "cannot create temporary directory"
staged=
use_sudo=0
cleanup() {
    if [ -n "$staged" ]; then
        if [ "$use_sudo" -eq 1 ]; then sudo rm -f -- "$staged" || :; else rm -f -- "$staged" || :; fi
    fi
    rm -rf -- "$work"
}
trap cleanup 0
trap 'exit 1' HUP INT TERM
if [ -n "$assets_dir" ]; then
    cp -- "$assets_dir/$archive" "$work/$archive" || die "cannot read $archive from $assets_dir"
    cp -- "$assets_dir/SHA256SUMS" "$work/SHA256SUMS" || die "cannot read SHA256SUMS from $assets_dir"
else
    base=https://github.com/$repo/releases/download/$version
    curl -q --fail --location --silent --show-error --proto '=https' --proto-redir '=https' --connect-timeout 15 --max-time 300 --output "$work/$archive" "$base/$archive" || die "failed to download $archive"
    curl -q --fail --location --silent --show-error --proto '=https' --proto-redir '=https' --connect-timeout 15 --max-time 300 --output "$work/SHA256SUMS" "$base/SHA256SUMS" || die "failed to download SHA256SUMS"
fi
# Match only the expected literal filename and reconstruct the check line ourselves.
checksum=$(awk -v name="$archive" '
    length($0) == 66 + length(name) && substr($0, 65, 2) == "  " && substr($0, 67) == name {
        hash = substr($0, 1, 64)
        if (hash !~ /[^0-9a-fA-F]/) { print hash; count++ }
    }
    END { if (count != 1) exit 1 }
' "$work/SHA256SUMS") || die "SHA256SUMS must contain exactly one valid entry for $archive"
(cd "$work" && printf '%s  %s\n' "$checksum" "$archive" | sha256sum -c -) || die "checksum verification failed for $archive"
# Never extract archive paths onto the filesystem. Require one regular member.
tar -tzf "$work/$archive" > "$work/members" || die "invalid archive"
[ "$(wc -l < "$work/members" | tr -d ' ')" = 1 ] && [ "$(cat "$work/members")" = rustdock ] || die "archive must contain exactly one member named rustdock"
tar -tvzf "$work/$archive" > "$work/details" || die "cannot inspect archive"
[ "$(cut -c 1 "$work/details")" = - ] || die "archive member rustdock must be a regular file"
tar -xOzf "$work/$archive" rustdock > "$work/rustdock" || die "cannot extract rustdock"
chmod 755 "$work/rustdock"
new_output=$("$work/rustdock" --version) || die "downloaded rustdock cannot run"
[ "$new_output" = "rustdock ${version#v}" ] || die "downloaded rustdock version does not match $version: $new_output"

# Elevation is limited to destination operations, and the replacement is a rename.
if [ ! -d "$bindir" ] || [ ! -w "$bindir" ]; then
    if [ ! -d "$bindir" ] && mkdir -p -- "$bindir" 2>/dev/null; then :
    elif [ -d "$bindir" ] && [ -w "$bindir" ]; then :
    else
        command -v sudo >/dev/null 2>&1 || die "cannot write $bindir; sudo is required"
        use_sudo=1
        sudo mkdir -p -- "$bindir" || die "cannot create $bindir"
    fi
fi
if [ "$use_sudo" -eq 1 ]; then
    staged=$(sudo mktemp "$bindir/.rustdock.XXXXXXXX") || die "cannot stage executable in $bindir"
    sudo install -m 755 -- "$work/rustdock" "$staged" || die "cannot stage executable"
    sudo mv -fT -- "$staged" "$destination" || die "cannot replace $destination"
else
    staged=$(mktemp "$bindir/.rustdock.XXXXXXXX") || die "cannot stage executable in $bindir"
    install -m 755 -- "$work/rustdock" "$staged" || die "cannot stage executable"
    mv -fT -- "$staged" "$destination" || die "cannot replace $destination"
fi
staged=
printf 'Installed RustDock %s at %s\n' "$version" "$destination"
case ":${PATH:-}:" in *":$bindir:"*) ;; *) printf 'Add %s to PATH to run rustdock by name.\n' "$bindir" ;; esac
