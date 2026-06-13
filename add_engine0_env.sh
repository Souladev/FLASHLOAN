#!/bin/bash
set -e
grep -q POOL_REGISTRY_PATH /etc/arb-bot/env-eth      || echo 'POOL_REGISTRY_PATH=/etc/arb-bot/pool_registry.json' >> /etc/arb-bot/env-eth
grep -q POOL_CRAWLER_MAX_TOKENS /etc/arb-bot/env-eth  || echo 'POOL_CRAWLER_MAX_TOKENS=500' >> /etc/arb-bot/env-eth
grep -q POOL_CRAWLER_MIN_LIQUIDITY /etc/arb-bot/env-eth || echo 'POOL_CRAWLER_MIN_LIQUIDITY=100000' >> /etc/arb-bot/env-eth
grep -q POOL_CRAWLER_MIN_VOLUME /etc/arb-bot/env-eth  || echo 'POOL_CRAWLER_MIN_VOLUME=50000' >> /etc/arb-bot/env-eth
echo "--- Engine 0 env vars ---"
grep -E 'POOL_|SERVICE_NAME' /etc/arb-bot/env-eth
