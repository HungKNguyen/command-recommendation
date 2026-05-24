# command-rec fish plugin
# Install by copying to ~/.config/fish/conf.d/command-rec.fish
# or source in config.fish:
#   source /path/to/command-rec.fish

# Configuration
if not set -q COMMAND_REC_SOCKET
    if set -q XDG_CONFIG_HOME
        set -g COMMAND_REC_SOCKET "$XDG_CONFIG_HOME/command-rec/daemon.sock"
    else
        set -g COMMAND_REC_SOCKET "$HOME/.config/command-rec/daemon.sock"
    end
end

if not set -q COMMAND_REC_BIN
    set -g COMMAND_REC_BIN "command-rec"
end

# Generate a unique session ID for this shell instance
if command -q uuidgen
    set -g COMMAND_REC_SESSION_ID (uuidgen 2>/dev/null | string lower)
else if test -r /proc/sys/kernel/random/uuid
    set -g COMMAND_REC_SESSION_ID (cat /proc/sys/kernel/random/uuid 2>/dev/null)
else
    set -g COMMAND_REC_SESSION_ID (od -x /dev/urandom | head -1 | awk '{print $2$3"-"$4"-"$5"-"$6"-"$7$8$9}')
end

# Read a boolean config value from config.toml.
function _command_rec_load_bool
    set -l key "$argv[1]"
    set -l default_val "$argv[2]"
    set -l config_file "$HOME/.config/command-rec/config.toml"
    if set -q XDG_CONFIG_HOME
        set config_file "$XDG_CONFIG_HOME/command-rec/config.toml"
    end
    if test -f "$config_file"
        set -l val (grep -E "^\s*$key\s*=" "$config_file" 2>/dev/null | head -1 | sed 's/.*=\s*//' | tr -d ' ')
        test "$val" = "false"; and echo "false"; and return
        test "$val" = "true"; and echo "true"; and return
    end
    echo "$default_val"
end

# Load feature toggles
set -g COMMAND_REC_ENABLE_OVERLAY (_command_rec_load_bool enable_overlay true)
set -g COMMAND_REC_ENABLE_PREDICTIONS (_command_rec_load_bool enable_predictions true)
set -g COMMAND_REC_ENABLE_GHOST_TEXT (_command_rec_load_bool enable_ghost_text true)

# Internal state
set -g _command_rec_cmd ""
set -g _command_rec_exit_code 0

# Escape a string for safe inclusion in JSON.
function _command_rec_json_escape
    set -l s "$argv[1]"
    # Strip raw control characters (U+0000–U+001F except the ones we handle below).
    set s (string replace -ra '[\x00-\x1f]' '' -- "$s")
    set s (string replace -a '\\' '\\\\' -- "$s")
    set s (string replace -a '"' '\\"' -- "$s")
    set s (string replace -a \n '\\n' -- "$s")
    set s (string replace -a \r '\\r' -- "$s")
    set s (string replace -a \t '\\t' -- "$s")
    echo -n "$s"
end

# Send a JSON message to the daemon over the UNIX socket.
function _command_rec_send
    set -l json "$argv[1]"

    # Try socat first (most reliable for UNIX sockets)
    if command -q socat
        printf '%s\n' "$json" | socat - UNIX-CONNECT:"$COMMAND_REC_SOCKET" >/dev/null 2>&1
        return $status
    end

    # Fallback: use perl if available
    if command -q perl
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
        return $status
    end

    return 1
end

# Auto-start the daemon if the socket is not available.
function _command_rec_ensure_daemon
    if not test -S "$COMMAND_REC_SOCKET"
        if command -q "$COMMAND_REC_BIN"
            command "$COMMAND_REC_BIN" start >/dev/null 2>&1
            # Brief wait for socket to appear
            for _i in 1 2 3 4 5
                test -S "$COMMAND_REC_SOCKET"; and return 0
                sleep 0.1
            end
        end
        return 1
    end
    return 0
end

# Detect the current git repository root, if any.
function _command_rec_git_repo
    git rev-parse --show-toplevel 2>/dev/null
end

