#!/usr/bin/env zsh
# command-rec zsh plugin
# Source this file in your .zshrc:
#   source /path/to/command-rec.zsh

# Configuration
COMMAND_REC_SOCKET="${COMMAND_REC_SOCKET:-${XDG_CONFIG_HOME:-$HOME/.config}/command-rec/daemon.sock}"
COMMAND_REC_BIN="${COMMAND_REC_BIN:-command-rec}"

# Generate a unique session ID for this shell instance
COMMAND_REC_SESSION_ID="$(uuidgen 2>/dev/null || cat /proc/sys/kernel/random/uuid 2>/dev/null || od -x /dev/urandom | head -1 | awk '{print $2$3"-"$4"-"$5"-"$6"-"$7$8$9}')"
COMMAND_REC_SESSION_ID="${COMMAND_REC_SESSION_ID:l}" # lowercase

# Internal state
typeset -g _command_rec_cmd=""
typeset -g _command_rec_start_time=""

# Send a JSON message to the daemon over the UNIX socket.
# Uses socat if available, falls back to zsh /dev/tcp or built-in redirect.
_command_rec_send() {
    local json="$1"

    # Try socat first (most reliable for UNIX sockets)
    if command -v socat >/dev/null 2>&1; then
        printf '%s\n' "$json" | socat - UNIX-CONNECT:"$COMMAND_REC_SOCKET" >/dev/null 2>&1
        return $?
    fi

    # Fallback: use zsh's built-in socket support via zsocket module
    if zmodload zsh/net/socket 2>/dev/null; then
        local fd
        if zsocket "$COMMAND_REC_SOCKET" 2>/dev/null; then
            fd=$REPLY
            printf '%s\n' "$json" >&"$fd"
            read -r -t 1 -u "$fd" _discard 2>/dev/null
            exec {fd}>&-
            return 0
        fi
        return 1
    fi

    # Last resort: use perl if available
    if command -v perl >/dev/null 2>&1; then
        printf '%s\n' "$json" | perl -e '
            use IO::Socket::UNIX;
            my $sock = IO::Socket::UNIX->new(
                Type => SOCK_STREAM,
                Peer => $ARGV[0],
            ) or exit 1;
            while (<STDIN>) { print $sock $_; }
            $sock->shutdown(1);
            my $resp = <$sock>;
            $sock->close();
        ' "$COMMAND_REC_SOCKET" >/dev/null 2>&1
        return $?
    fi

    return 1
}

# Auto-start the daemon if the socket is not available.
_command_rec_ensure_daemon() {
    if [[ ! -S "$COMMAND_REC_SOCKET" ]]; then
        if command -v "$COMMAND_REC_BIN" >/dev/null 2>&1; then
            "$COMMAND_REC_BIN" start >/dev/null 2>&1
            # Brief wait for socket to appear
            local _i
            for _i in 1 2 3 4 5; do
                [[ -S "$COMMAND_REC_SOCKET" ]] && return 0
                sleep 0.1
            done
        fi
        return 1
    fi
    return 0
}

# Detect the current git repository root, if any.
_command_rec_git_repo() {
    git rev-parse --show-toplevel 2>/dev/null
}

# Get the current timestamp in RFC3339 format.
_command_rec_timestamp() {
    if command -v gdate >/dev/null 2>&1; then
        gdate -u +"%Y-%m-%dT%H:%M:%S.%3NZ"
    elif date -u +"%Y-%m-%dT%H:%M:%S.%3NZ" 2>/dev/null | grep -q 'Z$'; then
        date -u +"%Y-%m-%dT%H:%M:%S.%3NZ"
    else
        date -u +"%Y-%m-%dT%H:%M:%SZ"
    fi
}

# Escape a string for safe inclusion in JSON.
_command_rec_json_escape() {
    local s="$1"
    s="${s//\\/\\\\}"     # backslash
    s="${s//\"/\\\"}"     # double quote
    s="${s//$'\n'/\\n}"   # newline
    s="${s//$'\r'/\\r}"   # carriage return
    s="${s//$'\t'/\\t}"   # tab
    printf '%s' "$s"
}

# preexec hook: called just before a command is executed.
_command_rec_preexec() {
    _command_rec_cmd="$1"
    _command_rec_start_time="$EPOCHREALTIME"
}

# precmd hook: called just before the prompt is displayed (after command completes).
_command_rec_precmd() {
    local exit_code=$?

    # Skip if no command was captured
    [[ -z "$_command_rec_cmd" ]] && return

    local cmd="$_command_rec_cmd"
    _command_rec_cmd=""

    # Skip empty commands and common navigation
    [[ -z "${cmd// /}" ]] && return

    # Run capture in background to avoid blocking the prompt
    {
        _command_rec_ensure_daemon || return

        local cwd="$PWD"
        local repo
        repo="$(_command_rec_git_repo)"
        local timestamp
        timestamp="$(_command_rec_timestamp)"

        local escaped_cmd
        escaped_cmd="$(_command_rec_json_escape "$cmd")"
        local escaped_cwd
        escaped_cwd="$(_command_rec_json_escape "$cwd")"

        local repo_json
        if [[ -n "$repo" ]]; then
            local escaped_repo
            escaped_repo="$(_command_rec_json_escape "$repo")"
            repo_json="\"$escaped_repo\""
        else
            repo_json="null"
        fi

        local json="{\"type\":\"CaptureCommand\",\"command\":\"$escaped_cmd\",\"cwd\":\"$escaped_cwd\",\"repo\":$repo_json,\"timestamp\":\"$timestamp\",\"exit_code\":$exit_code,\"session_id\":\"$COMMAND_REC_SESSION_ID\"}"

        _command_rec_send "$json"
    } &
    disown 2>/dev/null
}

# Register hooks if not already registered.
if [[ -z "${preexec_functions[(r)_command_rec_preexec]}" ]]; then
    preexec_functions+=(_command_rec_preexec)
fi

if [[ -z "${precmd_functions[(r)_command_rec_precmd]}" ]]; then
    precmd_functions+=(_command_rec_precmd)
fi
