import urllib.request, json

def fetch_top_base_tokens():
    print("Fetching top tokens on Base from DexScreener...")
    # Fetch top pools on Base
    url = 'https://api.dexscreener.com/token-profiles/latest/v1'
    # Actually, the token-profiles API might not give liquidity.
    # Better to search specific known top meme coins or just query the Base chain's top volume pairs.
    
    # We will search for a curated list of top Base meme/volatile coins
    # and find their top pools to see if liquidity is fragmented.
    
    tokens = [
        "AERO", "DEGEN", "BRETT", "TOSHI", "KEYCAT", "NORMIE", "HIGHER", 
        "MOCHI", "MFER", "TYBG", "BENJI", "ROOST", "CHOMP", "COIN", "BOOMER",
        "BRIUN", "FOXY", "MIGGLES"
    ]
    
    results = []
    
    for token in tokens:
        req = urllib.request.Request(f'https://api.dexscreener.com/latest/dex/search?q={token}%20base')
        req.add_header('User-Agent', 'Mozilla/5.0')
        try:
            res = urllib.request.urlopen(req).read()
            data = json.loads(res)
            
            pools = []
            for pair in data.get('pairs', []):
                if pair.get('chainId') == 'base' and pair.get('quoteToken', {}).get('symbol') in ['WETH', 'USDC']:
                    liquidity = pair.get('liquidity', {}).get('usd', 0)
                    volume24h = pair.get('volume', {}).get('h24', 0)
                    
                    if liquidity > 5000: # At least $5k liquidity
                        pools.append({
                            'dex': pair.get('dexId'),
                            'address': pair.get('pairAddress'),
                            'liquidity': liquidity,
                            'volume24h': volume24h,
                            'token_address': pair.get('baseToken', {}).get('address')
                        })
            
            # Sort pools by liquidity
            pools = sorted(pools, key=lambda x: x['liquidity'], reverse=True)
            
            # If a token has at least 2 decent pools, it's a good arbitrage candidate!
            if len(pools) >= 2:
                results.append({
                    'symbol': token,
                    'pools': pools[:4] # keep top 4
                })
        except Exception as e:
            pass

    # Sort results by the sum of liquidity of the secondary pools (which indicates fragmentation)
    # The higher the secondary pool liquidity, the better the arb opportunities.
    def score_fragmentation(token_data):
        pools = token_data['pools']
        if len(pools) < 2: return 0
        return sum([p['liquidity'] for p in pools[1:]])
        
    results = sorted(results, key=score_fragmentation, reverse=True)
    
    with open('arb_candidates.json', 'w') as f:
        json.dump(results, f, indent=2)
        
    print(f"Found {len(results)} high-impact token candidates. Saved to arb_candidates.json")

fetch_top_base_tokens()
