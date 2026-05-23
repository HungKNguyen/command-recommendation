#!/usr/bin/env bash
# install.sh — install, uninstall, or purge command-rec
# Usage:
#   ./install.sh                        # auto-detect shell, interactive build prompt
#   ./install.sh --shell zsh|bash|fish  # specify shell
#   ./install.sh --uninstall            # remove binary, plugin copy, rc line
#   ./install.sh --purge                # uninstall + delete all data/config

set -euo pipefail

# ── Paths ────────────────────────────────────────────────────────────────────
BINARY_DEST="/usr/local/bin/command-rec"
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/command-rec"
PLUGIN_DIR="$CONFIG_DIR"
RC_MARKER="# command-rec plugin (managed by install.sh)"

# ── Colours (fall back gracefully if not a tty) ───────────────────────────────
if [[ -t 1 ]]; then
    RED='\033[0;31m'; YELLOW='\033[0;33m'; GREEN='\033[0;32m'
    BOLD='\033[1m'; RESET='\033[0m'
else
    RED=''; YELLOW=''; GREEN=''; BOLD=''; RESET=''
fi

info()    { printf "  ${GREEN}✓${RESET} %s\n" "$*"; }
warn()    { printf "  ${YELLOW}!${RESET} %s\n" "$*"; }
error()   { printf "  ${RED}✗${RESET} %s\n" "$*" >&2; }
header()  { printf "\n${BOLD}%s${RESET}\n" "$*"; }
skip()    { printf "  ${BOLD}–${RESET} %s\n" "$*"; }

# ── Argument parsing ──────────────────────────────────────────────────────────
SHELL_OVERRIDE=""
MODE="install"
while [[ $# -gt 0 ]]; do
    case "$1" in
        --shell)     SHELL_OVERRIDE="${2:-}"; shift 2 ;;
        --uninstall) MODE="uninstall" ;;
        --purge)     MODE="purge" ;;
        -h|--help)
            echo "Usage: $0 [--shell zsh|bash|fish] [--uninstall] [--purge]"
            exit 0 ;;
        *) error "Unknown option: $1"; exit 1 ;;
    esac
done

# ── Shell detection ───────────────────────────────────────────────────────────
detect_shell() {
    local shell_name
    if [[ -n "$SHELL_OVERRIDE" ]]; then
        shell_name="$SHELL_OVERRIDE"
    else
        shell_name="$(basename "${SHELL:-}")"
    fi

    case "$shell_name" in
        zsh)  echo "zsh" ;;
        bash) echo "bash" ;;
        fish) echo "fish" ;;
        *)
            echo ""
            printf "  Could not auto-detect your shell. Please choose:\n"
            printf "  1) zsh\n  2) bash\n  3) fish\n"
            read -rp "  Enter 1/2/3: " choice
            case "$choice" in
                1) echo "zsh" ;;
                2) echo "bash" ;;
                3) echo "fish" ;;
                *) error "Invalid choice."; exit 1 ;;
            esac ;;
    esac
}

# ── RC file location for each shell ──────────────────────────────────────────
rc_file_for() {
    case "$1" in
        zsh)
            echo "${ZDOTDIR:-$HOME}/.zshrc" ;;
        bash)
            # On macOS ~/.bash_profile is typically used; on Linux ~/.bashrc
            if [[ "$(uname)" == "Darwin" ]] && [[ -f "$HOME/.bash_profile" ]]; then
                echo "$HOME/.bash_profile"
            else
                echo "$HOME/.bashrc"
            fi ;;
        fish)
            echo "${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish" ;;
    esac
}

# ── Append source line (idempotent) ──────────────────────────────────────────
add_source_line() {
    local rc="$1"
    local plugin_path="$2"
    local shell="$3"

    if grep -qF "$RC_MARKER" "$rc" 2>/dev/null; then
        skip "rc file already configured ($rc)"
        return
    fi

    mkdir -p "$(dirname "$rc")"
    touch "$rc"

    if [[ "$shell" == "fish" ]]; then
        printf '\n%s\nsource %s\n' "$RC_MARKER" "$plugin_path" >> "$rc"
    else
        printf '\n%s\nsource %s\n' "$RC_MARKER" "$plugin_path" >> "$rc"
    fi
    info "Added source line to $rc"
}

# ── Remove source block (uninstall) ──────────────────────────────────────────
remove_source_line() {
    local rc="$1"
    if [[ ! -f "$rc" ]]; then return; fi

    if ! grep -qF "$RC_MARKER" "$rc"; then
        skip "No managed block found in $rc"
        return
    fi

    # Remove the marker line and the source line immediately following it
    local tmp
    tmp="$(mktemp)"
    awk -v marker="$RC_MARKER" '
        $0 == marker { skip=2; next }
        skip > 0     { skip--; next }
        { print }
    ' "$rc" > "$tmp"
    mv "$tmp" "$rc"
    info "Removed source block from $rc"
}

# ── Build ─────────────────────────────────────────────────────────────────────
build_binary() {
    if ! command -v cargo &>/dev/null; then
        error "cargo not found — install Rust from https://rustup.rs/"
        exit 1
    fi

    header "Build"

    local features=""
    printf "  Include neural embeddings (semantic search, ~91MB model download on first run)? [y/N] "
    read -r embed_choice
    if [[ "$embed_choice" =~ ^[Yy]$ ]]; then
        features="neural-embeddings"
        if [[ "$(uname)" == "Darwin" ]]; then
            features="neural-embeddings,accelerate"
            info "macOS detected — adding 'accelerate' feature for faster inference"
        fi
    fi

    local cargo_args=(build --release)
    if [[ -n "$features" ]]; then
        cargo_args+=(--features "$features")
    fi

    info "Running: cargo ${cargo_args[*]}"
    (cd "$(dirname "$0")" && cargo "${cargo_args[@]}")
    info "Build complete"
}

