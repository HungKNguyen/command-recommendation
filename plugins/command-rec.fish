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

# Internal state
set -g _command_rec_cmd ""
set -g _command_rec_exit_code 0

# Escape a string for safe inclusion in JSON.
function _command_rec_json_escape
    set -l s "$argv[1]"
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

    # Fallback: use python3 if available
    if command -q python3
        printf '%s\n' "$json" | python3 -c "
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
try:
    s.connect(sys.argv[1])
    s.sendall(sys.stdin.readline().encode())
    s.shutdown(socket.SHUT_WR)
    s.recv(4096)
    s.close()
except Exception:
    sys.exit(1)
" "$COMMAND_REC_SOCKET" >/dev/null 2>&1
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
    else if date -u +"%Y-%m-%dT%H:%M:%S.%3NZ" 2>/dev/null | string match -q '*Z'
        date -u +"%Y-%m-%dT%H:%M:%S.%3NZ"
    else
        date -u +"%Y-%m-%dT%H:%M:%SZ"
    end
end

# Build and send the capture JSON for a command.
function _command_rec_capture
    set -l cmd "$argv[1]"
    set -l exit_code "$argv[2]"

    _command_rec_ensure_daemon; or return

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

    # Run capture in background to avoid blocking the prompt
    _command_rec_capture "$cmd" "$exit_code" &
    disown 2>/dev/null
end
