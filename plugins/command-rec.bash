#!/usr/bin/env bash
# command-rec bash plugin
# Source this file in your .bashrc:
#   source /path/to/command-rec.bash

# Configuration
COMMAND_REC_SOCKET="${COMMAND_REC_SOCKET:-${XDG_CONFIG_HOME:-$HOME/.config}/command-rec/daemon.sock}"
COMMAND_REC_BIN="${COMMAND_REC_BIN:-command-rec}"

# Generate a unique session ID for this shell instance
COMMAND_REC_SESSION_ID="$(uuidgen 2>/dev/null || cat /proc/sys/kernel/random/uuid 2>/dev/null || od -x /dev/urandom | head -1 | awk '{print $2$3"-"$4"-"$5"-"$6"-"$7$8$9}')"
COMMAND_REC_SESSION_ID="${COMMAND_REC_SESSION_ID,,}" # lowercase (bash 4+)

# Read a boolean config value from config.toml.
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
COMMAND_REC_ENABLE_OVERLAY="$(_command_rec_load_bool enable_overlay true)"
COMMAND_REC_ENABLE_PREDICTIONS="$(_command_rec_load_bool enable_predictions true)"
COMMAND_REC_ENABLE_GHOST_TEXT="$(_command_rec_load_bool enable_ghost_text true)"

# Internal state
_command_rec_cmd=""
_command_rec_last_exit=0
_command_rec_capturing=0

