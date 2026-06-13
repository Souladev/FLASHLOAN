@echo off
echo -----------------------------------------------------
echo Deploying Phase 3 Execution Patch to EC2 MEV Bot
echo -----------------------------------------------------

echo [1/3] Uploading source files...
scp -i mev-bot-ssh.pem -o StrictHostKeyChecking=no bot-src-phase3-execution.tar.gz ubuntu@44.201.112.141:/home/ubuntu/
if %errorlevel% neq 0 (
    echo [ERROR] Failed to upload to EC2. Please check your SSH connection.
    exit /b %errorlevel%
)

echo [2/3] Extracting and compiling on the server (This may take a few minutes)...
ssh -i mev-bot-ssh.pem -o StrictHostKeyChecking=no ubuntu@44.201.112.141 "cp /home/ubuntu/bot-src-phase3-execution.tar.gz /home/ubuntu/flashloan/ && cd /home/ubuntu/flashloan && tar -xzf bot-src-phase3-execution.tar.gz && cd bot && source $HOME/.cargo/env && cargo build --release"
if %errorlevel% neq 0 (
    echo [ERROR] Compilation failed on EC2.
    exit /b %errorlevel%
)

echo [3/3] Restarting the MEV Bot service...
ssh -i mev-bot-ssh.pem -o StrictHostKeyChecking=no ubuntu@44.201.112.141 "sudo systemctl restart arb-bot-eth.service && sudo systemctl status arb-bot-eth.service --no-pager"

echo -----------------------------------------------------
echo Deployment Complete!
echo You can monitor the live execution logs by running:
echo ssh -i mev-bot-ssh.pem ubuntu@44.201.112.141 "sudo journalctl -u arb-bot-eth.service -f"
echo -----------------------------------------------------
