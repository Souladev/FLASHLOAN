To watch the bot in action and see the pure arbitrage executions: You can run this command in your local terminal to tail the live logs from the server:

bash
ssh -i mev-bot-ssh.pem ubuntu@44.201.112.141 "sudo journalctl -u arb-bot-eth.service -f"