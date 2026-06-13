import urllib.request
import json
import math
import sys

rpc = 'https://eth-mainnet.g.alchemy.com/v2/8V4eufZ_Y_epyEi_gh51K'

def rpc_call(method, params):
    payload = json.dumps({'jsonrpc': '2.0', 'id': 1, 'method': method, 'params': params}).encode()
    req = urllib.request.Request(rpc, data=payload, headers={'Content-Type': 'application/json'})
    res = json.loads(urllib.request.urlopen(req).read().decode())
    if 'result' not in res:
        print("RPC Error:", res)
        sys.exit(1)
    return res['result']

def get_v3_pool(token_a, token_b, fee):
    # getPool(address,address,uint24) is 0x1698ee82
    factory = '0x1F98431c8aD98523631AE4a59f267346ea31F984'
    # Encode token_a (padded to 32 bytes), token_b (padded to 32 bytes), fee (padded to 32 bytes)
    # Selector: 1698ee82
    token_a_clean = token_a.replace('0x', '').zfill(64)
    token_b_clean = token_b.replace('0x', '').zfill(64)
    fee_hex = hex(fee).replace('0x', '').zfill(64)
    data = '0x1698ee82' + token_a_clean + token_b_clean + fee_hex
    
    res = rpc_call('eth_call', [{'to': factory, 'data': data}, 'latest'])
    pool = '0x' + res[-40:]
    return pool

pepe_v2_pool = '0xa43fe16908251ee70ef74718545e4fe6c5ccec9f'
t0_raw = rpc_call('eth_call', [{'to': pepe_v2_pool, 'data': '0x0dfe1681'}, 'latest'])
t1_raw = rpc_call('eth_call', [{'to': pepe_v2_pool, 'data': '0xd2122513'}, 'latest'])
t0_addr = '0x' + t0_raw[-40:]
t1_addr = '0x' + t1_raw[-40:]
print(f"V2 Pool {pepe_v2_pool}: token0={t0_addr}, token1={t1_addr}")
