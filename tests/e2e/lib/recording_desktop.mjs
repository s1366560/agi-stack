// Framed DSH helper with synthetic app data. It neither opens applications nor
// emits real input. Record one virtual button hold across publication.
import {existsSync, readFileSync, writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {execFileSync} from 'node:child_process';

export function recordingDesktop(kit) {
  const file = name => join(kit.stage, name);
  const windows = process.platform === 'win32';
  writeFileSync(file('record'), '');
  writeFileSync(file('actions'), '');
  const program = `#!/usr/bin/python3
import hashlib, hmac, json, os, struct, sys, threading, time
from pathlib import Path
root = Path(${JSON.stringify(kit.stage)})
lock = threading.Lock()
held = False

def action(name):
    with (root/"actions").open("a") as log:
        print(name,file=log)

def send(request_id, result):
    payload = json.dumps(dict(jsonrpc="2.0",id=request_id,result=result)).encode()
    with lock:
        sys.stdout.buffer.write(struct.pack("<I",len(payload))+payload)
        sys.stdout.buffer.flush()

def release_old(request_id, result):
    (root/"ready").touch()
    for _ in range(6000):
        if (root/"resume").exists():
            send(request_id,result)
            return
        time.sleep(0.01)

while True:
    header=sys.stdin.buffer.read(4)
    if not header: break
    request=json.loads(sys.stdin.buffer.read(struct.unpack("<I",header)[0]))
    method=request["method"]
    p=request["params"]
    if method=="initialize":
        proof=hmac.new(p["secret"].encode(),p["nonce"].encode(),hashlib.sha256).hexdigest()
        result=dict(server_api_version=p["client_api_version"],nonce=p["nonce"],proof=proof)
        with (root/"record").open("a") as log:
            print(os.getpid(),file=log)
    elif method=="begin_session":
        assert p["user_id"]=="local" and p["tenant_id"]=="default"
        result=dict(input_generation="fixture",input_mode=p["input_mode"])
    elif method=="getApp":
        changed=(root/"changed").read_text() if (root/"changed").exists() else ""
        result=dict(appHandle="app"+str(request["id"]),appId="com.demo.Alpha",appName="Zoom",
                    pid=65 if changed=="pid" else 64,processStart="101" if changed=="start" else "100")
        if changed=="missing": del result["processStart"]
    elif method=="listWindows":
        assert (root/"authorized").exists()
        if p["session_id"]=="permission-wait": action("B")
        result=[dict(windowId="w1",title="fixture",bounds=dict(x=1,y=2,width=50,height=40))]
    elif method=="toggleMouse":
        assert p["session_id"]=="cua-old"
        held = True
        action("down")
        result=dict(dispatched=True)
    elif method=="mouseMove":
        assert held
        action("drag")
        threading.Thread(target=release_old,args=(request["id"],dict(dispatched=True)),daemon=True).start()
        continue
    elif method=="listApps":
        if p["session_id"]=="permission-wait": action("A")
        if p["session_id"]=="cua-current": action("next")
        result=[dict(id="com.demo.Alpha",displayName="Zoom"),dict(id="com.demo.Zeta",displayName="Alpha")]
        if p["session_id"]=="cua-old" and not held:
            threading.Thread(target=release_old,args=(request["id"],result),daemon=True).start()
            continue
    elif method=="openSettings":
        assert p["permission"]=="accessibility"
        (root/"requested").touch()
        result=dict(opened=True)
    elif method=="getCapabilities":
        result=dict(platform="darwin",desktopLocked=False,systemInput=False,accessibility=(root/"authorized").exists(),screenRecording=(root/"drag").exists())
    elif method=="releaseHeldInputs" and held and p["session_id"]=="cua-old":
        held = False
        action("released")
        result=dict(released=1)
    elif method in ("stop_session","end_session","releaseHeldInputs"):
        result=dict(released=0,stopped=True)
    else:
        raise RuntimeError("unexpected helper operation")
    send(request["id"], result)
`;
  function helper(version) {
    const script = file('helper-' + version + '.py');
    writeFileSync(script, program + '\n# release ' + version + '\n', {mode:0o700});
    if (!windows) return script;
    // Windows requires a PE image for a signed executable. The test runner
    // already has Rust and Python. Only the disposable peer reads the pipe.
    const source = file('recording.rs');
    const exe = file('helper-' + version + '.exe');
    const python = execFileSync('python', ['-c', 'import sys; print(sys.executable)'], {encoding:'utf8'}).trim();
    writeFileSync(source, `fn main() {
      let result = std::process::Command::new(${JSON.stringify(python)})
        .arg(${JSON.stringify(script)}).status().unwrap();
      std::process::exit(result.code().unwrap_or(1));
    }`);
    execFileSync('rustc', ['-O',source,'-o',exe]);
    return exe;
  }
  const first = helper(1);
  kit.options.env.AGISTACK_CUA_HELPER_BIN = first;
  return {
    helper: version => version === 1 ? first : helper(version),
    ready: () => existsSync(file('ready')),
    resume: () => writeFileSync(file('resume'), ''),
    actions: () => readFileSync(file('actions'),'utf8').split(/\s+/).filter(Boolean),
    pids: () => readFileSync(file('record'),'utf8').trim().split('\n').filter(Boolean).map(Number),
  };
}
