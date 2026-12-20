#!/bin/sh
# Installs music-cat for the current user, in ~/.local. No root needed.
#   curl -fsSL https://github.com/AttilioGreco/music-cat/releases/latest/download/install.sh | sh
# MCAT_VERSION=v0.1.0 picks a version; `sh install.sh --uninstall` removes the programs.
# Settings, library and music are never removed.
set -eu

# Everything is in a function: a download cut short must not run half a script.
main() {
	prefix="$HOME/.local"
	bin="$prefix/bin"
	desktop="$prefix/share/applications/mcat-gui.desktop"
	icon="$prefix/share/icons/hicolor/256x256/apps/mcat-gui.png"

	if [ "${1:-}" = "--uninstall" ]; then
		[ ! -x "$bin/mcatd" ] || "$bin/mcatd" service uninstall
		rm -f "$bin/mcatd" "$bin/mcat" "$bin/mcat-gui" "$desktop" "$icon"
		echo "music-cat was removed. Your settings and music are untouched."
		return
	fi

	[ "$(uname -s)" = Linux ] || fail "this script is for Linux: see https://music-cat.crazylinux.it"
	case "$(uname -m)" in
	x86_64) arch=x86_64 ;;
	aarch64 | arm64) arch=aarch64 ;;
	*) fail "there is no package for $(uname -m)" ;;
	esac
	for tool in curl tar sha256sum install; do
		command -v "$tool" >/dev/null || fail "$tool is required"
	done

	releases="https://github.com/AttilioGreco/music-cat/releases"
	if [ -n "${MCAT_VERSION:-}" ]; then
		url="$releases/download/$MCAT_VERSION"
	else
		url="$releases/latest/download"
	fi
	file="music-cat-linux-$arch.tar.gz"
	work=$(mktemp -d)
	trap 'rm -rf "$work"' EXIT
	echo "Downloading $file"
	curl -fsSL -o "$work/$file" "$url/$file"
	curl -fsSL -o "$work/SHA256SUMS" "$url/SHA256SUMS"
	(cd "$work" && grep " $file\$" SHA256SUMS | sha256sum -c - >/dev/null) ||
		fail "the download is damaged, nothing was installed"
	tar -xzf "$work/$file" -C "$work"

	# install replaces the files: it works while the old programs are running.
	mkdir -p "$bin" "$(dirname "$desktop")" "$(dirname "$icon")"
	install -m755 "$work/music-cat/mcatd" "$work/music-cat/mcat" "$work/music-cat/mcat-gui" "$bin/"
	sed "s|^Exec=.*|Exec=\"$bin/mcat-gui\"|" "$work/music-cat/mcat-gui.desktop" >"$desktop"
	install -m644 "$work/music-cat/mcat-gui.png" "$icon"

	"$bin/mcatd" service stop >/dev/null 2>&1 || true
	"$bin/mcatd" service install ||
		echo "The daemon could not be registered to start at login. Run mcatd by hand."
	echo
	"$bin/mcat" --version
	echo "Open music-cat from the applications menu, or run $bin/mcat-gui"
	case ":$PATH:" in
	*":$bin:"*) ;;
	*) echo "$bin is not in your PATH." ;;
	esac
}

fail() {
	echo "music-cat: $*" >&2
	exit 1
}

main "$@"
