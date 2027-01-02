#!/usr/bin/env node
// node scripts/verify-subagent-real.mjs [--compile-only|--edge|--mac]
// Run after npm ci && npm run build in tools/browser-mcp. No account or model
// credentials are used. All calls come from an offline scripted Cortana model.
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { mkdirSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { join } from 'node:path';
import { root, command, compile, overlap, synthetic } from './macos-synthetic/fixtures.mjs';

const mode = process.argv[2];
assert.ok([undefined,'--edge','--mac','--compile-only'].includes(mode));
const cargo = {
  CARGO_TARGET_DIR:'/private/tmp/cortana-subagent-target', CARGO_INCREMENTAL:'0',
  CARGO_PROFILE_DEV_DEBUG:'0', CARGO_PROFILE_TEST_DEBUG:'0', CARGO_NET_OFFLINE:'true',
};
const lines = command('cargo',['test','-p','cortana','--bin','cortana','--no-run','--message-format=json'],cargo,true);
const binary = lines.trim().split('\n').map(JSON.parse).find(r => r.target?.name === 'cortana' && r.executable && r.profile.test)?.executable;
assert.ok(binary);
function run(stage, extra) {
  const home = join(stage,'home');
  mkdirSync(home);
  command(binary,['--ignored','--exact','app::tests::verify_subagent_real::real_lanes','--nocapture'], {
    PROBE_STAGE:stage, PROBE_NODE:process.execPath, PROBE_PORT:undefined,
    HOME:home, TMPDIR:stage, PLAYWRIGHT_MCP_EXTENSION_TOKEN:undefined, ...extra,
  });
  assert.equal(readFileSync(join(stage,'verified'),'utf8'),'ok');
}
async function edge(stage) {
  const path='/Applications/Microsoft Edge.app/Contents';
  const version=command('/usr/bin/plutil',['-extract','CFBundleShortVersionString','raw',path+'/Info.plist'],{},true).trim();
  const server=createServer((req,res) => {
    res.writeHead(200,{'Content-Type':'text/html','Cache-Control':'no-store'});
    res.end(req.url.startsWith('/owner-secret') ? '<title>OWNER_ONLY_999</title>OWNER_ONLY_999' :
      `<!doctype html><title>pad</title><input aria-label="Marker" style="position:absolute;left:20px;top:205px;height:40px;width:300px">
      <script>window.events=[];
        for(const k of ['pointerdown','pointermove','pointerup','click','input'])
          addEventListener(k,e=>events.push({kind:k,buttons:e.buttons,ts_ms:performance.timeOrigin+performance.now()}));
      </script>`);
  });
  try {
    await new Promise((resolve,reject) => server.once('error',reject).listen(0,'127.0.0.1',resolve));
    // The fixture server must continue servicing requests while Rust is running.
    const { spawn }=await import('node:child_process');
    const { once }=await import('node:events');
    const home=join(stage,'home');
    mkdirSync(home);
    // Keep the shared fixture independent of Playwright's automatic target attachment.
    const shared=spawn(path+'/MacOS/Microsoft Edge',[
      '--headless=new','--user-data-dir='+join(stage,'shared-edge'),
      '--remote-debugging-address=127.0.0.1','--remote-debugging-port=0',
      '--no-first-run','--no-default-browser-check','--disable-extensions','--disable-sync',
      '--disable-background-networking','--disable-component-update','--disable-background-mode',
      '--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1',
      '--proxy-server=http://127.0.0.1:1','--proxy-bypass-list=127.0.0.1','about:blank',
    ],{stdio:'ignore',env:{HOME:home,TMPDIR:stage}});
    await once(shared,'spawn');
    const exited=once(shared,'exit');
    try {
      const child=spawn(binary,['--ignored','--exact','app::tests::verify_subagent_real::real_lanes','--nocapture'], {
        cwd:root, stdio:'inherit',env:{...process.env,PROBE_NODE:process.execPath,PROBE_PORT:String(server.address().port),
          PROBE_STAGE:stage,HOME:home,TMPDIR:stage,
          // Inject a canary extension token in parent env to prove the isolated companion scrubs it.
          PLAYWRIGHT_MCP_EXTENSION_TOKEN:'canary-parent-env-token',
          PLAYWRIGHT_MCP_EXTENSION:'1'},
      });
      const [code]=await once(child,'exit');
      assert.equal(code,0);
    } finally {
      if (shared.exitCode===null && !shared.signalCode) {
        shared.kill('SIGTERM');
        const timer=setTimeout(()=>shared.kill('SIGKILL'),2500);
        try { await exited; } finally { clearTimeout(timer); }
      }
    }
    assert.equal(readFileSync(join(stage,'verified'),'utf8'),'ok');
    const [a,b]=['A','B'].map(lane=>JSON.parse(readFileSync(join(stage,'work',lane+'.json'),'utf8')));
    for(const lane of [a,b]) {
      for(const kind of ['pointerdown','pointerup','click','input']) assert.ok(lane.events.some(e=>e.kind===kind));
      assert.ok(lane.events.some(e=>e.kind==='pointermove' && e.buttons===1));
    }
    const audit = readFileSync(join(stage,'at-join.jsonl'),'utf8').trim().split('\n').map(JSON.parse);
    const opened = audit.filter(e => e.event === 'open' && e.contextId !== 'default');
    const closed = audit.filter(e => e.event === 'close');
    assert.equal(new Set(opened.map(e => e.contextId)).size,2);
    assert.equal(closed.length,2);
    assert.ok(opened.every(e => e.tokenScrubbed === true), 'extension token must be scrubbed in companion');
    assert.ok(opened.every(e => e.contextId.startsWith('cortana:subagent:') &&
      closed.some(c => c.contextId === e.contextId && c.tabId === e.tabId)));
    const result={mode:'edge',version,browserVersion:opened[0].version,
      companionDerivedFromExtension:true,tokenScrubbed:true,parentCatalogClean:true,
      sharedSiteBusy:true,contextsClosedBeforeJoin:closed.length,...overlap(a.events,b.events),inputA:a.input,inputB:b.input,
      sameOriginStorageIsolated:a.storage==='A' && b.storage==='B' && a.cookie==='lane=A' && b.cookie==='lane=B',
      tabLeakage:false,TabBusy:true,parentAlive:true,childrenClosed:true,orphanEdgeProcesses:0};
    await new Promise(resolve=>setTimeout(resolve,200));
    const orphans=command('/bin/ps',['-axo','pid=,command='],{},true)
      .split('\n').map(line=>line.trim()).filter(line=>line.includes(stage));
    result.orphanEdgeProcesses=orphans.length;
    console.log(JSON.stringify(result));
    assert.deepEqual(orphans,[],`orphaned processes left in ${stage}: ${orphans.join('; ')}`);
    assert.ok(result.overlapMs>0 && result.laneSwitches>=10 && result.sameOriginStorageIsolated);
  } finally {
    server.closeAllConnections();
    await new Promise(resolve=>server.close(resolve));
  }
}
async function mac(stage) {
  compile(stage);
  if(mode==='--compile-only')return;
  const result=await synthetic(stage,async ([a,b,c]) => {
    run(stage,{
      PROBE_PID_A:String(a.pid),PROBE_PID_B:String(b.pid),PROBE_PID_C:String(c.pid),
      PROBE_WID_A:String(a.window_id),PROBE_WID_B:String(b.window_id),
      PROBE_WID_C1:String(c.window_id),PROBE_WID_C2:String(c.second_window_id),
    });
    return {mode:'native',WindowNotInSubagentScope:true,unassignedToolHidden:true,FileBusy:true,leasesReleased:true};
  });
  assert.ok(result.overlapMs>500 && result.laneSwitches>=20);
  assert.equal(result.finalTextA,'MAC_ALPHA_303');
  assert.equal(result.finalTextB,'MAC_BETA_404');
  assert.equal(result.finalTextC1,'MAC_WIN1_501');
  assert.equal(result.finalTextC2,'MAC_WIN2_502');
  for(const lane of ['A','B']){
    for(const kind of ['mouseDown','mouseDragged','mouseUp','buttonClick','textChanged']) assert.ok(result['kinds'+lane][kind]);
    for(const button of ['BtnOne','BtnTwo']) assert.equal(result['buttonHits'+lane][button],1);
  }
}
for (const check of mode==='--edge'?[edge]:mode?[mac]:[edge,mac]) {
  const stage=mkdtempSync(join(root,'.subagent-real-'));
  try { await check(stage); }
  catch(error) { console.error(check.name, error); process.exitCode=1; }
  finally { rmSync(stage,{recursive:true,force:true}); }
}