# Get the current timestamp in RFC3339 format.
function _command_rec_timestamp
    if command -q gdate
        gdate -u +"%Y-%m-%dT%H:%M:%S.%3NZ"
    else
        set -l ts (date -u +"%Y-%m-%dT%H:%M:%S.%3NZ" 2>/dev/null)
        if string match -q '*N*' -- "$ts"
            date -u +"%Y-%m-%dT%H:%M:%SZ"
        else
            echo -n "$ts"
        end
    end
end

# Build and send the capture JSON for a command.
function _command_rec_capture
    set -l cmd "$argv[1]"
    set -l exit_code "$argv[2]"

    test -S "$COMMAND_REC_SOCKET"; or return

    set -l cwd (pwd)
    set -l repo (_command_rec_git_repo)
    set -l timestamp (_command_rec_timestamp)

    set -l escaped_cmd (_command_rec_json_escape "$cmd")
    set -l escaped_cwd (_command_rec_json_escape "$cwd")

    set -l repo_json "null"
    if test -n "$repo"
        set -l escaped_repo (_command_rec_json_escape "$repo")
        set repo_json "\"$escaped_repo\""
    end

    set -l json "{\"type\":\"CaptureCommand\",\"command\":\"$escaped_cmd\",\"cwd\":\"$escaped_cwd\",\"repo\":$repo_json,\"timestamp\":\"$timestamp\",\"exit_code\":$exit_code,\"session_id\":\"$COMMAND_REC_SESSION_ID\"}"

    _command_rec_send "$json"
end

# fish_preexec handler: called just before a command is executed.
function _command_rec_preexec --on-event fish_preexec
    set -g _command_rec_cmd "$argv[1]"
end

# fish_postexec handler: called just after a command finishes executing.
function _command_rec_postexec --on-event fish_postexec
    set -g _command_rec_exit_code "$status"

    # Skip if no command was captured
    if test -z "$_command_rec_cmd"
        return
    end

    set -l cmd "$_command_rec_cmd"
    set -l exit_code "$_command_rec_exit_code"
    set -g _command_rec_cmd ""

    # Skip empty commands
    if test -z (string trim -- "$cmd")
        return
    end

    # Honor explicit opt-out: when a `command-rec` invocation passes --no-capture,
    # drop it so self-referential operations don't re-pollute history.
    if string match -q 'command-rec*' -- "$cmd"; and string match -q '*--no-capture*' -- "$cmd"
        return
    end

    _command_rec_capture "$cmd" "$exit_code"

    # Track for Markov context in subsequent overlay / ghost-text queries.
    set -g _command_rec_last_cmd "$cmd"

    # Fetch predictions for the next command (synchronous, < 10ms)
    if test "$COMMAND_REC_ENABLE_PREDICTIONS" = "true"
        _command_rec_fetch_predictions "$cmd"
        _command_rec_show_predictions
    end
end

# ---------------------------------------------------------------------------
# Search overlay: interactive fuzzy search of command history (default Ctrl-G)
# ---------------------------------------------------------------------------

# Send a query to daemon and return the response (synchronous, bidirectional).
function _command_rec_query
    set -l json "$argv[1]"

    if command -q socat
        printf '%s\n' "$json" | socat -t 2 - UNIX-CONNECT:"$COMMAND_REC_SOCKET" 2>/dev/null
        return $status
    end

    if command -q perl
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
        return $status
    end

    return 1
end

# Parse SearchResponse JSON into tab-separated lines:
#   command<TAB>score<TAB>repo<TAB>relative_time
function _command_rec_parse_search_response
    set -l response "$argv[1]"

    if command -q perl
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
        return $status
    end

    return 1
end

