#!/usr/bin/env bash
# Start a throwaway offline daemon in the background and return once it answers, or fail
# with its log as soon as it exits. Prints the URL and how to stop it.
#
#   scripts/serve.sh [DATA_DIR]     default: a new temporary directory
#
# PORT (5399), BIN (target/debug/slskr) and WEB_DIR (dist) override the defaults. An
# existing DATA_DIR/slskr.toml is kept, so its listen port and url_base must match.
set -euo pipefail
cd "$(dirname "$0")/.."
port=${PORT:-5399} bin=${BIN:-target/debug/slskr} web=${WEB_DIR:-dist}
data=${1:-$(mktemp -d)}
url=http://127.0.0.1:$port/client

if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
  echo "port $port is already in use; set PORT" >&2
  exit 1
fi
mkdir -p "$data"
[ -e "$data/slskr.toml" ] || cat >"$data/slskr.toml" <<EOF
[soulseek]
connect = false
[web]
listen = "127.0.0.1:$port"
url_base = "/client"
auth = false
EOF

nohup "$bin" --data-dir "$data" --web-dir "$web" --no-connect >"$data/serve.log" 2>&1 </dev/null &
pid=$!
for _ in $(seq 600); do
  if ! kill -0 "$pid" 2>/dev/null; then
    echo "the daemon exited:" >&2
    tail -n 20 "$data/serve.log" >&2
    exit 1
  fi
  if curl -sf -m 2 -o /dev/null "$url/health"; then
    printf '%s/\ndata and serve.log: %s\nstop: kill %s\n' "$url" "$data" "$pid"
    exit 0
  fi
  sleep 0.1
done
echo "no answer from $url/health in 60 s; stopping:" >&2
tail -n 20 "$data/serve.log" >&2
kill "$pid"
exit 1
