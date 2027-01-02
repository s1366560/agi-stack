// Launch the production image with its normal entrypoint. Only local-spec
// regression fixtures need a read-only inbox. HTTP packages, the source
// checkout, the CLI and publisher keys are never mounted.
import assert from 'node:assert/strict';
import {spawn, execFileSync} from 'node:child_process';
import {randomUUID,createHash} from 'node:crypto';
import {mkdirSync,readFileSync,copyFileSync} from 'node:fs';
import {basename,isAbsolute,join} from 'node:path';

const containers = new WeakMap();
// docker run stays attached to the container. Pin the actual child of
// the image's tini entrypoint and its start time inside the container.
export function servingPid(host) {
  const name=containers.get(host.child);
  if (!name) return host.child.pid;
  const [image,init]=execFileSync('docker',['inspect','--format','{{.Image}} {{.State.Pid}}',name],
    {encoding:'utf8'}).trim().split(' ');
  assert.equal(image,process.env.AGISTACK_DELIVERY_IMAGE);
  const child=execFileSync('docker',['exec',name,'sh','-ec',`
    for stat in /proc/[0-9]*/stat; do
      if read -r pid comm state parent rest < "$stat" 2>/dev/null &&
         [ "$comm" = '(agistack-host)' ] && [ "$parent" = 1 ]; then
        cut -d ' ' -f 1,22 "$stat"
      fi
    done
  `],{encoding:'utf8'}).trim();
  assert.match(child,/^\d+ \d+$/,'expected one serving host under tini');
  return [init,child].join('/');
}

export async function signalReplica(host,signal) {
  assert.ok(['SIGSTOP','SIGCONT'].includes(signal));
  const name = containers.get(host.child);
  if (name) execFileSync('docker',[signal==='SIGSTOP'?'pause':'unpause',name]);
  else assert.ok(host.child.kill(signal));
}

export function imageOptions(stage) {
  const image = process.env.AGISTACK_DELIVERY_IMAGE;
  if (!image) return {};
  assert.match(image,/^sha256:[a-f0-9]{64}$/);
  const inbox = join(stage,'negative-fixtures');
  mkdirSync(inbox,{recursive:true});
  return {
    spawnHost(spec,{workspaceDir,dataDir}) {
      assert.equal(spec.profile,'cloud');
      const name = 'agistack-delivery-' + randomUUID();
      const env = {...spec.env, HOME:dataDir};
      const pass = Object.keys(env).filter(k=>/^(AGISTACK_|LLM_|SECRET_KEY$|RUST_LOG$|HOME$|DEEPSEEK_API_KEY$|DATABASE_URL$|POD_NAME$|TOKIO_WORKER_THREADS$)/.test(k));
      const args = ['run','--rm','--name',name,'--network','host',
        '--user',process.getuid()+':'+process.getgid(),
        '-v',dataDir+':'+dataDir,'-v',workspaceDir+':'+workspaceDir,
        '-v',inbox+':'+inbox+':ro',...pass.flatMap(k=>['-e',k]),
        image,...spec.args,'--web-dist','/srv/agistack/web-dist'];
      const child = spawn('docker',args,{env:{...env,PATH:process.env.PATH,DOCKER_CONFIG:process.env.DOCKER_CONFIG},
        stdio:['ignore','pipe','pipe']});
      containers.set(child,name);
      return child;
    },
    prepareBody(payload) {
      for (const field of ['spec','local_spec']) {
        const path = payload?.[field];
        if (typeof path!=='string' || !isAbsolute(path) || !path.endsWith('.agipkg')) continue;
        const dir = join(inbox,createHash('sha256').update(readFileSync(path)).digest('hex'));
        mkdirSync(dir,{recursive:true});
        const file = join(dir,basename(path));
        copyFileSync(path,file);
        return {...payload,[field]:file};
      }
      return payload;
    },
    stopped(child) {
      const name = containers.get(child);
      if (name) {
        try { execFileSync('docker',['rm','-f',name],{stdio:'ignore'}); }
        catch { /* --rm already deleted the container */ }
      }
    },
  };
}
