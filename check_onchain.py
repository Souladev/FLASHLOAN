import json, urllib.request, sys

rpc = 'https://eth-mainnet.g.alchemy.com/v2/9mMnK316iifG3zwkZe4xa'

def rpc_call(method, params):
    payload = json.dumps({'jsonrpc':'2.0','id':1,'method':method,'params':params}).encode()
    req = urllib.request.Request(rpc, data=payload, headers={'Content-Type':'application/json'})
    return json.loads(urllib.request.urlopen(req).read().decode())

# Bot wallet
bot = '0xfF940e214867D16091665B6B6DeE0b2795c98eda'
bal = rpc_call('eth_getBalance', [bot, 'latest'])
eth_bal = int(bal['result'], 16) / 1e18
print('Bot wallet %s balance: %.6f ETH' % (bot, eth_bal))

# Nonce
nonce = rpc_call('eth_getTransactionCount', [bot, 'latest'])
print('Bot wallet nonce: %d' % int(nonce['result'], 16))

# Solver contract
solver = '0x4A6607204ee30FB9bBeef5D195C6fa5D29bDaB0d'
code = rpc_call('eth_getCode', [solver, 'latest'])
code_hex = code.get('result', '0x')
code_len = max(0, len(code_hex) // 2 - 1)
print('Solver contract %s code size: %d bytes' % (solver, code_len))

# Sandwich contract
sandwich = '0x80C8bf32e3847C66DA9ade8fF28E87eCE52Cdbbd'
code2 = rpc_call('eth_getCode', [sandwich, 'latest'])
code2_hex = code2.get('result', '0x')
code2_len = max(0, len(code2_hex) // 2 - 1)
print('Sandwich contract %s code size: %d bytes' % (sandwich, code2_len))

# Arb contract
arb = '0xCE6E343Fce7D94664c695315d8D618fd733d255B'
code3 = rpc_call('eth_getCode', [arb, 'latest'])
code3_hex = code3.get('result', '0x')
code3_len = max(0, len(code3_hex) // 2 - 1)
print('Arb contract %s code size: %d bytes' % (arb, code3_len))

# Check solver config address
config_solver = rpc_call('eth_getCode', [solver, 'latest'])

# Check recent solver tx hash
tx_hash = '0xc28666556d0e32ef3289c4a44e3a2bac85e8b448d462a91d9d08bc5bf4653c5a'
tx = rpc_call('eth_getTransactionByHash', [tx_hash])
if tx.get('result') is None:
    print('Latest solver tx %s: NOT FOUND on chain (Flashbots dropped it)' % tx_hash)
else:
    print('Latest solver tx found: block=%s' % tx['result'].get('blockNumber'))

# Also check the earlier ones
for h in ['0xdb4f21a7e4c8cdfee2b07989e955b64d75489e91df007c1faa70c6b65cb8f887',
          '0x2baec31cda7db579b4567787cf5302fb12ce35c58b4e7f949f50ab44d58c1479']:
    t = rpc_call('eth_getTransactionByHash', [h])
    if t.get('result') is None:
        print('Solver tx %s: NOT FOUND (Flashbots dropped)' % h)
    else:
        print('Solver tx %s: FOUND block=%s' % (h, t['result'].get('blockNumber')))
