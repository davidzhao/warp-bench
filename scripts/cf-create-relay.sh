#!/usr/bin/env bash
# Creates a Cloudflare MoQ relay and prints the API response, which includes
# the publish+subscribe token (shown once). Put it into MOQ_URL in .env.
set -euo pipefail
cd "$(dirname "$0")/.."
[ -f .env ] && { set -a; . ./.env; set +a; }
: "${CLOUDFLARE_ACCOUNT_ID:?set in .env}" "${CLOUDFLARE_API_TOKEN:?set in .env}"
curl -sS -X POST \
  "https://api.cloudflare.com/client/v4/accounts/${CLOUDFLARE_ACCOUNT_ID}/moq/relays" \
  -H "Authorization: Bearer ${CLOUDFLARE_API_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{"name":"warp-bench"}' | python3 -m json.tool
echo
echo "Copy the publish+subscribe token into .env as:"
echo "  MOQ_URL=https://draft-16.cloudflare.mediaoverquic.com/<token>"
