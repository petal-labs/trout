#!/bin/sh
# Install the official Trout release bundle for this host.
set -eu

fail() { printf 'Trout installer: %s\n' "$*" >&2; exit 1; }
download() { curl --proto '=https' --proto-redir '=https' -fsSL --retry 2 "$1" -o "$2"; }

install_trout() {
    case "$(uname -s)/$(uname -m)" in
        Linux/x86_64) target=x86_64-unknown-linux-gnu ;;
        Darwin/arm64) target=aarch64-apple-darwin ;;
        *) fail "Prebuilt releases support Linux x86-64 and Apple Silicon macOS. See https://troutlang.com/docs/install/ for source builds." ;;
    esac

    root="${HOME:?}/.local/share/trout"
    bindir="$HOME/.local/bin"
    releases=https://github.com/petal-labs/trout/releases
    mkdir -p "$root" "$bindir"
    work=$(mktemp -d "$root/.install.XXXXXX")
    trap 'rm -rf "$work"' EXIT
    trap 'exit 1' HUP INT TERM
    download "$releases/latest/download/SHA256SUMS.txt" "$work/sums"
    # Pick exactly one official archive. Fetch it by tag so a concurrent release
    # cannot change the bytes selected by the manifest.
    entry=$(awk -v target="$target" '
        NF == 2 && length($1) == 64 && $1 ~ /^[[:xdigit:]]+$/ &&
        $2 ~ ("^trout-v[0-9]+\\.[0-9]+\\.[0-9]+-" target "\\.tar\\.gz$") { print; count++ }
        END { if (count != 1) exit 1 }
    ' "$work/sums") || fail "Could not find a unique $target archive in the release checksums."
    # Both fields already matched the restricted patterns above.
    set -- $entry
    archive=$2
    stem=${archive%.tar.gz}
    version=${stem%-"$target"}
    version=${version#trout-}
    download "$releases/download/$version/$archive" "$work/$archive"
    printf '%s  %s\n' "$1" "$archive" > "$work/check"
    if command -v sha256sum >/dev/null 2>&1; then
        (cd "$work" && sha256sum -c check)
    else
        (cd "$work" && shasum -a 256 -c check)
    fi
    tar -xzf "$work/$archive" -C "$work"
    test -s "$work/$stem/lib/libtrout_rt.a" && test -s "$work/$stem/share/trout/std/str.tr" ||
        fail "Release bundle is incomplete."
    "$work/$stem/bin/trout" --version

    mkdir "$root/.install-lock" 2>/dev/null || fail "Another install is in progress (lock at $root/.install-lock)."
    trap 'rmdir "$root/.install-lock"; rm -rf "$work"' EXIT
    link="$bindir/trout"
    if [ -L "$link" ]; then
        case "$(readlink "$link")" in "$root"/trout-v*/bin/trout) ;; *) fail "$link already belongs to another installation." ;; esac
    elif [ -e "$link" ]; then
        fail "$link already belongs to another installation."
    fi
    if [ ! -d "$root/$stem" ]; then
        mv "$work/$stem" "$root/$stem"
    fi
    "$root/$stem/bin/trout" --version >/dev/null
    ln -s "$root/$stem/bin/trout" "$work/trout"
    mv -f "$work/trout" "$link"
    printf 'Installed Trout %s in %s\n' "$version" "$root/$stem"
    case ":${PATH:-}:" in
        *":$bindir:"*) ;;
        *) printf '%s\n' 'Add this line to your shell profile and run it in this terminal:' '  export PATH="$HOME/.local/bin:$PATH"' ;;
    esac
    printf '%s\n' 'Run trout doctor to check your setup.'
}

# Keep execution at the end so an interrupted piped download cannot install half a script.
install_trout "$@"