# Fetch search results from the daemon.
# Sets global arrays: _crec_fish_cmds, _crec_fish_repos, _crec_fish_times, _crec_fish_count
function _command_rec_overlay_fetch
    set -l q "$argv[1]"
    set -g _crec_fish_cmds
    set -g _crec_fish_repos
    set -g _crec_fish_times
    set -g _crec_fish_count 0

    set -l cwd (pwd)
    set -l repo (_command_rec_git_repo)

    set -l escaped_q (_command_rec_json_escape "$q")
    set -l escaped_cwd (_command_rec_json_escape "$cwd")

    set -l repo_json "null"
    if test -n "$repo"
        set -l escaped_repo (_command_rec_json_escape "$repo")
        set repo_json "\"$escaped_repo\""
    end

    set -l prev_json "null"
    if test -n "$_command_rec_last_cmd"
        set -l escaped_prev (_command_rec_json_escape "$_command_rec_last_cmd")
        set prev_json "\"$escaped_prev\""
    end

    set -l request "{\"type\":\"SearchRequest\",\"query\":\"$escaped_q\",\"repo\":$repo_json,\"cwd\":\"$escaped_cwd\",\"previous_command\":$prev_json,\"limit\":20}"

    set -l response (_command_rec_query "$request")
    test -z "$response"; and return

    set -l parsed (_command_rec_parse_search_response "$response")
    test -z "$parsed"; and return

    for line in $parsed
        test -z "$line"; and continue
        # Split on tab
        set -l parts (string split \t -- "$line")
        set -a _crec_fish_cmds "$parts[1]"
        if test (count $parts) -ge 3
            set -a _crec_fish_repos "$parts[3]"
        else
            set -a _crec_fish_repos ""
        end
        if test (count $parts) -ge 4
            set -a _crec_fish_times "$parts[4]"
        else
            set -a _crec_fish_times ""
        end
        set -g _crec_fish_count (math "$_crec_fish_count + 1")
    end
end

# Render the overlay to the alternate screen buffer.
function _command_rec_overlay_render
    set -l query "$argv[1]"
    set -l selected "$argv[2]"
    set -l term_lines $LINES
    test -z "$term_lines"; and set term_lines 24
    set -l term_cols $COLUMNS
    test -z "$term_cols"; and set term_cols 80

    set -l current_repo (_command_rec_git_repo)

    # Clear screen, cursor to top
    printf '\e[2J\e[H' >/dev/tty

    # Header
    printf '\e[1;36m command-rec \e[0;2m  Type to search | \xe2\x86\x91\xe2\x86\x93 navigate | Enter select | Esc cancel\e[0m\n' >/dev/tty
    printf '\e[36m> \e[0m%s\e[K\n' "$query" >/dev/tty

    # Divider
    printf '\e[2m' >/dev/tty
    for _i in (seq $term_cols)
        printf '\xe2\x94\x80' >/dev/tty
    end
    printf '\e[0m\n' >/dev/tty

    if test "$_crec_fish_count" -eq 0
        printf '\e[2m  No results\e[0m\n' >/dev/tty
        return
    end

    set -l max_display (math "$term_lines - 6")
    test "$max_display" -lt 3; and set max_display 3

    set -l idx 1
    while test "$idx" -le "$_crec_fish_count"; and test "$idx" -le "$max_display"
        set -l cmd "$_crec_fish_cmds[$idx]"
        set -l repo_val "$_crec_fish_repos[$idx]"
        set -l ts "$_crec_fish_times[$idx]"

        # Build metadata suffix
        set -l meta ""
        if test -n "$repo_val"; and test "$repo_val" != "$current_repo"
            set -l repo_name (string replace -r '.*/' '' -- "$repo_val")
            set meta "$meta \e[33m[$repo_name]\e[0m"
        end
        if test -n "$ts"
            set meta "$meta \e[2m$ts\e[0m"
        end

        # Truncate command if too long
        set -l max_cmd_len (math "$term_cols - 30")
        test "$max_cmd_len" -lt 20; and set max_cmd_len 20
        if test (string length -- "$cmd") -gt "$max_cmd_len"
            set cmd (string sub -l (math "$max_cmd_len - 3") -- "$cmd")"..."
        end

        # selected is 0-based, idx is 1-based
        if test (math "$idx - 1") -eq "$selected"
            printf '\e[7m  %s  \e[0m%b\n' "$cmd" "$meta" >/dev/tty
        else
            printf '  %s  %b\n' "$cmd" "$meta" >/dev/tty
        end

        set idx (math "$idx + 1")
    end

    # Footer
    printf '\n\e[2m  %d result(s)\e[0m\n' "$_crec_fish_count" >/dev/tty
end

