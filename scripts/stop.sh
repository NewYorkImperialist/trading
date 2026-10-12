#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
.venv/bin/python - "${1:-paper}" <<'PY'
import os,pathlib,signal,subprocess,sys
mode=sys.argv[1]
if mode not in ('paper','demo'):raise SystemExit('Choose paper or demo')
p=pathlib.Path('data')/f'{mode}.pid'
if not p.exists():raise SystemExit('No PID file; service is already stopped or was started before PID support')
pid=int(p.read_text())
try:
    command=subprocess.check_output(['/bin/ps','-p',str(pid),'-o','args='],text=True).strip().split()
except subprocess.CalledProcessError:raise SystemExit('Process has already stopped')
if len(command)!=2 or not command[0].endswith('paper-lab') or command[1]!=mode:raise SystemExit('PID identity mismatch; no process stopped')
os.kill(pid,signal.SIGINT)
print(f'Stopping {mode} service. Existing broker orders and holdings are unchanged.')
PY
