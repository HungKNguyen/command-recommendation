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

# Read a boolean config value from config.toml (default: true).
_command_rec_load_bool() {
    local key="$1" default_val="$2"
    local config_file="${XDG_CONFIG_HOME:-$HOME/.config}/command-rec/config.toml"
    if [[ -f "$config_file" ]]; then
        local val
        val="$(grep -E "^\s*${key}\s*=" "$config_file" 2>/dev/null | head -1 | sed 's/.*=\s*//' | tr -d ' ')"
        [[ "$val" == "false" ]] && { printf 'false'; return; }
        [[ "$val" == "true" ]] && { printf 'true'; return; }
    fi
    printf '%s' "$default_val"
}

# Load feature toggles
typeset -g COMMAND_REC_ENABLE_OVERLAY
COMMAND_REC_ENABLE_OVERLAY="$(_command_rec_load_bool enable_overlay true)"
typeset -g COMMAND_REC_ENABLE_PREDICTIONS
COMMAND_REC_ENABLE_PREDICTIONS="$(_command_rec_load_bool enable_predictions true)"
typeset -g COMMAND_REC_ENABLE_GHOST_TEXT
COMMAND_REC_ENABLE_GHOST_TEXT="$(_command_rec_load_bool enable_ghost_text true)"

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
    else
        local ts
        ts="$(date -u +"%Y-%m-%dT%H:%M:%S.%3NZ" 2>/dev/null)"
        if [[ "$ts" == *N* ]]; then
            date -u +"%Y-%m-%dT%H:%M:%SZ"
        else
            printf '%s' "$ts"
        fi
    fi
}

# Escape a string for safe inclusion in JSON.
_command_rec_json_escape() {
    local s="$1"
    # Strip raw control characters (U+0000–U+001F except the ones we handle below).
    s="${s//[[:cntrl:]]/}"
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

    # Honor explicit opt-out: when a `command-rec` invocation passes --no-capture,
    # drop it so self-referential operations (e.g., `command-rec delete`) don't
    # re-pollute history right after cleaning it up.
    if [[ "$cmd" == command-rec* && "$cmd" == *--no-capture* ]]; then
        return
    fi

    [[ -S "$COMMAND_REC_SOCKET" ]] || return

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

    # Track for Markov context in subsequent overlay / ghost-text queries.
    _command_rec_last_cmd="$cmd"

    # Fetch predictions for the next command (synchronous, < 10ms)
    [[ "$COMMAND_REC_ENABLE_PREDICTIONS" == "true" ]] && _command_rec_fetch_predictions "$cmd"
}

# Register hooks if not already registered.
if [[ -z "${preexec_functions[(r)_command_rec_preexec]}" ]]; then
    preexec_functions+=(_command_rec_preexec)
fi

if [[ -z "${precmd_functions[(r)_command_rec_precmd]}" ]]; then
    precmd_functions+=(_command_rec_precmd)
fi

# ---------------------------------------------------------------------------
# Search overlay: interactive fuzzy search of command history (default Ctrl-G)
# ---------------------------------------------------------------------------

# Send a query to daemon and return the response (synchronous, bidirectional).
_command_rec_query() {
    local json="$1"

    if command -v socat >/dev/null 2>&1; then
        printf '%s\n' "$json" | socat -t 2 - UNIX-CONNECT:"$COMMAND_REC_SOCKET" 2>/dev/null
        return $?
    fi

    if zmodload zsh/net/socket 2>/dev/null; then
        local fd
        if zsocket "$COMMAND_REC_SOCKET" 2>/dev/null; then
            fd=$REPLY
            printf '%s\n' "$json" >&"$fd"
            local response=""
            read -r -t 2 -u "$fd" response 2>/dev/null
            exec {fd}>&-
            printf '%s' "$response"
            return 0
        fi
        return 1
    fi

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
            print $resp;
            $sock->close();
        ' "$COMMAND_REC_SOCKET" 2>/dev/null
        return $?
    fi

    return 1
}