# The function that opens the search overlay.
function _command_rec_overlay
    test -S "$COMMAND_REC_SOCKET"; or return

    set -l query ""
    set -l selected 0
    set -l result_cmd ""

    # Save terminal state
    set -l saved_stty (stty -g 2>/dev/null)

    # Switch to alternate screen, hide cursor
    printf '\e[?1049h\e[?25l' >/dev/tty

    # Initial fetch: empty query returns recent commands, ranked by scoring engine
    _command_rec_overlay_fetch ""
    _command_rec_overlay_render "$query" "$selected"

    # Input loop
    while true
        # Read a single character (fish read -n 1 reads one char from /dev/tty in key-binding context)
        set -l char ""
        if not read -n 1 char </dev/tty
            # EOF or error
            break
        end

        # Check for escape sequences
        if test "$char" = \e
            # Try to read next char with short timeout for escape sequences
            set -l char2 ""
            if read -n 1 -t 0.05 char2 </dev/tty 2>/dev/null
                if test "$char2" = "["
                    set -l char3 ""
                    read -n 1 char3 </dev/tty 2>/dev/null
                    switch "$char3"
                        case A
                            test "$selected" -gt 0; and set selected (math "$selected - 1")
                        case B
                            test "$selected" -lt (math "$_crec_fish_count - 1"); and set selected (math "$selected + 1")
                    end
                end
            else
                # Plain Escape - cancel
                break
            end
        else if test "$char" = ""
            # Enter key (empty read result)
            if test "$_crec_fish_count" -gt 0; and test "$selected" -lt "$_crec_fish_count"
                set result_cmd "$_crec_fish_cmds[(math $selected + 1)]"
            end
            break
        else if test "$char" = \x7f; or test "$char" = \b
            # Backspace
            if test -n "$query"
                set query (string sub -l (math (string length -- "$query") - 1) -- "$query")
                set selected 0
                _command_rec_overlay_fetch "$query"
            end
        else if test "$char" = \x03
            # Ctrl-C
            break
        else if test "$char" = \x18
            # Ctrl-X: delete the selected entry from history and refresh.
            if test (count $_crec_cmds) -gt 0 -a $selected -lt (count $_crec_cmds)
                set -l _crec_doomed $_crec_cmds[(math $selected + 1)]
                if test -n "$_crec_doomed"
                    "$COMMAND_REC_BIN" delete --no-capture "$_crec_doomed" >/dev/null 2>&1
                    _command_rec_overlay_fetch "$query"
                    if test $selected -ge (count $_crec_cmds)
                        set selected (math (count $_crec_cmds) - 1)
                    end
                    if test $selected -lt 0
                        set selected 0
                    end
                end
            end
        else if string match -qr '[[:print:]]' -- "$char"
            # Printable character
            set query "$query$char"
            set selected 0
            _command_rec_overlay_fetch "$query"
        end

        _command_rec_overlay_render "$query" "$selected"
    end

    # Restore stty
    test -n "$saved_stty"; and stty "$saved_stty" 2>/dev/null

    # Restore: show cursor, leave alternate screen
    printf '\e[?25h\e[?1049l' >/dev/tty

    # Insert selected command into the command line
    if test -n "$result_cmd"
        commandline -r -- "$result_cmd"
    end
end

# Read keybinding from config.toml if available, otherwise use default.
function _command_rec_load_keybinding
    set -l config_file "$HOME/.config/command-rec/config.toml"
    if set -q XDG_CONFIG_HOME
        set config_file "$XDG_CONFIG_HOME/command-rec/config.toml"
    end
    set -l kb "ctrl-g"
    if test -f "$config_file"
        set -l parsed (grep -E '^\s*keybinding\s*=' "$config_file" 2>/dev/null | head -1 | sed 's/.*=\s*"//;s/".*//')
        test -n "$parsed"; and set kb "$parsed"
    end
    echo "$kb"
end

# Convert a keybinding string like "ctrl-g" to a fish key sequence like "\cg".
function _command_rec_parse_keybinding_fish
    set -l kb (string lower -- "$argv[1]")
    switch "$kb"
        case 'ctrl-?'
            set -l letter (string sub -s 6 -- "$kb")
            printf '\\c%s' "$letter"
        case '*'
            printf '%s' "$argv[1]"
    end
end

# Bind the overlay function to the configured keybinding.
function _command_rec_bind_overlay
    set -l kb (_command_rec_load_keybinding)
    set -l fish_key (_command_rec_parse_keybinding_fish "$kb")
    bind "$fish_key" _command_rec_overlay
end
if test "$COMMAND_REC_ENABLE_OVERLAY" = "true"
    _command_rec_bind_overlay
end
_command_rec_ensure_daemon

