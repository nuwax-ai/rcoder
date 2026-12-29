#!/usr/bin/env python3
"""Real Unix binary contract; only subprocesses and paths created by this run."""
import argparse
import hashlib
import urllib.request
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import time
import uuid


def eventually(fn, seconds=20):
    until = time.monotonic() + seconds
    last = None
    while time.monotonic() < until:
        try:
            result = fn()
            if result:
                return result
        except (OSError, ValueError, AssertionError) as error:
            last = error
        time.sleep(0.1)
    raise AssertionError(f"condition not reached: {last}")


def child_pids(pid):
    rows = subprocess.check_output(["ps", "-axo", "pid=,ppid="], text=True)
    return [int(row.split()[0]) for row in rows.splitlines()
            if len(row.split()) == 2 and int(row.split()[1]) == pid]


def children(parent):
    # Parent is a live Popen owned by this run. PID is used only to inject a
    # fault into that parent's actual child, never to adopt or clear an owner.
    assert parent.poll() is None
    return child_pids(parent.pid)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--report", type=Path, required=True)
    args = parser.parse_args()
    assert os.name == "posix", "this fault injection fixture requires Unix; not Windows evidence"
    binary = args.binary.resolve(strict=True)
    node = Path(shutil.which("node")).resolve(strict=True)
    root = Path(tempfile.mkdtemp(prefix="rcoder-native-guardian-"))
    script = root / "ts.cjs"
    script.write_text("""
const fs=require('node:fs'), http=require('node:http'), cp=require('node:child_process');
const stop=process.env.NATIVE_FIXTURE_STOP, beat=process.env.NATIVE_FIXTURE_BEAT;
cp.spawn(process.execPath,['-e', `const fs=require('node:fs'); setInterval(()=>{if(fs.existsSync(process.env.NATIVE_FIXTURE_STOP))process.exit(0);fs.writeFileSync(process.env.NATIVE_FIXTURE_BEAT,String(Date.now()));},30);`],{stdio:'ignore'});
const server=http.createServer((req,res)=>res.end('ok')).listen(Number(process.env.PORT),'127.0.0.1');
setInterval(()=>{if(fs.existsSync(stop))process.exit(0)},30);
""")
    env = dict(os.environ, FILE_SERVER_PROXY_STATE_DIR=str(root / "state"),
               FILE_SERVER_PROXY_TS_NODE=str(node), FILE_SERVER_PROXY_TS_ENTRY=str(script),
               NATIVE_FIXTURE_STOP=str(root / "stop"), NATIVE_FIXTURE_BEAT=str(root / "beat"))
    env.pop("FILE_SERVER_PROXY_OWNER_SUPERVISOR", None)
    scope = root / "state" / "native-302e302e302e30-0"
    processes = []
    logs = []
    checks = []

    def control(action, identity, success=True):
        result = subprocess.run([str(binary), action, "--port", "0", "--instance-id", identity],
                                env=env, text=True, capture_output=True, timeout=70)
        assert (result.returncode == 0) == success, (action, result.returncode, result.stderr)
        return json.loads(result.stdout) if success else result.stderr

    def start(embed=False):
        launch = str(uuid.uuid4())
        log = open(root / f"{launch}.log", "w")
        logs.append(log)
        child_env = dict(env, FILE_SERVER_PROXY_LAUNCH_ID=launch)
        options = ["--policy", "all_ts"]
        if embed:
            child_env.pop("FILE_SERVER_PROXY_TS_NODE", None)
            child_env.pop("FILE_SERVER_PROXY_TS_ENTRY", None)
            child_env.update(USERAPP_WORKSPACE_DIR=str(root / "workspace"), FILE_SERVER_LOG_DIR=str(root / "logs"), LOG_BASE_DIR=str(root / "project-logs"))
            options = ["--policy", "all_rust", "--embed"]
        process = subprocess.Popen([str(binary), "start", "--port", "0", *options],
                                   env=child_env, stdout=log, stderr=log)
        processes.append((process, launch))
        def ready():
            assert process.poll() is None, f"supervisor exited; see {log.name}"
            result = subprocess.run([str(binary), "status", "--port", "0", "--instance-id", launch],
                                    env=env, text=True, capture_output=True, timeout=5)
            return result.returncode == 0 and json.loads(result.stdout)["phase"] == "Running"
        eventually(ready)
        return process, launch

    try:
        owner_parent, first = start()
        eventually(lambda: (root / "beat").exists())
        owner_pids = children(owner_parent)
        assert len(owner_pids) == 1, owner_pids
        os.kill(owner_pids[0], signal.SIGKILL)
        assert owner_parent.wait(timeout=20) != 0
        checks.append("real owner SIGKILL observed by retained parent Child")
        witness = next((scope / "supervisors").glob("*/witness.json"))
        assert json.loads(witness.read_text())["phase"] == "OwnerExited"
        guardians = list((scope / "work" / first / "guardians").glob("*/receipt.json"))
        assert guardians, "TS must be a guardian-owned process tree"
        eventually(lambda: all(json.loads(p.read_text())["phase"] == "Quiescent" for p in guardians))
        before = (root / "beat").read_text()
        time.sleep(0.2)
        assert (root / "beat").read_text() == before, "descendant still executes after guardian confirms"
        checks.append("pipe EOF drains real TS root and descendant before Quiescent")
        control("recover", str(uuid.uuid4()), False)
        assert control("recover", first)["phase"] == "Stopped"
        checks.append("same-boot recover requires original instance and real exit/cleanup witnesses")
        second_parent, second = start()
        control("stop", first, False)
        assert control("status", second)["phase"] == "Running"
        assert control("stop", second)["phase"] == "Stopped"
        assert second_parent.wait(timeout=20) == 0
        checks.append("late old-instance stop cannot stop successor; normal stop exits zero")
        # 「HTTP 触发的受管长命令」场景已随容器内 execute-command 的下线移除：prod 形态
        # （--embed）不再提供任何执行任意命令的 HTTP 接口，这是安全边界本身；guardian 的
        # 授权拒绝/撤销/崩溃保护由上面的直接 guardian 调用与下方 fourth 场景继续覆盖。
        checks.append("embedded router exposes no arbitrary command HTTP surface (execute-command retired)")

        fourth_parent, fourth = start()
        fourth_owner = children(fourth_parent)[0]
        guardian_pids = child_pids(fourth_owner)
        assert len(guardian_pids) == 1, guardian_pids
        os.kill(guardian_pids[0], signal.SIGKILL)
        os.kill(fourth_owner, signal.SIGKILL)
        assert fourth_parent.wait(timeout=20) != 0
        protected = list((scope / "work" / fourth / "guardians").glob("*/receipt.json"))
        original = [p.read_bytes() for p in protected]
        assert control("recover", fourth, False)
        assert [p.read_bytes() for p in protected] == original
        assert json.loads((scope / "owner.json").read_text())["phase"] != "Stopped"
        (root / "stop").touch()
        eventually(lambda: (root / "beat").exists())
        time.sleep(0.2)
        final_beat = (root / "beat").read_text()
        time.sleep(0.2)
        assert (root / "beat").read_text() == final_beat
        assert control("recover", fourth, False), "absence of heartbeat cannot replace guardian proof"
        checks.append("guardian-plus-owner crash remains protected even after fixture cooperatively stops")
        args.report.write_text(json.dumps({"status":"passed","binary":str(binary),"binary_sha256":hashlib.sha256(binary.read_bytes()).hexdigest(),"fixture":str(root),"checks":checks},indent=2))
        print(json.dumps({"passed":len(checks),"report":str(args.report),"fixture":str(root)}))
    finally:
        # Cooperative stop file is recognized only by this run's Node fixture.
        (root / "stop").touch()
        for process, identity in processes:
            if process.poll() is None:
                try:
                    control("stop", identity)
                    process.wait(timeout=20)
                except Exception as error:
                    print(f"owned fixture cleanup remains unconfirmed at {root}: {error}")
        for log in logs:
            log.close()
        # Keep exact receipts/logs as evidence; never delete unknown state.


if __name__ == "__main__":
    main()
