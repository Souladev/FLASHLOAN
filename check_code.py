import urllib.request
import json

rpc = 'https://eth-mainnet.g.alchemy.com/v2/8V4eufZ_Y_epyEi_gh51K'

def check_address(address):
    payload = json.dumps({'jsonrpc': '2.0', 'id': 1, 'method': 'eth_getCode', 'params': [address, 'latest']}).encode()
    req = urllib.request.Request(rpc, data=payload, headers={'Content-Type': 'application/json'})
    try:
        res = json.loads(urllib.request.urlopen(req).read().decode())
        code = res.get('result', '0x')
        print(f"Address {address} code size: {len(code)//2 - 1} bytes")
    except Exception as e:
        print(f"Error checking {address}: {e}")

check_address('0xCE6E343Fce7D94664c695315d8D618fd733d255B') # Arb contract
check_address('0x742a9E443355E1CAF65D9811dA778bd458661Abc') # Solver contract