# ---------------------------------------------------------------------------
# Post-command predictions: suggest likely next commands after execution
# ---------------------------------------------------------------------------

set -g _command_rec_fish_predictions
set -g _COMMAND_REC_FISH_MAX_PREDICTION_CHOICES 9

# Parse PredictNextResponse JSON, outputting one command per line.
# Uses fish string operations for speed (< 1ms, no external process).
function _command_rec_parse_predict_response
    set -l response "$argv[1]"
    string match -q '*"PredictNextResponse"*' -- "$response"; or return
    set -l placeholder \x01
    set -l work (string replace -a '\\"' "$placeholder" -- "$response")
    while string match -q '*"command":"*' -- "$work"
        set work (string replace -r '.*?"command":"' '' -- "$work")
        set -l cmd (string replace -r '".*' '' -- "$work")
        set cmd (string replace -a "$placeholder" '"' -- "$cmd")
        test -n "$cmd"; and echo "$cmd"
    end
end

# Fetch predictions for the command that just ran.
function _command_rec_fetch_predictions
    set -l prev_cmd "$argv[1]"
    set -g _command_rec_fish_predictions

    test -S "$COMMAND_REC_SOCKET"; or return

    set -l escaped_cmd (_command_rec_json_escape "$prev_cmd")
    set -l repo (_command_rec_git_repo)
    set -l cwd (pwd)
    set -l escaped_cwd (_command_rec_json_escape "$cwd")

    set -l repo_json "null"
    if test -n "$repo"
        set -l escaped_repo (_command_rec_json_escape "$repo")
        set repo_json "\"$escaped_repo\""
    end

    set -l request "{\"type\":\"PredictNext\",\"previous_command\":\"$escaped_cmd\",\"repo\":$repo_json,\"cwd\":\"$escaped_cwd\",\"session_id\":\"$COMMAND_REC_SESSION_ID\"}"

    set -l response (_command_rec_query "$request")
    test -z "$response"; and return

    set -l parsed (_command_rec_parse_predict_response "$response")
    test -z "$parsed"; and return

    for line in $parsed
        test -z "$line"; and continue
        set -a _command_rec_fish_predictions "$line"
        test (count $_command_rec_fish_predictions) -ge "$_COMMAND_REC_FISH_MAX_PREDICTION_CHOICES"; and break
    end
end

# Display predictions as a dimmed hint line.
function _command_rec_show_predictions
    test (count $_command_rec_fish_predictions) -eq 0; and return

    printf '\e[2mcommand-rec suggestions:\e[0m\n'
    printf '  \e[1;36m[Tab / Alt-1]\e[0m  %s\n' "$_command_rec_fish_predictions[1]"
    set -l idx 2
    while test "$idx" -le (count $_command_rec_fish_predictions)
        printf '  \e[1;36m[Alt-%d]\e[0m        %s\n' "$idx" "$_command_rec_fish_predictions[$idx]"
        set idx (math "$idx + 1")
    end
end

# Tab binding is registered below alongside ghost text handling.

# ---------------------------------------------------------------------------
# Prefix predictions: suggest commands as the user types (ghost text)
# ---------------------------------------------------------------------------

set -g _command_rec_fish_prefix_suggestion ""
set -g _command_rec_fish_prefix_ghost_len 0
set -g _command_rec_fish_prefix_last_ms 0

# Check if high-precision time is available (date +%s%N works on Linux, not macOS)
set -g _command_rec_fish_has_nanoseconds false
if date +%s%N 2>/dev/null | string match -qr '^\d+$'
    set -g _command_rec_fish_has_nanoseconds true
end

# Read debounce interval from config.toml (default 100ms).
function _command_rec_load_debounce_ms
    set -l config_file "$HOME/.config/command-rec/config.toml"
    if set -q XDG_CONFIG_HOME
        set config_file "$XDG_CONFIG_HOME/command-rec/config.toml"
    end
    set -l ms 100
    if test -f "$config_file"
        set -l parsed (grep -E '^\s*debounce_ms\s*=' "$config_file" 2>/dev/null | head -1 | sed 's/.*=\s*//' | tr -d ' ')
        test -n "$parsed"; and set ms "$parsed"
    end
    echo "$ms"
end
set -g COMMAND_REC_DEBOUNCE_MS (_command_rec_load_debounce_ms)

