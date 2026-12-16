#!/usr/bin/env bash
# Piggy Girl Gang's part of the rehearsal (PIG-204), on a local validator. Its mints have no token
# standard and no master edition, a shape the devnet fixtures can't have: the program no longer
# creates metadata without a standard. So this runs mainnet's Token Metadata program on a local
# validator, with copies of a live Piggy Girl Gang mint and its metadata account whose update
# authority is swapped for the devnet test key, and checks that
#   - the plan sends it with Metaboss 0.17.0;
#   - 0.49.0 can't update it, and changes nothing trying;
#   - 0.17.0 changes its URI and nothing else, and sending again sends nothing;
#   - the rollback restores the old URI.
#
#   bash scripts/rehearse-localnet.sh
#
# It reads mainnet once (MAINNET_RPC_URL, default the public endpoint), runs solana-test-validator
# on port 8899 and writes runs/localnet/<UTC time>/. docs/metadata-update-runbook.md has the results.
set -euo pipefail

cd "$(dirname "$0")/.."
REPO=$PWD
MB49=$REPO/.tools/metaboss-0.49.0
MB17=$REPO/.tools/metaboss-0.17.0
MAINNET=${MAINNET_RPC_URL:-https://api.mainnet-beta.solana.com}
LOCAL=http://127.0.0.1:8899
TOKEN_METADATA=metaqbxxUerdq28cj1RbAWkYQm3ybzjb6a8bt518x1s
MINT=127zbDtAE8N35KHHbF5MszMRiQj8LcA87dptJgEA4o7w # a live Piggy Girl Gang mint; its JSON is uploaded
UA_KEY=$HOME/.config/solana/piggygang/metadata-rehearsal-devnet.json
RUN=$REPO/runs/localnet/$(date -u +%Y%m%dT%H%M%SZ)

step() { printf '\n== %s\n' "$*"; }
die() { echo "REHEARSAL FAILED: $*" >&2; exit 1; }
record() { echo "$*" | tee -a "$RUN/results.txt"; }
indent() { sed 's/^/  /'; }
balance() { solana balance "$UA" --url "$LOCAL" --lamports | cut -d' ' -f1; }
account() { solana account "$MD" --url "$LOCAL" --output json | jq -c '{space: .account.space, lamports: .account.lamports}'; }
send() { # Metaboss binary, new-URIs file in the plan folder, more options
  local bin=$1 file=$2
  shift 2
  (cd "$RUN/plan" && exec env RUST_LOG=error "$bin" update uri-all -k "$UA_KEY" -r "$LOCAL" -u "$file" "$@")
}
check() { # status, after folder, [--rollback]
  local want=$1 after=$RUN/$2 status=0
  shift 2
  mkdir -p "$after"
  "$MB49" decode mint -L "$RUN/plan/mints.json" --full -o "$after" -r "$LOCAL" >/dev/null 2>&1
  node "$REPO/scripts/uris.mjs" check "$RUN/plan" --after "$after" --rpc "$LOCAL" "$@" > "$after.txt" || status=$?
  indent < "$after.txt"
  [[ $status == "$want" ]] || die "uris check exited $status, expected $want"
}

for bin in "$MB49" "$MB17"; do [[ -x $bin ]] || die "no $bin: run bash scripts/install-metaboss.sh"; done
for tool in solana solana-keygen solana-test-validator jq node; do command -v "$tool" >/dev/null || die "needs $tool"; done
[[ -f $UA_KEY ]] || die "no $UA_KEY: bash scripts/rehearse-devnet.sh makes it"
if solana cluster-version --url "$LOCAL" >/dev/null 2>&1; then die "a validator already answers on $LOCAL"; fi
mkdir -p "$RUN"
exec > >(tee -a "$RUN/log.txt") 2>&1
UA=$(solana-keygen pubkey "$UA_KEY")
MD=$("$MB49" derive metadata "$MINT" | tail -1)

step "copy Token Metadata, $MINT and its metadata account $MD from mainnet"
solana program dump "$TOKEN_METADATA" "$RUN/token-metadata.so" --url "$MAINNET" >/dev/null
solana account "$MINT" --output json --url "$MAINNET" > "$RUN/mint.json"
solana account "$MD" --output json --url "$MAINNET" > "$RUN/metadata.mainnet.json"
# A metadata account starts with a key byte, then the update authority's 32 bytes. The data is
# replaced as text, because JSON.parse would round the account's rentEpoch, a u64.
node - "$RUN/metadata.mainnet.json" "$RUN/metadata.json" "$UA" <<'EOF'
const fs = require("node:fs");
const [src, dst, ua] = process.argv.slice(2);
const ALPHABET = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
let n = 0n;
for (const c of ua) n = n * 58n + BigInt(ALPHABET.indexOf(c));
const text = fs.readFileSync(src, "utf8");
const original = JSON.parse(text).account.data[0];
const data = Buffer.from(original, "base64");
Buffer.from(n.toString(16).padStart(64, "0"), "hex").copy(data, 1);
fs.writeFileSync(dst, text.replace(original, data.toString("base64")));
EOF

step "start a local validator with them"
solana-test-validator --reset --quiet --ledger "$RUN/ledger" --bpf-program "$TOKEN_METADATA" "$RUN/token-metadata.so" \
  --account "$MINT" "$RUN/mint.json" --account "$MD" "$RUN/metadata.json" > "$RUN/validator.log" 2>&1 &
VALIDATOR=$!
trap 'kill "$VALIDATOR" 2>/dev/null || true' EXIT
for ((i = 0; i < 60; i++)); do
  if solana cluster-version --url "$LOCAL" >/dev/null 2>&1; then break; fi
  sleep 1
done
solana cluster-version --url "$LOCAL" >/dev/null 2>&1 || die "the validator didn't start: $RUN/validator.log"
solana airdrop 10 "$UA" --url "$LOCAL" >/dev/null
record "local validator with mainnet's Token Metadata, $MINT and its metadata account, update authority $UA"

step "snapshot and plan"
echo "[\"$MINT\"]" > "$RUN/mints.json"
mkdir -p "$RUN/before"
"$MB49" decode mint -L "$RUN/mints.json" --full -o "$RUN/before" -r "$LOCAL" >/dev/null 2>&1
node "$REPO/scripts/uris.mjs" plan piggy-girl-gang --mints "$RUN/mints.json" --before "$RUN/before" --rpc "$LOCAL" --out "$RUN/plan" | indent
[[ ! -f $RUN/plan/metaboss-0.49.0.json && $(jq length "$RUN/plan/metaboss-0.17.0.json") == 1 ]] || die "expected the plan to send it with 0.17.0"
record "plan: token standard $(jq .token_standard "$RUN/before/$MINT.json"), so Metaboss 0.17.0"

step "send it with 0.49.0 instead"
start=$(balance)
before=$(account)
send "$MB49" metaboss-0.17.0.json --retries 1 | indent
jq -e --arg mint "$MINT" '.[$mint].error | test("IncorrectOwner")' "$RUN/plan/mb-cache-update-uri-all.json" >/dev/null || die "expected IncorrectOwner in the cache file"
[[ $(balance) == "$start" && $(account) == "$before" ]] || die "the failed update cost or changed something"
check 1 after-0.49.0
record "Metaboss 0.49.0 (UpdateV1): IncorrectOwner, nothing changed, nothing paid"

step "send it with 0.17.0"
send "$MB17" metaboss-0.17.0.json | tee "$RUN/sent.txt" | indent
check 0 after-0.17.0
[[ $(account) == "$before" ]] || die "the metadata account changed size or rent: $before, now $(account)"
sig=$(sed -n 's/^Tx sig: //p' "$RUN/sent.txt")
record "Metaboss 0.17.0 (UpdateMetadataAccountV2): only the URI changed, account $before before and after; $(solana confirm -v "$sig" --url "$LOCAL" | grep -E '^ *(Fee|Compute Units Consumed):' | sed 's/^ *//' | paste -s -d ' ' -)"

step "send it again"
start=$(balance)
send "$MB17" metaboss-0.17.0.json | tee "$RUN/again.txt" | indent
if ! grep -q 'URI is the same' "$RUN/again.txt" || [[ $(balance) != "$start" ]]; then die "sending again sent something"; fi
record "sending again: \"URI is the same.\", nothing paid"

step "roll back"
send "$MB17" rollback/metaboss-0.17.0.json | indent
check 0 after-rollback --rollback
record "rollback: the old URI is back and nothing else changed"
record "all checks passed"