# Send a JSON message to the daemon over the UNIX socket.
_command_rec_send() {
    local json="$1"

    # Try socat first (most reliable for UNIX sockets)
    if command -v socat >/dev/null 2>&1; then
        printf '%s\n' "$json" | socat - UNIX-CONNECT:"$COMMAND_REC_SOCKET" >/dev/null 2>&1
        return $?
    fi

    # Fallback: use perl if available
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

# DEBUG trap handler: called just before each command is executed.
_command_rec_debug_trap() {
    # Avoid capturing PROMPT_COMMAND itself and subshell commands
    if [[ "$BASH_COMMAND" == "$PROMPT_COMMAND" ]] || \
       [[ "$BASH_COMMAND" == _command_rec_* ]] || \
       [[ "$_command_rec_capturing" -eq 1 ]]; then
        return
    fi

    _command_rec_cmd="$BASH_COMMAND"
}

# PROMPT_COMMAND handler: called just before the prompt is displayed.
_command_rec_prompt_command() {
    _command_rec_last_exit=$?

    # Skip if no command was captured
    [[ -z "$_command_rec_cmd" ]] && return

    local cmd="$_command_rec_cmd"
    local exit_code="$_command_rec_last_exit"
    _command_rec_cmd=""

    # Skip empty commands
    [[ -z "${cmd// /}" ]] && return

    # Honor explicit opt-out: when a `command-rec` invocation passes --no-capture,
    # drop it so self-referential operations don't re-pollute history.
    if [[ "$cmd" == command-rec* && "$cmd" == *--no-capture* ]]; then
        return
    fi

    _command_rec_capturing=1

    [[ -S "$COMMAND_REC_SOCKET" ]] || return

    local cwd
    cwd="$(pwd)"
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

    _command_rec_capturing=0

    if [[ "$COMMAND_REC_ENABLE_PREDICTIONS" == "true" ]]; then
        # Restore default bindings from any previous prediction cycle
        _command_rec_restore_prediction_bindings

        # Fetch and display predictions for the next command (synchronous, < 10ms)
        _command_rec_fetch_predictions "$cmd"
        _command_rec_show_predictions

        # Bind Tab and Alt-number choices to prediction acceptance if available
        if (( ${#_command_rec_predictions[@]} > 0 )); then
            bind -x '"\t": _command_rec_accept_prediction'
            _command_rec_bind_prediction_choices
        fi
    fi
}

# Register the DEBUG trap for command capture.
# Preserve any existing DEBUG trap.
_command_rec_existing_debug_trap="$(trap -p DEBUG | sed "s/^trap -- '//;s/' DEBUG$//")"
if [[ -n "$_command_rec_existing_debug_trap" ]]; then
    trap '_command_rec_debug_trap; '"$_command_rec_existing_debug_trap" DEBUG
else
    trap '_command_rec_debug_trap' DEBUG
fi
unset _command_rec_existing_debug_trap

# Register the PROMPT_COMMAND handler.
# Preserve any existing PROMPT_COMMAND.
if [[ -z "$PROMPT_COMMAND" ]]; then
    PROMPT_COMMAND="_command_rec_prompt_command"
elif [[ "$PROMPT_COMMAND" != *"_command_rec_prompt_command"* ]]; then
    PROMPT_COMMAND="_command_rec_prompt_command;$PROMPT_COMMAND"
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
_crec_cmds=()
_crec_scores=()
_crec_repos=()
_crec_times=()
_crec_count=0

# Fetch search results from the daemon into the _crec_* arrays.
_command_rec_overlay_fetch() {
    local q="$1"
    _crec_cmds=()
    _crec_scores=()
    _crec_repos=()
    _crec_times=()
    _crec_count=0

    local cwd
    cwd="$(pwd)"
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
        # Split on tab using IFS
        local cmd score repo_val ts
        IFS=$'\t' read -r cmd score repo_val ts <<< "$line"
        _crec_cmds+=("$cmd")
        _crec_scores+=("$score")
        _crec_repos+=("$repo_val")
        _crec_times+=("$ts")
        (( _crec_count++ ))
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

    if (( _crec_count == 0 )); then
        printf '\e[2m  No results\e[0m\n' >/dev/tty
        return
    fi

    local max_display=$((term_lines - 6))
    (( max_display < 3 )) && max_display=3

    local idx
    for (( idx = 0; idx < _crec_count && idx < max_display; idx++ )); do
        local cmd="${_crec_cmds[$idx]}"
        local repo_val="${_crec_repos[$idx]}"
        local ts="${_crec_times[$idx]}"

        # Build metadata suffix
        local meta=""
        if [[ -n "$repo_val" && "$repo_val" != "$current_repo" ]]; then
            local repo_name="${repo_val##*/}"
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

        if (( idx == selected )); then
            printf '\e[7m  %s  \e[0m%b\n' "$cmd" "$meta" >/dev/tty
        else
            printf '  %s  %b\n' "$cmd" "$meta" >/dev/tty
        fi
    done

    # Footer
    printf '\n\e[2m  %d result(s)\e[0m\n' "$_crec_count" >/dev/tty
}

# The function that opens the search overlay (called via bind -x).
_command_rec_overlay() {
    [[ -S "$COMMAND_REC_SOCKET" ]] || return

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
        IFS= read -r -s -n 1 char </dev/tty

        case "$char" in
            $'\e')
                # Escape or start of escape sequence
                local char2=""
                IFS= read -r -s -n 1 -t 0.05 char2 </dev/tty
                if [[ -z "$char2" ]]; then
                    # Plain Escape - cancel
                    break
                elif [[ "$char2" == "[" ]]; then
                    local char3=""
                    IFS= read -r -s -n 1 -t 0.05 char3 </dev/tty
                    case "$char3" in
                        A) (( selected > 0 )) && (( selected-- )) ;;
                        B) (( selected < _crec_count - 1 )) && (( selected++ )) ;;
                    esac
                fi
                ;;
            ""|$'\n')
                if (( _crec_count > 0 && selected < _crec_count )); then
                    result_cmd="${_crec_cmds[$selected]}"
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
                    local _crec_doomed="${_crec_cmds[$selected]}"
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

    # Insert selected command into the readline buffer
    if [[ -n "$result_cmd" ]]; then
        READLINE_LINE="$result_cmd"
        READLINE_POINT=${#result_cmd}
    fi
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

# Convert a keybinding string like "ctrl-g" to a readline key sequence like "\C-g".
_command_rec_parse_keybinding_bash() {
    local kb="${1,,}" # lowercase (bash 4+)
    case "$kb" in
        ctrl-[a-z])
            local letter="${kb##ctrl-}"
            printf '\\C-%s' "$letter"
            ;;
        *)
            printf '%s' "$1"
            ;;
    esac
}

# Bind the overlay function to the configured keybinding.
_command_rec_bind_overlay() {
    local _crec_kb
    _crec_kb="$(_command_rec_load_keybinding)"
    local _crec_bash_key
    _crec_bash_key="$(_command_rec_parse_keybinding_bash "$_crec_kb")"
    bind -x "\"$_crec_bash_key\": _command_rec_overlay"
}
[[ "$COMMAND_REC_ENABLE_OVERLAY" == "true" ]] && _command_rec_bind_overlay
_command_rec_ensure_daemon

# ---------------------------------------------------------------------------
# Post-command predictions: suggest likely next commands after execution
# ---------------------------------------------------------------------------

