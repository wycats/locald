// Private records enter and leave the hosted runner only as authenticated ciphertext.
// This file must be paired with the unconditional pre-activation source stop.
import fs from 'node:fs';
import path from 'node:path';
import net from 'node:net';
import {spawn, execFile} from 'node:child_process';
import {promisify} from 'node:util';
import {createHash, createCipheriv, createDecipheriv, randomBytes} from 'node:crypto';
import {gzipSync, gunzipSync} from 'node:zlib';

const exec = promisify(execFile);
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const key = Buffer.from(process.env.LOCALD_REHEARSAL_KEY ?? '', 'hex');
if (key.length !== 32) throw Error('Missing rehearsal key');
const env = {...process.env};
delete env.LOCALD_REHEARSAL_KEY;
for (const name of Object.keys(env)) if (name.startsWith('LOCALD_')) delete env[name];
env.PATH = '/usr/bin:/bin:/usr/sbin:/sbin';
env.NO_COLOR = '1';

if (process.platform !== 'darwin' || process.arch !== 'arm64' ||
    process.env.GITHUB_ACTIONS !== 'true' || process.env.RUNNER_ENVIRONMENT !== 'github-hosted' ||
    process.env.GITHUB_REPOSITORY !== 'wycats/locald' || process.getuid() === 0 ||
    fs.statSync('/dev/console').uid !== process.getuid()) {
  throw Error('Requires a disposable hosted Apple-silicon Mac and its console owner');
}

const home = process.env.HOME;
const data = home + '/Library/Application Support/com.locald.locald';
const support = home + '/Library/Application Support/locald';
const agent = `gui/${process.getuid()}/com.locald.agent`;
for (const item of [data, support, home+'/Library/LaunchAgents/com.locald.agent.plist',
  '/Library/PrivilegedHelperTools/com.locald.helper', '/Users/wycats']) {
  if (fs.existsSync(item)) throw Error('Disposable environment was not fresh');
}
const root = fs.mkdtempSync('/private/tmp/locald-recovery-');
fs.chmodSync(root, 0o700);
const reportDir = root + '/report';
fs.mkdirSync(reportDir, {mode: 0o700});
const binary = root + '/locald';
fs.copyFileSync(path.resolve('target/release/locald'), binary);
fs.chmodSync(binary, 0o755);
const report = {status: 'running', run: process.env.GITHUB_RUN_ID,
  source: process.env.GITHUB_SHA, image: process.env.ImageVersion,
  binarySha256: sha(fs.readFileSync(binary)), phases: [], runs: [],
  noApplicationActivation: false, copiedState: {}, cleanup: {}};
let phase = 'preparation', child, setupAttempted = false, sentinel;
const save = () => fs.writeFileSync(reportDir+'/result.json', JSON.stringify(report,null,2)+'\n', {mode:0o600});
async function run(label, command, args, timeout = 15000, required = true) {
  const start = performance.now();
  try {
    const value = await exec(command,args,{env,timeout,maxBuffer:8*1024*1024,cwd:root});
    fs.writeFileSync(reportDir+'/'+label+'.stdout',value.stdout,{mode:0o600});
    fs.writeFileSync(reportDir+'/'+label+'.stderr',value.stderr,{mode:0o600});
    report.phases.push({label,ms:performance.now()-start,exitCode:0});
    save(); return value;
  } catch(e) {
    fs.writeFileSync(reportDir+'/'+label+'.stdout',e.stdout??'',{mode:0o600});
    fs.writeFileSync(reportDir+'/'+label+'.stderr',e.stderr??'',{mode:0o600});
    report.phases.push({label,ms:performance.now()-start,exitCode:e.code,error:String(e)});
    save(); if(required)throw e; return null;
  }
}
function control() {
  return new Promise((resolve,reject)=>{
    const chunks=[],socket=net.connect(data+'/daemon/control.sock');
    const timer=setTimeout(()=>socket.destroy(Error('control timeout')),1000);
    socket.on('connect',()=>socket.write('status\n'));
    socket.on('data',c=>chunks.push(c));
    socket.on('error',e=>{clearTimeout(timer);reject(e);});
    socket.on('end',()=>{clearTimeout(timer);try{resolve(JSON.parse(Buffer.concat(chunks)));}catch(e){reject(e);}});
  });
}
const stop = label => run(label,binary,['server','shutdown'],10000);
async function assertQuiescent(label) {
  await run(label,'/usr/bin/python3',['-c',
    'import fcntl,os,sys; from pathlib import Path\n' +
    'for name in ["daemon/owner.lock","catalog.writer.lock"]:\n' +
    ' p=Path(sys.argv[1])/name\n' +
    ' if p.exists():\n' +
    '  with p.open("rb") as f: fcntl.flock(f,fcntl.LOCK_EX|fcntl.LOCK_NB)\n', data]);
}
const stateHashes = files => Object.fromEntries(Object.keys(files).map(name=>[name,sha(fs.readFileSync(data+'/'+name))]));
function collectFiles(dir) {
  const found={};
  function visit(base) {for (const entry of fs.readdirSync(base,{withFileTypes:true})) {
    const file=path.join(base,entry.name); if(entry.isDirectory())visit(file);
    else if(entry.isFile())found[path.relative(dir,file)]=fs.readFileSync(file).toString('base64');
  }}
  visit(dir);return found;
}
function retainLaunchLogs(label) {
  const directory=data+'/daemon';
  if(!fs.existsSync(directory))return;
  for(const name of fs.readdirSync(directory)) if(name.endsWith('.log')) {
    fs.copyFileSync(directory+'/'+name,reportDir+'/'+label+'-'+name);
  }
}

