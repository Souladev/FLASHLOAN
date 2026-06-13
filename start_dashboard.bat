@echo off
chcp 65001 >nul
title MEV Terminal v2 - Flashloan Arb Bot
color 0A
echo.
echo    BBG ARB TERMINAL - ETHEREUM MAINNET
echo    Engine I + II (Sandwich) + III (Solver)
echo.
echo =========================================================
echo.

:: -- Establish Secure SSH Tunnel ---------------------------------------------
echo  [1/2] Establishing secure SSH tunnel to AWS Server...
start /B ssh -i "%~dp0mev-bot-ssh.pem" -N -L 3030:127.0.0.1:3030 ubuntu@44.201.112.141 -o StrictHostKeyChecking=no
timeout /t 3 /nobreak >nul

:: -- Check API availability --------------------------------------------------
echo  [2/2] Checking bot API connection on local port 3030...
curl -s --max-time 3 http://127.0.0.1:3030/api/stats >nul 2>&1
if %errorlevel% equ 0 (
    echo  [ONLINE]  Bot API tunnel established and responding.
) else (
    echo  [OFFLINE] Tunnel failed or Bot API is offline!
    echo            Make sure arb-bot-eth.service is running on the server.
)

echo.
echo  Opening MEV Terminal in your browser...
echo.

:: -- Open the terminal -------------------------------------------------------
start "" "%~dp0mev_terminal_v2.html"

echo  Terminal launched!
echo.
echo =========================================================
echo    Bot API:    http://127.0.0.1:3030
echo    Terminal:   mev_terminal_v2.html
echo    Refresh:    3s STATS - 30s PRICES - 60s LOGS
echo =========================================================
echo.
echo  Leave this window open to maintain the SSH tunnel.
echo  Press any key to exit and close the tunnel...
pause >nul
taskkill /F /IM ssh.exe >nul 2>&1