_command_rec_predictions=()
_COMMAND_REC_MAX_PREDICTION_CHOICES=9

# Parse PredictNextResponse JSON, outputting one command per line.
# Uses shell parameter expansion for speed (< 1ms, no external process).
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
    local cwd
    cwd="$(pwd)"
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

# Display predictions as a dimmed hint line.
_command_rec_show_predictions() {
    (( ${#_command_rec_predictions[@]} == 0 )) && return

    printf '\e[2mcommand-rec suggestions:\e[0m\n'
    printf '  \e[1;36m[Tab / Alt-1]\e[0m  %s\n' "${_command_rec_predictions[0]}"
    local i
    for (( i = 1; i < ${#_command_rec_predictions[@]}; i++ )); do
        printf '  \e[1;36m[Alt-%d]\e[0m        %s\n' "$((i + 1))" "${_command_rec_predictions[$i]}"
    done
}

_command_rec_restore_prediction_bindings() {
    if [[ "$COMMAND_REC_ENABLE_GHOST_TEXT" == "true" ]]; then
        bind -x '"\t": _command_rec_accept_or_complete' 2>/dev/null
    else
        bind '"\t": complete' 2>/dev/null
    fi
    local i
    for i in 1 2 3 4 5 6 7 8 9; do
        bind "\"\e$i\": digit-argument" 2>/dev/null
    done
}

_command_rec_bind_prediction_choices() {
    local i
    for i in 1 2 3 4 5 6 7 8 9; do
        bind -x "\"\e$i\": _command_rec_accept_prediction_index $i"
    done
}

_command_rec_accept_prediction_index() {
    local idx="$1"
    local arr_idx=$((idx - 1))
    if [[ -z "$READLINE_LINE" ]] && (( arr_idx >= 0 && arr_idx < ${#_command_rec_predictions[@]} )); then
        READLINE_LINE="${_command_rec_predictions[$arr_idx]}"
        READLINE_POINT=${#READLINE_LINE}
    fi
    _command_rec_predictions=()
    _command_rec_restore_prediction_bindings
}

# Accept the first prediction and restore default Tab binding.
_command_rec_accept_prediction() {
    _command_rec_accept_prediction_index 1
}

# ---------------------------------------------------------------------------
# Prefix predictions: suggest commands as the user types
# ---------------------------------------------------------------------------

_command_rec_prefix_suggestion=""
_command_rec_prefix_ghost_len=0
_command_rec_prefix_last_ns=0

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
COMMAND_REC_DEBOUNCE_MS="$(_command_rec_load_debounce_ms)"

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
    local cwd
    cwd="$(pwd)"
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

    if [[ -n "$cmd" && "$cmd" == "$prefix"* && "$cmd" != "$prefix" ]]; then
        _command_rec_prefix_suggestion="$cmd"
    fi
}

# Erase any previously drawn ghost text.
_command_rec_erase_ghost() {
    if (( _command_rec_prefix_ghost_len > 0 )); then
        # Overwrite ghost text with spaces, then move back
        printf '\e[%dC' 0 >/dev/tty 2>/dev/null  # ensure position
        local blanks=""
        local i
        for (( i = 0; i < _command_rec_prefix_ghost_len; i++ )); do
            blanks+=" "
        done
        printf '%s' "$blanks" >/dev/tty 2>/dev/null
        printf '\e[%dD' "$_command_rec_prefix_ghost_len" >/dev/tty 2>/dev/null
        _command_rec_prefix_ghost_len=0
    fi
}

# Draw ghost text suffix after the cursor.
_command_rec_draw_ghost() {
    local prefix="$1"
    _command_rec_erase_ghost
    if [[ -n "$_command_rec_prefix_suggestion" && "$_command_rec_prefix_suggestion" == "$prefix"* && "$_command_rec_prefix_suggestion" != "$prefix" ]]; then
        local suffix="${_command_rec_prefix_suggestion#"$prefix"}"
        _command_rec_prefix_ghost_len=${#suffix}
        printf '%s' "$suffix" >/dev/tty 2>/dev/null
        printf '\e[%dD' "${#suffix}" >/dev/tty 2>/dev/null
    fi
}

# Get current time in nanoseconds (or fallback to seconds * 1e9).
_command_rec_now_ns() {
    if date +%s%N 2>/dev/null | grep -qE '^[0-9]+$'; then
        date +%s%N
    else
        # macOS fallback: seconds * 1e9
        local secs
        secs="$(date +%s)"
        printf '%s000000000' "$secs"
    fi
}

# Handler called on each keystroke: insert char, debounce search, show ghost.
_command_rec_do_insert() {
    local char="$1"
    # Insert the character at cursor position
    if [[ "$READLINE_POINT" -eq "${#READLINE_LINE}" ]]; then
        READLINE_LINE+="$char"
    else
        READLINE_LINE="${READLINE_LINE:0:$READLINE_POINT}${char}${READLINE_LINE:$READLINE_POINT}"
    fi
    READLINE_POINT=$((READLINE_POINT + 1))

    # Debounce
    local now
    now="$(_command_rec_now_ns)"
    local elapsed_ms=$(( (now - _command_rec_prefix_last_ns) / 1000000 ))
    if (( _command_rec_prefix_last_ns == 0 || elapsed_ms >= COMMAND_REC_DEBOUNCE_MS )); then
        _command_rec_prefix_last_ns="$now"
        _command_rec_prefix_search "$READLINE_LINE"
    fi

    _command_rec_draw_ghost "$READLINE_LINE"
}

# Backspace handler: delete char, search, show ghost.
_command_rec_do_backspace() {
    if [[ "$READLINE_POINT" -gt 0 ]]; then
        _command_rec_erase_ghost
        local before="${READLINE_LINE:0:$((READLINE_POINT - 1))}"
        local after="${READLINE_LINE:$READLINE_POINT}"
        READLINE_LINE="${before}${after}"
        READLINE_POINT=$((READLINE_POINT - 1))
        _command_rec_prefix_suggestion=""
        if [[ -n "$READLINE_LINE" ]]; then
            _command_rec_prefix_search "$READLINE_LINE"
        fi
        _command_rec_draw_ghost "$READLINE_LINE"
    fi
}

# Right arrow handler: accept prefix suggestion at end-of-line, else move right.
_command_rec_forward_char() {
    if [[ -n "$_command_rec_prefix_suggestion" && "$READLINE_POINT" -eq "${#READLINE_LINE}" ]]; then
        _command_rec_erase_ghost
        READLINE_LINE="$_command_rec_prefix_suggestion"
        READLINE_POINT=${#READLINE_LINE}
        _command_rec_prefix_suggestion=""
        _command_rec_prefix_ghost_len=0
    elif [[ "$READLINE_POINT" -lt "${#READLINE_LINE}" ]]; then
        READLINE_POINT=$((READLINE_POINT + 1))
    fi
}

# Bind printable characters to our insert handler.
_command_rec_bind_prefix_keys() {
    local c
    for c in {a..z} {A..Z} {0..9}; do
        bind -x "\"$c\": _command_rec_do_insert $c"
    done
    # Common special characters
    local -a specials=('-' '_' '.' '/' '~' ':' '@' '#' '$' '%' '^' '&' '*' '(' ')' '+' '=' '{' '}' '[' ']' '|' ',' '<' '>' '?' '!')
    for c in "${specials[@]}"; do
        bind -x "\"$c\": _command_rec_do_insert $c"
    done
    bind -x '" ": _command_rec_do_insert " "'
    # Backspace
    bind -x '"\C-?": _command_rec_do_backspace'
    # Right arrow: accept suggestion or move forward
    bind -x '"\e[C": _command_rec_forward_char'
}

# Update Tab binding to also handle prefix suggestions.
_command_rec_accept_or_complete() {
    if [[ -n "$_command_rec_prefix_suggestion" && -n "$READLINE_LINE" ]]; then
        _command_rec_erase_ghost
        READLINE_LINE="$_command_rec_prefix_suggestion"
        READLINE_POINT=${#READLINE_LINE}
        _command_rec_prefix_suggestion=""
        _command_rec_prefix_ghost_len=0
    elif [[ -z "$READLINE_LINE" ]] && (( ${#_command_rec_predictions[@]} > 0 )); then
        READLINE_LINE="${_command_rec_predictions[0]}"
        READLINE_POINT=${#READLINE_LINE}
        _command_rec_predictions=()
        _command_rec_restore_prediction_bindings
    else
        _command_rec_prefix_suggestion=""
        _command_rec_prefix_ghost_len=0
    fi
}

if [[ "$COMMAND_REC_ENABLE_GHOST_TEXT" == "true" ]]; then
    _command_rec_bind_prefix_keys
    bind -x '"\t": _command_rec_accept_or_complete'
fi
