#!/usr/bin/env bash
# Publishes WETH/USDC and WBTC/USDC once, from Coinbase spot prices. Meant for an hourly systemd
# timer (one run, then exit). Both feeds share the publisher key (one nonce), so they go in turn.
#
#   ORACLE=Public/… PUBLISHER=Public/… LEE_WALLET_HOME_DIR=<publisher-only wallet> scripts/publish-prices.sh
# Optional: BOS (path to bos, default `bos`).
set -uo pipefail
: "${ORACLE:?}" "${PUBLISHER:?}" "${LEE_WALLET_HOME_DIR:?}"
BOS=${BOS:-bos}

price() { curl -fsS -m 10 "https://api.coinbase.com/v2/prices/$1-USD/spot" | jq -er '.data.amount | select(test("^[0-9]+(\\.[0-9]+)?$"))'; }

rc=0
for feed in WETH:ETH:18 WBTC:BTC:8; do
  IFS=: read -r sym coin decimals <<< "$feed"
  if p=$(price "$coin") && out=$("$BOS" oracle publish --oracle "$ORACLE" --publisher "$PUBLISHER" --name "$sym/USDC" \
      --price "$p" --loan-decimals 6 --collateral-decimals "$decimals" --payer "$PUBLISHER" 2>&1); then
    echo "$sym/USDC $p: ${out##*$'\n'}"
  else
    echo "$sym/USDC failed (price '${p:-}'): $out" >&2
    rc=1
  fi
done
exit $rc