# ── Install ───────────────────────────────────────────────────────────────────
do_install() {
    local target_shell
    target_shell="$(detect_shell)"
    local rc_file
    rc_file="$(rc_file_for "$target_shell")"

    header "Install"

    build_binary

    # Binary
    local binary_src
    binary_src="$(dirname "$0")/target/release/command-rec"
    if [[ ! -f "$binary_src" ]]; then
        error "Binary not found at $binary_src — build may have failed"
        exit 1
    fi

    if [[ -f "$BINARY_DEST" ]] && cmp -s "$binary_src" "$BINARY_DEST"; then
        skip "Binary already up to date at $BINARY_DEST"
    else
        info "Installing binary to $BINARY_DEST (requires sudo)"
        sudo cp "$binary_src" "$BINARY_DEST"
        sudo chmod 755 "$BINARY_DEST"
        info "Binary installed"
    fi

    # Plugin
    local plugin_src
    plugin_src="$(dirname "$0")/plugins/command-rec.${target_shell}"
    local plugin_dest="$PLUGIN_DIR/plugin.${target_shell}"

    mkdir -p "$PLUGIN_DIR"
    if [[ -f "$plugin_dest" ]] && cmp -s "$plugin_src" "$plugin_dest"; then
        skip "Plugin already up to date at $plugin_dest"
    else
        cp "$plugin_src" "$plugin_dest"
        info "Plugin installed to $plugin_dest"
    fi

    # RC file
    add_source_line "$rc_file" "$plugin_dest" "$target_shell"

    # socat check
    header "Dependencies"
    if command -v socat &>/dev/null; then
        info "socat found"
    else
        warn "socat not found — plugin will fall back to perl for IPC (slower)"
        if [[ "$(uname)" == "Darwin" ]]; then
            warn "Install with: brew install socat"
        else
            warn "Install with: sudo apt install socat  (or your distro's equivalent)"
        fi
    fi

    # Start daemon
    header "Starting daemon"
    if "$BINARY_DEST" status &>/dev/null; then
        skip "Daemon already running"
    else
        "$BINARY_DEST" start
        info "Daemon started"
    fi

    # Summary
    header "Done"
    printf "\n"
    printf "  Binary:  %s\n" "$BINARY_DEST"
    printf "  Plugin:  %s\n" "$plugin_dest"
    printf "  RC file: %s\n" "$rc_file"
    printf "\n"
    printf "  Open a new shell session and run:\n"
    printf "    %bcommand-rec status%b\n" "$BOLD" "$RESET"
    printf "\n"
    printf "  To uninstall:  %b./install.sh --uninstall%b\n" "$BOLD" "$RESET"
    printf "  To wipe data:  %b./install.sh --purge%b\n" "$BOLD" "$RESET"
}

# ── Uninstall ─────────────────────────────────────────────────────────────────
do_uninstall() {
    local target_shell
    target_shell="$(detect_shell)"
    local rc_file
    rc_file="$(rc_file_for "$target_shell")"

    header "Uninstall"

    # Stop daemon
    if command -v command-rec &>/dev/null && command-rec status &>/dev/null 2>&1; then
        command-rec stop && info "Daemon stopped" || warn "Could not stop daemon"
    elif [[ -f "$BINARY_DEST" ]] && "$BINARY_DEST" status &>/dev/null 2>&1; then
        "$BINARY_DEST" stop && info "Daemon stopped" || warn "Could not stop daemon"
    else
        skip "Daemon not running"
    fi

    # Binary
    if [[ -f "$BINARY_DEST" ]]; then
        sudo rm "$BINARY_DEST"
        info "Removed $BINARY_DEST"
    else
        skip "Binary not found at $BINARY_DEST"
    fi

    # Plugin copy
    local plugin_dest="$PLUGIN_DIR/plugin.${target_shell}"
    if [[ -f "$plugin_dest" ]]; then
        rm "$plugin_dest"
        info "Removed plugin $plugin_dest"
    else
        skip "Plugin copy not found at $plugin_dest"
    fi

    # RC line
    remove_source_line "$rc_file"

    printf "\n"
    warn "The following were NOT removed (run ${BOLD}--purge${RESET} to delete everything):"
    printf "  %s/history.db\n" "$CONFIG_DIR"
    printf "  %s/config.toml\n" "$CONFIG_DIR"
    info "Uninstall complete"
}

# ── Purge ─────────────────────────────────────────────────────────────────────
do_purge() {
    do_uninstall

    header "Purge"

    if [[ ! -d "$CONFIG_DIR" ]]; then
        skip "Config directory already gone ($CONFIG_DIR)"
        return
    fi

    printf "\n"
    warn "This will permanently delete all command history and configuration:"
    printf "  %s\n" "$CONFIG_DIR"
    printf "\n"
    read -rp "  Type 'yes' to confirm: " confirm
    if [[ "$confirm" != "yes" ]]; then
        skip "Purge cancelled"
        return
    fi

    rm -rf "$CONFIG_DIR"
    info "Removed $CONFIG_DIR"
    info "Purge complete"
}

# ── Main ──────────────────────────────────────────────────────────────────────
case "$MODE" in
    install)   do_install ;;
    uninstall) do_uninstall ;;
    purge)     do_purge ;;
esac