# Parse SearchResponse JSON into tab-separated lines:
#   command<TAB>score<TAB>repo<TAB>relative_time
_command_rec_parse_search_response() {
    local response="$1"

    if command -v perl >/dev/null 2>&1; then
        perl -e '
            use JSON::PP;
            use Time::Piece;
            eval {
                my $data = decode_json($ARGV[0]);
                return unless ($data->{type} // "") eq "SearchResponse";
                my $now = time();
                for my $rec (@{$data->{recommendations} // []}) {
                    my $cmd = $rec->{command} // "";
                    my $score = sprintf("%.1f", $rec->{score} // 0);
                    my $repo = $rec->{repo} // "";
                    my $ts = $rec->{timestamp} // "";
                    my $rel = "";
                    if ($ts) {
                        eval {
                            $ts =~ s/\.\d+//;
                            $ts =~ s/Z$//;
                            $ts =~ s/[+-]\d{2}:\d{2}$//;
                            my $dt = Time::Piece->strptime($ts, "%Y-%m-%dT%H:%M:%S");
                            my $secs = $now - $dt->epoch;
                            if ($secs < 60) { $rel = "just now"; }
                            elsif ($secs < 3600) { $rel = int($secs / 60) . "m ago"; }
                            elsif ($secs < 86400) { $rel = int($secs / 3600) . "h ago"; }
                            else { $rel = int($secs / 86400) . "d ago"; }
                        };
                    }
                    print "$cmd\t$score\t$repo\t$rel\n";
                }
            };
        ' "$response" 2>/dev/null
        return $?
    fi

    return 1
}

# Internal arrays populated by _command_rec_overlay_fetch.
typeset -ga _crec_cmds _crec_scores _crec_repos _crec_times

# Fetch search results from the daemon into the _crec_* arrays.
_command_rec_overlay_fetch() {
    local q="$1"
    _crec_cmds=()
    _crec_scores=()
    _crec_repos=()
    _crec_times=()

    local cwd="$PWD"
    local repo
    repo="$(_command_rec_git_repo)"

    local escaped_q escaped_cwd repo_json
    escaped_q="$(_command_rec_json_escape "$q")"
    escaped_cwd="$(_command_rec_json_escape "$cwd")"
    if [[ -n "$repo" ]]; then
        local escaped_repo
        escaped_repo="$(_command_rec_json_escape "$repo")"
        repo_json="\"$escaped_repo\""
    else
        repo_json="null"
    fi

    local prev_json="null"
    if [[ -n "$_command_rec_last_cmd" ]]; then
        local escaped_prev
        escaped_prev="$(_command_rec_json_escape "$_command_rec_last_cmd")"
        prev_json="\"$escaped_prev\""
    fi

    local request="{\"type\":\"SearchRequest\",\"query\":\"$escaped_q\",\"repo\":$repo_json,\"cwd\":\"$escaped_cwd\",\"previous_command\":$prev_json,\"limit\":20}"

    local response
    response="$(_command_rec_query "$request")"
    [[ -z "$response" ]] && return

    local parsed
    parsed="$(_command_rec_parse_search_response "$response")"
    [[ -z "$parsed" ]] && return

    local line
    while IFS= read -r line; do
        [[ -z "$line" ]] && continue
        # Split on tab (zsh parameter expansion flag)
        # shellcheck disable=SC2296
        local -a parts=("${(@s/	/)line}")
        _crec_cmds+=("${parts[1]}")
        _crec_scores+=("${parts[2]}")
        _crec_repos+=("${parts[3]}")
        _crec_times+=("${parts[4]}")
    done <<< "$parsed"
}

# Render the overlay to the alternate screen buffer.
_command_rec_overlay_render() {
    local query="$1"
    local selected="$2"
    local term_lines="${LINES:-24}"
    local term_cols="${COLUMNS:-80}"

    local current_repo
    current_repo="$(_command_rec_git_repo)"

    # Clear screen, cursor to top
    printf '\e[2J\e[H' >/dev/tty

    # Header
    printf '\e[1;36m command-rec \e[0;2m  Type to search | \xe2\x86\x91\xe2\x86\x93 navigate | Enter select | Esc cancel\e[0m\n' >/dev/tty
    printf '\e[36m> \e[0m%s\e[K\n' "$query" >/dev/tty

    # Divider
    local i
    printf '\e[2m' >/dev/tty
    for (( i = 0; i < term_cols; i++ )); do
        printf '\xe2\x94\x80' >/dev/tty
    done
    printf '\e[0m\n' >/dev/tty

    if (( ${#_crec_cmds[@]} == 0 )); then
        printf '\e[2m  No results\e[0m\n' >/dev/tty
        return
    fi

    local max_display=$((term_lines - 6))
    (( max_display < 3 )) && max_display=3

    local idx
    for (( idx = 1; idx <= ${#_crec_cmds[@]} && idx <= max_display; idx++ )); do
        local cmd="${_crec_cmds[$idx]}"
        local repo="${_crec_repos[$idx]}"
        local ts="${_crec_times[$idx]}"

        # Build metadata suffix
        local meta=""
        if [[ -n "$repo" && "$repo" != "$current_repo" ]]; then
            local repo_name="${repo##*/}"
            meta+=" \e[33m[$repo_name]\e[0m"
        fi
        if [[ -n "$ts" ]]; then
            meta+=" \e[2m$ts\e[0m"
        fi

        # Truncate command if too long
        local max_cmd_len=$((term_cols - 30))
        (( max_cmd_len < 20 )) && max_cmd_len=20
        if (( ${#cmd} > max_cmd_len )); then
            cmd="${cmd:0:$((max_cmd_len - 3))}..."
        fi

        if (( idx - 1 == selected )); then
            printf '\e[7m  %s  \e[0m%b\n' "$cmd" "$meta" >/dev/tty
        else
            printf '  %s  %b\n' "$cmd" "$meta" >/dev/tty
        fi
    done

    # Footer
    printf '\n\e[2m  %d result(s)\e[0m\n' "${#_crec_cmds[@]}" >/dev/tty
}

# The ZLE widget that opens the search overlay.
_command_rec_overlay_widget() {
    [[ -S "$COMMAND_REC_SOCKET" ]] || { zle reset-prompt; return; }

    local query=""
    local selected=0
    local result_cmd=""

    # Save terminal state
    local saved_stty
    saved_stty="$(stty -g 2>/dev/null)"

    # Switch to alternate screen, hide cursor
    printf '\e[?1049h\e[?25l' >/dev/tty

    # Initial fetch: empty query returns recent commands, ranked by scoring engine
    _command_rec_overlay_fetch ""
    _command_rec_overlay_render "$query" "$selected"

    # Input loop
    while true; do
        local char=""
        read -r -k 1 char 2>/dev/null </dev/tty

        case "$char" in
            $'\e')
                # Escape or start of escape sequence
                local char2=""
                read -r -k 1 -t 0.05 char2 2>/dev/null </dev/tty
                if [[ -z "$char2" ]]; then
                    # Plain Escape - cancel
                    break
                elif [[ "$char2" == "[" ]]; then
                    local char3=""
                    read -r -k 1 -t 0.05 char3 2>/dev/null </dev/tty
                    case "$char3" in
                        A) (( selected > 0 )) && (( selected-- )) ;;
                        B) (( selected < ${#_crec_cmds[@]} - 1 )) && (( selected++ )) ;;
                    esac
                fi
                ;;
            $'\n'|$'\r')
                if (( ${#_crec_cmds[@]} > 0 && selected < ${#_crec_cmds[@]} )); then
                    result_cmd="${_crec_cmds[$((selected + 1))]}"
                fi
                break
                ;;
            $'\x7f'|$'\b')
                if [[ -n "$query" ]]; then
                    query="${query%?}"
                    selected=0
                    _command_rec_overlay_fetch "$query"
                fi
                ;;
            $'\x03')
                break
                ;;
            $'\x18')
                # Ctrl-X: delete the selected entry from history and refresh.
                if (( ${#_crec_cmds[@]} > 0 && selected < ${#_crec_cmds[@]} )); then
                    local _crec_doomed="${_crec_cmds[$((selected + 1))]}"
                    if [[ -n "$_crec_doomed" ]]; then
                        "$COMMAND_REC_BIN" delete --no-capture "$_crec_doomed" >/dev/null 2>&1
                        _command_rec_overlay_fetch "$query"
                        (( selected >= ${#_crec_cmds[@]} )) && selected=$(( ${#_crec_cmds[@]} - 1 ))
                        (( selected < 0 )) && selected=0
                    fi
                fi
                ;;
            [[:print:]]|' ')
                query+="$char"
                selected=0
                _command_rec_overlay_fetch "$query"
                ;;
        esac

        _command_rec_overlay_render "$query" "$selected"
    done

    # Restore: show cursor, leave alternate screen
    printf '\e[?25h\e[?1049l' >/dev/tty

    # Restore stty if it was changed
    [[ -n "$saved_stty" ]] && stty "$saved_stty" 2>/dev/null

    # Insert selected command into the prompt (ZLE variables)
    if [[ -n "$result_cmd" ]]; then
        # shellcheck disable=SC2034
        LBUFFER="$result_cmd"
        # shellcheck disable=SC2034
        RBUFFER=""
    fi

    zle reset-prompt
}

# Register the ZLE widget
zle -N _command_rec_overlay_widget

# Convert a keybinding string like "ctrl-g" to a zsh key sequence like "^G".
_command_rec_parse_keybinding() {
    local kb="${1:l}"
    case "$kb" in
        ctrl-[a-z])
            # shellcheck disable=SC2034,SC2296
            local letter="${kb##ctrl-}"
            # zsh (U) flag for uppercase
            # shellcheck disable=SC2296
            printf '^%s' "${(U)letter}"
            ;;
        *)
            printf '%s' "$1"
            ;;
    esac
}

# Read keybinding from config.toml if available, otherwise use default.
_command_rec_load_keybinding() {
    local config_file="${XDG_CONFIG_HOME:-$HOME/.config}/command-rec/config.toml"
    local kb="ctrl-g"
    if [[ -f "$config_file" ]]; then
        local parsed
        parsed="$(grep -E '^\s*keybinding\s*=' "$config_file" 2>/dev/null | head -1 | sed 's/.*=\s*"//;s/".*//')"
        [[ -n "$parsed" ]] && kb="$parsed"
    fi
    printf '%s' "$kb"
}

# Bind the overlay widget to the configured keybinding.
_command_rec_bind_overlay() {
    local _crec_kb
    _crec_kb="$(_command_rec_load_keybinding)"
    local _crec_zsh_key
    _crec_zsh_key="$(_command_rec_parse_keybinding "$_crec_kb")"
    bindkey "$_crec_zsh_key" _command_rec_overlay_widget
}
[[ "$COMMAND_REC_ENABLE_OVERLAY" == "true" ]] && _command_rec_bind_overlay
_command_rec_ensure_daemon

# ---------------------------------------------------------------------------
# Post-command predictions: suggest likely next commands after execution
# ---------------------------------------------------------------------------

typeset -ga _command_rec_predictions=()
typeset -gi _COMMAND_REC_MAX_PREDICTION_CHOICES=9

# Parse PredictNextResponse JSON, outputting one command per line.
_command_rec_parse_predict_response() {
    local response="$1"
    [[ "$response" == *'"PredictNextResponse"'* ]] || return
    local placeholder=$'\x01'
    local work="${response//\\\"/${placeholder}}"    # replace \" with placeholder
    while [[ "$work" == *'"command":"'* ]]; do
        work="${work#*\"command\":\"}"
        local cmd="${work%%\"*}"
        cmd="${cmd//${placeholder}/\"}"              # restore " chars
        [[ -n "$cmd" ]] && printf '%s\n' "$cmd"
    done
}

# Fetch predictions for the command that just ran.
_command_rec_fetch_predictions() {
    local prev_cmd="$1"
    _command_rec_predictions=()

    [[ -S "$COMMAND_REC_SOCKET" ]] || return

    local escaped_cmd
    escaped_cmd="$(_command_rec_json_escape "$prev_cmd")"
    local repo
    repo="$(_command_rec_git_repo)"
    local cwd="$PWD"
    local escaped_cwd
    escaped_cwd="$(_command_rec_json_escape "$cwd")"

    local repo_json="null"
    if [[ -n "$repo" ]]; then
        local escaped_repo
        escaped_repo="$(_command_rec_json_escape "$repo")"
        repo_json="\"$escaped_repo\""
    fi

    local request="{\"type\":\"PredictNext\",\"previous_command\":\"$escaped_cmd\",\"repo\":$repo_json,\"cwd\":\"$escaped_cwd\",\"session_id\":\"$COMMAND_REC_SESSION_ID\"}"

    local response
    response="$(_command_rec_query "$request")"
    [[ -z "$response" ]] && return

    local parsed
    parsed="$(_command_rec_parse_predict_response "$response")"
    [[ -z "$parsed" ]] && return

    local line
    while IFS= read -r line; do
        [[ -z "$line" ]] && continue
        _command_rec_predictions+=("$line")
        (( ${#_command_rec_predictions[@]} >= _COMMAND_REC_MAX_PREDICTION_CHOICES )) && break
    done <<< "$parsed"
}

# Display predictions via ZLE message area (auto-cleared on first keypress).
_command_rec_show_predictions_zle() {
    if (( ${#_command_rec_predictions[@]} > 0 )); then
        local msg=$'command-rec suggestions:\n'
        msg+="  [Tab / Alt-1]  ${_command_rec_predictions[1]}"
        local i
        for (( i = 2; i <= ${#_command_rec_predictions[@]}; i++ )); do
            msg+=$'\n'
            msg+="  [Alt-$i]        ${_command_rec_predictions[$i]}"
        done
        zle -M "$msg"
    fi
}

# Register zle-line-init for prediction display (only if predictions enabled).
if [[ "$COMMAND_REC_ENABLE_PREDICTIONS" == "true" ]]; then
    # shellcheck disable=SC2296
    if (( ${+widgets[zle-line-init]} )); then
        zle -A zle-line-init _command_rec_orig_line_init
        _command_rec_zle_line_init() {
            zle _command_rec_orig_line_init 2>/dev/null
            _command_rec_show_predictions_zle
        }
    else
        _command_rec_zle_line_init() {
            _command_rec_show_predictions_zle
        }
    fi
    zle -N zle-line-init _command_rec_zle_line_init
fi

# ---------------------------------------------------------------------------
# Prefix predictions: suggest commands as the user types (ghost text)
# ---------------------------------------------------------------------------

typeset -g _command_rec_prefix_suggestion=""
typeset -g _command_rec_prefix_last_time=0

_command_rec_clear_ghost_highlight() {
    region_highlight=( "${region_highlight[@]:#*memo=command-rec-ghost}" )
}

# Read debounce interval from config.toml (default 100ms).
_command_rec_load_debounce_ms() {
    local config_file="${XDG_CONFIG_HOME:-$HOME/.config}/command-rec/config.toml"
    local ms=100
    if [[ -f "$config_file" ]]; then
        local parsed
        parsed="$(grep -E '^\s*debounce_ms\s*=' "$config_file" 2>/dev/null | head -1 | sed 's/.*=\s*//' | tr -d ' ')"
        [[ -n "$parsed" ]] && ms="$parsed"
    fi
    printf '%s' "$ms"
}
typeset -g COMMAND_REC_DEBOUNCE_MS
COMMAND_REC_DEBOUNCE_MS="$(_command_rec_load_debounce_ms)"

# Current time in milliseconds. EPOCHREALTIME may be unavailable until
# zsh/datetime is loaded, so fall back to second precision.
_command_rec_now_ms() {
    zmodload zsh/datetime 2>/dev/null || true
    if [[ -n "${EPOCHREALTIME:-}" ]]; then
        printf '%.0f' $(( EPOCHREALTIME * 1000 ))
    else
        printf '%s000' "$(date +%s)"
    fi
}

# Parse the first command from a SearchResponse.
_command_rec_parse_first_suggestion() {
    local response="$1"
    [[ "$response" == *'"SearchResponse"'* ]] || return
    [[ "$response" == *'"command":"'* ]] || return
    local placeholder=$'\x01'
    local work="${response#*\"command\":\"}"
    work="${work//\\\"/${placeholder}}"              # replace \" with placeholder
    local cmd="${work%%\"*}"
    cmd="${cmd//${placeholder}/\"}"                  # restore " chars
    [[ -n "$cmd" ]] && printf '%s' "$cmd"
}

# Query daemon for prefix match and set _command_rec_prefix_suggestion.
_command_rec_prefix_search() {
    local prefix="$1"
    _command_rec_prefix_suggestion=""

    [[ -z "$prefix" ]] && return
    [[ ! -S "$COMMAND_REC_SOCKET" ]] && return

    local escaped_prefix
    escaped_prefix="$(_command_rec_json_escape "$prefix")"
    local cwd="$PWD"
    local escaped_cwd
    escaped_cwd="$(_command_rec_json_escape "$cwd")"
    local repo
    repo="$(_command_rec_git_repo)"
    local repo_json="null"
    if [[ -n "$repo" ]]; then
        local escaped_repo
        escaped_repo="$(_command_rec_json_escape "$repo")"
        repo_json="\"$escaped_repo\""
    fi

    local prev_json="null"
    if [[ -n "$_command_rec_last_cmd" ]]; then
        local escaped_prev
        escaped_prev="$(_command_rec_json_escape "$_command_rec_last_cmd")"
        prev_json="\"$escaped_prev\""
    fi

    local request="{\"type\":\"SearchRequest\",\"query\":\"$escaped_prefix\",\"repo\":$repo_json,\"cwd\":\"$escaped_cwd\",\"previous_command\":$prev_json,\"limit\":1,\"prefix_only\":true}"

    local response
    response="$(_command_rec_query "$request")"
    [[ -z "$response" ]] && return

    local cmd
    cmd="$(_command_rec_parse_first_suggestion "$response")"

    # Only suggest if the command starts with the typed prefix and is longer
    if [[ -n "$cmd" && "$cmd" == "$prefix"* && "$cmd" != "$prefix" ]]; then
        _command_rec_prefix_suggestion="$cmd"
    fi
}

# Update POSTDISPLAY with ghost text suffix.
_command_rec_update_postdisplay() {
    _command_rec_clear_ghost_highlight

    if [[ -n "$_command_rec_prefix_suggestion" && -n "$BUFFER" && "$_command_rec_prefix_suggestion" == "$BUFFER"* ]]; then
        local suffix="${_command_rec_prefix_suggestion#"$BUFFER"}"
        local start=${#BUFFER}
        local end=$(( start + ${#suffix} ))

        # POSTDISPLAY is managed by zle; style it with region_highlight instead
        # of raw ANSI bytes, which can render literally after edits.
        # shellcheck disable=SC2034
        POSTDISPLAY="$suffix"
        region_highlight+=( "$start $end fg=8 memo=command-rec-ghost" )
    else
        # shellcheck disable=SC2034
        POSTDISPLAY=""
    fi
}

# self-insert wrapper: insert character, debounce, search, show ghost text.
_command_rec_self_insert_widget() {
    zle .self-insert

    local now
    now="$(_command_rec_now_ms)"
    local elapsed_ms=$(( now - _command_rec_prefix_last_time ))
    if (( _command_rec_prefix_last_time == 0 || elapsed_ms >= COMMAND_REC_DEBOUNCE_MS )); then
        _command_rec_prefix_last_time="$now"
        _command_rec_prefix_search "$BUFFER"
    fi

    _command_rec_update_postdisplay
}
if [[ "$COMMAND_REC_ENABLE_GHOST_TEXT" == "true" ]]; then
    zle -N self-insert _command_rec_self_insert_widget

    # backward-delete-char wrapper: delete, search, show ghost text.
    _command_rec_backward_delete_widget() {
        zle .backward-delete-char
        _command_rec_prefix_suggestion=""

        if [[ -n "$BUFFER" ]]; then
            _command_rec_prefix_search "$BUFFER"
        fi

        _command_rec_update_postdisplay
    }
    zle -N backward-delete-char _command_rec_backward_delete_widget

    # forward-char wrapper: accept suggestion at end-of-line, else move forward.
    _command_rec_forward_char_widget() {
        if [[ -n "$_command_rec_prefix_suggestion" && "$CURSOR" -eq "${#BUFFER}" ]]; then
            # shellcheck disable=SC2034
            BUFFER="$_command_rec_prefix_suggestion"
            # shellcheck disable=SC2034
            CURSOR=${#BUFFER}
            _command_rec_prefix_suggestion=""
            # shellcheck disable=SC2034
            POSTDISPLAY=""
            _command_rec_clear_ghost_highlight
        else
            zle .forward-char
        fi
    }
    zle -N forward-char _command_rec_forward_char_widget
fi

# Tab widget: prefix suggestion > post-command prediction > default completion.
_command_rec_accept_prediction_index() {
    local idx="$1"
    if [[ -z "$BUFFER" ]] && (( idx >= 1 && idx <= ${#_command_rec_predictions[@]} )); then
        # shellcheck disable=SC2034
        LBUFFER="${_command_rec_predictions[$idx]}"
        # shellcheck disable=SC2034
        RBUFFER=""
        _command_rec_predictions=()
        zle reset-prompt
        return 0
    fi
    zle -M ""
    return 1
}

_command_rec_accept_prediction() {
    if [[ -n "$_command_rec_prefix_suggestion" && -n "$BUFFER" ]]; then
        # Accept prefix suggestion
        # shellcheck disable=SC2034
        BUFFER="$_command_rec_prefix_suggestion"
        # shellcheck disable=SC2034
        CURSOR=${#BUFFER}
        _command_rec_prefix_suggestion=""
        # shellcheck disable=SC2034
        POSTDISPLAY=""
        _command_rec_clear_ghost_highlight
    elif [[ -z "$BUFFER" ]] && (( ${#_command_rec_predictions[@]} > 0 )); then
        # Accept post-command prediction
        _command_rec_accept_prediction_index 1
    else
        zle expand-or-complete
    fi
}
if [[ "$COMMAND_REC_ENABLE_GHOST_TEXT" == "true" || "$COMMAND_REC_ENABLE_PREDICTIONS" == "true" ]]; then
    zle -N _command_rec_accept_prediction
    bindkey '\t' _command_rec_accept_prediction

    _command_rec_accept_prediction_alt_digit() {
        local idx="${KEYS[-1]}"
        _command_rec_accept_prediction_index "$idx" || zle digit-argument
    }
    zle -N _command_rec_accept_prediction_alt_digit
    bindkey '^[1' _command_rec_accept_prediction_alt_digit
    bindkey '^[2' _command_rec_accept_prediction_alt_digit
    bindkey '^[3' _command_rec_accept_prediction_alt_digit
    bindkey '^[4' _command_rec_accept_prediction_alt_digit
    bindkey '^[5' _command_rec_accept_prediction_alt_digit
    bindkey '^[6' _command_rec_accept_prediction_alt_digit
    bindkey '^[7' _command_rec_accept_prediction_alt_digit
    bindkey '^[8' _command_rec_accept_prediction_alt_digit
    bindkey '^[9' _command_rec_accept_prediction_alt_digit
fi