try {
  const encrypted = JSON.parse(fs.readFileSync('scripts/ci/recovery-state.enc.json'));
  const decipher=createDecipheriv('aes-256-gcm',key,Buffer.from(encrypted.iv,'base64'));
  decipher.setAuthTag(Buffer.from(encrypted.tag,'base64'));
  const input=JSON.parse(gunzipSync(Buffer.concat([decipher.update(Buffer.from(encrypted.data,'base64')),decipher.final()])));
  const files=input.files, catalog=JSON.parse(Buffer.from(files['catalog.json'],'base64'));
  report.copiedState.inputSha256=sha(Buffer.from(JSON.stringify(files)));
  report.copiedState.files=Object.fromEntries(Object.entries(files).map(([name,bytes])=>[name,sha(Buffer.from(bytes,'base64'))]));
  report.catalogCounts=Object.fromEntries(['repositories','worktrees','projects','instances'].map(k=>[k,Object.keys(catalog[k]).length]));
  phase='placeholder filesystem';
  await run('create-placeholder-root','/usr/bin/sudo',['-n','/bin/mkdir','/Users/wycats']);
  await run('own-placeholder-root','/usr/bin/sudo',['-n','/usr/sbin/chown',String(process.getuid()),'/Users/wycats']);
  function validateLocator(p) {
    if(!p.startsWith('/Users/wycats/') || path.normalize(p)!==p)throw Error('Unexpected active locator');
    return p;
  }
  let seq=0;
  for (const repo of Object.values(catalog.repositories)) if(repo.current_git_dir) {
    const gitDir=validateLocator(repo.current_git_dir);
    if(!gitDir.endsWith('/.git'))throw Error('Unexpected repository layout');
    const work=path.dirname(gitDir);fs.mkdirSync(work,{recursive:true});
    await run(`git-init-${seq}`,'/usr/bin/git',['init','--initial-branch=main',work]);
    await run(`git-commit-${seq++}`,'/usr/bin/git',['-C',work,'-c','user.name=Recovery fixture','-c','user.email=fixture@localhost','commit','--allow-empty','-m','Disposable identity fixture']);
    fs.mkdirSync(gitDir+'/locald',{recursive:true});
    fs.writeFileSync(gitDir+'/locald/repository-id',`v1 ${repo.id}\n`);
  }
  for(const tree of Object.values(catalog.worktrees)) if(tree.current_path) {
    const work=validateLocator(tree.current_path);
    const repo=catalog.repositories[tree.repository_id];
    if(!repo.current_git_dir)throw Error('Active worktree without active repository');
    if(work!==path.dirname(repo.current_git_dir)) {
      fs.mkdirSync(path.dirname(work),{recursive:true});
      await run(`git-worktree-${seq++}`,'/usr/bin/git',['-C',path.dirname(repo.current_git_dir),'worktree','add','--detach',work,'HEAD']);
    }
    const result=await run(`git-directory-${seq++}`,'/usr/bin/git',['-C',work,'rev-parse','--absolute-git-dir']);
    const gitDir=result.stdout.trim();fs.mkdirSync(gitDir+'/locald',{recursive:true});
    fs.writeFileSync(gitDir+'/locald/worktree-id',`v1 ${tree.id}\n`);
  }
  for(const instance of Object.values(catalog.instances)) if(instance.current_path) {
    fs.mkdirSync(validateLocator(instance.current_path),{recursive:true});
  }
  report.locatorPresence=[];
  for(const kind of ['repositories','worktrees','instances']) for(const item of Object.values(catalog[kind])) {
    const current=kind==='repositories'?item.current_git_dir:item.current_path;
    const last=kind==='repositories'?item.last_known_git_dir:item.last_known_path;
    const exists=fs.existsSync(current??last);
    if(exists!==Boolean(current))throw Error('Placeholder changes catalog presence');
    report.locatorPresence.push({kind,id:item.id,current:Boolean(current),exists});
  }
  console.log('Prepared copied records and placeholder checkout identities.');
  phase='fresh standard installation';
  await run('signature','/usr/bin/codesign',['--verify','--strict','--verbose=2',binary]);
  sentinel=spawn('/bin/sleep',['1800'],{env,stdio:'ignore'});
  setupAttempted=true;
  await run('setup','/usr/bin/sudo',['-n',binary,'admin','setup'],60000);
  await run('hold-agent','/bin/launchctl',['bootout',agent],10000,false);
  if(await run('agent-absent','/bin/launchctl',['print',agent],10000,false))throw Error('Agent remains loaded');
  if(!fs.readFileSync(reportDir+'/agent-absent.stderr','utf8').includes('Could not find service'))throw Error('Agent absence was not established');
  await run('setup-stop',binary,['server','shutdown'],10000,false);
  await assertQuiescent('setup-quiescent');
  retainLaunchLogs('setup');
  const ca=sha(fs.readFileSync(support+'/certs/rootCA.pem'));
  const installation=data+'/publisher-installation-v1.json';
  const installationHash=sha(fs.readFileSync(installation));
  const installationMode=fs.statSync(installation).mode;
  report.caSha256=ca;
  console.log('Installed a separate helper and trusted CA in the disposable Mac.');
  for(const attempt of ['cold','warm']) {
    phase=attempt+' copied-state recovery';
    // Only this freshly created runner's generated state is reset; its CA and helper remain.
    await assertQuiescent(attempt+'-before-reset');
    for(const name of fs.readdirSync(data)) if(!['daemon','publisher-installation-v1.json'].includes(name))fs.rmSync(data+'/'+name,{recursive:true,force:true});
    for(const [name,bytes] of Object.entries(files)) {
      if(path.isAbsolute(name)||name.split('/').includes('..'))throw Error('Unsafe snapshot path');
      const file=data+'/'+name;fs.mkdirSync(path.dirname(file),{recursive:true});
      fs.writeFileSync(file,Buffer.from(bytes,'base64'),{mode:0o600});
    }
    const before=stateHashes(files),hostsBefore=fs.readFileSync('/etc/hosts','utf8');
    const fd=fs.openSync(reportDir+'/'+attempt+'.log','w',0o600),start=performance.now();
    child=spawn(binary,['server','start'],{env,cwd:root,stdio:['ignore',fd,fd]});fs.closeSync(fd);
    let exit;const ended=new Promise(resolve=>child.once('exit',(code,signal)=>{exit={code,signal};resolve();}));
    const observations=[];let complete=false;
    while(performance.now()-start<60000&&!exit) {
      try {
        const status=await control();observations.push({elapsedMs:performance.now()-start,...status});
        if(status.pid!==child.pid)throw Error('Unexpected daemon owner');
        if(status.stage==='recovery rehearsal complete; applications not started'){complete=true;break;}
      } catch(e) {if(e.message==='Unexpected daemon owner')throw e;}
      await sleep(100);
    }
    const recoveredMs=performance.now()-start;
    if(!complete&&!exit)await run(attempt+'-sample','/usr/bin/sample',[String(child.pid),'2','1','-file',reportDir+'/'+attempt+'.sample.txt'],5000,false);
    const stopAt=performance.now();
    if(!exit)await stop(attempt+'-stop');
    await Promise.race([ended,sleep(2000)]);
    if(!exit)throw Error('Recovery child was not reaped');
    const stopAndReapMs=performance.now()-stopAt;
    const after=stateHashes(files),hostsAfter=fs.readFileSync('/etc/hosts','utf8');
    fs.writeFileSync(reportDir+'/'+attempt+'-hosts-before.txt',hostsBefore,{mode:0o600});
    fs.writeFileSync(reportDir+'/'+attempt+'-hosts-after.txt',hostsAfter,{mode:0o600});
    const unchanged=JSON.stringify(before)===JSON.stringify(after);
    const log=fs.readFileSync(reportDir+'/'+attempt+'.log','utf8').replace(/\x1b\[[0-?]*[ -/]*[@-~]/g,'');
    const timings=[...log.matchAll(/operation="([^"]+)".*?event="return".*?outcome="([^"]+)".*?elapsed_us=(\d+)/g)].map(m=>({operation:m[1],outcome:m[2],us:Number(m[3])}));
    const required=['catalog.lifecycle_migration','lifecycle.availability_validation','catalog.inspect_locators','helper.hosts_request','helper.hosts_dispatch'];
    const measured=required.every(op=>timings.some(t=>t.operation===op&&t.outcome==='ok'));
    const noRuntimeRecovery=!log.includes('next="reconciling previous runtime"')&&!fs.existsSync('/tmp/locald.sock');
    const caUnchanged=sha(fs.readFileSync(support+'/certs/rootCA.pem'))===ca;
    const installationUnchanged=sha(fs.readFileSync(installation))===installationHash && fs.statSync(installation).mode===installationMode;
    report.runs.push({attempt,pid:child.pid,complete,recoveredMs,stopAndReapMs,exit,observations,timings,measured,unchanged,noRuntimeRecovery,hostsChanged:hostsBefore!==hostsAfter,caUnchanged,installationUnchanged});
    child=undefined;save();
    if(!complete||!unchanged||!measured||!noRuntimeRecovery||!caUnchanged||!installationUnchanged||exit.code!==0)throw Error('Recovery acceptance failed');
    console.log(`Completed ${attempt} recovery and independent Stop; no applications activated.`);
  }
  report.noApplicationActivation=report.runs.every(r=>r.noRuntimeRecovery);
  report.status='passed';
} catch(error) {
  report.status='failed';report.failure={phase,error:String(error),stack:error.stack};process.exitCode=1;
  console.log('Rehearsal stopped at a failed check; private details retained encrypted.');
} finally {
  if(child) {
    await stop('failure-stop').catch(()=>{});
    if(child.exitCode===null&&child.signalCode===null){child.kill('SIGKILL');await sleep(500);}
    report.cleanup.directChildExited=child.exitCode!==null||child.signalCode!==null;
  }
  if(setupAttempted) {
    await run('cleanup-hold-agent','/bin/launchctl',['bootout',agent],10000,false);
    await run('cleanup-stop',binary,['server','shutdown'],10000,false);
    retainLaunchLogs('final');
  }
  if(sentinel){report.cleanup.sentinelSurvived=sentinel.exitCode===null&&sentinel.signalCode===null;sentinel.kill('SIGTERM');}
  report.cleanup.controlAbsent=!fs.existsSync(data+'/daemon/control.sock');
  if(report.status==='passed'&&(!report.cleanup.sentinelSurvived||!report.cleanup.controlAbsent)) {
    report.status='failed';report.failure={phase:'cleanup',error:'Cleanup acceptance failed'};process.exitCode=1;
  }
  save();
  const payload=gzipSync(Buffer.from(JSON.stringify(collectFiles(reportDir))));
  const iv=randomBytes(12),cipher=createCipheriv('aes-256-gcm',key,iv);
  const ciphertext=Buffer.concat([cipher.update(payload),cipher.final()]);
  fs.mkdirSync('recovery-evidence',{recursive:true});
  fs.writeFileSync('recovery-evidence/evidence.enc.json',JSON.stringify({iv:iv.toString('base64'),tag:cipher.getAuthTag().toString('base64'),data:ciphertext.toString('base64')})+'\n');
  console.log('Encrypted evidence prepared.');
}