# Parse the first command from a SearchResponse.
function _command_rec_parse_first_suggestion
    set -l response "$argv[1]"
    string match -q '*"SearchResponse"*' -- "$response"; or return
    string match -q '*"command":"*' -- "$response"; or return
    set -l placeholder \x01
    set -l work (string replace -r '.*?"command":"' '' -- "$response")
    set work (string replace -a '\\"' "$placeholder" -- "$work")
    set -l cmd (string replace -r '".*' '' -- "$work")
    set cmd (string replace -a "$placeholder" '"' -- "$cmd")
    test -n "$cmd"; and echo -n "$cmd"
end

# Query daemon for prefix match.
function _command_rec_prefix_search
    set -l prefix "$argv[1]"
    set -g _command_rec_fish_prefix_suggestion ""

    test -z "$prefix"; and return
    test -S "$COMMAND_REC_SOCKET"; or return

    set -l escaped_prefix (_command_rec_json_escape "$prefix")
    set -l cwd (pwd)
    set -l escaped_cwd (_command_rec_json_escape "$cwd")
    set -l repo (_command_rec_git_repo)

    set -l repo_json "null"
    if test -n "$repo"
        set -l escaped_repo (_command_rec_json_escape "$repo")
        set repo_json "\"$escaped_repo\""
    end

    set -l prev_json "null"
    if test -n "$_command_rec_last_cmd"
        set -l escaped_prev (_command_rec_json_escape "$_command_rec_last_cmd")
        set prev_json "\"$escaped_prev\""
    end

    set -l request "{\"type\":\"SearchRequest\",\"query\":\"$escaped_prefix\",\"repo\":$repo_json,\"cwd\":\"$escaped_cwd\",\"previous_command\":$prev_json,\"limit\":1,\"prefix_only\":true}"

    set -l response (_command_rec_query "$request")
    test -z "$response"; and return

    set -l cmd (_command_rec_parse_first_suggestion "$response")

    # Only suggest if command starts with prefix and is longer
    if test -n "$cmd"; and string match -q "$prefix*" -- "$cmd"; and test "$cmd" != "$prefix"
        set -g _command_rec_fish_prefix_suggestion "$cmd"
    end
end

# Erase previously drawn ghost text.
function _command_rec_erase_fish_ghost
    if test "$_command_rec_fish_prefix_ghost_len" -gt 0
        printf '\e[%dC' 0 >/dev/tty 2>/dev/null
        printf '%*s' "$_command_rec_fish_prefix_ghost_len" "" >/dev/tty 2>/dev/null
        printf '\e[%dD' "$_command_rec_fish_prefix_ghost_len" >/dev/tty 2>/dev/null
        set -g _command_rec_fish_prefix_ghost_len 0
    end
end

# Draw ghost text suffix after cursor.
function _command_rec_draw_fish_ghost
    set -l prefix "$argv[1]"
    _command_rec_erase_fish_ghost
    if test -n "$_command_rec_fish_prefix_suggestion"
        if string match -q "$prefix*" -- "$_command_rec_fish_prefix_suggestion"
            if test "$_command_rec_fish_prefix_suggestion" != "$prefix"
                set -l suffix (string sub -s (math (string length -- "$prefix") + 1) -- "$_command_rec_fish_prefix_suggestion")
                set -g _command_rec_fish_prefix_ghost_len (string length -- "$suffix")
                printf '%s' "$suffix" >/dev/tty 2>/dev/null
                printf '\e[%dD' (string length -- "$suffix") >/dev/tty 2>/dev/null
            end
        end
    end
end

# Handler for character insertion with prefix search.
function _command_rec_type_and_suggest
    set -l char "$argv[1]"
    commandline -i -- "$char"

    # Debounce with best available precision
    if test "$_command_rec_fish_has_nanoseconds" = "true"
        set -l now_ns (date +%s%N)
        set -l elapsed_ms (math "($now_ns - $_command_rec_fish_prefix_last_ms * 1000000) / 1000000")
        if test "$_command_rec_fish_prefix_last_ms" -eq 0; or test "$elapsed_ms" -ge "$COMMAND_REC_DEBOUNCE_MS"
            set -g _command_rec_fish_prefix_last_ms (math "$now_ns / 1000000")
            _command_rec_prefix_search (commandline)
        end
    else
        # macOS fallback: second-precision, use 1000ms minimum threshold
        set -l now_s (date +%s)
        set -l threshold (math "max($COMMAND_REC_DEBOUNCE_MS, 1000)")
        set -l elapsed_ms (math "($now_s * 1000 - $_command_rec_fish_prefix_last_ms)")
        if test "$_command_rec_fish_prefix_last_ms" -eq 0; or test "$elapsed_ms" -ge "$threshold"
            set -g _command_rec_fish_prefix_last_ms (math "$now_s * 1000")
            _command_rec_prefix_search (commandline)
        end
    end

    _command_rec_draw_fish_ghost (commandline)
