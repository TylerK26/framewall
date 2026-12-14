#!/usr/bin/env bash
# End-to-end test of the host with its fake platform (no desktop, GPU or
# headset needed): pairing with a PIN, a stream with packet loss and FEC,
# foveation, reconnecting with the saved pairing, keep-wall and `down`.
#
#   scripts/test-e2e.sh [TARGET_DIR]
set -euo pipefail
cd "$(dirname "$0")/.."
target=${1:-target}
CARGO_TARGET_DIR=$target cargo build -q -p framewall --no-default-features --bins --examples
bin=$target/debug
work=$(mktemp -d)
trap 'kill $serve 2>/dev/null || true; rm -rf "$work"' EXIT
export FRAMEWALL_SOCKET=$work/fw.sock
port=$((40000 + RANDOM % 20000))
printf 'port = %d\npresets = ["2 1280x720 60", "0 1920x1080 90"]\n' "$port" >"$work/config.toml"

"$bin/framewall" --config "$work/config.toml" serve >"$work/serve.log" 2>&1 &
serve=$!
for _ in $(seq 50); do [ -S "$FRAMEWALL_SOCKET" ] && break; sleep 0.1; done

client() { "$bin/examples/testclient" --host "127.0.0.1:$port" --state "$work/client" --verify-fake "$@"; }

echo "== pairing + stream with 5% loss"
client --seconds 4 --loss 5 --preset "2 1280x720 60" >"$work/c1.log" 2>&1 &
c1=$!
for _ in $(seq 50); do grep -q '^PIN ' "$work/c1.log" && break; sleep 0.1; done
pin=$(sed -n 's/^PIN \([0-9]*\)$/\1/p' "$work/c1.log")
"$bin/framewall" pair 0000 && { echo "a wrong PIN paired"; exit 1; } || true
# The wrong PIN ended that attempt; the test client gives up on failure, so
# pair again with a fresh client.
wait $c1 || true
client --seconds 4 --loss 5 --preset "2 1280x720 60" >"$work/c1.log" 2>&1 &
c1=$!
for _ in $(seq 50); do grep -q '^PIN ' "$work/c1.log" && break; sleep 0.1; done
pin=$(sed -n 's/^PIN \([0-9]*\)$/\1/p' "$work/c1.log")
"$bin/framewall" pair "$pin"
wait $c1
tail -1 "$work/c1.log"

echo "== foveated, paired already"
client --seconds 3 --foveated | tail -1

echo "== keep the wall"
client --seconds 2 --keep-wall | tail -1
"$bin/framewall" status | grep -q '^wall: 0 1920x1080 90' || { "$bin/framewall" status; exit 1; }
"$bin/framewall" down
"$bin/framewall" status | grep -q '^wall: down'
"$bin/framewall" --config "$work/config.toml" paired | grep -q testclient
echo "== ok"
