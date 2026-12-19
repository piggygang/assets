#!/usr/bin/env bash
# Devnet rehearsal of the on-chain URI update (PIG-204). No mainnet update runs before it passes.
# docs/metadata-update-runbook.md explains the steps and records the results of the last run.
#
#   bash scripts/rehearse-devnet.sh
#
# It mints 20 Token Metadata NFTs on devnet for each collection shape: Piggy SOL Gang and Pig Mud
# (NonFungible, with a master edition) and Piggy Girl Gang (no master edition). Each fixture has its
# collection's symbol, seller fee and creators, and a devnet test key as its update authority. Each
# one also stands in for a Piggy Girl Gang mint, the only collection uploaded so far, so the plan
# points it at that mint's https://assets.piggygang.net/piggy-girl-gang/json/<mint>.json.
# Piggy Girl Gang's mints also have no token standard, which the program no longer lets anyone
# create; scripts/rehearse-localnet.sh covers that on a copy of a live one.
# Then it runs the update the way the runbook does on mainnet, with `uris check` after each step:
#
#   - burns fixtures before planning: the plan must report them and leave them out;
#   - burns two after planning: Metaboss must report the one whose metadata is gone and stop
#     trying it, not retry it forever;
#   - stops a run midway (Ctrl-C) with each Metaboss version, lets it settle by block height as the
#     runbook says, then finishes it by sending the same file again, and retries from Metaboss's
#     cache file;
#   - sends each file once more: that must send nothing and cost nothing;
#   - updates Pig Mud in the runbook's stages (--only, then --limit, then all);
#   - rolls Piggy SOL Gang and Piggy Girl Gang back to their old URIs, then forward again.
#
# Everything it reads and writes goes to runs/devnet/<UTC time>/. The fees and compute units go to
# results.txt there. It needs the Solana CLI with spl-token, jq, Node and the binaries from
# scripts/install-metaboss.sh. The keys stay outside the repo, in ~/.config/solana/piggygang. A run
# costs about 0.8 devnet SOL, paid by the update authority. DEVNET_RPC_URL replaces the public
# devnet endpoint. The run records only its scheme and host, in case the rest holds a key, but a
# failing command can still print all of it to log.txt.
set -euo pipefail

cd "$(dirname "$0")/.."
REPO=$PWD
MB49=$REPO/.tools/metaboss-0.49.0
MB17=$REPO/.tools/metaboss-0.17.0
RPC=${DEVNET_RPC_URL:-https://api.devnet.solana.com}
KEYS=$HOME/.config/solana/piggygang
UA_KEY=$KEYS/metadata-rehearsal-devnet.json
CREATOR_KEY=$KEYS/metadata-rehearsal-creator-devnet.json         # Pigv3gFW…: Piggy SOL Gang and Piggy Girl Gang
MUD_CREATOR_KEY=$KEYS/metadata-rehearsal-mud-creator-devnet.json # 5uJo36Tp…: Pig Mud
COUNT=20
SETTLE=200 # blocks a stopped run gets to land or expire, as in the runbook: a blockhash lasts 150
RUN=$REPO/runs/devnet/$(date -u +%Y%m%dT%H%M%SZ)

step() { printf '\n== %s\n' "$*"; }
die() { echo "REHEARSAL FAILED: $*" >&2; exit 1; }
record() { echo "$*" | tee -a "$RUN/results.txt"; }
indent() { sed 's/^/  /'; }
balance() { solana balance "$UA" --url "$RPC" --lamports | cut -d' ' -f1; }
uris() { node "$REPO/scripts/uris.mjs" "$@"; }
symbol() { case $1 in psg) echo PSG ;; pgg) echo PGG ;; mud) echo PMUD ;; esac; }
nth() { sed -n "$(($2 + 1))p" "$RUN/$1/fixtures.txt"; } # shape, n: that fixture's mint