end

# Backspace handler with prefix search.
function _command_rec_backspace_suggest
    _command_rec_erase_fish_ghost
    commandline -f backward-delete-char
    set -g _command_rec_fish_prefix_suggestion ""
    set -l buf (commandline)
    if test -n "$buf"
        _command_rec_prefix_search "$buf"
    end
    _command_rec_draw_fish_ghost (commandline)
end

# Right arrow handler: accept suggestion at end-of-line.
function _command_rec_forward_char_suggest
    set -l buf (commandline)
    set -l cursor (commandline -C)
    if test -n "$_command_rec_fish_prefix_suggestion"; and test "$cursor" -eq (string length -- "$buf")
        _command_rec_erase_fish_ghost
        commandline -r -- "$_command_rec_fish_prefix_suggestion"
        commandline -C (string length -- "$_command_rec_fish_prefix_suggestion")
        set -g _command_rec_fish_prefix_suggestion ""
        set -g _command_rec_fish_prefix_ghost_len 0
    else
        commandline -f forward-char
    end
end

# Bind common characters to our type-and-suggest handler.
function _command_rec_bind_prefix_keys
    for c in a b c d e f g h i j k l m n o p q r s t u v w x y z \
             A B C D E F G H I J K L M N O P Q R S T U V W X Y Z \
             0 1 2 3 4 5 6 7 8 9 - _ . / '~' :
        bind "$c" "_command_rec_type_and_suggest '$c'"
    end
    bind ' ' "_command_rec_type_and_suggest ' '"
    bind \x7f _command_rec_backspace_suggest
    bind \e\[C _command_rec_forward_char_suggest
end
if test "$COMMAND_REC_ENABLE_GHOST_TEXT" = "true"
    _command_rec_bind_prefix_keys
end

# Update Tab handler to also accept prefix suggestions.
function _command_rec_accept_prediction_index
    set -l idx "$argv[1]"
    if test -z (commandline); and set -q _command_rec_fish_predictions[$idx]
        commandline -r -- "$_command_rec_fish_predictions[$idx]"
        commandline -C (string length -- "$_command_rec_fish_predictions[$idx]")
        set -g _command_rec_fish_predictions
    else
        commandline -f repaint
    end
end

function _command_rec_accept_prediction_tab
    if test -n "$_command_rec_fish_prefix_suggestion"; and test -n (commandline)
        _command_rec_erase_fish_ghost
        commandline -r -- "$_command_rec_fish_prefix_suggestion"
        commandline -C (string length -- "$_command_rec_fish_prefix_suggestion")
        set -g _command_rec_fish_prefix_suggestion ""
        set -g _command_rec_fish_prefix_ghost_len 0
    else if test -z (commandline); and set -q _command_rec_fish_predictions[1]
        _command_rec_accept_prediction_index 1
    else
        commandline -f complete
    end
end
if test "$COMMAND_REC_ENABLE_GHOST_TEXT" = "true"; or test "$COMMAND_REC_ENABLE_PREDICTIONS" = "true"
    bind \t _command_rec_accept_prediction_tab
    bind \e1 "_command_rec_accept_prediction_index 1"
    bind \e2 "_command_rec_accept_prediction_index 2"
    bind \e3 "_command_rec_accept_prediction_index 3"
    bind \e4 "_command_rec_accept_prediction_index 4"
    bind \e5 "_command_rec_accept_prediction_index 5"
    bind \e6 "_command_rec_accept_prediction_index 6"
    bind \e7 "_command_rec_accept_prediction_index 7"
    bind \e8 "_command_rec_accept_prediction_index 8"
    bind \e9 "_command_rec_accept_prediction_index 9"
end
