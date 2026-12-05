@echo off
REM Double-click to upload this project to https://github.com/Zenreck/zephlauncher
REM Requires Git for Windows (https://git-scm.com) and being signed in to GitHub.
cd /d "%~dp0"
git init
git add -A
git commit -m "Update Zeph"
git branch -M main
git remote remove origin 2>nul
git remote add origin https://github.com/Zenreck/zephlauncher.git
git push -u origin main --force
echo.
echo Done. Open https://github.com/Zenreck/zephlauncher/actions to watch the build.
pause