# The RPC endpoint without the parts that can hold a provider's key: its user, path and query.
endpoint() {
  local scheme='' rest=$RPC
  if [[ $rest == *://* ]]; then
    scheme=${rest%%://*}://
    rest=${rest#*://}
  fi
  rest=${rest%%[/?#]*}
  echo "$scheme${rest##*@}"
}

# Mints one fixture and has its creator sign it, then prints the mint. Piggy SOL Gang and Pig Mud
# mints are NonFungible with a master edition, as `mint one` makes them. Piggy Girl Gang mints
# have no token standard and no master edition. The program no longer creates metadata without a
# standard, so those fixtures get FungibleAsset from 0.17.0's CreateMetadataAccountV3 on a plain
# SPL mint; 0.17.0 updates both the same way (the runbook, "Which Metaboss").
fixture() { # shape, n, creator key
  local json=$RUN/$1/fixtures/$2.json mint out
  jq -n --arg symbol "$(symbol "$1")" --arg shape "$1" --arg n "$2" --arg creator "$(solana-keygen pubkey "$3")" --arg ua "$UA" '{
    name: "\($symbol) fixture \($n)", symbol: $symbol, uri: "https://old-uri.invalid/\($shape)/\($n).json",
    seller_fee_basis_points: 500,
    creators: [{address: $creator, verified: false, share: 0}, {address: $ua, verified: false, share: 100}]
  }' > "$json" || return 1
  if [[ $1 == pgg ]]; then
    mint=$(spl-token create-token --decimals 0 --mint-authority "$UA" --fee-payer "$UA_KEY" --url "$RPC" --output json | jq -r .commandOutput.address) || return 1
    spl-token create-account "$mint" --owner "$UA" --fee-payer "$UA_KEY" --url "$RPC" >/dev/null || return 1
    spl-token mint "$mint" 1 --recipient-owner "$UA" --mint-authority "$UA_KEY" --fee-payer "$UA_KEY" --url "$RPC" >/dev/null || return 1
    "$MB17" create metadata -k "$UA_KEY" -a "$mint" -m "$json" -r "$RPC" >/dev/null || return 1
  else
    out=$("$MB49" mint one -k "$UA_KEY" -d "$json" -r "$RPC" 2>&1) || return 1
    mint=$(sed -n 's/^Mint account: //p' <<<"$out")
  fi
  [[ -n $mint ]] || return 1
  "$MB49" sign one -k "$3" -a "$mint" -r "$RPC" >/dev/null || return 1
  echo "$mint"
}

# Makes a shape's fixtures, its mint list and its --map, which gives each fixture its own key of the
# Piggy Girl Gang manifest, starting at the given line.
fixtures() { # shape, creator key, first manifest line
  local n attempt mint
  mkdir -p "$RUN/$1/fixtures"
  for ((n = 0; n < COUNT; n++)); do
    for attempt in 1 2 3; do
      if mint=$(fixture "$1" "$n" "$2"); then break; fi
      mint=
      echo "  $1 fixture $n: attempt $attempt failed" >&2
      sleep 5
    done
    [[ -n $mint ]] || die "could not mint $1 fixture $n"
    echo "$mint" >> "$RUN/$1/fixtures.txt"
  done
  jq -R . "$RUN/$1/fixtures.txt" | jq -s . > "$RUN/$1/mints.json"
  sed -n 's|^[0-9a-f]*  piggy-girl-gang/json/\(.*\)\.json$|\1|p' "$REPO/manifests/piggy-girl-gang.json.sha256" |
    sed -n "$3,$(($3 + COUNT - 1))p" | paste -d' ' "$RUN/$1/fixtures.txt" - |
    jq -Rn '[inputs | split(" ") | {(.[0]): .[1]}] | add' > "$RUN/$1/map.json"
  echo "  $COUNT $(symbol "$1") fixtures: $RUN/$1/mints.json"
}

# BurnV1, as a holder burning on a marketplace does: closes the token account, metadata and edition.
burn_closing() { "$MB49" burn asset -k "$UA_KEY" -a "$1" -r "$RPC" >/dev/null; }

# An SPL Token burn: the supply drops to 0 and the metadata account stays.
burn_leaving() {
  local account
  account=$(spl-token address --token "$1" --owner "$UA" --verbose --output json --url "$RPC" | jq -r .associatedTokenAddress)
  spl-token burn "$account" 1 --owner "$UA_KEY" --fee-payer "$UA_KEY" --url "$RPC" >/dev/null
}

# What Metaboss reads of each mint's metadata now: a <mint>.json each, none for a mint whose
# metadata account is gone. A read can fail on a busy endpoint, so it reads again if files are missing.
decode() { # mint list, folder
  mkdir -p "$2"
  "$MB49" decode mint -L "$1" --full -o "$2" -r "$RPC" >/dev/null 2>&1 || true
  if (($(find "$2" -name '*.json' | wc -l) < $(jq length "$1"))); then
    "$MB49" decode mint -L "$1" --full -o "$2" -r "$RPC" >/dev/null 2>&1 || true
  fi
}

# Plans a shape's update; the report also goes to <plan folder>.txt.
plan() { # shape, plan folder, more `uris plan` options
  local shape=$1 out=$2 status=0
  shift 2
  uris plan piggy-girl-gang --mints "$RUN/$shape/mints.json" --map "$RUN/$shape/map.json" \
    --before "$RUN/$shape/before" --rpc "$RPC" --out "$out" "$@" > "$out.txt" || status=$?
  indent < "$out.txt"
  [[ $status == 0 ]] || die "uris plan exited $status"
}

# Decodes a plan's mints into a new folder and runs `uris check`, which must exit with the given status.
check() { # status, plan folder, after folder, [--rollback]
  local want=$1 plan=$2 after=$3 status=0
  shift 3
  decode "$plan/mints.json" "$after"
  uris check "$plan" --after "$after" --rpc "$RPC" "$@" > "$after.txt" || status=$?
  indent < "$after.txt"
  [[ $status == "$want" ]] || die "uris check exited $status, expected $want"
  CHECKED=$(cat "$after.txt")
}

# Runs Metaboss in the plan folder, where it writes its cache file, as the runbook does. RUST_LOG
# makes it print the errors it otherwise only logs. Each update makes about six requests, and the
# public devnet endpoint takes 100 per 10 s: 0.49.0 starts one update a second, and 0.17.0 runs
# two at a time (its parallelism is rayon's thread count; it has no rate option).
send49() { # plan folder, new-URIs file in it, more options
  local dir=$1 file=$2
  shift 2
  (cd "$dir" && exec env RUST_LOG=error "$MB49" update uri-all -k "$UA_KEY" -r "$RPC" -u "$file" --rate-limit 1 --priority medium --retries 2 "$@")
}
send17() { # plan folder, new-URIs file in it
  (cd "$1" && exec env RUST_LOG=error RAYON_NUM_THREADS=2 "$MB17" update uri-all -k "$UA_KEY" -r "$RPC" -u "$2")
}

# Waits as the runbook says once a run ends or is stopped ("Let a run settle"): until the block
# height is $SETTLE past what it is now. Every blockhash the run used was fetched before now and
# lasts 150 blocks, so by then whatever it sent has landed or expired, however slow the blocks come.
# Only stopped runs need it here: after a run that ends on its own, the check must find every mint
# done, so an update still in flight could only fail the rehearsal, never pass it.
settle() {
  local from now i
  from=$(solana block-height --url "$RPC")
  for ((i = 0; i < 360; i++)); do
    sleep 5
    now=$(solana block-height --url "$RPC") || continue
    if ((now >= from + SETTLE)); then
      echo "  settled: block height $from, then $now"
      return
    fi
  done
  die "the block height didn't reach $((from + SETTLE)) in 30 minutes"
}

# Starts a send and stops it as Ctrl-C does, once the update authority has paid for an update:
# SIGINT to its process group. Metaboss has no handler for it and stops at once. Then lets it settle.
interrupt() { # send command...
  local start now pid status=0 i
  start=$(balance)
  set -m # the run gets its own process group, which doesn't ignore SIGINT
  "$@" &
  pid=$!
  set +m
  for ((i = 0; i < 120; i++)); do
    sleep 1
    now=$(balance) || continue
    if ((now < start)); then break; fi
  done
  kill -INT -- "-$pid" 2>/dev/null || die "the run ended before it could be stopped"
  wait "$pid" || status=$?
  echo "  stopped (exit $status) after it paid $((start - $(balance))) lamports; waiting $SETTLE blocks for what it sent"
  settle
}

# The last check found some mints at their new URI and some not yet.
midway() {
  local re='planned: ([0-9]+) at their new URI, ([0-9]+) not yet'
  [[ $CHECKED =~ $re ]] || die "no uris check report"
  ((BASH_REMATCH[1] > 0 && BASH_REMATCH[2] > 0)) || die "not stopped midway: ${BASH_REMATCH[1]} done, ${BASH_REMATCH[2]} not yet"
}

# Metaboss's cache file lists exactly the given mint.
cached_only() { # plan folder, mint
  jq -e --arg mint "$2" 'keys == [$mint]' "$1/mb-cache-update-uri-all.json" >/dev/null ||
    die "expected only $2 in $1/mb-cache-update-uri-all.json"
  jq . "$1/mb-cache-update-uri-all.json" | indent
}

# The fee and compute units of the last transaction on a mint's metadata account.
last_tx() { # mint
  local sig
  sig=$(solana transaction-history "$("$MB49" derive metadata "$1" | tail -1)" --limit 1 --url "$RPC" | sed -n 1p)
  solana confirm -v "$sig" --url "$RPC" | grep -E '^ *(Fee|Compute Units Consumed):' | sed 's/^ *//' | paste -s -d ' ' -
}

for bin in "$MB49" "$MB17"; do [[ -x $bin ]] || die "no $bin: run bash scripts/install-metaboss.sh"; done
for tool in solana solana-keygen spl-token jq node; do command -v "$tool" >/dev/null || die "needs $tool"; done
mkdir -p "$KEYS" "$RUN"
exec > >(tee -a "$RUN/log.txt") 2>&1
for key in "$UA_KEY" "$CREATOR_KEY" "$MUD_CREATOR_KEY"; do
  [[ -f $key ]] || solana-keygen new --no-bip39-passphrase --silent --outfile "$key" >/dev/null
done
UA=$(solana-keygen pubkey "$UA_KEY")
(($(balance) >= 1000000000)) || die "$UA has $(balance) lamports on devnet and needs 1 SOL: solana airdrop 1 $UA --url devnet"
for key in "$CREATOR_KEY" "$MUD_CREATOR_KEY"; do # a creator pays to sign its fixtures
  address=$(solana-keygen pubkey "$key")
  (($(solana balance "$address" --url "$RPC" --lamports | cut -d' ' -f1) >= 5000000)) ||
    solana transfer "$address" 0.01 --from "$UA_KEY" --fee-payer "$UA_KEY" --allow-unfunded-recipient --url "$RPC" >/dev/null
done
record "devnet rehearsal $(basename "$RUN") on $(endpoint), update authority $UA"
record "$("$MB49" --version), $("$MB17" --version)"

step "fixtures"
start=$(balance)
fixtures psg "$CREATOR_KEY" 1
fixtures pgg "$CREATOR_KEY" $((COUNT + 1))
fixtures mud "$MUD_CREATOR_KEY" $((2 * COUNT + 1))
record "$((3 * COUNT)) fixtures cost $((start - $(balance))) lamports"

step "burn before planning: two Piggy SOL Gang fixtures, one Piggy Girl Gang, one Pig Mud"
burn_closing "$(nth psg 0)"
burn_leaving "$(nth psg 1)"
burn_leaving "$(nth pgg 0)"
burn_closing "$(nth mud 0)"

step "snapshot and plan"
for shape in psg pgg mud; do
  decode "$RUN/$shape/mints.json" "$RUN/$shape/before"
  plan "$shape" "$RUN/$shape/plan"
done
if ! grep -q ' 2 burned (1 with their metadata left open)' "$RUN/psg/plan.txt" ||
  ! grep -q ' 1 burned (1 with their metadata left open)' "$RUN/pgg/plan.txt" ||
  ! grep -q ' 1 burned (0 with their metadata left open)' "$RUN/mud/plan.txt"; then
  die "a plan doesn't report the fixtures burned before it"
fi
for burned in "$(nth psg 0)" "$(nth psg 1)" "$(nth pgg 0)" "$(nth mud 0)"; do
  if grep -q -- "$burned" "$RUN"/*/plan/metaboss-*.json; then die "a plan sends burned $burned"; fi
done
for shape in psg pgg mud; do
  record "$(symbol "$shape") plan: $(sed -n 's/^ *//; 2p' "$RUN/$shape/plan.txt"), $(sed -n 's/^ *//; 3p' "$RUN/$shape/plan.txt")"
done
record "no new-URIs file lists a burned fixture"

step "burn after planning: a planned Piggy SOL Gang fixture (metadata closed) and a Piggy Girl Gang one (metadata left open)"
PSG_GONE=$(nth psg 2)
burn_closing "$PSG_GONE"
burn_leaving "$(nth pgg 1)"

P=$RUN/psg/plan
step "Piggy SOL Gang, Metaboss 0.49.0: stop a run midway"
interrupt send49 "$P" metaboss-0.49.0.json
[[ -f $P/mb-cache-update-uri-all.json && ! -s $P/mb-cache-update-uri-all.json ]] || die "expected an empty cache file"
echo "  the cache file is empty: a stopped run is finished by sending the same file again"
check 1 "$P" "$RUN/psg/after-stop"
midway
record "Piggy SOL Gang: stopped midway and settled $SETTLE blocks, Metaboss's cache file empty; $(head -1 "$RUN/psg/after-stop.txt")"

step "Piggy SOL Gang: send the same file again"
send49 "$P" metaboss-0.49.0.json | indent
cached_only "$P" "$PSG_GONE"
check 0 "$P" "$RUN/psg/after-finish"
record "Piggy SOL Gang: finished by the same file; the mint burned after planning tried 3 times, then left in the cache file; $(head -1 "$RUN/psg/after-finish.txt")"

step "Piggy SOL Gang: retry from the cache file"
send49 "$P" metaboss-0.49.0.json --cache-file mb-cache-update-uri-all.json | indent
cached_only "$P" "$PSG_GONE"
record "Piggy SOL Gang: a retry from the cache file tried it 3 times again, then ended with it in the cache file"

step "Piggy SOL Gang: send the same file once more"
start=$(balance)
send49 "$P" metaboss-0.49.0.json | indent
[[ $(balance) == "$start" ]] || die "sending again paid $((start - $(balance))) lamports"
check 0 "$P" "$RUN/psg/after-again"
record "Piggy SOL Gang: sending again sent nothing, paid nothing, and the URIs stayed"

P=$RUN/pgg/plan
step "Piggy Girl Gang, Metaboss 0.17.0: stop a run midway"
interrupt send17 "$P" metaboss-0.17.0.json
check 1 "$P" "$RUN/pgg/after-stop"
midway
record "Piggy Girl Gang: stopped midway and settled $SETTLE blocks; $(head -1 "$RUN/pgg/after-stop.txt")"

step "Piggy Girl Gang: send the same file again"
send17 "$P" metaboss-0.17.0.json | indent
check 0 "$P" "$RUN/pgg/after-finish"
record "Piggy Girl Gang: finished by the same file; $(head -1 "$RUN/pgg/after-finish.txt")"

step "Piggy Girl Gang: send the same file once more"
start=$(balance)
send17 "$P" metaboss-0.17.0.json | indent
[[ $(balance) == "$start" ]] || die "sending again paid $((start - $(balance))) lamports"
check 0 "$P" "$RUN/pgg/after-again"
record "Piggy Girl Gang: sending again sent nothing, paid nothing, and the URIs stayed"

M=$RUN/mud
step "Pig Mud, Metaboss 0.49.0, in stages: 5 chosen mints, the first 10, then all"
jq '.[1:6]' "$M/mints.json" > "$M/chosen.json"
start=$(balance)
plan mud "$M/stage-1" --only "$M/chosen.json"
send49 "$M/stage-1" metaboss-0.49.0.json | indent
check 0 "$M/stage-1" "$M/stage-1-after"
plan mud "$M/stage-2" --limit 10
send49 "$M/stage-2" metaboss-0.49.0.json | indent
check 0 "$M/stage-2" "$M/stage-2-after"
send49 "$M/plan" metaboss-0.49.0.json | indent
check 0 "$M/plan" "$M/after"
paid=$((start - $(balance)))
sent=$(jq length "$M/plan/metaboss-0.49.0.json")
record "Pig Mud: three stages; $(head -1 "$M/after.txt")"
record "Metaboss 0.49.0 --priority medium: $sent updates cost $paid lamports, $((paid / sent)) each; the last: $(last_tx "$(nth mud 1)")"

step "roll back to the old URIs, then forward again"
P=$RUN/pgg/plan
start=$(balance)
send17 "$P" rollback/metaboss-0.17.0.json | indent
check 0 "$P" "$RUN/pgg/after-rollback" --rollback
paid=$((start - $(balance)))
sent=$(jq length "$P/rollback/metaboss-0.17.0.json")
send17 "$P" metaboss-0.17.0.json | indent
check 0 "$P" "$RUN/pgg/after-forward"
record "Piggy Girl Gang: rolled back and forward again"
record "Metaboss 0.17.0: $sent updates cost $paid lamports, $((paid / sent)) each; the last: $(last_tx "$(nth pgg 2)")"
P=$RUN/psg/plan
send49 "$P" rollback/metaboss-0.49.0.json | indent
check 0 "$P" "$RUN/psg/after-rollback" --rollback
send49 "$P" metaboss-0.49.0.json | indent
check 0 "$P" "$RUN/psg/after-forward"
record "Piggy SOL Gang: rolled back and forward again"

record "all checks passed; the update authority has $(balance) lamports left"
